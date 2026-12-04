//! Runtime-configurable search gate settings.
//!
//! `[searchGate]` in the configuration file sets the starting mode (`pass_only`,
//! `turnstile`, or `off`). An administrator can switch modes live from
//! `/admin/stats` or `/search-pass` without a restart. Saved choices are kept
//! in Postgres and take precedence over the configuration file at every start
//! until reset.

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
   mode: SearchGateMode,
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
   pub mode:            SearchGateMode,
   /// Configured mode (may differ from `mode` only if `turnstile` is selected
   /// without Turnstile keys).
   pub configured_mode: SearchGateMode,
   /// Starting mode from the configuration file.
   pub file_mode:       SearchGateMode,
   /// Unix timestamp when the override was saved in Postgres, or `None` when
   /// running directly on the configuration file.
   pub saved_at:        Option<i64>,
   /// Last database read failure, if startup could not load saved settings.
   pub store_error:     Option<String>,
   /// Whether `[turnstile]` has both keys configured.
   pub keys:            bool,
}

struct Live {
   mode:        SearchGateMode,
   saved_at:    Option<i64>,
   store_error: Option<String>,
}

struct Inner {
   file_mode: SearchGateMode,
   keys:      bool,
   store:     Arc<dyn Store>,
   live:      RwLock<Live>,
   changing:  Mutex<()>,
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
   if configured == SearchGateMode::Turnstile && !keys {
      SearchGateMode::Off
   } else {
      configured
   }
}

impl SearchGate {
   /// Open the live search gate: starts with `file_mode`, then lays any saved
   /// Postgres override over it.
   pub async fn open(file_mode: SearchGateMode, keys: bool) -> Self {
      let gate = Self::assemble(file_mode, keys, Arc::new(PgStore::new()));
      if timeout(START_PATIENCE, gate.restore()).await.is_err() {
         gate.note_store_error("the database did not answer in time".to_owned());
      }
      gate
   }

   fn assemble(file_mode: SearchGateMode, keys: bool, store: Arc<dyn Store>) -> Self {
      Self {
         inner: Arc::new(Inner {
            file_mode,
            keys,
            store,
            live: RwLock::new(Live {
               mode:        file_mode,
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
         live.mode = self.inner.file_mode;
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
            live.mode = parsed.mode;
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
      let configured = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .mode;
      effective(configured, self.inner.keys)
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
         mode:            effective(live.mode, self.inner.keys),
         configured_mode: live.mode,
         file_mode:       self.inner.file_mode,
         saved_at:        live.saved_at,
         store_error:     live.store_error.clone(),
         keys:            self.inner.keys,
      }
   }

   /// Persist a new mode to Postgres and put it in force immediately.
   pub async fn save(&self, mode: SearchGateMode) -> Result<(), String> {
      if mode == SearchGateMode::Turnstile && !self.inner.keys {
         return Err(
            "Turnstile checkbox mode requires both [turnstile] siteKey and secretKey in the \
             configuration file."
               .to_owned(),
         );
      }
      let _changing = self.inner.changing.lock().await;
      let now = now_unix();
      let body = json!({ "mode": mode });
      self.inner.store.save(&body, now).await?;
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.mode = mode;
      live.saved_at = Some(now);
      live.store_error = None;
      tracing::info!(mode = mode.as_str(), "search gate mode updated");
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
      live.mode = self.inner.file_mode;
      live.saved_at = None;
      live.store_error = None;
      tracing::info!(
         mode = self.inner.file_mode.as_str(),
         "search gate reset to configuration file"
      );
      Ok(existed)
   }
}

#[cfg(test)]
mod tests {
   use std::sync::Mutex as StdMutex;

   use super::*;

   #[derive(Default)]
   struct MemStore {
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
      let gate = SearchGate::assemble(SearchGateMode::PassOnly, true, store.clone());
      assert_eq!(gate.effective_mode(), SearchGateMode::PassOnly);
      assert!(gate.status().saved_at.is_none());

      gate.save(SearchGateMode::Off).await.unwrap();
      assert_eq!(gate.effective_mode(), SearchGateMode::Off);
      assert!(gate.status().saved_at.is_some());

      // A fresh instance reading the same store picks up the saved override.
      let restarted = SearchGate::assemble(SearchGateMode::PassOnly, true, store.clone());
      restarted.restore().await;
      assert_eq!(restarted.effective_mode(), SearchGateMode::Off);

      assert!(restarted.reset().await.unwrap());
      assert_eq!(restarted.effective_mode(), SearchGateMode::PassOnly);
      assert!(restarted.status().saved_at.is_none());
   }

   #[tokio::test]
   async fn turnstile_mode_requires_keys_while_pass_only_and_off_do_not() {
      let store = Arc::new(MemStore::default());
      let gate = SearchGate::assemble(SearchGateMode::Turnstile, false, store);
      // Without keys, configured Turnstile degrades safely to Off.
      assert_eq!(gate.effective_mode(), SearchGateMode::Off);
      assert_eq!(gate.status().configured_mode, SearchGateMode::Turnstile);

      assert!(gate.save(SearchGateMode::Turnstile).await.is_err());
      gate.save(SearchGateMode::PassOnly).await.unwrap();
      assert_eq!(gate.effective_mode(), SearchGateMode::PassOnly);
      gate.save(SearchGateMode::Off).await.unwrap();
      assert_eq!(gate.effective_mode(), SearchGateMode::Off);
   }
}
