//! Recently imported accounts page (`/admin/stats/recent`) and its JSON
//! data endpoint (`/admin/stats/recent/data`).
//!
//! Lists stored accounts in reverse import order (`ordinal DESC`), enriched
//! live with in-memory runtime health, verification status, pinned residential
//! proxy provider, and latest restriction evidence. Never renders or returns
//! credential secrets.

use std::{
   collections::{
      BTreeMap,
      HashMap,
      HashSet,
   },
   future::Future,
   time::Duration,
};

use axum::{
   Json,
   Router,
   extract::{
      Request,
      State,
   },
   http::{
      StatusCode,
      Uri,
   },
   response::{
      Html,
      IntoResponse as _,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde::Serialize;

use super::import::administrator;
use crate::{
   AppState,
   accounts::{
      ImportBatchRecord,
      ImportVelocity,
      ImportedAccountRecord,
   },
   api::auth::AccountState,
   stats::AccountEvent,
   types::{
      AccountPool,
      Prefs,
      SessionKind,
      operation_name,
   },
   views::admin_stats as view,
};

pub(crate) const RECENT_PATH: &str = "/admin/stats/recent";
const RECENT_PAGE_SIZE: usize = 50;
const RECENT_BATCHES_LIMIT: i64 = 25;
const DEFAULT_COHORT_LIMIT: i64 = 250;

/// Mutually-exclusive live health bucket for an imported account, used for
/// cohort survival KPIs and the distribution bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AccountHealthBucket {
   NotLoaded,
   Reserve,
   Selling,
   Sold,
   Dead,
   Suspended,
   StaleCt0,
   Degraded,
   AwaitingVerify,
   Healthy,
}

impl AccountHealthBucket {
   #[must_use]
   pub(crate) const fn is_healthy(self) -> bool {
      matches!(self, Self::Healthy)
   }

   #[must_use]
   pub(crate) const fn is_non_operational(self) -> bool {
      matches!(self, Self::Reserve | Self::Selling | Self::Sold)
   }

   #[must_use]
   pub(crate) const fn is_awaiting(self) -> bool {
      matches!(self, Self::AwaitingVerify | Self::NotLoaded)
   }

   #[must_use]
   pub(crate) const fn is_degraded_or_ct0(self) -> bool {
      matches!(self, Self::Degraded | Self::StaleCt0)
   }
}

/// Cohort window selector for `/admin/stats/recent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecentScope {
   Count(i64),
   All,
}

impl Default for RecentScope {
   fn default() -> Self {
      Self::Count(DEFAULT_COHORT_LIMIT)
   }
}

impl RecentScope {
   #[must_use]
   pub(crate) fn parse(raw: &str) -> Option<Self> {
      match raw.trim().to_ascii_lowercase().as_str() {
         "50" => Some(Self::Count(50)),
         "100" => Some(Self::Count(100)),
         "250" => Some(Self::Count(250)),
         "500" => Some(Self::Count(500)),
         "1000" => Some(Self::Count(1000)),
         "all" => Some(Self::All),
         _ => None,
      }
   }

   #[must_use]
   pub(crate) const fn as_str(self) -> &'static str {
      match self {
         Self::Count(50) => "50",
         Self::Count(100) => "100",
         Self::Count(250) => "250",
         Self::Count(500) => "500",
         Self::Count(1000) => "1000",
         Self::Count(_) => "250",
         Self::All => "all",
      }
   }

   #[must_use]
   pub(crate) const fn sql_limit(self) -> Option<i64> {
      match self {
         Self::Count(count) => Some(count),
         Self::All => None,
      }
   }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RecentAccountsQuery {
   pub scope:  RecentScope,
   pub batch:  Option<i64>,
   pub status: Option<String>,
   pub pool:   Option<String>,
   pub source: Option<String>,
   pub proxy:  Option<String>,
   pub q:      Option<String>,
   pub page:   usize,
}

impl Default for RecentAccountsQuery {
   fn default() -> Self {
      Self {
         scope:  RecentScope::default(),
         batch:  None,
         status: None,
         pool:   None,
         source: None,
         proxy:  None,
         q:      None,
         page:   1,
      }
   }
}

impl RecentAccountsQuery {
   #[must_use]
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
            "limit" => {
               if let Some(scope) = RecentScope::parse(trimmed) {
                  parsed.scope = scope;
               }
            },
            "batch" => {
               if let Ok(id) = trimmed.parse::<i64>()
                  && id > 0
               {
                  parsed.batch = Some(id);
               }
            },
            "status" => {
               parsed.status = match trimmed {
                  "healthy" | "awaiting" | "degraded" | "demoted" | "suspended" | "ct0_dead"
                  | "dead" | "no_ct0" | "not_loaded" | "reserve" | "selling" | "sold"
                  | "non_operational" => Some(trimmed.to_owned()),
                  _ => None,
               };
            },
            "pool" => {
               parsed.pool = match trimmed {
                  "search"
                  | "search-pass"
                  | "view"
                  | "view-clean"
                  | "view-pass"
                  | "reserve"
                  | "selling"
                  | "selling-suspended"
                  | "sold"
                  | "demoted"
                  | "ct0_dead"
                  | "rejected" => Some(trimmed.to_owned()),
                  _ => None,
               };
            },
            "source" => {
               parsed.source = match trimmed {
                  "manual" | "autobuy" | "autoreg" | "x-login" | "cli" | "import" | "legacy" => {
                     Some(trimmed.to_owned())
                  },
                  _ => None,
               };
            },
            "proxy" => {
               if trimmed.len() <= 80 && !trimmed.eq_ignore_ascii_case("all") {
                  parsed.proxy = Some(trimmed.to_owned());
               }
            },
            "q" => parsed.q = Some(trimmed.to_owned()),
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

