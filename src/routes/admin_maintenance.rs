//! Administrator controls for public browser search and customer API approvals.

use std::time::Duration;

use axum::{
   Form,
   Router,
   extract::{
      Query,
      State,
   },
   http::{
      HeaderMap,
      HeaderValue,
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse as _,
      Redirect,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::import::{
   administrator,
   cross_origin,
};
use crate::{
   AppState,
   config::SearchGateMode,
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats::{
      self as view,
      DegradedSearchPanel,
      MAINTENANCE_PATH,
      MaintenancePage,
   },
};

const PAGE_SIZE: i64 = 40;
const MAX_SEARCH_CHARS: usize = 254;
/// How long the page waits for the degraded search call log.
const STATS_PATIENCE: Duration = Duration::from_secs(3);

#[derive(Default, Deserialize)]
struct DirectoryQuery {
   q:      Option<String>,
   page:   Option<u32>,
   notice: Option<String>,
}

impl DirectoryQuery {
   fn filter(&self) -> String {
      self
         .q
         .as_deref()
         .unwrap_or("")
         .trim()
         .chars()
         .take(MAX_SEARCH_CHARS)
         .collect()
   }
}

#[derive(Deserialize)]
struct Update {
   action:     String,
   account_id: Option<i64>,
}

pub(super) fn router() -> Router<AppState> {
   Router::new().route(MAINTENANCE_PATH, get(page).post(update))
}

fn url(filter: &str, page: u32, notice: Option<&str>) -> String {
   let mut params = form_urlencoded::Serializer::new(String::new());
   if !filter.is_empty() {
      params.append_pair("q", filter);
   }
   if page > 1 {
      params.append_pair("page", &page.to_string());
   }
   if let Some(notice) = notice {
      params.append_pair("notice", notice);
   }
   let query = params.finish();
   if query.is_empty() {
      MAINTENANCE_PATH.to_owned()
   } else {
      format!("{MAINTENANCE_PATH}?{query}")
   }
}

fn notice(value: Option<&str>) -> Option<&'static str> {
   match value {
      Some("activated") => Some("Configurable search maintenance is active."),
      Some("public_on") => Some("Public browser search is allowed during maintenance."),
      Some("public_off") => Some("Public browser search is blocked during maintenance."),
      Some("cache_on") => {
         Some("Degraded search is on: free searches use the cache and community fallback.")
      },
      Some("cache_off") => Some("Degraded search is off: free searches use live search."),
      Some("approved") => {
         Some("Approved HTTP and WebSocket search during configurable maintenance.")
      },
      Some("revoked") => Some("Revoked HTTP and WebSocket search during configurable maintenance."),
      _ => None,
   }
}

/// Which accounts the degraded search endpoints were asked of, from the
/// pool's own record and from the call log, each checked against the pool.
///
/// The call log is telemetry: the page is shown without it when the
/// statistics database is slow or away.
async fn degraded_search(state: &AppState) -> DegradedSearchPanel {
   let sessions = &state.api.sessions;
   let audit = sessions.degraded_search_audit();
   let report = match &state.stats {
      Some(stats) => {
         match tokio::time::timeout(STATS_PATIENCE, stats.degraded_search_report()).await {
            Ok(Ok(report)) => Some(report),
            Ok(Err(err)) => {
               tracing::warn!("degraded search statistics could not be read: {err}");
               None
            },
            Err(_) => {
               tracing::warn!("degraded search statistics were not read in time");
               None
            },
         }
      },
      None => None,
   };
   let (used, marks) = report.as_ref().map_or_else(Default::default, |report| {
      let listed: Vec<i64> = report
         .accounts
         .iter()
         .map(|account| account.session_id)
         .collect();
      (
         sessions.used_accounts(&report.used_ids),
         sessions.account_marks(&listed),
      )
   });
   DegradedSearchPanel {
      audit,
      report,
      used,
      marks,
   }
}

async fn page(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<DirectoryQuery>,
) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   if state.search_gate.unread() {
      let _ = tokio::time::timeout(Duration::from_secs(3), state.search_gate.restore()).await;
   }

   let gate = state.search_gate.status();
   let approved: Vec<i64> = gate.maintenance_api_accounts.iter().copied().collect();
   let filter = query.filter();
   let page = query.page.unwrap_or(1).max(1);
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   let directory = state
      .passes
      .maintenance_customers(
         &approved,
         &filter,
         now,
         PAGE_SIZE + 1,
         i64::from(page - 1) * PAGE_SIZE,
      )
      .await;
   let mut rows = match directory {
      Ok(rows) => Some(rows),
      Err(err) => {
         tracing::warn!("maintenance customer directory could not be read: {err}");
         None
      },
   };
   let more = rows.as_mut().is_some_and(|rows| {
      let more = rows.len() > PAGE_SIZE as usize;
      rows.truncate(PAGE_SIZE as usize);
      more
   });
   let prev = (page > 1).then(|| url(&filter, page - 1, None));
   let next = more.then(|| url(&filter, page.saturating_add(1), None));
   let action_url = url(&filter, page, None);
   let degraded = degraded_search(&state).await;
   let status = if rows.is_some() {
      StatusCode::OK
   } else {
      StatusCode::SERVICE_UNAVAILABLE
   };
   // A same-origin form POST should carry its real Origin, not an opaque one.
   (
      status,
      [(
         header::REFERRER_POLICY,
         HeaderValue::from_static("same-origin"),
      )],
      Html(
         view::maintenance(&theme, &MaintenancePage {
            gate: &gate,
            degraded: &degraded,
            customers: rows.as_deref(),
            filter: &filter,
            action_url: &action_url,
            prev: prev.as_deref(),
            next: next.as_deref(),
            notice: notice(query.notice.as_deref()),
            now,
         })
         .into_string(),
      ),
   )
      .into_response()
}

