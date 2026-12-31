//! Persistent Search Pass API read & bandwidth telemetry for
//! `/admin/stats/api-reads`.
//!
//! Tracks every authenticated Search Pass read across HTTP JSON API
//! (`/api/*`), WebSocket JSON API (`/api/ws`), authenticated RSS feeds, and
//! MCP/A2A agent endpoints. Deltas accumulate in memory with nanosecond lock
//! overhead and flush to PostgreSQL every 5 seconds so the hot request path
//! never waits on the database.

use std::{
   collections::{
      HashMap,
      HashSet,
   },
   env,
   fmt::Write as _,
   hash::{
      Hash as _,
      Hasher as _,
   },
   sync::{
      Arc,
      Mutex as StdMutex,
      PoisonError,
   },
   time::Duration,
};

use serde::Serialize;
use time::OffsetDateTime;
use tokio::{
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const FLUSH_EVERY: Duration = Duration::from_secs(5);
const PRUNE_EVERY_ROUNDS: u64 = 720; // ~1 hour
const MINUTE_RETENTION_SECS: i64 = 31 * 86_400;
const MAX_UNIQUE_IPS_PER_ACCOUNT: usize = 512;
const ACCOUNT_ROW_LIMIT: usize = 200;
const KEY_ROW_LIMIT: usize = 100;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pass_api_read_minutes (
   minute_unix bigint NOT NULL,
   account_id bigint NOT NULL,
   transport text NOT NULL,
   op text NOT NULL,
   ok_reads bigint NOT NULL DEFAULT 0,
   rate_limited bigint NOT NULL DEFAULT 0,
   error_reads bigint NOT NULL DEFAULT 0,
   response_bytes bigint NOT NULL DEFAULT 0,
   PRIMARY KEY (minute_unix, account_id, transport, op)
);
CREATE INDEX IF NOT EXISTS pass_api_read_minutes_account_idx
   ON pass_api_read_minutes (account_id, minute_unix DESC);
CREATE INDEX IF NOT EXISTS pass_api_read_minutes_time_idx
   ON pass_api_read_minutes (minute_unix DESC);

CREATE TABLE IF NOT EXISTS pass_api_read_totals (
   account_id bigint NOT NULL,
   key_label text NOT NULL,
   total_reads bigint NOT NULL DEFAULT 0,
   ok_reads bigint NOT NULL DEFAULT 0,
   rate_limited bigint NOT NULL DEFAULT 0,
   error_reads bigint NOT NULL DEFAULT 0,
   response_bytes bigint NOT NULL DEFAULT 0,
   first_seen_unix bigint NOT NULL,
   last_seen_unix bigint NOT NULL,
   PRIMARY KEY (account_id, key_label)
);
CREATE INDEX IF NOT EXISTS pass_api_read_totals_reads_idx
   ON pass_api_read_totals (total_reads DESC);
";

/// Outcome bucket for a single Search Pass API read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOutcome {
   Ok,
   RateLimited,
   Error,
}

impl ReadOutcome {
   #[must_use]
   pub const fn from_status(status: u16) -> Self {
      if status == 429 {
         Self::RateLimited
      } else if status >= 200 && status < 400 {
         Self::Ok
      } else {
         Self::Error
      }
   }
}

/// One authenticated Search Pass API read to record.
#[derive(Clone, Debug)]
pub struct ReadSample<'a> {
   pub account_id:     i64,
   pub key_label:      &'a str,
   pub transport:      &'a str,
   pub op:             &'a str,
   pub outcome:        ReadOutcome,
   pub response_bytes: u64,
   pub client_key:     Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct MinuteKey {
   minute_unix: i64,
   account_id:  i64,
   transport:   String,
   op:          String,
}

#[derive(Clone, Copy, Debug, Default)]
struct BucketDelta {
   ok_reads:       i64,
   rate_limited:   i64,
   error_reads:    i64,
   response_bytes: i64,
}

impl BucketDelta {
   fn add(&mut self, outcome: ReadOutcome, bytes: i64) {
      match outcome {
         ReadOutcome::Ok => self.ok_reads += 1,
         ReadOutcome::RateLimited => self.rate_limited += 1,
         ReadOutcome::Error => self.error_reads += 1,
      }
      self.response_bytes += bytes;
   }

   const fn total(self) -> i64 {
      self.ok_reads + self.rate_limited + self.error_reads
   }
}

#[derive(Clone, Copy, Debug)]
struct KeyDelta {
   delta:           BucketDelta,
   first_seen_unix: i64,
   last_seen_unix:  i64,
}

#[derive(Default)]
struct Pending {
   minutes: HashMap<MinuteKey, BucketDelta>,
   keys:    HashMap<(i64, String), KeyDelta>,
}

#[derive(Default)]
struct LiveActivity {
   /// `(day_bucket, set of hashed client IPs)` per account_id, capped at
   /// `MAX_UNIQUE_IPS_PER_ACCOUNT` so memory stays tiny and raw IPs are never
   /// persisted.
   ips_24h: HashMap<i64, (i64, HashSet<u64>)>,
}

