//! The Android keyboxes page, `/admin/stats/keyboxes`, and the administrator
//! actions on it (submit, enable, disable, delete). The raw keybox XML holds a
//! private key: it is accepted on submit and never rendered or returned.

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
   api::attestation::Brand,
   keyboxes::{
      Imported,
      KeyboxPool,
   },
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats as view,
};

/// A keybox XML with a full certificate chain is a few KiB; leave headroom.
const MAX_JSON_BYTES: usize = 128 * 1024;

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn keyboxes(&self) -> &Arc<KeyboxPool>;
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

   fn keyboxes(&self) -> &Arc<KeyboxPool> {
      self.api.keyboxes()
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/keyboxes", get(page::<B>))
      .route("/admin/stats/keyboxes/data", get(data::<B>))
      .route("/admin/stats/keyboxes/submit", post(submit::<B>))
      .route("/admin/stats/keyboxes/enable", post(enable::<B>))
      .route("/admin/stats/keyboxes/disable", post(disable::<B>))
      .route("/admin/stats/keyboxes/delete", post(delete::<B>))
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
   Html(view::keyboxes_page(&theme, &state.keyboxes().panel()).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   Json(state.keyboxes().panel()).into_response()
}

#[derive(Deserialize)]
struct Submission {
   brand: String,
   xml:   String,
}

async fn submit<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(submission) = serde_json::from_slice::<Submission>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with a brand and keybox XML.",
      );
   };
   let Some(brand) = Brand::parse(submission.brand.trim()) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Choose a device brand from the list.",
      );
   };
   let xml = submission.xml.trim();
   if xml.is_empty() {
      return refused(
         StatusCode::BAD_REQUEST,
         "Paste an AndroidAttestation keybox XML.",
      );
   }
   match state.keyboxes().import(xml, brand).await {
      Ok(Imported::Added) => done(format!("{} keybox added.", brand.label())),
      Ok(Imported::Duplicate) => {
         refused(
            StatusCode::CONFLICT,
            "That keybox is already submitted (same certificate serial).",
         )
      },
      Err(message) => refused(StatusCode::BAD_REQUEST, message),
   }
}

#[derive(Deserialize)]
struct KeyboxAction {
   id: i64,
}

async fn keybox_action<B: Backend>(
   state: &B,
   jar: &CookieJar,
   request: Request,
) -> Result<i64, Response> {
   if let Some(response) = turned_away(state, jar, request.headers()).await {
      return Err(response);
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return Err(refused(
         StatusCode::BAD_REQUEST,
         "Could not read request body.",
      ));
   };
   let Ok(action) = serde_json::from_slice::<KeyboxAction>(&body) else {
      return Err(refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with a keybox id.",
      ));
   };
   Ok(action.id)
}

async fn enable<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match keybox_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.keyboxes().set_enabled(id, true).await {
      done("Keybox enabled.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such keybox.")
   }
}

async fn disable<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match keybox_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.keyboxes().set_enabled(id, false).await {
      done("Keybox disabled. Accounts using it now attest through another, or omit the header.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such keybox.")
   }
}

async fn delete<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match keybox_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.keyboxes().remove(id).await {
      done("Keybox deleted.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such keybox.")
   }
}
