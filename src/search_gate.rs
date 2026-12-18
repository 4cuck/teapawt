//! Runtime-configurable search gate settings.
//!
//! `[searchGate]` in the configuration file sets the starting mode. An
//! administrator can switch modes live from `/admin/stats` or `/search-pass`
//! without a restart. Saved choices are kept in Postgres and take precedence
//! over the configuration file at every start until reset.

use std::{
   collections::BTreeSet,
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
use serde_json::Value;
use tokio::{
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::config::SearchGateMode;

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS search_gate_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
";

/// How long startup waits for the saved search-gate setting before falling
/// back to the configuration file.
const START_PATIENCE: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Stored {
   mode:                      SearchGateMode,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   maintenance_public_search: Option<bool>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   maintenance_cache_only:    Option<bool>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   api_maintenance:           Option<bool>,
   #[serde(default)]
   maintenance_api_accounts:  BTreeSet<i64>,
}

impl Stored {
   fn from_mode(mode: SearchGateMode) -> Self {
      Self {
         mode,
         maintenance_public_search: None,
         maintenance_cache_only: None,
         api_maintenance: None,
         maintenance_api_accounts: BTreeSet::new(),
      }
   }
}

/// One policy snapshot for a search request. API exceptions are only matched
/// against the owner of the valid API key presented on that request.
#[derive(Clone, Copy)]
pub struct SearchAccess {
   pub mode:                      SearchGateMode,
   pub maintenance_public_search: bool,
   /// Saved degraded-search preference, independent of the access mode.
   /// Keep the original name for compatibility with existing settings.
   pub maintenance_cache_only:    bool,
   pub maintenance_api_allowed:   bool,
   pub api_maintenance:           bool,
}

/// Keep the quota and result lookup on the same policy even if the gate
/// changes while a request is in flight. Live searches can still hit cache.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SearchSource {
   Live,
   Degraded,
}

impl SearchAccess {
   pub const fn public_source(self) -> SearchSource {
      if self.degraded_for(false) {
         SearchSource::Degraded
      } else {
         SearchSource::Live
      }
   }

   /// Choose the result source only after access checks. A Turnstile
   /// clearance lets a visitor search; it is not a paid Search Pass.
   pub const fn degraded_for(self, has_pass: bool) -> bool {
      self.maintenance_cache_only
         && !has_pass
         && match self.mode {
            SearchGateMode::Off | SearchGateMode::Turnstile => true,
            SearchGateMode::BrowserMaintenance => self.maintenance_public_search,
            SearchGateMode::PassOnly | SearchGateMode::AdminOnly => false,
         }
   }
}

/// Where the saved search-gate setting is stored across restarts.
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

/// Postgres-backed persistence for the search gate mode.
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
            tracing::warn!("postgres search-gate settings connection closed");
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
                  "SELECT body, updated_at FROM search_gate_settings WHERE id = 1",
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
                  "INSERT INTO search_gate_settings (id, body, updated_at) VALUES (1, $1, $2)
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
               db.execute("DELETE FROM search_gate_settings WHERE id = 1", &[])
                  .await
                  .map(|rows| rows > 0)
            })
            .await
      })
   }
}

/// Snapshot of the search gate for the admin dashboard and JSON status.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SearchGateStatus {
   /// Effective mode currently enforced on requests.
   pub mode:                      SearchGateMode,
   /// Configured mode (may differ from `mode` only if `turnstile` is selected
   /// without Turnstile keys).
   pub configured_mode:           SearchGateMode,
   /// Starting mode from the configuration file.
   pub file_mode:                 SearchGateMode,
   /// Unix timestamp when the override was saved in Postgres, or `None` when
   /// running directly on the configuration file.
   pub saved_at:                  Option<i64>,
   /// Last database read failure, if startup could not load saved settings.
   pub store_error:               Option<String>,
   /// Whether `[turnstile]` has both keys configured.
   pub keys:                      bool,
   pub maintenance_public_search: bool,
   pub maintenance_cache_only:    bool,
   pub api_maintenance:           bool,
   pub maintenance_api_accounts:  BTreeSet<i64>,
}

impl SearchGateStatus {
   pub fn public_search_enabled(&self) -> bool {
      match self.mode {
         SearchGateMode::PassOnly | SearchGateMode::AdminOnly => false,
         SearchGateMode::Off | SearchGateMode::Turnstile => true,
         SearchGateMode::BrowserMaintenance => self.maintenance_public_search && self.keys,
      }
   }

