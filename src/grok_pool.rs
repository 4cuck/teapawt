//! Pool of Grok Plus / SuperGrok accounts imported as `x.ai` cookie jars and
//! automatically attached to healthy, non-suspended X search accounts.
//!
//! A Grok account is a browser's `grok.com` / `x.ai` session: the `sso` JWT
//! (and its `cf_clearance`) exported from a logged-in Grok Plus browser. X's
//! web client links such an account to an X account through an OAuth2 PKCE
//! consent on `auth.x.ai` followed by a `LinkGrokAccount` mutation on `x.com`
//! (see [`crate::api::grok_link`]). A linked X account is recognised as a paid
//! Grok subscriber, which raises its rate limits and lowers its chance of a
//! scraping suspension — so every imported Grok account is bound to one search
//! account that is confirmed alive first.
//!
//! Accounts and their link outcomes are persisted in Postgres so the pool, the
//! `/admin/stats/grok` panel, and the bindings survive restarts. Cookie values
//! are never rendered or logged; only the panel's redacted rows leave this
//! module.

use std::{
   collections::{
      BTreeMap,
      HashSet,
   },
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
   sync::Notify,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const START_PATIENCE: Duration = Duration::from_secs(5);
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS grok_accounts (
   id bigint PRIMARY KEY,
   session_id text NOT NULL DEFAULT '',
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS grok_accounts_session_idx
   ON grok_accounts (session_id) WHERE session_id <> '';
";

/// Where an imported Grok account is in its attach lifecycle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrokStatus {
   /// Imported, waiting for the attach worker to bind it to an X account.
   #[default]
   Pending,
   /// The attach flow is running right now.
   Attaching,
   /// Linked to an X account; that account is now a Grok subscriber.
   Attached,
   /// The last attach attempt failed transiently; it is retried later.
   Failed,
   /// The attach cannot succeed as-is (the Grok account is already linked to
   /// another X account, its cookies are invalid, or too many attempts failed).
   /// Not retried automatically; only an operator's Retry re-queues it.
   Blocked,
}

impl GrokStatus {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Pending => "pending",
         Self::Attaching => "attaching",
         Self::Attached => "attached",
         Self::Failed => "failed",
         Self::Blocked => "blocked",
      }
   }
}

fn root_path() -> String {
   "/".to_owned()
}

/// One cookie with the metadata a browser needs to re-import it (domain, path,
/// flags, expiry). Kept per account so a failed attach can be exported and
/// tested in a real browser exactly as it was imported.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CookieEntry {
   pub domain:          String,
   pub name:            String,
   pub value:           String,
   #[serde(default = "root_path")]
   pub path:            String,
   #[serde(default)]
   pub secure:          bool,
   #[serde(default)]
   pub http_only:       bool,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub expiration_date: Option<f64>,
}

impl CookieEntry {
   /// A [Cookie-Editor](https://cookie-editor.com) / EditThisCookie compatible
   /// object, the JSON browsers import to restore a cookie.
   fn to_export_value(&self) -> Value {
      let mut object = serde_json::Map::new();
      object.insert("name".to_owned(), Value::from(self.name.clone()));
      object.insert("value".to_owned(), Value::from(self.value.clone()));
      object.insert("domain".to_owned(), Value::from(self.domain.clone()));
      object.insert("path".to_owned(), Value::from(self.path.clone()));
      object.insert("secure".to_owned(), Value::from(self.secure));
      object.insert("httpOnly".to_owned(), Value::from(self.http_only));
      object.insert("hostOnly".to_owned(), Value::from(!self.domain.starts_with('.')));
      object.insert("sameSite".to_owned(), Value::from("no_restriction"));
      object.insert("storeId".to_owned(), Value::Null);
      match self.expiration_date {
         Some(expiration) => {
            object.insert("session".to_owned(), Value::from(false));
            object.insert("expirationDate".to_owned(), Value::from(expiration));
         },
         None => {
            object.insert("session".to_owned(), Value::from(true));
         },
      }
      Value::Object(object)
   }
}