   #[must_use]
   pub(crate) fn has_filters(&self) -> bool {
      self.batch.is_some()
         || self.status.is_some()
         || self.pool.is_some()
         || self.source.is_some()
         || self.proxy.is_some()
         || self.q.as_deref().is_some_and(|val| !val.trim().is_empty())
   }

   #[must_use]
   pub(crate) fn to_uri(&self, base_path: &str, page_override: Option<usize>) -> String {
      let mut serializer = form_urlencoded::Serializer::new(String::new());
      let mut any = false;
      if self.batch.is_none() && self.scope != RecentScope::default() {
         serializer.append_pair("limit", self.scope.as_str());
         any = true;
      }
      if let Some(batch) = self.batch {
         serializer.append_pair("batch", &batch.to_string());
         any = true;
      }
      if let Some(status) = self.status.as_deref() {
         serializer.append_pair("status", status);
         any = true;
      }
      if let Some(pool) = self.pool.as_deref() {
         serializer.append_pair("pool", pool);
         any = true;
      }
      if let Some(source) = self.source.as_deref() {
         serializer.append_pair("source", source);
         any = true;
      }
      if let Some(proxy) = self.proxy.as_deref() {
         serializer.append_pair("proxy", proxy);
         any = true;
      }
      if let Some(q) = self
         .q
         .as_deref()
         .map(str::trim)
         .filter(|val| !val.is_empty())
      {
         serializer.append_pair("q", q);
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

   #[must_use]
   pub(crate) fn with_scope(&self, scope: RecentScope) -> String {
      Self {
         scope,
         batch: None,
         status: self.status.clone(),
         pool: self.pool.clone(),
         source: self.source.clone(),
         proxy: self.proxy.clone(),
         q: self.q.clone(),
         page: 1,
      }
      .to_uri(RECENT_PATH, Some(1))
   }

   #[must_use]
   pub(crate) fn with_status(&self, status: Option<&str>) -> String {
      Self {
         scope:  self.scope,
         batch:  self.batch,
         status: status.map(str::to_owned),
         pool:   self.pool.clone(),
         source: self.source.clone(),
         proxy:  self.proxy.clone(),
         q:      self.q.clone(),
         page:   1,
      }
      .to_uri(RECENT_PATH, Some(1))
   }

   #[must_use]
   pub(crate) fn with_proxy(&self, proxy: Option<&str>) -> String {
      Self {
         scope:  self.scope,
         batch:  self.batch,
         status: self.status.clone(),
         pool:   self.pool.clone(),
         source: self.source.clone(),
         proxy:  proxy.map(str::to_owned),
         q:      self.q.clone(),
         page:   1,
      }
      .to_uri(RECENT_PATH, Some(1))
   }

   #[must_use]
   pub(crate) fn with_batch(&self, batch: Option<i64>) -> String {
      Self {
         scope: self.scope,
         batch,
         status: None,
         pool: None,
         source: None,
         proxy: None,
         q: None,
         page: 1,
      }
      .to_uri(RECENT_PATH, Some(1))
   }
}

/// Cohort-wide survival and flag totals computed before status/search filters.
#[derive(Debug, Clone, Default, Serialize)]
pub(crate) struct CohortSummary {
   pub cohort_total:         usize,
   pub healthy:              usize,
   pub verified_search:      usize,
   pub healthy_view:         usize,
   pub reserve:              usize,
   pub selling:              usize,
   pub sold:                 usize,
   pub selling_suspended:    usize,
   pub awaiting_verify:      usize,
   pub not_loaded:           usize,
   pub degraded:             usize,
   pub stale_ct0:            usize,
   pub suspended_bucket:     usize,
   pub dead:                 usize,
   pub flag_demoted:         usize,
   pub flag_suspended:       usize,
   pub flag_ct0_dead:        usize,
   pub flag_dead:            usize,
   pub flag_no_ct0:          usize,
   pub flag_filters_cleared: usize,
   pub flag_filters_failed:  usize,
}

impl CohortSummary {
   #[must_use]
   pub(crate) const fn non_operational(&self) -> usize {
      self.reserve + self.selling + self.sold
   }

   #[must_use]
   pub(crate) const fn operational_cohort_total(&self) -> usize {
      self.cohort_total.saturating_sub(self.non_operational())
   }

   #[must_use]
   pub(crate) fn survival_percent(&self) -> Option<f64> {
      let op = self.operational_cohort_total();
      (op > 0).then(|| 100.0 * self.healthy as f64 / op as f64)
   }
}

/// Survival breakdown by pinned residential proxy provider within the cohort.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct ProxyBreakdownRow {
   pub key:             String,
   pub label:           String,
   pub total:           usize,
   pub healthy:         usize,
   pub non_operational: usize,
   pub awaiting:        usize,
   pub degraded_ct0:    usize,
   pub suspended_dead:  usize,
}

/// One recent import batch enriched with live health of its tagged accounts.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct BatchSummaryRow {
   pub batch:            ImportBatchRecord,
   pub tracked_accounts: usize,
   pub healthy:          usize,
   pub non_operational:  usize,
   pub awaiting:         usize,
   pub degraded_ct0:     usize,
   pub suspended_dead:   usize,
}

