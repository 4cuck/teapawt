//! Runtime-configurable per-account view-clean pacing, UTC daily caps, and
//! warm-up ramp.
//!
//! Mirrors [`crate::search_pacing`] for non-suspended clean view accounts
//! (`view-clean` and `view-pass`) on endpoints closed to suspended accounts
//! (timelines, `TweetDetail`, follows, etc.). Saved choices are kept in
//! Postgres (`view_pacing_settings`) and take precedence over `[viewPacing]`
//! in `config/teapot.toml` until reset.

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
      SessionPool,
      ViewPacingLiveStats,
   },
   config::ViewPacingConfig as Settings,
   search_pacing::{
      DAILY_CAP_MAX,
      INTERVAL_MAX,
      Tone,
      WARMUP_DAYS_MAX,
      WARMUP_MAX_PERCENT,
      WARMUP_MIN_PERCENT,
      format_interval,
   },
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS view_pacing_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
";

const START_PATIENCE: Duration = Duration::from_secs(5);
/// Reference upstream quota per clean view account (`500` calls / 15 min on V2
/// timelines / `TweetDetail`).
const VIEW_CLEAN_CALLS_PER_15M: u32 = 500;

/// Estimated view-clean throughput for `accounts` clean view accounts under
/// `settings`.
#[derive(Clone, Debug, Serialize)]
pub struct ViewThroughputEstimate {
   pub accounts:                 usize,
   pub calls_per_15m:            u32,
   pub unpaced_per_min:          f64,
   pub mature_max_per_min:       f64,
   pub mature_avg_per_min:       f64,
   pub mature_sustained_per_min: f64,
   pub mature_per_hour:          f64,
   pub mature_per_day:           f64,
   pub day0_max_per_min:         f64,
   pub day0_avg_per_min:         f64,
   pub active_max_per_min:       f64,
   pub active_avg_per_min:       f64,
   pub bottleneck:               String,
}

#[must_use]
pub fn estimate_throughput(settings: &Settings, accounts: usize) -> ViewThroughputEstimate {
   let calls_15m = VIEW_CLEAN_CALLS_PER_15M;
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
         "Min interval (1 call / {})",
         format_interval(settings.min_interval_secs)
      )
   } else {
      "X view-clean quota (500/15m)".to_owned()
   };

   let (active_max_per_min, active_avg_per_min) = if settings.enabled {
      (mature_max_per_min, mature_sustained_per_min)
   } else {
      (unpaced_per_min, unpaced_per_min)
   };

   ViewThroughputEstimate {
      accounts,
      calls_per_15m: calls_15m,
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
            tracing::warn!("postgres view-pacing settings connection closed");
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
                  "SELECT body, updated_at FROM view_pacing_settings WHERE id = 1",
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
                  "INSERT INTO view_pacing_settings (id, body, updated_at) VALUES (1, $1, $2)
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
               db.execute("DELETE FROM view_pacing_settings WHERE id = 1", &[])
                  .await
                  .map(|rows| rows > 0)
            })
            .await
      })
   }
}

#[derive(Clone, Debug, Deserialize)]
pub struct ViewSettingsInput {
   pub enabled:              bool,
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

impl ViewSettingsInput {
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
      Ok(Settings {
         enabled: self.enabled,
         min_interval_secs,
         daily_cap,
         warmup_days,
         warmup_start_fraction: start_pct as f64 / 100.0,
      })
   }
}

