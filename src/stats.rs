//! Best-effort, aggregate telemetry for the operational dashboard.

use std::{
   collections::{
      BTreeMap,
      HashMap,
   },
   env,
   sync::{
      Arc,
      PoisonError,
      RwLock,
      Weak,
      atomic::{
         AtomicU64,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
      SystemTime,
      UNIX_EPOCH,
   },
};

use serde::Serialize;
use tokio::{
   sync::mpsc,
   time::{
      MissedTickBehavior,
      interval,
      sleep,
      timeout,
   },
};
use tokio_postgres::{
   Client,
   Connection,
   Error,
   NoTls,
   Socket,
   tls::NoTlsStream,
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const RETENTION_MINUTES: i32 = 30 * 24 * 60;
const QUEUE_CAPACITY: usize = 4096;
const BATCH_CAPACITY: usize = 512;
const FLUSH_INTERVAL: Duration = Duration::from_secs(2);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(3600);
/// How long one attempt to reopen the connection may take.
const REOPEN_PATIENCE: Duration = Duration::from_secs(5);
/// The wait before each attempt. It doubles after a failure, up to
/// [`REOPEN_WAIT_MAX`]: recovery from a crashed backend takes a few seconds,
/// and a server down for longer is then asked, with a line logged, that often.
const REOPEN_WAIT: Duration = Duration::from_secs(1);
const REOPEN_WAIT_MAX: Duration = Duration::from_secs(5);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS stats_minute_buckets (
   minute_unix bigint PRIMARY KEY,
   received bigint NOT NULL,
   success bigint NOT NULL,
   empty bigint NOT NULL,
   rejected bigint NOT NULL,
   rate_limited bigint NOT NULL,
   failed bigint NOT NULL,
   other bigint NOT NULL,
   challenged bigint NOT NULL DEFAULT 0,
   latency_sum_ms bigint NOT NULL,
   latency_max_ms bigint NOT NULL,
   answered_latency_samples bigint NOT NULL DEFAULT 0,
   answered_latency_sum_ms bigint NOT NULL DEFAULT 0,
   answered_latency_max_ms bigint NOT NULL DEFAULT 0
);
ALTER TABLE stats_minute_buckets
   ADD COLUMN IF NOT EXISTS challenged bigint NOT NULL DEFAULT 0,
   ADD COLUMN IF NOT EXISTS answered_latency_samples bigint NOT NULL DEFAULT 0,
   ADD COLUMN IF NOT EXISTS answered_latency_sum_ms bigint NOT NULL DEFAULT 0,
   ADD COLUMN IF NOT EXISTS answered_latency_max_ms bigint NOT NULL DEFAULT 0;
CREATE TABLE IF NOT EXISTS stats_restrictions (
   session_id bigint NOT NULL,
   kind smallint NOT NULL,
   last_seen_unix bigint NOT NULL,
   PRIMARY KEY (session_id, kind)
);
CREATE INDEX IF NOT EXISTS stats_restrictions_last_seen_idx ON stats_restrictions (last_seen_unix);
CREATE TABLE IF NOT EXISTS stats_account_events (
   id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
   session_id bigint NOT NULL,
   kind smallint NOT NULL,
   observed_unix bigint NOT NULL,
   endpoint text NOT NULL,
   http_status integer,
   upstream_code integer,
   evidence text NOT NULL
);
CREATE INDEX IF NOT EXISTS stats_account_events_session_idx
   ON stats_account_events (session_id, observed_unix DESC, id DESC);
CREATE INDEX IF NOT EXISTS stats_account_events_recent_idx
   ON stats_account_events (observed_unix DESC, id DESC);
CREATE TABLE IF NOT EXISTS stats_search_account_minutes (
   minute_unix bigint NOT NULL,
   session_id bigint NOT NULL,
   non_empty bigint NOT NULL,
   empty bigint NOT NULL,
   rate_limited bigint NOT NULL,
   last_empty_unix bigint,
   last_non_empty_unix bigint,
   PRIMARY KEY (minute_unix, session_id)
);
CREATE INDEX IF NOT EXISTS stats_search_account_minutes_session_idx
   ON stats_search_account_minutes (session_id, minute_unix DESC);
CREATE TABLE IF NOT EXISTS stats_degraded_search_minutes (
   minute_unix bigint PRIMARY KEY,
   top_results bigint NOT NULL,
   top_empty bigint NOT NULL,
   top_failed bigint NOT NULL,
   latest_results bigint NOT NULL,
   latest_empty bigint NOT NULL,
   latest_failed bigint NOT NULL,
   refused bigint NOT NULL,
   no_account bigint NOT NULL,
   live_cache bigint NOT NULL,
   fallback bigint NOT NULL,
   unavailable bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS stats_degraded_search_accounts (
   session_id bigint PRIMARY KEY,
   calls bigint NOT NULL,
   results bigint NOT NULL,
   empty bigint NOT NULL,
   failed bigint NOT NULL,
   refused bigint NOT NULL,
   first_unix bigint NOT NULL,
   last_call_unix bigint,
   last_refused_unix bigint
);
";

/// One row per minute and one per account, so neither table grows with the
/// number of calls: the accounts take turns, and a row per call would be one
/// for every search.
const WRITE_DEGRADED_MINUTES: &str = "
INSERT INTO stats_degraded_search_minutes
   (minute_unix, top_results, top_empty, top_failed, latest_results, latest_empty, latest_failed,
    refused, no_account, live_cache, fallback, unavailable)
SELECT * FROM jsonb_to_recordset($1) AS m (
   minute_unix bigint, top_results bigint, top_empty bigint, top_failed bigint,
   latest_results bigint, latest_empty bigint, latest_failed bigint, refused bigint,
   no_account bigint, live_cache bigint, fallback bigint, unavailable bigint
)
ORDER BY minute_unix
ON CONFLICT (minute_unix) DO UPDATE SET
   top_results = stats_degraded_search_minutes.top_results + EXCLUDED.top_results,
   top_empty = stats_degraded_search_minutes.top_empty + EXCLUDED.top_empty,
   top_failed = stats_degraded_search_minutes.top_failed + EXCLUDED.top_failed,
   latest_results = stats_degraded_search_minutes.latest_results + EXCLUDED.latest_results,
   latest_empty = stats_degraded_search_minutes.latest_empty + EXCLUDED.latest_empty,
   latest_failed = stats_degraded_search_minutes.latest_failed + EXCLUDED.latest_failed,
   refused = stats_degraded_search_minutes.refused + EXCLUDED.refused,
   no_account = stats_degraded_search_minutes.no_account + EXCLUDED.no_account,
   live_cache = stats_degraded_search_minutes.live_cache + EXCLUDED.live_cache,
   fallback = stats_degraded_search_minutes.fallback + EXCLUDED.fallback,
   unavailable = stats_degraded_search_minutes.unavailable + EXCLUDED.unavailable
";

const WRITE_DEGRADED_ACCOUNTS: &str = "
INSERT INTO stats_degraded_search_accounts
   (session_id, calls, results, empty, failed, refused, first_unix, last_call_unix,
    last_refused_unix)
SELECT * FROM unnest(
   $1::bigint[], $2::bigint[], $3::bigint[], $4::bigint[], $5::bigint[], $6::bigint[],
   $7::bigint[], $8::bigint[], $9::bigint[]
) AS a (
   session_id, calls, results, empty, failed, refused, first_unix, last_call_unix,
   last_refused_unix
)
ORDER BY session_id
ON CONFLICT (session_id) DO UPDATE SET
   calls = stats_degraded_search_accounts.calls + EXCLUDED.calls,
   results = stats_degraded_search_accounts.results + EXCLUDED.results,
   empty = stats_degraded_search_accounts.empty + EXCLUDED.empty,
   failed = stats_degraded_search_accounts.failed + EXCLUDED.failed,
   refused = stats_degraded_search_accounts.refused + EXCLUDED.refused,
   first_unix = LEAST(stats_degraded_search_accounts.first_unix, EXCLUDED.first_unix),
   last_call_unix = GREATEST(
      stats_degraded_search_accounts.last_call_unix,
      EXCLUDED.last_call_unix
   ),
   last_refused_unix = GREATEST(
      stats_degraded_search_accounts.last_refused_unix,
      EXCLUDED.last_refused_unix
   )
";

/// `$1` is the windows in minutes and `$2` the end of the current minute.
/// One row per window, whether or not anything was counted in it.
const READ_DEGRADED_WINDOWS: &str = "
SELECT w.minutes,
   COALESCE(SUM(m.top_results), 0)::bigint,
   COALESCE(SUM(m.top_empty), 0)::bigint,
   COALESCE(SUM(m.top_failed), 0)::bigint,
   COALESCE(SUM(m.latest_results), 0)::bigint,
   COALESCE(SUM(m.latest_empty), 0)::bigint,
   COALESCE(SUM(m.latest_failed), 0)::bigint,
   COALESCE(SUM(m.refused), 0)::bigint,
   COALESCE(SUM(m.no_account), 0)::bigint,
   COALESCE(SUM(m.live_cache), 0)::bigint,
   COALESCE(SUM(m.fallback), 0)::bigint,
   COALESCE(SUM(m.unavailable), 0)::bigint
FROM unnest($1::integer[]) AS w (minutes)
LEFT JOIN stats_degraded_search_minutes AS m
   ON m.minute_unix >= $2::bigint - w.minutes::bigint * 60 AND m.minute_unix < $2::bigint
GROUP BY w.minutes ORDER BY w.minutes
";

/// An account was used in a window exactly when its last call falls in it.
const READ_DEGRADED_WINDOW_ACCOUNTS: &str = "
SELECT w.minutes,
   COUNT(a.session_id) FILTER (
      WHERE a.last_call_unix >= $2::bigint - w.minutes::bigint * 60
   ),
   COUNT(a.session_id) FILTER (
      WHERE a.last_refused_unix >= $2::bigint - w.minutes::bigint * 60
   )
FROM unnest($1::integer[]) AS w (minutes)
LEFT JOIN stats_degraded_search_accounts AS a ON true
GROUP BY w.minutes ORDER BY w.minutes
";

const READ_DEGRADED_ACCOUNTS: &str = "
SELECT session_id, calls, results, empty, failed, refused, first_unix, last_call_unix,
   last_refused_unix
FROM stats_degraded_search_accounts
ORDER BY (refused > 0) DESC,
   GREATEST(COALESCE(last_call_unix, 0), COALESCE(last_refused_unix, 0)) DESC,
   session_id
LIMIT $1::bigint
";

const READ_DEGRADED_USED_IDS: &str =
   "SELECT session_id FROM stats_degraded_search_accounts WHERE calls > 0 ORDER BY session_id";

const PRUNE: &str = "
WITH pruned_minutes AS (DELETE FROM stats_minute_buckets WHERE minute_unix < $1),
pruned_search_accounts AS (DELETE FROM stats_search_account_minutes WHERE minute_unix < $1),
pruned_degraded_minutes AS (DELETE FROM stats_degraded_search_minutes WHERE minute_unix < $1),
pruned_degraded_accounts AS (
   DELETE FROM stats_degraded_search_accounts
   WHERE GREATEST(first_unix, COALESCE(last_call_unix, 0), COALESCE(last_refused_unix, 0)) < $2
),
pruned_restrictions AS (DELETE FROM stats_restrictions WHERE last_seen_unix < $2)
DELETE FROM stats_account_events WHERE observed_unix < $2
";

// Both aggregates are applied atomically in a single round trip. The in-memory
// batch guarantees at most one input row for each conflict key.
const WRITE_BATCH: &str = "
WITH minutes AS (
   SELECT * FROM jsonb_to_recordset($1) AS m (
      minute_unix bigint, received bigint, success bigint, empty bigint, rejected bigint,
      rate_limited bigint, failed bigint, other bigint, challenged bigint, latency_sum_ms bigint,
      latency_max_ms bigint, answered_latency_samples bigint, answered_latency_sum_ms bigint,
      answered_latency_max_ms bigint
   )
), written_minutes AS (
   INSERT INTO stats_minute_buckets
      (minute_unix, received, success, empty, rejected, rate_limited, failed, other, challenged,
       latency_sum_ms, latency_max_ms, answered_latency_samples, answered_latency_sum_ms,
       answered_latency_max_ms)
   SELECT * FROM minutes ORDER BY minute_unix
   ON CONFLICT (minute_unix) DO UPDATE SET
      received = stats_minute_buckets.received + EXCLUDED.received,
      success = stats_minute_buckets.success + EXCLUDED.success,
      empty = stats_minute_buckets.empty + EXCLUDED.empty,
      rejected = stats_minute_buckets.rejected + EXCLUDED.rejected,
      rate_limited = stats_minute_buckets.rate_limited + EXCLUDED.rate_limited,
      failed = stats_minute_buckets.failed + EXCLUDED.failed,
      other = stats_minute_buckets.other + EXCLUDED.other,
      challenged = stats_minute_buckets.challenged + EXCLUDED.challenged,
      latency_sum_ms = stats_minute_buckets.latency_sum_ms + EXCLUDED.latency_sum_ms,
      latency_max_ms = GREATEST(stats_minute_buckets.latency_max_ms, EXCLUDED.latency_max_ms),
      answered_latency_samples = stats_minute_buckets.answered_latency_samples
                                 + EXCLUDED.answered_latency_samples,
      answered_latency_sum_ms = stats_minute_buckets.answered_latency_sum_ms
                                + EXCLUDED.answered_latency_sum_ms,
      answered_latency_max_ms = GREATEST(stats_minute_buckets.answered_latency_max_ms,
                                         EXCLUDED.answered_latency_max_ms)
)
INSERT INTO stats_restrictions (session_id, kind, last_seen_unix)
SELECT * FROM unnest($2::bigint[], $3::smallint[], $4::bigint[]) AS r (session_id, kind, \
                           last_seen_unix)
ORDER BY session_id, kind
ON CONFLICT (session_id, kind) DO UPDATE SET
   last_seen_unix = GREATEST(stats_restrictions.last_seen_unix, EXCLUDED.last_seen_unix)
";

#[derive(Clone, Copy)]
pub enum Outcome {
   Success,
   Empty,
   /// Successful navigation, but not a delivered search result. Preserve
   /// the existing completion counters without timing it as an answer.
   Redirect,
   /// The caller was turned away (e.g. a missing pass or maintenance refusal).
   /// Counted separately from faults, even if the gate responds with a 503.
   Rejected,
   RateLimited,
   Failed,
   Other,
   /// A gate we put in front of the request, not a fault.
   ///
   /// The Turnstile page answers 403 and the scrape gate answers 429, and both
   /// were being counted as failures. That made the error rate read 91% while
   /// the site was healthy: the guard working as designed is the opposite of an
   /// error. Kept as its own outcome so the volume of challenges is still
   /// visible without being scored against the visitors who never saw one.
   Challenged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[repr(i16)]
#[serde(rename_all = "snake_case")]
pub enum Restriction {
   SearchOnly          = 1,
   Suspended           = 2,
   CredentialsRejected = 3,
   CsrfRejected        = 4,
   SearchBanned        = 5,
   ProfileBanned       = 6,
   OperationRefused    = 7,
   RateLimited         = 8,
   SettingsRejected    = 9,
   SearchRested        = 10,
   /// A manual probe found the account alive, so a stored verdict was cleared.
   Reinstated          = 11,
   /// A supposedly valid (verified) search account repeatedly answered with no
   /// results.
   SearchEmptyStreak   = 12,
   /// X refused the account the same query again and again, and the pool
   /// moved it to the other kind of work: a view account to search, a search
   /// account to views.
   Moved               = 13,
}

impl Restriction {
   pub fn from_i16(kind: i16) -> Option<Self> {
      Some(match kind {
         1 => Self::SearchOnly,
         2 => Self::Suspended,
         3 => Self::CredentialsRejected,
         4 => Self::CsrfRejected,
         5 => Self::SearchBanned,
         6 => Self::ProfileBanned,
         7 => Self::OperationRefused,
         8 => Self::RateLimited,
         9 => Self::SettingsRejected,
         10 => Self::SearchRested,
         11 => Self::Reinstated,
         12 => Self::SearchEmptyStreak,
         13 => Self::Moved,
         _ => return None,
      })
   }

   pub const fn label(self) -> &'static str {
      match self {
         Self::SearchOnly | Self::SearchBanned => "Search refused",
         Self::Suspended => "Suspended",
         Self::CredentialsRejected => "Credentials rejected",
         Self::CsrfRejected => "Stale CSRF token",
         Self::ProfileBanned => "Profile access refused",
         Self::OperationRefused => "Operation refused",
         Self::RateLimited => "Rate limited",
         Self::SettingsRejected => "Settings write refused",
         Self::SearchRested => "Search temporarily rested",
         Self::Reinstated => "Reinstated by probe",
         Self::SearchEmptyStreak => "Consistent empty search",
         Self::Moved => "Moved to the other pool",
      }
   }
}

/// Outcome of a single upstream `SearchTimeline` request for one account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchAccountOutcome {
   NonEmpty,
   Empty,
   RateLimited,
}

/// Aggregated upstream `SearchTimeline` outcomes for one account over a time
/// window.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SearchAccountSummary {
   pub session_id:          i64,
   pub non_empty:           i64,
   pub empty:               i64,
   pub rate_limited:        i64,
   pub last_empty_unix:     Option<i64>,
   pub last_non_empty_unix: Option<i64>,
}

/// What X made of one call to a degraded search endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DegradedOutcome {
   /// A page with posts on it.
   Results,
   /// An answer with no posts.
   Empty,
   /// No usable answer.
   Failed,
}