/// One Grok Plus account and its attach state. The `cookies` jar is secret and
/// is never placed in a [`GrokRow`] or a log line.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GrokAccount {
   pub id:                  i64,
   /// `x.ai` `sso` session id (dedup key), decoded from the JWT.
   #[serde(default)]
   pub session_id:          String,
   /// Operator-visible label (defaults to the session id's short form).
   #[serde(default)]
   pub label:               String,
   /// Grok user id, learned from `grok_account_jwt` once attached.
   #[serde(default)]
   pub grok_user_id:        String,
   /// The `x.ai` / `grok.com` cookie jar used to approve the OAuth2 consent
   /// (name -> value, flattened for the linker).
   #[serde(default)]
   pub cookies:             BTreeMap<String, String>,
   /// The full imported cookie objects (domain, path, flags, expiry), kept so
   /// a failed account can be exported and tested in a browser as imported.
   #[serde(default)]
   pub raw_cookies:         Vec<CookieEntry>,
   #[serde(default)]
   pub status:              GrokStatus,
   /// The X account this Grok account is (or was last) linked to.
   #[serde(default)]
   pub attached_account_id: Option<i64>,
   #[serde(default)]
   pub attached_username:   String,
   /// X's numeric user id for the attached account (from the verification
   /// JWT), used to build a direct profile link.
   #[serde(default)]
   pub attached_x_user_id:  String,
   /// Last `link_grok_account` / `grok_account_jwt` status seen.
   #[serde(default)]
   pub last_status:         String,
   #[serde(default)]
   pub last_error:          String,
   #[serde(default)]
   pub attempts:            i64,
   #[serde(default)]
   pub created_at:          i64,
   #[serde(default)]
   pub updated_at:          i64,
   #[serde(default)]
   pub attached_at:         Option<i64>,
}

impl GrokAccount {
   /// A short, non-secret handle for logs and the panel.
   #[must_use]
   pub fn handle(&self) -> String {
      if !self.label.is_empty() {
         self.label.clone()
      } else if !self.session_id.is_empty() {
         self.session_id.chars().take(8).collect()
      } else {
         format!("grok-{}", self.id)
      }
   }

   /// A direct `x.com` profile link for the attached X account, if one can be
   /// built from the stored handle or numeric user id. A real `@handle` links
   /// to `x.com/<handle>`; a numeric id links to `x.com/i/user/<id>` (X
   /// redirects that to the profile).
   #[must_use]
   pub fn profile_url(&self) -> Option<String> {
      if self.attached_account_id.is_none() {
         return None;
      }
      let handle = self.attached_username.trim();
      if !handle.is_empty()
         && !handle.starts_with("x-")
         && handle.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
      {
         return Some(format!("https://x.com/{handle}"));
      }
      let numeric = if self.attached_x_user_id.is_empty() {
         handle.strip_prefix("x-")
      } else {
         Some(self.attached_x_user_id.as_str())
      };
      numeric
         .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
         .map(|id| format!("https://x.com/i/user/{id}"))
   }
}

/// A redacted account row for `/admin/stats/grok` (no cookie values).
#[derive(Clone, Debug, Serialize)]
pub struct GrokRow {
   pub id:                  i64,
   pub handle:              String,
   pub session_short:       String,
   pub grok_user_id:        String,
   pub status:              String,
   pub attached_account_id: Option<i64>,
   pub attached_username:   String,
   /// A direct `x.com` profile link for the attached account, if known.
   pub profile_url:         Option<String>,
   /// Live health of the attached X account as the scraping pool last saw it
   /// during normal operation: `healthy`, `suspended`, `retired`, `rejected`,
   /// `stale ct0`, or `gone`. `None` until the panel is enriched (or when not
   /// attached). This is read from the pool, not from a periodic poll.
   pub account_health:      Option<String>,
   /// Whether the attached X account is currently suspended or retired.
   pub account_suspended:   bool,
   pub last_status:         String,
   pub last_error:          String,
   pub attempts:            i64,
   pub created_at:          i64,
   pub updated_at:          i64,
   pub attached_at:         Option<i64>,
   pub cookie_count:        usize,
}

/// Snapshot rendered by the admin panel and its JSON data route.
#[derive(Clone, Debug, Serialize)]
pub struct GrokPanel {
   pub enabled:            bool,
   pub store_error:        Option<String>,
   pub total:              usize,
   pub pending:            usize,
   pub attaching:          usize,
   pub attached:           usize,
   pub failed:             usize,
   /// Terminally blocked accounts (already linked elsewhere, invalid cookies,
   /// or out of attempts); not retried until an operator presses Retry.
   pub blocked:            usize,
   /// Attached accounts the scraping pool currently sees as suspended/retired.
   /// Filled in when the panel is enriched with live account health.
   pub attached_suspended: usize,
   pub accounts:           Vec<GrokRow>,
}

/// Outcome of importing Grok cookie text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct GrokImportSummary {
   pub imported:   usize,
   pub duplicates: usize,
   pub invalid:    usize,
}

/// Persistence for the Grok account pool.
pub trait GrokStore: Send + Sync + 'static {
   fn load_all(&self) -> BoxFuture<'_, Result<Vec<GrokAccount>, String>>;
   fn upsert<'a>(&'a self, account: &'a GrokAccount) -> BoxFuture<'a, Result<(), String>>;
   fn delete(&self, id: i64) -> BoxFuture<'_, Result<(), String>>;
}

fn db_error(err: tokio_postgres::Error) -> String {
   match err.as_db_error() {
      Some(db) => format!("postgres: {}", db.message()),
      None => "postgres: connection failed".to_owned(),
   }
}

/// Postgres-backed persistence.
pub struct PgGrokStore {
   db: Mutex<Option<Client>>,
}

