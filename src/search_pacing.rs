//! Runtime-configurable per-account `SearchTimeline` pacing, UTC daily caps,
//! and warm-up ramp.
//!
//! `[searchPacing]` in `config/teapot.toml` sets the starting values (disabled
//! by default so smaller pools are never throttled unexpectedly). An
//! administrator can turn pacing on/off and tune every limit live from
//! `/admin/stats/pacing` without a restart. Saved choices are kept in Postgres
//! and take precedence over the configuration file at every start until reset.

use std::{
   env,
   sync::{
      Arc,
      PoisonError,
      RwLock,
   },
   time::Duration,
};

use futures_core::future::BoxFuture;
use serde::{
   Deserialize,
   Serialize,
};
use serde_json::{
   Value,
   json,
};
use tokio::{
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::{
   api::auth::{
      SearchPacingLiveStats,
      SessionPool,
   },
   config::SearchPacingConfig as Settings,
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS search_pacing_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
";

/// How long startup waits for saved search-pacing settings before falling back
/// to the configuration file.
const START_PATIENCE: Duration = Duration::from_secs(5);

/// Maximum values accepted by the admin form and JSON API.
/// Up to 24 hours (86,400 s) per search so large account pools can pace down
/// to e.g. 1 search every 3 min (180 s), 5 min (300 s), or longer.
pub const INTERVAL_MAX: u64 = 86_400;
pub const DAILY_CAP_MAX: u32 = 100_000;
pub const WARMUP_DAYS_MAX: u32 = 90;
pub const WARMUP_MIN_PERCENT: u32 = 5;
pub const WARMUP_MAX_PERCENT: u32 = 100;

/// Format a per-account pacing interval in seconds for operator copy
/// (e.g. `180` -> `"3 min (180 s)"`, `15` -> `"15 s"`).
#[must_use]
pub fn format_interval(secs: u64) -> String {
   if secs < 60 {
      return format!("{secs} s");
   }
   if secs >= 3600 {
      let hours = secs / 3600;
      let rem_mins = (secs % 3600) / 60;
      let rem_secs = secs % 60;
      return match (rem_mins, rem_secs) {
         (0, 0) => format!("{hours} hr ({secs} s)"),
         (m, 0) => format!("{hours}h {m}m ({secs} s)"),
         (m, s) => format!("{hours}h {m}m {s}s ({secs} s)"),
      };
   }
   let mins = secs / 60;
   let rem = secs % 60;
   if rem == 0 {
      format!("{mins} min ({secs} s)")
   } else {
      format!("{mins}m {rem}s ({secs} s)")
   }
}

/// Format an integer count with comma separators (`6667` -> `"6,667"`).
#[must_use]
pub fn format_count(value: u64) -> String {
   let digits = value.to_string();
   let mut out = String::with_capacity(digits.len() + digits.len() / 3);
   let len = digits.len();
   for (idx, ch) in digits.chars().enumerate() {
      if idx > 0 && (len - idx) % 3 == 0 {
         out.push(',');
      }
      out.push(ch);
   }
   out
}

/// Format a searches/minute rate for operator cards.
#[must_use]
pub fn format_rate(per_min: f64) -> String {
   if !per_min.is_finite() || per_min <= 0.0 {
      return "0".to_owned();
   }
   if per_min >= 100.0 {
      return format_count(per_min.round() as u64);
   }
   if per_min >= 10.0 {
      return format!("{per_min:.1}");
   }
   format!("{per_min:.2}")
}

/// Estimated `SearchTimeline` throughput for a pool of `accounts` accounts
/// under a [`Settings`] configuration.
#[derive(Clone, Debug, Serialize)]
pub struct ThroughputEstimate {
   pub accounts:                 usize,
   /// Upstream 15-minute quota ceiling per account (`50`, `187`, or `237`).
   pub mode_calls_per_15m:       u32,
   /// Searches/min across `accounts` with pacing off (upstream quota only).
   pub unpaced_per_min:          f64,
   /// Mature searches/min at the exact minimum interval (`1.0x`, no jitter),
   /// capped by X's request-mode 15-minute quota.
   pub mature_max_per_min:       f64,
   /// Expected mature searches/min with uniform `[1.0x, 1.4x]` jitter (`1.2x`
   /// average interval), capped by X's request-mode 15-minute quota.
   pub mature_avg_per_min:       f64,
   /// Sustained 24-hour average searches/min when `daily_cap > 0` is also
   /// enforced (equals `mature_avg_per_min` when `daily_cap == 0`).
   pub mature_sustained_per_min: f64,
   /// Expected mature searches per hour (at jittered avg, capped by daily cap).
   pub mature_per_hour:          f64,
   /// Expected mature searches per UTC day (at jittered avg, capped by daily cap).
   pub mature_per_day:           f64,
   /// Day-0 warm-up ceiling searches/min (`1.0x` min interval).
   pub day0_max_per_min:         f64,
   /// Day-0 warm-up expected average searches/min (`1.2x` jittered avg).
   pub day0_avg_per_min:         f64,
   /// Active searches/min right now (`unpaced_per_min` when disabled;
   /// `mature_max_per_min` when enabled).
   pub active_max_per_min:       f64,
   /// Active expected average searches/min (`unpaced_per_min` when disabled;
   /// `mature_sustained_per_min` when enabled).
   pub active_avg_per_min:       f64,
   /// Human-readable description of whichever limit binds throughput.
   pub bottleneck:               String,
}

const fn mode_calls_per_15m(mode: crate::types::SearchRequestMode) -> u32 {
   match mode {
      crate::types::SearchRequestMode::Get => 50,
      crate::types::SearchRequestMode::Post => 50,
      crate::types::SearchRequestMode::Both => 100,
   }
}

/// Compute searches/minute, searches/hour, and searches/day for `accounts`
/// search accounts under `settings`. Always computes the paced rates from the
/// configured numeric limits even when `settings.enabled == false` so the admin
/// panel can preview throughput before switching pacing on.
#[must_use]
pub fn estimate_throughput(settings: &Settings, accounts: usize) -> ThroughputEstimate {
   let mode = settings.effective_request_mode();
   let calls_15m = mode_calls_per_15m(mode);
   let mode_per_acct_min = f64::from(calls_15m) / 15.0;
   let acct_f = accounts as f64;
   let unpaced_per_min = acct_f * mode_per_acct_min;

   let rate_for = |frac: f64| -> (f64, f64, f64, Option<u32>) {
      let clamped = frac.clamp(0.05, 1.0);
      let (interval_max, interval_avg) = if settings.min_interval_secs > 0 {
         let eff_min = ((settings.min_interval_secs as f64 / clamped).ceil() as u64).max(1) as f64;
         (60.0 / eff_min, 60.0 / (eff_min * 1.2))
      } else {
         (f64::INFINITY, f64::INFINITY)
      };
      let eff_cap = if settings.daily_cap > 0 {
         Some(((f64::from(settings.daily_cap) * clamped).floor() as u32).max(1))
      } else {
         None
      };
      let max_min = mode_per_acct_min.min(interval_max);
      let avg_min = mode_per_acct_min.min(interval_avg);
      let sustained_min = match eff_cap {
         Some(cap) => avg_min.min(f64::from(cap) / 1440.0),
         None => avg_min,
      };
      (max_min, avg_min, sustained_min, eff_cap)
   };

   let (m_max, m_avg, m_sustained, m_cap) = rate_for(1.0);
   let day0_frac = if settings.warmup_days > 0 {
      settings.warmup_start_fraction.clamp(0.05, 1.0)
   } else {
      1.0
   };
   let (d0_max, d0_avg, _, _) = rate_for(day0_frac);

   let mature_max_per_min = acct_f * m_max;
   let mature_avg_per_min = acct_f * m_avg;
   let mature_sustained_per_min = acct_f * m_sustained;
   let mature_per_day = match m_cap {
      Some(cap) => (mature_avg_per_min * 1440.0).min(acct_f * f64::from(cap)),
      None => mature_avg_per_min * 1440.0,
   };
   let mature_per_hour = (mature_avg_per_min * 60.0).min(mature_per_day);
   let day0_max_per_min = acct_f * d0_max;
   let day0_avg_per_min = acct_f * d0_avg;

   let interval_binds = settings.min_interval_secs > 0
      && (60.0 / settings.min_interval_secs as f64) < mode_per_acct_min;
   let daily_binds = m_cap.is_some_and(|cap| (f64::from(cap) / 1440.0) < m_avg);
   let bottleneck = if daily_binds {
      format!("UTC daily cap ({}/acct/day sustained)", settings.daily_cap)
   } else if interval_binds {
      format!(
         "Min interval (1 search / {})",
         format_interval(settings.min_interval_secs)
      )
   } else {
      format!("X {} quota", mode.label())
   };

   let (active_max_per_min, active_avg_per_min) = if settings.enabled {
      (mature_max_per_min, mature_sustained_per_min)
   } else {
      (unpaced_per_min, unpaced_per_min)
   };

   ThroughputEstimate {
      accounts,
      mode_calls_per_15m: calls_15m,
      unpaced_per_min,
      mature_max_per_min,
      mature_avg_per_min,
      mature_sustained_per_min,
      mature_per_hour,
      mature_per_day,
      day0_max_per_min,
      day0_avg_per_min,
      active_max_per_min,
      active_avg_per_min,
      bottleneck,
   }
}

/// Visual state for the `/admin/stats/pacing` status card and badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Tone {
   Ok,
   Warn,
   Idle,
}

impl Tone {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Ok => "ok",
         Self::Warn => "warn",
         Self::Idle => "idle",
      }
   }
}