/// One thing that happened on the degraded search path: the global community
/// post search that answers free searches during maintenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DegradedEvent {
   /// A call sent on `session_id`. It is only ever sent on an account the
   /// pool has marked suspended.
   Call {
      session_id: i64,
      /// The Latest endpoint, or else Top.
      latest:     bool,
      outcome:    DegradedOutcome,
   },
   /// A call that was not sent: the account leased for it was not suspended.
   Refused { session_id: i64 },
   /// A call that was not sent: no suspended account could be leased.
   NoAccount,
   /// A free search answered from a page a live search had stored.
   LiveCache,
   /// A free search answered from the community search.
   Fallback,
   /// A free search that neither could answer.
   Unavailable,
}

/// Degraded search counts for one minute, or summed over a window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DegradedCounts {
   pub top_results:    i64,
   pub top_empty:      i64,
   pub top_failed:     i64,
   pub latest_results: i64,
   pub latest_empty:   i64,
   pub latest_failed:  i64,
   /// Leases dropped unsent because the account was not suspended.
   pub refused:        i64,
   /// Calls not made for want of a suspended account.
   pub no_account:     i64,
   pub live_cache:     i64,
   pub fallback:       i64,
   pub unavailable:    i64,
}

impl DegradedCounts {
   /// Calls sent to the Top endpoint.
   #[must_use]
   pub const fn top(&self) -> i64 {
      self.top_results + self.top_empty + self.top_failed
   }