/// One row on `/admin/stats/recent`, combining stored import metadata, live
/// runtime state, pinned proxy provider, and latest restriction evidence.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct RecentAccountRow {
   pub id:                        i64,
   pub ordinal:                   i64,
   pub username:                  String,
   pub kind:                      SessionKind,
   pub pool:                      &'static str,
   pub home_pool:                 &'static str,
   pub loaded:                    bool,
   pub imported_at:               Option<i64>,
   pub import_source:             Option<String>,
   pub import_batch_id:           Option<i64>,
   pub proxy_provider:            Option<String>,
   pub health:                    AccountHealthBucket,
   pub demoted_from_search:       bool,
   pub available:                 bool,
   pub has_auth_token:            bool,
   pub ct0_present:               bool,
   pub ct0_len:                   Option<usize>,
   pub credentials_rejected:      bool,
   pub ct0_dead:                  bool,
   pub suspended:                 bool,
   pub retired:                   bool,
   pub search_banned:             bool,
   pub profile_banned:            bool,
   pub filters_cleared:           bool,
   pub filters_failed:            bool,
   pub globally_limited:          bool,
   pub verified_search:           bool,
   pub refused_operations:        Vec<String>,
   pub last_active:               Option<i64>,
   pub search_empty_streak:       u32,
   pub search_empty_total:        u64,
   pub search_non_empty_total:    u64,
   pub search_rate_limited_total: u64,
   pub search_remaining:          Option<i32>,
   pub search_limit:              Option<i32>,
   pub latest_event:              Option<AccountEvent>,
   /// How a registered account was created, in a line.
   pub made_with:                 Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct RecentAccountsPageData {
   pub total_stored:    i64,
   pub velocity:        ImportVelocity,
   pub active_batch:    Option<ImportBatchRecord>,
   pub summary:         CohortSummary,
   pub proxy_options:   Vec<String>,
   pub proxy_breakdown: Vec<ProxyBreakdownRow>,
   pub batches:         Vec<BatchSummaryRow>,
   pub total_filtered:  usize,
   pub page:            usize,
   pub total_pages:     usize,
   pub page_size:       usize,
   pub accounts:        Vec<RecentAccountRow>,
   pub now:             i64,
   pub store_error:     Option<String>,
}

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn theme(&self, jar: &CookieJar) -> String;
   fn snapshot(
      &self,
      query: &RecentAccountsQuery,
   ) -> impl Future<Output = RecentAccountsPageData> + Send;
}

impl Backend for AppState {
   async fn administrator(&self, jar: &CookieJar) -> bool {
      administrator(self, jar).await
   }

   fn theme(&self, jar: &CookieJar) -> String {
      Prefs::from_cookies(jar, &self.config).theme
   }

   async fn snapshot(&self, query: &RecentAccountsQuery) -> RecentAccountsPageData {
      build_snapshot(self, query).await
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route(RECENT_PATH, get(page::<B>))
      .route("/admin/stats/recent/data", get(data::<B>))
}

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   let query = RecentAccountsQuery::from_uri(request.uri());
   let snapshot = state.snapshot(&query).await;
   let canonical_uri = query.to_uri(RECENT_PATH, Some(snapshot.page));
   Html(view::recent_accounts(&theme, &snapshot, &query, &canonical_uri).into_string())
      .into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let query = RecentAccountsQuery::from_uri(request.uri());
   Json(state.snapshot(&query).await).into_response()
}

fn classify_account(stored_pool: &str, state: Option<&AccountState>) -> AccountHealthBucket {
   if let Some(acct) = state {
      if acct.credentials_rejected || acct.retired || acct.pool == "rejected" {
         return AccountHealthBucket::Dead;
      }
      if acct.ct0_dead || acct.pool == "ct0_dead" {
         return AccountHealthBucket::StaleCt0;
      }
      if acct.suspended || acct.search_banned || acct.profile_banned {
         return AccountHealthBucket::Suspended;
      }
      if acct.demoted_from_search || acct.globally_limited || !acct.refused_operations.is_empty() {
         return AccountHealthBucket::Degraded;
      }
      let verified_search = acct.verified_operations.contains_key("SearchTimeline");
      if matches!(acct.pool, "search" | "search-pass") && !verified_search {
         return AccountHealthBucket::AwaitingVerify;
      }
      return AccountHealthBucket::Healthy;
   }

   match stored_pool.trim().to_ascii_lowercase().as_str() {
      "reserve" => AccountHealthBucket::Reserve,
      "selling" | "selling_claimed" => AccountHealthBucket::Selling,
      "selling-suspended" | "selling_suspended_claimed" => AccountHealthBucket::Suspended,
      "sold" => AccountHealthBucket::Sold,
      "selling_dead" | "rejected" => AccountHealthBucket::Dead,
      "ct0_dead" => AccountHealthBucket::StaleCt0,
      _ => AccountHealthBucket::NotLoaded,
   }
}

fn stored_pool_label(raw: &str) -> &'static str {
   if raw.eq_ignore_ascii_case("selling_dead") || raw.eq_ignore_ascii_case("rejected") {
      "rejected"
   } else if raw.eq_ignore_ascii_case("ct0_dead") {
      "ct0_dead"
   } else {
      AccountPool::from_stored(raw).as_str()
   }
}

fn search_quota(acct: &AccountState, now: i64) -> (Option<i32>, Option<i32>) {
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
}