/// Where the saved search-pacing settings live across restarts.
pub trait Store: Send + Sync + 'static {
   fn load(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>>;
   fn save<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>>;
   fn clear(&self) -> BoxFuture<'_, Result<bool, String>>;
}

fn db_error(err: tokio_postgres::Error) -> String {
   match err.as_db_error() {
      Some(db) => format!("postgres: {}", db.message()),
      None => "postgres: connection failed".to_owned(),
   }
}

/// Postgres-backed persistence for search-pacing settings.
pub struct PgStore {
   db: Mutex<Option<Client>>,
}

impl PgStore {
   #[must_use]
   pub fn new() -> Self {
      Self {
         db: Mutex::new(None),
      }
   }

   async fn connect() -> Result<Client, tokio_postgres::Error> {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
      tokio::spawn(async move {
         if connection.await.is_err() {
            tracing::warn!("postgres search-pacing settings connection closed");
         }
      });
      client.batch_execute(SCHEMA).await?;
      Ok(client)
   }

   async fn with<T>(
      &self,
      work: impl AsyncFnOnce(&Client) -> Result<T, tokio_postgres::Error>,
   ) -> Result<T, String> {
      let mut db = self.db.lock().await;
      if db.as_ref().is_none_or(Client::is_closed) {
         *db = Some(Self::connect().await.map_err(db_error)?);
      }
      let Some(client) = db.as_ref() else {
         return Err("postgres: no connection".to_owned());
      };
      work(client).await.map_err(db_error)
   }
}

