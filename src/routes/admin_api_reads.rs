//! Administrator panel for Search Pass API read & bandwidth usage
//! (`/admin/stats/api-reads`).
//!
//! Shows every Search Pass holder using the HTTP JSON API (`/api/*`),
//! WebSocket API (`/api/ws`), authenticated RSS feeds, and MCP/A2A agent
//! endpoints, joined with how much they paid (`pass_orders`) so resellers and
//! heavy consumers stand out immediately.

use axum::{
   Json,
   Router,
   extract::{
      Query,
      State,
   },
   http::{
      HeaderValue,
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse as _,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::import::administrator;
use crate::{
   AppState,
   pass_reads::{
      ReadsFilter,
      accounts_csv,
   },
   types::Prefs,
   views::admin_stats::{
      self as view,
      API_READS_CSV_PATH,
      API_READS_DATA_PATH,
      API_READS_PATH,
   },
};

#[derive(Default, Deserialize)]
struct PageQuery {
   #[serde(default)]
   range:     String,
   #[serde(default)]
   transport: String,
   #[serde(default)]
   sort:      String,
   #[serde(default, rename = "q")]
   query:     String,
}

impl From<PageQuery> for ReadsFilter {
   fn from(q: PageQuery) -> Self {
      Self {
         range:     q.range,
         transport: q.transport,
         sort:      q.sort,
         query:     q.query,
      }
   }
}

pub(super) fn router() -> Router<AppState> {
   Router::new()
      .route(API_READS_PATH, get(page))
      .route(API_READS_DATA_PATH, get(data))
      .route(API_READS_CSV_PATH, get(export_csv))
}

fn no_store(mut response: Response) -> Response {
   response.headers_mut().insert(
      header::CACHE_CONTROL,
      HeaderValue::from_static("private, no-store"),
   );
   response
}

async fn page(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<PageQuery>,
) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   let filter = ReadsFilter::from(query);
   let panel = state.pass_reads.panel(&filter).await;
   no_store(Html(view::api_reads(&theme, &panel).into_string()).into_response())
}

async fn data(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<PageQuery>,
) -> Response {
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let filter = ReadsFilter::from(query);
   let panel = state.pass_reads.panel(&filter).await;
   no_store(Json(panel).into_response())
}

async fn export_csv(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<PageQuery>,
) -> Response {
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let filter = ReadsFilter::from(query);
   let panel = state.pass_reads.panel(&filter).await;
   let csv = accounts_csv(&panel);
   let mut response = (
      StatusCode::OK,
      [
         (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/csv; charset=utf-8"),
         ),
         (
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"teapot-api-reads.csv\""),
         ),
      ],
      csv,
   )
      .into_response();
   response.headers_mut().insert(
      header::CACHE_CONTROL,
      HeaderValue::from_static("private, no-store"),
   );
   response
}