   pub fn browser_maintenance_detail(&self) -> &'static str {
      if !self.keys {
         "Browser search is paused because the Turnstile keys are missing."
      } else if self.maintenance_public_search {
         "Browser search requires Turnstile: 10 minutes with a Search Pass, 5 minutes without."
      } else {
         "Public search is paused. Active Search Pass holders can search in the browser after \
          Turnstile, which lasts 10 minutes."
      }
   }
}

struct Live {
   settings:    Stored,
   saved_at:    Option<i64>,
   store_error: Option<String>,
}

struct Inner {
   file_mode:            SearchGateMode,
   file_public_search:   bool,
   file_cache_only:      bool,
   file_api_maintenance: bool,
   keys:                 bool,
   store:                Arc<dyn Store>,
   live:                 RwLock<Live>,
   changing:             Mutex<()>,
}

/// Live search-gate handle shared across routes.
#[derive(Clone)]
pub struct SearchGate {
   inner: Arc<Inner>,
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

fn effective(configured: SearchGateMode, keys: bool) -> SearchGateMode {
   // Preserve the legacy optional checkbox fallback. Browser maintenance
   // stays in force without keys and refuses search rather than opening it.
   if configured == SearchGateMode::Turnstile && !keys {
      SearchGateMode::Off
   } else {
      configured
   }
}

impl SearchGate {
   /// Open the live gate from the configuration file and its saved override.
   pub async fn open(
      file_mode: SearchGateMode,
      file_public_search: bool,
      file_cache_only: bool,
      file_api_maintenance: bool,
      keys: bool,
   ) -> Self {
      let gate = Self::assemble(
         file_mode,
         file_public_search,
         file_cache_only,
         file_api_maintenance,
         keys,
         Arc::new(PgStore::new()),
      );
      if timeout(START_PATIENCE, gate.restore()).await.is_err() {
         gate.note_store_error("the database did not answer in time".to_owned());
      }
      gate
   }

   fn assemble(
      file_mode: SearchGateMode,
      file_public_search: bool,
      file_cache_only: bool,
      file_api_maintenance: bool,
      keys: bool,
      store: Arc<dyn Store>,
   ) -> Self {
      Self {
         inner: Arc::new(Inner {
            file_mode,
            file_public_search,
            file_cache_only,
            file_api_maintenance,
            keys,
            store,
            live: RwLock::new(Live {
               settings:    Stored::from_mode(file_mode),
               saved_at:    None,
               store_error: None,
            }),
            changing: Mutex::new(()),
         }),
      }
   }

   fn note_store_error(&self, error: String) {
      tracing::warn!(
         "the saved search-gate settings were not read ({error}); running on the configuration \
          file's"
      );
      self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error = Some(error);
   }