impl Default for PgStore {
   fn default() -> Self {
      Self::new()
   }
}

impl Store for PgStore {
   fn load(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.query_opt(
                  "SELECT body, updated_at FROM search_pacing_settings WHERE id = 1",
                  &[],
               )
               .await?
               .map(|row| Ok((row.try_get::<_, Value>(0)?, row.try_get::<_, i64>(1)?)))
               .transpose()
            })
            .await
      })
   }

   fn save<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO search_pacing_settings (id, body, updated_at) VALUES (1, $1, $2)
                   ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body, updated_at = \
                   EXCLUDED.updated_at",
                  &[body, &now],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn clear(&self) -> BoxFuture<'_, Result<bool, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute("DELETE FROM search_pacing_settings WHERE id = 1", &[])
                  .await
                  .map(|rows| rows > 0)
            })
            .await
      })
   }
}

/// JSON payload submitted by the `/admin/stats/pacing` form.
#[derive(Clone, Debug, Deserialize)]
pub struct SettingsInput {
   pub enabled:              bool,
   #[serde(default)]
   pub use_post:             bool,
   #[serde(default)]
   pub request_mode:         Option<String>,
   pub min_interval_secs:    f64,
   pub daily_cap:            f64,
   pub warmup_days:          f64,
   pub warmup_start_percent: f64,
}