fn build_row(
   record: ImportedAccountRecord,
   live: Option<&AccountState>,
   proxy_provider: Option<String>,
   now: i64,
) -> RecentAccountRow {
   let health = classify_account(&record.stored_pool, live);
   if let Some(acct) = live {
      let (search_remaining, search_limit) = search_quota(acct, now);
      let verified_search = acct.verified_operations.contains_key("SearchTimeline");
      let mut refused_operations: Vec<String> = acct.refused_operations.keys().cloned().collect();
      refused_operations.sort_unstable();
      let username = if acct.username.is_empty() {
         record.username
      } else {
         acct.username.clone()
      };
      RecentAccountRow {
         id: record.id,
         ordinal: record.ordinal,
         username,
         kind: acct.kind,
         pool: acct.pool,
         home_pool: acct.home_pool,
         loaded: true,
         imported_at: record.imported_at,
         import_source: record.import_source,
         import_batch_id: record.import_batch_id,
         proxy_provider,
         health,
         demoted_from_search: acct.demoted_from_search,
         available: acct.available,
         has_auth_token: acct.has_auth_token,
         ct0_present: acct.ct0_present,
         ct0_len: Some(acct.ct0_len),
         credentials_rejected: acct.credentials_rejected,
         ct0_dead: acct.ct0_dead,
         suspended: acct.suspended,
         retired: acct.retired,
         search_banned: acct.search_banned,
         profile_banned: acct.profile_banned,
         filters_cleared: acct.filters_cleared,
         filters_failed: acct.filters_failed,
         globally_limited: acct.globally_limited,
         verified_search,
         refused_operations,
         last_active: acct.last_active,
         search_empty_streak: acct.search_empty_streak,
         search_empty_total: acct.search_empty_total,
         search_non_empty_total: acct.search_non_empty_total,
         search_rate_limited_total: acct.search_rate_limited_total,
         search_remaining,
         search_limit,
         latest_event: None,
         made_with: None,
      }
   } else {
      let pool = stored_pool_label(&record.stored_pool);
      let is_selling_suspended = pool == "selling-suspended";
      let is_rejected = pool == "rejected";
      let is_ct0_dead = pool == "ct0_dead";
      let demoted = matches!(pool, "view" | "view-pass" | "ct0_dead" | "rejected")
         && AccountPool::from_stored(&record.demoted_from).is_search();
      RecentAccountRow {
         id: record.id,
         ordinal: record.ordinal,
         username: record.username,
         kind: record.kind,
         pool,
         home_pool: pool,
         loaded: false,
         imported_at: record.imported_at,
         import_source: record.import_source,
         import_batch_id: record.import_batch_id,
         proxy_provider,
         health,
         demoted_from_search: demoted,
         available: false,
         has_auth_token: record.has_auth_token,
         ct0_present: record.has_ct0,
         ct0_len: None,
         credentials_rejected: is_rejected,
         ct0_dead: is_ct0_dead,
         suspended: is_selling_suspended,
         retired: is_rejected,
         search_banned: false,
         profile_banned: false,
         filters_cleared: false,
         filters_failed: false,
         globally_limited: false,
         verified_search: false,
         refused_operations: Vec::new(),
         last_active: None,
         search_empty_streak: 0,
         search_empty_total: 0,
         search_non_empty_total: 0,
         search_rate_limited_total: 0,
         search_remaining: None,
         search_limit: None,
         latest_event: None,
         made_with: None,
      }
   }
}

fn matches_filters(row: &RecentAccountRow, query: &RecentAccountsQuery) -> bool {
   if let Some(status) = query.status.as_deref() {
      let ok = match status {
         "healthy" => row.health == AccountHealthBucket::Healthy,
         "awaiting" => row.health.is_awaiting(),
         "reserve" => row.health == AccountHealthBucket::Reserve,
         "selling" => row.health == AccountHealthBucket::Selling,
         "sold" => row.health == AccountHealthBucket::Sold,
         "non_operational" => row.health.is_non_operational(),
         "degraded" => row.health == AccountHealthBucket::Degraded,
         "demoted" => row.demoted_from_search,
         "suspended" => row.suspended || row.health == AccountHealthBucket::Suspended,
         "ct0_dead" => row.ct0_dead,
         "dead" => row.credentials_rejected || row.retired,
         "no_ct0" => row.kind == SessionKind::Cookie && !row.ct0_present,
         "not_loaded" => row.health == AccountHealthBucket::NotLoaded,
         _ => true,
      };
      if !ok {
         return false;
      }
   }
   if let Some(pool) = query.pool.as_deref() {
      let ok = match pool {
         "demoted" => row.demoted_from_search,
         "view-clean" => row.pool == "view" && !row.suspended,
         other => row.pool == other,
      };
      if !ok {
         return false;
      }
   }
   if let Some(source) = query.source.as_deref() {
      let ok = match source {
         "legacy" => row.import_source.is_none(),
         other => row.import_source.as_deref() == Some(other),
      };
      if !ok {
         return false;
      }
   }
   if let Some(proxy) = query.proxy.as_deref() {
      let ok = if proxy == "none" {
         row.proxy_provider.is_none()
      } else {
         row.proxy_provider.as_deref() == Some(proxy)
      };
      if !ok {
         return false;
      }
   }
   if let Some(raw_q) = query
      .q
      .as_deref()
      .map(str::trim)
      .filter(|val| !val.is_empty())
   {
      let needle = raw_q.trim_start_matches('@').to_ascii_lowercase();
      let id_match = raw_q
         .trim_start_matches('#')
         .parse::<i64>()
         .is_ok_and(|id| row.id == id || row.ordinal == id);
      let name_match =
         !needle.is_empty() && row.username.to_ascii_lowercase().contains(&needle);
      if !id_match && !name_match {
         return false;
      }
   }
   true
}