impl PgGrokStore {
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
            tracing::warn!("postgres grok-pool connection closed");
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

impl Default for PgGrokStore {
   fn default() -> Self {
      Self::new()
   }
}

impl GrokStore for PgGrokStore {
   fn load_all(&self) -> BoxFuture<'_, Result<Vec<GrokAccount>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let rows = db
                  .query("SELECT id, body FROM grok_accounts ORDER BY id", &[])
                  .await?;
               let mut out = Vec::with_capacity(rows.len());
               for row in rows {
                  let id: i64 = row.try_get(0)?;
                  let body: Value = row.try_get(1)?;
                  if let Ok(mut account) = serde_json::from_value::<GrokAccount>(body) {
                     account.id = id;
                     out.push(account);
                  }
               }
               Ok(out)
            })
            .await
      })
   }

   fn upsert<'a>(&'a self, account: &'a GrokAccount) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let body = serde_json::to_value(account)
            .map_err(|_| "grok account could not be encoded".to_owned())?;
         let now = now_unix();
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO grok_accounts (id, session_id, body, updated_at)
                   VALUES ($1, $2, $3, $4)
                   ON CONFLICT (id) DO UPDATE SET session_id = EXCLUDED.session_id,
                      body = EXCLUDED.body, updated_at = EXCLUDED.updated_at",
                  &[&account.id, &account.session_id, &body, &now],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn delete(&self, id: i64) -> BoxFuture<'_, Result<(), String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute("DELETE FROM grok_accounts WHERE id = $1", &[&id])
                  .await
                  .map(|_| ())
            })
            .await
      })
   }
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

struct Inner {
   enabled: bool,
   store:   Arc<dyn GrokStore>,
   live:    RwLock<Live>,
   /// Set when accounts arrive through `/admin/import` or an operator presses
   /// retry, so the attach worker runs at once instead of waiting for its tick.
   wakeup:  Notify,
}

struct Live {
   accounts:    BTreeMap<i64, GrokAccount>,
   next_id:     i64,
   store_error: Option<String>,
}

/// Live Grok Plus account pool shared across the attach worker and routes.
#[derive(Clone)]
pub struct GrokPool {
   inner: Arc<Inner>,
}

impl GrokPool {
   /// Open the pool, restoring saved accounts from Postgres.
   pub async fn open(enabled: bool) -> Self {
      let pool = Self::assemble(enabled, Arc::new(PgGrokStore::new()));
      if timeout(START_PATIENCE, pool.restore()).await.is_err() {
         pool.note_store_error("the database did not answer in time".to_owned());
      }
      pool
   }

   fn assemble(enabled: bool, store: Arc<dyn GrokStore>) -> Self {
      Self {
         inner: Arc::new(Inner {
            enabled,
            store,
            live: RwLock::new(Live {
               accounts:    BTreeMap::new(),
               next_id:     1,
               store_error: None,
            }),
            wakeup: Notify::new(),
         }),
      }
   }

   /// Wake the attach worker now (after an import or a retry press).
   pub fn wake(&self) {
      self.inner.wakeup.notify_one();
   }

   /// Resolve when the worker is woken.
   pub async fn wait_for_work(&self) {
      self.inner.wakeup.notified().await;
   }

   /// X account ids already bound to a Grok account, so the worker never links
   /// two Grok accounts to the same X account.
   #[must_use]
   pub fn attached_account_ids(&self) -> HashSet<i64> {
      self
         .read()
         .accounts
         .values()
         .filter_map(|account| account.attached_account_id)
         .collect()
   }

