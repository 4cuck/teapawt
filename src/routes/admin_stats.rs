use std::{
   sync::Arc,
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
      HeaderValue,
      Method,
      StatusCode,
      Uri,
      header,
   },
   middleware::Next,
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
use tokio::time::Instant;

use super::{
   anti_ddos::status as gate_status,
   import::{
      administrator,
      cross_origin,
      no_store,
   },
   search_gate::search_endpoint,
};
use crate::{
   AppState,
   accounts::AccountIdentity,
   api::{
      Resurrected,
      SafetyWrite,
      auth::{
         OutAccountEntry,
         OutBreakdown,
         OutOperationCounts,
         SEARCH_EMPTY_STREAK_ALERT,
      },
      probe::{
         ProbeMode,
         ProbeVerdict,
      },
   },
   error::{
      Error,
      Throttle,
   },
   passes::{
      PassStore,
      limits::Endpoint,
   },
   stats::{
      AccountEvent,
      MinuteBucket,
      Outcome,
      Restriction,
      SearchAccountSummary,
      StatsStore,
   },
   types::{
      AccountPool,
      Prefs,
      operation_name,
      window_key,
   },
   utils::host::current_origin,
   views::admin_stats::{
      self as view,
      Bucket,
      Dashboard,
      RestrictionCount,
      SearchAccountRow,
   },
};

const EVENT_PAGE: i64 = 50;
const OUT_PAGE_SIZE: usize = 50;
const SCAN_BATCHES: usize = 20;
const SCAN_BATCH_SIZE: i64 = 250;
/// `StatsStore::recent_account_events_filtered` clamps `limit` to 200 rows per
/// query, so any batch smaller than this has reached the end of the table.
const STORE_BATCH_CAP: usize = 200;
const MAX_JSON_BYTES: usize = 4096;
const MAX_CT0_JSON_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InvestigationQuery {
   pub kind:   Option<String>,
   pub status: Option<String>,
   pub pool:   Option<String>,
   pub q:      Option<String>,
   pub seed:   Option<String>,
   pub before: Option<i64>,
}

impl InvestigationQuery {
   pub(crate) fn from_uri(uri: &Uri) -> Self {
      let mut parsed = Self::default();
      let Some(raw) = uri.query() else {
         return parsed;
      };
      for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
         let trimmed = value.trim();
         if trimmed.is_empty() {
            continue;
         }
         match key.as_ref() {
            "kind" => {
               if trimmed.eq_ignore_ascii_case("all") {
                  parsed.kind = None;
               } else {
                  parsed.kind = Some(trimmed.to_owned());
               }
            },
            "status" => {
               if trimmed.eq_ignore_ascii_case("all") {
                  parsed.status = None;
               } else {
                  parsed.status = Some(trimmed.to_owned());
               }
            },
            "pool" => {
               if trimmed.eq_ignore_ascii_case("all") {
                  parsed.pool = None;
               } else {
                  parsed.pool = Some(trimmed.to_owned());
               }
            },
            "q" => parsed.q = Some(trimmed.to_owned()),
            "seed" => parsed.seed = Some(trimmed.to_owned()),
            "before" => {
               if let Ok(cursor) = trimmed.parse::<i64>()
                  && cursor > 0
               {
                  parsed.before = Some(cursor);
               }
            },
            _ => {},
         }
      }
      parsed
   }

   pub(crate) fn has_filters(&self) -> bool {
      self.q.as_deref().is_some_and(|val| !val.trim().is_empty())
         || self
            .seed
            .as_deref()
            .is_some_and(|val| !val.trim().is_empty())
         || self.kind.as_deref().is_some_and(|val| {
            let trimmed = val.trim();
            !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("all")
         })
         || self
            .status
            .as_deref()
            .is_some_and(|val| !val.trim().is_empty())
         || self
            .pool
            .as_deref()
            .is_some_and(|val| !val.trim().is_empty())
         || self.before.is_some()
   }

   pub(crate) fn to_uri(&self, base_path: &str, before_override: Option<Option<i64>>) -> String {
      let mut serializer = form_urlencoded::Serializer::new(String::new());
      let mut any = false;
      if let Some(search) = self
         .q
         .as_deref()
         .map(str::trim)
         .filter(|val| !val.is_empty())
      {
         serializer.append_pair("q", search);
         any = true;
      }
      if let Some(seed) = self
         .seed
         .as_deref()
         .map(str::trim)
         .filter(|val| !val.is_empty())
      {
         serializer.append_pair("seed", seed);
         any = true;
      }
      if let Some(kind) = self
         .kind
         .as_deref()
         .map(str::trim)
         .filter(|val| !val.is_empty() && !val.eq_ignore_ascii_case("all"))
      {
         serializer.append_pair("kind", kind);
         any = true;
      }
      if let Some(status) = self
         .status
         .as_deref()
         .map(str::trim)
         .filter(|val| !val.is_empty() && !val.eq_ignore_ascii_case("all"))
      {
         serializer.append_pair("status", status);
         any = true;
      }
      if let Some(pool) = self
         .pool
         .as_deref()
         .map(str::trim)
         .filter(|val| !val.is_empty() && !val.eq_ignore_ascii_case("all"))
      {
         serializer.append_pair("pool", pool);
         any = true;
      }
      if let Some(before) = before_override.unwrap_or(self.before).filter(|&id| id > 0) {
         serializer.append_pair("before", &before.to_string());
         any = true;
      }
      if any {
         format!("{base_path}?{}", serializer.finish())
      } else {
         base_path.to_owned()
      }
   }
}

#[derive(Serialize)]
pub(crate) struct Observation {
   pub event:               AccountEvent,
   pub identity:            Option<AccountIdentity>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pub seed:                Option<String>,
   pub active:              Option<bool>,
   pub demoted_from_search: bool,
}

#[derive(Serialize)]
pub(crate) struct InvestigationData {
   pub(crate) events:      Vec<Observation>,
   pub(crate) next_before: Option<i64>,
   pub(crate) now:         i64,
}

#[derive(Serialize)]
pub(crate) struct AccountData {
   pub(crate) account:    Option<crate::api::auth::AccountState>,
   pub(crate) identity:   Option<AccountIdentity>,
   pub(crate) events:     Vec<AccountEvent>,
   pub(crate) search_24h: Option<SearchAccountSummary>,
   pub(crate) search_7d:  Option<SearchAccountSummary>,
   /// How it was created, where it was imported with that.
   pub(crate) signup:     Option<crate::signups::SignupRow>,
}

/// What a manual health or search probe found, and whether it changed the
/// stored verdict.
#[derive(Serialize)]
pub(crate) struct ProbeResult {
   pub(crate) mode:            &'static str,
   pub(crate) verdict:         &'static str,
   pub(crate) detail:          Option<String>,
   /// The stored flags before the probe, so the operator can see what changed.
   pub(crate) before:          ProbeFlags,
   pub(crate) after:           ProbeFlags,
   /// True when a stored restriction verdict was contradicted and cleared.
   pub(crate) reinstated:      bool,
   /// True when this probe verified `SearchTimeline` for a search-pool account.
   pub(crate) verified_search: bool,
}

#[derive(Serialize)]
pub(crate) struct ProbeFlags {
   pub(crate) suspended:            bool,
   pub(crate) retired:              bool,
   pub(crate) ct0_dead:             bool,
   pub(crate) credentials_rejected: bool,
   pub(crate) verified_search:      bool,
   pub(crate) pool:                 &'static str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OutAccountsQuery {
   pub op:     Option<String>,
   pub pool:   Option<String>,
   pub reason: Option<String>,
   pub q:      Option<String>,
   pub sort:   Option<String>,
   pub page:   usize,
}

impl Default for OutAccountsQuery {
   fn default() -> Self {
      Self {
         op:     None,
         pool:   None,
         reason: None,
         q:      None,
         sort:   None,
         page:   1,
      }
   }
}