impl LiveActivity {
   fn note_ip(&mut self, account_id: i64, client_key: &str, now: i64) {
      let day = now.div_euclid(86_400);
      let entry = self
         .ips_24h
         .entry(account_id)
         .or_insert_with(|| (day, HashSet::new()));
      if entry.0 != day {
         entry.0 = day;
         entry.1.clear();
      }
      if entry.1.len() < MAX_UNIQUE_IPS_PER_ACCOUNT {
         let mut hasher = std::collections::hash_map::DefaultHasher::new();
         client_key.hash(&mut hasher);
         entry.1.insert(hasher.finish());
      }
   }

   fn unique_ips_snapshot(&self, now: i64) -> HashMap<i64, usize> {
      let day = now.div_euclid(86_400);
      self
         .ips_24h
         .iter()
         .filter_map(|(&account_id, (seen_day, set))| {
            (*seen_day >= day - 1).then_some((account_id, set.len()))
         })
         .collect()
   }
}

#[derive(Clone)]
pub struct PassReadTracker {
   url:      String,
   db:       Arc<Mutex<Option<Client>>>,
   pending:  Arc<StdMutex<Pending>>,
   activity: Arc<StdMutex<LiveActivity>>,
}

/// Filter parameters for `/admin/stats/api-reads`.
#[derive(Clone, Debug, Default)]
pub struct ReadsFilter {
   pub range:     String,
   pub transport: String,
   pub sort:      String,
   pub query:     String,
}