   fn write(&self) -> std::sync::RwLockWriteGuard<'_, Live> {
      self.inner.live.write().unwrap_or_else(PoisonError::into_inner)
   }

   fn read(&self) -> std::sync::RwLockReadGuard<'_, Live> {
      self.inner.live.read().unwrap_or_else(PoisonError::into_inner)
   }

   fn note_store_error(&self, error: String) {
      tracing::warn!("grok pool store error: {error}");
      self.write().store_error = Some(error);
   }

   /// Load every saved account into memory.
   pub async fn restore(&self) {
      match self.inner.store.load_all().await {
         Ok(accounts) => {
            let mut live = self.write();
            live.next_id = accounts.iter().map(|a| a.id).max().unwrap_or(0) + 1;
            live.accounts = accounts.into_iter().map(|a| (a.id, a)).collect();
            live.store_error = None;
         },
         Err(err) => self.note_store_error(err),
      }
   }

   #[must_use]
   pub fn enabled(&self) -> bool {
      self.inner.enabled
   }

   async fn persist(&self, account: &GrokAccount) {
      if let Err(err) = self.inner.store.upsert(account).await {
         tracing::warn!("grok account {} was not saved: {err}", account.id);
         self.write().store_error = Some(err);
      }
   }

   /// Import Grok cookie text (a browser cookie-export JSON, a `{cookies:[…]}`
   /// object, or a bare `name=value` map). Each distinct `x.ai` session is
   /// stored once as a `Pending` account. Returns what was found.
   pub async fn import(&self, text: &str) -> GrokImportSummary {
      let jars = parse_grok_import(text);
      let mut summary = GrokImportSummary::default();
      if jars.is_empty() {
         summary.invalid = 1;
         return summary;
      }
      for parsed in jars {
         let ParsedGrok {
            session_id,
            cookies,
            raw,
         } = parsed;
         if session_id.is_empty() || cookies.is_empty() {
            summary.invalid += 1;
            continue;
         }
         let now = now_unix();
         let account = {
            let mut live = self.write();
            if live
               .accounts
               .values()
               .any(|existing| existing.session_id == session_id)
            {
               summary.duplicates += 1;
               continue;
            }
            let id = live.next_id;
            live.next_id += 1;
            let account = GrokAccount {
               id,
               label: session_id.chars().take(8).collect(),
               session_id,
               grok_user_id: String::new(),
               cookies,
               raw_cookies: raw,
               status: GrokStatus::Pending,
               attached_account_id: None,
               attached_username: String::new(),
               attached_x_user_id: String::new(),
               last_status: String::new(),
               last_error: String::new(),
               attempts: 0,
               created_at: now,
               updated_at: now,
               attached_at: None,
            };
            live.accounts.insert(id, account.clone());
            account
         };
         self.persist(&account).await;
         summary.imported += 1;
      }
      if summary.imported > 0 {
         self.wake();
      }
      summary
   }

   /// A copy of `id` (cookies included) for the attach worker.
   #[must_use]
   pub fn get(&self, id: i64) -> Option<GrokAccount> {
      self.read().accounts.get(&id).cloned()
   }

   /// A browser-importable cookie export for `id`: a Cookie-Editor /
   /// EditThisCookie JSON array, plus a download filename. Used to test a
   /// failed account's cookies in a real browser. Returns `None` if `id` is
   /// gone. Legacy rows that kept only the flattened jar are synthesized.
   #[must_use]
   pub fn export(&self, id: i64) -> Option<(String, Value)> {
      let account = self.read().accounts.get(&id).cloned()?;
      let entries = if account.raw_cookies.is_empty() {
         account
            .cookies
            .iter()
            .map(|(name, value)| synthesize_entry(name, value))
            .collect::<Vec<_>>()
      } else {
         account.raw_cookies.clone()
      };
      let array = Value::Array(entries.iter().map(CookieEntry::to_export_value).collect());
      let safe: String = account
         .handle()
         .chars()
         .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
         .take(32)
         .collect();
      let filename = format!(
         "grok-{}.json",
         if safe.is_empty() {
            format!("account-{id}")
         } else {
            safe
         }
      );
      Some((filename, array))
   }

   /// Ids of accounts the worker should attach now: `Pending`, plus `Failed`
   /// ones whose last attempt is older than `retry_after` seconds.
   #[must_use]
   pub fn attachable_ids(&self, retry_after: i64) -> Vec<i64> {
      let now = now_unix();
      self
         .read()
         .accounts
         .values()
         .filter(|a| {
            a.status == GrokStatus::Pending
               || (a.status == GrokStatus::Failed && now - a.updated_at >= retry_after)
         })
         .map(|a| a.id)
         .collect()
   }

   /// Mark `id` as being attached right now, counting the attempt. Returns the
   /// account snapshot, or `None` if it is gone or already in flight.
   pub async fn begin_attach(&self, id: i64) -> Option<GrokAccount> {
      let account = {
         let mut live = self.write();
         let account = live.accounts.get_mut(&id)?;
         if account.status == GrokStatus::Attaching {
            return None;
         }
         account.status = GrokStatus::Attaching;
         account.attempts += 1;
         account.updated_at = now_unix();
         account.clone()
      };
      self.persist(&account).await;
      Some(account)
   }

   /// Record a successful attach to X account `(account_id, username)`.
   pub async fn mark_attached(
      &self,
      id: i64,
      account_id: i64,
      username: &str,
      x_user_id: &str,
      grok_user_id: &str,
      status: &str,
   ) {
      let Some(account) = ({
         let mut live = self.write();
         live.accounts.get_mut(&id).map(|account| {
            let now = now_unix();
            account.status = GrokStatus::Attached;
            account.attached_account_id = Some(account_id);
            username.clone_into(&mut account.attached_username);
            x_user_id.clone_into(&mut account.attached_x_user_id);
            grok_user_id.clone_into(&mut account.grok_user_id);
            account.last_status = status.chars().take(120).collect();
            account.last_error.clear();
            account.attached_at = Some(now);
            account.updated_at = now;
            account.clone()
         })
      }) else {
         return;
      };
      tracing::info!(
         grok = %account.handle(),
         x_account = account_id,
         username = %username,
         "grok plus account attached to X account"
      );
      self.persist(&account).await;
   }

   /// Record a transient failed attach attempt (retried later).
   pub async fn mark_failed(&self, id: i64, status: &str, error: &str) {
      self.record_failure(id, GrokStatus::Failed, status, error).await;
   }

   /// Record a terminal failure (already linked elsewhere, invalid cookies, or
   /// out of attempts). Not retried automatically; an operator's Retry
   /// re-queues it.
   pub async fn mark_blocked(&self, id: i64, status: &str, error: &str) {
      self.record_failure(id, GrokStatus::Blocked, status, error).await;
   }

   async fn record_failure(&self, id: i64, state: GrokStatus, status: &str, error: &str) {
      let Some(account) = ({
         let mut live = self.write();
         live.accounts.get_mut(&id).map(|account| {
            account.status = state;
            account.last_status = status.chars().take(120).collect();
            account.last_error = error.chars().take(240).collect();
            account.updated_at = now_unix();
            account.clone()
         })
      }) else {
         return;
      };
      tracing::warn!(
         grok = %account.handle(),
         status = %account.last_status,
         blocked = (state == GrokStatus::Blocked),
         "grok plus account attach failed: {}",
         account.last_error
      );
      self.persist(&account).await;
   }

   /// Return a failed/blocked/attached account to the `Pending` queue for
   /// another try, resetting its attempt counter so a blocked account gets a
   /// fresh run of attempts.
   pub async fn retry(&self, id: i64) -> bool {
      let Some(account) = ({
         let mut live = self.write();
         live.accounts.get_mut(&id).map(|account| {
            account.status = GrokStatus::Pending;
            account.attempts = 0;
            account.last_error.clear();
            account.updated_at = now_unix();
            account.clone()
         })
      }) else {
         return false;
      };
      self.persist(&account).await;
      self.wake();
      true
   }

   /// Put an account back to `Pending` without counting the attempt — used when
   /// there was no X account to attach to (not the Grok account's fault), so it
   /// never trips the attempt cap or shows as a failure.
   pub async fn requeue(&self, id: i64) {
      let Some(account) = ({
         let mut live = self.write();
         live.accounts.get_mut(&id).map(|account| {
            account.status = GrokStatus::Pending;
            account.attempts = account.attempts.saturating_sub(1);
            account.updated_at = now_unix();
            account.clone()
         })
      }) else {
         return;
      };
      self.persist(&account).await;
   }

   /// Forget an account entirely.
   pub async fn remove(&self, id: i64) -> bool {
      let existed = self.write().accounts.remove(&id).is_some();
      if existed {
         if let Err(err) = self.inner.store.delete(id).await {
            tracing::warn!("grok account {id} was not deleted: {err}");
         }
      }
      existed
   }

   /// Snapshot for `/admin/stats/grok` and its JSON data route.
   #[must_use]
   pub fn panel(&self) -> GrokPanel {
      let live = self.read();
      let mut panel = GrokPanel {
         enabled:            self.inner.enabled,
         store_error:        live.store_error.clone(),
         total:              live.accounts.len(),
         pending:            0,
         attaching:          0,
         attached:           0,
         failed:             0,
         blocked:            0,
         attached_suspended: 0,
         accounts:           Vec::with_capacity(live.accounts.len()),
      };
      for account in live.accounts.values().rev() {
         match account.status {
            GrokStatus::Pending => panel.pending += 1,
            GrokStatus::Attaching => panel.attaching += 1,
            GrokStatus::Attached => panel.attached += 1,
            GrokStatus::Failed => panel.failed += 1,
            GrokStatus::Blocked => panel.blocked += 1,
         }
         panel.accounts.push(GrokRow {
            id:                  account.id,
            handle:              account.handle(),
            session_short:      account.session_id.chars().take(8).collect(),
            grok_user_id:        account.grok_user_id.clone(),
            status:              account.status.as_str().to_owned(),
            attached_account_id: account.attached_account_id,
            attached_username:   account.attached_username.clone(),
            profile_url:         account.profile_url(),
            account_health:      None,
            account_suspended:   false,
            last_status:         account.last_status.clone(),
            last_error:          account.last_error.clone(),
            attempts:            account.attempts,
            created_at:          account.created_at,
            updated_at:          account.updated_at,
            attached_at:         account.attached_at,
            cookie_count:        account.cookies.len(),
         });
      }
      panel
   }
}

