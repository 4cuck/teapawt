//! The Residential proxies page, `/admin/stats/proxies`, and the
//! administrator actions on it.
//!
//! Changes take effect immediately on search routing and persist in
//! Postgres over `[residentialProxies]` in `config/teapot.toml` until reset.
//! Provider passwords are accepted on save (blank keeps the stored one) and
//! are never rendered back.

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
   residential_proxies::{
      Panel,
      ProvidersInput,
      ResidentialProxies,
   },
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats as view,
};

const MAX_JSON_BYTES: usize = 64 * 1024;
const RETRY_PATIENCE: Duration = Duration::from_secs(3);

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn proxies(&self) -> &ResidentialProxies;
   fn tapered_accounts(&self, threshold: u32) -> usize;
   fn reconcile_signup_proxies(&self);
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

   fn proxies(&self) -> &ResidentialProxies {
      &self.residential_proxies
   }

   fn tapered_accounts(&self, threshold: u32) -> usize {
      self.api.sessions.count_tapered_search_accounts(threshold)
   }

   fn reconcile_signup_proxies(&self) {
      self.api.reconcile_residential_assignments();
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/proxies", get(page::<B>))
      .route("/admin/stats/proxies/data", get(data::<B>))
      .route("/admin/stats/proxies/settings", post(save_settings::<B>))
      .route("/admin/stats/proxies/reset", post(use_file::<B>))
      .route("/admin/stats/proxies/kick", post(kick::<B>))
      .route("/admin/stats/proxies/restore", post(restore::<B>))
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

fn panel<B: Backend>(state: &B) -> Panel {
   let mut p = state.proxies().panel();
   p.tapered_accounts = state.tapered_accounts(p.taper_after_searches);
   p
}

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   if state.proxies().unread() {
      let _ = tokio::time::timeout(RETRY_PATIENCE, state.proxies().restore()).await;
   }
   Html(view::proxies(&theme, &panel(&state)).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   Json(panel(&state)).into_response()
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
   let Ok(input) = serde_json::from_slice::<ProvidersInput>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with the residential proxy settings.",
      );
   };
   let settings = match input.validate(&state.proxies().settings()) {
      Ok(settings) => settings,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   let active = settings
      .providers
      .iter()
      .filter(|provider| provider.enabled && !provider.host.is_empty())
      .count();
   let maintain_signup = settings.maintain_signup_ip;
   let taper_after = settings.taper_after_searches;
   match state.proxies().save(settings).await {
      Ok(()) => {
         state.reconcile_signup_proxies();
         let mode_note = if maintain_signup {
            "accounts keep their signup proxy & sticky session when matching"
         } else {
            "new search accounts pick a random enabled provider"
         };
         let taper_note = if taper_after > 0 {
            format!("taper off to SOCKS5 after {taper_after} searches")
         } else {
            "taper off disabled".to_owned()
         };
         done(format!(
            "Residential proxy settings saved. {active} provider(s) configured; {mode_note}; {taper_note}."
         ))
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn use_file<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.proxies().use_file().await {
      Ok(true) => {
         state.reconcile_signup_proxies();
         done("What was saved here is forgotten. The configuration file's providers are in force.")
      },
      Ok(false) => {
         state.reconcile_signup_proxies();
         done("Nothing was saved here: the configuration file's providers were already in force.")
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

#[derive(Deserialize)]
struct ProviderAction {
   id: String,
}

async fn provider_action<B: Backend>(
   state: &B,
   jar: &CookieJar,
   request: Request,
   kick: bool,
) -> Response {
   if let Some(response) = turned_away(state, jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(action) = serde_json::from_slice::<ProviderAction>(&body) else {
      return refused(StatusCode::BAD_REQUEST, "Expected JSON with a provider id.");
   };
   if !state
      .proxies()
      .settings()
      .providers
      .iter()
      .any(|provider| provider.id == action.id)
   {
      return refused(StatusCode::NOT_FOUND, "No such provider.");
   }
   if kick {
      state
         .proxies()
         .kick_provider(&action.id, "Kicked by administrator");
      done(format!(
         "Provider {} kicked out of rotation; its accounts were rebound.",
         action.id
      ))
   } else {
      state.proxies().restore_provider(&action.id);
      state.reconcile_signup_proxies();
      done(format!("Provider {} returned to rotation.", action.id))
   }
}

async fn kick<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   provider_action(&state, &jar, request, true).await
}

async fn restore<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   provider_action(&state, &jar, request, false).await
}

#[cfg(test)]
mod tests {
   use std::sync::Arc;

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
      passes::SESSION_COOKIE,
      residential_proxies::tests::{
         MemStore,
         rig,
      },
   };

   const ADMIN: &str = "synthetic-admin-cookie";
   const ORIGIN: &str = "https://example.test";

   #[derive(Clone)]
   struct Fixture {
      proxies: ResidentialProxies,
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

      fn proxies(&self) -> &ResidentialProxies {
         &self.proxies
      }

      fn tapered_accounts(&self, _threshold: u32) -> usize {
         0
      }

      fn reconcile_signup_proxies(&self) {}
   }

   struct Site {
      app:     Router,
      proxies: ResidentialProxies,
      store:   Arc<MemStore>,
   }

   fn site() -> Site {
      let (proxies, store) = rig(MemStore::default());
      let app = routes::<Fixture>().with_state(Fixture {
         proxies: proxies.clone(),
      });
      Site {
         app,
         proxies,
         store,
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

   fn form() -> Value {
      json!({
         "enabled": true,
         "providers": [{
            "id": "iproyal",
            "name": "IPRoyal Residential",
            "kind": "iproyal",
            "enabled": true,
            "host": "geo.iproyal.com",
            "port": 12321,
            "sticky_port_max": null,
            "username": "newuser",
            "password": "",
            "country": "US",
            "state": "newyork",
            "city": "",
            "session_ttl_minutes": 0
         }]
      })
   }

   #[tokio::test]
   async fn only_the_administrator_on_this_site_can_view_or_change_proxies() {
      let site = site();
      for path in [
         "/admin/stats/proxies/settings",
         "/admin/stats/proxies/reset",
         "/admin/stats/proxies/kick",
         "/admin/stats/proxies/restore",
      ] {
         for (session, origin) in [
            (None, ORIGIN),
            (Some("ordinary-pass-holder"), ORIGIN),
            (Some(ADMIN), "https://other.example.test"),
            (Some(ADMIN), "null"),
         ] {
            let response = site
               .app
               .clone()
               .oneshot(call(
                  Method::POST,
                  path,
                  session,
                  origin,
                  &form().to_string(),
               ))
               .await
               .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
         }
      }
      let response = site
         .app
         .clone()
         .oneshot(call(Method::GET, "/admin/stats/proxies", None, ORIGIN, ""))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::FORBIDDEN);
      assert_eq!(site.proxies.settings().providers.len(), 2);
   }

   #[tokio::test]
   async fn admin_reads_saves_kicks_and_resets_providers_live() {
      let site = site();
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::GET,
            "/admin/stats/proxies",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let html = text(response).await;
      assert!(html.contains("data-page=\"proxies\""));
      assert!(html.contains("id=\"stats-proxies\""));
      assert!(!html.contains("basepass"), "password leaked: {html}");

      // Invalid provider id is rejected without changing anything.
      let mut bad = form();
      bad["providers"][0]["id"] = json!("Bad Id");
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/settings",
            Some(ADMIN),
            ORIGIN,
            &bad.to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);

      // Valid save applies live and keeps the stored password.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/settings",
            Some(ADMIN),
            ORIGIN,
            &form().to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let settings = site.proxies.settings();
      assert_eq!(settings.providers.len(), 1);
      assert_eq!(settings.providers[0].username, "newuser");
      assert_eq!(settings.providers[0].password, "basepass");

      // Saving Evomi with latency_ms = 50 applies _latency-50 immediately.
      let evomi_form = json!({
         "enabled": true,
         "providers": [{
            "id": "evomi",
            "name": "Evomi Residential",
            "kind": "evomi",
            "enabled": true,
            "host": "rp.evomi.com",
            "port": 1002,
            "sticky_port_max": null,
            "username": "evuser",
            "password": "evpass",
            "country": "US",
            "state": "",
            "city": "",
            "session_ttl_minutes": 0,
            "latency_ms": 50
         }]
      });
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/settings",
            Some(ADMIN),
            ORIGIN,
            &evomi_form.to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let ev_settings = site.proxies.settings();
      assert_eq!(ev_settings.providers[0].latency_ms, Some(50));
      let built_ev = crate::residential_proxies::build_proxy(&ev_settings.providers[0], "sess1234");
      assert_eq!(
         built_ev.password.as_deref(),
         Some("evpass_country-us_latency-50_hardsession-sess1234")
      );
      assert!(
         site.proxies
            .panel()
            .providers[0]
            .latency_ms
            == Some(50)
      );

      // Restore iproyal for the remaining kick/restore tests.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/settings",
            Some(ADMIN),
            ORIGIN,
            &json!({
               "enabled": true,
               "providers": [{
                  "id": "iproyal",
                  "name": "IPRoyal Residential",
                  "kind": "iproyal",
                  "enabled": true,
                  "host": "geo.iproyal.com",
                  "port": 12321,
                  "sticky_port_max": null,
                  "username": "newuser",
                  "password": "basepass",
                  "country": "US",
                  "state": "newyork",
                  "city": "",
                  "session_ttl_minutes": 0
               }]
            })
            .to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);

      // Kick and restore.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/kick",
            Some(ADMIN),
            ORIGIN,
            &json!({"id": "iproyal"}).to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(site.proxies.panel().providers[0].status, "kicked");
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/kick",
            Some(ADMIN),
            ORIGIN,
            &json!({"id": "nope"}).to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::NOT_FOUND);
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/restore",
            Some(ADMIN),
            ORIGIN,
            &json!({"id": "iproyal"}).to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(site.proxies.panel().providers[0].status, "active");

      // Reset returns to the configuration file (two providers).
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/reset",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(site.proxies.settings().providers.len(), 2);

      // A failing store reports 503 and leaves live settings untouched.
      site.store.fail(true);
      let response = site
         .app
         .oneshot(call(
            Method::POST,
            "/admin/stats/proxies/settings",
            Some(ADMIN),
            ORIGIN,
            &form().to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
      assert_eq!(site.proxies.settings().providers.len(), 2);
   }
}
