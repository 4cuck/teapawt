//! The Search pacing page, `/admin/stats/pacing`, and the administrator
//! actions on it.
//!
//! Changes take effect immediately on the live [`SessionPool`] and persist in
//! Postgres over `[searchPacing]` in `config/teapot.toml` until reset. The
//! verb each GraphQL query goes out as is set on the same page, and persists
//! the same way over `[graphqlMethods]`; so is what is done with an account
//! X keeps refusing, over `[refusedAccounts]`.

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
use serde::Serialize;

use super::import::{
   administrator,
   cross_origin,
};
use crate::{
   AppState,
   api::{
      FilterSync,
      FilterSyncInput,
      FilterSyncPanel,
      SearchCheck,
      SearchCheckInput,
      SearchCheckPanel,
      describe_filter_sync,
      describe_search_check,
   },
   config::{
      SearchPacingConfig as Settings,
      ViewPacingConfig as ViewSettings,
   },
   graphql_methods::{
      self,
      GraphqlMethods,
      MethodsInput,
      RawSearchesInput,
      SendAsInput,
   },
   refused_accounts::{
      self,
      RefusedAccounts,
      RefusedInput,
   },
   search_gate::SearchGateStatus,
   search_pacing::{
      Panel,
      SearchPacing,
      SettingsInput,
   },
   types::Prefs,
   utils::host::current_origin,
   view_pacing::{
      ViewPacing,
      ViewPanel,
      ViewSettingsInput,
   },
   views::admin_stats as view,
};

const MAX_JSON_BYTES: usize = 16 * 1024;
const RETRY_PATIENCE: Duration = Duration::from_secs(3);

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn pacing(&self) -> &SearchPacing;
   fn view_pacing(&self) -> &ViewPacing;
   fn methods(&self) -> &GraphqlMethods;
   fn refused_accounts(&self) -> &RefusedAccounts;
   fn filter_sync(&self) -> &FilterSync;
   fn pending_filter_sync(&self) -> impl Future<Output = usize> + Send;
   fn wake_filter_sync(&self);
   fn search_check(&self) -> &SearchCheck;
   fn pending_search_check(&self) -> impl Future<Output = usize> + Send;
   fn wake_search_check(&self);
   fn search_gate_status(&self) -> SearchGateStatus;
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

   fn pacing(&self) -> &SearchPacing {
      &self.search_pacing
   }

   fn view_pacing(&self) -> &ViewPacing {
      &self.view_pacing
   }

   fn methods(&self) -> &GraphqlMethods {
      &self.graphql_methods
   }

   fn refused_accounts(&self) -> &RefusedAccounts {
      &self.refused_accounts
   }

   fn filter_sync(&self) -> &FilterSync {
      self.api.filter_sync()
   }

   async fn pending_filter_sync(&self) -> usize {
      self.api.sessions.pending_filter_sync_ids().await.len()
   }

   fn wake_filter_sync(&self) {
      self.api.wake_filter_sync();
   }

   fn search_check(&self) -> &SearchCheck {
      self.api.search_check()
   }

   async fn pending_search_check(&self) -> usize {
      self.api.pending_search_check().await
   }

   fn wake_search_check(&self) {
      self.api.wake_search_check();
   }

   fn search_gate_status(&self) -> SearchGateStatus {
      self.search_gate.status()
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/pacing", get(page::<B>))
      .route("/admin/stats/pacing/data", get(data::<B>))
      .route("/admin/stats/pacing/settings", post(save_settings::<B>))
      .route("/admin/stats/pacing/reset", post(use_file::<B>))
      .route(
         "/admin/stats/pacing/view/settings",
         post(save_view_settings::<B>),
      )
      .route("/admin/stats/pacing/client", post(save_client::<B>))
      .route("/admin/stats/pacing/raw", post(save_raw::<B>))
      .route("/admin/stats/pacing/view/reset", post(use_view_file::<B>))
      .route(
         "/admin/stats/pacing/methods/settings",
         post(save_methods::<B>),
      )
      .route(
         "/admin/stats/pacing/methods/reset",
         post(use_methods_file::<B>),
      )
      .route(
         "/admin/stats/pacing/refused/settings",
         post(save_refused::<B>),
      )
      .route(
         "/admin/stats/pacing/refused/reset",
         post(use_refused_file::<B>),
      )
      .route(
         "/admin/stats/pacing/filters/settings",
         post(save_filters::<B>),
      )
      .route(
         "/admin/stats/pacing/filters/reset",
         post(reset_filters::<B>),
      )
      .route(
         "/admin/stats/pacing/filters/run",
         post(run_filters::<B>),
      )
      .route(
         "/admin/stats/pacing/search-check/settings",
         post(save_search_check::<B>),
      )
      .route(
         "/admin/stats/pacing/search-check/reset",
         post(reset_search_check::<B>),
      )
      .route(
         "/admin/stats/pacing/search-check/run",
         post(run_search_check::<B>),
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
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   state.pacing().panel(now)
}

fn view_panel<B: Backend>(state: &B) -> ViewPanel {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   state.view_pacing().panel(now)
}

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   if state.pacing().unread() {
      let _ = tokio::time::timeout(RETRY_PATIENCE, state.pacing().restore()).await;
   }
   if state.view_pacing().unread() {
      let _ = tokio::time::timeout(RETRY_PATIENCE, state.view_pacing().restore()).await;
   }
   if state.methods().unread() {
      let _ = tokio::time::timeout(RETRY_PATIENCE, state.methods().restore()).await;
   }
   if state.refused_accounts().unread() {
      let _ = tokio::time::timeout(RETRY_PATIENCE, state.refused_accounts().restore()).await;
   }
   if state.filter_sync().unread() {
      let _ = tokio::time::timeout(RETRY_PATIENCE, state.filter_sync().restore()).await;
   }
   if state.search_check().unread() {
      let _ = tokio::time::timeout(RETRY_PATIENCE, state.search_check().restore()).await;
   }
   let filter_sync_panel: FilterSyncPanel =
      state.filter_sync().panel(state.pending_filter_sync().await);
   let search_check_panel: SearchCheckPanel =
      state.search_check().panel(state.pending_search_check().await);
   Html(
      view::pacing(
         &theme,
         &panel(&state),
         &view_panel(&state),
         &state.methods().panel(),
         &state.refused_accounts().panel(),
         &filter_sync_panel,
         &search_check_panel,
         &state.search_gate_status(),
      )
      .into_string(),
   )
   .into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   Json(panel(&state)).into_response()
}