/// Decode the `session_id` claim from an `x.ai` `sso` JWT without verifying it
/// (verification is X's job; we only need the stable id for dedup).
#[must_use]
pub fn session_id_from_sso(jwt: &str) -> Option<String> {
   let payload = jwt.split('.').nth(1)?;
   let mut buf = payload.replace('-', "+").replace('_', "/");
   while buf.len() % 4 != 0 {
      buf.push('=');
   }
   let decoded = data_encoding::BASE64.decode(buf.as_bytes()).ok()?;
   let value: Value = serde_json::from_slice(&decoded).ok()?;
   value
      .get("session_id")
      .and_then(Value::as_str)
      .filter(|id| !id.is_empty())
      .map(ToOwned::to_owned)
}

/// True for a cookie domain that belongs to the Grok ecosystem.
fn grok_domain(domain: &str) -> bool {
   let domain = domain.trim_start_matches('.').to_ascii_lowercase();
   domain == "x.ai"
      || domain.ends_with(".x.ai")
      || domain == "grok.com"
      || domain.ends_with(".grok.com")
}

/// Rank a cookie by how much we want its value when the same name appears for
/// several domains: an `x.ai` cookie (what `auth.x.ai` reads) wins over a
/// `grok.com` one.
fn domain_rank(domain: &str) -> u8 {
   let domain = domain.trim_start_matches('.').to_ascii_lowercase();
   if domain == "auth.x.ai" || domain == "accounts.x.ai" {
      3
   } else if domain == "x.ai" || domain.ends_with(".x.ai") {
      2
   } else {
      1
   }
}

