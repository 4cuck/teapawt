//! The Anti-DDoS page, `/admin/stats/antiddos`, and the administrator
//! actions on it.
//!
//! Every action changes which visitors are asked to solve a check, so each
//! asks the same two questions before it reads its body: did the request
//! come from this site, and is the caller the administrator.
//!
//! None of them takes a restart. The settings are in force with the next
//! request, and a check that is up comes down with the lift.

use std::{
   future::Future,
   time::Duration,
};

use axum::{
   Json,
   Router,
   body::to_bytes,
   extract::{
      Request,
      State,
   },
   http::{
      HeaderMap,
      StatusCode,
   },
   response::{
      Html,
      IntoResponse as _,
      Response,
   },
   routing::{
      get,
      post,
   },
};
use axum_extra::extract::CookieJar;
use serde::{
   Deserialize,
   Serialize,
};

use super::import::{
   administrator,
   cross_origin,
};
use crate::{
   AppState,
   config::AntiDdosConfig as Settings,
   gate::{
      Gate,
      Panel,
      SettingsInput,
   },
   pressure,
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats as view,
};

/// Five hundred network numbers and as many country codes fit in this.
const MAX_JSON_BYTES: usize = 32 * 1024;
/// How long the page waits on one more try at reading the saved settings,
/// when the start could not read them.
const RETRY_PATIENCE: Duration = Duration::from_secs(3);

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn gate(&self) -> &Gate;
   /// The watched countries held as surging right now.
   fn surging(&self, now: i64) -> Vec<String>;
   /// Stop asking every country held as surging. How many were held.
   fn clear_surges(&self, now: i64) -> usize;
   /// Last known Cloudflare edge Turnstile status.
   fn cloudflare_status(&self) -> crate::cloudflare::EdgeStatus;
   /// Toggle the Cloudflare Edge Turnstile (Managed Challenge) rule across all
   /// configured Teapot zones.
   fn set_cloudflare_turnstile(
      &self,
      enabled: bool,
   ) -> impl Future<Output = Result<usize, String>> + Send;
   /// Sync active Search Pass whitelisted IPs to Cloudflare's `$teapot_pass_ips` list.
   fn sync_cloudflare_pass_ips(&self) -> impl Future<Output = Result<usize, String>> + Send;
}

impl Backend for AppState {
   async fn administrator(&self, jar: &CookieJar) -> bool {
      administrator(self, jar).await
   }

   fn origin(&self) -> String {
      current_origin(self.config.url_prefix())
   }

   fn theme(&self, jar: &CookieJar) -> String {
      Prefs::from_cookies(jar, &self.config).theme
   }

   fn gate(&self) -> &Gate {
      &self.gate
   }

   fn surging(&self, now: i64) -> Vec<String> {
      super::anti_ddos::surging_countries(now)
   }

   fn clear_surges(&self, now: i64) -> usize {
      super::anti_ddos::clear_surges(now)
   }

   fn cloudflare_status(&self) -> crate::cloudflare::EdgeStatus {
      self.cloudflare.status()
   }

   async fn set_cloudflare_turnstile(&self, enabled: bool) -> Result<usize, String> {
      self.cloudflare.set_turnstile_enabled(enabled).await
   }