fn saved_message(settings: &Settings) -> String {
   let mode = settings.effective_request_mode().label();
   if !settings.enabled {
      return format!("Settings saved. SearchTimeline uses {mode}; pacing and daily caps are off.");
   }
   if !settings.active() {
      return format!(
         "Settings saved. SearchTimeline uses {mode}; pacing is on with both interval and daily \
          cap at 0."
      );
   }
   let mut parts = Vec::new();
   if settings.min_interval_secs > 0 {
      parts.push(format!(
         "minimum interval {} (1.0x–1.4x jitter)",
         crate::search_pacing::format_interval(settings.min_interval_secs)
      ));
   }
   if settings.daily_cap > 0 {
      parts.push(format!("{} calls/account/UTC day", settings.daily_cap));
   } else {
      parts.push("daily cap off".to_owned());
   }
   if settings.warmup_days > 0 {
      let pct = (settings.warmup_start_fraction * 100.0).round() as u32;
      parts.push(format!(
         "{}-day warm-up from {}%",
         settings.warmup_days, pct
      ));
   }
   format!(
      "Settings saved. SearchTimeline uses {mode}; pacing active: {}.",
      parts.join(", ")
   )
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
         "Expected JSON with every search pacing field.",
      );
   };
   let settings = match input.validate() {
      Ok(settings) => settings,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   match state.pacing().save(settings).await {
      Ok(()) => done(saved_message(&settings)),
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
   match state.pacing().use_file().await {
      Ok(true) => {
         done("What was saved here is forgotten. The configuration file's settings are in force.")
      },
      Ok(false) => {
         done("Nothing was saved here: the configuration file's settings were already in force.")
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

fn saved_view_message(settings: &ViewSettings) -> String {
   if !settings.enabled {
      return "View-clean pacing saved: pacing and daily caps are off.".to_owned();
   }
   if !settings.active() {
      return "View-clean pacing saved: on with both interval and daily cap at 0.".to_owned();
   }
   let mut parts = Vec::new();
   if settings.min_interval_secs > 0 {
      parts.push(format!(
         "minimum interval {} (1.0x–1.4x jitter)",
         crate::search_pacing::format_interval(settings.min_interval_secs)
      ));
   }
   if settings.daily_cap > 0 {
      parts.push(format!("{} calls/account/UTC day", settings.daily_cap));
   } else {
      parts.push("daily cap off".to_owned());
   }
   if settings.warmup_days > 0 {
      let pct = (settings.warmup_start_fraction * 100.0).round() as u32;
      parts.push(format!(
         "{}-day warm-up from {}%",
         settings.warmup_days, pct
      ));
   }
   format!("View-clean pacing saved: {}.", parts.join(", "))
}

async fn save_view_settings<B: Backend>(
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
   let Ok(input) = serde_json::from_slice::<ViewSettingsInput>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with every view-clean pacing field.",
      );
   };
   let settings = match input.validate() {
      Ok(settings) => settings,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   match state.view_pacing().save(settings).await {
      Ok(()) => done(saved_view_message(&settings)),
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn use_view_file<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.view_pacing().use_file().await {
      Ok(true) => {
         done("Saved view-clean pacing forgotten. The configuration file's settings are in force.")
      },
      Ok(false) => {
         done("Nothing was saved here: [viewPacing] from the configuration file is already in force.")
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

/// Save the verb each GraphQL query goes out as. The body names the ones to
/// send as a `POST` and the ones to send both ways; every query it leaves
/// out goes out as a `GET`.
async fn save_methods<B: Backend>(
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
   let Ok(input) = serde_json::from_slice::<MethodsInput>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with \"post\" and \"both\": the names of the operations to send as POST, \
          and of the ones to send both ways.",
      );
   };
   let verbs = match input.validate() {
      Ok(verbs) => verbs,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   match state.methods().save(verbs).await {
      Ok(()) => {
         done(format!(
            "Request methods saved. {}",
            graphql_methods::describe(verbs)
         ))
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

/// Choose which of X's clients calls go out as, from the next one on.
async fn save_client<B: Backend>(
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
   let Ok(SendAsInput { send_as }) = serde_json::from_slice(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with \"sendAs\": \"web\", \"android_search\" or \"android\".",
      );
   };
   match state.methods().save_send_as(send_as).await {
      Ok(()) => done(graphql_methods::describe_client(send_as)),
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

/// Choose what raw searches are given, from the next one on.
async fn save_raw<B: Backend>(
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
   let Ok(RawSearchesInput { raw_searches }) = serde_json::from_slice(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with \"rawSearches\": \"web\", \"same\" or \"off\".",
      );
   };
   match state.methods().save_raw_searches(raw_searches).await {
      Ok(()) => {
         let send_as = state.methods().panel().send_as;
         done(graphql_methods::describe_raw(raw_searches, send_as))
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn use_methods_file<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.methods().use_file().await {
      Ok(true) => {
         done(
            "Saved request methods forgotten. [graphqlMethods] from the configuration file is in \
             force.",
         )
      },
      Ok(false) => {
         done(
            "Nothing was saved here: [graphqlMethods] from the configuration file is already in \
             force.",
         )
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

/// Save what is done with an account X keeps refusing: the longest rest,
/// and whether and where an account refused again and again is moved.
async fn save_refused<B: Backend>(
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
   let Ok(input) = serde_json::from_slice::<RefusedInput>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with every setting for refused accounts.",
      );
   };
   let settings = match input.validate() {
      Ok(settings) => settings,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   match state.refused_accounts().save(settings).await {
      Ok(()) => {
         done(format!(
            "Settings saved. {}",
            refused_accounts::describe(&settings)
         ))
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn use_refused_file<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.refused_accounts().use_file().await {
      Ok(true) => {
         done(
            "Saved settings forgotten. [refusedAccounts] from the configuration file is in force.",
         )
      },
      Ok(false) => {
         done(
            "Nothing was saved here: [refusedAccounts] from the configuration file is already in \
             force.",
         )
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

/// Save NSFW / search-safety filter clearing intervals (residential vs other)
/// live, persist to Postgres, and wake the sync worker immediately.
async fn save_filters<B: Backend>(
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
   let Ok(input) = serde_json::from_slice::<FilterSyncInput>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with \"residential_gap_ms\" and \"non_residential_gap_ms\".",
      );
   };
   let settings = match input.validate() {
      Ok(settings) => settings,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   match state.filter_sync().save(settings).await {
      Ok(()) => {
         state.wake_filter_sync();
         done(format!(
            "NSFW filter sync pacing saved. {}",
            describe_filter_sync(settings)
         ))
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn reset_filters<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.filter_sync().reset().await {
      Ok(true) => {
         state.wake_filter_sync();
         done("NSFW filter sync pacing reset to defaults (1s residential · 3s other).")
      },
      Ok(false) => {
         done("Already using default NSFW filter sync pacing (1s residential · 3s other).")
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn run_filters<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let pending = state.pending_filter_sync().await;
   state.wake_filter_sync();
   done(format!(
      "NSFW filter sync woken ({pending} pending account(s))."
   ))
}

/// Save `search_check` verification intervals (residential vs other) live,
/// persist to Postgres, and wake the worker immediately.
async fn save_search_check<B: Backend>(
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
   let Ok(input) = serde_json::from_slice::<SearchCheckInput>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with \"residential_gap_ms\" and \"non_residential_gap_ms\".",
      );
   };
   let settings = match input.validate() {
      Ok(settings) => settings,
      Err(message) => return refused(StatusCode::BAD_REQUEST, message),
   };
   match state.search_check().save(settings).await {
      Ok(()) => {
         state.wake_search_check();
         done(format!(
            "Search verification pacing saved. {}",
            describe_search_check(settings)
         ))
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn reset_search_check<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.search_check().reset().await {
      Ok(true) => {
         state.wake_search_check();
         done("Search verification pacing reset to defaults (1s residential · 3s other).")
      },
      Ok(false) => {
         done("Already using default search verification pacing (1s residential · 3s other).")
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

async fn run_search_check<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let pending = state.pending_search_check().await;
   state.wake_search_check();
   done(format!(
      "Search verification woken ({pending} pending account(s))."
   ))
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
      api::{
         SessionPool,
         methods::{
            OPERATIONS,
            RawSearches,
            RequestMethods,
            SendAs,
            Verb,
            Verbs,
         },
      },
      config::{
         GraphqlMethodsConfig,
         RefusedAccountsConfig,
      },
      graphql_methods::tests::rig as methods_rig,
      passes::SESSION_COOKIE,
      refused_accounts::tests::{
         form as refused_form,
         rig as refused_rig,
      },
      search_pacing::tests::{
         MemStore,
         file,
         rig,
      },
      types::MoveTo,
   };

   const ADMIN: &str = "synthetic-admin-cookie";
   const ORIGIN: &str = "https://example.test";

   #[derive(Clone)]
   struct Fixture {
      pacing:       SearchPacing,
      view_pacing:  ViewPacing,
      methods:      GraphqlMethods,
      refused:      RefusedAccounts,
      filter_sync:  Arc<FilterSync>,
      search_check: Arc<SearchCheck>,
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

      fn pacing(&self) -> &SearchPacing {
         &self.pacing
      }

      fn view_pacing(&self) -> &ViewPacing {
         &self.view_pacing
      }

      fn methods(&self) -> &GraphqlMethods {
         &self.methods
      }

      fn refused_accounts(&self) -> &RefusedAccounts {
         &self.refused
      }

      fn filter_sync(&self) -> &FilterSync {
         &self.filter_sync
      }

      async fn pending_filter_sync(&self) -> usize {
         0
      }

      fn wake_filter_sync(&self) {}

      fn search_check(&self) -> &SearchCheck {
         &self.search_check
      }

      async fn pending_search_check(&self) -> usize {
         0
      }

      fn wake_search_check(&self) {}

      fn search_gate_status(&self) -> SearchGateStatus {
         SearchGateStatus {
            mode:                      crate::config::SearchGateMode::PassOnly,
            configured_mode:           crate::config::SearchGateMode::PassOnly,
            file_mode:                 crate::config::SearchGateMode::PassOnly,
            saved_at:                  None,
            store_error:               None,
            keys:                      false,
            maintenance_public_search: true,
            maintenance_cache_only:    false,
            api_maintenance:           false,
            maintenance_api_accounts:  Default::default(),
         }
      }
   }

   struct Site {
      app:           Router,
      pacing:        SearchPacing,
      store:         Arc<MemStore>,
      pool:          SessionPool,
      /// The set the API client would be reading, and where it is saved.
      methods:       RequestMethods,
      methods_store: Arc<MemStore>,
      /// The pool that rests and moves refused accounts by the settings,
      /// and where they are saved.
      refused_pool:  SessionPool,
      refused_store: Arc<MemStore>,
      filter_sync:   Arc<FilterSync>,
      search_check:  Arc<SearchCheck>,
   }

   fn site() -> Site {
      let (pacing, store, pool) = rig(MemStore::default());
      let view_pacing = ViewPacing::for_tests(ViewSettings::default(), pool.clone());
      let (methods_controller, methods_store, methods) =
         methods_rig(MemStore::default(), &GraphqlMethodsConfig::default());
      let (refused, refused_store, refused_pool) =
         refused_rig(MemStore::default(), RefusedAccountsConfig::default());
      let filter_sync = FilterSync::in_memory();
      let search_check = SearchCheck::in_memory();
      let app = routes::<Fixture>().with_state(Fixture {
         pacing: pacing.clone(),
         view_pacing,
         methods: methods_controller,
         refused,
         filter_sync: Arc::clone(&filter_sync),
         search_check: Arc::clone(&search_check),
      });
      Site {
         app,
         pacing,
         store,
         pool,
         methods,
         methods_store,
         refused_pool,
         refused_store,
         filter_sync,
         search_check,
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
         "request_mode": "both",
         "min_interval_secs": 15,
         "daily_cap": 400,
         "warmup_days": 7,
         "warmup_start_percent": 15
      })
   }

   #[tokio::test]
   async fn only_the_administrator_on_this_site_can_view_or_change_pacing() {
      let site = site();
      for path in ["/admin/stats/pacing/settings", "/admin/stats/pacing/reset"] {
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
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
         }
      }
      let response = site
         .app
         .clone()
         .oneshot(call(Method::GET, "/admin/stats/pacing", None, ORIGIN, ""))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::FORBIDDEN);
      assert!(!site.pacing.settings().enabled);
      assert!(site.store.row().is_none());
   }

   #[tokio::test]
   async fn admin_reads_saves_and_resets_search_pacing_live() {
      let site = site();

      // Default page loads disabled.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::GET,
            "/admin/stats/pacing",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let html = text(response).await;
      assert!(html.contains("data-page=\"pacing\""));
      assert!(html.contains("id=\"stats-pacing\""));
      assert!(html.contains("Pacing off"));

      // Rejects invalid bounds without changing anything.
      let mut bad = form();
      bad["warmup_start_percent"] = json!(1);
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/settings",
            Some(ADMIN),
            ORIGIN,
            &bad.to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
      assert!(!site.pool.search_pacing().enabled);

      // Valid save takes effect immediately on SessionPool and persists.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/settings",
            Some(ADMIN),
            ORIGIN,
            &form().to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let live = site.pool.search_pacing();
      assert!(live.enabled);
      assert_eq!(
         live.effective_request_mode(),
         crate::types::SearchRequestMode::Both
      );
      assert_eq!(live.min_interval_secs, 15);
      assert_eq!(live.daily_cap, 400);
      assert_eq!(live.warmup_days, 7);
      assert!(site.store.row().is_some());

      // Reset returns to config-file defaults (disabled).
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/reset",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(site.pool.search_pacing(), file());
      assert!(!site.pool.search_pacing().enabled);
      assert!(site.store.row().is_none());

      // A failing store reports 503 and leaves live settings untouched.
      site.store.fail(true);
      let response = site
         .app
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/settings",
            Some(ADMIN),
            ORIGIN,
            &form().to_string(),
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
      assert!(!site.pool.search_pacing().enabled);
   }

   #[tokio::test]
   async fn retries_unread_store_when_admin_opens_page() {
      let store = MemStore::holding(
         json!({
            "enabled": true,
            "minIntervalSecs": 20,
            "dailyCap": 0,
            "warmupDays": 7,
            "warmupStartFraction": 0.15
         }),
         5,
      );
      store.fail(true);
      let (pacing, store, pool) = rig(store);
      pacing.restore().await;
      assert!(pacing.unread());
      assert!(!pool.search_pacing().enabled);

      let view_pacing = ViewPacing::for_tests(ViewSettings::default(), pool.clone());
      // The request methods' store is down at startup too.
      let methods_store = MemStore::holding(json!({ "post": ["TweetDetail"] }), 7);
      methods_store.fail(true);
      let (methods_controller, methods_store, methods) =
         methods_rig(methods_store, &GraphqlMethodsConfig::default());
      methods_controller.restore().await;
      assert!(methods_controller.unread());
      assert_eq!(methods.verb("TweetDetail"), Verb::Get);
      // And so is the one the settings for refused accounts are kept in.
      let refused_store = MemStore::holding(json!({ "maxRestMins": 360, "moveEnabled": false }), 8);
      refused_store.fail(true);
      let (refused, refused_store, refused_pool) =
         refused_rig(refused_store, RefusedAccountsConfig::default());
      refused.restore().await;
      assert!(refused.unread());
      assert_eq!(
         refused_pool.refused_accounts(),
         RefusedAccountsConfig::default()
      );

      let app = routes::<Fixture>().with_state(Fixture {
         pacing: pacing.clone(),
         view_pacing,
         methods: methods_controller.clone(),
         refused: refused.clone(),
         filter_sync: FilterSync::in_memory(),
         search_check: SearchCheck::in_memory(),
      });
      store.fail(false);
      methods_store.fail(false);
      refused_store.fail(false);
      let response = app
         .oneshot(call(
            Method::GET,
            "/admin/stats/pacing",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let html = text(response).await;
      assert!(html.contains("Pacing on"));
      assert!(pool.search_pacing().enabled);
      assert!(!pacing.unread());
      // Opening the page read the saved request methods as well.
      assert!(!methods_controller.unread());
      assert_eq!(methods.verb("TweetDetail"), Verb::Post);
      assert!(
         html.contains("1 as POST"),
         "the saved choice is on the page"
      );
      assert!(html.contains("POST: TweetDetail."));
      // And the saved settings for refused accounts.
      assert!(!refused.unread());
      assert_eq!(refused_pool.refused_accounts().max_rest_mins, 360);
      assert!(!refused_pool.refused_accounts().move_enabled);
      assert!(html.contains("Rests up to 6 hours · no moves"));
   }

   const METHOD_PATHS: [&str; 4] = [
      "/admin/stats/pacing/methods/settings",
      "/admin/stats/pacing/methods/reset",
      "/admin/stats/pacing/client",
      "/admin/stats/pacing/raw",
   ];

   #[tokio::test]
   async fn only_the_administrator_on_this_site_can_change_request_methods() {
      let site = site();
      let body =
         json!({ "post": ["TweetDetail"], "sendAs": "android", "rawSearches": "off" }).to_string();
      for path in METHOD_PATHS {
         for (session, origin) in [
            (None, ORIGIN),
            (Some("ordinary-pass-holder"), ORIGIN),
            (Some(ADMIN), "https://other.example.test"),
            (Some(ADMIN), "null"),
         ] {
            let response = site
               .app
               .clone()
               .oneshot(call(Method::POST, path, session, origin, &body))
               .await
               .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
         }
         // The verb is changed with a POST and nothing else.
         let response = site
            .app
            .clone()
            .oneshot(call(Method::GET, path, Some(ADMIN), ORIGIN, ""))
            .await
            .unwrap();
         assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
      }
      assert_eq!(site.methods.current(), Verbs::defaults());
      assert_eq!(site.methods.send_as(), SendAs::Web);
      assert_eq!(site.methods.raw_searches(), RawSearches::Web);
      assert!(site.methods_store.row().is_none());
   }

   #[tokio::test]
   async fn admin_chooses_what_raw_searches_are_given_at_a_click() {
      let site = site();
      let post = |path: &str, body: &str| {
         site
            .app
            .clone()
            .oneshot(call(Method::POST, path, Some(ADMIN), ORIGIN, body))
      };
      let page = async || {
         let request = call(Method::GET, "/admin/stats/pacing", Some(ADMIN), ORIGIN, "");
         text(site.app.clone().oneshot(request).await.unwrap()).await
      };
      let pressed = |html: &str, choice: RawSearches| {
         let button = format!(
            r#"data-raw-searches="{}" aria-pressed="true""#,
            choice.as_str()
         );
         html.contains(&button)
      };
      assert!(pressed(&page().await, RawSearches::Web));

      let chosen = post("/admin/stats/pacing/client", r#"{"sendAs":"android"}"#).await;
      assert_eq!(chosen.unwrap().status(), StatusCode::OK);
      let still_web = "raw API searches, which still go out as the web client";
      assert!(page().await.contains(still_web));

      for choice in [RawSearches::Off, RawSearches::Same, RawSearches::Web] {
         let body = json!({ "rawSearches": choice.as_str() }).to_string();
         let response = post("/admin/stats/pacing/raw", &body).await.unwrap();
         assert_eq!(response.status(), StatusCode::OK);
         let said = text(response).await;
         assert!(
            said.contains(graphql_methods::describe_raw(choice, SendAs::Android)),
            "{said}"
         );
         assert_eq!(site.methods.raw_searches(), choice);
         let html = page().await;
         for other in RawSearches::ALL {
            assert_eq!(pressed(&html, other), other == choice);
         }
         assert_eq!(html.contains(still_web), choice == RawSearches::Web);
         // The client the other searches go out as is left alone.
         assert_eq!(site.methods.send_as(), SendAs::Android);
      }
      for wrong in [r#"{"rawSearches":"on"}"#, r#"{"sendAs":"web"}"#, "off", ""] {
         let response = post("/admin/stats/pacing/raw", wrong).await.unwrap();
         assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{wrong}");
      }
      assert_eq!(site.methods.raw_searches(), RawSearches::Web);
   }

   #[tokio::test]
   async fn admin_switches_the_client_at_a_click() {
      let site = site();
      let choose = |body: &str| {
         site.app.clone().oneshot(call(
            Method::POST,
            "/admin/stats/pacing/client",
            Some(ADMIN),
            ORIGIN,
            body,
         ))
      };
      let page = async || {
         let request = call(Method::GET, "/admin/stats/pacing", Some(ADMIN), ORIGIN, "");
         text(site.app.clone().oneshot(request).await.unwrap()).await
      };
      let pressed = |html: &str, choice: SendAs| {
         let button = format!(r#"data-send-as="{}" aria-pressed="true""#, choice.as_str());
         html.contains(&button)
      };
      assert!(pressed(&page().await, SendAs::Web));
      assert!(!page().await.contains("go out as X's Android app now"));
      for choice in [SendAs::Android, SendAs::AndroidSearch, SendAs::Web] {
         let body = json!({ "sendAs": choice.as_str() }).to_string();
         let response = choose(&body).await.unwrap();
         assert_eq!(response.status(), StatusCode::OK);
         let said = text(response).await;
         assert!(
            said.contains(graphql_methods::describe_client(choice)),
            "{said}"
         );
         assert_eq!(site.methods.send_as(), choice);
         let html = page().await;
         for other in SendAs::ALL {
            assert_eq!(pressed(&html, other), other == choice);
         }
         // The settings that are the web client's say so while they are idle.
         assert_eq!(
            html.contains("Searches go out as X's Android app now"),
            choice != SendAs::Web
         );
         assert_eq!(
            html.contains("Most of these queries go out as X's Android app now"),
            choice == SendAs::Android
         );
      }
      for wrong in [r#"{"sendAs":"iphone"}"#, r#"{"post":[]}"#, "android", ""] {
         let response = choose(wrong).await.unwrap();
         assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{wrong}");
      }
      assert_eq!(site.methods.send_as(), SendAs::Web);
   }

   #[tokio::test]
   async fn admin_saves_and_resets_request_methods_live() {
      let site = site();
      let save = |body: String| {
         site.app.clone().oneshot(call(
            Method::POST,
            METHOD_PATHS[0],
            Some(ADMIN),
            ORIGIN,
            &body,
         ))
      };

      // The page starts on the file's choice: the list timeline alone.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::GET,
            "/admin/stats/pacing",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      let html = text(response).await;
      assert!(html.contains("id=\"method-settings\""));
      assert!(html.contains("POST: ListLatestTweetsTimeline."));

      // A body that is not the form's, or names what is no operation, is
      // refused and changes nothing.
      for bad in [
         "not json".to_owned(),
         json!({ "post": "TweetDetail" }).to_string(),
         json!({ "get": ["TweetDetail"] }).to_string(),
         json!({ "post": ["TweetDetail", "SearchTimeline"] }).to_string(),
         json!({ "post": ["tweetdetail"] }).to_string(),
         json!({ "post": [], "both": "TweetDetail" }).to_string(),
         json!({ "post": [], "both": ["SearchTimeline"] }).to_string(),
      ] {
         let response = save(bad.clone()).await.unwrap();
         assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
      }
      assert_eq!(site.methods.current(), Verbs::defaults());
      assert!(site.methods_store.row().is_none());

      // A valid choice is in force for the next request and is kept.
      let response = save(
         json!({
            "post": ["TweetDetail", "UserResultByIdQuery"],
            "both": ["Retweeters", "Followers"],
         })
         .to_string(),
      )
      .await
      .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let answer: Value = serde_json::from_str(&text(response).await).unwrap();
      assert_eq!(answer["ok"], json!(true));
      let message = answer["message"].as_str().unwrap();
      assert!(
         message
            .contains("POST: UserResultByIdQuery, TweetDetail. Both ways: Followers, Retweeters."),
         "{message}"
      );
      assert_eq!(site.methods.verb("TweetDetail"), Verb::Post);
      assert_eq!(site.methods.verb("UserResultByIdQuery"), Verb::Post);
      assert_eq!(site.methods.verb("Retweeters"), Verb::Both);
      assert_eq!(site.methods.verb("Followers"), Verb::Both);
      assert_eq!(site.methods.verb("ListLatestTweetsTimeline"), Verb::Get);
      assert_eq!(
         site.methods_store.row().unwrap().0,
         json!({
            "post": ["UserResultByIdQuery", "TweetDetail"],
            "both": ["Followers", "Retweeters"],
         })
      );

      // A page loaded before a query could go out both ways sends only
      // `post`, and that is still a whole choice: here, every query a GET.
      let response = save(json!({ "post": [] }).to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(site.methods.current(), Verbs::all(Verb::Get));

      // Every query both ways.
      let every: Vec<&str> = OPERATIONS.iter().map(|operation| operation.name).collect();
      let response = save(json!({ "post": [], "both": every }).to_string())
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(site.methods.current(), Verbs::all(Verb::Both));

      // Reset goes back to the file's and forgets what was saved.
      let response = site
         .app
         .clone()
         .oneshot(call(Method::POST, METHOD_PATHS[1], Some(ADMIN), ORIGIN, ""))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(site.methods.current(), Verbs::defaults());
      assert!(site.methods_store.row().is_none());

      // A failing store reports 503 and leaves the verbs as they were.
      site.methods_store.fail(true);
      let response = save(json!({ "post": ["TweetDetail"] }).to_string())
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
      assert_eq!(site.methods.current(), Verbs::defaults());
      // Search pacing was never touched by any of it.
      assert!(!site.pacing.settings().enabled);
      assert!(site.store.row().is_none());
   }

   const REFUSED_PATHS: [&str; 2] = [
      "/admin/stats/pacing/refused/settings",
      "/admin/stats/pacing/refused/reset",
   ];

   /// Rests of six hours, and view-clean accounts to the public search pool.
   fn chosen_refused() -> RefusedAccountsConfig {
      RefusedAccountsConfig {
         max_rest_mins:  360,
         move_enabled:   true,
         move_after:     4,
         view_clean_to:  MoveTo::Search,
         search_pass_to: MoveTo::Off,
         search_to:      MoveTo::ViewClean,
         min_stay_hours: 24,
         max_per_hour:   5,
      }
   }

   #[tokio::test]
   async fn only_the_administrator_on_this_site_can_change_what_is_done_with_refused_accounts() {
      let site = site();
      let body = refused_form(&chosen_refused()).to_string();
      for path in REFUSED_PATHS {
         for (session, origin) in [
            (None, ORIGIN),
            (Some("ordinary-pass-holder"), ORIGIN),
            (Some(ADMIN), "https://other.example.test"),
            (Some(ADMIN), "null"),
         ] {
            let response = site
               .app
               .clone()
               .oneshot(call(Method::POST, path, session, origin, &body))
               .await
               .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
         }
         // They are changed with a POST and nothing else.
         let response = site
            .app
            .clone()
            .oneshot(call(Method::GET, path, Some(ADMIN), ORIGIN, ""))
            .await
            .unwrap();
         assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
      }
      assert_eq!(
         site.refused_pool.refused_accounts(),
         RefusedAccountsConfig::default()
      );
      assert!(site.refused_store.row().is_none());
   }

   #[tokio::test]
   async fn admin_saves_and_resets_what_is_done_with_refused_accounts_live() {
      let site = site();
      let save = |body: String| {
         site.app.clone().oneshot(call(
            Method::POST,
            REFUSED_PATHS[0],
            Some(ADMIN),
            ORIGIN,
            &body,
         ))
      };
      let defaults = RefusedAccountsConfig::default();

      // The page starts on the file's settings.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::GET,
            "/admin/stats/pacing",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      let html = text(response).await;
      assert!(html.contains("id=\"refused-settings\""));
      assert!(html.contains(&refused_accounts::describe(&defaults)));

      // A body that is not the form's, a number out of its range, and a
      // pool sent where it cannot go are refused and change nothing.
      let with = |field: &str, value: Value| {
         let mut body = refused_form(&chosen_refused());
         body[field] = value;
         body.to_string()
      };
      for bad in [
         "not json".to_owned(),
         json!({ "max_rest_mins": 60 }).to_string(),
         with("max_rest_mins", json!(5)),
         with("max_rest_mins", json!("long")),
         with("move_after", json!(1)),
         with("move_enabled", json!("yes")),
         with("view_clean_to", json!("view-pass")),
         with("search_pass_to", json!("search")),
         with("max_per_hour", json!(0)),
      ] {
         let response = save(bad.clone()).await.unwrap();
         assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad}");
      }
      assert_eq!(site.refused_pool.refused_accounts(), defaults);
      assert!(site.refused_store.row().is_none());

      // Valid settings are in force at the next refusal and are kept.
      let response = save(refused_form(&chosen_refused()).to_string())
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      let answer: Value = serde_json::from_str(&text(response).await).unwrap();
      assert_eq!(answer["ok"], json!(true));
      let message = answer["message"].as_str().unwrap();
      assert!(
         message.contains(
            "up to 6 hours. Refused 4 times in a row, it is moved: view-clean to search, search \
             to view-clean. At most 5 an hour, and not again for 24 hours."
         ),
         "{message}"
      );
      assert_eq!(site.refused_pool.refused_accounts(), chosen_refused());
      assert_eq!(
         site.refused_store.row().unwrap().0,
         json!({
            "maxRestMins": 360,
            "moveEnabled": true,
            "moveAfter": 4,
            "viewCleanTo": "search",
            "searchPassTo": "off",
            "searchTo": "view-clean",
            "minStayHours": 24,
            "maxMovesPerHour": 5,
         })
      );
      // The page shows them, and what the file would have.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::GET,
            "/admin/stats/pacing",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      let html = text(response).await;
      assert!(html.contains("Rests up to 6 hours · moves after 4"));
      assert!(html.contains("Configuration file: 120"));

      // Switched off, nothing is moved, and the rest stays as it is set.
      let off = RefusedAccountsConfig {
         move_enabled: false,
         ..chosen_refused()
      };
      let response = save(refused_form(&off).to_string()).await.unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert!(text(response).await.contains("No account is moved."));
      assert_eq!(site.refused_pool.refused_accounts(), off);

      // Reset goes back to the file's and forgets what was saved.
      let response = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            REFUSED_PATHS[1],
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::OK);
      assert_eq!(site.refused_pool.refused_accounts(), defaults);
      assert!(site.refused_store.row().is_none());

      // A failing store reports 503 and leaves the settings as they were.
      site.refused_store.fail(true);
      let response = save(refused_form(&chosen_refused()).to_string())
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
      assert_eq!(site.refused_pool.refused_accounts(), defaults);
      // Nothing else on the page was touched by any of it.
      assert!(!site.pacing.settings().enabled);
      assert!(site.store.row().is_none());
      assert_eq!(site.methods.current(), Verbs::defaults());
      assert!(site.methods_store.row().is_none());
   }

   #[tokio::test]
   async fn admin_saves_resets_and_triggers_filter_sync_pacing_live() {
      let site = site();
      assert_eq!(site.filter_sync.gap(true), Duration::from_secs(1));
      assert_eq!(site.filter_sync.gap(false), Duration::from_secs(3));

      // Non-admin and cross-origin rejected.
      let resp = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/filters/settings",
            None,
            ORIGIN,
            r#"{"residential_gap_ms":500,"non_residential_gap_ms":2000}"#,
         ))
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::FORBIDDEN);

      // Invalid bounds rejected.
      let resp = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/filters/settings",
            Some(ADMIN),
            ORIGIN,
            r#"{"residential_gap_ms":999999,"non_residential_gap_ms":2000}"#,
         ))
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

      // Valid save updates live gaps.
      let resp = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/filters/settings",
            Some(ADMIN),
            ORIGIN,
            r#"{"residential_gap_ms":500,"non_residential_gap_ms":2500}"#,
         ))
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::OK);
      assert_eq!(site.filter_sync.gap(true), Duration::from_millis(500));
      assert_eq!(site.filter_sync.gap(false), Duration::from_millis(2500));

      // Page renders the NSFW filter sync card and saved intervals.
      let page = text(
         site
            .app
            .clone()
            .oneshot(call(Method::GET, "/admin/stats/pacing", Some(ADMIN), ORIGIN, ""))
            .await
            .unwrap(),
      )
      .await;
      assert!(page.contains("id=\"filter-sync-settings\""));
      assert!(page.contains("0.5s"));
      assert!(page.contains("2.5s"));

      // Run trigger succeeds.
      let resp = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/filters/run",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::OK);

      // Reset restores 1s / 3s defaults.
      let resp = site
         .app
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/filters/reset",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::OK);
      assert_eq!(site.filter_sync.gap(true), Duration::from_secs(1));
      assert_eq!(site.filter_sync.gap(false), Duration::from_secs(3));
   }

   #[tokio::test]
   async fn admin_saves_resets_and_triggers_search_check_pacing_live() {
      let site = site();
      assert_eq!(site.search_check.gap(true), Duration::from_secs(1));
      assert_eq!(site.search_check.gap(false), Duration::from_secs(3));

      let resp = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/search-check/settings",
            Some(ADMIN),
            ORIGIN,
            r#"{"residential_gap_ms":500,"non_residential_gap_ms":2000}"#,
         ))
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::OK);
      assert_eq!(site.search_check.gap(true), Duration::from_millis(500));
      assert_eq!(site.search_check.gap(false), Duration::from_millis(2000));

      let page = text(
         site
            .app
            .clone()
            .oneshot(call(Method::GET, "/admin/stats/pacing", Some(ADMIN), ORIGIN, ""))
            .await
            .unwrap(),
      )
      .await;
      assert!(page.contains("id=\"search-check-settings\""));

      let resp = site
         .app
         .clone()
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/search-check/run",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::OK);

      let resp = site
         .app
         .oneshot(call(
            Method::POST,
            "/admin/stats/pacing/search-check/reset",
            Some(ADMIN),
            ORIGIN,
            "",
         ))
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::OK);
      assert_eq!(site.search_check.gap(true), Duration::from_secs(1));
      assert_eq!(site.search_check.gap(false), Duration::from_secs(3));
   }
}