   /// Calls sent to the Latest endpoint.
   #[must_use]
   pub const fn latest(&self) -> i64 {
      self.latest_results + self.latest_empty + self.latest_failed
   }

   /// Calls sent to either endpoint.
   #[must_use]
   pub const fn calls(&self) -> i64 {
      self.top() + self.latest()
   }

   #[must_use]
   pub const fn results(&self) -> i64 {
      self.top_results + self.latest_results
   }

   #[must_use]
   pub const fn empty(&self) -> i64 {
      self.top_empty + self.latest_empty
   }

   #[must_use]
   pub const fn failed(&self) -> i64 {
      self.top_failed + self.latest_failed
   }

   /// Free searches answered, or not, while degraded search was on.
   #[must_use]
   pub const fn free_searches(&self) -> i64 {
      self.live_cache + self.fallback + self.unavailable
   }

   fn record(&mut self, event: DegradedEvent) {
      let counter = match event {
         DegradedEvent::Call {
            latest, outcome, ..
         } => {
            match (latest, outcome) {
               (false, DegradedOutcome::Results) => &mut self.top_results,
               (false, DegradedOutcome::Empty) => &mut self.top_empty,
               (false, DegradedOutcome::Failed) => &mut self.top_failed,
               (true, DegradedOutcome::Results) => &mut self.latest_results,
               (true, DegradedOutcome::Empty) => &mut self.latest_empty,
               (true, DegradedOutcome::Failed) => &mut self.latest_failed,
            }
         },
         DegradedEvent::Refused { .. } => &mut self.refused,
         DegradedEvent::NoAccount => &mut self.no_account,
         DegradedEvent::LiveCache => &mut self.live_cache,
         DegradedEvent::Fallback => &mut self.fallback,
         DegradedEvent::Unavailable => &mut self.unavailable,
      };
      *counter += 1;
   }
}

/// Degraded search over the last `minutes`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DegradedWindow {
   pub minutes:          i32,
   pub counts:           DegradedCounts,
   /// Accounts a call was sent on.
   pub accounts:         i64,
   /// Accounts a lease was dropped for because they were not suspended.
   pub refused_accounts: i64,
}

/// What one account has been asked on the degraded search endpoints.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DegradedAccount {
   pub session_id:        i64,
   pub calls:             i64,
   pub results:           i64,
   pub empty:             i64,
   pub failed:            i64,
   pub refused:           i64,
   pub first_unix:        i64,
   pub last_call_unix:    Option<i64>,
   pub last_refused_unix: Option<i64>,
}

/// Degraded search as the dashboard shows it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct DegradedSearchReport {
   /// One per entry of [`DEGRADED_WINDOWS`], shortest first.
   pub windows:  Vec<DegradedWindow>,
   /// Accounts a lease was refused for first, then the latest used. At most
   /// [`DEGRADED_ACCOUNTS_LISTED`].
   pub accounts: Vec<DegradedAccount>,
   /// Every account a call was sent on, for checking each against the pool.
   pub used_ids: Vec<i64>,
}

/// The windows the dashboard sums degraded search over, in minutes.
pub const DEGRADED_WINDOWS: [i32; 3] = [60, 24 * 60, 7 * 24 * 60];
pub const DEGRADED_ACCOUNTS_LISTED: i64 = 25;

/// Operational evidence only: credentials and request payloads never belong
/// here.
#[derive(Clone, Debug, Serialize)]
pub struct AccountEvent {
   pub id:            i64,
   pub session_id:    i64,
   pub kind:          Restriction,
   pub observed_unix: i64,
   pub endpoint:      String,
   pub http_status:   Option<i32>,
   pub upstream_code: Option<i32>,
   pub evidence:      String,
}

impl AccountEvent {
   pub fn new(session_id: i64, kind: Restriction, endpoint: &str, evidence: &str) -> Self {
      Self {
         id: 0,
         session_id,
         kind,
         observed_unix: now_unix(),
         endpoint: endpoint.chars().take(160).collect(),
         http_status: None,
         upstream_code: None,
         evidence: evidence.chars().take(240).collect(),
      }
   }

   pub fn upstream(mut self, http_status: u16, upstream_code: Option<i64>) -> Self {
      self.http_status = Some(i32::from(http_status));
      self.upstream_code = upstream_code.and_then(|code| i32::try_from(code).ok());
      self
   }
}

#[derive(Clone)]
pub struct StatsStore {
   link:           Arc<Link>,
   tx:             mpsc::Sender<Event>,
   dropped_events: Arc<AtomicU64>,
}

/// The connection in use, replaced when PostgreSQL closes it.
///
/// A restart closes every session, and so does the recovery that follows one
/// crashed backend. The client left behind fails each query from then on:
/// after one such recovery the dashboard stayed unavailable, and every batch
/// was dropped, until this process was restarted as well.
struct Link(RwLock<Arc<Client>>);

impl Link {
   fn new(client: Client) -> Self {
      Self(RwLock::new(Arc::new(client)))
   }

   fn client(&self) -> Arc<Client> {
      Arc::clone(&self.0.read().unwrap_or_else(PoisonError::into_inner))
   }

   fn replace(&self, client: Client) {
      *self.0.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(client);
   }
}

/// Drive `connection`, and open another each time the server closes the one
/// in use. Ends once the store is dropped.
async fn keep_open(url: String, link: Weak<Link>, mut connection: Connection<Socket, NoTlsStream>) {
   loop {
      if let Err(error) = connection.await {
         tracing::warn!(%error, "postgres stats connection closed");
      }
      let Some((client, reopened)) = reopen(&url, &link).await else {
         return;
      };
      let Some(store) = link.upgrade() else {
         return;
      };
      store.replace(client);
      tracing::info!("postgres stats connection reopened");
      connection = reopened;
   }
}

/// Ask for a connection until the server gives one. `None` once the store is
/// dropped: that closes its connection too, and leaves nothing to use another.
///
/// Every attempt waits first. A server that has just closed its sessions is
/// still restarting, and one that closes each new session at once would
/// otherwise be reconnected to without pause.
async fn reopen(url: &str, link: &Weak<Link>) -> Option<(Client, Connection<Socket, NoTlsStream>)> {
   let mut wait = REOPEN_WAIT;
   while link.strong_count() > 0 {
      sleep(wait).await;
      match timeout(REOPEN_PATIENCE, tokio_postgres::connect(url, NoTls)).await {
         Ok(Ok(opened)) => return Some(opened),
         Ok(Err(error)) => tracing::warn!(%error, "postgres stats connection not reopened"),
         Err(_) => tracing::warn!("postgres stats connection not reopened: no answer"),
      }
      wait = (wait * 2).min(REOPEN_WAIT_MAX);
   }
   None
}

/// Begins at `start_unix` (inclusive) and ends at `end_unix` (exclusive).
/// Includes the partial current minute. Absent buckets are not treated as zero.
#[derive(Serialize)]
pub struct Snapshot {
   pub minutes:          i32,
   pub start_unix:       i64,
   pub end_unix:         i64,
   pub buckets:          Vec<MinuteBucket>,
   pub totals:           RequestCounts,
   pub latency:          LatencySummary,
   pub answered_latency: LatencySummary,
   pub restrictions:     Vec<RestrictionMinute>,
   /// Process-local total of events lost to queue pressure or failed writes.
   pub dropped_events:   u64,
}

#[derive(Serialize)]
pub struct MinuteBucket {
   /// UTC Unix seconds at the start of this minute.
   pub minute_unix:      i64,
   pub counts:           RequestCounts,
   /// All completions, including challenges and refusals.
   pub latency:          LatencySummary,
   /// Only timed successes and empty responses. Older writers recorded the
   /// outcomes but not their separate timings, even in a shared minute.
   pub answered_latency: LatencySummary,
}

#[derive(Default, Serialize)]
pub struct RequestCounts {
   pub received:     i64,
   pub success:      i64,
   pub empty:        i64,
   pub rejected:     i64,
   pub rate_limited: i64,
   pub failed:       i64,
   pub other:        i64,
   /// Turnstile and scrape-gate challenges served. Not a fault.
   pub challenged:   i64,
}

impl RequestCounts {
   fn finish(&mut self, outcome: Outcome) {
      let count = match outcome {
         Outcome::Success | Outcome::Redirect => &mut self.success,
         Outcome::Empty => &mut self.empty,
         Outcome::Rejected => &mut self.rejected,
         Outcome::RateLimited => &mut self.rate_limited,
         Outcome::Failed => &mut self.failed,
         Outcome::Other => &mut self.other,
         Outcome::Challenged => &mut self.challenged,
      };
      *count += 1;
   }

   fn add(&mut self, other: &Self) {
      self.received += other.received;
      self.success += other.success;
      self.empty += other.empty;
      self.rejected += other.rejected;
      self.rate_limited += other.rate_limited;
      self.failed += other.failed;
      self.other += other.other;
      self.challenged += other.challenged;
   }

   fn finished(&self) -> i64 {
      self.success
         + self.empty
         + self.rejected
         + self.rate_limited
         + self.failed
         + self.other
         + self.challenged
   }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct LatencySummary {
   pub samples: i64,
   pub sum_ms:  i64,
   pub avg_ms:  Option<f64>,
   pub max_ms:  Option<i64>,
}

impl LatencySummary {
   pub(crate) fn new(samples: i64, sum_ms: i64, max_ms: i64) -> Self {
      Self {
         samples,
         sum_ms,
         avg_ms: (samples > 0).then(|| sum_ms as f64 / samples as f64),
         max_ms: (samples > 0).then_some(max_ms),
      }
   }