impl OutAccountsQuery {
   pub(crate) fn from_uri(uri: &Uri) -> Self {
      let mut parsed = Self::default();
      let Some(raw) = uri.query() else {
         return parsed;
      };
      for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
         let trimmed = value.trim();
         if trimmed.is_empty() {
            continue;
         }
         match key.as_ref() {
            "op" => {
               parsed.op = match trimmed {
                  "SearchTimeline" | "UserTweets" | "UserByScreenName" | "TweetDetail" => {
                     Some(trimmed.to_owned())
                  },
                  _ => None,
               };
            },
            "pool" => {
               parsed.pool = match trimmed {
                  "search" | "search-pass" | "view" | "demoted" | "ct0_dead" | "rejected" => {
                     Some(trimmed.to_owned())
                  },
                  _ => None,
               };
            },
            "reason" => {
               parsed.reason = match trimmed {
                  "ct0_dead"
                  | "credentials_rejected"
                  | "unverified"
                  | "retired"
                  | "suspended"
                  | "search_banned"
                  | "profile_banned"
                  | "refused"
                  | "search_404"
                  | "globally_limited" => Some(trimmed.to_owned()),
                  _ => None,
               };
            },
            "q" => parsed.q = Some(trimmed.to_owned()),
            "sort" => {
               parsed.sort = match trimmed {
                  "id_asc" | "id_desc" | "last_active" => Some(trimmed.to_owned()),
                  _ => None,
               };
            },
            "page" => {
               if let Ok(page) = trimmed.parse::<usize>()
                  && page > 0
               {
                  parsed.page = page;
               }
            },
            _ => {},
         }
      }
      parsed
   }

   pub(crate) fn has_filters(&self) -> bool {
      self.op.is_some()
         || self.pool.is_some()
         || self.reason.is_some()
         || self.q.as_deref().is_some_and(|val| !val.trim().is_empty())
         || self.sort.is_some()
         || self.page > 1
   }

   pub(crate) fn to_uri(&self, base_path: &str, page_override: Option<usize>) -> String {
      let mut serializer = form_urlencoded::Serializer::new(String::new());
      let mut any = false;
      if let Some(op) = self.op.as_deref() {
         serializer.append_pair("op", op);
         any = true;
      }
      if let Some(pool) = self.pool.as_deref() {
         serializer.append_pair("pool", pool);
         any = true;
      }
      if let Some(reason) = self.reason.as_deref() {
         serializer.append_pair("reason", reason);
         any = true;
      }
      if let Some(q) = self.q.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
         serializer.append_pair("q", q);
         any = true;
      }
      if let Some(sort) = self.sort.as_deref() {
         serializer.append_pair("sort", sort);
         any = true;
      }
      let page = page_override.unwrap_or(self.page);
      if page > 1 {
         serializer.append_pair("page", &page.to_string());
         any = true;
      }
      if any {
         format!("{base_path}?{}", serializer.finish())
      } else {
         base_path.to_owned()
      }
   }

   pub(crate) fn with_scope(&self, op: Option<&str>, pool: Option<&str>) -> String {
      Self {
         op:     op.map(str::to_owned),
         pool:   pool.map(str::to_owned),
         reason: None,
         q:      self.q.clone(),
         sort:   self.sort.clone(),
         page:   1,
      }
      .to_uri("/admin/stats/out", Some(1))
   }

   pub(crate) fn with_reason(&self, reason: Option<&str>) -> String {
      Self {
         op:     self.op.clone(),
         pool:   self.pool.clone(),
         reason: reason.map(str::to_owned),
         q:      self.q.clone(),
         sort:   self.sort.clone(),
         page:   1,
      }
      .to_uri("/admin/stats/out", Some(1))
   }
}

#[derive(Serialize)]
pub(crate) struct OutAccountRow {
   pub entry:        OutAccountEntry,
   pub latest_event: Option<AccountEvent>,
}

#[derive(Serialize)]
pub(crate) struct OutAccountsPageData {
   pub counts:         OutOperationCounts,
   pub breakdown:      OutBreakdown,
   pub total_filtered: usize,
   pub page:           usize,
   pub total_pages:    usize,
   pub page_size:      usize,
   pub accounts:       Vec<OutAccountRow>,
   pub now:            i64,
}

#[derive(Deserialize, Default)]
struct ProbeRequest {
   mode: Option<String>,
}

#[derive(Deserialize)]
struct Ct0UpdateRequest {
   ct0:   String,
   #[serde(default)]
   probe: Option<String>,
}

#[derive(Serialize)]
struct Ct0UpdateResponse {
   ok:               bool,
   ct0_len:          usize,
   cleared_ct0_dead: bool,
   probe:            Option<ProbeResult>,
}

#[derive(Deserialize)]
struct PoolUpdateRequest {
   pool: String,
}

#[derive(Serialize)]
struct PoolUpdateResponse {
   ok:      bool,
   changed: bool,
   pool:    &'static str,
}

#[derive(Deserialize)]
struct SearchGateUpdateRequest {
   mode: String,
}

#[derive(Serialize)]
struct SearchGateUpdateResponse {
   ok:      bool,
   mode:    &'static str,
   message: String,
}

#[derive(Deserialize)]
struct ApiMaintenanceUpdateRequest {
   enabled: bool,
}

#[derive(Serialize)]
struct ApiMaintenanceUpdateResponse {
   ok:              bool,
   api_maintenance: bool,
   message:         String,
}

#[derive(Deserialize)]
struct PoolTransferRequest {
   #[serde(default)]
   from:  Option<String>,
   to:    String,
   count: usize,
}

#[derive(Serialize)]
struct PoolTransferResponse {
   ok:                bool,
   moved:             usize,
   requested:         usize,
   from:              &'static str,
   to:                &'static str,
   search_after:      usize,
   search_pass_after: usize,
   view_clean_after:  usize,
   view_pass_after:   usize,
   message:           String,
}

pub(super) fn router() -> Router<AppState> {
   Router::new()
      .route("/admin/stats", get(page))
      .route("/admin/stats/data", get(data))
      .route("/admin/stats/search-gate", post(set_search_gate))
      .route("/admin/stats/search-gate/reset", post(reset_search_gate))
      .route("/admin/stats/api-maintenance", post(set_api_maintenance))
      .route("/admin/stats/pools/move", post(move_search_pool))
      .route("/admin/stats/out", get(out_accounts_page))
      .route("/admin/stats/out/data", get(out_accounts_data))
      .route("/admin/stats/restrictions", get(restrictions))
      .route("/admin/stats/restrictions/data", get(restrictions_data))
      .route("/admin/stats/sessions/{id}", get(session_page))
      .route("/admin/stats/sessions/{id}/data", get(session_data))
      .route("/admin/stats/sessions/{id}/cookies", get(cookies))
      .route("/admin/stats/sessions/{id}/probe", post(probe))
      .route("/admin/stats/sessions/{id}/ct0", post(set_ct0))
      .route(
         "/admin/stats/sessions/{id}/ct0/resurrect",
         post(resurrect_ct0),
      )
      .route("/admin/stats/ct0/resurrect", post(resurrect_dead_ct0))
      .route("/admin/stats/sessions/{id}/pool", post(set_pool))
}

pub(crate) fn private_path(path: &str) -> bool {
   path == "/admin"
      || path.starts_with("/admin/")
      || path == "/import/admin"
      || path.starts_with("/import/admin/")
}

pub(crate) async fn admin_no_store(request: Request, next: Next) -> Response {
   let path = request.uri().path();
   let private = private_path(path);
   let stats = path == "/admin/stats" || path.starts_with("/admin/stats/");
   let captures = path == "/admin/stats/fingerprints"
      || path.starts_with("/admin/stats/fingerprints/")
      || path.starts_with("/admin/stats/captures/");
   let mut response = next.run(request).await;
   if private {
      let headers = response.headers_mut();
      no_store(headers);
      headers.insert(
         "x-robots-tag",
         HeaderValue::from_static("noindex, nofollow"),
      );
      if stats {
         let csp = if captures {
            "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src \
             'self' data:; font-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors \
             'none'"
         } else {
            "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; img-src \
             'self'; font-src 'self'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'"
         };
         headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(csp),
         );
      }
   }
   response
}

fn range_from_uri(uri: &Uri) -> i32 {
   let Some(raw) = uri.query() else {
      return 60;
   };
   let mut selected = None;
   for (key, value) in form_urlencoded::parse(raw.as_bytes()) {
      if key == "minutes"
         && let Ok(minutes) = value.trim().parse::<i32>()
         && matches!(minutes, 15 | 60 | 360 | 1440 | 10080)
      {
         selected = Some(minutes);
      }
   }
   selected.unwrap_or(60)
}

fn range(request: &Request) -> i32 {
   range_from_uri(request.uri())
}

pub(crate) fn forbidden_html(theme: &str) -> Response {
   (
      StatusCode::FORBIDDEN,
      Html(view::forbidden(theme).into_string()),
   )
      .into_response()
}

impl From<MinuteBucket> for Bucket {
   fn from(row: MinuteBucket) -> Self {
      Self {
         minute:           row.minute_unix,
         incoming:         row.counts.received,
         success:          row.counts.success,
         empty:            row.counts.empty,
         rejected:         row.counts.rejected,
         rate_limited:     row.counts.rate_limited,
         failed:           row.counts.failed,
         other:            row.counts.other,
         challenged:       row.counts.challenged,
         latency_ms:       row.latency.avg_ms.unwrap_or_default().round() as i64,
         finished:         row.latency.samples,
         latency:          row.latency,
         answered_latency: row.answered_latency,
      }
   }
}

async fn snapshot(state: &AppState, minutes: i32) -> Option<Dashboard> {
   let store = state.stats.as_ref()?;
   tokio::time::timeout(Duration::from_secs(5), async {
      let now = now_unix();
      let (data, pool, capacity, census, gate, search_summaries) = tokio::join!(
         store.snapshot(minutes),
         state.accounts.stats(),
         state.api.search_budget_estimate(),
         state.api.sessions.census(),
         async { gate_status(state, now) },
         store.search_account_summaries(minutes, 100),
      );
      let streaking_ids = state.api.sessions.search_empty_streak_ids(5);
      let data = data.ok()?;
      let pool = pool
         .ok()
         .map(|stats| (stats.search + stats.search_pass, stats.view))
         .or_else(|| {
            Some((
               (census.search + census.search_pass) as i64,
               census.view as i64,
            ))
         });
      let search_accounts = build_search_account_rows(
         state,
         search_summaries.unwrap_or_default(),
         streaking_ids,
         now,
      )
      .await;
      Some(Dashboard {
         minutes,
         start_unix: data.start_unix,
         end_unix: data.end_unix,
         pool,
         capacity: Some(capacity),
         census,
         gate,
         search_gate: state.search_gate.status(),
         clearance: state.api.clearance_status(),
         dropped_events: data.dropped_events,
         origin_timings: state.admission.snapshot(),
         buckets: data.buckets.into_iter().map(Bucket::from).collect(),
         restrictions: data
            .restrictions
            .into_iter()
            .map(|row| {
               RestrictionCount {
                  minute:      row.minute_unix,
                  search_only: row.search_only,
                  suspended:   row.suspended,
               }
            })
            .collect(),
         search_accounts,
      })
   })
   .await
   .ok()
   .flatten()
}