   async fn sync_cloudflare_pass_ips(&self) -> Result<usize, String> {
      let ips = self.passes.active_whitelisted_ips();
      self.cloudflare.sync_pass_ips(&ips).await
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/antiddos", get(page::<B>))
      .route("/admin/stats/antiddos/data", get(data::<B>))
      .route("/admin/stats/antiddos/settings", post(save_settings::<B>))
      .route("/admin/stats/antiddos/cloudflare", post(toggle_cloudflare::<B>))
      .route(
         "/admin/stats/antiddos/cloudflare/sync-ips",
         post(sync_cloudflare_ips::<B>),
      )
      .route("/admin/stats/antiddos/lift", post(lift::<B>))
      .route("/admin/stats/antiddos/reset", post(use_file::<B>))
}

#[derive(Serialize)]
struct Done {
   ok:      bool,
   message: String,
}

fn done(message: impl Into<String>) -> Response {
   Json(Done {
      ok:      true,
      message: message.into(),
   })
   .into_response()
}

fn refused(status: StatusCode, message: impl Into<String>) -> Response {
   (status, message.into()).into_response()
}

/// The refusal for a caller that may not act, or `None` for one that may.
async fn turned_away<B: Backend>(
   state: &B,
   jar: &CookieJar,
   headers: &HeaderMap,
) -> Option<Response> {
   if cross_origin(headers, &state.origin()) {
      return Some(refused(
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      ));
   }
   if !state.administrator(jar).await {
      return Some(StatusCode::FORBIDDEN.into_response());
   }
   None
}

/// What the page shows, with the countries surging right now filled in.
fn panel<B: Backend>(state: &B) -> Panel {
   let now = pressure::now();
   let mut panel = state.gate().panel(now);
   panel.surging = state.surging(now);
   panel.cloudflare = state.cloudflare_status();
   panel
}

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   // A start that could not read the saved settings runs on the file's.
   // Looking at the page is the moment to try once more.
   if state.gate().unread() {
      let _ = tokio::time::timeout(RETRY_PATIENCE, state.gate().restore()).await;
   }
   Html(view::antiddos(&theme, &panel(&state)).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   Json(panel(&state)).into_response()
}

/// What a save did, in a sentence the page shows.
fn saved_message(settings: &Settings, lifted: bool, keys: bool) -> String {
   let mut message = if !settings.enabled {
      "Settings saved. Anti-DDoS is off: no visitor is asked to solve a check.".to_owned()
   } else if settings.everyone {
      "Settings saved. Every visitor without a pass is asked to solve a check until “Check every \
       visitor” is unticked."
         .to_owned()
   } else if !settings.automatic {
      "Settings saved. The automatic switch is off: a flooded pool does not put the check up."
         .to_owned()
   } else if settings.sustained_percent > 0 {
      format!(
         "Settings saved. The check goes up by itself at {}% over {} min, or at {}% for {} min in \
          a row.",
         settings.flood_percent,
         settings.flood_window_minutes,
         settings.sustained_percent,
         settings.sustained_minutes
      )
   } else {
      format!(
         "Settings saved. The check goes up by itself at {}% over {} min.",
         settings.flood_percent, settings.flood_window_minutes
      )
   };
   if lifted {
      message.push_str(" The check that was up for the flood has been taken down.");
   }
   if !keys {
      message.push_str(" No check can be shown until [turnstile] has its keys.");
   }
   message
}

async fn save_settings<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(input) = serde_json::from_slice::<SettingsInput>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with every settings field.",
      );
   };
   let settings = match input.validate() {
      Ok(settings) => settings,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   let lifted = match state.gate().save(settings.clone()).await {
      Ok(lifted) => lifted,
      Err(message) => return refused(StatusCode::SERVICE_UNAVAILABLE, message),
   };
   let mut message = saved_message(&settings, lifted, state.gate().keys());
   if state.cloudflare_status().configured {
      match state
         .set_cloudflare_turnstile(settings.cloudflare_turnstile)
         .await
      {
         Ok(zones) => {
            let mode = if settings.cloudflare_turnstile {
               "enabled"
            } else {
               "disabled"
            };
            message.push_str(&format!(
               " Cloudflare Edge Turnstile {mode} across {zones} zone(s)."
            ));
         },
         Err(err) => {
            return refused(
               StatusCode::BAD_GATEWAY,
               format!("Settings saved locally, but Cloudflare sync failed: {err}"),
            );
         },
      }
   }
   done(message)
}

#[derive(Deserialize)]
struct CloudflareToggleInput {
   enabled: bool,
}

async fn toggle_cloudflare<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   if !state.cloudflare_status().configured {
      return refused(
         StatusCode::BAD_REQUEST,
         "Cloudflare credentials are not configured under [cloudflare] in teapot.toml.",
      );
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(input) = serde_json::from_slice::<CloudflareToggleInput>(&body) else {
      return refused(StatusCode::BAD_REQUEST, "Expected JSON {\"enabled\": true|false}.");
   };
   if let Err(err) = state.gate().set_cloudflare_turnstile(input.enabled).await {
      return refused(StatusCode::SERVICE_UNAVAILABLE, err);
   }
   match state.set_cloudflare_turnstile(input.enabled).await {
      Ok(zones) => {
         if input.enabled {
            done(format!(
               "Cloudflare Edge Turnstile turned ON across {zones} zone(s). Search Pass holders \
                and API keys remain exempt."
            ))
         } else {
            done(format!(
               "Cloudflare Edge Turnstile turned OFF across {zones} zone(s)."
            ))
         }
      },
      Err(err) => refused(StatusCode::BAD_GATEWAY, err),
   }
}