   /// Combine measured requests, never rounded minute means or outcome counts.
   pub(crate) fn merge(&mut self, other: Self) {
      if other.samples > 0 {
         *self = Self::new(
            self.samples + other.samples,
            self.sum_ms + other.sum_ms,
            self.max_ms.max(other.max_ms).unwrap_or_default(),
         );
      }
   }
}

#[derive(Serialize)]
pub struct RestrictionMinute {
   pub minute_unix: i64,
   pub search_only: i64,
   pub suspended:   i64,
}

impl StatsStore {
   pub async fn connect() -> Result<Self, Error> {
      let url = env::var("TEAPOT_STATS_DATABASE_URL")
         .or_else(|_| env::var("TEAPOT_LIMITS_DATABASE_URL"))
         .unwrap_or_else(|_| DEFAULT_URL.to_owned());
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
      let link = Arc::new(Link::new(client));
      tokio::spawn(keep_open(url, Arc::downgrade(&link), connection));
      link.client().batch_execute(SCHEMA).await?;
      let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
      let dropped_events = Arc::new(AtomicU64::new(0));
      tokio::spawn(run_writer(
         Arc::clone(&link),
         rx,
         Arc::clone(&dropped_events),
      ));
      Ok(Self {
         link,
         tx,
         dropped_events,
      })
   }

   /// A receive is recorded at start time, independently of its eventual
   /// outcome.
   pub fn request_started(&self) {
      self.submit(Event::Started(minute(now_unix())));
   }

   /// Outcomes and latencies are recorded in the minute the request finished.
   pub fn request_finished(&self, outcome: Outcome, elapsed: Duration) {
      let elapsed_ms = elapsed.as_millis().min(i32::MAX as u128) as i64;
      self.submit(Event::Finished(minute(now_unix()), outcome, elapsed_ms));
   }

   pub fn account_event(&self, event: AccountEvent) {
      if let Some(kind) = restricted_bucket_kind(event.kind) {
         self.submit(Event::Restricted(
            event.session_id,
            kind,
            event.observed_unix,
         ));
      }
      self.submit(Event::Account(event));
   }

   pub fn search_account_outcome(&self, session_id: i64, outcome: SearchAccountOutcome) {
      let now = now_unix();
      self.submit(Event::SearchAccount(minute(now), session_id, outcome, now));
   }

   pub fn degraded_search(&self, event: DegradedEvent) {
      let now = now_unix();
      self.submit(Event::Degraded(minute(now), event, now));
   }

   /// Degraded search over each of [`DEGRADED_WINDOWS`], and the accounts it
   /// was asked of.
   pub async fn degraded_search_report(&self) -> Result<DegradedSearchReport, Error> {
      let client = self.link.client();
      let end_unix = minute(now_unix()) + 60;
      let windows = DEGRADED_WINDOWS.to_vec();
      let sums = client
         .query(READ_DEGRADED_WINDOWS, &[&windows, &end_unix])
         .await?;
      let used = client
         .query(READ_DEGRADED_WINDOW_ACCOUNTS, &[&windows, &end_unix])
         .await?;
      let mut report = DegradedSearchReport::default();
      for (sum, account) in sums.iter().zip(&used) {
         report.windows.push(DegradedWindow {
            minutes:          sum.try_get(0)?,
            counts:           DegradedCounts {
               top_results:    sum.try_get(1)?,
               top_empty:      sum.try_get(2)?,
               top_failed:     sum.try_get(3)?,
               latest_results: sum.try_get(4)?,
               latest_empty:   sum.try_get(5)?,
               latest_failed:  sum.try_get(6)?,
               refused:        sum.try_get(7)?,
               no_account:     sum.try_get(8)?,
               live_cache:     sum.try_get(9)?,
               fallback:       sum.try_get(10)?,
               unavailable:    sum.try_get(11)?,
            },
            accounts:         account.try_get(1)?,
            refused_accounts: account.try_get(2)?,
         });
      }
      report.accounts = client
         .query(READ_DEGRADED_ACCOUNTS, &[&DEGRADED_ACCOUNTS_LISTED])
         .await?
         .into_iter()
         .map(|row| {
            Ok(DegradedAccount {
               session_id:        row.try_get(0)?,
               calls:             row.try_get(1)?,
               results:           row.try_get(2)?,
               empty:             row.try_get(3)?,
               failed:            row.try_get(4)?,
               refused:           row.try_get(5)?,
               first_unix:        row.try_get(6)?,
               last_call_unix:    row.try_get(7)?,
               last_refused_unix: row.try_get(8)?,
            })
         })
         .collect::<Result<_, Error>>()?;
      report.used_ids = client
         .query(READ_DEGRADED_USED_IDS, &[])
         .await?
         .into_iter()
         .map(|row| row.try_get(0))
         .collect::<Result<_, Error>>()?;
      Ok(report)
   }

   pub async fn search_account_summaries(
      &self,
      minutes: i32,
      limit: i64,
   ) -> Result<Vec<SearchAccountSummary>, Error> {
      let minutes = minutes.clamp(1, RETENTION_MINUTES);
      let limit = limit.clamp(1, 500);
      let end_unix = minute(now_unix()) + 60;
      let start_unix = end_unix - i64::from(minutes) * 60;
      self
         .link
         .client()
         .query(
            "SELECT
                session_id,
                COALESCE(SUM(non_empty), 0)::bigint AS non_empty,
                COALESCE(SUM(empty), 0)::bigint AS empty,
                COALESCE(SUM(rate_limited), 0)::bigint AS rate_limited,
                MAX(last_empty_unix) AS last_empty_unix,
                MAX(last_non_empty_unix) AS last_non_empty_unix
             FROM stats_search_account_minutes
             WHERE minute_unix >= $1 AND minute_unix < $2
             GROUP BY session_id
             HAVING COALESCE(SUM(empty), 0) > 0 OR COALESCE(SUM(rate_limited), 0) > 0
             ORDER BY COALESCE(SUM(empty), 0) DESC, COALESCE(SUM(rate_limited), 0) DESC, \
             session_id ASC
             LIMIT $3",
            &[&start_unix, &end_unix, &limit],
         )
         .await?
         .into_iter()
         .map(|row| {
            Ok(SearchAccountSummary {
               session_id:          row.try_get(0)?,
               non_empty:           row.try_get(1)?,
               empty:               row.try_get(2)?,
               rate_limited:        row.try_get(3)?,
               last_empty_unix:     row.try_get(4)?,
               last_non_empty_unix: row.try_get(5)?,
            })
         })
         .collect()
   }

   pub async fn account_search_summary(
      &self,
      session_id: i64,
      minutes: i32,
   ) -> Result<Option<SearchAccountSummary>, Error> {
      let minutes = minutes.clamp(1, RETENTION_MINUTES);
      let end_unix = minute(now_unix()) + 60;
      let start_unix = end_unix - i64::from(minutes) * 60;
      let row = self
         .link
         .client()
         .query_opt(
            "SELECT
                COALESCE(SUM(non_empty), 0)::bigint AS non_empty,
                COALESCE(SUM(empty), 0)::bigint AS empty,
                COALESCE(SUM(rate_limited), 0)::bigint AS rate_limited,
                MAX(last_empty_unix) AS last_empty_unix,
                MAX(last_non_empty_unix) AS last_non_empty_unix
             FROM stats_search_account_minutes
             WHERE session_id = $1 AND minute_unix >= $2 AND minute_unix < $3
             HAVING COUNT(*) > 0",
            &[&session_id, &start_unix, &end_unix],
         )
         .await?;
      row.map(|row| {
         Ok(SearchAccountSummary {
            session_id,
            non_empty: row.try_get(0)?,
            empty: row.try_get(1)?,
            rate_limited: row.try_get(2)?,
            last_empty_unix: row.try_get(3)?,
            last_non_empty_unix: row.try_get(4)?,
         })
      })
      .transpose()
   }

   pub async fn recent_account_events(
      &self,
      kind: Option<Restriction>,
      before: Option<i64>,
      limit: i64,
   ) -> Result<Vec<AccountEvent>, Error> {
      self
         .recent_account_events_filtered(kind, None, before, limit)
         .await
   }

   /// One page of observations. `before` is the last event ID from the previous
   /// page; identity IDs come from the account database, which may be separate.
   pub async fn recent_account_events_filtered(
      &self,
      kind: Option<Restriction>,
      session_ids: Option<&[i64]>,
      before: Option<i64>,
      limit: i64,
   ) -> Result<Vec<AccountEvent>, Error> {
      let limit = limit.clamp(1, 200);
      let kind = kind.map(|kind| kind as i16);
      let before = before.unwrap_or(i64::MAX);
      self
         .account_events(
            "SELECT id, session_id, kind, observed_unix, endpoint, http_status, upstream_code, \
             evidence
          FROM stats_account_events
          WHERE ($1::smallint IS NULL OR kind = $1) AND id < $2
            AND ($3::bigint[] IS NULL OR session_id = ANY($3))
          ORDER BY id DESC LIMIT $4",
            &[&kind, &before, &session_ids, &limit],
         )
         .await
   }

   pub async fn account_timeline(&self, session_id: i64) -> Result<Vec<AccountEvent>, Error> {
      self
         .account_events(
            "SELECT id, session_id, kind, observed_unix, endpoint, http_status, upstream_code, \
             evidence
          FROM stats_account_events WHERE session_id = $1
          ORDER BY observed_unix DESC, id DESC LIMIT 500",
            &[&session_id],
         )
         .await
   }

