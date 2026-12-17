//! The Grok Plus accounts page, `/admin/stats/grok`, and the administrator
//! actions on it (retry and remove). Imports happen on `/admin/import` with
//! the Grok pool selected; this page shows outcomes and re-queues or forgets
//! accounts. Cookie values are never rendered or returned.

use std::{
   collections::HashMap,
   future::Future,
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
   grok_pool::{
      GrokPanel,
      GrokPool,
   },
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats as view,
};

const MAX_JSON_BYTES: usize = 8 * 1024;

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn grok(&self) -> &GrokPool;
   /// Live health of X accounts by id, as the scraping pool saw them during
   /// normal operation: `(suspended_or_retired, label)`. No dedicated polling —
   /// this reads the pool's current state.
   fn account_health(
      &self,
      ids: &[i64],
   ) -> impl Future<Output = HashMap<i64, (bool, String)>> + Send;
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

   fn grok(&self) -> &GrokPool {
      &self.grok_pool
   }

   async fn account_health(&self, ids: &[i64]) -> HashMap<i64, (bool, String)> {
      let states = self.api.sessions.account_states(ids).await;
      ids
         .iter()
         .map(|id| {
            let entry = match states.get(id) {
               // The account is no longer in the pool (removed/not loaded).
               None => (false, "gone".to_owned()),
               Some(state) => {
                  let label = if state.retired {
                     "retired"
                  } else if state.suspended {
                     "suspended"
                  } else if state.credentials_rejected {
                     "rejected"
                  } else if state.ct0_dead {
                     "stale ct0"
                  } else {
                     "healthy"
                  };
                  (state.suspended || state.retired, label.to_owned())
               },
            };
            (*id, entry)
         })
         .collect()
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/grok", get(page::<B>))
      .route("/admin/stats/grok/data", get(data::<B>))
      .route("/admin/stats/grok/retry", post(retry::<B>))
      .route("/admin/stats/grok/remove", post(remove::<B>))
      .route("/admin/stats/grok/export", post(export::<B>))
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

fn panel<B: Backend>(state: &B) -> GrokPanel {
   state.grok().panel()
}

/// Fill in the live suspension status of every attached X account, read from
/// the scraping pool's current state (updated as accounts are used for search)
/// rather than a periodic check.
async fn enriched_panel<B: Backend>(state: &B) -> GrokPanel {
   let mut panel = panel(state);
   let ids: Vec<i64> = panel
      .accounts
      .iter()
      .filter_map(|row| row.attached_account_id)
      .collect();
   if ids.is_empty() {
      return panel;
   }
   let health = state.account_health(&ids).await;
   let mut suspended = 0;
   for row in &mut panel.accounts {
      if let Some(id) = row.attached_account_id
         && let Some((is_suspended, label)) = health.get(&id)
      {
         row.account_suspended = *is_suspended;
         row.account_health = Some(label.clone());
         if *is_suspended {
            suspended += 1;
         }
      }
   }
   panel.attached_suspended = suspended;
   panel
}

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   Html(view::grok_accounts(&theme, &enriched_panel(&state).await).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   Json(enriched_panel(&state).await).into_response()
}

#[derive(Deserialize)]
struct AccountAction {
   id: i64,
}

async fn account_action<B: Backend>(
   state: &B,
   jar: &CookieJar,
   request: Request,
) -> Result<i64, Response> {
   if let Some(response) = turned_away(state, jar, request.headers()).await {
      return Err(response);
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return Err(refused(StatusCode::BAD_REQUEST, "Could not read request body."));
   };
   let Ok(action) = serde_json::from_slice::<AccountAction>(&body) else {
      return Err(refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with a Grok account id.",
      ));
   };
   Ok(action.id)
}

async fn retry<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match account_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.grok().retry(id).await {
      done("Grok account re-queued; the attach worker will try a fresh X account.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such Grok account.")
   }
}

async fn remove<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match account_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.grok().remove(id).await {
      done("Grok account removed.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such Grok account.")
   }
}

/// Return the account's cookies as a browser-importable JSON array, so a
/// failed account can be tested in a real browser (Cookie-Editor format). The
/// client turns this into a download.
async fn export<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match account_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   match state.grok().export(id) {
      Some((filename, cookies)) => {
         Json(serde_json::json!({
            "ok": true,
            "filename": filename,
            "cookies": cookies,
         }))
         .into_response()
      },
      None => refused(StatusCode::NOT_FOUND, "No such Grok account."),
   }
}