fn whole(value: f64, min: u64, max: u64, label: &str) -> Result<u64, String> {
   if !value.is_finite() || value.fract() != 0.0 || value < min as f64 || value > max as f64 {
      return Err(format!(
         "{label} must be a whole number between {min} and {max}."
      ));
   }
   Ok(value as u64)
}

impl SettingsInput {
   /// Validate the admin form payload into a [`Settings`] struct.
   pub fn validate(self) -> Result<Settings, String> {
      let min_interval_secs = whole(
         self.min_interval_secs,
         0,
         INTERVAL_MAX,
         "Minimum interval (sec)",
      )?;
      let daily_cap = u32::try_from(whole(
         self.daily_cap,
         0,
         u64::from(DAILY_CAP_MAX),
         "Daily cap",
      )?)
      .map_err(|_| "Daily cap is out of range.".to_owned())?;
      let warmup_days = u32::try_from(whole(
         self.warmup_days,
         0,
         u64::from(WARMUP_DAYS_MAX),
         "Warm-up days",
      )?)
      .map_err(|_| "Warm-up days is out of range.".to_owned())?;
      let start_pct = whole(
         self.warmup_start_percent,
         u64::from(WARMUP_MIN_PERCENT),
         u64::from(WARMUP_MAX_PERCENT),
         "Day-0 warm-up share (%)",
      )?;
      let mode = match self.request_mode.as_deref() {
         Some(raw) => {
            crate::types::SearchRequestMode::parse(raw)
               .ok_or_else(|| "Request method must be \"get\", \"post\", or \"both\".".to_owned())?
         },
         None if self.use_post => crate::types::SearchRequestMode::Post,
         None => crate::types::SearchRequestMode::Get,
      };
      Ok(Settings {
         enabled: self.enabled,
         use_post: matches!(mode, crate::types::SearchRequestMode::Post),
         request_mode: Some(mode),
         min_interval_secs,
         daily_cap,
         warmup_days,
         warmup_start_fraction: start_pct as f64 / 100.0,
      })
   }
}

/// Snapshot rendered by `/admin/stats/pacing` and `/admin/stats/pacing/data`.
#[derive(Clone, Debug, Serialize)]
pub struct Panel {
   pub tone:        Tone,
   pub state:       String,
   pub headline:    String,
   pub settings:    Settings,
   pub file:        Settings,
   pub saved_at:    Option<i64>,
   pub store_error: Option<String>,
   pub stats:       SearchPacingLiveStats,
   pub throughput:  ThroughputEstimate,
}

struct Live {
   settings:    Settings,
   saved_at:    Option<i64>,
   store_error: Option<String>,
}

struct Inner {
   file:     Settings,
   sessions: SessionPool,
   store:    Arc<dyn Store>,
   live:     RwLock<Live>,
   changing: Mutex<()>,
}