   /// Latest recorded operational event for each supplied session ID.
   pub async fn latest_account_events(
      &self,
      session_ids: &[i64],
   ) -> Result<HashMap<i64, AccountEvent>, Error> {
      if session_ids.is_empty() {
         return Ok(HashMap::new());
      }
      let events = self
         .account_events(
            "SELECT e.id, e.session_id, e.kind, e.observed_unix, e.endpoint, e.http_status, \
             e.upstream_code, e.evidence
          FROM unnest($1::bigint[]) AS s(id)
          CROSS JOIN LATERAL (
             SELECT id, session_id, kind, observed_unix, endpoint, http_status, upstream_code, \
             evidence
             FROM stats_account_events
             WHERE session_id = s.id
             ORDER BY observed_unix DESC, id DESC
             LIMIT 1
          ) AS e",
            &[&session_ids],
         )
         .await?;
      Ok(events
         .into_iter()
         .map(|event| (event.session_id, event))
         .collect())
   }

   async fn account_events(
      &self,
      sql: &str,
      params: &[&(dyn tokio_postgres::types::ToSql + Sync)],
   ) -> Result<Vec<AccountEvent>, Error> {
      self
         .link
         .client()
         .query(sql, params)
         .await?
         .into_iter()
         .map(|row| {
            let kind = Restriction::from_i16(row.try_get(2)?)
               .ok_or_else(|| row.try_get::<_, Option<i16>>(2).unwrap_err())?;
            Ok(AccountEvent {
               id: row.try_get(0)?,
               session_id: row.try_get(1)?,
               kind,
               observed_unix: row.try_get(3)?,
               endpoint: row.try_get(4)?,
               http_status: row.try_get(5)?,
               upstream_code: row.try_get(6)?,
               evidence: row.try_get(7)?,
            })
         })
         .collect()
   }

   fn submit(&self, event: Event) {
      if self.tx.try_send(event).is_err() {
         self.dropped_events.fetch_add(1, Ordering::Relaxed);
      }
   }

   pub async fn snapshot(&self, minutes: i32) -> Result<Snapshot, Error> {
      let minutes = minutes.clamp(1, RETENTION_MINUTES);
      let end_unix = minute(now_unix()) + 60;
      let start_unix = end_unix - i64::from(minutes) * 60;
      let rows = self
         .link
         .client()
         .query(
            "SELECT minute_unix, received, success, empty, rejected, rate_limited, failed, other,
                 challenged, latency_sum_ms, latency_max_ms, answered_latency_samples,
                 answered_latency_sum_ms, answered_latency_max_ms
          FROM stats_minute_buckets WHERE minute_unix >= $1 AND minute_unix < $2 ORDER BY \
             minute_unix",
            &[&start_unix, &end_unix],
         )
         .await?;
      let mut buckets = Vec::with_capacity(rows.len());
      let mut totals = RequestCounts::default();
      let mut latency = LatencySummary::default();
      let mut answered_latency = LatencySummary::default();
      for row in rows {
         let counts = RequestCounts {
            received:     row.try_get(1)?,
            success:      row.try_get(2)?,
            empty:        row.try_get(3)?,
            rejected:     row.try_get(4)?,
            rate_limited: row.try_get(5)?,
            failed:       row.try_get(6)?,
            other:        row.try_get(7)?,
            challenged:   row.try_get(8)?,
         };
         let bucket = MinuteBucket {
            minute_unix: row.try_get(0)?,
            latency: LatencySummary::new(counts.finished(), row.try_get(9)?, row.try_get(10)?),
            answered_latency: LatencySummary::new(
               row.try_get(11)?,
               row.try_get(12)?,
               row.try_get(13)?,
            ),
            counts,
         };
         totals.add(&bucket.counts);
         latency.merge(bucket.latency);
         answered_latency.merge(bucket.answered_latency);
         buckets.push(bucket);
      }
      let search_only = Restriction::SearchOnly as i16;
      let suspended = Restriction::Suspended as i16;
      // One latest observation per account and restriction kind is retained.
      let restrictions = self
         .link
         .client()
         .query(
            "SELECT last_seen_unix / 60 * 60 AS minute_unix,
                 count(*) FILTER (WHERE kind = $3), count(*) FILTER (WHERE kind = $4)
          FROM stats_restrictions WHERE last_seen_unix >= $1 AND last_seen_unix < $2
          GROUP BY 1 ORDER BY 1 DESC",
            &[&start_unix, &end_unix, &search_only, &suspended],
         )
         .await?
         .into_iter()
         .map(|row| {
            Ok(RestrictionMinute {
               minute_unix: row.try_get(0)?,
               search_only: row.try_get(1)?,
               suspended:   row.try_get(2)?,
            })
         })
         .collect::<Result<Vec<_>, Error>>()?;
      Ok(Snapshot {
         minutes,
         start_unix,
         end_unix,
         buckets,
         latency,
         answered_latency,
         totals,
         restrictions,
         dropped_events: self.dropped_events.load(Ordering::Relaxed),
      })
   }
}

fn now_unix() -> i64 {
   SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap_or_default()
      .as_secs() as i64
}

const fn minute(unix: i64) -> i64 {
   unix - unix.rem_euclid(60)
}

const fn restricted_bucket_kind(kind: Restriction) -> Option<Restriction> {
   match kind {
      Restriction::SearchOnly | Restriction::SearchBanned => Some(Restriction::SearchOnly),
      Restriction::Suspended => Some(Restriction::Suspended),
      _ => None,
   }
}

enum Event {
   Started(i64),
   Finished(i64, Outcome, i64),
   Restricted(i64, Restriction, i64),
   Account(AccountEvent),
   SearchAccount(i64, i64, SearchAccountOutcome, i64),
   /// The minute, what happened, and when.
   Degraded(i64, DegradedEvent, i64),
}

#[derive(Default, Serialize)]
struct MinuteUpdate {
   minute_unix:              i64,
   #[serde(flatten)]
   counts:                   RequestCounts,
   latency_sum_ms:           i64,
   latency_max_ms:           i64,
   answered_latency_samples: i64,
   answered_latency_sum_ms:  i64,
   answered_latency_max_ms:  i64,
}

#[derive(Default)]
struct SearchAccountMinuteUpdate {
   non_empty:           i64,
   empty:               i64,
   rate_limited:        i64,
   last_empty_unix:     Option<i64>,
   last_non_empty_unix: Option<i64>,
}

#[derive(Default, Serialize)]
struct DegradedMinuteUpdate {
   minute_unix: i64,
   #[serde(flatten)]
   counts:      DegradedCounts,
}

struct DegradedAccountUpdate {
   calls:             i64,
   results:           i64,
   empty:             i64,
   failed:            i64,
   refused:           i64,
   first_unix:        i64,
   last_call_unix:    Option<i64>,
   last_refused_unix: Option<i64>,
}

impl DegradedAccountUpdate {
   const fn starting(when: i64) -> Self {
      Self {
         calls:             0,
         results:           0,
         empty:             0,
         failed:            0,
         refused:           0,
         first_unix:        when,
         last_call_unix:    None,
         last_refused_unix: None,
      }
   }
}

fn latest_of(known: Option<i64>, when: i64) -> Option<i64> {
   Some(known.map_or(when, |prev| prev.max(when)))
}

#[derive(Default)]
struct Batch {
   minutes:           BTreeMap<i64, MinuteUpdate>,
   restrictions:      HashMap<(i64, i16), i64>,
   account_events:    Vec<AccountEvent>,
   search_accounts:   BTreeMap<(i64, i64), SearchAccountMinuteUpdate>,
   degraded_minutes:  BTreeMap<i64, DegradedMinuteUpdate>,
   degraded_accounts: BTreeMap<i64, DegradedAccountUpdate>,
   events:            usize,
}

impl Batch {
   fn minute(&mut self, key: i64) -> &mut MinuteUpdate {
      self.minutes.entry(key).or_insert_with(|| {
         MinuteUpdate {
            minute_unix: key,
            ..Default::default()
         }
      })
   }

   fn record(&mut self, event: Event) {
      self.events += 1;
      match event {
         Event::Started(key) => self.minute(key).counts.received += 1,
         Event::Finished(key, outcome, elapsed_ms) => {
            let update = self.minute(key);
            update.counts.finish(outcome);
            update.latency_sum_ms += elapsed_ms;
            update.latency_max_ms = update.latency_max_ms.max(elapsed_ms);
            if matches!(outcome, Outcome::Success | Outcome::Empty) {
               update.answered_latency_samples += 1;
               update.answered_latency_sum_ms += elapsed_ms;
               update.answered_latency_max_ms = update.answered_latency_max_ms.max(elapsed_ms);
            }
         },
         Event::Restricted(session_id, kind, when) => {
            let latest = self
               .restrictions
               .entry((session_id, kind as i16))
               .or_insert(when);
            *latest = (*latest).max(when);
         },
         Event::Account(event) => self.account_events.push(event),
         Event::SearchAccount(minute_unix, session_id, outcome, when) => {
            let entry = self
               .search_accounts
               .entry((minute_unix, session_id))
               .or_default();
            match outcome {
               SearchAccountOutcome::NonEmpty => {
                  entry.non_empty += 1;
                  entry.last_non_empty_unix = Some(
                     entry
                        .last_non_empty_unix
                        .map_or(when, |prev| prev.max(when)),
                  );
               },
               SearchAccountOutcome::Empty => {
                  entry.empty += 1;
                  entry.last_empty_unix =
                     Some(entry.last_empty_unix.map_or(when, |prev| prev.max(when)));
               },
               SearchAccountOutcome::RateLimited => {
                  entry.rate_limited += 1;
               },
            }
         },
         Event::Degraded(minute_unix, event, when) => {
            self
               .degraded_minutes
               .entry(minute_unix)
               .or_insert_with(|| {
                  DegradedMinuteUpdate {
                     minute_unix,
                     ..Default::default()
                  }
               })
               .counts
               .record(event);
            let (DegradedEvent::Call { session_id, .. } | DegradedEvent::Refused { session_id }) =
               event
            else {
               return;
            };
            let account = self
               .degraded_accounts
               .entry(session_id)
               .or_insert_with(|| DegradedAccountUpdate::starting(when));
            account.first_unix = account.first_unix.min(when);
            match event {
               DegradedEvent::Call { outcome, .. } => {
                  account.calls += 1;
                  match outcome {
                     DegradedOutcome::Results => account.results += 1,
                     DegradedOutcome::Empty => account.empty += 1,
                     DegradedOutcome::Failed => account.failed += 1,
                  }
                  account.last_call_unix = latest_of(account.last_call_unix, when);
               },
               _ => {
                  account.refused += 1;
                  account.last_refused_unix = latest_of(account.last_refused_unix, when);
               },
            }
         },
      }
   }