fn valid_cookie(name: &str, value: &str) -> bool {
   !name.is_empty()
      && name
         .bytes()
         .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
      && !value.is_empty()
      && value.bytes().all(|b| b.is_ascii_graphic() && b != b';')
}

/// One parsed Grok session: its dedup id, the flattened jar the linker sends,
/// and the full cookie objects kept for a browser export.
pub struct ParsedGrok {
   pub session_id: String,
   pub cookies:    BTreeMap<String, String>,
   pub raw:        Vec<CookieEntry>,
}

/// Parse Grok cookie text into one [`ParsedGrok`] per distinct `x.ai` session.
/// Accepts a browser cookie-export array, a `{cookies:[…]}` wrapper, or a bare
/// name→value object. The full cookie objects (domain, path, flags, expiry)
/// are preserved so a failed account can be exported and tested in a browser.
#[must_use]
pub fn parse_grok_import(text: &str) -> Vec<ParsedGrok> {
   let text = text.trim_start_matches('\u{feff}').trim();
   let Ok(value) = serde_json::from_str::<Value>(text) else {
      return Vec::new();
   };
   let mut raw: Vec<CookieEntry> = Vec::new();
   collect_cookies(&value, &mut raw);
   if raw.is_empty() {
      return Vec::new();
   }
   // Flatten to name -> value, preferring the x.ai-domain copy (what
   // `auth.x.ai` reads) when a name appears for several domains.
   let mut ranked: BTreeMap<String, (u8, String)> = BTreeMap::new();
   for entry in &raw {
      let rank = domain_rank(&entry.domain);
      match ranked.get(&entry.name) {
         Some((existing, _)) if *existing >= rank => {},
         _ => {
            ranked.insert(entry.name.clone(), (rank, entry.value.clone()));
         },
      }
   }
   let cookies: BTreeMap<String, String> =
      ranked.into_iter().map(|(name, (_, value))| (name, value)).collect();
   let Some(session_id) = cookies.get("sso").and_then(|sso| session_id_from_sso(sso)) else {
      return Vec::new();
   };
   vec![ParsedGrok {
      session_id,
      cookies,
      raw,
   }]
}

fn collect_cookies(value: &Value, out: &mut Vec<CookieEntry>) {
   match value {
      Value::Array(items) => {
         for item in items {
            collect_cookies(item, out);
         }
      },
      Value::Object(map) => {
         if let Some(inner) = map.get("cookies") {
            collect_cookies(inner, out);
            return;
         }
         // A cookie object: {name, value, domain, path, secure, httpOnly, …}.
         if let (Some(name), Some(cookie_value)) = (
            map.get("name").and_then(Value::as_str),
            map.get("value").and_then(Value::as_str),
         ) {
            let domain = map.get("domain").and_then(Value::as_str).unwrap_or(".x.ai");
            if grok_domain(domain) && valid_cookie(name, cookie_value) {
               out.push(CookieEntry {
                  domain:          domain.to_owned(),
                  name:            name.to_owned(),
                  value:           cookie_value.to_owned(),
                  path:            map
                     .get("path")
                     .and_then(Value::as_str)
                     .filter(|path| !path.is_empty())
                     .unwrap_or("/")
                     .to_owned(),
                  secure:          map.get("secure").and_then(Value::as_bool).unwrap_or(true),
                  http_only:       map
                     .get("httpOnly")
                     .and_then(Value::as_bool)
                     .unwrap_or_else(|| default_http_only(name)),
                  expiration_date: map
                     .get("expirationDate")
                     .or_else(|| map.get("expiration"))
                     .and_then(Value::as_f64),
               });
            }
            return;
         }
         // A bare name->value map (domain unknown; synthesize x.ai entries).
         for (name, inner) in map {
            if let Some(cookie_value) = inner.as_str()
               && valid_cookie(name, cookie_value)
            {
               out.push(synthesize_entry(name, cookie_value));
            }
         }
      },
      _ => {},
   }
}