impl ReadsFilter {
   #[must_use]
   pub fn normalized_range(&self) -> &'static str {
      match self.range.trim() {
         "15m" => "15m",
         "1h" => "1h",
         "6h" => "6h",
         "7d" => "7d",
         "30d" => "30d",
         _ => "24h",
      }
   }

   #[must_use]
   pub fn window_secs(&self) -> i64 {
      match self.normalized_range() {
         "15m" => 15 * 60,
         "1h" => 3600,
         "6h" => 6 * 3600,
         "7d" => 7 * 86_400,
         "30d" => 30 * 86_400,
         _ => 86_400,
      }
   }

   #[must_use]
   pub fn timeline_step_secs(&self) -> i64 {
      match self.normalized_range() {
         "15m" => 60,
         "1h" => 180,
         "6h" => 900,
         "24h" => 3600,
         "7d" => 6 * 3600,
         _ => 86_400,
      }
   }

   #[must_use]
   pub fn normalized_transport(&self) -> &'static str {
      match self.transport.trim() {
         "http" => "http",
         "ws" => "ws",
         "browser" => "browser",
         "rss" => "rss",
         "agent" => "agent",
         _ => "all",
      }
   }

   #[must_use]
   pub fn normalized_sort(&self) -> &'static str {
      match self.sort.trim() {
         "bytes" => "bytes",
         "reads_per_dollar" => "reads_per_dollar",
         "rate_limited" => "rate_limited",
         "all_time" => "all_time",
         _ => "reads",
      }
   }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ReadsSummary {
   pub window_reads:          i64,
   pub ok_reads:              i64,
   pub rate_limited:          i64,
   pub error_reads:           i64,
   pub response_bytes:        i64,
   pub active_accounts:       usize,
   pub reads_per_min:         f64,
   pub avg_bytes_per_read:    i64,
   pub all_time_reads:        i64,
   pub all_time_bytes:        i64,
   pub active_paid_cents:     i64,
   pub window_reads_per_usd:  Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AccountReadRow {
   pub account_id:        i64,
   pub username:          String,
   pub email:             String,
   pub active:            bool,
   pub paid_until:        i64,
   pub boost_packs:       usize,
   pub paid_cents:        i64,
   pub paid_orders:       i64,
   pub window_reads:      i64,
   pub ok_reads:          i64,
   pub rate_limited:      i64,
   pub error_reads:       i64,
   pub response_bytes:    i64,
   pub reads_per_min:     f64,
   pub live_reads_per_min: f64,
   pub all_time_reads:    i64,
   pub all_time_bytes:    i64,
   pub reads_per_dollar:  Option<f64>,
   pub http_reads:        i64,
   pub ws_reads:          i64,
   pub browser_reads:     i64,
   pub rss_reads:         i64,
   pub agent_reads:       i64,
   pub top_ops:           Vec<(String, i64)>,
   pub key_labels:        Vec<String>,
   pub keys_count:        i64,
   pub ips_count:         i64,
   pub unique_ips_24h:    usize,
   pub last_seen_unix:    i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct EndpointReadRow {
   pub op:             String,
   pub total_reads:    i64,
   pub ok_reads:       i64,
   pub rate_limited:   i64,
   pub error_reads:    i64,
   pub response_bytes: i64,
   pub accounts:       i64,
   pub share_pct:      f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct TransportReadRow {
   pub transport:      String,
   pub total_reads:    i64,
   pub ok_reads:       i64,
   pub rate_limited:   i64,
   pub response_bytes: i64,
   pub accounts:       i64,
   pub share_pct:      f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct KeyReadRow {
   pub account_id:     i64,
   pub username:       String,
   pub email:          String,
   pub key_label:      String,
   pub total_reads:    i64,
   pub ok_reads:       i64,
   pub rate_limited:   i64,
   pub error_reads:    i64,
   pub response_bytes: i64,
   pub last_seen_unix: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct TimelineBucket {
   pub bucket_unix:    i64,
   pub total_reads:    i64,
   pub rate_limited:   i64,
   pub response_bytes: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReadsPanel {
   pub range:         String,
   pub transport:     String,
   pub sort:          String,
   pub query:         String,
   pub generated_at:  i64,
   pub summary:       ReadsSummary,
   pub accounts:      Vec<AccountReadRow>,
   pub endpoints:     Vec<EndpointReadRow>,
   pub transports:    Vec<TransportReadRow>,
   pub keys:          Vec<KeyReadRow>,
   pub timeline:      Vec<TimelineBucket>,
   pub db_error:      Option<String>,
}

impl PassReadTracker {
   #[must_use]
   pub fn open() -> Self {
      let url = env::var("TEAPOT_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
      Self {
         url,
         db: Arc::new(Mutex::new(None)),
         pending: Arc::new(StdMutex::new(Pending::default())),
         activity: Arc::new(StdMutex::new(LiveActivity::default())),
      }
   }

   /// Initialize schema and start the background 5-second flush loop.
   pub async fn init_and_spawn(&self) {
      if let Err(err) = self.ensure_connected().await {
         tracing::warn!("pass_api_reads schema init deferred: {err}");
      }
      let tracker = self.clone();
      tokio::spawn(async move {
         let mut interval = tokio::time::interval(FLUSH_EVERY);
         let mut rounds = 0u64;
         loop {
            interval.tick().await;
            if let Err(err) = tracker.flush().await {
               tracing::warn!("pass_api_reads flush failed: {err}");
            }
            rounds = rounds.wrapping_add(1);
            if rounds.is_multiple_of(PRUNE_EVERY_ROUNDS)
               && let Err(err) = tracker.prune_old_minutes().await
            {
               tracing::warn!("pass_api_reads prune failed: {err}");
            }
         }
      });
   }

   /// Record one authenticated Search Pass API read in memory (non-blocking).
   pub fn record(&self, sample: ReadSample<'_>) {
      let now = OffsetDateTime::now_utc().unix_timestamp();
      let minute_unix = now - now.rem_euclid(60);
      let bytes = i64::try_from(sample.response_bytes).unwrap_or(i64::MAX);
      {
         let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
         let mkey = MinuteKey {
            minute_unix,
            account_id: sample.account_id,
            transport: sample.transport.to_owned(),
            op: sample.op.to_owned(),
         };
         pending
            .minutes
            .entry(mkey)
            .or_default()
            .add(sample.outcome, bytes);

         let label = if sample.key_label.is_empty() {
            "unknown".to_owned()
         } else {
            sample.key_label.to_owned()
         };
         let kentry = pending
            .keys
            .entry((sample.account_id, label))
            .or_insert(KeyDelta {
               delta:           BucketDelta::default(),
               first_seen_unix: now,
               last_seen_unix:  now,
            });
         kentry.delta.add(sample.outcome, bytes);
         kentry.last_seen_unix = kentry.last_seen_unix.max(now);
      }
      if let Some(client_key) = sample.client_key
         && !client_key.is_empty()
      {
         self
            .activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .note_ip(sample.account_id, client_key, now);
      }
   }

   async fn ensure_connected(&self) -> Result<(), String> {
      let mut guard = self.db.lock().await;
      if let Some(client) = guard.as_ref()
         && !client.is_closed()
      {
         return Ok(());
      }
      let (client, connection) = timeout(CONNECT_TIMEOUT, tokio_postgres::connect(&self.url, NoTls))
         .await
         .map_err(|_| "postgres connect timed out".to_owned())?
         .map_err(|err| format!("postgres connect failed: {err}"))?;
      tokio::spawn(async move {
         if let Err(err) = connection.await {
            tracing::warn!("pass_api_reads postgres connection closed: {err}");
         }
      });
      client
         .batch_execute(SCHEMA)
         .await
         .map_err(|err| format!("postgres schema init failed: {err}"))?;
      *guard = Some(client);
      Ok(())
   }

   /// Flush buffered read counts to PostgreSQL.
   pub async fn flush(&self) -> Result<(), String> {
      let batch = {
         let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
         if pending.minutes.is_empty() && pending.keys.is_empty() {
            return Ok(());
         }
         std::mem::take(&mut *pending)
      };

      if let Err(err) = self.write_batch(&batch).await {
         // Put deltas back so a transient DB restart never drops read counts.
         let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
         for (key, delta) in batch.minutes {
            let entry = pending.minutes.entry(key).or_default();
            entry.ok_reads += delta.ok_reads;
            entry.rate_limited += delta.rate_limited;
            entry.error_reads += delta.error_reads;
            entry.response_bytes += delta.response_bytes;
         }
         for (key, kdelta) in batch.keys {
            let entry = pending.keys.entry(key).or_insert(kdelta);
            if entry.first_seen_unix != kdelta.first_seen_unix
               || entry.delta.total() != kdelta.delta.total()
            {
               entry.delta.ok_reads += kdelta.delta.ok_reads;
               entry.delta.rate_limited += kdelta.delta.rate_limited;
               entry.delta.error_reads += kdelta.delta.error_reads;
               entry.delta.response_bytes += kdelta.delta.response_bytes;
               entry.first_seen_unix = entry.first_seen_unix.min(kdelta.first_seen_unix);
               entry.last_seen_unix = entry.last_seen_unix.max(kdelta.last_seen_unix);
            }
         }
         return Err(err);
      }
      Ok(())
   }

   async fn write_batch(&self, batch: &Pending) -> Result<(), String> {
      self.ensure_connected().await?;
      let mut guard = self.db.lock().await;
      let Some(client) = guard.as_mut() else {
         return Err("postgres client unavailable".to_owned());
      };
      let tx = client
         .transaction()
         .await
         .map_err(|err| format!("begin tx failed: {err}"))?;

      for (key, delta) in &batch.minutes {
         tx.execute(
            "INSERT INTO pass_api_read_minutes
               (minute_unix, account_id, transport, op, ok_reads, rate_limited, error_reads, response_bytes)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (minute_unix, account_id, transport, op) DO UPDATE SET
               ok_reads = pass_api_read_minutes.ok_reads + EXCLUDED.ok_reads,
               rate_limited = pass_api_read_minutes.rate_limited + EXCLUDED.rate_limited,
               error_reads = pass_api_read_minutes.error_reads + EXCLUDED.error_reads,
               response_bytes = pass_api_read_minutes.response_bytes + EXCLUDED.response_bytes",
            &[
               &key.minute_unix,
               &key.account_id,
               &key.transport,
               &key.op,
               &delta.ok_reads,
               &delta.rate_limited,
               &delta.error_reads,
               &delta.response_bytes,
            ],
         )
         .await
         .map_err(|err| format!("minute upsert failed: {err}"))?;
      }

      for ((account_id, key_label), kdelta) in &batch.keys {
         let total = kdelta.delta.total();
         tx.execute(
            "INSERT INTO pass_api_read_totals
               (account_id, key_label, total_reads, ok_reads, rate_limited, error_reads,
                response_bytes, first_seen_unix, last_seen_unix)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (account_id, key_label) DO UPDATE SET
               total_reads = pass_api_read_totals.total_reads + EXCLUDED.total_reads,
               ok_reads = pass_api_read_totals.ok_reads + EXCLUDED.ok_reads,
               rate_limited = pass_api_read_totals.rate_limited + EXCLUDED.rate_limited,
               error_reads = pass_api_read_totals.error_reads + EXCLUDED.error_reads,
               response_bytes = pass_api_read_totals.response_bytes + EXCLUDED.response_bytes,
               first_seen_unix = LEAST(pass_api_read_totals.first_seen_unix, EXCLUDED.first_seen_unix),
               last_seen_unix = GREATEST(pass_api_read_totals.last_seen_unix, EXCLUDED.last_seen_unix)",
            &[
               account_id,
               key_label,
               &total,
               &kdelta.delta.ok_reads,
               &kdelta.delta.rate_limited,
               &kdelta.delta.error_reads,
               &kdelta.delta.response_bytes,
               &kdelta.first_seen_unix,
               &kdelta.last_seen_unix,
            ],
         )
         .await
         .map_err(|err| format!("totals upsert failed: {err}"))?;
      }

      tx.commit()
         .await
         .map_err(|err| format!("commit failed: {err}"))?;
      Ok(())
   }

   async fn prune_old_minutes(&self) -> Result<(), String> {
      self.ensure_connected().await?;
      let cutoff = OffsetDateTime::now_utc().unix_timestamp() - MINUTE_RETENTION_SECS;
      let guard = self.db.lock().await;
      let Some(client) = guard.as_ref() else {
         return Ok(());
      };
      client
         .execute(
            "DELETE FROM pass_api_read_minutes WHERE minute_unix < $1",
            &[&cutoff],
         )
         .await
         .map_err(|err| format!("prune failed: {err}"))?;
      Ok(())
   }

   /// Build the complete `/admin/stats/api-reads` snapshot.
   pub async fn panel(&self, filter: &ReadsFilter) -> ReadsPanel {
      let now = OffsetDateTime::now_utc().unix_timestamp();
      let range = filter.normalized_range();
      let transport = filter.normalized_transport();
      let sort = filter.normalized_sort();
      let query_text = filter.query.trim().to_owned();

      // Flush latest in-memory deltas first so the dashboard is real-time.
      let _ = self.flush().await;

      match self.query_panel(filter, now).await {
         Ok(panel) => panel,
         Err(err) => {
            ReadsPanel {
               range:        range.to_owned(),
               transport:    transport.to_owned(),
               sort:         sort.to_owned(),
               query:        query_text,
               generated_at: now,
               summary:      ReadsSummary::default(),
               accounts:     Vec::new(),
               endpoints:    Vec::new(),
               transports:   Vec::new(),
               keys:         Vec::new(),
               timeline:     Vec::new(),
               db_error:     Some(err),
            }
         },
      }
   }

   async fn query_panel(&self, filter: &ReadsFilter, now: i64) -> Result<ReadsPanel, String> {
      self.ensure_connected().await?;
      let guard = self.db.lock().await;
      let Some(client) = guard.as_ref() else {
         return Err("PostgreSQL connection unavailable.".to_owned());
      };

      let range = filter.normalized_range();
      let transport = filter.normalized_transport();
      let sort = filter.normalized_sort();
      let query_raw = filter.query.trim();
      let query_lc = query_raw.to_ascii_lowercase();
      let window_secs = filter.window_secs();
      let since = now - window_secs;
      let live_since = now - 5 * 60;
      let step_secs = filter.timeline_step_secs();
      let transport_param: Option<&str> = (transport != "all").then_some(transport);

      // 1. All-time totals across every account & key.
      let mut all_time_by_account: HashMap<i64, (i64, i64, i64, Vec<String>)> = HashMap::new();
      let mut all_time_reads_total = 0i64;
      let mut all_time_bytes_total = 0i64;
      let mut raw_keys = Vec::new();
      for row in client
         .query(
            "SELECT t.account_id, COALESCE(a.username, ''), COALESCE(a.email, ''),
                    t.key_label, t.total_reads, t.ok_reads, t.rate_limited,
                    t.error_reads, t.response_bytes, t.last_seen_unix
             FROM pass_api_read_totals t
             LEFT JOIN pass_accounts a ON a.id = t.account_id
             ORDER BY t.total_reads DESC",
            &[],
         )
         .await
         .map_err(|err| format!("totals query failed: {err}"))?
      {
         let account_id: i64 = row.get(0);
         let username: String = row.get(1);
         let email: String = row.get(2);
         let key_label: String = row.get(3);
         let total_reads: i64 = row.get(4);
         let ok_reads: i64 = row.get(5);
         let rate_limited: i64 = row.get(6);
         let error_reads: i64 = row.get(7);
         let response_bytes: i64 = row.get(8);
         let last_seen_unix: i64 = row.get(9);
         all_time_reads_total += total_reads;
         all_time_bytes_total += response_bytes;
         let entry = all_time_by_account
            .entry(account_id)
            .or_insert_with(|| (0, 0, 0, Vec::new()));
         entry.0 += total_reads;
         entry.1 += response_bytes;
         entry.2 = entry.2.max(last_seen_unix);
         if !entry.3.contains(&key_label) {
            entry.3.push(key_label.clone());
         }
         raw_keys.push(KeyReadRow {
            account_id,
            username,
            email,
            key_label,
            total_reads,
            ok_reads,
            rate_limited,
            error_reads,
            response_bytes,
            last_seen_unix,
         });
      }

      // 2. Per-account window aggregates + transport split + live 5m reads.
      let acct_rows = client
         .query(
            "SELECT
               m.account_id,
               COALESCE(a.username, CONCAT('account-', m.account_id::text)) AS username,
               COALESCE(a.email, '') AS email,
               COALESCE(a.paid_until, 0) AS paid_until,
               COALESCE(a.boost_ends, '{}'::bigint[]) AS boost_ends,
               SUM(m.ok_reads)::bigint AS ok_reads,
               SUM(m.rate_limited)::bigint AS rate_limited,
               SUM(m.error_reads)::bigint AS error_reads,
               SUM(m.response_bytes)::bigint AS response_bytes,
               SUM(CASE WHEN m.transport = 'http' THEN m.ok_reads + m.rate_limited + m.error_reads ELSE 0 END)::bigint AS http_reads,
               SUM(CASE WHEN m.transport = 'ws' THEN m.ok_reads + m.rate_limited + m.error_reads ELSE 0 END)::bigint AS ws_reads,
               SUM(CASE WHEN m.transport = 'browser' THEN m.ok_reads + m.rate_limited + m.error_reads ELSE 0 END)::bigint AS browser_reads,
               SUM(CASE WHEN m.transport = 'rss' THEN m.ok_reads + m.rate_limited + m.error_reads ELSE 0 END)::bigint AS rss_reads,
               SUM(CASE WHEN m.transport = 'agent' THEN m.ok_reads + m.rate_limited + m.error_reads ELSE 0 END)::bigint AS agent_reads,
               SUM(CASE WHEN m.minute_unix >= $2 THEN m.ok_reads + m.rate_limited + m.error_reads ELSE 0 END)::bigint AS live_5m_reads,
               MAX(m.minute_unix)::bigint AS last_minute,
               COALESCE(o.paid_cents, 0)::bigint AS paid_cents,
               COALESCE(o.paid_orders, 0)::bigint AS paid_orders,
               COALESCE(k.keys_count, 0)::bigint AS keys_count,
               COALESCE(i.ips_count, 0)::bigint AS ips_count
             FROM pass_api_read_minutes m
             LEFT JOIN pass_accounts a ON a.id = m.account_id
             LEFT JOIN (
               SELECT account_id, SUM(cents)::bigint AS paid_cents, COUNT(*)::bigint AS paid_orders
               FROM pass_orders
               WHERE status = 'paid' AND account_id IS NOT NULL
               GROUP BY account_id
             ) o ON o.account_id = m.account_id
             LEFT JOIN (
               SELECT account_id, COUNT(*)::bigint AS keys_count
               FROM pass_keys
               GROUP BY account_id
             ) k ON k.account_id = m.account_id
             LEFT JOIN (
               SELECT account_id, COUNT(*)::bigint AS ips_count
               FROM pass_ips
               GROUP BY account_id
             ) i ON i.account_id = m.account_id
             WHERE m.minute_unix >= $1
               AND ($3::text IS NULL OR m.transport = $3)
             GROUP BY m.account_id, a.username, a.email, a.paid_until, a.boost_ends,
                      o.paid_cents, o.paid_orders, k.keys_count, i.ips_count",
            &[&since, &live_since, &transport_param],
         )
         .await
         .map_err(|err| format!("account aggregation query failed: {err}"))?;

      // 3. Top endpoints per account in the window.
      let mut ops_by_account: HashMap<i64, Vec<(String, i64)>> = HashMap::new();
      for row in client
         .query(
            "SELECT account_id, op,
                    SUM(ok_reads + rate_limited + error_reads)::bigint AS total_reads
             FROM pass_api_read_minutes
             WHERE minute_unix >= $1
               AND ($2::text IS NULL OR transport = $2)
             GROUP BY account_id, op
             ORDER BY account_id, total_reads DESC",
            &[&since, &transport_param],
         )
         .await
         .map_err(|err| format!("per-account ops query failed: {err}"))?
      {
         let account_id: i64 = row.get(0);
         let op: String = row.get(1);
         let reads: i64 = row.get(2);
         let list = ops_by_account.entry(account_id).or_default();
         if list.len() < 3 {
            list.push((op, reads));
         }
      }

      // 4. Global per-endpoint breakdown in the window.
      let ep_rows = client
         .query(
            "SELECT op,
                    SUM(ok_reads)::bigint AS ok_reads,
                    SUM(rate_limited)::bigint AS rate_limited,
                    SUM(error_reads)::bigint AS error_reads,
                    SUM(response_bytes)::bigint AS response_bytes,
                    COUNT(DISTINCT account_id)::bigint AS accounts
             FROM pass_api_read_minutes
             WHERE minute_unix >= $1
               AND ($2::text IS NULL OR transport = $2)
             GROUP BY op
             ORDER BY SUM(ok_reads + rate_limited + error_reads) DESC",
            &[&since, &transport_param],
         )
         .await
         .map_err(|err| format!("endpoint query failed: {err}"))?;

      // 5. Transport breakdown across the whole window (unfiltered by transport so
      // the operator always sees the HTTP vs WS vs RSS split).
      let tr_rows = client
         .query(
            "SELECT transport,
                    SUM(ok_reads)::bigint AS ok_reads,
                    SUM(rate_limited)::bigint AS rate_limited,
                    SUM(error_reads)::bigint AS error_reads,
                    SUM(response_bytes)::bigint AS response_bytes,
                    COUNT(DISTINCT account_id)::bigint AS accounts
             FROM pass_api_read_minutes
             WHERE minute_unix >= $1
             GROUP BY transport
             ORDER BY SUM(ok_reads + rate_limited + error_reads) DESC",
            &[&since],
         )
         .await
         .map_err(|err| format!("transport query failed: {err}"))?;

      // 6. Timeline buckets for visual trend bar chart.
      let tl_rows = client
         .query(
            "SELECT ((minute_unix / $2) * $2)::bigint AS bucket,
                    SUM(ok_reads + rate_limited + error_reads)::bigint AS total_reads,
                    SUM(rate_limited)::bigint AS rate_limited,
                    SUM(response_bytes)::bigint AS response_bytes
             FROM pass_api_read_minutes
             WHERE minute_unix >= $1
               AND ($3::text IS NULL OR transport = $3)
             GROUP BY bucket
             ORDER BY bucket ASC",
            &[&since, &step_secs, &transport_param],
         )
         .await
         .map_err(|err| format!("timeline query failed: {err}"))?;

      drop(guard);

      let unique_ips = self
         .activity
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .unique_ips_snapshot(now);

      let window_mins = (window_secs as f64 / 60.0).max(1.0);
      let mut accounts = Vec::with_capacity(acct_rows.len());
      let mut sum_ok = 0i64;
      let mut sum_429 = 0i64;
      let mut sum_err = 0i64;
      let mut sum_bytes = 0i64;
      let mut sum_paid_cents = 0i64;

      for row in acct_rows {
         let account_id: i64 = row.get(0);
         let username: String = row.get(1);
         let email: String = row.get(2);
         let paid_until: i64 = row.get(3);
         let boost_ends: Vec<i64> = row.get(4);
         let ok_reads: i64 = row.get(5);
         let rate_limited: i64 = row.get(6);
         let error_reads: i64 = row.get(7);
         let response_bytes: i64 = row.get(8);
         let http_reads: i64 = row.get(9);
         let ws_reads: i64 = row.get(10);
         let browser_reads: i64 = row.get(11);
         let rss_reads: i64 = row.get(12);
         let agent_reads: i64 = row.get(13);
         let live_5m_reads: i64 = row.get(14);
         let last_minute: i64 = row.get(15);
         let paid_cents: i64 = row.get(16);
         let paid_orders: i64 = row.get(17);
         let keys_count: i64 = row.get(18);
         let ips_count: i64 = row.get(19);

         let (all_time_reads, all_time_bytes, last_seen_tot, key_labels) = all_time_by_account
            .get(&account_id)
            .cloned()
            .unwrap_or_else(|| (0, 0, last_minute, Vec::new()));

         if !query_lc.is_empty() {
            let id_match = format!("#{account_id}").contains(&query_lc)
               || account_id.to_string() == query_lc;
            let user_match = username.to_ascii_lowercase().contains(&query_lc);
            let email_match = email.to_ascii_lowercase().contains(&query_lc);
            let key_match = key_labels
               .iter()
               .any(|label| label.to_ascii_lowercase().contains(&query_lc));
            if !id_match && !user_match && !email_match && !key_match {
               continue;
            }
         }

         let window_reads = ok_reads + rate_limited + error_reads;
         let active = paid_until > now;
         let boost_packs = boost_ends.iter().filter(|&&end| end > now).count();
         let reads_per_dollar = (paid_cents > 0)
            .then(|| window_reads as f64 / (paid_cents as f64 / 100.0));
         let last_seen_unix = last_seen_tot.max(last_minute);

         sum_ok += ok_reads;
         sum_429 += rate_limited;
         sum_err += error_reads;
         sum_bytes += response_bytes;
         sum_paid_cents += paid_cents;

         accounts.push(AccountReadRow {
            account_id,
            username,
            email,
            active,
            paid_until,
            boost_packs,
            paid_cents,
            paid_orders,
            window_reads,
            ok_reads,
            rate_limited,
            error_reads,
            response_bytes,
            reads_per_min: window_reads as f64 / window_mins,
            live_reads_per_min: live_5m_reads as f64 / 5.0,
            all_time_reads: all_time_reads.max(window_reads),
            all_time_bytes: all_time_bytes.max(response_bytes),
            reads_per_dollar,
            http_reads,
            ws_reads,
            browser_reads,
            rss_reads,
            agent_reads,
            top_ops: ops_by_account.remove(&account_id).unwrap_or_default(),
            key_labels,
            keys_count,
            ips_count,
            unique_ips_24h: unique_ips.get(&account_id).copied().unwrap_or(0),
            last_seen_unix,
         });
      }

      match sort {
         "bytes" => accounts.sort_by(|a, b| {
            b.response_bytes
               .cmp(&a.response_bytes)
               .then_with(|| b.window_reads.cmp(&a.window_reads))
         }),
         "reads_per_dollar" => accounts.sort_by(|a, b| {
            let av = a.reads_per_dollar.unwrap_or(-1.0);
            let bv = b.reads_per_dollar.unwrap_or(-1.0);
            bv.total_cmp(&av)
               .then_with(|| b.window_reads.cmp(&a.window_reads))
         }),
         "rate_limited" => accounts.sort_by(|a, b| {
            b.rate_limited
               .cmp(&a.rate_limited)
               .then_with(|| b.window_reads.cmp(&a.window_reads))
         }),
         "all_time" => accounts.sort_by(|a, b| {
            b.all_time_reads
               .cmp(&a.all_time_reads)
               .then_with(|| b.window_reads.cmp(&a.window_reads))
         }),
         _ => accounts.sort_by(|a, b| {
            b.window_reads
               .cmp(&a.window_reads)
               .then_with(|| b.response_bytes.cmp(&a.response_bytes))
         }),
      }
      accounts.truncate(ACCOUNT_ROW_LIMIT);

      let total_window_reads = sum_ok + sum_429 + sum_err;
      let endpoint_denom = total_window_reads.max(1) as f64;
      let endpoints: Vec<EndpointReadRow> = ep_rows
         .into_iter()
         .map(|row| {
            let ok: i64 = row.get(1);
            let rl: i64 = row.get(2);
            let err: i64 = row.get(3);
            let tot = ok + rl + err;
            EndpointReadRow {
               op:             row.get(0),
               total_reads:    tot,
               ok_reads:       ok,
               rate_limited:   rl,
               error_reads:    err,
               response_bytes: row.get(4),
               accounts:       row.get(5),
               share_pct:      (tot as f64 * 100.0) / endpoint_denom,
            }
         })
         .collect();

      let transport_total: i64 = tr_rows
         .iter()
         .map(|row| {
            let ok: i64 = row.get(1);
            let rl: i64 = row.get(2);
            let err: i64 = row.get(3);
            ok + rl + err
         })
         .sum();
      let transport_denom = transport_total.max(1) as f64;
      let transports: Vec<TransportReadRow> = tr_rows
         .into_iter()
         .map(|row| {
            let ok: i64 = row.get(1);
            let rl: i64 = row.get(2);
            let err: i64 = row.get(3);
            let tot = ok + rl + err;
            TransportReadRow {
               transport:      row.get(0),
               total_reads:    tot,
               ok_reads:       ok,
               rate_limited:   rl,
               response_bytes: row.get(4),
               accounts:       row.get(5),
               share_pct:      (tot as f64 * 100.0) / transport_denom,
            }
         })
         .collect();

      let timeline: Vec<TimelineBucket> = tl_rows
         .into_iter()
         .map(|row| {
            TimelineBucket {
               bucket_unix:    row.get(0),
               total_reads:    row.get(1),
               rate_limited:   row.get(2),
               response_bytes: row.get(3),
            }
         })
         .collect();

      let mut keys: Vec<KeyReadRow> = raw_keys
         .into_iter()
         .filter(|item| {
            query_lc.is_empty()
               || item.username.to_ascii_lowercase().contains(&query_lc)
               || item.email.to_ascii_lowercase().contains(&query_lc)
               || item.key_label.to_ascii_lowercase().contains(&query_lc)
               || item.account_id.to_string() == query_lc
         })
         .collect();
      keys.truncate(KEY_ROW_LIMIT);

      let summary = ReadsSummary {
         window_reads:         total_window_reads,
         ok_reads:             sum_ok,
         rate_limited:         sum_429,
         error_reads:          sum_err,
         response_bytes:       sum_bytes,
         active_accounts:      accounts.len(),
         reads_per_min:        total_window_reads as f64 / window_mins,
         avg_bytes_per_read:   if total_window_reads > 0 {
            sum_bytes / total_window_reads
         } else {
            0
         },
         all_time_reads:       all_time_reads_total,
         all_time_bytes:       all_time_bytes_total,
         active_paid_cents:    sum_paid_cents,
         window_reads_per_usd: (sum_paid_cents > 0)
            .then(|| total_window_reads as f64 / (sum_paid_cents as f64 / 100.0)),
      };

      Ok(ReadsPanel {
         range: range.to_owned(),
         transport: transport.to_owned(),
         sort: sort.to_owned(),
         query: query_raw.to_owned(),
         generated_at: now,
         summary,
         accounts,
         endpoints,
         transports,
         keys,
         timeline,
         db_error: None,
      })
   }
}

/// Format per-account API read telemetry as CSV for spreadsheet analysis.
#[must_use]
pub fn accounts_csv(panel: &ReadsPanel) -> String {
   let mut out = String::from(
      "account_id,username,email,active,paid_usd,paid_orders,window_reads,ok_reads,rate_limited,\
       error_reads,response_bytes,reads_per_min,live_5m_rpm,reads_per_usd,http_reads,ws_reads,\
       browser_reads,rss_reads,agent_reads,all_time_reads,all_time_bytes,keys_count,ips_count,\
       unique_ips_24h,top_ops,key_labels,last_seen_unix\n",
   );
   for row in &panel.accounts {
      let paid_usd = format!("{:.2}", row.paid_cents as f64 / 100.0);
      let rpd = row
         .reads_per_dollar
         .map_or_else(String::new, |val| format!("{val:.1}"));
      let ops = row
         .top_ops
         .iter()
         .map(|(op, count)| format!("{op}:{count}"))
         .collect::<Vec<_>>()
         .join(";");
      let labels = row.key_labels.join(";");
      let _ = writeln!(
         out,
         "{},{},{},{},{},{},{},{},{},{},{},{:.2},{:.2},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
         row.account_id,
         csv_cell(&row.username),
         csv_cell(&row.email),
         row.active,
         paid_usd,
         row.paid_orders,
         row.window_reads,
         row.ok_reads,
         row.rate_limited,
         row.error_reads,
         row.response_bytes,
         row.reads_per_min,
         row.live_reads_per_min,
         rpd,
         row.http_reads,
         row.ws_reads,
         row.browser_reads,
         row.rss_reads,
         row.agent_reads,
         row.all_time_reads,
         row.all_time_bytes,
         row.keys_count,
         row.ips_count,
         row.unique_ips_24h,
         csv_cell(&ops),
         csv_cell(&labels),
         row.last_seen_unix,
      );
   }
   out
}

fn csv_cell(value: &str) -> String {
   if value.contains([',', '"', '\n', '\r']) {
      format!("\"{}\"", value.replace('"', "\"\""))
   } else {
      value.to_owned()
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn record_aggregates_minutes_keys_and_unique_ips_in_memory() {
      let tracker = PassReadTracker::open();
      tracker.record(ReadSample {
         account_id:     7,
         key_label:      "tpk_deadbeef",
         transport:      "http",
         op:             "search",
         outcome:        ReadOutcome::Ok,
         response_bytes: 12_345,
         client_key:     Some("203.0.113.1"),
      });
      tracker.record(ReadSample {
         account_id:     7,
         key_label:      "tpk_deadbeef",
         transport:      "http",
         op:             "search",
         outcome:        ReadOutcome::RateLimited,
         response_bytes: 200,
         client_key:     Some("203.0.113.2"),
      });
      let pending = tracker.pending.lock().unwrap();
      assert_eq!(pending.minutes.len(), 1);
      let delta = pending.minutes.values().next().unwrap();
      assert_eq!(delta.ok_reads, 1);
      assert_eq!(delta.rate_limited, 1);
      assert_eq!(delta.response_bytes, 12_545);
      let kdelta = &pending.keys[&(7, "tpk_deadbeef".to_owned())];
      assert_eq!(kdelta.delta.total(), 2);
      drop(pending);

      let now = OffsetDateTime::now_utc().unix_timestamp();
      let ips = tracker.activity.lock().unwrap().unique_ips_snapshot(now);
      assert_eq!(ips.get(&7), Some(&2));
   }

   #[test]
   fn filter_defaults_and_csv_escaping() {
      let filter = ReadsFilter::default();
      assert_eq!(filter.normalized_range(), "24h");
      assert_eq!(filter.normalized_transport(), "all");
      assert_eq!(filter.normalized_sort(), "reads");
      assert_eq!(csv_cell("plain"), "plain");
      assert_eq!(csv_cell("a,b\"c"), "\"a,b\"\"c\"");
   }
}