fn summarize_cohort(rows: &[RecentAccountRow]) -> (CohortSummary, Vec<String>, Vec<ProxyBreakdownRow>) {
   let mut summary = CohortSummary {
      cohort_total: rows.len(),
      ..CohortSummary::default()
   };
   let mut by_proxy: BTreeMap<String, ProxyBreakdownRow> = BTreeMap::new();
   let mut providers = HashSet::new();

   for row in rows {
      match row.health {
         AccountHealthBucket::Healthy => {
            summary.healthy += 1;
            if row.verified_search {
               summary.verified_search += 1;
            } else {
               summary.healthy_view += 1;
            }
         },
         AccountHealthBucket::Reserve => summary.reserve += 1,
         AccountHealthBucket::Selling => summary.selling += 1,
         AccountHealthBucket::Sold => summary.sold += 1,
         AccountHealthBucket::AwaitingVerify => summary.awaiting_verify += 1,
         AccountHealthBucket::NotLoaded => summary.not_loaded += 1,
         AccountHealthBucket::Degraded => summary.degraded += 1,
         AccountHealthBucket::StaleCt0 => summary.stale_ct0 += 1,
         AccountHealthBucket::Suspended => {
            summary.suspended_bucket += 1;
            if row.pool == "selling-suspended" {
               summary.selling_suspended += 1;
            }
         },
         AccountHealthBucket::Dead => summary.dead += 1,
      }
      if row.demoted_from_search {
         summary.flag_demoted += 1;
      }
      if row.suspended {
         summary.flag_suspended += 1;
      }
      if row.ct0_dead {
         summary.flag_ct0_dead += 1;
      }
      if row.credentials_rejected || row.retired {
         summary.flag_dead += 1;
      }
      if row.kind == SessionKind::Cookie && !row.ct0_present {
         summary.flag_no_ct0 += 1;
      }
      if row.filters_cleared {
         summary.flag_filters_cleared += 1;
      }
      if row.filters_failed {
         summary.flag_filters_failed += 1;
      }

      let (proxy_key, proxy_label) = match row.proxy_provider.as_deref() {
         Some(provider) => {
            providers.insert(provider.to_owned());
            (provider.to_owned(), provider.to_owned())
         },
         None => ("none".to_owned(), "Direct / unassigned".to_owned()),
      };
      let entry = by_proxy.entry(proxy_key.clone()).or_insert_with(|| {
         ProxyBreakdownRow {
            key:             proxy_key,
            label:           proxy_label,
            total:           0,
            healthy:         0,
            non_operational: 0,
            awaiting:        0,
            degraded_ct0:    0,
            suspended_dead:  0,
         }
      });
      entry.total += 1;
      if row.health.is_healthy() {
         entry.healthy += 1;
      } else if row.health.is_non_operational() {
         entry.non_operational += 1;
      } else if row.health.is_awaiting() {
         entry.awaiting += 1;
      } else if row.health.is_degraded_or_ct0() {
         entry.degraded_ct0 += 1;
      } else {
         entry.suspended_dead += 1;
      }
   }

   let mut proxy_options: Vec<String> = providers.into_iter().collect();
   proxy_options.sort_unstable();

   let mut proxy_breakdown: Vec<ProxyBreakdownRow> = if proxy_options.is_empty() {
      Vec::new()
   } else {
      by_proxy.into_values().collect()
   };
   proxy_breakdown.sort_unstable_by(|left, right| {
      (left.key == "none")
         .cmp(&(right.key == "none"))
         .then_with(|| right.total.cmp(&left.total))
         .then_with(|| left.label.cmp(&right.label))
   });

   (summary, proxy_options, proxy_breakdown)
}