/// Cookies X marks HTTP-only in a real browser.
fn default_http_only(name: &str) -> bool {
   matches!(name, "sso" | "sso-rw" | "cf_clearance" | "__cf_bm" | "__cflb")
}

/// A best-effort cookie object for a value that arrived without metadata (a
/// bare `name=value` map, or a legacy row that stored only the flattened jar).
fn synthesize_entry(name: &str, value: &str) -> CookieEntry {
   CookieEntry {
      domain:          ".x.ai".to_owned(),
      name:            name.to_owned(),
      value:           value.to_owned(),
      path:            "/".to_owned(),
      secure:          true,
      http_only:       default_http_only(name),
      expiration_date: None,
   }
}

#[cfg(test)]
mod tests {
   use std::sync::Mutex as StdMutex;

   use super::*;

   #[derive(Default)]
   struct MemStore {
      rows: StdMutex<BTreeMap<i64, GrokAccount>>,
   }

   impl GrokStore for MemStore {
      fn load_all(&self) -> BoxFuture<'_, Result<Vec<GrokAccount>, String>> {
         Box::pin(async move { Ok(self.rows.lock().unwrap().values().cloned().collect()) })
      }

      fn upsert<'a>(&'a self, account: &'a GrokAccount) -> BoxFuture<'a, Result<(), String>> {
         let account = account.clone();
         Box::pin(async move {
            self.rows.lock().unwrap().insert(account.id, account);
            Ok(())
         })
      }