/// Live search-pacing handle shared across routes and synced with
/// [`SessionPool`].
#[derive(Clone)]
pub struct SearchPacing {
   inner: Arc<Inner>,
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

fn describe(settings: &Settings, stats: SearchPacingLiveStats) -> (Tone, String, String) {
   let method = settings.effective_request_mode().label();
   if !settings.enabled {
      return (
         Tone::Idle,
         "Disabled".to_owned(),
         format!(
            "Search requests use {method}. Pacing and daily caps are off (accounts still keep \
             concurrency=1 and strict round-robin rotation)."
         ),
      );
   }
   if !settings.active() {
      return (
         Tone::Idle,
         "On (no limits set)".to_owned(),
         format!(
            "Search requests use {method}. Pacing is switched on, but both the minimum interval \
             and daily cap are 0, so no account is held back."
         ),
      );
   }
   let mut parts = Vec::new();
   if settings.min_interval_secs > 0 {
      parts.push(format!(
         "≥{} interval (1.0x–1.4x jitter)",
         format_interval(settings.min_interval_secs)
      ));
   }
   if settings.daily_cap > 0 {
      parts.push(format!("{} calls/account/UTC day", settings.daily_cap));
   } else {
      parts.push("no daily cap".to_owned());
   }
   if settings.warmup_days > 0 {
      let pct = (settings.warmup_start_fraction * 100.0).round() as u32;
      parts.push(format!(
         "{}-day warm-up from {}%",
         settings.warmup_days, pct
      ));
   }
   let summary = parts.join(", ");
   if stats.ready_accounts > 0 && stats.daily_capped >= stats.ready_accounts {
      return (
         Tone::Warn,
         "All accounts capped".to_owned(),
         format!(
            "Search requests use {method}. All {} ready search accounts have reached today's UTC \
             cap ({summary}). Raise or zero the daily cap to resume search immediately.",
            stats.ready_accounts
         ),
      );
   }
   (
      Tone::Ok,
      "Active".to_owned(),
      format!(
         "Search requests use {method}. Enforcing {summary} across {} ready search accounts.",
         stats.ready_accounts
      ),
   )
}

impl SearchPacing {
   /// Open the live search-pacing controller: installs `file` on `sessions`,
   /// then lays any saved Postgres override over it.
   pub async fn open(file: Settings, sessions: SessionPool) -> Self {
      let pacing = Self::assemble(file, sessions, Arc::new(PgStore::new()));
      if timeout(START_PATIENCE, pacing.restore()).await.is_err() {
         pacing.note_store_error("the database did not answer in time".to_owned());
      }
      pacing
   }

   fn assemble(file: Settings, sessions: SessionPool, store: Arc<dyn Store>) -> Self {
      sessions.set_search_pacing(file);
      Self {
         inner: Arc::new(Inner {
            file,
            sessions,
            store,
            live: RwLock::new(Live {
               settings:    file,
               saved_at:    None,
               store_error: None,
            }),
            changing: Mutex::new(()),
         }),
      }
   }

   fn note_store_error(&self, error: String) {
      tracing::warn!(
         "the saved search-pacing settings were not read ({error}); running on the configuration \
          file's"
      );
      self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error = Some(error);
   }

   /// Reload saved settings from Postgres and sync `SessionPool`.
   pub async fn restore(&self) {
      let _changing = self.inner.changing.lock().await;
      let stored = match self.inner.store.load().await {
         Ok(stored) => stored,
         Err(err) => return self.note_store_error(err),
      };
      let Some((body, saved_at)) = stored else {
         self.inner.sessions.set_search_pacing(self.inner.file);
         let mut live = self
            .inner
            .live
            .write()
            .unwrap_or_else(PoisonError::into_inner);
         live.settings = self.inner.file;
         live.saved_at = None;
         live.store_error = None;
         return;
      };
      match serde_json::from_value::<Settings>(body) {
         Ok(parsed) => {
            tracing::info!(
               enabled = parsed.enabled,
               min_interval_secs = parsed.min_interval_secs,
               daily_cap = parsed.daily_cap,
               warmup_days = parsed.warmup_days,
               "search pacing settings saved in Postgres are in force over the configuration file"
            );
            self.inner.sessions.set_search_pacing(parsed);
            let mut live = self
               .inner
               .live
               .write()
               .unwrap_or_else(PoisonError::into_inner);
            live.settings = parsed;
            live.saved_at = Some(saved_at);
            live.store_error = None;
         },
         Err(_) => {
            self.note_store_error("the saved search-pacing settings cannot be read".to_owned());
         },
      }
   }