fn summarize_batches(
   records: Vec<ImportBatchRecord>,
   batch_accounts: &HashMap<i64, Vec<(i64, String)>>,
   states: &HashMap<i64, AccountState>,
) -> Vec<BatchSummaryRow> {
   records
      .into_iter()
      .map(|batch| {
         let entries = batch_accounts
            .get(&batch.id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
         let mut healthy = 0;
         let mut non_operational = 0;
         let mut awaiting = 0;
         let mut degraded_ct0 = 0;
         let mut suspended_dead = 0;
         for (id, stored_pool) in entries {
            let bucket = classify_account(stored_pool, states.get(id));
            if bucket.is_healthy() {
               healthy += 1;
            } else if bucket.is_non_operational() {
               non_operational += 1;
            } else if bucket.is_awaiting() {
               awaiting += 1;
            } else if bucket.is_degraded_or_ct0() {
               degraded_ct0 += 1;
            } else {
               suspended_dead += 1;
            }
         }
         BatchSummaryRow {
            tracked_accounts: entries.len(),
            healthy,
            non_operational,
            awaiting,
            degraded_ct0,
            suspended_dead,
            batch,
         }
      })
      .collect()
}

async fn build_snapshot(state: &AppState, query: &RecentAccountsQuery) -> RecentAccountsPageData {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   let (records_res, stats_res, velocity_res, batches_res, active_batch_res) = tokio::join!(
      state
         .accounts
         .recent_imported_accounts(query.scope.sql_limit(), query.batch),
      state.accounts.stats(),
      state.accounts.import_velocity(now),
      state
         .accounts
         .recent_import_batch_records(RECENT_BATCHES_LIMIT),
      async {
         match query.batch {
            Some(batch_id) => state.accounts.import_batch_record(batch_id).await.ok().flatten(),
            None => None,
         }
      }
   );

   let mut store_error = None;
   let records = match records_res {
      Ok(rows) => rows,
      Err(err) => {
         store_error = Some(err.to_string());
         Vec::new()
      },
   };
   let total_stored = stats_res
      .map(|stats| stats.total)
      .unwrap_or_else(|_| i64::try_from(state.api.sessions.len()).unwrap_or(0));
   let velocity = velocity_res.unwrap_or_default();
   let batch_records = batches_res.unwrap_or_default();
   let batch_ids: Vec<i64> = batch_records.iter().map(|batch| batch.id).collect();
   let batch_accounts = state
      .accounts
      .batch_account_pools(&batch_ids)
      .await
      .unwrap_or_default();

   let mut all_ids: Vec<i64> = records.iter().map(|row| row.id).collect();
   for entries in batch_accounts.values() {
      all_ids.extend(entries.iter().map(|(id, _)| *id));
   }
   all_ids.sort_unstable();
   all_ids.dedup();
   let live_states = state.api.sessions.account_states(&all_ids).await;

   let cohort_rows: Vec<RecentAccountRow> = records
      .into_iter()
      .map(|record| {
         let live = live_states.get(&record.id);
         let proxy = state.residential_proxies.provider_for_account(record.id);
         build_row(record, live, proxy, now)
      })
      .collect();

   let (summary, proxy_options, proxy_breakdown) = summarize_cohort(&cohort_rows);
   let batches = summarize_batches(batch_records, &batch_accounts, &live_states);

   let filtered: Vec<RecentAccountRow> = cohort_rows
      .into_iter()
      .filter(|row| matches_filters(row, query))
      .collect();
   let total_filtered = filtered.len();
   let total_pages = total_filtered.div_ceil(RECENT_PAGE_SIZE).max(1);
   let page = query.page.clamp(1, total_pages);
   let offset = (page - 1) * RECENT_PAGE_SIZE;
   let mut page_rows: Vec<RecentAccountRow> = filtered
      .into_iter()
      .skip(offset)
      .take(RECENT_PAGE_SIZE)
      .collect();

   let page_ids: Vec<i64> = page_rows.iter().map(|row| row.id).collect();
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
      HashMap::new()
   };
   let mut made_with: HashMap<i64, String> = if page_ids.is_empty() {
      HashMap::new()
   } else {
      state
         .signups
         .load(None)
         .await
         .unwrap_or_default()
         .into_iter()
         .map(|signup| (signup.id, signup.summary()))
         .collect()
   };
   for row in &mut page_rows {
      row.latest_event = latest_events.remove(&row.id);
      row.made_with = made_with.remove(&row.id);
   }

   RecentAccountsPageData {
      total_stored,
      velocity,
      active_batch: active_batch_res,
      summary,
      proxy_options,
      proxy_breakdown,
      batches,
      total_filtered,
      page,
      total_pages,
      page_size: RECENT_PAGE_SIZE,
      accounts: page_rows,
      now,
      store_error,
   }
}

#[cfg(test)]
mod tests {
   use axum::{
      body::{
         Body,
         to_bytes,
      },
      http::{
         Method,
         header,
      },
   };
   use serde_json::Value;
   use tower::ServiceExt as _;

   use super::*;
   use crate::passes::SESSION_COOKIE;

   const ADMIN: &str = "synthetic-admin-cookie";

   #[derive(Clone)]
   struct Fixture {
      data: RecentAccountsPageData,
   }

   impl Backend for Fixture {
      async fn administrator(&self, jar: &CookieJar) -> bool {
         jar.get(SESSION_COOKIE)
            .is_some_and(|cookie| cookie.value() == ADMIN)
      }

      fn theme(&self, _: &CookieJar) -> String {
         "dark".to_owned()
      }

      async fn snapshot(&self, _: &RecentAccountsQuery) -> RecentAccountsPageData {
         self.data.clone()
      }
   }

   fn sample_state(id: i64, pool: &'static str, verified_search: bool) -> AccountState {
      let mut verified_operations = BTreeMap::new();
      if verified_search {
         verified_operations.insert("SearchTimeline".to_owned(), 1_796_637_000);
      }
      AccountState {
         id,
         username: format!("user_{id}"),
         kind: SessionKind::Cookie,
         pool,
         home_pool: pool,
         demoted_from_search: false,
         available: true,
         has_auth_token: true,
         ct0_present: true,
         ct0_len: 160,
         credentials_rejected: false,
         search_banned: false,
         profile_banned: false,
         ct0_dead: false,
         suspended: false,
         retired: false,
         filters_cleared: true,
         filters_retry_at: 0,
         filters_failed: false,
         globally_limited: false,
         limited_at: None,
         profile_strikes: 0,
         active_calls: 0,
         last_active: Some(1_796_637_500),
         search_empty_streak: 0,
         search_empty_total: 1,
         search_non_empty_total: 14,
         search_rate_limited_total: 0,
         last_search_empty: None,
         rate_limits: BTreeMap::new(),
         refused_operations: BTreeMap::new(),
         verified_operations,
      }
   }