   async fn write(&self, client: &Client) -> Result<(), Error> {
      let minutes = serde_json::json!(self.minutes.values().collect::<Vec<_>>());
      // Pass IDs directly as typed PostgreSQL parameters, never through Serde.
      let mut ids = Vec::with_capacity(self.restrictions.len());
      let mut kinds = Vec::with_capacity(self.restrictions.len());
      let mut times = Vec::with_capacity(self.restrictions.len());
      for (&(session_id, kind), &last_seen_unix) in &self.restrictions {
         ids.push(session_id);
         kinds.push(kind);
         times.push(last_seen_unix);
      }
      client
         .execute(WRITE_BATCH, &[&minutes, &ids, &kinds, &times])
         .await?;
      if !self.search_accounts.is_empty() {
         let cap = self.search_accounts.len();
         let mut sa_minutes = Vec::with_capacity(cap);
         let mut sa_ids = Vec::with_capacity(cap);
         let mut sa_non_empty = Vec::with_capacity(cap);
         let mut sa_empty = Vec::with_capacity(cap);
         let mut sa_rate_limited = Vec::with_capacity(cap);
         let mut sa_last_empty: Vec<Option<i64>> = Vec::with_capacity(cap);
         let mut sa_last_non_empty: Vec<Option<i64>> = Vec::with_capacity(cap);
         for (&(minute_unix, session_id), update) in &self.search_accounts {
            sa_minutes.push(minute_unix);
            sa_ids.push(session_id);
            sa_non_empty.push(update.non_empty);
            sa_empty.push(update.empty);
            sa_rate_limited.push(update.rate_limited);
            sa_last_empty.push(update.last_empty_unix);
            sa_last_non_empty.push(update.last_non_empty_unix);
         }
         client
            .execute(
               "INSERT INTO stats_search_account_minutes
                (minute_unix, session_id, non_empty, empty, rate_limited, last_empty_unix, \
                last_non_empty_unix)
                SELECT * FROM unnest(
                   $1::bigint[], $2::bigint[], $3::bigint[], $4::bigint[], $5::bigint[], \
                $6::bigint[], $7::bigint[]
                ) AS s (
                   minute_unix, session_id, non_empty, empty, rate_limited, last_empty_unix, \
                last_non_empty_unix
                )
                ORDER BY minute_unix, session_id
                ON CONFLICT (minute_unix, session_id) DO UPDATE SET
                   non_empty = stats_search_account_minutes.non_empty + EXCLUDED.non_empty,
                   empty = stats_search_account_minutes.empty + EXCLUDED.empty,
                   rate_limited = stats_search_account_minutes.rate_limited + \
                EXCLUDED.rate_limited,
                   last_empty_unix = GREATEST(
                      stats_search_account_minutes.last_empty_unix,
                      EXCLUDED.last_empty_unix
                   ),
                   last_non_empty_unix = GREATEST(
                      stats_search_account_minutes.last_non_empty_unix,
                      EXCLUDED.last_non_empty_unix
                   )",
               &[
                  &sa_minutes,
                  &sa_ids,
                  &sa_non_empty,
                  &sa_empty,
                  &sa_rate_limited,
                  &sa_last_empty,
                  &sa_last_non_empty,
               ],
            )
            .await?;
      }
      if !self.account_events.is_empty() {
         let events = self
            .account_events
            .iter()
            .map(|event| {
               serde_json::json!({
                  "session_id": event.session_id,
                  "kind": event.kind as i16,
                  "observed_unix": event.observed_unix,
                  "endpoint": event.endpoint,
                  "http_status": event.http_status,
                  "upstream_code": event.upstream_code,
                  "evidence": event.evidence,
               })
            })
            .collect::<Vec<_>>();
         client
            .execute(
               "INSERT INTO stats_account_events
             (session_id, kind, observed_unix, endpoint, http_status, upstream_code, evidence)
             SELECT * FROM jsonb_to_recordset($1) AS e (
               session_id bigint, kind smallint, observed_unix bigint, endpoint text,
               http_status integer, upstream_code integer, evidence text)",
               &[&serde_json::Value::Array(events)],
            )
            .await?;
      }
      // Last, so nothing above waits on these.
      if !self.degraded_minutes.is_empty() {
         let minutes = serde_json::json!(self.degraded_minutes.values().collect::<Vec<_>>());
         client.execute(WRITE_DEGRADED_MINUTES, &[&minutes]).await?;
      }
      if !self.degraded_accounts.is_empty() {
         let cap = self.degraded_accounts.len();
         let mut ids = Vec::with_capacity(cap);
         let mut calls = Vec::with_capacity(cap);
         let mut results = Vec::with_capacity(cap);
         let mut empty = Vec::with_capacity(cap);
         let mut failed = Vec::with_capacity(cap);
         let mut refused = Vec::with_capacity(cap);
         let mut first: Vec<i64> = Vec::with_capacity(cap);
         let mut last_call: Vec<Option<i64>> = Vec::with_capacity(cap);
         let mut last_refused: Vec<Option<i64>> = Vec::with_capacity(cap);
         for (&session_id, update) in &self.degraded_accounts {
            ids.push(session_id);
            calls.push(update.calls);
            results.push(update.results);
            empty.push(update.empty);
            failed.push(update.failed);
            refused.push(update.refused);
            first.push(update.first_unix);
            last_call.push(update.last_call_unix);
            last_refused.push(update.last_refused_unix);
         }
         client
            .execute(WRITE_DEGRADED_ACCOUNTS, &[
               &ids,
               &calls,
               &results,
               &empty,
               &failed,
               &refused,
               &first,
               &last_call,
               &last_refused,
            ])
            .await?;
      }
      Ok(())
   }
}

async fn run_writer(
   link: Arc<Link>,
   mut rx: mpsc::Receiver<Event>,
   dropped_events: Arc<AtomicU64>,
) {
   let mut ticker = interval(FLUSH_INTERVAL);
   ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
   let mut batch = Batch::default();
   let mut last_heartbeat = None;
   let mut last_maintenance = None;
   let mut last_warning: Option<Instant> = None;
   loop {
      let closed = tokio::select! {
         _ = ticker.tick() => false,
         event = rx.recv() => match event {
            Some(event) => {
               batch.record(event);
               if batch.events < BATCH_CAPACITY {
                  continue;
               }
               false
            },
            None => true,
         },
      };
      let now = now_unix();
      let current_minute = minute(now);
      if !closed && last_heartbeat != Some(current_minute) {
         batch.minute(current_minute);
      }
      if !batch.minutes.is_empty()
         || !batch.restrictions.is_empty()
         || !batch.account_events.is_empty()
         || !batch.search_accounts.is_empty()
         || !batch.degraded_minutes.is_empty()
         || !batch.degraded_accounts.is_empty()
      {
         match batch.write(&link.client()).await {
            Ok(()) => last_heartbeat = Some(current_minute),
            Err(error) => {
               dropped_events.fetch_add(batch.events as u64, Ordering::Relaxed);
               if last_warning.is_none_or(|time| time.elapsed() >= Duration::from_secs(60)) {
                  tracing::warn!(%error, "could not write postgres stats batch");
                  last_warning = Some(Instant::now());
               }
            },
         }
         // Retrying an ambiguous write can double-count and holding it can stall
         // subsequent telemetry indefinitely. Drop the failed batch instead.
         batch = Batch::default();
      }
      if closed {
         break;
      }
      if last_maintenance.is_none_or(|time: Instant| time.elapsed() >= MAINTENANCE_INTERVAL) {
         last_maintenance = Some(Instant::now());
         if let Err(error) = prune(&link.client(), now).await {
            tracing::warn!(%error, "could not prune postgres stats");
         }
      }
   }
}

async fn prune(client: &Client, now: i64) -> Result<(), Error> {
   let retention = i64::from(RETENTION_MINUTES) * 60;
   let bucket_cutoff = minute(now) - retention;
   let restriction_cutoff = now - retention;
   client
      .execute(PRUNE, &[&bucket_cutoff, &restriction_cutoff])
      .await?;
   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn separates_start_and_finish_minutes_and_tracks_all_outcomes() {
      let mut batch = Batch::default();
      batch.record(Event::Started(minute(119)));
      for (outcome, elapsed) in [
         (Outcome::Success, 20),
         (Outcome::Empty, 31),
         (Outcome::Rejected, 1),
         (Outcome::RateLimited, 2),
         (Outcome::Failed, 3),
         (Outcome::Other, 4),
         (Outcome::Challenged, 90),
      ] {
         batch.record(Event::Finished(minute(120), outcome, elapsed));
      }
      let started = &batch.minutes[&60];
      let finished = &batch.minutes[&120];
      assert_eq!(started.counts.received, 1);
      assert_eq!(started.counts.finished(), 0);
      assert_eq!(started.answered_latency_samples, 0);
      assert_eq!(finished.counts.received, 0);
      assert_eq!(finished.counts.finished(), 7);
      assert_eq!(finished.counts.success, 1);
      assert_eq!(finished.counts.empty, 1);
      assert_eq!(finished.counts.rejected, 1);
      assert_eq!(finished.counts.rate_limited, 1);
      assert_eq!(finished.counts.failed, 1);
      assert_eq!(finished.counts.other, 1);
      assert_eq!(finished.counts.challenged, 1);
      assert_eq!(finished.latency_sum_ms, 151);
      assert_eq!(finished.latency_max_ms, 90);
      assert_eq!(finished.answered_latency_samples, 2);
      assert_eq!(finished.answered_latency_sum_ms, 51);
      assert_eq!(finished.answered_latency_max_ms, 31);
   }

   #[test]
   fn refusals_have_no_answer_timing_but_a_zero_ms_answer_counts() {
      let mut batch = Batch::default();
      batch.record(Event::Finished(60, Outcome::Rejected, 5));
      batch.record(Event::Finished(60, Outcome::Challenged, 1));
      batch.record(Event::Finished(60, Outcome::Redirect, 2));
      batch.record(Event::Finished(120, Outcome::Success, 0));
      let refused = &batch.minutes[&60];
      assert_eq!(refused.counts.finished(), 3);
      assert_eq!(refused.counts.success, 1);
      assert_eq!(refused.latency_sum_ms, 8);
      assert_eq!(refused.answered_latency_samples, 0);
      assert_eq!(refused.answered_latency_sum_ms, 0);
      assert_eq!(refused.answered_latency_max_ms, 0);
      assert_eq!(batch.minutes[&120].answered_latency_samples, 1);

      let mut timing = LatencySummary::new(0, 0, 0);
      assert_eq!(timing.avg_ms, None);
      assert_eq!(timing.max_ms, None);
      timing.merge(LatencySummary::new(1, 0, 0));
      assert_eq!(timing.avg_ms, Some(0.0));
      assert_eq!(timing.max_ms, Some(0));
      timing.merge(LatencySummary::new(2, 60, 50));
      timing.merge(LatencySummary::default());
      assert_eq!(timing, LatencySummary::new(3, 60, 50));
   }

   #[test]
   fn heartbeat_does_not_backfill_missing_minutes() {
      let mut batch = Batch::default();
      batch.minute(60);
      batch.minute(180);
      assert_eq!(batch.minutes.keys().copied().collect::<Vec<_>>(), [60, 180]);
      assert_eq!(batch.minutes[&180].counts.received, 0);
      assert_eq!(batch.events, 0);
   }

   #[test]
   fn deduplicates_restrictions_by_kind_and_keeps_the_latest_time() {
      let mut batch = Batch::default();
      batch.record(Event::Restricted(1, Restriction::SearchOnly, 40));
      batch.record(Event::Restricted(1, Restriction::SearchOnly, 30));
      batch.record(Event::Restricted(1, Restriction::Suspended, 45));
      batch.record(Event::Restricted(2, Restriction::SearchOnly, 50));
      assert_eq!(batch.restrictions.len(), 3);
      assert_eq!(batch.restrictions[&(1, Restriction::SearchOnly as i16)], 40);
      assert_eq!(batch.restrictions[&(1, Restriction::Suspended as i16)], 45);
   }

   #[tokio::test]
   #[ignore = "requires a local PostgreSQL account that can create temporary tables"]
   async fn postgres_stats_round_trip() {
      let url = env::var("TEAPOT_STATS_TEST_DATABASE_URL").unwrap();
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
      tokio::spawn(connection);
      let timestamp = now_unix();
      let key = minute(timestamp);
      // One historical minute and one shared with a pre-upgrade writer.
      client
         .batch_execute(
            "CREATE TEMP TABLE stats_minute_buckets (
               minute_unix bigint PRIMARY KEY, received bigint NOT NULL, success bigint NOT NULL,
               empty bigint NOT NULL, rejected bigint NOT NULL, rate_limited bigint NOT NULL,
               failed bigint NOT NULL, other bigint NOT NULL, challenged bigint NOT NULL DEFAULT 0,
               latency_sum_ms bigint NOT NULL, latency_max_ms bigint NOT NULL
            )",
         )
         .await
         .unwrap();
      client
         .execute(
            "INSERT INTO stats_minute_buckets VALUES
               ($1, 1, 1, 0, 0, 0, 0, 0, 0, 900, 900),
               ($2, 1, 1, 0, 0, 0, 0, 0, 0, 300, 300)",
            &[&(key - 180), &key],
         )
         .await
         .unwrap();
      let schema = SCHEMA.replace("CREATE TABLE", "CREATE TEMP TABLE");
      client.batch_execute(&schema).await.unwrap();
      client.batch_execute(&schema).await.unwrap();
      let client = Arc::new(client);
      let (tx, _) = mpsc::channel(1);
      let store = StatsStore {
         link: Arc::new(Link(RwLock::new(Arc::clone(&client)))),
         tx,
         dropped_events: Arc::default(),
      };
      let old = store.snapshot(15).await.unwrap();
      assert_eq!(old.totals.success, 2);
      assert_eq!(old.latency.avg_ms, Some(600.0));
      assert_eq!(old.answered_latency, LatencySummary::default());

      let mut batch = Batch::default();
      batch.record(Event::Started(key));
      batch.record(Event::Finished(key, Outcome::Empty, 35));
      batch.record(Event::Restricted(17, Restriction::Suspended, timestamp));
      batch.record(Event::SearchAccount(
         key,
         1235,
         SearchAccountOutcome::Empty,
         timestamp,
      ));
      batch.record(Event::SearchAccount(
         key,
         1235,
         SearchAccountOutcome::RateLimited,
         timestamp,
      ));
      for (minute_unix, event, when) in [
         (key, degraded_call(77, true, DegradedOutcome::Results), timestamp),
         (key, degraded_call(77, false, DegradedOutcome::Empty), timestamp + 1),
         (key, DegradedEvent::Refused { session_id: 78 }, timestamp),
         (key, DegradedEvent::LiveCache, timestamp),
         (key - 7200, DegradedEvent::Unavailable, timestamp - 7200),
      ] {
         batch.record(Event::Degraded(minute_unix, event, when));
      }
      batch.write(&client).await.unwrap();
      batch.write(&client).await.unwrap();

      // Written twice, so every count is doubled and every time is kept.
      let degraded = store.degraded_search_report().await.unwrap();
      let [hour, day, week] = degraded.windows.as_slice() else {
         panic!("expected one window per entry of DEGRADED_WINDOWS");
      };
      assert_eq!([hour.minutes, day.minutes, week.minutes], DEGRADED_WINDOWS);
      assert_eq!((hour.counts.latest_results, hour.counts.top_empty), (2, 2));
      assert_eq!(hour.counts.calls(), 4);
      assert_eq!((hour.counts.refused, hour.counts.live_cache), (2, 2));
      assert_eq!((hour.counts.unavailable, day.counts.unavailable), (0, 2));
      assert_eq!(week.counts, day.counts);
      assert_eq!((hour.accounts, hour.refused_accounts), (1, 1));
      assert_eq!(degraded.used_ids, [77]);
      let [flagged, used] = degraded.accounts.as_slice() else {
         panic!("expected the refused account, then the one used");
      };
      assert_eq!((flagged.session_id, flagged.calls, flagged.refused), (78, 0, 2));
      assert_eq!(flagged.last_refused_unix, Some(timestamp));
      assert_eq!((used.session_id, used.calls, used.refused), (77, 4, 0));
      assert_eq!((used.results, used.empty, used.failed), (2, 2, 0));
      assert_eq!(
         (used.first_unix, used.last_call_unix, used.last_refused_unix),
         (timestamp, Some(timestamp + 1), None)
      );

      let mut batch2 = Batch::default();
      batch2.record(Event::Finished(key - 120, Outcome::Rejected, 4));
      batch2.record(Event::Finished(key - 120, Outcome::Challenged, 1));
      batch2.record(Event::Finished(key - 60, Outcome::Success, 110));
      batch2.record(Event::Finished(key, Outcome::Success, 20));
      batch2.record(Event::Finished(key, Outcome::Challenged, 1000));
      batch2.record(Event::SearchAccount(
         key,
         1235,
         SearchAccountOutcome::NonEmpty,
         timestamp + 5,
      ));
      batch2.write(&client).await.unwrap();
      let snapshot = store.snapshot(15).await.unwrap();
      assert_eq!(snapshot.totals.received, 4);
      assert_eq!(snapshot.totals.success, 4);
      assert_eq!(snapshot.totals.empty, 2);
      assert_eq!(snapshot.latency, LatencySummary::new(9, 2405, 1000));
      assert_eq!(snapshot.answered_latency, LatencySummary::new(4, 200, 110));
      let [old, refused, admitted, mixed] = snapshot.buckets.as_slice() else {
         panic!("expected four distinct minutes");
      };
      assert_eq!(old.answered_latency, LatencySummary::default());
      assert_eq!(refused.answered_latency, LatencySummary::default());
      assert_eq!(refused.latency, LatencySummary::new(2, 5, 4));
      assert_eq!(admitted.answered_latency, LatencySummary::new(1, 110, 110));
      assert_eq!(mixed.latency, LatencySummary::new(5, 1390, 1000));
      assert_eq!(mixed.answered_latency, LatencySummary::new(3, 90, 35));
      assert_eq!(snapshot.restrictions.len(), 1);
      assert_eq!(snapshot.restrictions[0].suspended, 1);

      let summaries = store.search_account_summaries(15, 10).await.unwrap();
      assert_eq!(summaries.len(), 1);
      assert_eq!(summaries[0].session_id, 1235);
      assert_eq!(summaries[0].empty, 2);
      assert_eq!(summaries[0].non_empty, 1);
      assert_eq!(summaries[0].rate_limited, 2);
      assert_eq!(summaries[0].last_empty_unix, Some(timestamp));
      assert_eq!(summaries[0].last_non_empty_unix, Some(timestamp + 5));

      let single = store
         .account_search_summary(1235, 15)
         .await
         .unwrap()
         .unwrap();
      assert_eq!(single, summaries[0]);
      assert_eq!(store.account_search_summary(9999, 15).await.unwrap(), None);

      prune(&client, timestamp).await.unwrap();
   }