   /// Whether startup failed to read Postgres and a retry is worth attempting.
   #[must_use]
   pub fn unread(&self) -> bool {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error
         .is_some()
   }

   /// Active settings currently enforced by `SessionPool`.
   #[must_use]
   pub fn settings(&self) -> Settings {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .settings
   }

   /// Snapshot of live settings and account counters for `/admin/stats/pacing`.
   #[must_use]
   pub fn panel(&self, now: i64) -> Panel {
      let live = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let settings = live.settings;
      let saved_at = live.saved_at;
      let store_error = live.store_error.clone();
      drop(live);
      let stats = self.inner.sessions.search_pacing_stats(now);
      let throughput = estimate_throughput(&settings, stats.ready_accounts);
      let (tone, state, headline) = describe(&settings, stats);
      Panel {
         tone,
         state,
         headline,
         settings,
         file: self.inner.file,
         saved_at,
         store_error,
         stats,
         throughput,
      }
   }

   /// Persist new settings to Postgres and apply them live to `SessionPool`.
   pub async fn save(&self, settings: Settings) -> Result<(), String> {
      let _changing = self.inner.changing.lock().await;
      let now = now_unix();
      let body = json!(settings);
      self.inner.store.save(&body, now).await.map_err(|err| {
         format!("Could not save search pacing settings ({err}). Nothing was changed.")
      })?;
      self.inner.sessions.set_search_pacing(settings);
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.settings = settings;
      live.saved_at = Some(now);
      live.store_error = None;
      tracing::info!(
         enabled = settings.enabled,
         min_interval_secs = settings.min_interval_secs,
         daily_cap = settings.daily_cap,
         warmup_days = settings.warmup_days,
         "search pacing settings updated live"
      );
      Ok(())
   }

   /// Forget the Postgres override and revert to `[searchPacing]` from the
   /// configuration file.
   pub async fn use_file(&self) -> Result<bool, String> {
      let _changing = self.inner.changing.lock().await;
      let existed = self
         .inner
         .store
         .clear()
         .await
         .map_err(|err| format!("Could not clear saved search pacing settings ({err})."))?;
      self.inner.sessions.set_search_pacing(self.inner.file);
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.settings = self.inner.file;
      live.saved_at = None;
      live.store_error = None;
      tracing::info!("search pacing reset to configuration file");
      Ok(existed)
   }
}

#[cfg(test)]
pub(crate) mod tests {
   use std::sync::Mutex as StdMutex;

   use super::*;

   #[derive(Default)]
   pub(crate) struct MemStore {
      row:  StdMutex<Option<(Value, i64)>>,
      fail: StdMutex<bool>,
   }

   impl MemStore {
      pub(crate) fn holding(body: Value, at: i64) -> Self {
         Self {
            row:  StdMutex::new(Some((body, at))),
            fail: StdMutex::new(false),
         }
      }

      pub(crate) fn fail(&self, yes: bool) {
         *self.fail.lock().unwrap() = yes;
      }

      pub(crate) fn row(&self) -> Option<(Value, i64)> {
         self.row.lock().unwrap().clone()
      }
   }

   impl Store for MemStore {
      fn load(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>> {
         let failing = *self.fail.lock().unwrap();
         let value = self.row.lock().unwrap().clone();
         Box::pin(async move {
            if failing {
               Err("postgres: connection failed".to_owned())
            } else {
               Ok(value)
            }
         })
      }

      fn save<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>> {
         let failing = *self.fail.lock().unwrap();
         let body = body.clone();
         Box::pin(async move {
            if failing {
               return Err("postgres: connection failed".to_owned());
            }
            *self.row.lock().unwrap() = Some((body, now));
            Ok(())
         })
      }

      fn clear(&self) -> BoxFuture<'_, Result<bool, String>> {
         let failing = *self.fail.lock().unwrap();
         Box::pin(async move {
            if failing {
               return Err("postgres: connection failed".to_owned());
            }
            Ok(self.row.lock().unwrap().take().is_some())
         })
      }
   }