#[derive(Clone, Debug, Serialize)]
pub struct ViewPanel {
   pub tone:        Tone,
   pub state:       String,
   pub headline:    String,
   pub settings:    Settings,
   pub file:        Settings,
   pub saved_at:    Option<i64>,
   pub store_error: Option<String>,
   pub stats:       ViewPacingLiveStats,
   pub throughput:  ViewThroughputEstimate,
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

#[derive(Clone)]
pub struct ViewPacing {
   inner: Arc<Inner>,
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

fn describe(settings: &Settings, stats: ViewPacingLiveStats) -> (Tone, String, String) {
   if !settings.enabled {
      return (
         Tone::Idle,
         "Disabled".to_owned(),
         format!(
            "View-clean pacing and daily caps are off across {} clean accounts ({} public · {} \
             view-pass).",
            stats.ready_accounts, stats.public_clean, stats.view_pass
         ),
      );
   }
   if !settings.active() {
      return (
         Tone::Idle,
         "On (no limits set)".to_owned(),
         "View-clean pacing is switched on, but both the minimum interval and daily cap are 0, so \
          no clean account is held back."
            .to_owned(),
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
            "All {} ready view-clean accounts have reached today's UTC cap ({summary}). Raise or \
             zero the daily cap to resume view-clean calls immediately.",
            stats.ready_accounts
         ),
      );
   }
   (
      Tone::Ok,
      "Active".to_owned(),
      format!(
         "Enforcing {summary} across {} ready clean view accounts ({} public · {} view-pass).",
         stats.ready_accounts, stats.public_clean, stats.view_pass
      ),
   )
}

impl ViewPacing {
   pub async fn open(file: Settings, sessions: SessionPool) -> Self {
      let pacing = Self::assemble(file, sessions, Arc::new(PgStore::new()));
      if timeout(START_PATIENCE, pacing.restore()).await.is_err() {
         pacing.note_store_error("the database did not answer in time".to_owned());
      }
      pacing
   }

   #[cfg(test)]
   pub(crate) fn for_tests(file: Settings, sessions: SessionPool) -> Self {
      struct NullStore;
      impl Store for NullStore {
         fn load(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>> {
            Box::pin(async { Ok(None) })
         }
         fn save<'a>(&'a self, _body: &'a Value, _now: i64) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
         }
         fn clear(&self) -> BoxFuture<'_, Result<bool, String>> {
            Box::pin(async { Ok(false) })
         }
      }
      Self::assemble(file, sessions, Arc::new(NullStore))
   }

   fn assemble(file: Settings, sessions: SessionPool, store: Arc<dyn Store>) -> Self {
      sessions.set_view_pacing(file);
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
         "the saved view-pacing settings were not read ({error}); running on the configuration \
          file's"
      );
      self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error = Some(error);
   }

   pub async fn restore(&self) {
      let _changing = self.inner.changing.lock().await;
      let stored = match self.inner.store.load().await {
         Ok(stored) => stored,
         Err(err) => return self.note_store_error(err),
      };
      let Some((body, saved_at)) = stored else {
         self.inner.sessions.set_view_pacing(self.inner.file);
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
               "view-clean pacing settings saved in Postgres are in force over the configuration \
                file"
            );
            self.inner.sessions.set_view_pacing(parsed);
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
            self.note_store_error("the saved view-pacing settings cannot be read".to_owned());
         },
      }
   }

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

   #[must_use]
   pub fn settings(&self) -> Settings {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .settings
   }

   #[must_use]
   pub fn panel(&self, now: i64) -> ViewPanel {
      let live = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let settings = live.settings;
      let saved_at = live.saved_at;
      let store_error = live.store_error.clone();
      drop(live);
      let stats = self.inner.sessions.view_pacing_stats(now);
      let throughput = estimate_throughput(&settings, stats.ready_accounts);
      let (tone, state, headline) = describe(&settings, stats);
      ViewPanel {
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

   pub async fn save(&self, settings: Settings) -> Result<(), String> {
      let _changing = self.inner.changing.lock().await;
      let now = now_unix();
      let body = json!(settings);
      self.inner.store.save(&body, now).await.map_err(|err| {
         format!("Could not save view-clean pacing settings ({err}). Nothing was changed.")
      })?;
      self.inner.sessions.set_view_pacing(settings);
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
         "view-clean pacing settings updated live"
      );
      Ok(())
   }

   pub async fn use_file(&self) -> Result<bool, String> {
      let _changing = self.inner.changing.lock().await;
      let existed = self
         .inner
         .store
         .clear()
         .await
         .map_err(|err| format!("Could not clear saved view-clean pacing settings ({err})."))?;
      self.inner.sessions.set_view_pacing(self.inner.file);
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.settings = self.inner.file;
      live.saved_at = None;
      live.store_error = None;
      tracing::info!("view-clean pacing reset to configuration file");
      Ok(existed)
   }
}
