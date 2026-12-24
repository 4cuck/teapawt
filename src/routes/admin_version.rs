//! The Android app version page, `/admin/stats/version`, and the administrator
//! action on it. X ties the app's version strings together, so a stale set is a
//! way X could tell an out-of-date client; this lets an operator update them
//! live when the app ships a release, without a rebuild.

use std::{
   future::Future,
   sync::Arc,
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
   android_version::{
      AndroidVersion,
      AppVersion,
   },
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats as view,
};

const MAX_JSON_BYTES: usize = 4 * 1024;

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn android_version(&self) -> &Arc<AppVersion>;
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

   fn android_version(&self) -> &Arc<AppVersion> {
      &self.android_version
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/version", get(page::<B>))
      .route("/admin/stats/version/data", get(data::<B>))
      .route("/admin/stats/version/save", post(save::<B>))
      .route("/admin/stats/version/reset", post(reset::<B>))
      .route("/admin/stats/version/refresh", post(refresh::<B>))
      .route("/admin/stats/version/apply-ids", post(apply_ids::<B>))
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
   Html(view::version_page(&theme, &state.android_version().panel()).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   Json(state.android_version().panel()).into_response()
}

async fn save<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(version) = serde_json::from_slice::<AndroidVersion>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with \"version\", \"build\" and \"version_code\".",
      );
   };
   match state.android_version().save(version).await {
      Ok(saved) => done(format!(
         "Accounts now present X Android {} ({}).",
         saved.version, saved.build
      )),
      Err(message) => refused(StatusCode::BAD_REQUEST, message),
   }
}

async fn reset<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.android_version().reset().await {
      Ok(()) => done("Reverted to the version compiled into this build."),
      Err(message) => refused(StatusCode::SERVICE_UNAVAILABLE, message),
   }
}

/// Ask the APK extractor for the newest app's query ids now, so the operator
/// does not wait for the next scheduled check. Downloads only when a build newer
/// than the one in force is on the mirror.
async fn refresh<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.android_version().refresh_ids(false).await {
      Ok(message) => done(message),
      Err(message) => refused(StatusCode::BAD_GATEWAY, message),
   }
}

/// Put the suggested query ids (and the release they came from, when newer) in
/// force, through the same validation and storage as a save by hand.
async fn apply_ids<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   match state.android_version().apply_suggestion().await {
      Ok(saved) => done(format!(
         "Applied the suggested query ids; accounts now present X Android {} ({}).",
         saved.version, saved.build
      )),
      Err(message) => refused(StatusCode::BAD_REQUEST, message),
   }
}