   #[tokio::test]
   #[ignore = "requires a local PostgreSQL account"]
   async fn a_connection_the_server_closed_is_reopened() {
      let url = env::var("TEAPOT_STATS_TEST_DATABASE_URL").unwrap();
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
      let link = Arc::new(Link::new(client));
      tokio::spawn(keep_open(url, Arc::downgrade(&link), connection));
      let closed = link.client();
      // What a restart does to every session, and recovery from a crashed
      // backend with it.
      let _ = closed
         .batch_execute("SELECT pg_terminate_backend(pg_backend_pid())")
         .await;
      timeout(Duration::from_secs(10), async {
         while Arc::ptr_eq(&link.client(), &closed) {
            sleep(Duration::from_millis(10)).await;
         }
      })
      .await
      .unwrap();
      assert!(closed.is_closed());
      let row = link.client().query_one("SELECT 1", &[]).await.unwrap();
      assert_eq!(row.get::<_, i32>(0), 1);
   }

   #[test]
   fn snapshot_exposes_aggregates_without_session_ids() {
      let snapshot = Snapshot {
         minutes:          1,
         start_unix:       60,
         end_unix:         120,
         buckets:          vec![],
         totals:           RequestCounts::default(),
         latency:          LatencySummary::new(0, 0, 0),
         answered_latency: LatencySummary::default(),
         restrictions:     vec![RestrictionMinute {
            minute_unix: 60,
            search_only: 1,
            suspended:   0,
         }],
         dropped_events:   0,
      };
      let json = serde_json::to_value(snapshot).unwrap();
      assert!(!json.to_string().contains("session_id"));
      assert_eq!(json["restrictions"][0]["search_only"], 1);
      assert!(json["latency"]["avg_ms"].is_null());
      assert_eq!(json["answered_latency"]["samples"], 0);
      assert!(json["answered_latency"]["avg_ms"].is_null());
      assert!(json["answered_latency"]["max_ms"].is_null());
      let latency = LatencySummary::new(2, 31, 20);
      assert_eq!(latency.avg_ms, Some(15.5));
      assert_eq!(latency.max_ms, Some(20));
   }

