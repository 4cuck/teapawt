//! The liveness page, `/admin/stats/liveness`: whether search accounts send the
//! app's idle traffic (badge polls, home refreshes, telemetry) so they look
//! like a real foregrounded app rather than a bare scraper, and how heavily.

use std::future::Future;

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
   api::liveness::Mode,
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats as view,
};

const MAX_JSON_BYTES: usize = 2 * 1024;

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn liveness(&self) -> &crate::api::liveness::Liveness;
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

   fn liveness(&self) -> &crate::api::liveness::Liveness {
      self.api.liveness()
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/liveness", get(page::<B>))
      .route("/admin/stats/liveness/data", get(data::<B>))
      .route("/admin/stats/liveness/save", post(save::<B>))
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

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   Html(view::liveness_page(&theme, &state.liveness().panel()).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   Json(state.liveness().panel()).into_response()
}

#[derive(Deserialize)]
struct Settings {
   enabled: bool,
   mode:    String,
}

async fn save<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(settings) = serde_json::from_slice::<Settings>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with \"enabled\" and \"mode\".",
      );
   };
   let mode = Mode::parse(&settings.mode);
   match state.liveness().save(settings.enabled, mode).await {
      Ok(()) => {
         let state_word = if settings.enabled { "on" } else { "off" };
         done(format!("Liveness traffic is {state_word} ({}).", mode.label()))
      },
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}