   /// Reload the saved setting from Postgres.
   pub async fn restore(&self) {
      let _changing = self.inner.changing.lock().await;
      let stored = match self.inner.store.load().await {
         Ok(stored) => stored,
         Err(err) => return self.note_store_error(err),
      };
      let Some((body, saved_at)) = stored else {
         let mut live = self
            .inner
            .live
            .write()
            .unwrap_or_else(PoisonError::into_inner);
         live.settings = Stored::from_mode(self.inner.file_mode);
         live.saved_at = None;
         live.store_error = None;
         return;
      };
      match serde_json::from_value::<Stored>(body) {
         Ok(parsed) => {
            tracing::info!(
               mode = parsed.mode.as_str(),
               "search gate setting saved in Postgres is in force over the configuration file"
            );
            let mut live = self
               .inner
               .live
               .write()
               .unwrap_or_else(PoisonError::into_inner);
            live.settings = parsed;
            live.saved_at = Some(saved_at);
            live.store_error = None;
         },
         Err(_) => self.note_store_error("the saved search-gate setting cannot be read".to_owned()),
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

   /// Effective mode currently enforced on incoming requests.
   #[must_use]
   pub fn effective_mode(&self) -> SearchGateMode {
      self.access(None).mode
   }

   #[must_use]
   pub fn access(&self, key_owner: Option<i64>) -> SearchAccess {
      let live = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let mode = effective(live.settings.mode, self.inner.keys);
      let api_maintenance = self.api_maintenance_for(&live.settings);
      SearchAccess {
         mode,
         maintenance_public_search: self.public_search(&live.settings),
         maintenance_cache_only: self.cache_only(&live.settings),
         maintenance_api_allowed: !api_maintenance
            && mode == SearchGateMode::BrowserMaintenance
            && key_owner.is_some_and(|id| live.settings.maintenance_api_accounts.contains(&id)),
         api_maintenance,
      }
   }

   /// Whether all JSON API (`/api/*`) and agent tool (`/mcp`, `/a2a`) access is
   /// currently in maintenance mode (administrators only).
   #[must_use]
   pub fn api_maintenance(&self) -> bool {
      let live = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      self.api_maintenance_for(&live.settings)
   }

   fn api_maintenance_for(&self, settings: &Stored) -> bool {
      settings
         .api_maintenance
         .unwrap_or(self.inner.file_api_maintenance)
   }

   fn public_search(&self, settings: &Stored) -> bool {
      settings
         .maintenance_public_search
         .unwrap_or(self.inner.file_public_search)
   }

   fn cache_only(&self, settings: &Stored) -> bool {
      settings
         .maintenance_cache_only
         .unwrap_or(self.inner.file_cache_only)
   }

   /// Full status snapshot for admin views and APIs.
   #[must_use]
   pub fn status(&self) -> SearchGateStatus {
      let live = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      SearchGateStatus {
         mode:                      effective(live.settings.mode, self.inner.keys),
         configured_mode:           live.settings.mode,
         file_mode:                 self.inner.file_mode,
         saved_at:                  live.saved_at,
         store_error:               live.store_error.clone(),
         keys:                      self.inner.keys,
         maintenance_public_search: self.public_search(&live.settings),
         maintenance_cache_only:    self.cache_only(&live.settings),
         api_maintenance:           self.api_maintenance_for(&live.settings),
         maintenance_api_accounts:  live.settings.maintenance_api_accounts.clone(),
      }
   }

   pub async fn set_api_maintenance(&self, enabled: bool) -> Result<(), String> {
      self
         .update(|settings| settings.api_maintenance = Some(enabled))
         .await?;
      tracing::info!(enabled, "global API maintenance mode updated");
      Ok(())
   }

   /// Persist a new mode to Postgres and put it in force immediately.
   pub async fn save(&self, mode: SearchGateMode) -> Result<(), String> {
      if mode.requires_turnstile() && !self.inner.keys {
         return Err(
            "This mode requires both [turnstile] siteKey and secretKey in the configuration file."
               .to_owned(),
         );
      }
      self.update(|settings| settings.mode = mode).await?;
      tracing::info!(mode = mode.as_str(), "search gate mode updated");
      Ok(())
   }

   pub async fn set_maintenance_public_search(&self, allow: bool) -> Result<(), String> {
      self
         .update(|settings| settings.maintenance_public_search = Some(allow))
         .await?;
      tracing::info!(allow, "maintenance public search updated");
      Ok(())
   }

   pub async fn set_maintenance_cache_only(&self, enabled: bool) -> Result<(), String> {
      self
         .update(|settings| settings.maintenance_cache_only = Some(enabled))
         .await?;
      tracing::info!(enabled, "degraded search for free visitors updated");
      Ok(())
   }

   pub async fn set_maintenance_api_account(&self, id: i64, allow: bool) -> Result<(), String> {
      self
         .update(|settings| {
            if allow {
               settings.maintenance_api_accounts.insert(id);
            } else {
               settings.maintenance_api_accounts.remove(&id);
            }
         })
         .await?;
      tracing::info!(
         account_id = id,
         allow,
         "maintenance search API permission updated"
      );
      Ok(())
   }

   /// All updates merge with the last saved settings under the same lock, so
   /// a mode switch cannot discard a customer grant or a public-search toggle.
   async fn update(&self, edit: impl FnOnce(&mut Stored)) -> Result<(), String> {
      let _changing = self.inner.changing.lock().await;
      let mut settings = {
         let live = self
            .inner
            .live
            .read()
            .unwrap_or_else(PoisonError::into_inner);
         if live.store_error.is_some() {
            return Err(
               "Saved search settings could not be read. Reload the admin page and try again."
                  .to_owned(),
            );
         }
         live.settings.clone()
      };
      edit(&mut settings);
      let now = now_unix();
      let body = serde_json::to_value(&settings).map_err(|err| err.to_string())?;
      self.inner.store.save(&body, now).await?;
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.settings = settings;
      live.saved_at = Some(now);
      live.store_error = None;
      Ok(())
   }

   /// Remove the Postgres override and return to the configuration file's mode.
   pub async fn reset(&self) -> Result<bool, String> {
      let _changing = self.inner.changing.lock().await;
      let existed = self.inner.store.clear().await?;
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.settings = Stored::from_mode(self.inner.file_mode);
      live.saved_at = None;
      live.store_error = None;
      tracing::info!(
         mode = self.inner.file_mode.as_str(),
         "search gate reset to configuration file"
      );
      Ok(existed)
   }

   #[cfg(test)]
   pub(crate) fn for_tests(mode: SearchGateMode) -> Self {
      Self::assemble(mode, true, false, false, true, Arc::new(tests::MemStore::default()))
   }
}

#[cfg(test)]
mod tests {
   use std::sync::Mutex as StdMutex;

   use super::*;

   #[derive(Default)]
   pub(super) struct MemStore {
      row: StdMutex<Option<(Value, i64)>>,
   }

   impl Store for MemStore {
      fn load(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>> {
         let value = self.row.lock().unwrap().clone();
         Box::pin(async move { Ok(value) })
      }

      fn save<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>> {
         *self.row.lock().unwrap() = Some((body.clone(), now));
         Box::pin(async move { Ok(()) })
      }

      fn clear(&self) -> BoxFuture<'_, Result<bool, String>> {
         let had = self.row.lock().unwrap().take().is_some();
         Box::pin(async move { Ok(had) })
      }
   }

   #[tokio::test]
   async fn saves_switches_and_resets_live_without_restart() {
      let store = Arc::new(MemStore::default());
      let gate = SearchGate::assemble(SearchGateMode::PassOnly, true, false, false, true, store.clone());
      assert_eq!(gate.effective_mode(), SearchGateMode::PassOnly);
      assert!(gate.status().saved_at.is_none());

      gate.save(SearchGateMode::Off).await.unwrap();
      assert_eq!(gate.effective_mode(), SearchGateMode::Off);
      assert!(gate.status().saved_at.is_some());

      // A fresh instance reading the same store picks up the saved override.
      let restarted = SearchGate::assemble(SearchGateMode::PassOnly, true, false, false, true, store.clone());
      restarted.restore().await;
      assert_eq!(restarted.effective_mode(), SearchGateMode::Off);

      assert!(restarted.reset().await.unwrap());
      assert_eq!(restarted.effective_mode(), SearchGateMode::PassOnly);
      assert!(restarted.status().saved_at.is_none());
   }

   #[tokio::test]
   async fn turnstile_mode_requires_keys_while_pass_only_and_off_do_not() {
      let store = Arc::new(MemStore::default());
      let gate = SearchGate::assemble(SearchGateMode::Turnstile, true, false, false, false, store);
      // Without keys, configured Turnstile degrades safely to Off.
      assert_eq!(gate.effective_mode(), SearchGateMode::Off);
      assert_eq!(gate.status().configured_mode, SearchGateMode::Turnstile);

      assert!(gate.save(SearchGateMode::Turnstile).await.is_err());
      assert!(gate.save(SearchGateMode::BrowserMaintenance).await.is_err());
      assert_eq!(
         effective(SearchGateMode::BrowserMaintenance, false),
         SearchGateMode::BrowserMaintenance
      );
      gate.save(SearchGateMode::PassOnly).await.unwrap();
      assert_eq!(gate.effective_mode(), SearchGateMode::PassOnly);
      gate.save(SearchGateMode::AdminOnly).await.unwrap();
      assert_eq!(gate.effective_mode(), SearchGateMode::AdminOnly);
      assert_eq!(
         SearchGateMode::parse("maintenance"),
         Some(SearchGateMode::AdminOnly)
      );
      gate.save(SearchGateMode::Off).await.unwrap();
      assert_eq!(gate.effective_mode(), SearchGateMode::Off);
   }

   #[tokio::test]
   async fn degraded_search_follows_free_visitors_across_modes_and_restarts() {
      let store = Arc::new(MemStore::default());
      let gate = SearchGate::assemble(
         SearchGateMode::BrowserMaintenance,
         false,
         false,
         false,
         true,
         store.clone(),
      );
      gate.set_maintenance_cache_only(true).await.unwrap();
      assert!(!gate.access(None).degraded_for(false));
      gate.set_maintenance_public_search(true).await.unwrap();
      assert!(gate.access(None).degraded_for(false));
      assert!(!gate.access(None).degraded_for(true));
      gate.set_maintenance_public_search(false).await.unwrap();

      for mode in [SearchGateMode::Off, SearchGateMode::Turnstile] {
         gate.save(mode).await.unwrap();
         let access = gate.access(None);
         assert_eq!(access.mode, mode);
         assert!(access.maintenance_cache_only);
         assert!(access.degraded_for(false));
         assert!(!access.degraded_for(true));
         assert!(!access.maintenance_api_allowed);
      }

      let restarted = SearchGate::assemble(SearchGateMode::Off, false, false, false, true, store);
      restarted.restore().await;
      assert_eq!(restarted.effective_mode(), SearchGateMode::Turnstile);
      assert!(restarted.access(None).degraded_for(false));
      restarted.set_maintenance_cache_only(false).await.unwrap();
      assert!(!restarted.access(None).degraded_for(false));
      assert_eq!(restarted.effective_mode(), SearchGateMode::Turnstile);
      restarted.set_maintenance_cache_only(true).await.unwrap();
      for mode in [SearchGateMode::PassOnly, SearchGateMode::AdminOnly] {
         restarted.save(mode).await.unwrap();
         assert!(restarted.status().maintenance_cache_only);
         assert!(!restarted.status().public_search_enabled());
         assert!(!restarted.access(None).degraded_for(false));
      }
      restarted.reset().await.unwrap();
      assert!(!restarted.access(None).degraded_for(false));
   }

   #[tokio::test]
   async fn maintenance_options_survive_switches_and_restore_legacy_rows() {
      let store = Arc::new(MemStore::default());
      let legacy = serde_json::json!({ "mode": "browser_maintenance" });
      store.save(&legacy, 1).await.unwrap();
      let gate = SearchGate::assemble(SearchGateMode::Off, true, false, false, true, store.clone());
      gate.restore().await;
      assert!(gate.access(None).maintenance_public_search);
      assert!(!gate.access(Some(10)).maintenance_api_allowed);
      // A legacy row without a degraded-search preference uses the file default.
      assert!(!gate.access(None).maintenance_cache_only);
      gate.set_maintenance_cache_only(true).await.unwrap();
      assert!(gate.access(None).maintenance_cache_only);
      assert!(gate.status().maintenance_cache_only);

      let (public, api) = tokio::join!(
         gate.set_maintenance_public_search(false),
         gate.set_maintenance_api_account(10, true),
      );
      public.unwrap();
      api.unwrap();
      assert!(!gate.access(None).maintenance_public_search);
      assert!(!gate.access(None).maintenance_api_allowed);
      assert!(gate.access(Some(10)).maintenance_api_allowed);
      assert!(!gate.access(Some(20)).maintenance_api_allowed);

      gate.save(SearchGateMode::AdminOnly).await.unwrap();
      assert!(!gate.access(Some(10)).maintenance_api_allowed);
      gate.save(SearchGateMode::BrowserMaintenance).await.unwrap();
      let restarted = SearchGate::assemble(SearchGateMode::Off, true, false, false, true, store);
      restarted.restore().await;
      assert!(!restarted.access(None).maintenance_public_search);
      assert!(restarted.access(Some(10)).maintenance_api_allowed);
      // The degraded-search toggle also survives the restart.
      assert!(restarted.access(None).maintenance_cache_only);
      restarted
         .set_maintenance_api_account(10, false)
         .await
         .unwrap();
      assert!(!restarted.access(Some(10)).maintenance_api_allowed);

      // Global API maintenance toggles live and overrides per-account API exceptions.
      assert!(!restarted.api_maintenance());
      restarted.set_api_maintenance(true).await.unwrap();
      assert!(restarted.api_maintenance());
      assert!(!restarted.access(Some(10)).maintenance_api_allowed);
      restarted.set_api_maintenance(false).await.unwrap();
      assert!(!restarted.api_maintenance());
   }
}