async fn build_search_account_rows(
   state: &AppState,
   summaries: Vec<SearchAccountSummary>,
   streaking_ids: Vec<i64>,
   now: i64,
) -> Vec<SearchAccountRow> {
   let mut by_id: std::collections::HashMap<i64, SearchAccountSummary> = summaries
      .into_iter()
      .map(|row| (row.session_id, row))
      .collect();
   for id in streaking_ids {
      by_id.entry(id).or_insert_with(|| {
         SearchAccountSummary {
            session_id: id,
            ..SearchAccountSummary::default()
         }
      });
   }
   if by_id.is_empty() {
      return Vec::new();
   }
   let mut ids: Vec<i64> = by_id.keys().copied().collect();
   ids.sort_unstable();
   let (identities_res, states) = tokio::join!(
      state.accounts.identities(&ids),
      state.api.sessions.account_states(&ids),
   );
   let identities = identities_res.unwrap_or_default();

   let mut rows: Vec<SearchAccountRow> = by_id
      .into_values()
      .map(|summary| {
         let id = summary.session_id;
         let current = states.get(&id);
         let identity = identities.get(&id);
         let username = current
            .map(|acct| acct.username.as_str())
            .filter(|name| !name.is_empty())
            .or_else(|| {
               identity
                  .map(|ident| ident.username.as_str())
                  .filter(|name| !name.is_empty())
            })
            .unwrap_or("")
            .to_owned();
         let pool = current
            .map(|acct| {
               if acct.pool.is_empty() {
                  "view"
               } else {
                  acct.pool
               }
            })
            .or_else(|| {
               identity
                  .map(|ident| ident.pool.as_str())
                  .filter(|val| !val.is_empty())
            })
            .unwrap_or("view")
            .to_owned();
         let (search_remaining, search_limit) = current.map_or((None, None), |acct| {
            let active: Vec<&crate::types::RateLimit> = acct
               .rate_limits
               .iter()
               .filter(|(api, rate)| operation_name(api) == "SearchTimeline" && rate.reset > now)
               .map(|(_, rate)| rate)
               .collect();
            if active.is_empty() {
               (None, None)
            } else {
               let rem: i32 = active.iter().map(|rate| rate.remaining).sum();
               let lim: i32 = active.iter().map(|rate| rate.limit).sum();
               (Some(rem), Some(lim))
            }
         });
         let empty = summary
            .empty
            .max(current.map_or(0, |acct| i64::from(acct.search_empty_streak)));
         let last_empty_unix = summary.last_empty_unix.or_else(|| {
            let acct = current?;
            acct.last_search_empty
         });
         SearchAccountRow {
            session_id: id,
            username,
            pool,
            verified_search: current
               .is_some_and(|acct| acct.verified_operations.contains_key("SearchTimeline")),
            filters_cleared: current.is_some_and(|acct| acct.filters_cleared),
            filters_failed: current.is_some_and(|acct| acct.filters_failed),
            suspended: current.is_some_and(|acct| acct.suspended || acct.retired),
            credentials_rejected: current
               .is_some_and(|acct| acct.credentials_rejected || acct.ct0_dead),
            empty,
            non_empty: summary.non_empty,
            rate_limited: summary.rate_limited,
            empty_streak: current.map_or(0, |acct| acct.search_empty_streak),
            remaining: search_remaining,
            limit: search_limit,
            last_empty_unix,
            last_non_empty_unix: summary.last_non_empty_unix,
         }
      })
      .collect();

   rows.sort_unstable_by(|left, right| {
      let suspect = |row: &SearchAccountRow| {
         let total = row.empty + row.non_empty;
         row.verified_search
            && ((row.empty >= 5 && total > 0 && row.empty * 2 >= total)
               || row.empty_streak >= SEARCH_EMPTY_STREAK_ALERT)
      };
      suspect(right)
         .cmp(&suspect(left))
         .then_with(|| right.verified_search.cmp(&left.verified_search))
         .then_with(|| right.empty_streak.cmp(&left.empty_streak))
         .then_with(|| right.empty.cmp(&left.empty))
         .then_with(|| right.rate_limited.cmp(&left.rate_limited))
         .then_with(|| left.session_id.cmp(&right.session_id))
   });
   rows.truncate(60);
   rows
}

async fn page(State(state): State<AppState>, jar: CookieJar, request: Request) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return forbidden_html(&theme);
   }
   if state.search_gate.unread() {
      let _ = tokio::time::timeout(Duration::from_secs(3), state.search_gate.restore()).await;
   }
   let minutes = range(&request);
   let stats = snapshot(&state, minutes).await;
   let status = if stats.is_some() {
      StatusCode::OK
   } else {
      StatusCode::SERVICE_UNAVAILABLE
   };
   (
      status,
      Html(view::page(&theme, stats.as_ref(), minutes).into_string()),
   )
      .into_response()
}

async fn data(State(state): State<AppState>, jar: CookieJar, request: Request) -> Response {
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   match snapshot(&state, range(&request)).await {
      Some(snapshot) => Json(snapshot).into_response(),
      None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
   }
}

async fn restrictions_data(
   State(state): State<AppState>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let query = InvestigationQuery::from_uri(request.uri());
   match investigation(&state, &query).await {
      Some(result) => Json(result).into_response(),
      None => StatusCode::SERVICE_UNAVAILABLE.into_response(),
   }
}

fn restriction_kind(value: Option<&str>) -> Option<Restriction> {
   let raw = value?.trim();
   if raw.is_empty() || raw.eq_ignore_ascii_case("all") {
      return None;
   }
   Restriction::from_i16(raw.parse().ok()?)
}

fn active_restriction(
   event: &AccountEvent,
   account: &crate::api::auth::AccountState,
   now: i64,
) -> bool {
   match event.kind {
      Restriction::Suspended => account.suspended || account.retired,
      Restriction::CredentialsRejected => account.credentials_rejected,
      Restriction::CsrfRejected => account.ct0_dead,
      Restriction::SearchOnly | Restriction::SearchBanned => account.search_banned,
      Restriction::ProfileBanned => account.profile_banned,
      Restriction::SettingsRejected => account.filters_failed,
      Restriction::RateLimited => {
         // The window the call was counted in: for a POST X counts with
         // others, the one they share, not a window of the call's own.
         account.globally_limited
            || account
               .rate_limits
               .get(window_key(&event.endpoint))
               .is_some_and(|limit| limit.remaining <= 0 && limit.reset > now)
      },
      Restriction::OperationRefused | Restriction::SearchRested => {
         account.refused_operations.contains_key(&event.endpoint)
      },
      // A reinstatement is history by definition: the verdict it cleared is
      // gone, so it can never be "still active". So is a move: the account is
      // where it was sent, with nothing held against it there.
      Restriction::Reinstated | Restriction::Moved => false,
      Restriction::SearchEmptyStreak => account.search_empty_streak >= SEARCH_EMPTY_STREAK_ALERT,
   }
}