   pub(crate) fn file() -> Settings {
      Settings::default()
   }

   pub(crate) fn rig(store: MemStore) -> (SearchPacing, Arc<MemStore>, SessionPool) {
      let store = Arc::new(store);
      let pool = SessionPool::empty_for_pacing_tests();
      let pacing =
         SearchPacing::assemble(file(), pool.clone(), Arc::clone(&store) as Arc<dyn Store>);
      (pacing, store, pool)
   }

   #[tokio::test]
   async fn saves_switches_and_resets_live_and_syncs_session_pool() {
      let (pacing, store, pool) = rig(MemStore::default());
      assert!(!pacing.settings().enabled);
      assert!(!pool.search_pacing().enabled);
      assert!(pacing.panel(1_800_000_000).saved_at.is_none());

      let enabled = Settings {
         enabled:               true,
         use_post:              false,
         request_mode:          Some(crate::types::SearchRequestMode::Both),
         min_interval_secs:     20,
         daily_cap:             300,
         warmup_days:           5,
         warmup_start_fraction: 0.25,
      };
      pacing.save(enabled).await.unwrap();
      assert_eq!(pacing.settings(), enabled);
      assert_eq!(pool.search_pacing(), enabled);
      assert!(pacing.panel(1_800_000_000).saved_at.is_some());

      // Restart restores from Postgres and syncs SessionPool immediately.
      let pool2 = SessionPool::empty_for_pacing_tests();
      let restarted = SearchPacing::assemble(file(), pool2.clone(), store.clone());
      restarted.restore().await;
      assert_eq!(restarted.settings(), enabled);
      assert_eq!(pool2.search_pacing(), enabled);

      assert!(restarted.use_file().await.unwrap());
      assert_eq!(restarted.settings(), file());
      assert_eq!(pool2.search_pacing(), file());
      assert!(restarted.panel(1_800_000_000).saved_at.is_none());
   }

   #[test]
   fn validates_form_bounds() {
      let valid = SettingsInput {
         enabled:              true,
         use_post:             false,
         request_mode:         Some("both".to_owned()),
         min_interval_secs:    15.0,
         daily_cap:            0.0,
         warmup_days:          7.0,
         warmup_start_percent: 15.0,
      }
      .validate()
      .unwrap();
      assert!(valid.enabled);
      assert_eq!(
         valid.effective_request_mode(),
         crate::types::SearchRequestMode::Both
      );
      assert_eq!(valid.min_interval_secs, 15);
      assert_eq!(valid.daily_cap, 0);
      assert_eq!(valid.warmup_days, 7);
      assert!((valid.warmup_start_fraction - 0.15).abs() < 1.0e-9);

      assert!(
         SettingsInput {
            enabled:              true,
            use_post:             false,
            request_mode:         None,
            min_interval_secs:    -1.0,
            daily_cap:            0.0,
            warmup_days:          7.0,
            warmup_start_percent: 15.0,
         }
         .validate()
         .is_err()
      );
      assert!(
         SettingsInput {
            enabled:              true,
            use_post:             false,
            request_mode:         Some("put".to_owned()),
            min_interval_secs:    15.0,
            daily_cap:            0.0,
            warmup_days:          7.0,
            warmup_start_percent: 15.0,
         }
         .validate()
         .is_err()
      );
      assert!(
         SettingsInput {
            enabled:              true,
            use_post:             false,
            request_mode:         None,
            min_interval_secs:    15.0,
            daily_cap:            0.0,
            warmup_days:          7.0,
            warmup_start_percent: 4.0,
         }
         .validate()
         .is_err()
      );

      // Multi-minute intervals (e.g. 3 min = 180 s, 5 min = 300 s, up to 24h).
      let five_min = SettingsInput {
         enabled:              true,
         use_post:             false,
         request_mode:         Some("get".to_owned()),
         min_interval_secs:    300.0,
         daily_cap:            0.0,
         warmup_days:          0.0,
         warmup_start_percent: 15.0,
      }
      .validate()
      .unwrap();
      assert_eq!(five_min.min_interval_secs, 300);
      assert!(
         SettingsInput {
            enabled:              true,
            use_post:             false,
            request_mode:         None,
            min_interval_secs:    (INTERVAL_MAX + 1) as f64,
            daily_cap:            0.0,
            warmup_days:          0.0,
            warmup_start_percent: 15.0,
         }
         .validate()
         .is_err()
      );
   }