   fn sample_page_data() -> RecentAccountsPageData {
      let healthy = build_row(
         ImportedAccountRecord {
            id:              9234,
            ordinal:         8957,
            username:        "healthy_acct".to_owned(),
            kind:            SessionKind::Cookie,
            stored_pool:     "search-pass".to_owned(),
            demoted_from:    String::new(),
            has_auth_token:  true,
            has_ct0:         true,
            imported_at:     Some(1_796_637_800),
            import_source:   Some("autobuy".to_owned()),
            import_batch_id: Some(218),
         },
         Some(&sample_state(9234, "search-pass", true)),
         Some("brightdata".to_owned()),
         1_796_637_900,
      );
      let mut suspended_state = sample_state(9251, "view", false);
      suspended_state.suspended = true;
      suspended_state.demoted_from_search = true;
      let suspended = build_row(
         ImportedAccountRecord {
            id:              9251,
            ordinal:         8974,
            username:        "susp_acct".to_owned(),
            kind:            SessionKind::Cookie,
            stored_pool:     String::new(),
            demoted_from:    "search-pass".to_owned(),
            has_auth_token:  true,
            has_ct0:         true,
            imported_at:     Some(1_796_637_835),
            import_source:   Some("manual".to_owned()),
            import_batch_id: Some(218),
         },
         Some(&suspended_state),
         Some("iproyal-x-proxiess".to_owned()),
         1_796_637_900,
      );
      let rows = vec![suspended, healthy];
      let (summary, proxy_options, proxy_breakdown) = summarize_cohort(&rows);
      RecentAccountsPageData {
         total_stored: 8959,
         velocity: ImportVelocity {
            added_24h:   36,
            added_7d:    210,
            added_30d:   1400,
            batches_24h: 5,
            batches_7d:  18,
         },
         active_batch: None,
         summary,
         proxy_options,
         proxy_breakdown,
         batches: vec![BatchSummaryRow {
            batch:            ImportBatchRecord {
               id:          218,
               imported_at: 1_796_637_835,
               imported:    2,
               duplicates:  0,
               invalid:     0,
               pool:        Some("search-pass".to_owned()),
               source:      Some("autobuy".to_owned()),
            },
            tracked_accounts: 2,
            healthy:          1,
            non_operational:  0,
            awaiting:         0,
            degraded_ct0:     0,
            suspended_dead:   1,
         }],
         total_filtered: rows.len(),
         page: 1,
         total_pages: 1,
         page_size: RECENT_PAGE_SIZE,
         accounts: rows,
         now: 1_796_637_900,
         store_error: None,
      }
   }

   #[test]
   fn query_round_trips_and_clears_batch_on_scope_switch() {
      let uri: Uri = "/admin/stats/recent?limit=500&status=suspended&pool=view&source=autobuy&\
                      proxy=brightdata&q=alice&page=2"
         .parse()
         .unwrap();
      let query = RecentAccountsQuery::from_uri(&uri);
      assert_eq!(query.scope, RecentScope::Count(500));
      assert_eq!(query.status.as_deref(), Some("suspended"));
      assert_eq!(query.pool.as_deref(), Some("view"));
      assert_eq!(query.source.as_deref(), Some("autobuy"));
      assert_eq!(query.proxy.as_deref(), Some("brightdata"));
      assert_eq!(query.q.as_deref(), Some("alice"));
      assert_eq!(query.page, 2);
      assert!(query.has_filters());

      let batch_uri = query.with_batch(Some(218));
      assert_eq!(batch_uri, "/admin/stats/recent?batch=218");

      let batch_query = RecentAccountsQuery::from_uri(&batch_uri.parse().unwrap());
      assert_eq!(batch_query.batch, Some(218));
      let back_to_100 = batch_query.with_scope(RecentScope::Count(100));
      assert_eq!(back_to_100, "/admin/stats/recent?limit=100");

      let shop_uri: Uri =
         "/admin/stats/recent?status=selling&pool=selling-suspended&source=autoreg"
            .parse()
            .unwrap();
      let shop_query = RecentAccountsQuery::from_uri(&shop_uri);
      assert_eq!(shop_query.status.as_deref(), Some("selling"));
      assert_eq!(shop_query.pool.as_deref(), Some("selling-suspended"));
      assert_eq!(shop_query.source.as_deref(), Some("autoreg"));
   }

   #[test]
   fn classify_account_separates_buckets_cleanly() {
      assert_eq!(classify_account("", None), AccountHealthBucket::NotLoaded);
      assert_eq!(
         classify_account("search-pass", None),
         AccountHealthBucket::NotLoaded
      );
      assert_eq!(
         classify_account("reserve", None),
         AccountHealthBucket::Reserve
      );
      assert_eq!(
         classify_account("selling", None),
         AccountHealthBucket::Selling
      );
      assert_eq!(
         classify_account("selling_claimed", None),
         AccountHealthBucket::Selling
      );
      assert_eq!(classify_account("sold", None), AccountHealthBucket::Sold);
      assert_eq!(
         classify_account("selling-suspended", None),
         AccountHealthBucket::Suspended
      );
      assert_eq!(
         classify_account("selling_suspended_claimed", None),
         AccountHealthBucket::Suspended
      );
      assert_eq!(
         classify_account("selling_dead", None),
         AccountHealthBucket::Dead
      );
      assert_eq!(
         classify_account("rejected", None),
         AccountHealthBucket::Dead
      );
      assert_eq!(
         classify_account("ct0_dead", None),
         AccountHealthBucket::StaleCt0
      );

      let healthy = sample_state(1, "search-pass", true);
      assert_eq!(
         classify_account("search-pass", Some(&healthy)),
         AccountHealthBucket::Healthy
      );

      let awaiting = sample_state(2, "search-pass", false);
      assert_eq!(
         classify_account("search-pass", Some(&awaiting)),
         AccountHealthBucket::AwaitingVerify
      );

      let mut ct0_dead = sample_state(3, "ct0_dead", false);
      ct0_dead.ct0_dead = true;
      assert_eq!(
         classify_account("ct0_dead", Some(&ct0_dead)),
         AccountHealthBucket::StaleCt0
      );

      let mut rejected = sample_state(4, "rejected", false);
      rejected.credentials_rejected = true;
      assert_eq!(
         classify_account("rejected", Some(&rejected)),
         AccountHealthBucket::Dead
      );

      let mut suspended = sample_state(5, "view", false);
      suspended.suspended = true;
      assert_eq!(
         classify_account("view", Some(&suspended)),
         AccountHealthBucket::Suspended
      );

      let mut demoted = sample_state(6, "view", false);
      demoted.demoted_from_search = true;
      assert_eq!(
         classify_account("view", Some(&demoted)),
         AccountHealthBucket::Degraded
      );
   }