      fn delete(&self, id: i64) -> BoxFuture<'_, Result<(), String>> {
         Box::pin(async move {
            self.rows.lock().unwrap().remove(&id);
            Ok(())
         })
      }
   }

   /// The real `sso` JWT shape: `{"session_id":"…"}` in the payload segment.
   fn sso_for(session: &str) -> String {
      let header = data_encoding::BASE64URL_NOPAD.encode(br#"{"typ":"JWT","alg":"HS256"}"#);
      let payload =
         data_encoding::BASE64URL_NOPAD.encode(format!(r#"{{"session_id":"{session}"}}"#).as_bytes());
      format!("{header}.{payload}.signature")
   }

   fn export(session: &str) -> String {
      format!(
         r#"[{{"domain":".grok.com","name":"sso","value":"{sso}"}},
             {{"domain":".x.ai","name":"sso","value":"{sso}"}},
             {{"domain":".x.ai","name":"cf_clearance","value":"abc123"}},
             {{"domain":"other.example","name":"junk","value":"ignored"}}]"#,
         sso = sso_for(session)
      )
   }

   #[test]
   fn decodes_session_id_and_keeps_only_grok_cookies() {
      let jars = parse_grok_import(&export("35be794f-c92e-473a-bbf3-ccb82196de87"));
      assert_eq!(jars.len(), 1);
      let parsed = &jars[0];
      assert_eq!(parsed.session_id, "35be794f-c92e-473a-bbf3-ccb82196de87");
      assert!(parsed.cookies.contains_key("sso"));
      assert!(parsed.cookies.contains_key("cf_clearance"));
      assert!(!parsed.cookies.contains_key("junk"));
      // Both domain copies of `sso` are kept in the raw export; the junk one
      // from a foreign domain is dropped.
      assert!(parsed.raw.iter().any(|c| c.name == "sso" && c.domain == ".x.ai"));
      assert!(parsed.raw.iter().any(|c| c.name == "sso" && c.domain == ".grok.com"));
      assert!(parsed.raw.iter().all(|c| c.name != "junk"));
   }

   #[test]
   fn rejects_text_without_an_sso_jwt() {
      assert!(parse_grok_import(r#"[{"domain":".x.ai","name":"cf_clearance","value":"x"}]"#).is_empty());
      assert!(parse_grok_import("not json").is_empty());
   }

   #[tokio::test]
   async fn imports_dedups_and_tracks_attach_lifecycle() {
      let pool = GrokPool::assemble(true, Arc::new(MemStore::default()));
      let text = export("sess-one");

      let first = pool.import(&text).await;
      assert_eq!(first.imported, 1);
      let again = pool.import(&text).await;
      assert_eq!(again.duplicates, 1);
      assert_eq!(again.imported, 0);

      let bad = pool.import("garbage").await;
      assert_eq!(bad.invalid, 1);

      let ids = pool.attachable_ids(0);
      assert_eq!(ids.len(), 1);
      let id = ids[0];

      let in_flight = pool.begin_attach(id).await.unwrap();
      assert_eq!(in_flight.status, GrokStatus::Attaching);
      assert_eq!(in_flight.attempts, 1);
      // Cookies are available to the worker but never appear in the panel.
      assert!(in_flight.cookies.contains_key("sso"));
      assert!(pool.begin_attach(id).await.is_none());

      pool
         .mark_attached(id, 4242, "scraper1", "2128497566840971264", "grok-user-9", "OK")
         .await;
      let panel = pool.panel();
      assert_eq!(panel.attached, 1);
      let row = &panel.accounts[0];
      assert_eq!(row.attached_account_id, Some(4242));
      assert_eq!(row.attached_username, "scraper1");
      assert_eq!(row.grok_user_id, "grok-user-9");
      assert_eq!(row.cookie_count, 2);
      // A real handle links straight to the x.com profile.
      assert_eq!(row.profile_url.as_deref(), Some("https://x.com/scraper1"));
      // No cookie value leaks into the serialized panel row.
      let json = serde_json::to_string(&panel).unwrap();
      assert!(!json.contains("abc123"));

      assert!(pool.retry(id).await);
      assert_eq!(pool.panel().pending, 1);
      pool.mark_failed(id, "ERROR", "boom").await;
      assert_eq!(pool.panel().failed, 1);

      // A failed account exports its cookies as a browser-importable array,
      // with full metadata and both domain copies of the shared `sso` cookie.
      let (filename, export) = pool.export(id).unwrap();
      assert!(filename.starts_with("grok-") && filename.ends_with(".json"));
      let array = export.as_array().unwrap();
      assert!(array.iter().any(|c| {
         c["name"] == "sso" && c["domain"] == ".x.ai" && c["value"] == serde_json::json!(sso_value())
      }));
      assert!(array.iter().any(|c| c["name"] == "sso" && c["domain"] == ".grok.com"));
      assert!(array.iter().any(|c| c["name"] == "cf_clearance" && c["value"] == "abc123"));
      // Export objects carry the fields a browser importer needs.
      let sso = array.iter().find(|c| c["name"] == "sso").unwrap();
      assert_eq!(sso["path"], "/");
      assert_eq!(sso["secure"], true);
      assert!(sso.get("httpOnly").is_some() && sso.get("sameSite").is_some());

      assert!(pool.remove(id).await);
      assert_eq!(pool.panel().total, 0);
      assert!(pool.export(id).is_none());
   }

   fn sso_value() -> String {
      sso_for("sess-one")
   }

   #[tokio::test]
   async fn blocked_accounts_are_not_auto_retried_until_retry() {
      let pool = GrokPool::assemble(true, Arc::new(MemStore::default()));
      pool.import(&export("sess-blk")).await;
      let id = pool.attachable_ids(0)[0];
      pool.begin_attach(id).await.unwrap();

      // A terminal failure blocks the account instead of failing it.
      pool.mark_blocked(id, "ALREADY_LINKED_ON_GROK", "already linked").await;
      assert_eq!(pool.panel().blocked, 1);
      assert_eq!(pool.panel().failed, 0);
      // Blocked accounts are never auto-retried.
      assert!(pool.attachable_ids(0).is_empty());

      // A manual retry re-queues it and resets the attempt counter.
      assert!(pool.retry(id).await);
      assert_eq!(pool.panel().pending, 1);
      assert_eq!(pool.attachable_ids(0), vec![id]);
      assert_eq!(pool.get(id).unwrap().attempts, 0);

      // "No target" requeues without counting the attempt.
      pool.begin_attach(id).await.unwrap();
      assert_eq!(pool.get(id).unwrap().attempts, 1);
      pool.requeue(id).await;
      assert_eq!(pool.get(id).unwrap().attempts, 0);
      assert_eq!(pool.panel().pending, 1);
   }

   #[test]
   fn builds_profile_links_from_handle_or_id() {
      let base = GrokAccount {
         id:                  1,
         session_id:          String::new(),
         label:               String::new(),
         grok_user_id:        String::new(),
         cookies:             BTreeMap::new(),
         raw_cookies:         Vec::new(),
         status:              GrokStatus::Attached,
         attached_account_id: Some(7),
         attached_username:   String::new(),
         attached_x_user_id:  String::new(),
         last_status:         String::new(),
         last_error:          String::new(),
         attempts:            1,
         created_at:          0,
         updated_at:          0,
         attached_at:         None,
      };
      // A real @handle links straight to the profile.
      let mut handle = base.clone();
      handle.attached_username = "ayseyorulh7".to_owned();
      assert_eq!(handle.profile_url().as_deref(), Some("https://x.com/ayseyorulh7"));
      // A synthetic "x-<id>" username links by numeric id.
      let mut synthetic = base.clone();
      synthetic.attached_username = "x-2128497566840971264".to_owned();
      assert_eq!(
         synthetic.profile_url().as_deref(),
         Some("https://x.com/i/user/2128497566840971264")
      );
      // The JWT user id is used when the username is not a usable handle.
      let mut by_id = base.clone();
      by_id.attached_x_user_id = "999".to_owned();
      assert_eq!(by_id.profile_url().as_deref(), Some("https://x.com/i/user/999"));
      // No link until an account is attached.
      let mut pending = base;
      pending.attached_account_id = None;
      pending.attached_username = "handle".to_owned();
      assert_eq!(pending.profile_url(), None);
   }
}