async fn update(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Query(query): Query<DirectoryQuery>,
   Form(form): Form<Update>,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   let origin_present = headers.contains_key(header::ORIGIN)
      || headers
         .get("sec-fetch-site")
         .is_some_and(|value| value.as_bytes() == b"same-origin");
   if !origin_present || cross_origin(&headers, &origin) || !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }

   let result = match form.action.as_str() {
      "activate" => {
         state
            .search_gate
            .save(SearchGateMode::BrowserMaintenance)
            .await
            .map(|()| "activated")
      },
      "public_on" | "public_off" => {
         state
            .search_gate
            .set_maintenance_public_search(form.action == "public_on")
            .await
            .map(|()| form.action.as_str())
      },
      "cache_on" | "cache_off" => {
         state
            .search_gate
            .set_maintenance_cache_only(form.action == "cache_on")
            .await
            .map(|()| form.action.as_str())
      },
      "approve" | "revoke" => {
         let Some(id) = form.account_id.filter(|id| *id > 0) else {
            return (StatusCode::BAD_REQUEST, "Select a customer account.").into_response();
         };
         let allow = form.action == "approve";
         if allow && !state.passes.account_active(id) {
            return (
               StatusCode::BAD_REQUEST,
               "Only active Search Pass accounts can be approved.",
            )
               .into_response();
         }
         state
            .search_gate
            .set_maintenance_api_account(id, allow)
            .await
            .map(|()| if allow { "approved" } else { "revoked" })
      },
      _ => return (StatusCode::BAD_REQUEST, "Unknown maintenance action.").into_response(),
   };

   match result {
      Ok(note) => {
         // Approval changes sort order, so return to the first page of the filter.
         let page = if matches!(note, "approved" | "revoked") {
            1
         } else {
            query.page.unwrap_or(1)
         };
         Redirect::to(&url(&query.filter(), page, Some(note))).into_response()
      },
      Err(err) => {
         tracing::warn!("maintenance settings update failed: {err}");
         (
            StatusCode::SERVICE_UNAVAILABLE,
            "Could not save search maintenance settings. Reload the page and try again.",
         )
            .into_response()
      },
   }
}