   #[test]
   fn maps_account_restrictions_to_separate_search_and_suspended_buckets() {
      assert_eq!(
         restricted_bucket_kind(Restriction::SearchOnly),
         Some(Restriction::SearchOnly)
      );
      assert_eq!(
         restricted_bucket_kind(Restriction::SearchBanned),
         Some(Restriction::SearchOnly)
      );
      assert_eq!(
         restricted_bucket_kind(Restriction::Suspended),
         Some(Restriction::Suspended)
      );
      assert_eq!(restricted_bucket_kind(Restriction::Reinstated), None);
      assert_eq!(restricted_bucket_kind(Restriction::RateLimited), None);
      assert_eq!(restricted_bucket_kind(Restriction::SearchEmptyStreak), None);
      assert_eq!(
         Restriction::from_i16(12),
         Some(Restriction::SearchEmptyStreak)
      );
      // An account moved to the other pool is restricted in nothing.
      assert_eq!(restricted_bucket_kind(Restriction::Moved), None);
      assert_eq!(Restriction::from_i16(13), Some(Restriction::Moved));
      assert_eq!(Restriction::from_i16(14), None);
   }

   #[test]
   fn aggregates_search_account_outcomes_per_minute_and_session() {
      let mut batch = Batch::default();
      batch.record(Event::SearchAccount(
         60,
         1235,
         SearchAccountOutcome::Empty,
         70,
      ));
      batch.record(Event::SearchAccount(
         60,
         1235,
         SearchAccountOutcome::Empty,
         85,
      ));
      batch.record(Event::SearchAccount(
         60,
         1235,
         SearchAccountOutcome::RateLimited,
         90,
      ));
      batch.record(Event::SearchAccount(
         60,
         5183,
         SearchAccountOutcome::NonEmpty,
         75,
      ));
      batch.record(Event::SearchAccount(
         60,
         5183,
         SearchAccountOutcome::Empty,
         80,
      ));

      let broken = &batch.search_accounts[&(60, 1235)];
      assert_eq!(broken.non_empty, 0);
      assert_eq!(broken.empty, 2);
      assert_eq!(broken.rate_limited, 1);
      assert_eq!(broken.last_empty_unix, Some(85));
      assert_eq!(broken.last_non_empty_unix, None);

      let healthy = &batch.search_accounts[&(60, 5183)];
      assert_eq!(healthy.non_empty, 1);
      assert_eq!(healthy.empty, 1);
      assert_eq!(healthy.rate_limited, 0);
      assert_eq!(healthy.last_empty_unix, Some(80));
      assert_eq!(healthy.last_non_empty_unix, Some(75));
   }

   const fn degraded_call(session_id: i64, latest: bool, outcome: DegradedOutcome) -> DegradedEvent {
      DegradedEvent::Call {
         session_id,
         latest,
         outcome,
      }
   }

   #[test]
   fn degraded_search_is_counted_by_minute_and_by_account() {
      let mut batch = Batch::default();
      for (minute_unix, event, when) in [
         (60, degraded_call(7, true, DegradedOutcome::Results), 70),
         (60, degraded_call(7, true, DegradedOutcome::Empty), 95),
         (60, degraded_call(8, false, DegradedOutcome::Failed), 80),
         (120, degraded_call(7, false, DegradedOutcome::Results), 130),
         (120, DegradedEvent::Refused { session_id: 9 }, 140),
         (120, DegradedEvent::NoAccount, 150),
         (120, DegradedEvent::LiveCache, 150),
         (120, DegradedEvent::LiveCache, 151),
         (120, DegradedEvent::Fallback, 152),
         (120, DegradedEvent::Unavailable, 153),
      ] {
         batch.record(Event::Degraded(minute_unix, event, when));
      }
      assert_eq!(batch.events, 10);

      let first = batch.degraded_minutes[&60].counts;
      assert_eq!(
         (first.latest_results, first.latest_empty, first.top_failed),
         (1, 1, 1)
      );
      assert_eq!((first.top(), first.latest(), first.calls()), (1, 2, 3));
      assert_eq!((first.results(), first.empty(), first.failed()), (1, 1, 1));
      assert_eq!(first.free_searches(), 0);

      let second = batch.degraded_minutes[&120].counts;
      assert_eq!((second.top_results, second.calls()), (1, 1));
      // A lease dropped unsent and a call with no account are not calls.
      assert_eq!((second.refused, second.no_account), (1, 1));
      assert_eq!(
         (second.live_cache, second.fallback, second.unavailable),
         (2, 1, 1)
      );
      assert_eq!(second.free_searches(), 4);

      // Only an event that names an account is kept against one.
      assert_eq!(
         batch.degraded_accounts.keys().copied().collect::<Vec<_>>(),
         [7, 8, 9]
      );
      let used = &batch.degraded_accounts[&7];
      assert_eq!((used.calls, used.results, used.empty, used.failed), (3, 2, 1, 0));
      assert_eq!(used.refused, 0);
      assert_eq!(
         (used.first_unix, used.last_call_unix, used.last_refused_unix),
         (70, Some(130), None)
      );
      let refused = &batch.degraded_accounts[&9];
      assert_eq!((refused.calls, refused.refused), (0, 1));
      assert_eq!(
         (refused.first_unix, refused.last_call_unix, refused.last_refused_unix),
         (140, None, Some(140))
      );

      // The row the upsert reads names every column it sets.
      let row = serde_json::to_value(&batch.degraded_minutes[&120]).unwrap();
      assert_eq!(row["minute_unix"], 120);
      assert_eq!(row["live_cache"], 2);
      for column in [
         "top_results",
         "top_empty",
         "top_failed",
         "latest_results",
         "latest_empty",
         "latest_failed",
         "refused",
         "no_account",
         "live_cache",
         "fallback",
         "unavailable",
      ] {
         assert!(row.get(column).is_some(), "{column}");
         assert!(WRITE_DEGRADED_MINUTES.contains(&format!("{column} bigint")), "{column}");
         assert!(SCHEMA.contains(&format!("{column} bigint NOT NULL")), "{column}");
      }
      assert_eq!(row.as_object().unwrap().len(), 12);
   }
}