async fn investigation(state: &AppState, query: &InvestigationQuery) -> Option<InvestigationData> {
   let store = state.stats.as_ref()?;
   let kind = restriction_kind(query.kind.as_deref());
   let pool = query.pool.as_deref().filter(|pool| {
      matches!(
         *pool,
         "search" | "search-pass" | "view" | "ct0_dead" | "rejected"
      )
   });
   let status = query
      .status
      .as_deref()
      .filter(|status| matches!(*status, "active" | "historical"));
   let q_ids = match query
      .q
      .as_deref()
      .map(str::trim)
      .filter(|val| !val.is_empty())
   {
      Some(search) => Some(state.accounts.find_identities(search, 500).await.ok()?),
      None => None,
   };
   let seed_ids = match query
      .seed
      .as_deref()
      .map(str::trim)
      .filter(|val| !val.is_empty())
   {
      Some(seed_q) => Some(state.accounts.find_identities_by_seed(seed_q, 500).await.ok()?),
      None => None,
   };
   let ids = match (q_ids, seed_ids) {
      (Some(a), Some(b)) => {
         let set: std::collections::HashSet<i64> = b.into_iter().collect();
         Some(a.into_iter().filter(|id| set.contains(id)).collect())
      },
      (Some(a), None) => Some(a),
      (None, Some(b)) => Some(b),
      (None, None) => None,
   };
   let now = now_unix();
   if ids.as_ref().is_some_and(Vec::is_empty) {
      return Some(InvestigationData {
         events: Vec::new(),
         next_before: None,
         now,
      });
   }

   let mut observations: Vec<Observation> = Vec::with_capacity(EVENT_PAGE as usize);
   let mut cursor = query.before;
   let mut next_before = None;
   let mut exhausted = false;

   // Current-state filters need joining to runtime state. Scan up to 20 chunks
   // and look for `EVENT_PAGE + 1` matching rows so `next_before` is only set
   // when older history genuinely remains.
   for _ in 0..SCAN_BATCHES {
      let events = store
         .recent_account_events_filtered(kind, ids.as_deref(), cursor, SCAN_BATCH_SIZE)
         .await
         .ok()?;
      if events.is_empty() {
         exhausted = true;
         break;
      }
      let batch_len = events.len();
      cursor = events.last().map(|event| event.id);

      let mut unique_ids = events
         .iter()
         .map(|event| event.session_id)
         .collect::<Vec<_>>();
      unique_ids.sort_unstable();
      unique_ids.dedup();

      let (identities_res, seeds_res, states) = tokio::join!(
         state.accounts.identities(&unique_ids),
         state.accounts.account_seeds(&unique_ids),
         state.api.sessions.account_states(&unique_ids),
      );
      let identities = identities_res.unwrap_or_default();
      let seeds = seeds_res.unwrap_or_default();

      for event in events {
         let current = states.get(&event.session_id);
         let live_pool = current
            .map(|account| {
               if account.pool.is_empty() {
                  "view"
               } else {
                  account.pool
               }
            })
            .or_else(|| {
               identities
                  .get(&event.session_id)
                  .map(|identity| identity.pool.as_str())
            })
            .unwrap_or("");
         if pool.is_some_and(|selected| live_pool != selected) {
            continue;
         }
         let active = current.map(|account| active_restriction(&event, account, now));
         if status.is_some_and(|selected| active != Some(selected == "active")) {
            continue;
         }

         if observations.len() == EVENT_PAGE as usize {
            next_before = observations.last().map(|obs| obs.event.id);
            break;
         }

         let mut identity = identities.get(&event.session_id).cloned().or_else(|| {
            current.map(|account| {
               AccountIdentity {
                  id:       account.id,
                  username: account.username.clone(),
                  kind:     account.kind,
                  pool:     live_pool.to_owned(),
               }
            })
         });
         if let Some(ref mut ident) = identity
            && !live_pool.is_empty()
         {
            ident.pool = live_pool.to_owned();
         }
         let demoted_from_search = current.is_some_and(|account| account.demoted_from_search);
         let seed = seeds.get(&event.session_id).cloned();

         observations.push(Observation {
            event,
            identity,
            seed,
            active,
            demoted_from_search,
         });
      }

      if next_before.is_some() {
         break;
      }
      if batch_len < STORE_BATCH_CAP {
         exhausted = true;
         break;
      }
   }

   if next_before.is_none() && !exhausted {
      next_before = cursor;
   }

   Some(InvestigationData {
      events: observations,
      next_before,
      now,
   })
}

async fn restrictions(State(state): State<AppState>, jar: CookieJar, request: Request) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return forbidden_html(&theme);
   }
   let query = InvestigationQuery::from_uri(request.uri());
   let data = investigation(&state, &query).await;
   let canonical_uri = query.to_uri("/admin/stats/restrictions", None);
   Html(view::restrictions(&theme, data.as_ref(), &query, &canonical_uri).into_string())
      .into_response()
}

async fn account_data(state: &AppState, id: i64) -> Option<AccountData> {
   let identity = state.accounts.identities(&[id]).await.ok()?.remove(&id);
   let account = state.api.sessions.account_state(id).await;
   if identity.is_none() && account.is_none() {
      return None;
   }
   let store = state.stats.as_ref()?;
   let (events, search_24h, search_7d, signup) = tokio::join!(
      store.account_timeline(id),
      store.account_search_summary(id, 24 * 60),
      store.account_search_summary(id, 7 * 24 * 60),
      state.signups.load(Some(id)),
   );
   Some(AccountData {
      account,
      identity,
      events: events.unwrap_or_default(),
      search_24h: search_24h.ok().flatten(),
      search_7d: search_7d.ok().flatten(),
      signup: signup.unwrap_or_default().pop(),
   })
}

async fn session_data(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<i64>,
) -> Response {
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   match account_data(&state, id).await {
      Some(account) => Json(account).into_response(),
      None => StatusCode::NOT_FOUND.into_response(),
   }
}

async fn session_page(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<i64>,
) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return forbidden_html(&theme);
   }
   let data = account_data(&state, id).await;
   let status = if data.is_some() {
      StatusCode::OK
   } else {
      StatusCode::NOT_FOUND
   };
   (
      status,
      Html(view::account(&theme, id, data.as_ref()).into_string()),
   )
      .into_response()
}

async fn out_accounts_snapshot(state: &AppState, query: &OutAccountsQuery) -> OutAccountsPageData {
   let sort = query.sort.as_deref().unwrap_or("priority");
   let snap = state.api.sessions.out_accounts_snapshot(
      query.op.as_deref(),
      query.pool.as_deref(),
      query.reason.as_deref(),
      query.q.as_deref(),
      sort,
      query.page,
      OUT_PAGE_SIZE,
   );
   let page_ids: Vec<i64> = snap.accounts.iter().map(|entry| entry.id).collect();
   let mut latest_events = if let Some(store) = state.stats.as_ref()
      && !page_ids.is_empty()
   {
      tokio::time::timeout(
         Duration::from_secs(3),
         store.latest_account_events(&page_ids),
      )
      .await
      .ok()
      .and_then(Result::ok)
      .unwrap_or_default()
   } else {
      std::collections::HashMap::new()
   };
   let accounts = snap
      .accounts
      .into_iter()
      .map(|entry| {
         let latest_event = latest_events.remove(&entry.id);
         OutAccountRow {
            entry,
            latest_event,
         }
      })
      .collect();
   OutAccountsPageData {
      counts: snap.counts,
      breakdown: snap.breakdown,
      total_filtered: snap.total_filtered,
      page: snap.page,
      total_pages: snap.total_pages,
      page_size: snap.page_size,
      accounts,
      now: snap.now,
   }
}

async fn out_accounts_page(
   State(state): State<AppState>,
   jar: CookieJar,
   request: Request,
) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return forbidden_html(&theme);
   }
   let query = OutAccountsQuery::from_uri(request.uri());
   let data = out_accounts_snapshot(&state, &query).await;
   let canonical_uri = query.to_uri("/admin/stats/out", Some(data.page));
   Html(view::out_accounts(&theme, &data, &query, &canonical_uri).into_string()).into_response()
}

async fn out_accounts_data(
   State(state): State<AppState>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let query = OutAccountsQuery::from_uri(request.uri());
   Json(out_accounts_snapshot(&state, &query).await).into_response()
}

fn parse_probe_mode(raw: Option<&str>) -> std::result::Result<ProbeMode, &'static str> {
   match raw.map(str::trim).filter(|val| !val.is_empty()) {
      None | Some("health") => Ok(ProbeMode::Health),
      Some("search") => Ok(ProbeMode::Search),
      Some(_) => Err("Probe mode must be \"health\" or \"search\"."),
   }
}

/// Add a sentence to what a probe reports, after whatever X's answer put
/// there.
fn add_note(detail: &mut Option<String>, note: &str) {
   *detail = Some(match detail.take() {
      Some(existing) => format!("{existing}. {note}"),
      None => note.to_owned(),
   });
}

fn flags_from_state(account: &crate::api::auth::AccountState) -> ProbeFlags {
   ProbeFlags {
      suspended:            account.suspended,
      retired:              account.retired,
      ct0_dead:             account.ct0_dead,
      credentials_rejected: account.credentials_rejected,
      verified_search:      account.verified_operations.contains_key("SearchTimeline"),
      pool:                 account.pool,
   }
}

async fn execute_probe(
   state: &AppState,
   id: i64,
   mode: ProbeMode,
) -> std::result::Result<ProbeResult, StatusCode> {
   let Some(before_state) = state.api.sessions.account_state(id).await else {
      return Err(StatusCode::NOT_FOUND);
   };
   let before = flags_from_state(&before_state);
   let ct0_before_probe = state.api.sessions.ct0(id);
   let mode_label = match mode {
      ProbeMode::Health => "health",
      ProbeMode::Search => "search",
   };

   let (verdict_enum, mut detail, report_verified_search, fresh_ct0) =
      match state.api.probe_account_with_mode(id, mode).await {
         Ok(report) => {
            (
               Some(report.verdict),
               report.detail,
               report.verified_search,
               report.fresh_ct0,
            )
         },
         Err(err) => (None, Some(err.to_string()), false, None),
      };

   let verdict = verdict_enum.map_or("error", ProbeVerdict::label);
   let mut reinstated = false;
   let mut verified_search = false;

   match verdict_enum {
      Some(ProbeVerdict::Alive) => {
         reinstated = state.api.sessions.reinstate(id).await;
         if report_verified_search {
            let in_search = state
               .api
               .sessions
               .account_state(id)
               .await
               .is_some_and(|acct| acct.pool == "search");
            if in_search {
               state.api.record_probe_search_verified(id).await;
               verified_search = true;
            } else {
               add_note(
                  &mut detail,
                  "Account is currently in the view pool; use Move to Search Pool to promote it.",
               );
            }
         }
      },
      Some(ProbeVerdict::CsrfRejected) => {
         let current_ct0 = state.api.sessions.ct0(id);
         if before.ct0_dead {
            add_note(
               &mut detail,
               "This account stays in the stale ct0 pool. Use Resurrect CT0 to collect a \
                replacement from account settings.",
            );
         } else {
            // The replacement is on the probe's own response, or the call
            // that carried the probe has stored it already.
            let replacement =
               fresh_ct0.filter(|ct0| !ct0.is_empty() && Some(ct0) != current_ct0.as_ref());
            let stored_by_probe = current_ct0.as_ref().is_some_and(|ct0| !ct0.is_empty())
               && current_ct0 != ct0_before_probe;
            let replaced = replacement.is_some() || stored_by_probe;
            if let Some(ct0) = replacement {
               state.api.sessions.hold_ct0(id, ct0);
            }
            if replaced {
               add_note(
                  &mut detail,
                  "X returned a replacement ct0 in Set-Cookie and it was saved; run Probe again \
                   to verify.",
               );
            } else {
               state.api.sessions.mark_ct0_dead(id).await;
            }
         }
      },
      Some(ProbeVerdict::CredentialsRejected) => {
         state.api.sessions.mark_rejected(id).await;
      },
      _ => {},
   }

   let after = state
      .api
      .sessions
      .account_state(id)
      .await
      .map_or_else(before_pool, |account| flags_from_state(&account));

   Ok(ProbeResult {
      mode: mode_label,
      verdict,
      detail,
      before,
      after,
      reinstated,
      verified_search,
   })
}