   #[test]
   fn non_operational_pools_are_never_counted_as_awaiting() {
      let mk = |id: i64, stored_pool: &str, live: Option<&AccountState>| {
         build_row(
            ImportedAccountRecord {
               id,
               ordinal: id,
               username: format!("u_{id}"),
               kind: SessionKind::OAuth,
               stored_pool: stored_pool.to_owned(),
               demoted_from: String::new(),
               has_auth_token: false,
               has_ct0: false,
               imported_at: Some(1_796_637_800),
               import_source: Some("autoreg".to_owned()),
               import_batch_id: Some(300),
            },
            live,
            Some("evomi".to_owned()),
            1_796_637_900,
         )
      };

      let healthy_state = sample_state(10, "search-pass", true);
      let rows = vec![
         mk(10, "search-pass", Some(&healthy_state)),
         mk(11, "selling", None),
         mk(12, "reserve", None),
         mk(13, "selling-suspended", None),
         mk(14, "sold", None),
         mk(15, "selling_dead", None),
      ];
      let (summary, _, proxies) = summarize_cohort(&rows);
      assert_eq!(summary.cohort_total, 6);
      assert_eq!(summary.healthy, 1);
      assert_eq!(summary.selling, 1);
      assert_eq!(summary.reserve, 1);
      assert_eq!(summary.sold, 1);
      assert_eq!(summary.non_operational(), 3);
      assert_eq!(summary.operational_cohort_total(), 3);
      assert_eq!(summary.awaiting_verify, 0);
      assert_eq!(summary.not_loaded, 0);
      assert_eq!(summary.suspended_bucket, 1);
      assert_eq!(summary.selling_suspended, 1);
      assert_eq!(summary.dead, 1);
      assert!(rows[3].suspended);
      assert!(rows[5].credentials_rejected && rows[5].retired);

      assert_eq!(proxies[0].awaiting, 0);
      assert_eq!(proxies[0].non_operational, 3);
      assert_eq!(proxies[0].suspended_dead, 2);

      let not_loaded_q = RecentAccountsQuery {
         status: Some("not_loaded".to_owned()),
         ..RecentAccountsQuery::default()
      };
      assert!(rows.iter().all(|row| !matches_filters(row, &not_loaded_q)));

      let selling_q = RecentAccountsQuery {
         status: Some("selling".to_owned()),
         ..RecentAccountsQuery::default()
      };
      assert_eq!(
         rows.iter().filter(|row| matches_filters(row, &selling_q)).count(),
         1
      );

      let mut states = HashMap::new();
      states.insert(10, healthy_state);
      let mut batch_map = HashMap::new();
      batch_map.insert(300, vec![
         (10, "search-pass".to_owned()),
         (11, "selling".to_owned()),
         (12, "reserve".to_owned()),
         (13, "selling-suspended".to_owned()),
      ]);
      let batches = summarize_batches(
         vec![ImportBatchRecord {
            id:          300,
            imported_at: 1_796_637_800,
            imported:    4,
            duplicates:  0,
            invalid:     0,
            pool:        Some("selling".to_owned()),
            source:      Some("autoreg".to_owned()),
         }],
         &batch_map,
         &states,
      );
      assert_eq!(batches[0].healthy, 1);
      assert_eq!(batches[0].non_operational, 2);
      assert_eq!(batches[0].awaiting, 0);
      assert_eq!(batches[0].suspended_dead, 1);
   }

   #[tokio::test]
   async fn routes_require_admin_and_never_expose_credentials() {
      let app = routes::<Fixture>().with_state(Fixture {
         data: sample_page_data(),
      });

      for path in [RECENT_PATH, "/admin/stats/recent/data"] {
         for cookie in [None, Some("ordinary-pass")] {
            let mut req = Request::builder().method(Method::GET).uri(path);
            if let Some(val) = cookie {
               req = req.header(header::COOKIE, format!("{SESSION_COOKIE}={val}"));
            }
            let response = app
               .clone()
               .oneshot(req.body(Body::empty()).unwrap())
               .await
               .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
         }
      }

      let html_resp = app
         .clone()
         .oneshot(
            Request::builder()
               .uri(RECENT_PATH)
               .header(header::COOKIE, format!("{SESSION_COOKIE}={ADMIN}"))
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();
      assert_eq!(html_resp.status(), StatusCode::OK);
      let html = String::from_utf8(
         to_bytes(html_resp.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
      )
      .unwrap();
      assert!(html.contains("data-page=\"recent\""));
      assert!(html.contains("Recently imported accounts"));
      assert!(html.contains("brightdata"));
      assert!(html.contains("iproyal-x-proxiess"));
      assert!(!html.contains("style=\""));
      assert!(!html.contains("<script>"));

      let json_resp = app
         .oneshot(
            Request::builder()
               .uri("/admin/stats/recent/data")
               .header(header::COOKIE, format!("{SESSION_COOKIE}={ADMIN}"))
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();
      assert_eq!(json_resp.status(), StatusCode::OK);
      let body = String::from_utf8(
         to_bytes(json_resp.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
      )
      .unwrap();
      let parsed: Value = serde_json::from_str(&body).unwrap();
      assert_eq!(parsed["summary"]["cohort_total"], 2);
      assert_eq!(parsed["summary"]["healthy"], 1);
      assert_eq!(parsed["summary"]["suspended_bucket"], 1);
      for secret in ["\"auth_token\":", "oauth_secret", "oauth_token"] {
         assert!(!body.contains(secret), "{secret}");
      }
   }
}