async fn sync_cloudflare_ips<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   if !state.cloudflare_status().configured {
      return refused(
         StatusCode::BAD_REQUEST,
         "Cloudflare credentials are not configured under [cloudflare] in teapot.toml.",
      );
   }
   match state.sync_cloudflare_pass_ips().await {
      Ok(count) => done(format!(
         "Synced {count} active Search Pass whitelisted IP(s) to Cloudflare ($teapot_pass_ips)."
      )),
      Err(err) => refused(StatusCode::BAD_GATEWAY, err),
   }
}

async fn lift<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let now = pressure::now();
   let lifted = state.gate().lift(now);
   let released = state.clear_surges(now);
   let settings = state.gate().settings();
   let status = state.gate().status(now);
   // How soon either trigger can put it back: a whole window, or a whole
   // streak, of new minutes.
   let earliest = if settings.sustained_percent > 0 {
      settings
         .flood_window_minutes
         .min(settings.sustained_minutes)
   } else {
      settings.flood_window_minutes
   };
   let pinned = status.armed && settings.everyone;
   done(match (lifted || released > 0, pinned) {
      (_, true) => {
         "The readings start over, but the check stays up for every visitor: “Check every visitor” \
          is ticked. Untick it and save to take that down."
            .to_owned()
      },
      (true, false) if settings.automatic && status.armed => {
         format!(
            "The check is down. The readings start over, so it cannot go back up by itself for \
             {earliest} min."
         )
      },
      (true, false) => "The check is down.".to_owned(),
      (false, false) => "No check was up by itself. The readings start over.".to_owned(),
   })
}