/// Ask X about one account and, when the answer contradicts a stored verdict,
/// clear it.
///
/// This is the only path that spends a call on a benched account, and it only
/// runs because an operator asked. It is deliberately not scheduled: the pool
/// learns a suspension once, and re-asking across thousands of accounts is what
/// starved search before.
async fn probe(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<i64>,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return (StatusCode::BAD_REQUEST, "Could not read request body.").into_response();
   };
   let payload = if body.is_empty() {
      ProbeRequest::default()
   } else {
      let Ok(parsed) = serde_json::from_slice::<ProbeRequest>(&body) else {
         return (
            StatusCode::BAD_REQUEST,
            "Expected JSON {\"mode\": \"health\" | \"search\"}.",
         )
            .into_response();
      };
      parsed
   };
   let mode = match parse_probe_mode(payload.mode.as_deref()) {
      Ok(mode) => mode,
      Err(message) => return (StatusCode::BAD_REQUEST, message).into_response(),
   };

   match execute_probe(&state, id, mode).await {
      Ok(result) => Json(result).into_response(),
      Err(status) => status.into_response(),
   }
}

fn extract_ct0_from_json(value: &serde_json::Value) -> Option<&str> {
   match value {
      serde_json::Value::Array(items) => {
         items.iter().find_map(|item| {
            let name = item.get("name")?.as_str()?;
            name
               .eq_ignore_ascii_case("ct0")
               .then(|| item.get("value").and_then(serde_json::Value::as_str))
               .flatten()
         })
      },
      serde_json::Value::Object(map) => {
         if map
            .get("name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| name.eq_ignore_ascii_case("ct0"))
         {
            return map.get("value").and_then(serde_json::Value::as_str);
         }
         if let Some(ct0) = map.get("ct0").and_then(serde_json::Value::as_str) {
            return Some(ct0);
         }
         map.get("cookies").and_then(extract_ct0_from_json)
      },
      _ => None,
   }
}

fn parse_ct0_input(raw: &str) -> std::result::Result<String, &'static str> {
   let trimmed = raw.trim();
   if trimmed.is_empty() {
      return Err("ct0 value cannot be empty.");
   }
   let extracted = if trimmed.starts_with('[') || trimmed.starts_with('{') {
      let parsed = serde_json::from_str::<serde_json::Value>(trimmed)
         .map_err(|_| "Could not parse pasted JSON for ct0.")?;
      extract_ct0_from_json(&parsed)
         .map(str::trim)
         .ok_or("Pasted JSON did not contain a ct0 cookie.")?
         .to_owned()
   } else if trimmed.contains(';')
      || trimmed.contains('=')
      || trimmed
         .get(..7)
         .is_some_and(|prefix| prefix.eq_ignore_ascii_case("cookie:"))
   {
      let header_val = trimmed
         .get(..7)
         .is_some_and(|prefix| prefix.eq_ignore_ascii_case("cookie:"))
         .then(|| trimmed[7..].trim())
         .unwrap_or(trimmed);
      header_val
         .split(';')
         .filter_map(|part| part.split_once('='))
         .find(|(name, _)| name.trim().eq_ignore_ascii_case("ct0"))
         .map(|(_, value)| value.trim().trim_matches('"').to_owned())
         .ok_or("Pasted cookie header did not contain a ct0=... pair.")?
   } else {
      trimmed
         .strip_prefix('"')
         .and_then(|val| val.strip_suffix('"'))
         .unwrap_or(trimmed)
         .trim()
         .to_owned()
   };

   if extracted.is_empty() {
      return Err("ct0 value cannot be empty.");
   }
   if extracted.len() > 512 {
      return Err("ct0 value is too long (maximum 512 characters).");
   }
   if !extracted
      .bytes()
      .all(|byte| byte.is_ascii_graphic() && byte != b';')
      || HeaderValue::from_str(&extracted).is_err()
   {
      return Err(
         "ct0 contains invalid cookie characters (whitespace, semicolons, or control bytes).",
      );
   }
   Ok(extracted)
}

#[derive(Serialize)]
struct ResurrectResponse {
   ok:              bool,
   detail:          String,
   filters_cleared: bool,
   ct0_dead:        bool,
}

#[derive(Serialize)]
struct ResurrectAllResponse {
   started: usize,
}

/// What a resurrection did, for the banner: the token first, then the
/// settings write, which can fail on its own without undoing the first.
fn resurrection_summary(done: &Resurrected) -> String {
   let token = match (done.issued, done.was_dead) {
      (true, true) => "X issued a new ct0 and the account left the stale pool.",
      (true, false) => "X issued a ct0 from account settings.",
      (false, true) => "X accepted the ct0 already stored, so the account left the stale pool.",
      (false, false) => "X accepted the ct0 already stored.",
   };
   match &done.safety {
      SafetyWrite::Written => format!("{token} Search safety was turned off."),
      SafetyWrite::AwaitingUserId => {
         format!("{token} Search safety is still waiting on the account's numeric id.")
      },
      // The settings endpoint is closed to accounts that search and read
      // without trouble, so this is not shown as a suspension.
      SafetyWrite::NotWritten(Error::UserSuspended(_)) => {
         format!(
            "{token} Search safety was not turned off: X refuses this account the settings write. \
             That alone does not show it cannot search."
         )
      },
      SafetyWrite::NotWritten(err) => {
         format!("{token} Search safety was not turned off: {err}")
      },
   }
}

async fn resurrect_ct0(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<i64>,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   match state.api.resurrect_ct0(id).await {
      Ok(done) => {
         Json(ResurrectResponse {
            ok:              true,
            detail:          resurrection_summary(&done),
            filters_cleared: matches!(done.safety, SafetyWrite::Written),
            ct0_dead:        state.api.sessions.is_ct0_dead(id),
         })
         .into_response()
      },
      Err(Error::NotFound(_)) => StatusCode::NOT_FOUND.into_response(),
      Err(err) => {
         Json(ResurrectResponse {
            ok:              false,
            detail:          err.to_string(),
            filters_cleared: false,
            ct0_dead:        state.api.sessions.is_ct0_dead(id),
         })
         .into_response()
      },
   }
}

async fn resurrect_dead_ct0(
   State(state): State<AppState>,
   jar: CookieJar,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   match state.api.start_resurrect_dead_ct0() {
      Ok(started) => Json(ResurrectAllResponse { started }).into_response(),
      Err(message) => (StatusCode::CONFLICT, message).into_response(),
   }
}

async fn set_ct0(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<i64>,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_CT0_JSON_BYTES).await else {
      return (StatusCode::BAD_REQUEST, "Could not read request body.").into_response();
   };
   let Ok(payload) = serde_json::from_slice::<Ct0UpdateRequest>(&body) else {
      return (
         StatusCode::BAD_REQUEST,
         "Expected JSON {\"ct0\": \"...\", \"probe\"?: \"health\" | \"search\"}.",
      )
         .into_response();
   };
   let ct0 = match parse_ct0_input(&payload.ct0) {
      Ok(ct0) => ct0,
      Err(message) => return (StatusCode::BAD_REQUEST, message).into_response(),
   };
   let probe_mode = match payload
      .probe
      .as_deref()
      .map(str::trim)
      .filter(|val| !val.is_empty())
   {
      None => None,
      Some(mode) => {
         match parse_probe_mode(Some(mode)) {
            Ok(parsed) => Some(parsed),
            Err(message) => return (StatusCode::BAD_REQUEST, message).into_response(),
         }
      },
   };

   let ct0_len = ct0.len();
   let cleared_ct0_dead = match state.api.sessions.set_ct0(id, ct0).await {
      Ok(cleared) => cleared,
      Err(Error::NotFound(message)) => return (StatusCode::NOT_FOUND, message).into_response(),
      Err(Error::InvalidConfig(message)) => return (StatusCode::CONFLICT, message).into_response(),
      Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
   };

   let probe = match probe_mode {
      Some(mode) => {
         match execute_probe(&state, id, mode).await {
            Ok(result) => Some(result),
            Err(status) => return status.into_response(),
         }
      },
      None => None,
   };

   Json(Ct0UpdateResponse {
      ok: true,
      ct0_len,
      cleared_ct0_dead,
      probe,
   })
   .into_response()
}

const fn before_pool() -> ProbeFlags {
   ProbeFlags {
      suspended:            false,
      retired:              false,
      ct0_dead:             false,
      credentials_rejected: false,
      verified_search:      false,
      pool:                 "view",
   }
}