   #[test]
   fn estimates_throughput_for_3m_5m_daily_cap_warmup_and_disabled() {
      // 20,000 accounts @ 1 search / 3 minutes (180 s), mature:
      // 20,000 / 3 = 6,666.67 max/min; with 1.2x jitter avg = 5,555.56/min.
      let three_min = Settings {
         enabled:               true,
         use_post:              false,
         request_mode:          Some(crate::types::SearchRequestMode::Get),
         min_interval_secs:     180,
         daily_cap:             0,
         warmup_days:           0,
         warmup_start_fraction: 0.15,
      };
      let est = estimate_throughput(&three_min, 20_000);
      assert!((est.mature_max_per_min - (20_000.0 / 3.0)).abs() < 1.0e-6);
      assert!((est.mature_avg_per_min - (20_000.0 / 3.6)).abs() < 1.0e-6);
      assert!((est.active_max_per_min - est.mature_max_per_min).abs() < 1.0e-6);
      assert!(est.bottleneck.contains("3 min (180 s)"));

      // 20,000 accounts @ 1 search / 5 minutes (300 s), with 7-day 15% warm-up:
      // Mature = 4,000/min max, 3,333.33/min avg; day-0 = ceil(300/0.15) = 2000s -> 600/min max.
      let five_min_warmup = Settings {
         min_interval_secs: 300,
         warmup_days: 7,
         ..three_min
      };
      let est5 = estimate_throughput(&five_min_warmup, 20_000);
      assert!((est5.mature_max_per_min - 4_000.0).abs() < 1.0e-6);
      assert!((est5.mature_avg_per_min - (20_000.0 / 6.0)).abs() < 1.0e-6);
      assert!((est5.day0_max_per_min - 600.0).abs() < 1.0e-6);
      assert!((est5.day0_avg_per_min - 500.0).abs() < 1.0e-6);

      // Daily cap binding sustained rate: 100/day across 20,000 accounts = 2,000,000/day = 1388.89/min.
      let capped = Settings {
         daily_cap: 100,
         ..three_min
      };
      let est_cap = estimate_throughput(&capped, 20_000);
      assert!((est_cap.mature_sustained_per_min - (2_000_000.0 / 1440.0)).abs() < 1.0e-6);
      assert!((est_cap.mature_per_day - 2_000_000.0).abs() < 1.0e-6);
      assert!(est_cap.bottleneck.contains("UTC daily cap"));

      // Disabled: active rate is X's unpaced quota while preview still reflects interval.
      let disabled = Settings {
         enabled: false,
         ..three_min
      };
      let est_off = estimate_throughput(&disabled, 20_000);
      assert!((est_off.active_max_per_min - (20_000.0 * 50.0 / 15.0)).abs() < 1.0e-6);
      assert!((est_off.mature_max_per_min - (20_000.0 / 3.0)).abs() < 1.0e-6);

      assert_eq!(format_interval(15), "15 s");
      assert_eq!(format_interval(180), "3 min (180 s)");
      assert_eq!(format_interval(300), "5 min (300 s)");
      assert_eq!(format_interval(90), "1m 30s (90 s)");
      assert_eq!(format_interval(3600), "1 hr (3600 s)");
      assert_eq!(format_rate(6666.67), "6,667");
      assert_eq!(format_rate(33.33), "33.3");
      assert_eq!(format_rate(3.333), "3.33");
   }
}