async fn use_file<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.gate().use_file().await {
      Ok(changed) => {
         if state.cloudflare_status().configured {
            let cf_on = state.gate().settings().cloudflare_turnstile;
            if let Err(err) = state.set_cloudflare_turnstile(cf_on).await {
               return refused(
                  StatusCode::BAD_GATEWAY,
                  format!("Reset to configuration file, but Cloudflare sync failed: {err}"),
               );
            }
         }
         if changed {
            done("What was saved here is forgotten. The configuration file's settings are in force.")
         } else {
            done("Nothing was saved here: the configuration file's settings were already in force.")
         }
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

#[cfg(test)]
mod tests {
   use std::sync::{
      Arc,
      Mutex,
   };

   use axum::{
      body::Body,
      http::{
         Method,
         header,
      },
   };
   use serde_json::{
      Value,
      json,
   };
   use tower::ServiceExt as _;

   use super::*;
   use crate::{
      gate::tests::{
         MemStore,
         file,
         flood,
         rig,
      },
      passes::SESSION_COOKIE,
      pressure::{
         Level,
         Pressure,
      },
   };

   const ADMIN: &str = "synthetic-admin-cookie";
   const ORIGIN: &str = "https://example.test";

   #[derive(Clone)]
   struct Fixture {
      gate:    Gate,
      /// Countries held as surging, as the request path would hold them.
      surging: Arc<Mutex<Vec<String>>>,
   }

   impl Backend for Fixture {
      async fn administrator(&self, jar: &CookieJar) -> bool {
         jar.get(SESSION_COOKIE)
            .is_some_and(|cookie| cookie.value() == ADMIN)
      }

      fn origin(&self) -> String {
         ORIGIN.into()
      }

      fn theme(&self, _: &CookieJar) -> String {
         "black".into()
      }

      fn gate(&self) -> &Gate {
         &self.gate
      }

      fn surging(&self, _: i64) -> Vec<String> {
         self.surging.lock().unwrap().clone()
      }

      fn clear_surges(&self, _: i64) -> usize {
         let mut surging = self.surging.lock().unwrap();
         let held = surging.len();
         surging.clear();
         held
      }

      fn cloudflare_status(&self) -> crate::cloudflare::EdgeStatus {
         crate::cloudflare::EdgeStatus::default()
      }

      async fn set_cloudflare_turnstile(&self, _: bool) -> Result<usize, String> {
         Ok(0)
      }

      async fn sync_cloudflare_pass_ips(&self) -> Result<usize, String> {
         Ok(0)
      }
   }

   struct Site {
      app:      Router,
      gate:     Gate,
      store:    Arc<MemStore>,
      pressure: Arc<Pressure>,
      surging:  Arc<Mutex<Vec<String>>>,
   }

   /// The gate on the configuration file's settings, with nothing saved.
   fn site() -> Site {
      let (gate, store, pressure) = rig(MemStore::default());
      let surging = Arc::new(Mutex::new(Vec::new()));
      let app = routes::<Fixture>().with_state(Fixture {
         gate:    gate.clone(),
         surging: Arc::clone(&surging),
      });
      Site {
         app,
         gate,
         store,
         pressure,
         surging,
      }
   }

   fn call(method: Method, path: &str, session: Option<&str>, origin: &str, body: &str) -> Request {
      let mut request = Request::builder()
         .method(method)
         .uri(path)
         .header(header::CONTENT_TYPE, "application/json")
         .header(header::ORIGIN, origin);
      if let Some(session) = session {
         request = request.header(header::COOKIE, format!("{SESSION_COOKIE}={session}"));
      }
      request.body(Body::from(body.to_owned())).unwrap()
   }

   async fn text(response: Response) -> String {
      String::from_utf8(
         to_bytes(response.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
      )
      .unwrap()
   }

   async fn message(response: Response) -> String {
      let answer: Value = serde_json::from_str(&text(response).await).unwrap();
      assert_eq!(answer["ok"], true);
      answer["message"].as_str().unwrap().to_owned()
   }

   /// The form as the page posts it, filled in with the file's settings.
   fn form() -> Value {
      json!({
         "enabled": true, "automatic": true, "everyone": false, "flood_percent": 99,
         "flood_window_minutes": 15, "flood_hold_minutes": 15, "sustained_percent": 0,
         "sustained_minutes": 5, "pass_minutes": 60, "surge_per_minute": 300,
         "blocked_asns": "", "watched_countries": ""
      })
   }

   const POSTS: [&str; 3] = [
      "/admin/stats/antiddos/settings",
      "/admin/stats/antiddos/lift",
      "/admin/stats/antiddos/reset",
   ];

   #[tokio::test]
   async fn only_the_administrator_on_this_site_can_change_or_lift_anything() {
      let site = site();
      let now = pressure::now();
      flood(&site.pressure, now);
      let mut off = form();
      off["enabled"] = json!(false);
      let off = off.to_string();
      for path in POSTS {
         for (session, origin) in [
            (None, ORIGIN),
            (Some("ordinary-pass-holder"), ORIGIN),
            (Some(ADMIN), "https://other.example.test"),
            (Some(ADMIN), "null"),
         ] {
            let response = site
               .app
               .clone()
               .oneshot(call(Method::POST, path, session, origin, &off))
               .await
               .unwrap();
            assert_eq!(
               response.status(),
               StatusCode::FORBIDDEN,
               "{path} as {session:?} from {origin}"
            );
         }
      }
      for session in [None, Some("ordinary-pass-holder")] {
         let response = site
            .app
            .clone()
            .oneshot(call(
               Method::GET,
               "/admin/stats/antiddos/data",
               session,
               ORIGIN,
               "",
            ))
            .await
            .unwrap();
         assert_eq!(response.status(), StatusCode::FORBIDDEN);
         assert!(text(response).await.is_empty());
         // The page itself asks them to sign in, and shows nothing.
         let response = site
            .app
            .clone()
            .oneshot(call(
               Method::GET,
               "/admin/stats/antiddos",
               session,
               ORIGIN,
               "",
            ))
            .await
            .unwrap();
         assert_eq!(response.status(), StatusCode::FORBIDDEN);
         let page = text(response).await;
         assert!(page.contains("Administrator sign-in required"));
         assert!(!page.contains("stats-antiddos") && !page.contains("gate-save"));
      }
      // The gate is still on, the check is still up, and nothing was saved.
      assert_eq!(*site.gate.settings(), file());
      assert_eq!(site.pressure.level(now), Level::Flooding);
      assert!(site.store.row().is_none());
   }

   #[tokio::test]
   async fn the_administrator_reads_the_page_and_the_same_figures_as_json() {
      let site = site();
      *site.surging.lock().unwrap() = vec!["SG".to_owned()];
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::GET,
            "/admin/stats/antiddos/data",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let panel: Value = serde_json::from_str(&text(response).await).unwrap();
      assert_eq!(panel["state"], "Calm");
      assert_eq!(panel["tone"], "ok");
      assert_eq!(panel["keys"], true);
      assert_eq!(panel["saved_at"], Value::Null);
      assert_eq!(panel["surging"], json!(["SG"]));
      assert_eq!(panel["settings"]["floodPercent"], 99);
      assert_eq!(panel["settings"]["floodWindowMinutes"], 15);
      assert_eq!(panel["file"]["enabled"], true);
      assert_eq!(panel["status"]["armed"], true);
      assert_eq!(panel["status"]["checking_everyone"], false);
      assert_eq!(panel["status"]["pressure"]["window_minutes"], 15);

      let response = site
         .app
         .oneshot(call(
            Method::GET,
            "/admin/stats/antiddos",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let page = text(response).await;
      assert!(page.contains("data-page=\"antiddos\""));
      assert!(page.contains("id=\"stats-antiddos\""));
      assert!(page.contains("Anti-DDoS on"));
      assert!(page.contains("asked to solve a check: SG."));
      assert!(page.contains("data-gate=\"flood_percent\" value=\"99\""));
   }

   #[tokio::test]
   async fn settings_are_saved_whole_or_refused_with_the_reason() {
      let site = site();
      let post = |body: String| {
         site.app.clone().oneshot(call(
            Method::POST,
            "/admin/stats/antiddos/settings",
            Some(ADMIN),
            ORIGIN,
            &body,
         ))
      };

      let mut bad = form();
      bad["flood_percent"] = json!(0);
      let response = post(bad.to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      assert_eq!(
         text(response).await,
         "The flood share must be between 1 and 100."
      );
      let mut bad = form();
      bad["blocked_asns"] = json!("132203, tencent");
      let response = post(bad.to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      assert!(
         text(response)
            .await
            .contains("\"tencent\" is not a network number")
      );

      let mut missing = form();
      missing.as_object_mut().unwrap().remove("automatic");
      let mut typed = form();
      typed["blocked_asns"] = json!([132_203]);
      for body in [
         missing.to_string(),
         typed.to_string(),
         "{}".to_owned(),
         "not json".to_owned(),
      ] {
         let response = post(body).await.unwrap();
         assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      }
      let response = post("x".repeat(MAX_JSON_BYTES + 1)).await.unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      // None of that changed anything.
      assert_eq!(*site.gate.settings(), file());
      assert!(site.store.row().is_none());

      // The window made shorter and a network listed: in force at once.
      let mut changed = form();
      changed["flood_percent"] = json!(60);
      changed["flood_window_minutes"] = json!(5);
      changed["sustained_percent"] = json!(3);
      changed["blocked_asns"] = json!("AS132203");
      changed["watched_countries"] = json!("sg, de");
      let response = post(changed.to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(
         message(response).await,
         "Settings saved. The check goes up by itself at 60% over 5 min, or at 3% for 5 min in a \
          row."
      );
      let settings = site.gate.settings();
      assert_eq!(settings.flood_percent, 60);
      assert_eq!(settings.blocked_asns, [132_203]);
      assert_eq!(settings.watched_countries, ["SG", "DE"]);
      assert_eq!(site.pressure.window_minutes(), 5);
      assert_eq!(site.pressure.limits().percent, 60);
      assert_eq!(site.store.row().unwrap().0["floodPercent"], 60);

      // A store that does not answer: said, and nothing is changed.
      site.store.fail(true);
      let response = post(form().to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
      assert!(text(response).await.contains("Nothing was changed"));
      assert_eq!(site.gate.settings().flood_percent, 60);
   }

   #[tokio::test]
   async fn anti_ddos_is_switched_off_and_on_again_without_a_restart() {
      let site = site();
      let now = pressure::now();
      flood(&site.pressure, now);
      assert!(site.gate.status(now).checking_everyone);
      let post = |body: Value| {
         site.app.clone().oneshot(call(
            Method::POST,
            "/admin/stats/antiddos/settings",
            Some(ADMIN),
            ORIGIN,
            &body.to_string(),
         ))
      };

      let mut off = form();
      off["enabled"] = json!(false);
      let response = post(off).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(
         message(response).await,
         "Settings saved. Anti-DDoS is off: no visitor is asked to solve a check. The check that \
          was up for the flood has been taken down."
      );
      assert!(!site.gate.settings().enabled);
      let status = site.gate.status(now);
      assert!(!status.armed && !status.checking_everyone);
      assert_eq!(site.pressure.level(now), Level::Calm);
      // Off, a flood that goes on is read and nothing is raised.
      site.pressure.observe(1_000, 1_000, now + 60);
      assert_eq!(site.pressure.level(now + 60), Level::Calm);

      let mut manual = form();
      manual["automatic"] = json!(false);
      assert_eq!(
         message(post(manual).await.unwrap()).await,
         "Settings saved. The automatic switch is off: a flooded pool does not put the check up."
      );
      let mut pinned = form();
      pinned["everyone"] = json!(true);
      assert!(
         message(post(pinned).await.unwrap())
            .await
            .contains("Every visitor without a pass is asked")
      );
      assert!(site.gate.status(now).checking_everyone);

      assert_eq!(
         message(post(form()).await.unwrap()).await,
         "Settings saved. The check goes up by itself at 99% over 15 min."
      );
      assert_eq!(*site.gate.settings(), file());
      assert!(site.pressure.limits().automatic);
   }

   #[tokio::test]
   async fn a_check_that_is_up_is_lifted_without_a_restart() {
      let site = site();
      let now = pressure::now();
      let lift = || {
         site.app.clone().oneshot(call(
            Method::POST,
            "/admin/stats/antiddos/lift",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
      };

      // Nothing is up.
      assert_eq!(
         message(lift().await.unwrap()).await,
         "No check was up by itself. The readings start over."
      );

      flood(&site.pressure, now);
      *site.surging.lock().unwrap() = vec!["SG".to_owned()];
      assert!(site.gate.status(now).checking_everyone);
      let response = lift().await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(
         message(response).await,
         "The check is down. The readings start over, so it cannot go back up by itself for 15 \
          min."
      );
      assert_eq!(site.pressure.level(now), Level::Calm);
      assert!(!site.gate.status(now).checking_everyone);
      assert!(site.surging.lock().unwrap().is_empty());
      // No setting was touched and nothing was written.
      assert_eq!(*site.gate.settings(), file());
      assert!(site.store.row().is_none());

      // A country alone, with the automatic switch off.
      let mut manual = form();
      manual["automatic"] = json!(false);
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/antiddos/settings",
            Some(ADMIN),
            ORIGIN,
            &manual.to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      *site.surging.lock().unwrap() = vec!["DE".to_owned()];
      assert_eq!(message(lift().await.unwrap()).await, "The check is down.");

      // Pinned up by hand, a lift is not what takes it down, and says so.
      let mut pinned = form();
      pinned["everyone"] = json!(true);
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/antiddos/settings",
            Some(ADMIN),
            ORIGIN,
            &pinned.to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert!(
         message(lift().await.unwrap())
            .await
            .contains("the check stays up for every visitor")
      );
      assert!(site.gate.status(now).checking_everyone);
   }

   #[tokio::test]
   async fn going_back_to_the_configuration_file_forgets_what_was_saved() {
      let site = site();
      let reset = || {
         site.app.clone().oneshot(call(
            Method::POST,
            "/admin/stats/antiddos/reset",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
      };
      assert_eq!(
         message(reset().await.unwrap()).await,
         "Nothing was saved here: the configuration file's settings were already in force."
      );

      let mut off = form();
      off["enabled"] = json!(false);
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/antiddos/settings",
            Some(ADMIN),
            ORIGIN,
            &off.to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert!(!site.gate.settings().enabled);
      assert!(site.store.row().is_some());

      assert_eq!(
         message(reset().await.unwrap()).await,
         "What was saved here is forgotten. The configuration file's settings are in force."
      );
      assert_eq!(*site.gate.settings(), file());
      assert!(site.store.row().is_none());

      site.store.fail(true);
      let response = reset().await.unwrap();
      assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
   }

   #[tokio::test]
   async fn a_start_that_could_not_read_what_was_saved_tries_again_when_the_page_is_opened() {
      let store = MemStore::holding(json!({ "enabled": false }), 5);
      store.fail(true);
      let (gate, store, _) = rig(store);
      gate.restore().await;
      assert!(gate.settings().enabled && gate.unread());
      let app = routes::<Fixture>().with_state(Fixture {
         gate:    gate.clone(),
         surging: Arc::default(),
      });
      let open = || {
         app.clone().oneshot(call(
            Method::GET,
            "/admin/stats/antiddos",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
      };

      // Still not answering: the page says so, on the file's settings.
      let page = text(open().await.unwrap()).await;
      assert!(page.contains("could not be read (postgres: connection failed)"));
      assert!(page.contains("Anti-DDoS on"));

      // Answering again: what was saved is read and in force.
      store.fail(false);
      let page = text(open().await.unwrap()).await;
      assert!(!page.contains("could not be read"));
      assert!(page.contains("Anti-DDoS off"));
      assert!(!gate.settings().enabled && !gate.unread());
   }

   #[test]
   fn a_save_without_turnstile_keys_says_no_check_can_be_shown() {
      assert_eq!(
         saved_message(&file(), false, false),
         "Settings saved. The check goes up by itself at 99% over 15 min. No check can be shown \
          until [turnstile] has its keys."
      );
   }
}