async fn set_pool(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<i64>,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return (StatusCode::BAD_REQUEST, "Could not read request body.").into_response();
   };
   let Ok(payload) = serde_json::from_slice::<PoolUpdateRequest>(&body) else {
      return (
         StatusCode::BAD_REQUEST,
         "Expected JSON {\"pool\": \"search\" | \"search-pass\" | \"view\" | \"view-pass\" | \
          \"reserve\" | \"selling\"}.",
      )
         .into_response();
   };
   let Some(target_pool) = AccountPool::parse(&payload.pool) else {
      return (
         StatusCode::BAD_REQUEST,
         "Pool must be \"search\", \"search-pass\", \"view\", \"view-clean\", \"view-pass\", \
          \"reserve\", or \"selling\".",
      )
         .into_response();
   };
   match state.api.sessions.set_account_pool(id, target_pool).await {
      Ok(changed) => {
         if target_pool.is_operational() {
            state.api.wake_account_reconcile();
         }
         if target_pool.is_search() {
            state.api.wake_search_check();
         }
         let fallback_pool = target_pool.as_str();
         let after_pool = state
            .api
            .sessions
            .account_state(id)
            .await
            .map_or(fallback_pool, |account| account.pool);
         Json(PoolUpdateResponse {
            ok: true,
            changed,
            pool: after_pool,
         })
         .into_response()
      },
      Err(Error::NotFound(message)) => (StatusCode::NOT_FOUND, message).into_response(),
      Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
   }
}

async fn set_search_gate(
   State(state): State<AppState>,
   jar: CookieJar,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return (StatusCode::BAD_REQUEST, "Could not read request body.").into_response();
   };
   let Ok(payload) = serde_json::from_slice::<SearchGateUpdateRequest>(&body) else {
      return (
         StatusCode::BAD_REQUEST,
         "Expected JSON with a \"mode\" field: pass_only, turnstile, off, admin_only, or \
          browser_maintenance.",
      )
         .into_response();
   };
   let Some(mode) = crate::config::SearchGateMode::parse(&payload.mode) else {
      return (
         StatusCode::BAD_REQUEST,
         "Mode must be pass_only, turnstile, off, admin_only, or browser_maintenance.",
      )
         .into_response();
   };
   match state.search_gate.save(mode).await {
      Ok(()) => {
         let message = match mode {
            crate::config::SearchGateMode::PassOnly => {
               "Search gate set to Paid pass only. Free visitors are now blocked from search."
            },
            crate::config::SearchGateMode::Turnstile => {
               "Search gate set to Turnstile checkbox. Free visitors must solve a checkbox."
            },
            crate::config::SearchGateMode::Off => {
               "Search gate turned off. Search is open to everyone."
            },
            crate::config::SearchGateMode::AdminOnly => {
               "Search maintenance mode is ON. Only authenticated administrators may run searches \
                (web, RSS, agents, and /api/search). Other /api endpoints (including \
                /api/communities/search) stay open for Search Pass holders."
            },
            crate::config::SearchGateMode::BrowserMaintenance => {
               state.search_gate.status().browser_maintenance_detail()
            },
         };
         Json(SearchGateUpdateResponse {
            ok:      true,
            mode:    mode.as_str(),
            message: message.to_owned(),
         })
         .into_response()
      },
      Err(err) => (StatusCode::BAD_REQUEST, err).into_response(),
   }
}

async fn reset_search_gate(
   State(state): State<AppState>,
   jar: CookieJar,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   match state.search_gate.reset().await {
      Ok(_) => {
         let mode = state.search_gate.effective_mode();
         Json(SearchGateUpdateResponse {
            ok:      true,
            mode:    mode.as_str(),
            message: format!(
               "Search gate reset to configuration file ({}).",
               mode.label()
            ),
         })
         .into_response()
      },
      Err(err) => (StatusCode::SERVICE_UNAVAILABLE, err).into_response(),
   }
}

async fn set_api_maintenance(
   State(state): State<AppState>,
   jar: CookieJar,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return (StatusCode::BAD_REQUEST, "Could not read request body.").into_response();
   };
   let Ok(payload) = serde_json::from_slice::<ApiMaintenanceUpdateRequest>(&body) else {
      return (
         StatusCode::BAD_REQUEST,
         "Expected JSON {\"enabled\": true | false}.",
      )
         .into_response();
   };
   match state.search_gate.set_api_maintenance(payload.enabled).await {
      Ok(()) => {
         let message = if payload.enabled {
            "Global API maintenance mode is ON. All /api/*, /mcp, and /a2a requests return HTTP \
             503 for non-administrators."
         } else {
            "Global API maintenance mode is OFF. JSON API access now follows normal Search Pass \
             and search-maintenance rules."
         };
         Json(ApiMaintenanceUpdateResponse {
            ok:              true,
            api_maintenance: payload.enabled,
            message:         message.to_owned(),
         })
         .into_response()
      },
      Err(err) => (StatusCode::SERVICE_UNAVAILABLE, err).into_response(),
   }
}

