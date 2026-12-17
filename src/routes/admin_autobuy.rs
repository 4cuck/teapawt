//! The account auto-buy page, `/admin/stats/autobuy`, and the administrator
//! actions on it.
//!
//! Every action can spend the seller wallet or change what does, so
//! each asks the same two questions before it reads its body: did the
//! request come from this site, and is the caller the administrator.

use std::{
   future::Future,
   time::Duration,
};

use axum::{
   Json,
   Router,
   body::to_bytes,
   extract::{
      Path,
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
   accounts::RecentAccount,
   autobuy::{
      AutoBuy,
      Destination,
      LineKey,
      SettingsInput,
   },
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats as view,
};

const MAX_JSON_BYTES: usize = 8 * 1024;
/// A paste of account lines is larger: up to the seller's job ceiling of
/// lines, each `username:password:2fa_secret`.
const MAX_LOGIN_BYTES: usize = 4 * 1024 * 1024;
/// How long a save or a check waits for the buyer's next look, so the page
/// that reloads after it shows the result.
const LOOK_PATIENCE: Duration = Duration::from_secs(12);
/// How long a manual purchase is waited for. Under the site's 45-second
/// request timeout; a round that takes longer finishes on its own.
const BUY_PATIENCE: Duration = Duration::from_secs(30);
/// Recently imported accounts listed on the page for inspection.
const RECENT_IMPORTS: i64 = 25;

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn autobuy(&self) -> &AutoBuy;
   /// The accounts most recently imported into the pools, newest first.
   fn recent_imports(&self) -> impl Future<Output = Vec<RecentAccount>> + Send;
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

   fn autobuy(&self) -> &AutoBuy {
      &self.autobuy
   }

   async fn recent_imports(&self) -> Vec<RecentAccount> {
      self
         .accounts
         .recent_accounts(RECENT_IMPORTS)
         .await
         .unwrap_or_default()
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/autobuy", get(page::<B>))
      .route("/admin/stats/autobuy/data", get(data::<B>))
      .route("/admin/stats/autobuy/settings", post(save_settings::<B>))
      .route("/admin/stats/autobuy/check", post(check::<B>))
      .route("/admin/stats/autobuy/buy", post(buy::<B>))
      .route(
         "/admin/stats/autobuy/products/allow",
         post(allow_product::<B>),
      )
      .route(
         "/admin/stats/autobuy/orders/{order}/dismiss",
         post(dismiss::<B>),
      )
      .route("/admin/stats/autobuy/logins", post(submit_logins::<B>))
      .route(
         "/admin/stats/autobuy/logins/{job}/cancel",
         post(cancel_login::<B>),
      )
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

async fn json_body<T: for<'de> Deserialize<'de>>(
   request: Request,
   expected: &str,
   limit: usize,
) -> Result<T, Response> {
   let Ok(body) = to_bytes(request.into_body(), limit).await else {
      return Err(refused(
         StatusCode::BAD_REQUEST,
         "Could not read request body.",
      ));
   };
   serde_json::from_slice::<T>(&body).map_err(|_| {
      refused(
         StatusCode::BAD_REQUEST,
         format!("Expected JSON {expected}."),
      )
   })
}

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   let recent = state.recent_imports().await;
   Html(view::autobuy(&theme, &state.autobuy().panel(), &recent).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   Json(state.autobuy().panel()).into_response()
}

async fn save_settings<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let input = match json_body::<SettingsInput>(
      request,
      "with every settings field",
      MAX_JSON_BYTES,
   )
   .await
   {
      Ok(input) => input,
      Err(response) => return response,
   };
   let settings = match input.validate() {
      Ok(settings) => settings,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   let enabled = settings.enabled;
   if let Err(message) = state.autobuy().save_settings(settings).await {
      return refused(StatusCode::SERVICE_UNAVAILABLE, message);
   }
   state.autobuy().check_now(LOOK_PATIENCE).await;
   done(if enabled {
      "Settings saved. Auto-buy is on."
   } else {
      "Settings saved. Auto-buy is off: nothing is ordered until it is switched on."
   })
}

async fn check<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let panel = state.autobuy().panel();
   if !panel.configured {
      return refused(StatusCode::CONFLICT, panel.headline);
   }
   if state.autobuy().check_now(LOOK_PATIENCE).await {
      done(state.autobuy().panel().headline)
   } else {
      done("Still looking. The page shows the result once it is in.")
   }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuyRequest {
   quantity:    u32,
   #[serde(default)]
   destination: Option<String>,
}

async fn buy<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let wanted = match json_body::<BuyRequest>(
      request,
      r#"{"quantity": <accounts>, "destination": "search" | "view" (optional)}"#,
      MAX_JSON_BYTES,
   )
   .await
   {
      Ok(wanted) => wanted,
      Err(response) => return response,
   };
   let destination = match wanted.destination.as_deref() {
      None => None,
      Some(raw) => match Destination::parse(raw) {
         Some(dest) => Some(dest),
         None => {
            return refused(
               StatusCode::BAD_REQUEST,
               "Destination must be \"search\" or \"view\".",
            );
         },
      },
   };
   match state
      .autobuy()
      .buy_now_for(wanted.quantity, destination, BUY_PATIENCE)
      .await
   {
      Ok(true) => {
         let panel = state.autobuy().panel();
         done(
            panel
               .last_round
               .map_or(panel.headline, |(_, summary)| summary),
         )
      },
      Ok(false) => done("The purchase is still running. The orders table shows it as it goes."),
      Err(message) => refused(StatusCode::BAD_REQUEST, message),
   }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProductRequest {
   platform:     String,
   format_label: String,
   parse_type:   String,
}

async fn allow_product<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let product = match json_body::<ProductRequest>(
      request,
      r#"{"platform", "format_label", "parse_type"}"#,
      MAX_JSON_BYTES,
   )
   .await
   {
      Ok(product) => product,
      Err(response) => return response,
   };
   let line = LineKey::new(
      &product.platform,
      &product.format_label,
      &product.parse_type,
   );
   match state.autobuy().allow_product(&line).await {
      Ok(true) => {
         state.autobuy().check_now(LOOK_PATIENCE).await;
         done("Allowed again. Its next order is a trial.")
      },
      Ok(false) => refused(StatusCode::NOT_FOUND, "That product is not blocked."),
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn dismiss<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   Path(order): Path<i64>,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.autobuy().dismiss(order).await {
      Ok(true) => {
         state.autobuy().check_now(LOOK_PATIENCE).await;
         done(format!("Order #{order} dismissed. Buying can go on."))
      },
      Ok(false) => {
         refused(
            StatusCode::NOT_FOUND,
            "That order is not waiting on an operator.",
         )
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoginRequest {
   accounts:    String,
   #[serde(default)]
   destination: Option<String>,
}

async fn submit_logins<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let input = match json_body::<LoginRequest>(
      request,
      r#"{"accounts": "username:password:2fa_secret, one per line", "destination": "search" | "view" (optional)}"#,
      MAX_LOGIN_BYTES,
   )
   .await
   {
      Ok(input) => input,
      Err(response) => return response,
   };
   let destination = match input.destination.as_deref() {
      None => None,
      Some(raw) => match Destination::parse(raw) {
         Some(dest) => Some(dest),
         None => {
            return refused(
               StatusCode::BAD_REQUEST,
               "Destination must be \"search\" or \"view\".",
            );
         },
      },
   };
   match state
      .autobuy()
      .submit_logins_for(&input.accounts, destination, BUY_PATIENCE)
      .await
   {
      Ok(message) => done(message),
      Err(message) => refused(StatusCode::BAD_REQUEST, message),
   }
}

async fn cancel_login<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   Path(job): Path<i64>,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.autobuy().cancel_login(job).await {
      Ok(true) => {
         state.autobuy().check_now(LOOK_PATIENCE).await;
         done(format!(
            "Cancelling job #{job}. The seller is told on the next look."
         ))
      },
      Ok(false) => {
         refused(
            StatusCode::NOT_FOUND,
            "That job is not running, so there is nothing to cancel.",
         )
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

#[cfg(test)]
mod tests {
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
      autobuy::tests::{
         FakeSeller,
         MemLedger,
         Rig,
      },
      passes::SESSION_COOKIE,
   };

   const ADMIN: &str = "synthetic-admin-cookie";
   const ORIGIN: &str = "https://example.test";

   #[derive(Clone)]
   struct Fixture {
      autobuy: AutoBuy,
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

      fn autobuy(&self) -> &AutoBuy {
         &self.autobuy
      }

      async fn recent_imports(&self) -> Vec<RecentAccount> {
         vec![RecentAccount {
            id:       4035,
            username: "freshlyimported".to_owned(),
            kind:     crate::types::SessionKind::Cookie,
            pool:     "search-pass".to_owned(),
            has_ct0:  true,
         }]
      }
   }

   /// A running buyer with 500 proven accounts on sale and the pools low,
   /// switched off so only what a test asks for is bought.
   async fn site() -> (
      Router,
      AutoBuy,
      std::sync::Arc<FakeSeller>,
      std::sync::Arc<MemLedger>,
   ) {
      let (rig, _) = Rig::stocked();
      rig.ledger.store(crate::autobuy::Settings {
         enabled: false,
         sustain_minutes: 0,
         ..crate::autobuy::Settings::default()
      });
      let seller = std::sync::Arc::clone(&rig.seller);
      let ledger = std::sync::Arc::clone(&rig.ledger);
      let autobuy = rig.run();
      assert!(autobuy.check_now(Duration::from_secs(10)).await);
      let app = routes::<Fixture>().with_state(Fixture {
         autobuy: autobuy.clone(),
      });
      (app, autobuy, seller, ledger)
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

   fn form(enabled: bool) -> Value {
      json!({
         "enabled": enabled, "threshold_per_minute": 2000, "target_per_minute": 2300,
         "sustain_minutes": 0, "cooldown_minutes": 5, "check_seconds": 60, "min_order": 25,
         "max_order": 500, "trial_order": 10, "max_unit_price_usd": 0.05,
         "daily_budget_usd": 20, "reserve_usd": 0, "low_balance_usd": 5,
         "public_share_percent": 3, "platforms": ["web", "android", "ios"],
         "product_filter": "", "coupon_code": ""
      })
   }

   const POSTS: [(&str, &str); 7] = [
      ("/admin/stats/autobuy/settings", ""),
      ("/admin/stats/autobuy/check", ""),
      ("/admin/stats/autobuy/buy", r#"{"quantity":100}"#),
      (
         "/admin/stats/autobuy/products/allow",
         r#"{"platform":"web","format_label":"v2","parse_type":"login:pass:mail:auth_token:ct0:2fa"}"#,
      ),
      ("/admin/stats/autobuy/orders/1/dismiss", ""),
      (
         "/admin/stats/autobuy/logins",
         r#"{"accounts":"user:pass:JBSWY3DPEHPK3PXP"}"#,
      ),
      ("/admin/stats/autobuy/logins/1/cancel", ""),
   ];

   #[tokio::test]
   async fn only_the_administrator_on_this_site_can_spend_or_change_anything() {
      let (app, autobuy, seller, ledger) = site().await;
      let on = form(true).to_string();
      for (path, body) in POSTS {
         let body = if body.is_empty() { on.as_str() } else { body };
         for (session, origin) in [
            (None, ORIGIN),
            (Some("ordinary-pass-holder"), ORIGIN),
            (Some(ADMIN), "https://other.example.test"),
            (Some(ADMIN), "null"),
         ] {
            let response = app
               .clone()
               .oneshot(call(Method::POST, path, session, origin, body))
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
         let response = app
            .clone()
            .oneshot(call(
               Method::GET,
               "/admin/stats/autobuy/data",
               session,
               ORIGIN,
               "",
            ))
            .await
            .unwrap();
         assert_eq!(response.status(), StatusCode::FORBIDDEN);
         assert!(text(response).await.is_empty());
         // The page itself asks them to sign in, and shows nothing.
         let response = app
            .clone()
            .oneshot(call(
               Method::GET,
               "/admin/stats/autobuy",
               session,
               ORIGIN,
               "",
            ))
            .await
            .unwrap();
         assert_eq!(response.status(), StatusCode::FORBIDDEN);
         let page = text(response).await;
         assert!(page.contains("Administrator sign-in required"));
         assert!(!page.contains("stats-autobuy") && !page.contains("$32.80"));
      }
      // Nothing was bought, and it is still switched off.
      assert_eq!(seller.order_calls(), 0);
      assert!(ledger.orders().is_empty());
      assert!(!autobuy.panel().settings.enabled);
   }

   #[tokio::test]
   async fn the_administrator_reads_the_panel_without_any_secret_in_it() {
      let (app, ..) = site().await;
      let response = app
         .oneshot(call(
            Method::GET,
            "/admin/stats/autobuy/data",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let body = text(response).await;
      let panel: Value = serde_json::from_str(&body).unwrap();
      assert_eq!(panel["state"], "Off");
      assert_eq!(panel["seller"]["balance_usd"], 32.8);
      assert_eq!(panel["seller"]["key_id"], "0000...ffff");
      assert_eq!(panel["settings"]["threshold_per_minute"], 2000);
      for secret in ["api_key", "idempotency", "request_body", "delivery\""] {
         assert!(!body.contains(secret), "{secret}");
      }

      let (app, ..) = site().await;
      let response = app
         .oneshot(call(
            Method::GET,
            "/admin/stats/autobuy",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let page = text(response).await;
      assert!(page.contains("data-page=\"autobuy\""));
      assert!(page.contains("id=\"stats-autobuy\""));
      assert!(page.contains("<dt>Wallet balance</dt><dd>$32.80</dd>"));
      assert!(page.contains("Auto-buy off"));
      // Recently imported accounts are listed with an inspect link.
      assert!(page.contains("Recently imported accounts (latest 1)"));
      assert!(page.contains("/admin/stats/sessions/4035"));
      assert!(page.contains("@freshlyimported"));
   }

   #[tokio::test]
   async fn settings_are_saved_whole_or_refused_with_the_reason() {
      let (app, autobuy, seller, _) = site().await;
      let post = |body: String| {
         app.clone().oneshot(call(
            Method::POST,
            "/admin/stats/autobuy/settings",
            Some(ADMIN),
            ORIGIN,
            &body,
         ))
      };

      let mut bad = form(true);
      bad["target_per_minute"] = json!(1500);
      let response = post(bad.to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      assert!(text(response).await.contains("refill target"));

      let mut missing = form(true);
      missing.as_object_mut().unwrap().remove("daily_budget_usd");
      for body in [missing.to_string(), "{}".to_owned(), "not json".to_owned()] {
         let response = post(body).await.unwrap();
         assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      }
      let response = post("x".repeat(MAX_JSON_BYTES + 1)).await.unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      // None of that changed anything.
      assert!(!autobuy.panel().settings.enabled);
      assert_eq!(seller.order_calls(), 0);

      let mut changed = form(false);
      changed["threshold_per_minute"] = json!(1800);
      changed["public_share_percent"] = json!(2.5);
      changed["platforms"] = json!(["web"]);
      changed["coupon_code"] = json!("SAVE10");
      let response = post(changed.to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let answer: Value = serde_json::from_str(&text(response).await).unwrap();
      assert_eq!(answer["ok"], true);
      assert!(
         answer["message"]
            .as_str()
            .unwrap()
            .contains("Auto-buy is off")
      );
      let settings = autobuy.panel().settings;
      assert_eq!(settings.threshold_per_minute, 1800);
      assert!((settings.public_share_percent - 2.5).abs() < f64::EPSILON);
      assert_eq!(settings.platforms, ["web"]);
      assert_eq!(settings.coupon_code, "SAVE10");
      assert_eq!(seller.order_calls(), 0);

      // Switched on, the look that follows the save buys.
      let response = post(form(true).to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert!(text(response).await.contains("Auto-buy is on"));
      assert_eq!(seller.charges(), 1);
      assert_eq!(autobuy.panel().state, "Bought");
   }

   #[tokio::test]
   async fn a_purchase_by_hand_reports_what_it_bought() {
      let (app, _, seller, ledger) = site().await;
      let post = |path: &'static str, body: &'static str| {
         app.clone()
            .oneshot(call(Method::POST, path, Some(ADMIN), ORIGIN, body))
      };
      for body in [
         r#"{"quantity":0}"#,
         r#"{"quantity":5001}"#,
         r#"{"quantity":-3}"#,
         r#"{}"#,
         "",
      ] {
         let response = post("/admin/stats/autobuy/buy", body).await.unwrap();
         assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
      }
      assert_eq!(seller.order_calls(), 0);

      let response = post("/admin/stats/autobuy/buy", r#"{"quantity":100}"#)
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let answer: Value = serde_json::from_str(&text(response).await).unwrap();
      assert_eq!(
         answer["message"],
         "Manual buy: 100 new accounts for $2.00 in 1 order (3 public, 97 search-pass)."
      );
      assert_eq!(seller.charges(), 1);
      assert_eq!(ledger.orders().len(), 1);

      let response = post("/admin/stats/autobuy/check", "").await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);

      // Nothing is blocked and no order waits on anyone.
      let response = post(
         "/admin/stats/autobuy/products/allow",
         r#"{"platform":"web","format_label":"nope","parse_type":"x"}"#,
      )
      .await
      .unwrap();
      assert_eq!(response.status(), StatusCode::NOT_FOUND);
      let response = post("/admin/stats/autobuy/orders/1/dismiss", "")
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::NOT_FOUND);
      let response = post("/admin/stats/autobuy/orders/abc/dismiss", "")
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      assert_eq!(seller.charges(), 1);
   }

   #[tokio::test]
   async fn an_x_login_job_is_submitted_signed_in_and_imported() {
      let (app, autobuy, ..) = site().await;
      let post = |path: &'static str, body: String| {
         app.clone()
            .oneshot(call(Method::POST, path, Some(ADMIN), ORIGIN, &body))
      };

      // Nothing that is not a line is rejected before any charge.
      for body in [
         r#"{"accounts":""}"#,
         r#"{"accounts":"notanaccount\nalso-not"}"#,
         r#"{"wrong":"field"}"#,
         "not json".to_owned().as_str(),
      ]
      .map(str::to_owned)
      {
         let response = post("/admin/stats/autobuy/logins", body.clone())
            .await
            .unwrap();
         assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
      }

      // Three real lines: signed in and split 3% public, 97% search-pass (so
      // all three land in search-pass at this small size).
      let lines = "a:pass:JBSWY3DPEHPK3PXP\nb:pass:JBSWY3DPEHPK3PXP\nc:pass:JBSWY3DPEHPK3PXP";
      let response = post(
         "/admin/stats/autobuy/logins",
         serde_json::json!({ "accounts": lines }).to_string(),
      )
      .await
      .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert!(text(response).await.contains("Signing in 3 accounts"));

      // The look that the submit waited for has signed them in and imported
      // them; the panel shows the job without any secret.
      let panel = autobuy.panel();
      assert_eq!(panel.login.totals.accounts, 3);
      let job = &panel.login.jobs[0];
      assert_eq!(job.success, 3);
      assert_eq!(job.job_id.is_empty(), false);

      let response = app
         .oneshot(call(
            Method::GET,
            "/admin/stats/autobuy/data",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      let body = text(response).await;
      for secret in ["JBSWY3DPEHPK3PXP", "idempotency", "\"lines\"", "a:pass"] {
         assert!(!body.contains(secret), "{secret}");
      }
   }

   #[tokio::test]
   async fn cancelling_a_login_job_that_is_not_running_is_a_not_found() {
      let (app, ..) = site().await;
      let response = app
         .oneshot(call(
            Method::POST,
            "/admin/stats/autobuy/logins/999/cancel",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::NOT_FOUND);
   }
}