async fn move_search_pool(
   State(state): State<AppState>,
   jar: CookieJar,
   request: Request,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(request.headers(), &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return (StatusCode::BAD_REQUEST, "Could not read request body.").into_response();
   };
   let Ok(payload) = serde_json::from_slice::<PoolTransferRequest>(&body) else {
      return (
         StatusCode::BAD_REQUEST,
         "Expected JSON {\"to\": \"search\" | \"search-pass\" | \"view-clean\" | \"view-pass\", \
          \"count\": <positive integer>}.",
      )
         .into_response();
   };
   if payload.count == 0 {
      return (
         StatusCode::BAD_REQUEST,
         "Count must be a whole number of at least 1.",
      )
         .into_response();
   }
   let Some(to) = AccountPool::parse(&payload.to) else {
      return (
         StatusCode::BAD_REQUEST,
         "Destination pool must be \"search\", \"search-pass\", \"view-clean\", \"view-pass\", \
          \"reserve\", or \"selling\".",
      )
         .into_response();
   };
   let from = match payload.from.as_deref() {
      Some(raw) => match AccountPool::parse(raw) {
         Some(pool) => pool,
         None => {
            return (
               StatusCode::BAD_REQUEST,
               "Source pool must be \"search\", \"search-pass\", \"view-clean\", \"view-pass\", \
                \"reserve\", or \"selling\".",
            )
               .into_response();
         },
      },
      None => match to {
         AccountPool::Search => AccountPool::SearchPass,
         AccountPool::SearchPass => AccountPool::Search,
         AccountPool::ViewPass => AccountPool::View,
         AccountPool::View => AccountPool::ViewPass,
         AccountPool::Reserve => AccountPool::Selling,
         AccountPool::Selling => AccountPool::Reserve,
         AccountPool::SellingSuspended => AccountPool::View,
         AccountPool::Sold => AccountPool::Selling,
      },
   };
   if from == to {
      return (
         StatusCode::BAD_REQUEST,
         "Source and destination pools must be different.",
      )
         .into_response();
   }
   match state
      .api
      .sessions
      .move_pool_accounts(from, to, payload.count)
      .await
   {
      Ok(summary) => {
         if summary.moved > 0 && to.is_operational() {
            state.api.wake_account_reconcile();
         }
         if summary.moved > 0 && to.is_search() {
            state.api.wake_search_check();
         }
         let dest_label = match to {
            AccountPool::Search => "public search",
            AccountPool::SearchPass => "search-pass",
            AccountPool::View => "public view-clean",
            AccountPool::ViewPass => "view-pass (search-pass only)",
            AccountPool::Reserve => "reserve",
            AccountPool::Selling => "for-sale (selling)",
            AccountPool::SellingSuspended => "suspended-for-sale (selling-suspended)",
            AccountPool::Sold => "sold",
         };
         let noun = if summary.moved == 1 {
            "account"
         } else {
            "accounts"
         };
         let message = if summary.moved == 0 {
            format!(
               "No eligible active accounts were available in {} to move.",
               summary.from
            )
         } else {
            format!(
               "Moved {} {noun} from {} to {dest_label} (now {} search · {} search-pass · {} \
                view-clean · {} view-pass).",
               summary.moved,
               summary.from,
               summary.search_after,
               summary.search_pass_after,
               summary.view_clean_after,
               summary.view_pass_after
            )
         };
         Json(PoolTransferResponse {
            ok: true,
            moved: summary.moved,
            requested: summary.requested,
            from: summary.from,
            to: summary.to,
            search_after: summary.search_after,
            search_pass_after: summary.search_pass_after,
            view_clean_after: summary.view_clean_after,
            view_pass_after: summary.view_pass_after,
            message,
         })
         .into_response()
      },
      Err(err) => (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
   }
}

async fn cookies(State(state): State<AppState>, jar: CookieJar, Path(id): Path<i64>) -> Response {
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   if state
      .accounts
      .identities(&[id])
      .await
      .ok()
      .and_then(|mut ids| ids.remove(&id))
      .is_none()
   {
      return StatusCode::NOT_FOUND.into_response();
   }
   match state.api.cookie_snapshot(id).await {
      Some(snapshot) => {
         (
            [(
               header::CONTENT_DISPOSITION,
               format!("attachment; filename=\"account-{id}-cookies.json\""),
            )],
            Json(snapshot),
         )
            .into_response()
      },
      None => {
         (
            StatusCode::CONFLICT,
            "Cookie export is available only for complete cookie-authenticated accounts.",
         )
            .into_response()
      },
   }
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

pub(super) fn search_result(mut response: Response, empty: bool) -> Response {
   response.extensions_mut().insert(if empty {
      Outcome::Empty
   } else {
      Outcome::Success
   });
   response
}

fn outcome(response: &Response) -> Outcome {
   let status = response.status();
   if let Some(recorded) = response.extensions().get::<Outcome>() {
      if status.is_redirection() && matches!(recorded, Outcome::Success) {
         return Outcome::Redirect;
      }
      return *recorded;
   }
   match status {
      StatusCode::TOO_MANY_REQUESTS => Outcome::RateLimited,
      StatusCode::UNAUTHORIZED | StatusCode::PAYMENT_REQUIRED | StatusCode::FORBIDDEN => {
         Outcome::Rejected
      },
      StatusCode::REQUEST_TIMEOUT => Outcome::Failed,
      _ if status.is_server_error() => Outcome::Failed,
      // A redirect finished the request: the canonical-query redirect and the
      // pass redirect after a solved challenge both land here. Counting them as
      // "other" made normal navigation look like unexplained failures.
      _ if status.is_redirection() => Outcome::Redirect,
      _ => Outcome::Other,
   }
}

/// Local denials are recorded atomically with the quota check, including
/// the counts at that instant. Only add other *final* 429s here.
fn record_other_429(passes: &PassStore, endpoint: Endpoint, response: &Response) {
   if response.status() != StatusCode::TOO_MANY_REQUESTS
      || response
         .headers()
         .get("x-teapot-search")
         .is_some_and(|v| v == "limit")
   {
      return;
   }
   let cause = if matches!(outcome(response), Outcome::Challenged) {
      Throttle::Challenge
   } else {
      response
         .extensions()
         .get::<Throttle>()
         .copied()
         .unwrap_or(Throttle::Other)
   };
   let retry = response
      .headers()
      .get(header::RETRY_AFTER)
      .and_then(|s| s.to_str().ok()?.parse().ok());
   passes.record_other_429(endpoint, cause, retry);
}

pub(crate) async fn record_search(
   State((stats, passes)): State<(Option<StatsStore>, Arc<PassStore>)>,
   request: Request,
   next: Next,
) -> Response {
   let Some(route) = search_endpoint(request.uri().path()) else {
      return next.run(request).await;
   };
   if !matches!(*request.method(), Method::GET | Method::POST | Method::HEAD) {
      return next.run(request).await;
   }
   let endpoint = request
      .extensions()
      .get::<Endpoint>()
      .copied()
      .unwrap_or(route);
   let measured = stats.as_ref().filter(|_| request.method() != Method::HEAD);
   let start = measured.map(|stats| {
      stats.request_started();
      Instant::now()
   });
   let response = next.run(request).await;
   if let Some((stats, started_at)) = measured.zip(start) {
      stats.request_finished(outcome(&response), started_at.elapsed());
   }
   record_other_429(&passes, endpoint, &response);
   response
}

#[cfg(test)]
mod tests {
   use std::collections::BTreeMap;

   use super::*;
   use crate::types::SessionKind;

   #[test]
   fn dashboard_keeps_completed_latency_fields_and_exposes_only_measured_answers() {
      use crate::stats::{
         LatencySummary,
         RequestCounts,
      };

      let bucket = |answered_latency| {
         serde_json::to_value(Bucket::from(MinuteBucket {
            minute_unix: 60,
            counts: RequestCounts {
               success: 2,
               challenged: 8,
               ..RequestCounts::default()
            },
            latency: LatencySummary::new(10, 156, 120),
            answered_latency,
         }))
         .unwrap()
      };
      let old = bucket(LatencySummary::default());
      assert_eq!(old["latency_ms"], 16);
      assert_eq!(old["finished"], 10);
      assert_eq!(old["latency"]["sum_ms"], 156);
      assert_eq!(old["answered_latency"]["samples"], 0);
      assert!(old["answered_latency"]["avg_ms"].is_null());
      let mixed = bucket(LatencySummary::new(1, 120, 120));
      assert_eq!(mixed["latency_ms"], old["latency_ms"]);
      assert_eq!(mixed["answered_latency"]["samples"], 1);
      assert_eq!(mixed["answered_latency"]["avg_ms"], 120.0);
      assert_eq!(mixed["answered_latency"]["max_ms"], 120);
   }

   #[test]
   fn scopes_admin_and_search_paths() {
      for path in [
         "/admin",
         "/admin/fingerprint",
         "/admin/stats/data",
         "/admin/stats/fingerprints",
         "/import/admin",
         "/import/admin/index.md",
      ] {
         assert!(private_path(path));
      }
      for path in ["/administration", "/import", "/import/admins"] {
         assert!(!private_path(path));
      }
      for (path, endpoint) in [
         ("/search", Endpoint::Search),
         ("/search/rss", Endpoint::Rss),
         ("/alice/search", Endpoint::Profile),
         ("/alice/search/rss", Endpoint::ProfileRss),
         ("/api/search", Endpoint::Api),
         ("/api/communities/search", Endpoint::CommunityApi),
         ("/hashtag/rust", Endpoint::Hashtag),
         ("/alice/status/1/quotes", Endpoint::Quotes),
         ("/alice/statuses/1/quotes/index.md", Endpoint::Quotes),
      ] {
         assert_eq!(search_endpoint(path), Some(endpoint));
      }
      assert!(search_endpoint("/admin/stats").is_none());
      assert!(search_endpoint("/opensearch").is_none());
      assert!(search_endpoint("/api/communities/1/tweets").is_none());
      assert!(search_endpoint("/api/explore/search").is_none());
   }

   #[test]
   fn quota_denials_are_counted_once_and_never_blended_with_other_429s() {
      use crate::{
         passes::limits::Trigger,
         search_gate::SearchSource,
      };

      let passes = PassStore::for_tests(None, &[], &[], &[]);
      let take = || passes.take_search(None, Endpoint::Hashtag, SearchSource::Live);
      for _ in 0..passes.boost_market().settings.public.minute {
         take().unwrap();
      }
      let local = super::super::search_gate::limited(take().unwrap_err(), ());
      record_other_429(&passes, Endpoint::Hashtag, &local);
      record_other_429(&passes, Endpoint::Search, &StatusCode::OK.into_response());
      let mut challenge = StatusCode::TOO_MANY_REQUESTS.into_response();
      challenge.extensions_mut().insert(Outcome::Challenged);
      record_other_429(&passes, Endpoint::Profile, &challenge);
      record_other_429(
         &passes,
         Endpoint::Quotes,
         &Error::IpThrottled.into_response(),
      );
      record_other_429(
         &passes,
         Endpoint::Api,
         &Error::ClientBudgetExhausted.into_response(),
      );
      let panel = passes.limits_panel(60);
      assert_eq!(panel.traffic.total().blocked(), 1);
      assert_eq!(panel.events.len(), 4);
      assert_eq!(panel.traffic.other[Throttle::Challenge as usize], 1);
      assert_eq!(panel.traffic.other[Throttle::UpstreamIp as usize], 1);
      assert_eq!(panel.traffic.other[Throttle::UncachedBudget as usize], 1);
      assert_eq!(panel.events[0].trigger, Trigger::Other {
         cause:       Throttle::UncachedBudget,
         retry_after: Some(60),
      });
      assert_eq!(panel.events[1].endpoint, Endpoint::Quotes);
      assert_eq!(panel.events[3].endpoint, Endpoint::Hashtag);
   }

   #[test]
   fn navigation_including_a_tagged_redirect_is_not_a_timed_answer() {
      let mut redirect = StatusCode::SEE_OTHER.into_response();
      assert!(matches!(outcome(&redirect), Outcome::Redirect));
      redirect.extensions_mut().insert(Outcome::Success);
      assert!(matches!(outcome(&redirect), Outcome::Redirect));
      assert!(matches!(
         outcome(&search_result(StatusCode::OK.into_response(), false)),
         Outcome::Success
      ));
   }

   #[test]
   fn maintenance_refusals_do_not_mask_real_service_unavailability() {
      let blocked =
         super::super::search_gate::denied(StatusCode::SERVICE_UNAVAILABLE.into_response());
      assert!(matches!(outcome(&blocked), Outcome::Rejected));
      assert!(matches!(
         outcome(&StatusCode::SERVICE_UNAVAILABLE.into_response()),
         Outcome::Failed
      ));
   }

   #[test]
   fn duplicate_before_query_takes_last_value_without_error() {
      let uri: Uri = "/admin/stats/restrictions?before=12675&before=12625"
         .parse()
         .unwrap();
      let query = InvestigationQuery::from_uri(&uri);
      assert_eq!(query.before, Some(12625));

      let noisy: Uri = "/admin/stats/restrictions?q=alice&q=bob&seed=7bb05271&kind=2&kind=5&status=active&\
                        pool=view&before=999&before=bad&before=-3"
         .parse()
         .unwrap();
      let parsed = InvestigationQuery::from_uri(&noisy);
      assert_eq!(parsed.q.as_deref(), Some("bob"));
      assert_eq!(parsed.seed.as_deref(), Some("7bb05271"));
      assert_eq!(parsed.kind.as_deref(), Some("5"));
      assert_eq!(parsed.status.as_deref(), Some("active"));
      assert_eq!(parsed.pool.as_deref(), Some("view"));
      assert_eq!(parsed.before, Some(999));
      assert!(parsed.has_filters());

      let invalid_only: Uri = "/admin/stats/restrictions?before=notanumber"
         .parse()
         .unwrap();
      assert_eq!(InvestigationQuery::from_uri(&invalid_only).before, None);
   }

   #[test]
   fn investigation_query_to_uri_never_duplicates_parameters() {
      let initial: Uri = "/admin/stats/restrictions?q=@alice+test&kind=2&status=active&pool=view&\
                          before=12675&before=12625"
         .parse()
         .unwrap();
      let page1 = InvestigationQuery::from_uri(&initial);
      let uri2 = page1.to_uri("/admin/stats/restrictions", Some(Some(12575)));
      assert_eq!(uri2.matches("before=").count(), 1);
      assert_eq!(uri2.matches("q=").count(), 1);
      assert_eq!(uri2.matches("kind=").count(), 1);
      assert_eq!(uri2.matches("status=").count(), 1);
      assert_eq!(uri2.matches("pool=").count(), 1);
      assert!(uri2.contains("before=12575"));
      assert!(!uri2.contains("12625"));

      let page2 = InvestigationQuery::from_uri(&uri2.parse().unwrap());
      assert_eq!(page2.q.as_deref(), Some("@alice test"));
      assert_eq!(page2.before, Some(12575));

      let uri3 = page2.to_uri("/admin/stats/restrictions", Some(Some(12525)));
      assert_eq!(uri3.matches("before=").count(), 1);
      assert!(uri3.contains("before=12525"));

      let latest = page2.to_uri("/admin/stats/restrictions", Some(None));
      assert_eq!(latest.matches("before=").count(), 0);
      assert_eq!(latest.matches("q=").count(), 1);
      assert_eq!(latest.matches("pool=").count(), 1);
   }

   #[test]
   fn range_accepts_six_hours_and_last_valid_minutes() {
      assert_eq!(
         range_from_uri(&"/admin/stats?minutes=360".parse().unwrap()),
         360
      );
      assert_eq!(
         range_from_uri(
            &"/admin/stats?minutes=15&minutes=1440&minutes=999"
               .parse()
               .unwrap()
         ),
         1440
      );
      assert_eq!(range_from_uri(&"/admin/stats".parse().unwrap()), 60);
   }

   #[test]
   fn suspended_active_restriction_checks_suspended_or_retired() {
      let event = AccountEvent::new(7, Restriction::Suspended, "account/settings", "403");
      let mut account = crate::api::auth::AccountState {
         id:                        7,
         username:                  "alice".to_owned(),
         kind:                      SessionKind::Cookie,
         pool:                      "view",
         home_pool:                 "view",
         demoted_from_search:       false,
         available:                 true,
         has_auth_token:            true,
         ct0_present:               true,
         ct0_len:                   160,
         credentials_rejected:      false,
         search_banned:             false,
         profile_banned:            false,
         ct0_dead:                  false,
         suspended:                 false,
         retired:                   false,
         filters_cleared:           false,
         filters_retry_at:          0,
         filters_failed:            true,
         globally_limited:          false,
         limited_at:                None,
         profile_strikes:           0,
         active_calls:              0,
         last_active:               None,
         search_empty_streak:       0,
         search_empty_total:        0,
         search_non_empty_total:    0,
         search_rate_limited_total: 0,
         last_search_empty:         None,
         rate_limits:               BTreeMap::new(),
         refused_operations:        BTreeMap::new(),
         verified_operations:       BTreeMap::new(),
      };
      // `filters_failed` alone is not an active suspension.
      assert!(!active_restriction(&event, &account, 1_000));
      account.suspended = true;
      assert!(active_restriction(&event, &account, 1_000));
      account.suspended = false;
      account.retired = true;
      assert!(active_restriction(&event, &account, 1_000));

      let empty_event = AccountEvent::new(
         7,
         Restriction::SearchEmptyStreak,
         "sWZ1gDRWJeyq091NSuyu8A/SearchTimeline",
         "20 consecutive empty responses",
      );
      assert!(!active_restriction(&empty_event, &account, 1_000));
      account.search_empty_streak = SEARCH_EMPTY_STREAK_ALERT;
      assert!(active_restriction(&empty_event, &account, 1_000));

      // A move to the other pool is history the moment it is made: the
      // account is where it was sent, with nothing held against it there.
      let moved = AccountEvent::new(
         7,
         Restriction::Moved,
         "xOhkmRac04YFZmOzU9PJHg/TweetDetail",
         "X refused it TweetDetail 6 times in a row; moved from view-clean to search-pass",
      );
      assert!(!active_restriction(&moved, &account, 1_000));
   }

   #[tokio::test]
   async fn private_response_headers_cover_errors() {
      use tower::ServiceExt as _;
      let app = Router::new()
         .route("/admin/stats", get(|| async { StatusCode::FORBIDDEN }))
         .layer(axum::middleware::from_fn(admin_no_store));
      let response = app
         .oneshot(
            Request::builder()
               .uri("/admin/stats")
               .body(axum::body::Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();
      assert_eq!(response.status(), StatusCode::FORBIDDEN);
      assert_eq!(
         response.headers()[header::CACHE_CONTROL],
         "private, no-store"
      );
      assert_eq!(
         response.headers()["cloudflare-cdn-cache-control"],
         "no-store"
      );
   }

   #[test]
   fn a_resurrection_is_reported_apart_from_the_settings_write_after_it() {
      // What the first sweep of the stale pool met on every account: a new
      // token, then the settings write refused.
      let refused = Resurrected {
         issued:   true,
         was_dead: true,
         safety:   SafetyWrite::NotWritten(Error::UserSuspended("Status 403".into())),
      };
      let summary = resurrection_summary(&refused);
      assert!(
         summary.starts_with("X issued a new ct0 and the account left the stale pool."),
         "{summary}"
      );
      assert!(
         summary.contains("Search safety was not turned off"),
         "{summary}"
      );
      assert!(!summary.contains("User suspended"), "{summary}");

      let kept = Resurrected {
         issued:   false,
         was_dead: false,
         safety:   SafetyWrite::Written,
      };
      assert_eq!(
         resurrection_summary(&kept),
         "X accepted the ct0 already stored. Search safety was turned off."
      );

      let mut note = Some("HTTP 403 code 353".to_owned());
      add_note(&mut note, "Saved");
      assert_eq!(note.as_deref(), Some("HTTP 403 code 353. Saved"));
      let mut empty = None;
      add_note(&mut empty, "Saved");
      assert_eq!(empty.as_deref(), Some("Saved"));
   }

   #[test]
   fn parse_ct0_input_supports_raw_header_and_json_formats() {
      let token = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
      assert_eq!(parse_ct0_input(token).unwrap(), token);
      assert_eq!(
         parse_ct0_input(&format!("  \"{token}\" \n")).unwrap(),
         token
      );
      assert_eq!(parse_ct0_input(&format!("ct0={token};")).unwrap(), token);
      assert_eq!(
         parse_ct0_input(&format!(
            "Cookie: auth_token=deadbeef; ct0={token}; lang=en"
         ))
         .unwrap(),
         token
      );
      assert_eq!(
         parse_ct0_input(&format!(
            r#"[{{"name":"auth_token","value":"x"}},{{"name":"ct0","value":"{token}"}}]"#
         ))
         .unwrap(),
         token
      );
      assert_eq!(
         parse_ct0_input(&format!(r#"{{"ct0":"{token}"}}"#)).unwrap(),
         token
      );
      assert_eq!(
         parse_ct0_input(&format!(r#"{{"name":"ct0","value":"{token}"}}"#)).unwrap(),
         token
      );

      for bad in [
         "",
         "   ",
         "has space",
         "ct0=",
         "auth_token=only",
         r#"[{"name":"auth_token","value":"abc"}]"#,
         &"a".repeat(600),
      ] {
         assert!(parse_ct0_input(bad).is_err(), "should reject {bad:?}");
      }
   }

   #[test]
   fn out_accounts_query_round_trips_and_scopes_cleanly() {
      let uri: Uri = "/admin/stats/out?op=SearchTimeline&reason=ct0_dead&q=alice&sort=id_desc&\
                      page=3"
         .parse()
         .unwrap();
      let query = OutAccountsQuery::from_uri(&uri);
      assert_eq!(query.op.as_deref(), Some("SearchTimeline"));
      assert_eq!(query.reason.as_deref(), Some("ct0_dead"));
      assert_eq!(query.q.as_deref(), Some("alice"));
      assert_eq!(query.sort.as_deref(), Some("id_desc"));
      assert_eq!(query.page, 3);
      assert!(query.has_filters());

      let switched = query.with_scope(Some("UserTweets"), None);
      assert!(switched.contains("op=UserTweets"));
      assert!(!switched.contains("reason="));
      assert!(!switched.contains("page="));
      assert!(switched.contains("q=alice"));

      let with_reason = query.with_reason(Some("unverified"));
      assert!(with_reason.contains("op=SearchTimeline"));
      assert!(with_reason.contains("reason=unverified"));
      assert!(!with_reason.contains("page="));

      assert_eq!(parse_probe_mode(None).unwrap(), ProbeMode::Health);
      assert_eq!(parse_probe_mode(Some("health")).unwrap(), ProbeMode::Health);
      assert_eq!(parse_probe_mode(Some("search")).unwrap(), ProbeMode::Search);
      assert!(parse_probe_mode(Some("invalid")).is_err());
   }
}
