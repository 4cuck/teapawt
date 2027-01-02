//! PostgreSQL storage for the account inventory and the per-account cookie
//! jars.

use std::{
   collections::{
      BTreeMap,
      HashMap,
      HashSet,
   },
   env,
   fmt,
   io,
   sync::{
      Arc,
      Mutex as StdMutex,
      PoisonError,
      Weak,
   },
   time::{
      Duration,
      Instant,
   },
};

use serde::Serialize;
use serde_json::Value;
use tokio::{
   fs,
   sync::Mutex,
   time::{
      sleep,
      timeout,
   },
};
use tokio_postgres::{
   Client,
   Connection,
   NoTls,
   Socket,
   Transaction,
   tls::NoTlsStream,
   types::{
      IsNull,
      ToSql,
      Type,
      to_sql_checked,
   },
};

use crate::{
   attest_key::{
      self,
      TokenFacts,
   },
   error::{
      Error,
      Result,
   },
   types::{
      AccountPool,
      Attestation,
      Session,
      SessionKind,
      Signup,
   },
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const LOCK_KEY: i64 = 0x7465_6170_6163_6374;
const MIGRATION: &str = "legacy-v1";
const SEARCH: &str = "search";
const SEARCH_PASS: &str = "search-pass";
const RESERVE: &str = "reserve";
const SELLING: &str = "selling";
const SELLING_CLAIMED: &str = "selling_claimed";
const SELLING_SUSPENDED: &str = "selling-suspended";
const SELLING_SUSPENDED_CLAIMED: &str = "selling_suspended_claimed";
const SELLING_DEAD: &str = "selling_dead";
const SOLD: &str = "sold";
const AUTH: &str = "auth_token";
const CSRF: &str = "ct0";
const STATS_CACHE_TTL: Duration = Duration::from_secs(5);
/// How long one attempt to reopen the connection may take.
const REOPEN_PATIENCE: Duration = Duration::from_secs(5);
/// The wait before each attempt. It doubles after a failure, up to
/// [`REOPEN_WAIT_MAX`]: recovery from a crashed backend takes a few seconds,
/// and a server down for longer is then asked, with a line logged, that often.
const REOPEN_WAIT: Duration = Duration::from_secs(1);
const REOPEN_WAIT_MAX: Duration = Duration::from_secs(5);

const SCHEMA: &str = "\
   CREATE TABLE IF NOT EXISTS account_sessions (
      id bigint PRIMARY KEY,
      ordinal bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
      body jsonb NOT NULL
   );
   ALTER TABLE account_sessions ADD COLUMN IF NOT EXISTS imported_at bigint;
   ALTER TABLE account_sessions ADD COLUMN IF NOT EXISTS import_source text;
   ALTER TABLE account_sessions ADD COLUMN IF NOT EXISTS import_batch_id bigint;
   CREATE INDEX IF NOT EXISTS account_sessions_auth_token_idx
      ON account_sessions ((body->>'auth_token')) WHERE body->>'auth_token' <> '';
   CREATE INDEX IF NOT EXISTS account_sessions_batch_idx
      ON account_sessions (import_batch_id) WHERE import_batch_id IS NOT NULL;
   CREATE TABLE IF NOT EXISTS account_cookies (
      account_id bigint NOT NULL REFERENCES account_sessions(id) ON DELETE CASCADE,
      name text NOT NULL,
      value text NOT NULL,
      PRIMARY KEY (account_id, name)
   );
   CREATE TABLE IF NOT EXISTS account_attestations (
      account_id bigint PRIMARY KEY REFERENCES account_sessions(id) ON DELETE CASCADE,
      private_key text NOT NULL,
      token text NOT NULL,
      expires_at bigint NOT NULL
   );
   CREATE TABLE IF NOT EXISTS account_migrations (name text PRIMARY KEY);
   CREATE TABLE IF NOT EXISTS account_import_batches (
      id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
      imported_at bigint NOT NULL DEFAULT extract(epoch FROM now())::bigint,
      imported bigint NOT NULL,
      duplicates bigint NOT NULL,
      invalid bigint NOT NULL
   );
   ALTER TABLE account_import_batches ADD COLUMN IF NOT EXISTS pool text;
   ALTER TABLE account_import_batches ADD COLUMN IF NOT EXISTS source text;
   CREATE TABLE IF NOT EXISTS account_vault (
      account_id bigint PRIMARY KEY REFERENCES account_sessions(id) ON DELETE CASCADE,
      username text NOT NULL DEFAULT '',
      password text NOT NULL DEFAULT '',
      email text NOT NULL DEFAULT '',
      email_password text NOT NULL DEFAULT '',
      phone text NOT NULL DEFAULT '',
      user_id text NOT NULL DEFAULT '',
      oauth_token text NOT NULL DEFAULT '',
      oauth_secret text NOT NULL DEFAULT '',
      auth_token text NOT NULL DEFAULT '',
      ct0 text NOT NULL DEFAULT '',
      cookies jsonb NOT NULL DEFAULT '{}'::jsonb,
      extra jsonb NOT NULL DEFAULT '{}'::jsonb,
      updated_at bigint NOT NULL DEFAULT 0
   );";
const INSERT_ACCOUNT: &str = "INSERT INTO account_sessions (id, body) VALUES ($1, $2)";
const INSERT_IMPORTED_ACCOUNT: &str = "\
   INSERT INTO account_sessions (id, body, imported_at, import_source) VALUES ($1, $2, $3, $4)";
const FILL_IN_SIGNUP: &str = "\
   UPDATE account_sessions
   SET body = jsonb_set(body, '{signup}', coalesce(body->'signup', '{}'::jsonb) || $2::jsonb)
   WHERE body->>'oauth_token' = $1";
const SAVE_ATTESTATION: &str = "\
   INSERT INTO account_attestations (account_id, private_key, token, expires_at)
   VALUES ($1, $2, $3, $4)
   ON CONFLICT (account_id) DO UPDATE
   SET private_key = excluded.private_key, token = excluded.token, expires_at = excluded.expires_at";
/// Which of two keys the phone has now is told by which got its token last.
const IMPORT_ATTESTATION: &str = "\
   INSERT INTO account_attestations AS held (account_id, private_key, token, expires_at)
   VALUES ($1, $2, $3, $4)
   ON CONFLICT (account_id) DO UPDATE
   SET private_key = excluded.private_key, token = excluded.token, expires_at = excluded.expires_at
   WHERE held.expires_at < excluded.expires_at";
const INSERT_COOKIE: &str =
   "INSERT INTO account_cookies (account_id, name, value) VALUES ($1, $2, $3)";

/// A shared store handle. One connection is serialized across clones so a
/// transaction's statements cannot interleave with another operation.
#[derive(Clone)]
pub struct AccountStore {
   client:      Arc<Mutex<Client>>,
   stats_cache: Arc<StdMutex<CachedStats>>,
}

type CachedStats = Option<(Instant, Stats)>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub enum ContactFilter {
   #[default]
   Any,
   Email,
   Sms,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Stats {
   pub total:                     i64,
   pub search:                    i64,
   pub search_pass:               i64,
   pub view:                      i64,
   pub view_clean:                i64,
   pub view_pass:                 i64,
   pub reserve:                   i64,
   pub reserve_email:             i64,
   pub reserve_phone:             i64,
   pub selling:                   i64,
   pub selling_email:             i64,
   pub selling_phone:             i64,
   pub selling_suspended:         i64,
   pub selling_suspended_email:   i64,
   pub selling_suspended_phone:   i64,
   pub sold:                      i64,
   #[serde(skip)]
   pub selling_claimed:           i64,
   #[serde(skip)]
   pub selling_suspended_claimed: i64,
   #[serde(skip)]
   pub selling_dead:              i64,
   #[serde(skip)]
   pub selling_min_imported_at:   i64,
   #[serde(skip)]
   pub selling_max_imported_at:   i64,
   pub ct0_dead:                  i64,
   pub rejected:                  i64,
}

impl Stats {
   /// Total rows belonging to operational scraping pools (excluding `reserve`,
   /// `selling`, `selling-suspended`, `selling_*claimed`, `selling_dead`, and `sold`).
   #[must_use]
   pub const fn operational_total(self) -> i64 {
      self.total
         - self.reserve
         - self.selling
         - self.selling_suspended
         - self.selling_claimed
         - self.selling_suspended_claimed
         - self.selling_dead
         - self.sold
   }

   /// Raw age/rest window string (e.g. `0m-11h`) for accounts currently in
   /// `selling` / `selling-suspended`.
   #[must_use]
   pub fn selling_age_window(self, now_secs: i64) -> String {
      if self.selling_min_imported_at <= 0 || self.selling_max_imported_at <= 0 {
         return "0-24h".to_owned();
      }
      let newest_age = (now_secs - self.selling_max_imported_at).max(0);
      let oldest_age = (now_secs - self.selling_min_imported_at).max(newest_age);
      let fmt_dur = |secs: i64| -> String {
         let mins = secs / 60;
         let hours = secs / 3600;
         let days = secs / 86_400;
         if days >= 2 {
            format!("{days}d")
         } else if hours >= 1 {
            format!("{hours}h")
         } else if mins >= 1 {
            format!("{mins}m")
         } else {
            "0m".to_owned()
         }
      };
      let lo = fmt_dur(newest_age);
      let hi = fmt_dur(oldest_age);
      if lo == hi { hi } else { format!("{lo}-{hi}") }
   }

   /// Human-readable rest/age window for accounts currently in `selling` /
   /// `selling-suspended`, formatted cleanly in English and Russian.
   #[must_use]
   pub fn selling_age_summary(self, now_secs: i64) -> String {
      let win = self.selling_age_window(now_secs);
      format!("Newly created ({win}) / Свежерег (отлега {win})")
   }
}

/// Complete credential & signup bundle preserved for `reserve` and `selling`
/// accounts (never loaded into operational `SessionPool` rotation).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct VaultRecord {
   pub account_id:     i64,
   pub username:       String,
   pub password:       String,
   pub email:          String,
   pub email_password: String,
   pub phone:          String,
   pub user_id:        String,
   pub oauth_token:    String,
   pub oauth_secret:   String,
   pub auth_token:     String,
   pub ct0:            String,
   pub cookies:        BTreeMap<String, String>,
   pub extra:          Value,
}

impl VaultRecord {
   /// All cookies held for this account, including `auth_token` and `ct0` when present.
   #[must_use]
   pub fn merged_cookies(&self) -> BTreeMap<String, String> {
      let mut out = self.cookies.clone();
      if !self.auth_token.is_empty() {
         out.insert(AUTH.to_owned(), self.auth_token.clone());
      }
      if !self.ct0.is_empty() {
         out.insert(CSRF.to_owned(), self.ct0.clone());
      }
      out
   }

   /// Standard semicolon-separated HTTP `Cookie` string of all captured cookies.
   #[must_use]
   pub fn cookies_header(&self) -> String {
      self
         .merged_cookies()
         .into_iter()
         .filter(|(k, v)| !k.is_empty() && !v.is_empty())
         .map(|(k, v)| {
            let clean_k = k.replace([';', '\r', '\n'], "");
            let clean_v = v.replace([';', '\r', '\n'], "");
            format!("{clean_k}={clean_v}")
         })
         .collect::<Vec<_>>()
         .join("; ")
   }

   /// Android User-Agent captured for this account, if present.
   #[must_use]
   pub fn user_agent(&self) -> &str {
      self
         .extra
         .get("user_agent")
         .and_then(Value::as_str)
         .or_else(|| {
            self.extra
               .pointer("/request_details/user_agent")
               .and_then(Value::as_str)
         })
         .unwrap_or("")
   }

   /// Optional request/device metadata safe to hand to buyers (explicitly
   /// excluding any Castle, keybox, attestation, prelude, seed, or proxy info).
   #[must_use]
   pub fn buyer_details(&self) -> Value {
      if let Some(rd) = self.extra.get("request_details")
         && rd.is_object()
      {
         return rd.clone();
      }
      let mut safe = serde_json::Map::new();
      if let Some(obj) = self.extra.as_object() {
         for key in [
            "method",
            "user_agent",
            "device_model",
            "client_uuid",
            "device_id",
            "created_at",
         ] {
            if let Some(val) = obj.get(key) {
               safe.insert(key.to_owned(), val.clone());
            }
         }
      }
      Value::Object(safe)
   }

   /// Documented colon-delimited single-line export format shown on `/accounts`:
   /// `username:password:email:email_password:phone:user_id:oauth_token:oauth_secret:auth_token:ct0:user_agent:cookies`
   #[must_use]
   pub fn format_export_line(&self) -> String {
      let clean = |s: &str| s.replace(['\r', '\n'], " ");
      let clean_ua = self.user_agent().replace([':', '\r', '\n'], " ");
      let cookies = self.cookies_header();
      [
         clean(&self.username),
         clean(&self.password),
         clean(&self.email),
         clean(&self.email_password),
         clean(&self.phone),
         clean(&self.user_id),
         clean(&self.oauth_token),
         clean(&self.oauth_secret),
         clean(&self.auth_token),
         clean(&self.ct0),
         clean_ua,
         clean(&cookies),
      ]
      .join(":")
   }
}

/// One candidate claimed atomically from the `selling` pool for pre-sale
/// verification and delivery.
#[derive(Debug, Clone)]
pub struct SellingCandidate {
   pub session:     Session,
   pub cookies:     BTreeMap<String, String>,
   pub attestation: Option<Attestation>,
   pub vault:       VaultRecord,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountIdentity {
   pub id:       i64,
   pub username: String,
   pub kind:     SessionKind,
   pub pool:     String,
}

/// An account newly in the store, for the auto-buy page to list and link to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecentAccount {
   pub id:       i64,
   pub username: String,
   pub kind:     SessionKind,
   pub pool:     String,
   /// A `ct0` is stored, so the cookie export and search both work.
   pub has_ct0:  bool,
}

/// Stored import record for `/admin/stats/recent`, joined with live runtime
/// state at render time. Never carries raw secret cookie values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportedAccountRecord {
   pub id:              i64,
   pub ordinal:         i64,
   pub username:        String,
   pub kind:            SessionKind,
   pub stored_pool:     String,
   pub demoted_from:    String,
   pub has_auth_token:  bool,
   pub has_ct0:         bool,
   pub imported_at:     Option<i64>,
   pub import_source:   Option<String>,
   pub import_batch_id: Option<i64>,
}

/// One recorded batch from `account_import_batches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportBatchRecord {
   pub id:          i64,
   pub imported_at: i64,
   pub imported:    usize,
   pub duplicates:  usize,
   pub invalid:     usize,
   pub pool:        Option<String>,
   pub source:      Option<String>,
}

/// Rolling import volume across recent windows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ImportVelocity {
   pub added_24h:   i64,
   pub added_7d:    i64,
   pub added_30d:   i64,
   pub batches_24h: i64,
   pub batches_7d:  i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ImportSummary {
   pub imported:   usize,
   pub duplicates: usize,
   pub invalid:    usize,
}

type CookieJar = BTreeMap<String, String>;
type Cookies = HashMap<i64, CookieJar>;

fn store_error(message: &str) -> Error {
   Error::Internal(message.to_owned())
}

fn count_to_db(count: usize) -> Result<i64> {
   i64::try_from(count).map_err(|_| store_error("import batch count out of range"))
}

#[allow(
   dead_code,
   reason = "the standalone import CLI does not serve the stats dashboard"
)]
fn parse_batch_record(row: tokio_postgres::Row) -> Result<ImportBatchRecord> {
   let count = |index| -> Result<usize> {
      let value: i64 = row.try_get(index).map_err(db_error)?;
      usize::try_from(value).map_err(|_| store_error("invalid import batch count"))
   };
   Ok(ImportBatchRecord {
      id:          row.try_get(0).map_err(db_error)?,
      imported_at: row.try_get(1).map_err(db_error)?,
      imported:    count(2)?,
      duplicates:  count(3)?,
      invalid:     count(4)?,
      pool:        row.try_get(5).map_err(db_error)?,
      source:      row.try_get(6).map_err(db_error)?,
   })
}

fn db_error(_: tokio_postgres::Error) -> Error {
   store_error("account database operation failed")
}

// tokio-postgres prints bound parameters with Debug when debug logging is on.
// Never pass a credential, its container, or a cookie value unwrapped.
pub(crate) struct Secret<T>(pub(crate) T);

impl<T> fmt::Debug for Secret<T> {
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      f.write_str("[redacted]")
   }
}

impl<T: ToSql> ToSql for Secret<T> {
   fn to_sql(
      &self,
      ty: &Type,
      out: &mut bytes::BytesMut,
   ) -> std::result::Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
      self.0.to_sql(ty, out)
   }

   fn accepts(ty: &Type) -> bool {
      T::accepts(ty)
   }

   to_sql_checked!();
}

async fn lock(tx: &Transaction<'_>) -> Result<()> {
   tx.query_one("SELECT pg_advisory_xact_lock($1)", &[&LOCK_KEY])
      .await
      .map_err(db_error)?;
   Ok(())
}

async fn import_attestation(tx: &Transaction<'_>, id: i64, held: &Attestation) -> Result<()> {
   tx.execute(IMPORT_ATTESTATION, &[
      &id,
      &Secret(&held.private_key),
      &Secret(&held.token),
      &held.expires_at,
   ])
   .await
   .map(drop)
   .map_err(db_error)
}

async fn migrated(client: &impl tokio_postgres::GenericClient) -> Result<bool> {
   client
      .query_opt("SELECT 1 FROM account_migrations WHERE name = $1", &[
         &MIGRATION,
      ])
      .await
      .map(|row| row.is_some())
      .map_err(db_error)
}

async fn require_migration(client: &impl tokio_postgres::GenericClient) -> Result<()> {
   if !migrated(client).await? {
      return Err(store_error(
         "account database legacy migration is not complete",
      ));
   }
   Ok(())
}

/// Drive `connection`, and open another each time the server closes the one
/// in use. Ends once the store is dropped.
///
/// A restart closes every session, and so does the recovery that follows one
/// crashed backend. The client left behind fails each operation from then on:
/// after one such recovery the fresh ct0s and the cookie jars were retried
/// against it, and none was stored, until this process was restarted as well.
async fn keep_open(
   url: String,
   client: Weak<Mutex<Client>>,
   mut connection: Connection<Socket, NoTlsStream>,
) {
   loop {
      if connection.await.is_err() {
         tracing::warn!("account database connection closed");
      }
      let Some((reopened, next)) = reopen(&url, &client).await else {
         return;
      };
      let Some(store) = client.upgrade() else {
         return;
      };
      *store.lock().await = reopened;
      tracing::info!("account database connection reopened");
      connection = next;
   }
}

/// Ask for a connection until the server gives one. `None` once the store is
/// dropped: that closes its connection too, and leaves nothing to use another.
///
/// Every attempt waits first. A server that has just closed its sessions is
/// still restarting, and one that closes each new session at once would
/// otherwise be reconnected to without pause.
async fn reopen(
   url: &str,
   client: &Weak<Mutex<Client>>,
) -> Option<(Client, Connection<Socket, NoTlsStream>)> {
   let mut wait = REOPEN_WAIT;
   while client.strong_count() > 0 {
      sleep(wait).await;
      if let Ok(Ok(opened)) = timeout(REOPEN_PATIENCE, tokio_postgres::connect(url, NoTls)).await {
         return Some(opened);
      }
      tracing::warn!("account database connection not reopened");
      wait = (wait * 2).min(REOPEN_WAIT_MAX);
   }
   None
}

impl AccountStore {
   pub async fn connect() -> Result<Self> {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await.map_err(|_| {
         Error::InvalidConfig("could not connect to the account database".to_owned())
      })?;
      let store = Self {
         client:      Arc::new(Mutex::new(client)),
         stats_cache: Arc::default(),
      };
      tokio::spawn(keep_open(url, Arc::downgrade(&store.client), connection));
      store.create_schema().await?;
      Ok(store)
   }

   async fn create_schema(&self) -> Result<()> {
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      tx.batch_execute(SCHEMA).await.map_err(db_error)?;
      tx.commit().await.map_err(db_error)
   }

   fn invalidate_stats_cache(&self) {
      *self
         .stats_cache
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
   }

   pub async fn load(&self) -> Result<Vec<Session>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let rows = client
         .query("SELECT id, body FROM account_sessions ORDER BY ordinal", &[
         ])
         .await
         .map_err(db_error)?;
      rows
         .into_iter()
         .map(|row| {
            let mut session = serde_json::from_value::<Session>(row.try_get(1).map_err(db_error)?)
               .map_err(|_| store_error("account database contains an unreadable session"))?;
            session.id = row.try_get(0).map_err(db_error)?;
            Ok(session)
         })
         .collect()
   }

   /// Load only operational scraping sessions (`view`, `view-pass`, `search`,
   /// `search-pass`), strictly excluding `reserve`, `selling`,
   /// `selling_claimed`, `selling_dead`, and `sold` so untouched/storefront
   /// accounts never enter `SessionPool` rotation.
   pub async fn load_operational(&self) -> Result<Vec<Session>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let rows = client
         .query(
            "SELECT id, body FROM account_sessions
             WHERE lower(COALESCE(body->>'pool', '')) NOT IN ('reserve', 'selling', \
             'selling_claimed', 'selling-suspended', 'selling_suspended_claimed', 'selling_dead', 'sold')
             ORDER BY ordinal",
            &[],
         )
         .await
         .map_err(db_error)?;
      rows
         .into_iter()
         .map(|row| {
            let mut session = serde_json::from_value::<Session>(row.try_get(1).map_err(db_error)?)
               .map_err(|_| store_error("account database contains an unreadable session"))?;
            session.id = row.try_get(0).map_err(db_error)?;
            Ok(session)
         })
         .collect()
   }

   pub async fn load_cookies(&self) -> Result<HashMap<i64, BTreeMap<String, String>>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let rows = client
         .query("SELECT account_id, name, value FROM account_cookies", &[])
         .await
         .map_err(db_error)?;
      let mut cookies = Cookies::new();
      for row in rows {
         let name: String = row.try_get(1).map_err(db_error)?;
         if !session_cookie(&name) {
            cookies
               .entry(row.try_get(0).map_err(db_error)?)
               .or_default()
               .insert(name, row.try_get(2).map_err(db_error)?);
         }
      }
      Ok(cookies)
   }

   /// Replace the jar for each supplied account. An empty jar clears its
   /// cookies; omitted accounts (including newly imported ones) are untouched.
   pub async fn save_cookies(
      &self,
      cookies: &HashMap<i64, BTreeMap<String, String>>,
   ) -> Result<()> {
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      let delete = tx
         .prepare("DELETE FROM account_cookies WHERE account_id = $1")
         .await
         .map_err(db_error)?;
      let insert = tx.prepare(INSERT_COOKIE).await.map_err(db_error)?;
      for (id, jar) in cookies {
         tx.execute(&delete, &[id]).await.map_err(db_error)?;
         for (name, value) in jar.iter().filter(|(name, _)| !session_cookie(name)) {
            tx.execute(&insert, &[id, name, &Secret(value)])
               .await
               .map_err(db_error)?;
         }
      }
      tx.commit().await.map_err(db_error)
   }

   /// The key an account's phone enrolled, and the last token it was given.
   pub async fn attestation(&self, id: i64) -> Result<Option<Attestation>> {
      let row = self
         .client
         .lock()
         .await
         .query_opt(
            "SELECT private_key, token, expires_at FROM account_attestations WHERE account_id = $1",
            &[&id],
         )
         .await
         .map_err(db_error)?;
      row.map(|row| {
         Ok(Attestation {
            private_key: row.try_get(0).map_err(db_error)?,
            token:       row.try_get(1).map_err(db_error)?,
            expires_at:  row.try_get(2).map_err(db_error)?,
         })
      })
      .transpose()
   }

   /// Keep the key and token an account's phone has now, or that it has none.
   pub async fn save_attestation(&self, id: i64, held: Option<&Attestation>) -> Result<()> {
      let client = self.client.lock().await;
      let saved = match held {
         Some(held) => {
            client
               .execute(SAVE_ATTESTATION, &[
                  &id,
                  &Secret(&held.private_key),
                  &Secret(&held.token),
                  &held.expires_at,
               ])
               .await
         },
         None => {
            client
               .execute("DELETE FROM account_attestations WHERE account_id = $1", &[&id])
               .await
         },
      };
      saved.map(drop).map_err(db_error)
   }

   pub async fn demote(&self, id: i64) -> Result<()> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      client
         .execute(
            "UPDATE account_sessions
          SET body = body || jsonb_build_object('pool', '', 'demoted_from', lower(body->>'pool'))
          WHERE id = $1 AND lower(body->>'pool') IN ('search', 'search-pass')",
            &[&id],
         )
         .await
         .map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(())
   }

   /// The active pool this account was imported for (or demoted from).
   ///
   /// Read from the store rather than the live slot, because the slot's limits
   /// are what a probe is trying to correct.
   pub async fn origin_pool(&self, id: i64) -> AccountPool {
      let client = self.client.lock().await;
      let Ok(Some(row)) = client
         .query_opt(
            "SELECT lower(COALESCE(body->>'pool', '')), lower(COALESCE(body->>'demoted_from', ''))
          FROM account_sessions
          WHERE id = $1",
            &[&id],
         )
         .await
      else {
         return AccountPool::View;
      };
      let pool: String = row.try_get(0).unwrap_or_default();
      let demoted_from: String = row.try_get(1).unwrap_or_default();
      if pool == SEARCH_PASS {
         AccountPool::SearchPass
      } else if pool == SEARCH {
         AccountPool::Search
      } else if pool == "view-pass" {
         AccountPool::ViewPass
      } else if pool == RESERVE {
         AccountPool::Reserve
      } else if pool == SELLING || pool == SELLING_CLAIMED {
         AccountPool::Selling
      } else if pool == SELLING_SUSPENDED || pool == SELLING_SUSPENDED_CLAIMED {
         AccountPool::SellingSuspended
      } else if pool == SOLD {
         AccountPool::Sold
      } else if demoted_from == SEARCH_PASS {
         AccountPool::SearchPass
      } else if demoted_from == SEARCH {
         AccountPool::Search
      } else {
         AccountPool::View
      }
   }

   /// Explicitly assign an account to `pool`, clearing any demotion marker.
   pub async fn set_pool(&self, id: i64, pool: AccountPool) -> Result<()> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let stored = pool.stored();
      client
         .execute(
            "UPDATE account_sessions
          SET body = (body - 'demoted_from') || jsonb_build_object('pool', $2::text)
          WHERE id = $1",
            &[&id, &stored],
         )
         .await
         .map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(())
   }

   /// Explicitly assign a batch of accounts to `pool`, clearing any demotion
   /// markers in a single statement.
   pub async fn set_pool_batch(&self, ids: &[i64], pool: AccountPool) -> Result<usize> {
      if ids.is_empty() {
         return Ok(0);
      }
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let stored = pool.stored();
      let updated = client
         .execute(
            "UPDATE account_sessions
          SET body = (body - 'demoted_from') || jsonb_build_object('pool', $2::text)
          WHERE id = ANY($1)",
            &[&ids, &stored],
         )
         .await
         .map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(usize::try_from(updated).unwrap_or(usize::MAX))
   }

   pub async fn save_ct0(&self, updates: &[(i64, String)]) -> Result<()> {
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      let update = tx
         .prepare(
            "UPDATE account_sessions SET body = jsonb_set(body, '{ct0}', to_jsonb($2::text)) \
             WHERE id = $1",
         )
         .await
         .map_err(db_error)?;
      for (id, ct0) in updates {
         tx.execute(&update, &[id, &Secret(ct0)])
            .await
            .map_err(db_error)?;
      }
      tx.commit().await.map_err(db_error)
   }

   pub async fn import_text(&self, text: &str, pool: AccountPool) -> Result<ImportSummary> {
      self.import_text_with_source(text, pool, "import").await
   }

   pub async fn import_text_with_source(
      &self,
      text: &str,
      pool: AccountPool,
      source: &str,
   ) -> Result<ImportSummary> {
      let (accounts, mut summary) = parse_import_with_vault(text);
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      let imported_at: i64 = tx
         .query_one("SELECT extract(epoch FROM now())::bigint", &[])
         .await
         .map_err(db_error)?
         .try_get(0)
         .map_err(db_error)?;
      let source_label = {
         let trimmed = source.trim();
         if trimmed.is_empty() {
            "import"
         } else {
            trimmed
         }
      };
      let mut inserted_ids = Vec::with_capacity(accounts.len());
      if !accounts.is_empty() {
         let mut max_id = max_existing_id(&tx).await?;
         let exists = tx
            .prepare(
               "SELECT id FROM account_sessions WHERE body->>'auth_token' <> '' AND \
                body->>'auth_token' = $1 LIMIT 1",
            )
            .await
            .map_err(db_error)?;
         // An account created as the app has no `auth_token` to be told by.
         let exists_by_oauth = tx
            .prepare(
               "SELECT id FROM account_sessions WHERE body->>'oauth_token' <> '' AND \
                body->>'oauth_token' = $1 LIMIT 1",
            )
            .await
            .map_err(db_error)?;
         let insert_account = tx.prepare(INSERT_IMPORTED_ACCOUNT).await.map_err(db_error)?;
         let insert_cookie = tx.prepare(INSERT_COOKIE).await.map_err(db_error)?;
         let pool_name = pool.stored();
         for (mut session, jar, vault_opt) in accounts {
            let (known, credential) = if session.auth_token.is_empty() {
               (&exists_by_oauth, &session.oauth_token)
            } else {
               (&exists, &session.auth_token)
            };
            if let Some(stored) = tx
               .query_opt(known, &[&Secret(credential)])
               .await
               .map_err(db_error)?
            {
               let existing_id: i64 = stored.try_get(0).map_err(db_error)?;
               // What a record says of the signup that the stored one does
               // not, as when the account was imported before it was kept.
               if let Some(signup) = &session.signup {
                  let details = serde_json::to_value(signup)
                     .map_err(|_| store_error("could not encode a signup"))?;
                  tx.execute(FILL_IN_SIGNUP, &[
                     &Secret(&session.oauth_token),
                     &Secret(details),
                  ])
                  .await
                  .map_err(db_error)?;
                  if let Some(held) = &session.attestation {
                     import_attestation(&tx, existing_id, held).await?;
                  }
               }
               if let Some(vault) = vault_opt {
                  upsert_vault(&tx, existing_id, &vault, imported_at).await?;
               }
               summary.duplicates += 1;
               continue;
            }
            max_id = max_id
               .checked_add(1)
               .ok_or_else(|| store_error("account IDs are exhausted"))?;
            session.id = max_id;
            if !pool_name.is_empty() {
               pool_name.clone_into(&mut session.pool);
            }
            let body = session_body(&session)?;
            tx.execute(&insert_account, &[
               &session.id,
               &Secret(body),
               &imported_at,
               &source_label,
            ])
            .await
            .map_err(db_error)?;
            if let Some(held) = &session.attestation {
               import_attestation(&tx, session.id, held).await?;
            }
            for (name, value) in &jar {
               tx.execute(&insert_cookie, &[&session.id, name, &Secret(value)])
                  .await
                  .map_err(db_error)?;
            }
            if let Some(vault) = vault_opt {
               upsert_vault(&tx, session.id, &vault, imported_at).await?;
            }
            inserted_ids.push(session.id);
            summary.imported += 1;
         }
      }
      if source_label != "autoreg" {
         let imported = count_to_db(summary.imported)?;
         let duplicates = count_to_db(summary.duplicates)?;
         let invalid = count_to_db(summary.invalid)?;
         let batch_pool = pool.as_str();
         let batch_id: i64 = tx
            .query_one(
               "INSERT INTO account_import_batches \
                (imported_at, imported, duplicates, invalid, pool, source) \
                VALUES ($1, $2, $3, $4, $5, $6) RETURNING id",
               &[
                  &imported_at,
                  &imported,
                  &duplicates,
                  &invalid,
                  &batch_pool,
                  &source_label,
               ],
            )
            .await
            .map_err(db_error)?
            .try_get(0)
            .map_err(db_error)?;
         if !inserted_ids.is_empty() {
            tx.execute(
               "UPDATE account_sessions SET import_batch_id = $1 WHERE id = ANY($2)",
               &[&batch_id, &inserted_ids],
            )
            .await
            .map_err(db_error)?;
         }
      }
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(summary)
   }

   #[allow(
      dead_code,
      reason = "the standalone import CLI does not display recent batches"
   )]
   pub async fn recent_import_batches(&self) -> Result<Vec<(i64, ImportSummary)>> {
      let client = self.client.lock().await;
      client
         .query(
            "SELECT imported_at, imported, duplicates, invalid FROM account_import_batches \
             WHERE coalesce(source, '') <> 'autoreg' ORDER BY id DESC LIMIT 10",
            &[],
         )
         .await
         .map_err(db_error)?
         .into_iter()
         .map(|row| {
            let count = |index| -> Result<usize> {
               let value: i64 = row.try_get(index).map_err(db_error)?;
               usize::try_from(value).map_err(|_| store_error("invalid import batch count"))
            };
            Ok((row.try_get(0).map_err(db_error)?, ImportSummary {
               imported:   count(1)?,
               duplicates: count(2)?,
               invalid:    count(3)?,
            }))
         })
         .collect()
   }

   #[allow(dead_code, reason = "explicit offline CLI operation")]
   pub async fn restore_batch_to_search(&self, text: &str) -> Result<usize> {
      let (accounts, summary) = parse_import(text);
      if accounts.is_empty() || summary.invalid != 0 || summary.duplicates != 0 {
         return Err(store_error(
            "restore requires a complete, unique account batch",
         ));
      }
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      let mut restored = 0;
      for (account, _) in accounts {
         let matched = tx
            .query(
               "SELECT id FROM account_sessions WHERE body->>'auth_token' = $1",
               &[&Secret(&account.auth_token)],
            )
            .await
            .map_err(db_error)?;
         let [row] = matched.as_slice() else {
            return Err(store_error(
               "restore batch must match exactly one stored row per account",
            ));
         };
         let id: i64 = row.try_get(0).map_err(db_error)?;
         let moved = tx
            .execute(
               "UPDATE account_sessions SET body = (body - 'demoted_from') || \
                '{\"pool\":\"search\"}'::jsonb WHERE id = $1 AND (coalesce(lower(body->>'pool'), \
                '') <> 'search' OR body ? 'demoted_from')",
               &[&id],
            )
            .await
            .map_err(db_error)?;
         if moved != 0 {
            tx.execute(
               "UPDATE session_limits SET body = ((body #- \
                '{refused_ops,SearchTimeline}'::text[]) - 'search_404_at'::text) || \
                '{\"search_banned\":false,\"search_only\":true,\"suspended\":false,\"retired\":\
                false,\"demoted_from_search\":false}'::jsonb WHERE id = $1",
               &[&id],
            )
            .await
            .map_err(db_error)?;
            restored += 1;
         }
      }
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(restored)
   }

   /// Account names are public operational metadata, not credential material.
   pub async fn identities(&self, ids: &[i64]) -> Result<HashMap<i64, AccountIdentity>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let rows = client
         .query(
            "SELECT id, coalesce(body->>'username', ''), body->>'kind', coalesce(body->>'pool', \
             '')
          FROM account_sessions WHERE id = ANY($1)",
            &[&ids],
         )
         .await
         .map_err(db_error)?;
      rows
         .into_iter()
         .map(|row| {
            let id = row.try_get(0).map_err(db_error)?;
            Ok((id, AccountIdentity {
               id,
               username: row.try_get(1).map_err(db_error)?,
               kind: row
                  .try_get::<_, Option<String>>(2)
                  .map_err(db_error)?
                  .and_then(|kind| serde_json::from_value(Value::String(kind)).ok())
                  .unwrap_or(SessionKind::Cookie),
               pool: row.try_get(3).map_err(db_error)?,
            }))
         })
         .collect()
   }

   /// The accounts most recently added to the store, newest first. The
   /// `ordinal` column is a serial, so this is reverse import order whatever
   /// the ids are.
   pub async fn recent_accounts(&self, limit: i64) -> Result<Vec<RecentAccount>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let rows = client
         .query(
            "SELECT id, coalesce(body->>'username', ''), body->>'kind', coalesce(body->>'pool', \
             ''), coalesce(body->>'ct0', '') <> ''
          FROM account_sessions ORDER BY ordinal DESC LIMIT $1",
            &[&limit.clamp(1, 200)],
         )
         .await
         .map_err(db_error)?;
      rows
         .into_iter()
         .map(|row| {
            Ok(RecentAccount {
               id:       row.try_get(0).map_err(db_error)?,
               username: row.try_get(1).map_err(db_error)?,
               kind:     row
                  .try_get::<_, Option<String>>(2)
                  .map_err(db_error)?
                  .and_then(|kind| serde_json::from_value(Value::String(kind)).ok())
                  .unwrap_or(SessionKind::Cookie),
               pool:     row.try_get(3).map_err(db_error)?,
               has_ct0:  row.try_get(4).map_err(db_error)?,
            })
         })
         .collect()
   }

   /// Metadata for the most recently imported accounts (newest first), or all
   /// accounts belonging to a specific `batch_id`. Never returns credentials.
   #[allow(
      dead_code,
      reason = "the standalone import CLI does not serve the stats dashboard"
   )]
   pub async fn recent_imported_accounts(
      &self,
      limit: Option<i64>,
      batch_id: Option<i64>,
   ) -> Result<Vec<ImportedAccountRecord>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let rows = if let Some(batch) = batch_id {
         client
            .query(
               "SELECT id, ordinal, coalesce(body->>'username', ''), body->>'kind', \
                coalesce(body->>'pool', ''), coalesce(body->>'demoted_from', ''), \
                coalesce(body->>'auth_token', '') <> '', coalesce(body->>'ct0', '') <> '', \
                imported_at, import_source, import_batch_id
                FROM account_sessions
                WHERE import_batch_id = $1
                ORDER BY ordinal DESC",
               &[&batch],
            )
            .await
            .map_err(db_error)?
      } else if let Some(max_rows) = limit {
         let clamped = max_rows.clamp(1, 100_000);
         client
            .query(
               "SELECT id, ordinal, coalesce(body->>'username', ''), body->>'kind', \
                coalesce(body->>'pool', ''), coalesce(body->>'demoted_from', ''), \
                coalesce(body->>'auth_token', '') <> '', coalesce(body->>'ct0', '') <> '', \
                imported_at, import_source, import_batch_id
                FROM account_sessions
                ORDER BY ordinal DESC
                LIMIT $1",
               &[&clamped],
            )
            .await
            .map_err(db_error)?
      } else {
         client
            .query(
               "SELECT id, ordinal, coalesce(body->>'username', ''), body->>'kind', \
                coalesce(body->>'pool', ''), coalesce(body->>'demoted_from', ''), \
                coalesce(body->>'auth_token', '') <> '', coalesce(body->>'ct0', '') <> '', \
                imported_at, import_source, import_batch_id
                FROM account_sessions
                ORDER BY ordinal DESC",
               &[],
            )
            .await
            .map_err(db_error)?
      };
      rows
         .into_iter()
         .map(|row| {
            Ok(ImportedAccountRecord {
               id:              row.try_get(0).map_err(db_error)?,
               ordinal:         row.try_get(1).map_err(db_error)?,
               username:        row.try_get(2).map_err(db_error)?,
               kind:            row
                  .try_get::<_, Option<String>>(3)
                  .map_err(db_error)?
                  .and_then(|kind| serde_json::from_value(Value::String(kind)).ok())
                  .unwrap_or(SessionKind::Cookie),
               stored_pool:     row.try_get(4).map_err(db_error)?,
               demoted_from:    row.try_get(5).map_err(db_error)?,
               has_auth_token:  row.try_get(6).map_err(db_error)?,
               has_ct0:         row.try_get(7).map_err(db_error)?,
               imported_at:     row.try_get(8).map_err(db_error)?,
               import_source:   row.try_get(9).map_err(db_error)?,
               import_batch_id: row.try_get(10).map_err(db_error)?,
            })
         })
         .collect()
   }

   /// Recent batches from `account_import_batches` with optional pool and
   /// source metadata, newest first.
   #[allow(
      dead_code,
      reason = "the standalone import CLI does not serve the stats dashboard"
   )]
   pub async fn recent_import_batch_records(&self, limit: i64) -> Result<Vec<ImportBatchRecord>> {
      let client = self.client.lock().await;
      let rows = client
         .query(
            "SELECT id, imported_at, imported, duplicates, invalid, pool, source
             FROM account_import_batches
             ORDER BY id DESC
             LIMIT $1",
            &[&limit.clamp(1, 100)],
         )
         .await
         .map_err(db_error)?;
      rows.into_iter().map(parse_batch_record).collect()
   }

   /// Look up a single batch from `account_import_batches` by ID.
   #[allow(
      dead_code,
      reason = "the standalone import CLI does not serve the stats dashboard"
   )]
   pub async fn import_batch_record(&self, batch_id: i64) -> Result<Option<ImportBatchRecord>> {
      let client = self.client.lock().await;
      let row = client
         .query_opt(
            "SELECT id, imported_at, imported, duplicates, invalid, pool, source
             FROM account_import_batches
             WHERE id = $1",
            &[&batch_id],
         )
         .await
         .map_err(db_error)?;
      row.map(parse_batch_record).transpose()
   }

   /// Account IDs belonging to each supplied batch ID.
   #[allow(
      dead_code,
      reason = "the standalone import CLI does not serve the stats dashboard"
   )]
   pub async fn batch_account_ids(&self, batch_ids: &[i64]) -> Result<HashMap<i64, Vec<i64>>> {
      let by_batch = self.batch_account_pools(batch_ids).await?;
      Ok(by_batch
         .into_iter()
         .map(|(batch_id, rows)| {
            (
               batch_id,
               rows.into_iter().map(|(account_id, _)| account_id).collect(),
            )
         })
         .collect())
   }

   /// Account IDs and stored `body->>'pool'` values belonging to each supplied
   /// batch ID.
   #[allow(
      dead_code,
      reason = "the standalone import CLI does not serve the stats dashboard"
   )]
   pub async fn batch_account_pools(
      &self,
      batch_ids: &[i64],
   ) -> Result<HashMap<i64, Vec<(i64, String)>>> {
      if batch_ids.is_empty() {
         return Ok(HashMap::new());
      }
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let rows = client
         .query(
            "SELECT import_batch_id, id, coalesce(body->>'pool', '')
             FROM account_sessions
             WHERE import_batch_id = ANY($1)
             ORDER BY ordinal DESC",
            &[&batch_ids],
         )
         .await
         .map_err(db_error)?;
      let mut by_batch: HashMap<i64, Vec<(i64, String)>> = HashMap::new();
      for row in rows {
         let batch_id: i64 = row.try_get(0).map_err(db_error)?;
         let account_id: i64 = row.try_get(1).map_err(db_error)?;
         let stored_pool: String = row.try_get(2).map_err(db_error)?;
         by_batch
            .entry(batch_id)
            .or_default()
            .push((account_id, stored_pool));
      }
      Ok(by_batch)
   }

   /// Rolling import counts over the last 24h, 7d, and 30d.
   #[allow(
      dead_code,
      reason = "the standalone import CLI does not serve the stats dashboard"
   )]
   pub async fn import_velocity(&self, now_unix: i64) -> Result<ImportVelocity> {
      let client = self.client.lock().await;
      let day_cutoff = now_unix.saturating_sub(86_400);
      let week_cutoff = now_unix.saturating_sub(7 * 86_400);
      let month_cutoff = now_unix.saturating_sub(30 * 86_400);
      let row = client
         .query_one(
            "SELECT
                coalesce(sum(imported) FILTER (WHERE imported_at >= $1), 0)::bigint,
                coalesce(sum(imported) FILTER (WHERE imported_at >= $2), 0)::bigint,
                coalesce(sum(imported) FILTER (WHERE imported_at >= $3), 0)::bigint,
                count(*) FILTER (WHERE imported_at >= $1 AND imported > 0),
                count(*) FILTER (WHERE imported_at >= $2 AND imported > 0)
             FROM account_import_batches",
            &[&day_cutoff, &week_cutoff, &month_cutoff],
         )
         .await
         .map_err(db_error)?;
      Ok(ImportVelocity {
         added_24h:   row.try_get(0).map_err(db_error)?,
         added_7d:    row.try_get(1).map_err(db_error)?,
         added_30d:   row.try_get(2).map_err(db_error)?,
         batches_24h: row.try_get(3).map_err(db_error)?,
         batches_7d:  row.try_get(4).map_err(db_error)?,
      })
   }

   pub async fn find_identities(&self, query: &str, limit: i64) -> Result<Vec<i64>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      if let Ok(id) = query.parse::<i64>() {
         let row = client
            .query_opt("SELECT id FROM account_sessions WHERE id = $1", &[&id])
            .await
            .map_err(db_error)?;
         return Ok(row.map(|row| vec![row.get(0)]).unwrap_or_default());
      }
      let pattern = format!("%{}%", query.replace(['\\', '%', '_'], ""));
      Ok(client
         .query(
            "SELECT id FROM account_sessions WHERE body->>'username' ILIKE $1
          ORDER BY ordinal DESC LIMIT $2",
            &[&pattern, &limit.clamp(1, 500)],
         )
         .await
         .map_err(db_error)?
         .into_iter()
         .map(|row| row.get(0))
         .collect())
   }

   /// Account IDs whose signup device record used a creation `seed` matching `seed_query`.
   pub async fn find_identities_by_seed(&self, seed_query: &str, limit: i64) -> Result<Vec<i64>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let clean = seed_query.trim().replace(['\\', '%', '_'], "");
      if clean.is_empty() {
         return Ok(Vec::new());
      }
      let pattern = format!("%{clean}%");
      Ok(client
         .query(
            "SELECT id FROM account_sessions
          WHERE coalesce(body->'signup'->'device'->>'seed', '') ILIKE $1
          ORDER BY ordinal DESC LIMIT $2",
            &[&pattern, &limit.clamp(1, 500)],
         )
         .await
         .map_err(db_error)?
         .into_iter()
         .map(|row| row.get(0))
         .collect())
   }

   /// Creation seeds for the given accounts (from stored signup device metadata, when present).
   pub async fn account_seeds(&self, ids: &[i64]) -> Result<HashMap<i64, String>> {
      if ids.is_empty() {
         return Ok(HashMap::new());
      }
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let rows = client
         .query(
            "SELECT id, coalesce(body->'signup'->'device'->>'seed', '')
          FROM account_sessions
          WHERE id = ANY($1)",
            &[&ids],
         )
         .await
         .map_err(db_error)?;
      let mut out = HashMap::with_capacity(rows.len());
      for row in rows {
         let id: i64 = row.try_get(0).map_err(db_error)?;
         let seed: String = row.try_get(1).map_err(db_error)?;
         let trimmed = seed.trim();
         if !trimmed.is_empty() {
            out.insert(id, trimmed.to_owned());
         }
      }
      Ok(out)
   }

   pub async fn stats(&self) -> Result<Stats> {
      Self::stats_with_cache(&self.stats_cache, &self.client, Self::query_stats).await
   }

   async fn stats_with_cache<C>(
      cache: &StdMutex<CachedStats>,
      client: &Mutex<C>,
      query: impl AsyncFnOnce(&C) -> Result<Stats>,
   ) -> Result<Stats> {
      let cached = || {
         let entry = cache.lock().unwrap_or_else(PoisonError::into_inner);
         match *entry {
            Some((fetched_at, stats)) if fetched_at.elapsed() < STATS_CACHE_TTL => Some(stats),
            _ => None,
         }
      };
      if let Some(stats) = cached() {
         return Ok(stats);
      }
      let client = client.lock().await;
      // Another caller may have refreshed the counts while we waited for the client.
      if let Some(stats) = cached() {
         return Ok(stats);
      }
      let stats = query(&client).await?;
      // Publish before unlocking so the next waiter always sees the result.
      *cache.lock().unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), stats));
      drop(client);
      Ok(stats)
   }

   async fn query_stats(client: &Client) -> Result<Stats> {
      require_migration(client).await?;
      let has_limits: bool = client
         .query_one("SELECT to_regclass('session_limits') IS NOT NULL", &[])
         .await
         .map_err(db_error)?
         .try_get(0)
         .map_err(db_error)?;
      let stats = if has_limits {
         let row = client
            .query_one(
               "SELECT
                   count(*),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling_dead'
                         OR (
                            lower(COALESCE(s.body->>'pool', '')) NOT IN ('reserve', 'selling', \
                             'selling_claimed', 'selling-suspended', 'selling_suspended_claimed', 'sold')
                            AND (
                               COALESCE((l.body->>'rejected')::boolean, false)
                               OR COALESCE((l.body->>'retired')::boolean, false)
                            )
                         )
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) NOT IN ('reserve', 'selling', \
                       'selling_claimed', 'selling-suspended', 'selling_suspended_claimed', 'selling_dead', 'sold')
                         AND NOT COALESCE((l.body->>'rejected')::boolean, false)
                         AND NOT COALESCE((l.body->>'retired')::boolean, false)
                         AND COALESCE((l.body->>'ct0_dead')::boolean, false)
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) NOT IN ('reserve', 'selling', \
                       'selling_claimed', 'selling-suspended', 'selling_suspended_claimed', 'selling_dead', 'sold')
                         AND NOT COALESCE((l.body->>'rejected')::boolean, false)
                         AND NOT COALESCE((l.body->>'retired')::boolean, false)
                         AND NOT COALESCE((l.body->>'ct0_dead')::boolean, false)
                         AND lower(COALESCE(s.body->>'pool', '')) = 'search'
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) NOT IN ('reserve', 'selling', \
                       'selling_claimed', 'selling-suspended', 'selling_suspended_claimed', 'selling_dead', 'sold')
                         AND NOT COALESCE((l.body->>'rejected')::boolean, false)
                         AND NOT COALESCE((l.body->>'retired')::boolean, false)
                         AND NOT COALESCE((l.body->>'ct0_dead')::boolean, false)
                         AND lower(COALESCE(s.body->>'pool', '')) = 'search-pass'
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) NOT IN ('search', 'search-pass', \
                       'view-pass', 'reserve', 'selling', 'selling_claimed', 'selling-suspended', \
                       'selling_suspended_claimed', 'selling_dead', 'sold')
                         AND NOT COALESCE((l.body->>'rejected')::boolean, false)
                         AND NOT COALESCE((l.body->>'retired')::boolean, false)
                         AND NOT COALESCE((l.body->>'ct0_dead')::boolean, false)
                         AND NOT COALESCE((l.body->>'suspended')::boolean, false)
                   ),
                   count(*) FILTER (
                      WHERE NOT COALESCE((l.body->>'rejected')::boolean, false)
                         AND NOT COALESCE((l.body->>'retired')::boolean, false)
                         AND NOT COALESCE((l.body->>'ct0_dead')::boolean, false)
                         AND NOT COALESCE((l.body->>'suspended')::boolean, false)
                         AND lower(COALESCE(s.body->>'pool', '')) = 'view-pass'
                   ),
                   count(*) FILTER (
                      WHERE NOT COALESCE((l.body->>'rejected')::boolean, false)
                         AND NOT COALESCE((l.body->>'retired')::boolean, false)
                         AND NOT COALESCE((l.body->>'ct0_dead')::boolean, false)
                         AND lower(COALESCE(s.body->>'pool', '')) = 'view-pass'
                   ),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'reserve'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'sold'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling_claimed'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling_dead'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling-suspended'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling_suspended_claimed'),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'reserve'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'email'
                              OR (COALESCE(v.email, '') <> '' AND COALESCE(v.phone, '') = ''))
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'reserve'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'phone'
                              OR COALESCE(v.phone, '') <> '')
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'email'
                              OR (COALESCE(v.email, '') <> '' AND COALESCE(v.phone, '') = ''))
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'phone'
                              OR COALESCE(v.phone, '') <> '')
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling-suspended'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'email'
                              OR (COALESCE(v.email, '') <> '' AND COALESCE(v.phone, '') = ''))
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling-suspended'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'phone'
                              OR COALESCE(v.phone, '') <> '')
                   ),
                   COALESCE(min(s.imported_at) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) IN ('selling', 'selling-suspended')
                   ), 0),
                   COALESCE(max(s.imported_at) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) IN ('selling', 'selling-suspended')
                   ), 0)
                FROM account_sessions s
                LEFT JOIN session_limits l ON l.id = s.id
                LEFT JOIN account_vault v ON v.account_id = s.id",
               &[],
            )
            .await
            .map_err(db_error)?;
         let total: i64 = row.try_get(0).map_err(db_error)?;
         let rejected: i64 = row.try_get(1).map_err(db_error)?;
         let ct0_dead: i64 = row.try_get(2).map_err(db_error)?;
         let search: i64 = row.try_get(3).map_err(db_error)?;
         let search_pass: i64 = row.try_get(4).map_err(db_error)?;
         let view_clean: i64 = row.try_get(5).map_err(db_error)?;
         let view_pass: i64 = row.try_get(6).map_err(db_error)?;
         let view_pass_all: i64 = row.try_get(7).map_err(db_error)?;
         let reserve: i64 = row.try_get(8).map_err(db_error)?;
         let selling: i64 = row.try_get(9).map_err(db_error)?;
         let sold: i64 = row.try_get(10).map_err(db_error)?;
         let selling_claimed: i64 = row.try_get(11).map_err(db_error)?;
         let selling_dead: i64 = row.try_get(12).map_err(db_error)?;
         let selling_suspended: i64 = row.try_get(13).map_err(db_error)?;
         let selling_suspended_claimed: i64 = row.try_get(14).map_err(db_error)?;
         let reserve_email: i64 = row.try_get(15).map_err(db_error)?;
         let reserve_phone: i64 = row.try_get(16).map_err(db_error)?;
         let selling_email: i64 = row.try_get(17).map_err(db_error)?;
         let selling_phone: i64 = row.try_get(18).map_err(db_error)?;
         let selling_suspended_email: i64 = row.try_get(19).map_err(db_error)?;
         let selling_suspended_phone: i64 = row.try_get(20).map_err(db_error)?;
         let selling_min_imported_at: i64 = row.try_get(21).map_err(db_error)?;
         let selling_max_imported_at: i64 = row.try_get(22).map_err(db_error)?;
         let operational = total
            - reserve
            - selling
            - selling_suspended
            - selling_claimed
            - selling_suspended_claimed
            - selling_dead
            - sold;
         let rejected_operational = (rejected - selling_dead).max(0);
         Stats {
            total,
            search,
            search_pass,
            view: (operational - rejected_operational - ct0_dead - search - search_pass - view_pass_all).max(0),
            view_clean,
            view_pass,
            reserve,
            reserve_email,
            reserve_phone,
            selling,
            selling_email,
            selling_phone,
            selling_suspended,
            selling_suspended_email,
            selling_suspended_phone,
            sold,
            selling_claimed,
            selling_suspended_claimed,
            selling_dead,
            selling_min_imported_at,
            selling_max_imported_at,
            ct0_dead,
            rejected,
         }
      } else {
         let row = client
            .query_one(
               "SELECT
                   count(*),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'search'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'search-pass'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'view-pass'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'reserve'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'sold'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling_claimed'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling_dead'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling-suspended'),
                   count(*) FILTER (WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling_suspended_claimed'),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'reserve'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'email'
                              OR (COALESCE(v.email, '') <> '' AND COALESCE(v.phone, '') = ''))
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'reserve'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'phone'
                              OR COALESCE(v.phone, '') <> '')
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'email'
                              OR (COALESCE(v.email, '') <> '' AND COALESCE(v.phone, '') = ''))
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'phone'
                              OR COALESCE(v.phone, '') <> '')
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling-suspended'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'email'
                              OR (COALESCE(v.email, '') <> '' AND COALESCE(v.phone, '') = ''))
                   ),
                   count(*) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) = 'selling-suspended'
                         AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'phone'
                              OR COALESCE(v.phone, '') <> '')
                   ),
                   COALESCE(min(s.imported_at) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) IN ('selling', 'selling-suspended')
                   ), 0),
                   COALESCE(max(s.imported_at) FILTER (
                      WHERE lower(COALESCE(s.body->>'pool', '')) IN ('selling', 'selling-suspended')
                   ), 0)
                FROM account_sessions s
                LEFT JOIN account_vault v ON v.account_id = s.id",
               &[],
            )
            .await
            .map_err(db_error)?;
         let total: i64 = row.try_get(0).map_err(db_error)?;
         let search: i64 = row.try_get(1).map_err(db_error)?;
         let search_pass: i64 = row.try_get(2).map_err(db_error)?;
         let view_pass: i64 = row.try_get(3).map_err(db_error)?;
         let reserve: i64 = row.try_get(4).map_err(db_error)?;
         let selling: i64 = row.try_get(5).map_err(db_error)?;
         let sold: i64 = row.try_get(6).map_err(db_error)?;
         let selling_claimed: i64 = row.try_get(7).map_err(db_error)?;
         let selling_dead: i64 = row.try_get(8).map_err(db_error)?;
         let selling_suspended: i64 = row.try_get(9).map_err(db_error)?;
         let selling_suspended_claimed: i64 = row.try_get(10).map_err(db_error)?;
         let reserve_email: i64 = row.try_get(11).map_err(db_error)?;
         let reserve_phone: i64 = row.try_get(12).map_err(db_error)?;
         let selling_email: i64 = row.try_get(13).map_err(db_error)?;
         let selling_phone: i64 = row.try_get(14).map_err(db_error)?;
         let selling_suspended_email: i64 = row.try_get(15).map_err(db_error)?;
         let selling_suspended_phone: i64 = row.try_get(16).map_err(db_error)?;
         let selling_min_imported_at: i64 = row.try_get(17).map_err(db_error)?;
         let selling_max_imported_at: i64 = row.try_get(18).map_err(db_error)?;
         let operational = total
            - reserve
            - selling
            - selling_suspended
            - selling_claimed
            - selling_suspended_claimed
            - selling_dead
            - sold;
         let view = (operational - search - search_pass - view_pass).max(0);
         Stats {
            total,
            search,
            search_pass,
            view,
            view_clean: view,
            view_pass,
            reserve,
            reserve_email,
            reserve_phone,
            selling,
            selling_email,
            selling_phone,
            selling_suspended,
            selling_suspended_email,
            selling_suspended_phone,
            sold,
            selling_claimed,
            selling_suspended_claimed,
            selling_dead,
            selling_min_imported_at,
            selling_max_imported_at,
            ct0_dead: 0,
            rejected: selling_dead,
         }
      };
      Ok(stats)
   }

   /// Release any orphaned `selling_claimed` / `selling_suspended_claimed` rows
   /// left behind by an unclean shutdown back to their original sale pools.
   pub async fn recover_stale_selling_claims(&self) -> Result<usize> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let updated_active = client
         .execute(
            "UPDATE account_sessions
             SET body = body || '{\"pool\":\"selling\"}'::jsonb
             WHERE lower(COALESCE(body->>'pool', '')) = 'selling_claimed'",
            &[],
         )
         .await
         .map_err(db_error)?;
      let updated_susp = client
         .execute(
            "UPDATE account_sessions
             SET body = body || '{\"pool\":\"selling-suspended\"}'::jsonb
             WHERE lower(COALESCE(body->>'pool', '')) = 'selling_suspended_claimed'",
            &[],
         )
         .await
         .map_err(db_error)?;
      let updated = updated_active + updated_susp;
      if updated > 0 {
         self.invalidate_stats_cache();
      }
      Ok(usize::try_from(updated).unwrap_or(0))
   }

   /// Atomically claim the oldest unsold `selling` or `selling-suspended`
   /// account matching `contact` (`Any`, `Email`, or `Sms`) for pre-sale
   /// credential checking and delivery.
   pub async fn claim_selling_candidate_filtered(
      &self,
      pool: AccountPool,
      contact: ContactFilter,
   ) -> Result<Option<SellingCandidate>> {
      let (source_pool, claim_pool) = match pool {
         AccountPool::SellingSuspended => (SELLING_SUSPENDED, SELLING_SUSPENDED_CLAIMED),
         _ => (SELLING, SELLING_CLAIMED),
      };
      let contact_clause = match contact {
         ContactFilter::Any => "",
         ContactFilter::Email => {
            " AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'email'
                   OR (COALESCE(v.email, '') <> '' AND COALESCE(v.phone, '') = ''))"
         },
         ContactFilter::Sms => {
            " AND (lower(COALESCE(s.body->'signup'->'contact'->>'kind', '')) = 'phone'
                   OR COALESCE(v.phone, '') <> '')"
         },
      };
      let sql = format!(
         "SELECT s.id, s.body
          FROM account_sessions s
          LEFT JOIN account_vault v ON v.account_id = s.id
          WHERE lower(COALESCE(s.body->>'pool', '')) = $1
          {contact_clause}
          ORDER BY s.ordinal ASC
          LIMIT 1
          FOR UPDATE OF s SKIP LOCKED"
      );
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      let Some(row) = tx
         .query_opt(&sql, &[&source_pool])
         .await
         .map_err(db_error)?
      else {
         return Ok(None);
      };
      let id: i64 = row.try_get(0).map_err(db_error)?;
      let mut session = serde_json::from_value::<Session>(row.try_get(1).map_err(db_error)?)
         .map_err(|_| store_error("account database contains an unreadable session"))?;
      session.id = id;
      tx.execute(
         "UPDATE account_sessions
          SET body = (body - 'demoted_from') || jsonb_build_object('pool', $2::text)
          WHERE id = $1",
         &[&id, &claim_pool],
      )
      .await
      .map_err(db_error)?;
      let candidate = load_selling_candidate_tx(&tx, session).await?;
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(Some(candidate))
   }

   pub async fn claim_selling_candidate_for(
      &self,
      pool: AccountPool,
   ) -> Result<Option<SellingCandidate>> {
      self.claim_selling_candidate_filtered(pool, ContactFilter::Any)
         .await
   }

   pub async fn claim_selling_candidate(&self) -> Result<Option<SellingCandidate>> {
      self.claim_selling_candidate_for(AccountPool::Selling).await
   }

   /// Return a claimed candidate back to `selling` or `selling-suspended` after
   /// a transient network/proxy error.
   pub async fn release_selling_claim_for(&self, id: i64, pool: AccountPool) -> Result<()> {
      let (target_pool, claim_pool) = match pool {
         AccountPool::SellingSuspended => (SELLING_SUSPENDED, SELLING_SUSPENDED_CLAIMED),
         _ => (SELLING, SELLING_CLAIMED),
      };
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      client
         .execute(
            "UPDATE account_sessions
             SET body = body || jsonb_build_object('pool', $2::text)
             WHERE id = $1 AND lower(COALESCE(body->>'pool', '')) = $3",
            &[&id, &target_pool, &claim_pool],
         )
         .await
         .map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(())
   }

   pub async fn release_selling_claim(&self, id: i64) -> Result<()> {
      self.release_selling_claim_for(id, AccountPool::Selling).await
   }

   /// Move a `selling_claimed` account whose pre-sale check found it suspended
   /// into `selling-suspended` so it can be sold in the $0.01 suspended pool.
   pub async fn move_selling_to_suspended(&self, id: i64) -> Result<()> {
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      tx.execute(
         "UPDATE account_sessions
          SET body = (body - 'demoted_from') || '{\"pool\":\"selling-suspended\"}'::jsonb
          WHERE id = $1",
         &[&id],
      )
      .await
      .map_err(db_error)?;
      let has_limits: bool = tx
         .query_one("SELECT to_regclass('session_limits') IS NOT NULL", &[])
         .await
         .map_err(db_error)?
         .try_get(0)
         .map_err(db_error)?;
      if has_limits {
         tx.execute(
            "INSERT INTO session_limits (id, body)
             VALUES ($1, '{\"suspended\":true}'::jsonb)
             ON CONFLICT (id) DO UPDATE
             SET body = session_limits.body || '{\"suspended\":true}'::jsonb",
            &[&id],
         )
         .await
         .map_err(db_error)?;
      }
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(())
   }

   /// Harvest up to `count` suspended (non-rejected, non-retired, non-ct0-dead)
   /// operational accounts into `selling-suspended`.
   pub async fn harvest_operational_suspended_to_selling(&self, count: usize) -> Result<Vec<i64>> {
      if count == 0 {
         return Ok(Vec::new());
      }
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      let has_limits: bool = tx
         .query_one("SELECT to_regclass('session_limits') IS NOT NULL", &[])
         .await
         .map_err(db_error)?
         .try_get(0)
         .map_err(db_error)?;
      if !has_limits {
         return Ok(Vec::new());
      }
      let limit = i64::try_from(count).unwrap_or(i64::MAX);
      let rows = tx
         .query(
            "SELECT s.id
             FROM account_sessions s
             JOIN session_limits l ON l.id = s.id
             WHERE lower(COALESCE(s.body->>'pool', '')) NOT IN (
                   'reserve', 'selling', 'selling_claimed', 'selling-suspended',
                   'selling_suspended_claimed', 'selling_dead', 'sold'
                )
               AND COALESCE((l.body->>'suspended')::boolean, false)
               AND NOT COALESCE((l.body->>'rejected')::boolean, false)
               AND NOT COALESCE((l.body->>'retired')::boolean, false)
               AND NOT COALESCE((l.body->>'ct0_dead')::boolean, false)
             ORDER BY s.ordinal DESC
             LIMIT $1
             FOR UPDATE OF s SKIP LOCKED",
            &[&limit],
         )
         .await
         .map_err(db_error)?;
      let ids: Vec<i64> = rows.into_iter().map(|r| r.get(0)).collect();
      if !ids.is_empty() {
         tx.execute(
            "UPDATE account_sessions
             SET body = (body - 'demoted_from') || '{\"pool\":\"selling-suspended\"}'::jsonb
             WHERE id = ANY($1)",
            &[&ids],
         )
         .await
         .map_err(db_error)?;
      }
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(ids)
   }

   /// Permanently retire a `selling_claimed` account whose credentials failed
   /// the pre-sale check (`401`, locked `326`, suspended `64`, etc.).
   pub async fn mark_selling_rejected(&self, id: i64) -> Result<()> {
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      tx.execute(
         "UPDATE account_sessions
          SET body = (body - 'demoted_from') || '{\"pool\":\"selling_dead\"}'::jsonb
          WHERE id = $1",
         &[&id],
      )
      .await
      .map_err(db_error)?;
      let has_limits: bool = tx
         .query_one("SELECT to_regclass('session_limits') IS NOT NULL", &[])
         .await
         .map_err(db_error)?
         .try_get(0)
         .map_err(db_error)?;
      if has_limits {
         tx.execute(
            "INSERT INTO session_limits (id, body)
             VALUES ($1, '{\"rejected\":true}'::jsonb)
             ON CONFLICT (id) DO UPDATE
             SET body = session_limits.body || '{\"rejected\":true}'::jsonb",
            &[&id],
         )
         .await
         .map_err(db_error)?;
      }
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(())
   }

   /// Mark a verified `selling_claimed` account as `sold`, merge any fresh
   /// cookies captured during the pre-sale check, and return its full vault record.
   pub async fn finalize_selling_sold(
      &self,
      id: i64,
      fresh_cookies: &BTreeMap<String, String>,
   ) -> Result<VaultRecord> {
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      let row = tx
         .query_one("SELECT body FROM account_sessions WHERE id = $1 FOR UPDATE", &[&id])
         .await
         .map_err(db_error)?;
      let mut session = serde_json::from_value::<Session>(row.try_get(0).map_err(db_error)?)
         .map_err(|_| store_error("account database contains an unreadable session"))?;
      session.id = id;
      let fresh_auth = fresh_cookies.get(AUTH).filter(|v| !v.is_empty()).cloned();
      let fresh_ct0 = fresh_cookies.get(CSRF).filter(|v| !v.is_empty()).cloned();
      if let Some(ref auth) = fresh_auth {
         session.auth_token.clone_from(auth);
      }
      if let Some(ref ct0) = fresh_ct0 {
         session.ct0.clone_from(ct0);
      }
      SOLD.clone_into(&mut session.pool);
      session.demoted_from.clear();
      let body = session_body(&session)?;
      tx.execute(
         "UPDATE account_sessions SET body = $2 WHERE id = $1",
         &[&id, &Secret(body)],
      )
      .await
      .map_err(db_error)?;

      if !fresh_cookies.is_empty() {
         let upsert_cookie = tx
            .prepare(
               "INSERT INTO account_cookies (account_id, name, value)
                VALUES ($1, $2, $3)
                ON CONFLICT (account_id, name) DO UPDATE SET value = excluded.value",
            )
            .await
            .map_err(db_error)?;
         for (name, value) in fresh_cookies.iter().filter(|(n, v)| !session_cookie(n) && !v.is_empty()) {
            tx.execute(&upsert_cookie, &[&id, name, &Secret(value)])
               .await
               .map_err(db_error)?;
         }
      }

      let mut candidate = load_selling_candidate_tx(&tx, session).await?;
      for (k, v) in fresh_cookies {
         if !v.is_empty() {
            candidate.vault.cookies.insert(k.clone(), v.clone());
         }
      }
      if let Some(auth) = fresh_auth {
         candidate.vault.auth_token = auth;
      }
      if let Some(ct0) = fresh_ct0 {
         candidate.vault.ct0 = ct0;
      }
      let now: i64 = tx
         .query_one("SELECT extract(epoch FROM now())::bigint", &[])
         .await
         .map_err(db_error)?
         .try_get(0)
         .map_err(db_error)?;
      upsert_vault(&tx, id, &candidate.vault, now).await?;
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(candidate.vault)
   }

   /// List full vault credentials for accounts currently stored in `pool`
   /// (used for admin inspection & reserve/selling export).
   pub async fn list_vault_by_pool(
      &self,
      pool: AccountPool,
      limit: i64,
   ) -> Result<Vec<VaultRecord>> {
      let client = self.client.lock().await;
      require_migration(&*client).await?;
      let stored = pool.stored();
      let clamped = limit.clamp(1, 5000);
      let rows = client
         .query(
            "SELECT id, body
             FROM account_sessions
             WHERE lower(COALESCE(body->>'pool', '')) = lower($1)
             ORDER BY ordinal DESC
             LIMIT $2",
            &[&stored, &clamped],
         )
         .await
         .map_err(db_error)?;
      let mut out = Vec::with_capacity(rows.len());
      for row in rows {
         let id: i64 = row.try_get(0).map_err(db_error)?;
         let mut session = serde_json::from_value::<Session>(row.try_get(1).map_err(db_error)?)
            .map_err(|_| store_error("account database contains an unreadable session"))?;
         session.id = id;
         let cookies = load_cookies_for_id(&*client, id).await?;
         let stored_vault = load_vault_for_id(&*client, id).await?;
         out.push(synthesize_vault(&session, &cookies, stored_vault));
      }
      Ok(out)
   }

   /// Move up to `count` accounts between pools directly in Postgres when
   /// either source or destination is a non-operational pool (`reserve` / `selling`).
   pub async fn move_pool_non_operational(
      &self,
      from: AccountPool,
      to: AccountPool,
      count: usize,
   ) -> Result<Vec<i64>> {
      if from == to || count == 0 {
         return Ok(Vec::new());
      }
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      require_migration(&tx).await?;
      let from_stored = from.stored();
      let to_stored = to.stored();
      let limit = i64::try_from(count).unwrap_or(i64::MAX);
      let has_limits: bool = tx
         .query_one("SELECT to_regclass('session_limits') IS NOT NULL", &[])
         .await
         .map_err(db_error)?
         .try_get(0)
         .map_err(db_error)?;
      let rows = if has_limits && from.is_operational() {
         tx.query(
            "SELECT s.id
             FROM account_sessions s
             LEFT JOIN session_limits l ON l.id = s.id
             WHERE lower(COALESCE(s.body->>'pool', '')) = lower($1)
               AND NOT COALESCE((l.body->>'rejected')::boolean, false)
               AND NOT COALESCE((l.body->>'retired')::boolean, false)
               AND NOT COALESCE((l.body->>'ct0_dead')::boolean, false)
               AND NOT COALESCE((l.body->>'suspended')::boolean, false)
             ORDER BY s.ordinal DESC
             LIMIT $2
             FOR UPDATE OF s SKIP LOCKED",
            &[&from_stored, &limit],
         )
         .await
         .map_err(db_error)?
      } else {
         tx.query(
            "SELECT id
             FROM account_sessions
             WHERE lower(COALESCE(body->>'pool', '')) = lower($1)
             ORDER BY ordinal DESC
             LIMIT $2
             FOR UPDATE SKIP LOCKED",
            &[&from_stored, &limit],
         )
         .await
         .map_err(db_error)?
      };
      let ids: Vec<i64> = rows.into_iter().map(|r| r.get(0)).collect();
      if !ids.is_empty() {
         tx.execute(
            "UPDATE account_sessions
             SET body = (body - 'demoted_from') || jsonb_build_object('pool', $2::text)
             WHERE id = ANY($1)",
            &[&ids, &to_stored],
         )
         .await
         .map_err(db_error)?;
      }
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      Ok(ids)
   }

   /// First boot only: import sessions in JSONL order, then attach their jars.
   /// The marker commits with the rows; a subsequent boot never reads the
   /// files.
   pub async fn migrate_legacy(&self, sessions_path: &str, cookies_path: &str) -> Result<()> {
      let mut client = self.client.lock().await;
      let tx = client.transaction().await.map_err(db_error)?;
      lock(&tx).await?;
      if migrated(&tx).await? {
         return tx.commit().await.map_err(db_error);
      }
      let text = fs::read_to_string(sessions_path)
         .await
         .map_err(|_| store_error("could not read the legacy sessions file"))?;
      let (sessions, ids) = audit_legacy(&text)?;
      let cookies = read_legacy_cookies(cookies_path).await?;
      let insert_account = tx.prepare(INSERT_ACCOUNT).await.map_err(db_error)?;
      let insert_cookie = tx.prepare(INSERT_COOKIE).await.map_err(db_error)?;
      for session in sessions {
         let body = session_body(&session)?;
         tx.execute(&insert_account, &[&session.id, &Secret(body)])
            .await
            .map_err(db_error)?;
      }
      let mut orphan_jars = 0_usize;
      for (id, jar) in cookies {
         if !ids.contains(&id) {
            orphan_jars += 1;
            continue;
         }
         for (name, value) in jar.into_iter().filter(|(name, _)| !session_cookie(name)) {
            tx.execute(&insert_cookie, &[&id, &name, &Secret(value)])
               .await
               .map_err(db_error)?;
         }
      }
      tx.execute("INSERT INTO account_migrations (name) VALUES ($1)", &[
         &MIGRATION,
      ])
      .await
      .map_err(db_error)?;
      tx.commit().await.map_err(db_error)?;
      self.invalidate_stats_cache();
      if orphan_jars != 0 {
         tracing::warn!(
            orphan_jars,
            "ignored legacy cookie jars without matching sessions"
         );
      }
      Ok(())
   }
}

async fn max_existing_id(tx: &Transaction<'_>) -> Result<i64> {
   let row = tx
      .query_one("SELECT GREATEST(0, max(id)) FROM account_sessions", &[])
      .await
      .map_err(db_error)?;
   let mut id: i64 = row.try_get(0).map_err(db_error)?;
   let row = tx
      .query_one("SELECT to_regclass('session_limits') IS NOT NULL", &[])
      .await
      .map_err(db_error)?;
   if row.try_get::<_, bool>(0).map_err(db_error)? {
      // Exclude concurrent limits writes while choosing IDs, including orphan
      // limits belonging to accounts no longer present in the sessions file.
      tx.batch_execute("LOCK TABLE session_limits IN SHARE MODE")
         .await
         .map_err(db_error)?;
      let row = tx
         .query_one("SELECT GREATEST(0, max(id)) FROM session_limits", &[])
         .await
         .map_err(db_error)?;
      id = id.max(row.try_get(0).map_err(db_error)?);
   }
   Ok(id)
}

async fn load_cookies_for_id(
   client: &impl tokio_postgres::GenericClient,
   id: i64,
) -> Result<BTreeMap<String, String>> {
   let rows = client
      .query(
         "SELECT name, value FROM account_cookies WHERE account_id = $1",
         &[&id],
      )
      .await
      .map_err(db_error)?;
   let mut out = BTreeMap::new();
   for row in rows {
      let name: String = row.try_get(0).map_err(db_error)?;
      let value: String = row.try_get(1).map_err(db_error)?;
      if !name.is_empty() && !value.is_empty() {
         out.insert(name, value);
      }
   }
   Ok(out)
}

async fn load_vault_for_id(
   client: &impl tokio_postgres::GenericClient,
   id: i64,
) -> Result<Option<VaultRecord>> {
   let row = client
      .query_opt(
         "SELECT username, password, email, email_password, phone, user_id,
                 oauth_token, oauth_secret, auth_token, ct0, cookies, extra
          FROM account_vault
          WHERE account_id = $1",
         &[&id],
      )
      .await
      .map_err(db_error)?;
   let Some(row) = row else {
      return Ok(None);
   };
   let cookies_val: Value = row.try_get(10).map_err(db_error)?;
   let cookies = cookies_val
      .as_object()
      .map(|obj| {
         obj.iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
            .collect()
      })
      .unwrap_or_default();
   Ok(Some(VaultRecord {
      account_id: id,
      username: row.try_get(0).map_err(db_error)?,
      password: row.try_get(1).map_err(db_error)?,
      email: row.try_get(2).map_err(db_error)?,
      email_password: row.try_get(3).map_err(db_error)?,
      phone: row.try_get(4).map_err(db_error)?,
      user_id: row.try_get(5).map_err(db_error)?,
      oauth_token: row.try_get(6).map_err(db_error)?,
      oauth_secret: row.try_get(7).map_err(db_error)?,
      auth_token: row.try_get(8).map_err(db_error)?,
      ct0: row.try_get(9).map_err(db_error)?,
      cookies,
      extra: row.try_get(11).map_err(db_error)?,
   }))
}

fn synthesize_vault(
   session: &Session,
   cookies: &BTreeMap<String, String>,
   stored: Option<VaultRecord>,
) -> VaultRecord {
   let mut v = stored.unwrap_or_default();
   v.account_id = session.id;
   if v.username.is_empty() {
      v.username.clone_from(&session.username);
   }
   if v.oauth_token.is_empty() {
      v.oauth_token.clone_from(&session.oauth_token);
   }
   if v.oauth_secret.is_empty() {
      v.oauth_secret.clone_from(&session.oauth_secret);
   }
   if v.auth_token.is_empty() {
      if !session.auth_token.is_empty() {
         v.auth_token.clone_from(&session.auth_token);
      } else if let Some(tok) = cookies.get(AUTH) {
         v.auth_token.clone_from(tok);
      }
   }
   if v.ct0.is_empty() {
      if !session.ct0.is_empty() {
         v.ct0.clone_from(&session.ct0);
      } else if let Some(ct0) = cookies.get(CSRF) {
         v.ct0.clone_from(ct0);
      }
   }
   if v.user_id.is_empty() {
      if let Some(uid) = session
         .signup
         .as_deref()
         .and_then(|s| s.rest.get("user_id"))
         .and_then(Value::as_str)
      {
         v.user_id = uid.to_owned();
      } else if let Some((uid, _)) = v.oauth_token.split_once('-') {
         if uid.bytes().all(|b| b.is_ascii_digit()) {
            v.user_id = uid.to_owned();
         }
      }
   }
   if let Some(signup) = session.signup.as_deref() {
      if let Some(contact) = signup.rest.get("contact").and_then(Value::as_object) {
         let kind = contact.get("kind").and_then(Value::as_str).unwrap_or("");
         let value = contact.get("value").and_then(Value::as_str).unwrap_or("");
         if kind == "phone" && v.phone.is_empty() && !value.is_empty() {
            v.phone = value.to_owned();
         } else if kind != "phone" && v.email.is_empty() && value.contains('@') {
            v.email = value.to_owned();
         }
      }
      if v.extra.get("request_details").is_none() {
         let mut extra = v.extra.as_object().cloned().unwrap_or_default();
         extra.insert("method".to_owned(), Value::String("android".to_owned()));
         if !signup.device.model.is_empty() {
            extra.insert(
               "device_model".to_owned(),
               Value::String(signup.device.model.clone()),
            );
         }
         if !signup.device.user_agent.is_empty() {
            extra.insert(
               "user_agent".to_owned(),
               Value::String(signup.device.user_agent.clone()),
            );
         }
         if !signup.device.client_uuid.is_empty() {
            extra.insert(
               "client_uuid".to_owned(),
               Value::String(signup.device.client_uuid.clone()),
            );
         }
         if !signup.device.device_id.is_empty() {
            extra.insert(
               "device_id".to_owned(),
               Value::String(signup.device.device_id.clone()),
            );
         }
         if let Some(contact) = signup.rest.get("contact") {
            extra.insert("contact".to_owned(), contact.clone());
         }
         if let Some(created_at) = signup.rest.get("created_at") {
            extra.insert("created_at".to_owned(), created_at.clone());
         }

         let req_details = build_buyer_request_details(signup);
         extra.insert("request_details".to_owned(), req_details);
         v.extra = Value::Object(extra);
      }
   }
   for (name, value) in cookies {
      if !value.is_empty() {
         v.cookies.entry(name.clone()).or_insert_with(|| value.clone());
      }
   }
   if !v.auth_token.is_empty() {
      v.cookies
         .entry(AUTH.to_owned())
         .or_insert_with(|| v.auth_token.clone());
   }
   if !v.ct0.is_empty() {
      v.cookies
         .entry(CSRF.to_owned())
         .or_insert_with(|| v.ct0.clone());
   }
   v
}

/// Build sanitized request & device metadata for optional buyer export.
/// Explicitly excludes Castle, keybox, attestation, prelude, seed, and proxy info.
fn build_buyer_request_details(signup: &Signup) -> Value {
   let d = &signup.device;
   let app = &d.app;
   let rest_str = |k: &str| d.rest.get(k).and_then(Value::as_str).unwrap_or("");
   let locale = rest_str("locale");
   let lang = locale
      .split(['-', '_'])
      .next()
      .filter(|s| !s.is_empty())
      .unwrap_or("en");
   let accept_lang = if locale.is_empty() {
      "en-US,en;q=0.9".to_owned()
   } else {
      format!("{locale},{lang};q=0.9")
   };
   let timezone = rest_str("timezone");

   let mut device_obj = serde_json::Map::new();
   for (k, v) in [
      ("model", d.model.as_str()),
      ("os_version_number", d.os_version_number.as_str()),
      ("client_uuid", d.client_uuid.as_str()),
      ("trusted_device_id", d.trusted_device_id.as_str()),
      ("device_id", d.device_id.as_str()),
   ] {
      if !v.is_empty() {
         device_obj.insert(k.to_owned(), Value::String(v.to_owned()));
      }
   }
   for (k, v) in &d.rest {
      if matches!(
         k.as_str(),
         "brand"
            | "manufacturer"
            | "brandTag"
            | "product"
            | "device"
            | "board"
            | "hardware"
            | "fp"
            | "release"
            | "sdkInt"
            | "securityPatch"
            | "socModel"
            | "deviceName"
            | "timezone"
            | "countryCode"
            | "locale"
            | "memorySize"
            | "storageTotalBytes"
            | "storageFreeBytes"
            | "batteryLevel"
            | "screenBrightness"
            | "width"
            | "height"
            | "density"
            | "cellularData"
      ) {
         device_obj.insert(k.clone(), v.clone());
      }
   }

   let mut app_obj = serde_json::Map::new();
   for (k, v) in [
      ("version", app.version.as_str()),
      ("version_code", app.version_code.as_str()),
      ("flavor", app.flavor.as_str()),
      ("api_version", app.api_version.as_str()),
   ] {
      if !v.is_empty() {
         app_obj.insert(k.to_owned(), Value::String(v.to_owned()));
      }
   }
   for (k, v) in &app.rest {
      if matches!(k.as_str(), "build" | "androidRelease") {
         app_obj.insert(k.clone(), v.clone());
      }
   }

   let mut req_headers = serde_json::Map::new();
   if !d.user_agent.is_empty() {
      req_headers.insert("user-agent".to_owned(), Value::String(d.user_agent.clone()));
   }
   if !d.device_id.is_empty() {
      req_headers.insert(
         "x-twitter-client-deviceid".to_owned(),
         Value::String(d.device_id.clone()),
      );
   }
   if !d.client_uuid.is_empty() {
      req_headers.insert(
         "x-twitter-client-uuid".to_owned(),
         Value::String(d.client_uuid.clone()),
      );
   }
   if !app.version.is_empty() {
      req_headers.insert(
         "x-twitter-client-version".to_owned(),
         Value::String(app.version.clone()),
      );
   }
   if !app.flavor.is_empty() {
      req_headers.insert(
         "x-twitter-client-flavor".to_owned(),
         Value::String(app.flavor.clone()),
      );
   }
   if !app.api_version.is_empty() {
      req_headers.insert(
         "x-twitter-api-version".to_owned(),
         Value::String(app.api_version.clone()),
      );
   }
   if !d.os_version_number.is_empty() {
      req_headers.insert(
         "os-version".to_owned(),
         Value::String(d.os_version_number.clone()),
      );
   }
   req_headers.insert(
      "x-twitter-client-language".to_owned(),
      Value::String(lang.to_owned()),
   );
   req_headers.insert("accept-language".to_owned(), Value::String(accept_lang));
   if !timezone.is_empty() {
      req_headers.insert("timezone".to_owned(), Value::String(timezone.to_owned()));
   }
   if !signup.guest_token.is_empty() {
      req_headers.insert(
         "x-guest-token".to_owned(),
         Value::String(signup.guest_token.clone()),
      );
   }
   req_headers.insert(
      "x-twitter-active-user".to_owned(),
      Value::String("yes".to_owned()),
   );

   let mut out = serde_json::Map::new();
   out.insert("method".to_owned(), Value::String("android".to_owned()));
   if !d.user_agent.is_empty() {
      out.insert("user_agent".to_owned(), Value::String(d.user_agent.clone()));
   }
   if !signup.guest_token.is_empty() {
      out.insert(
         "guest_token".to_owned(),
         Value::String(signup.guest_token.clone()),
      );
   }
   out.insert("device".to_owned(), Value::Object(device_obj));
   out.insert("app".to_owned(), Value::Object(app_obj));
   out.insert("request_headers".to_owned(), Value::Object(req_headers));
   if let Some(created_at) = signup.rest.get("created_at") {
      out.insert("created_at".to_owned(), created_at.clone());
   }
   Value::Object(out)
}

async fn load_selling_candidate_tx(
   tx: &Transaction<'_>,
   session: Session,
) -> Result<SellingCandidate> {
   let id = session.id;
   let cookies = load_cookies_for_id(tx, id).await?;
   let att_row = tx
      .query_opt(
         "SELECT private_key, token, expires_at FROM account_attestations WHERE account_id = $1",
         &[&id],
      )
      .await
      .map_err(db_error)?;
   let attestation = match att_row {
      Some(row) => Some(Attestation {
         private_key: row.try_get(0).map_err(db_error)?,
         token:       row.try_get(1).map_err(db_error)?,
         expires_at:  row.try_get(2).map_err(db_error)?,
      }),
      None => None,
   };
   let stored_vault = load_vault_for_id(tx, id).await?;
   let vault = synthesize_vault(&session, &cookies, stored_vault);
   Ok(SellingCandidate {
      session,
      cookies,
      attestation,
      vault,
   })
}

async fn upsert_vault(
   tx: &Transaction<'_>,
   id: i64,
   vault: &VaultRecord,
   now: i64,
) -> Result<()> {
   let cookies_json = serde_json::to_value(vault.merged_cookies())
      .map_err(|_| store_error("could not encode vault cookies"))?;
   let extra_json = if vault.extra.is_null() {
      serde_json::json!({})
   } else {
      vault.extra.clone()
   };
   tx.execute(
      "INSERT INTO account_vault (
          account_id, username, password, email, email_password, phone, user_id,
          oauth_token, oauth_secret, auth_token, ct0, cookies, extra, updated_at
       )
       VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
       ON CONFLICT (account_id) DO UPDATE SET
          username = COALESCE(NULLIF(excluded.username, ''), account_vault.username),
          password = COALESCE(NULLIF(excluded.password, ''), account_vault.password),
          email = COALESCE(NULLIF(excluded.email, ''), account_vault.email),
          email_password = COALESCE(NULLIF(excluded.email_password, ''), account_vault.email_password),
          phone = COALESCE(NULLIF(excluded.phone, ''), account_vault.phone),
          user_id = COALESCE(NULLIF(excluded.user_id, ''), account_vault.user_id),
          oauth_token = COALESCE(NULLIF(excluded.oauth_token, ''), account_vault.oauth_token),
          oauth_secret = COALESCE(NULLIF(excluded.oauth_secret, ''), account_vault.oauth_secret),
          auth_token = COALESCE(NULLIF(excluded.auth_token, ''), account_vault.auth_token),
          ct0 = COALESCE(NULLIF(excluded.ct0, ''), account_vault.ct0),
          cookies = account_vault.cookies || excluded.cookies,
          extra = account_vault.extra || excluded.extra,
          updated_at = excluded.updated_at",
      &[
         &id,
         &Secret(&vault.username),
         &Secret(&vault.password),
         &Secret(&vault.email),
         &Secret(&vault.email_password),
         &Secret(&vault.phone),
         &Secret(&vault.user_id),
         &Secret(&vault.oauth_token),
         &Secret(&vault.oauth_secret),
         &Secret(&vault.auth_token),
         &Secret(&vault.ct0),
         &Secret(cookies_json),
         &Secret(extra_json),
         &now,
      ],
   )
   .await
   .map_err(db_error)?;
   Ok(())
}

fn session_body(session: &Session) -> Result<Value> {
   serde_json::to_value(session).map_err(|_| store_error("could not encode an account session"))
}

fn session_cookie(name: &str) -> bool {
   name == AUTH || name == CSRF
}

async fn read_legacy_cookies(path: &str) -> Result<Cookies> {
   if path.is_empty() {
      return Ok(Cookies::new());
   }
   match fs::read_to_string(path).await {
      Ok(text) => {
         serde_json::from_str(&text).map_err(|_| store_error("legacy cookie data is invalid"))
      },
      Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Cookies::new()),
      Err(_) => Err(store_error("could not read the legacy cookie file")),
   }
}

fn audit_legacy(text: &str) -> Result<(Vec<Session>, HashSet<i64>)> {
   let mut sessions = Vec::new();
   let mut malformed = 0_usize;
   for line in text.lines().filter(|line| !line.trim().is_empty()) {
      match serde_json::from_str::<Session>(line) {
         Ok(session) => sessions.push(session),
         Err(_) => malformed += 1,
      }
   }
   let mut ids = HashSet::new();
   let mut auth_tokens = HashSet::new();
   let mut oauth_tokens = HashSet::new();
   let mut duplicate_ids = 0_usize;
   let mut duplicate_auth_tokens = 0_usize;
   let mut duplicate_oauth_tokens = 0_usize;
   for session in &sessions {
      duplicate_ids += usize::from(!ids.insert(session.id));
      duplicate_auth_tokens +=
         usize::from(!session.auth_token.is_empty() && !auth_tokens.insert(&session.auth_token));
      duplicate_oauth_tokens +=
         usize::from(!session.oauth_token.is_empty() && !oauth_tokens.insert(&session.oauth_token));
   }
   if malformed != 0
      || duplicate_ids != 0
      || duplicate_auth_tokens != 0
      || duplicate_oauth_tokens != 0
   {
      tracing::warn!(
         malformed,
         duplicate_ids,
         duplicate_auth_tokens,
         duplicate_oauth_tokens,
         "legacy account audit"
      );
   }
   if malformed != 0 {
      return Err(store_error("legacy sessions contain invalid rows"));
   }
   if duplicate_ids != 0 {
      return Err(store_error("legacy sessions contain duplicate IDs"));
   }
   // Reused credentials are reported but existing IDs/pools remain intact.
   Ok((sessions, ids))
}

#[allow(dead_code, reason = "restore_batch_to_search and tests call parse_import")]
fn parse_import(text: &str) -> (Vec<(Session, CookieJar)>, ImportSummary) {
   let (rows, summary) = parse_import_with_vault(text);
   (
      rows.into_iter()
         .map(|(session, jar, _)| (session, jar))
         .collect(),
      summary,
   )
}

fn parse_import_with_vault(
   text: &str,
) -> (Vec<(Session, CookieJar, Option<VaultRecord>)>, ImportSummary) {
   let text = text.trim_start_matches('\u{feff}');
   let lines = text.lines().map(str::trim);
   let mut summary = ImportSummary::default();
   let mut accounts = Vec::new();
   let netscape = lines.clone().any(|line| {
      line.eq_ignore_ascii_case("# Netscape HTTP Cookie File")
         || line.starts_with("#HttpOnly_")
         || (!line.starts_with('#') && line.bytes().filter(|&byte| byte == b'\t').count() == 6)
   });
   let mut record = |account| {
      match account {
         Some(account) => accounts.push(account),
         None => summary.invalid += 1,
      }
   };
   if let Ok(value) = serde_json::from_str::<Value>(text) {
      parse_json_import_with_vault(&value, &mut record);
   } else if netscape {
      record(parse_netscape(text).map(|(s, j)| {
         let v = synthesize_vault(&s, &j, None);
         (s, j, Some(v))
      }));
   } else {
      for line in lines.filter(|line| !line.is_empty() && !line.starts_with('#')) {
         if line.starts_with(['{', '[']) {
            match serde_json::from_str::<Value>(line) {
               Ok(value) => parse_json_import_with_vault(&value, &mut record),
               Err(_) => record(None),
            }
         } else if let Some(header) = cookie_header(line) {
            record(parse_cookie_header(header).map(|(s, j)| {
               let v = synthesize_vault(&s, &j, None);
               (s, j, Some(v))
            }));
         } else {
            record(parse_export_with_vault(line).map(|(s, v)| (s, CookieJar::new(), Some(v))));
         }
      }
   }
   (accounts, summary)
}

/// One export line as it would be stored, for a live test of the account.
#[cfg(test)]
#[allow(dead_code, reason = "only the live test asks")]
pub(crate) fn parse_import_for_tests(line: &str) -> Session {
   parse_export(line).expect("an account line")
}

/// Every valid phone-signup record parsed out of `text`, so an import can
/// update the global app version when an imported account carries a newer one.
#[allow(
   dead_code,
   reason = "the standalone import CLI does not maintain the live app version"
)]
pub(crate) fn imported_signups(text: &str) -> Vec<Signup> {
   let (accounts, _) = parse_import_with_vault(text);
   accounts
      .into_iter()
      .filter_map(|(session, _, _)| session.signup.map(|signup| *signup))
      .collect()
}

/// What an import of `text` would find, without storing anything: the
/// `auth_token` of each account, and how many lines are not an account.
#[cfg(test)]
#[allow(dead_code, reason = "only the web process's tests ask")]
pub(crate) fn tally_import(text: &str) -> (Vec<String>, usize) {
   let (accounts, summary) = parse_import(text);
   (
      accounts
         .into_iter()
         .map(|(session, _)| session.auth_token)
         .collect(),
      summary.invalid,
   )
}

fn cookie_header(line: &str) -> Option<&str> {
   if let Some((name, value)) = line.split_once(':') {
      if name.eq_ignore_ascii_case("cookie") {
         return Some(value);
      }
   }
   line
      .split(';')
      .filter_map(|pair| pair.split_once('='))
      .any(|(name, _)| matches!(name.trim(), AUTH | CSRF))
      .then_some(line)
}

fn parse_cookie_header(header: &str) -> Option<(Session, CookieJar)> {
   let mut jar = CookieJar::new();
   for pair in header
      .split(';')
      .map(str::trim)
      .filter(|pair| !pair.is_empty())
   {
      let (name, value) = pair.split_once('=')?;
      insert_import_cookie(&mut jar, name.trim(), value.trim())?;
   }
   finish_import_jar(jar)
}

fn parse_json_import_with_vault(
   value: &Value,
   record: &mut impl FnMut(Option<(Session, CookieJar, Option<VaultRecord>)>),
) {
   match value {
      Value::Array(items) if !items.iter().any(|item| item.get("name").is_some()) => {
         for item in items {
            parse_json_import_with_vault(item, record);
         }
      },
      _ if value.get("oauth_token").is_some()
         && value.get("device").is_some_and(Value::is_object) =>
      {
         record(parse_signup_with_vault(value));
      },
      _ => {
         record(parse_json_jar(value).map(|(s, j)| {
            let v = synthesize_vault(&s, &j, None);
            (s, j, Some(v))
         }));
      },
   }
}

/// An account as the register tool saves it: the `OAuth` token X gave the
/// Android app at signup, with the phone and guest token it signed up with.
///
/// Every field its calls present has to be there. A record without its
/// `oauth_secret` cannot sign a call, and one without its phone would go out as
/// another, so neither is taken.
fn parse_signup_with_vault(value: &Value) -> Option<(Session, CookieJar, Option<VaultRecord>)> {
   let text = |name: &str| value.get(name).and_then(Value::as_str);
   let username = text("username")?;
   let (token, secret) = (text("oauth_token")?, text("oauth_secret")?);
   if username.is_empty()
      || username.chars().any(char::is_control)
      || !is_oauth_token(token)
      || !is_oauth_secret(secret)
   {
      return None;
   }
   let password = text("password").unwrap_or_default().to_owned();
   let email_password = text("email_password")
      .or_else(|| {
         value
            .get("contact")
            .and_then(|c| c.get("email_password"))
            .and_then(Value::as_str)
      })
      .unwrap_or_default()
      .to_owned();

   let mut all_cookies = BTreeMap::new();
   let mut jar = CookieJar::new();
   if let Some(cookie_map) = value.get("cookies").and_then(Value::as_object) {
      for (name, val) in cookie_map {
         if let Some(s) = val.as_str()
            && !s.is_empty()
            && valid_cookie(name, s)
         {
            all_cookies.insert(name.clone(), s.to_owned());
            if !session_cookie(name) {
               jar.insert(name.clone(), s.to_owned());
            }
         }
      }
   }
   let auth_token = text(AUTH)
      .filter(|s| !s.is_empty())
      .map(str::to_owned)
      .or_else(|| all_cookies.get(AUTH).cloned())
      .unwrap_or_default();
   let ct0 = text(CSRF)
      .filter(|s| !s.is_empty())
      .map(str::to_owned)
      .or_else(|| all_cookies.get(CSRF).cloned())
      .unwrap_or_default();
   if !auth_token.is_empty() {
      all_cookies.insert(AUTH.to_owned(), auth_token.clone());
   }
   if !ct0.is_empty() {
      all_cookies.insert(CSRF.to_owned(), ct0.clone());
   }

   // All of the record is kept in `signup` except credentials and cookie jars.
   let mut record = value.clone();
   for name in [
      "username",
      "password",
      "kind",
      "oauth_token",
      "oauth_secret",
      "attestation",
      "cookies",
      AUTH,
      CSRF,
      "email_password",
      "email_refresh_token",
      "email_client_id",
   ] {
      record.as_object_mut()?.remove(name);
   }
   if let Some(contact_obj) = record.get_mut("contact").and_then(Value::as_object_mut) {
      contact_obj.remove("email_password");
      contact_obj.remove("email_refresh_token");
      contact_obj.remove("email_client_id");
   }
   let signup = serde_json::from_value::<Signup>(record).ok()?;
   let device = &signup.device;
   let presented = [
      &device.user_agent,
      &device.client_uuid,
      &device.trusted_device_id,
      &device.device_id,
      &device.model,
      &device.os_version_number,
      &device.app.version,
      &device.app.version_code,
      &device.app.flavor,
      &device.app.api_version,
   ];
   if !presented.into_iter().all(|field| is_presentable(field))
      || signup.guest_token.is_empty()
      || !signup.guest_token.bytes().all(|byte| byte.is_ascii_digit())
   {
      return None;
   }
   let attestation = value.get("attestation").filter(|held| !held.is_null()).and_then(|held| {
      let read = parse_attestation(held, token, &device.client_uuid);
      if read.is_none() {
         tracing::warn!(
            username,
            "the attestation of an imported account is not of its own phone and is left out; it \
             will enrol a new key"
         );
      }
      read.map(Box::new)
   });
   let session = Session {
      username: username.to_owned(),
      kind: SessionKind::OAuth,
      auth_token: auth_token.clone(),
      ct0: ct0.clone(),
      oauth_token: token.to_owned(),
      oauth_secret: secret.to_owned(),
      signup: Some(Box::new(signup)),
      attestation,
      ..Session::default()
   };
   let mut vault = synthesize_vault(&session, &all_cookies, None);
   vault.password = password;
   vault.email_password = email_password;
   if let Some(raw_email) = text("email").filter(|s| !s.is_empty())
      && vault.email.is_empty()
   {
      vault.email = raw_email.to_owned();
   }
   if let Some(raw_phone) = text("phone").filter(|s| !s.is_empty())
      && vault.phone.is_empty()
   {
      vault.phone = raw_phone.to_owned();
   }
   if let Some(extra) = vault.extra.as_object_mut() {
      if let Some(rt) = text("email_refresh_token").filter(|s| !s.is_empty()) {
         extra.insert(
            "email_refresh_token".to_owned(),
            Value::String(rt.to_owned()),
         );
      }
      if let Some(cid) = text("email_client_id").filter(|s| !s.is_empty()) {
         extra.insert("email_client_id".to_owned(), Value::String(cid.to_owned()));
      }
   }
   Some((session, jar, Some(vault)))
}

/// The key a phone enrolled at signup and the `x-attest-token` it was given.
///
/// X takes a token from the account, phone and key it was minted for alone. One
/// of another account, such as the one a signup itself is made under, is
/// refused here.
fn parse_attestation(held: &Value, oauth_token: &str, client_uuid: &str) -> Option<Attestation> {
   let text = |name: &str| held.get(name).and_then(Value::as_str).map(str::trim);
   let token = text("token")?;
   let facts = TokenFacts::read(token)?;
   let account = oauth_token.split('-').next()?;
   let key = attest_key::read(text("private_key")?)?;
   (facts.account == account && facts.client_uuid == client_uuid && facts.names(&key))
      .then_some(())?;
   Some(Attestation {
      private_key: attest_key::write(&key)?,
      token:       token.to_owned(),
      expires_at:  facts.expires_at,
   })
}

/// Text that can go out as it is, in a header and in the JSON a key signs.
fn is_presentable(field: &str) -> bool {
   !field.trim().is_empty()
      && field
         .bytes()
         .all(|byte| (b' '..=b'~').contains(&byte) && byte != b'"' && byte != b'\\')
}

fn parse_json_jar(value: &Value) -> Option<(Session, CookieJar)> {
   let mut jar = CookieJar::new();
   let data = value.get("cookies").unwrap_or(value);
   match data {
      Value::Array(entries) => {
         for entry in entries {
            let name = entry.get("name")?.as_str()?;
            let value = entry.get("value")?.as_str()?;
            if let Some(domain) = entry.get("domain") {
               if !import_domain(domain.as_str()?) {
                  continue;
               }
            }
            if let Some(path) = entry.get("path") {
               if path.as_str()? != "/" {
                  continue;
               }
            }
            insert_import_cookie(&mut jar, name, value)?;
         }
      },
      Value::Object(cookies) if value.get("cookies").is_some() => {
         for (name, value) in cookies {
            insert_import_cookie(&mut jar, name, value.as_str()?)?;
         }
      },
      Value::Object(cookies) => {
         // Bare objects can be session exports with metadata, not just cookie maps.
         for name in [AUTH, CSRF, "twid"] {
            if let Some(value) = cookies.get(name) {
               insert_import_cookie(&mut jar, name, value.as_str()?)?;
            }
         }
      },
      _ => return None,
   }
   let (mut session, jar) = finish_import_jar(jar)?;
   if let Some(username) = value.get("username").and_then(Value::as_str) {
      if !username.is_empty() && !username.chars().any(char::is_control) {
         username.clone_into(&mut session.username);
      }
   }
   Some((session, jar))
}

fn import_domain(domain: &str) -> bool {
   let domain = domain.strip_prefix('.').unwrap_or(domain);
   domain.eq_ignore_ascii_case("x.com") || domain.eq_ignore_ascii_case("twitter.com")
}

fn insert_import_cookie(jar: &mut CookieJar, name: &str, value: &str) -> Option<()> {
   if !valid_cookie(name, value)
      || (matches!(name, AUTH | CSRF | "twid") && jar.get(name).is_some_and(|saved| saved != value))
   {
      return None;
   }
   jar.insert(name.to_owned(), value.to_owned());
   Some(())
}

fn is_hex(field: &str, length: usize) -> bool {
   field.len() == length && field.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_export_with_vault(line: &str) -> Option<(Session, VaultRecord)> {
   for separator in ["----", "|", ":"] {
      if line.contains(separator)
         && let Some(session) = parse_export_with(line, separator)
      {
         let fields: Vec<_> = line.split(separator).map(str::trim).collect();
         let mut vault = synthesize_vault(&session, &BTreeMap::new(), None);
         if let Some(pw) = fields.get(1)
            && !pw.is_empty()
            && !is_hex(pw, 40)
            && !is_hex(pw, 160)
         {
            vault.password = (*pw).to_owned();
         }
         if let Some(email_idx) = fields.iter().position(|f| f.contains('@') && f.contains('.')) {
            vault.email = fields[email_idx].to_owned();
            if let Some(epw) = fields.get(email_idx + 1)
               && !epw.is_empty()
               && !is_hex(epw, 40)
               && !is_hex(epw, 160)
               && !is_oauth_token(epw)
            {
               vault.email_password = (*epw).to_owned();
            }
         }
         if let Some(phone) = fields.iter().find(|f| {
            f.starts_with('+')
               && f.len() >= 8
               && f[1..].bytes().all(|b| b.is_ascii_digit())
         }) {
            vault.phone = (*phone).to_owned();
         }
         return Some((session, vault));
      }
   }
   None
}

fn parse_export(line: &str) -> Option<Session> {
   for separator in ["----", "|", ":"] {
      if line.contains(separator)
         && let Some(session) = parse_export_with(line, separator)
      {
         return Some(session);
      }
   }
   None
}

fn parse_export_with(line: &str, separator: &str) -> Option<Session> {
   let fields: Vec<_> = line.split(separator).map(str::trim).collect();
   let username = *fields.first()?;
   let credentials = fields.get(1..)?;
   let auth_token = credentials
      .iter()
      .copied()
      .rev()
      .find(|field| is_hex(field, 40))?;
   let ct0 = credentials
      .iter()
      .copied()
      .find(|field| is_hex(field, 160))
      .unwrap_or("");
   if username.is_empty() || username.chars().any(char::is_control) {
      return None;
   }
   let mut session = cookie_session(
      username.to_owned(),
      auth_token.to_owned(),
      ct0.to_owned(),
   );
   // A line that carries the account's `OAuth` 1.0a access token, as X's app is
   // given one at login, signs the app's calls with it ([`crate::api::android`]).
   // The cookies are kept too, for the calls the app has no query for.
   if let Some((token, secret)) = oauth_pair(&fields) {
      session.oauth_token = token.to_owned();
      session.oauth_secret = secret.to_owned();
   }
   Some(session)
}

/// An access token and its secret, wherever a line carries them. The token is
/// the account's numeric id, a dash and a run of letters and digits; its secret
/// is the field that follows it.
fn oauth_pair<'a>(fields: &[&'a str]) -> Option<(&'a str, &'a str)> {
   let at = fields.iter().position(|field| is_oauth_token(field))?;
   let secret = fields
      .get(at + 1)
      .copied()
      .filter(|field| is_oauth_secret(field))?;
   Some((fields[at], secret))
}

/// `1234567890123456789-...`: the owner's id and the token X issued it.
fn is_oauth_token(field: &str) -> bool {
   field.split_once('-').is_some_and(|(id, token)| {
      id.len() >= 6
         && id.bytes().all(|byte| byte.is_ascii_digit())
         && token.len() >= 20
         && token.bytes().all(|byte| byte.is_ascii_alphanumeric())
   })
}

/// The secret beside a token: letters and digits, and neither of the two hex
/// cookies a line also carries.
fn is_oauth_secret(field: &str) -> bool {
   (20..=60).contains(&field.len())
      && field.bytes().all(|byte| byte.is_ascii_alphanumeric())
      && !is_hex(field, 40)
      && !is_hex(field, 160)
}

fn cookie_session(username: String, auth_token: String, ct0: String) -> Session {
   Session {
      username,
      auth_token,
      ct0,
      kind: SessionKind::Cookie,
      ..Session::default()
   }
}

fn parse_netscape(text: &str) -> Option<(Session, CookieJar)> {
   let mut jar = CookieJar::new();
   for raw in text.lines() {
      let raw = raw.trim_start_matches(' ');
      let line = if let Some(line) = raw.strip_prefix("#HttpOnly_") {
         line
      } else if raw.starts_with('#') || raw.trim().is_empty() {
         continue;
      } else {
         raw
      };
      let [domain, subdomains, path, secure, expiration, name, value] =
         line.split('\t').collect::<Vec<_>>().try_into().ok()?;
      if !import_domain(domain) {
         continue;
      }
      if !matches!(subdomains, "TRUE" | "FALSE")
         || !matches!(secure, "TRUE" | "FALSE")
         || expiration.parse::<u64>().is_err()
         || !path.starts_with('/')
      {
         return None;
      }
      // The runtime jar is shared across X endpoints, not scoped by path.
      if path != "/" {
         continue;
      }
      insert_import_cookie(&mut jar, name, value)?;
   }
   finish_import_jar(jar)
}

fn finish_import_jar(mut jar: CookieJar) -> Option<(Session, CookieJar)> {
   let auth_token = jar.remove(AUTH).filter(|value| !value.is_empty())?;
   // `ct0` is optional. The settings write that turns search safety off sends
   // `auth_token` alone; X answers 353 and issues a csrf cookie on that
   // response, and the write continues with it.
   let ct0 = jar
      .remove(CSRF)
      .filter(|value| !value.is_empty())
      .unwrap_or_default();
   let username = jar
      .get("twid")
      .and_then(|twid| {
         let twid = twid.trim_matches('"');
         let id = twid
            .strip_prefix("u%3D")
            .or_else(|| twid.strip_prefix("u%3d"))
            .or_else(|| twid.strip_prefix("u="))?;
         (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| format!("x-{id}"))
      })
      .unwrap_or_default();
   Some((cookie_session(username, auth_token, ct0), jar))
}

fn valid_cookie(name: &str, value: &str) -> bool {
   !name.is_empty()
      && name
         .bytes()
         .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
      && value.bytes().all(|b| b.is_ascii_graphic() && b != b';')
}

#[cfg(test)]
mod tests {
   use super::*;

   #[tokio::test]
   async fn stats_coalesces_concurrent_refreshes_after_expiry() {
      use std::sync::atomic::{
         AtomicU32,
         Ordering,
      };

      use tokio::task::yield_now;

      async fn query(calls: &AtomicU32) -> Result<Stats> {
         calls.fetch_add(1, Ordering::Relaxed);
         // Let the other caller see the expired entry before publishing the result.
         yield_now().await;
         Ok(Stats {
            total: 7,
            ..Stats::default()
         })
      }

      let stale = (
         Instant::now().checked_sub(STATS_CACHE_TTL).unwrap(),
         Stats::default(),
      );
      let cache = StdMutex::new(Some(stale));
      let client = Mutex::new(AtomicU32::new(0));
      let request = || AccountStore::stats_with_cache(&cache, &client, query);
      let (first, second) = tokio::join!(request(), request());
      assert_eq!(first.unwrap().total, 7);
      assert_eq!(second.unwrap().total, 7);
      assert_eq!(client.into_inner().into_inner(), 1);
   }

   #[test]
   fn parses_export_lines_and_keeps_auth_token_without_ct0() {
      let auth = "a".repeat(40);
      let ct0 = "b".repeat(160);
      let text = format!(
         "# comment\n \
          first:pass:mail:extra:{ct0}:{auth}\nsecond----pass----mail----{auth}----{ct0}\nthird|p:\
          a*s|mail@example.com|{auth}|{ct0}|3PUPQYSOGDNPMODH\nfourth:p|ass:mail@example.com:\
          {auth}:{ct0}\nmissing:pass:{auth}\n"
      );
      let (accounts, summary) = parse_import(&text);
      assert_eq!(summary.invalid, 0);
      assert_eq!(accounts.len(), 5);
      for ((session, jar), name) in accounts
         .iter()
         .take(4)
         .zip(["first", "second", "third", "fourth"])
      {
         assert_eq!(session.username, name);
         assert_eq!(session.auth_token, auth);
         assert_eq!(session.ct0, ct0);
         assert_eq!(session.kind, SessionKind::Cookie);
         assert!(jar.is_empty());
      }
      assert_eq!(accounts[4].0.username, "missing");
      assert_eq!(accounts[4].0.auth_token, auth);
      assert!(accounts[4].0.ct0.is_empty());
   }

   /// `user:pass:2fa:email:emailPass:2faBackup:oauthToken:oauthSecret:authToken:ct0`,
   /// the export of X's app. The access token and its secret are kept with the
   /// account, so its app calls sign with them; the cookies are kept for the
   /// rest. A line without one is a cookie account as before.
   #[test]
   fn an_export_with_an_access_token_keeps_it() {
      let token = "1234567890123456789-abcDEF0123456789abcDEF0123456789abcdef01";
      let secret = "z9Y8x7W6v5U4t3S2r1Q0p9O8n7M6l5K4j3I2h1G0ABC";
      let auth = "a".repeat(40);
      let ct0 = "b".repeat(160);
      let line = format!("someone9x:pass:SEEDBASE32XYZ:m@e.com:emailpw_99a:BACKUP123:{token}:{secret}:{auth}:{ct0}");
      let session = parse_export(&line).unwrap();
      assert_eq!(session.username, "someone9x");
      assert_eq!(session.oauth_token, token);
      assert_eq!(session.oauth_secret, secret);
      assert_eq!(session.auth_token, auth);
      assert_eq!(session.ct0, ct0);
      // It stays a cookie account: the app's calls favor the token, and the
      // calls the app has no query for still have the cookies.
      assert_eq!(session.kind, SessionKind::Cookie);

      // A plain cookie line has no token to favor, and stays as it was.
      let plain = format!("someone9x:pass:{ct0}:{auth}");
      let session = parse_export(&plain).unwrap();
      assert!(session.oauth_token.is_empty() && session.oauth_secret.is_empty());
      assert_eq!((session.auth_token, session.ct0), (auth.clone(), ct0.clone()));

      // Neither hex cookie is taken for a token or a secret.
      assert!(!is_oauth_token(&auth) && !is_oauth_token(&ct0));
      assert!(!is_oauth_secret(&auth) && !is_oauth_secret(&ct0));
      assert!(is_oauth_token(token) && is_oauth_secret(secret));
   }

   /// The way an import really goes: through the store and back into a pool. The
   /// access token has to come out the other end, or its account would sign in
   /// with cookies after a restart.
   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn an_access_token_survives_an_import_and_a_load() {
      let store = AccountStore::connect().await.unwrap();
      let seed = r#"{"id":1,"username":"seed","kind":"cookie","auth_token":"x","ct0":"y"}"#;
      tokio::fs::write("fixture.jsonl", seed).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let token = "1234567890123456789-abcDEF0123456789abcDEF0123456789abcdef01";
      let secret = "z9Y8x7W6v5U4t3S2r1Q0p9O8n7M6l5K4j3I2h1G0ABCDE";
      let (auth, ct0) = ("c".repeat(40), "d".repeat(160));
      let line = format!("importme:pass:2fa:m@e.com:epw:backup:{token}:{secret}:{auth}:{ct0}");
      let done = store.import_text(&line, AccountPool::View).await.unwrap();
      assert_eq!((done.imported, done.invalid), (1, 0));
      let held = store.load().await.unwrap();
      let account = held.iter().find(|held| held.username == "importme").unwrap();
      assert_eq!((account.oauth_token.as_str(), account.oauth_secret.as_str()), (token, secret));
      assert_eq!((account.auth_token.as_str(), account.ct0.as_str()), (auth.as_str(), ct0.as_str()));
   }

   #[test]
   fn parses_headers_and_json_without_pairing_incomplete_accounts() {
      let text = concat!(
         "Cookie: auth_token=fake-a; ct0=fake-b; lang=en\n",
         "auth_token=missing-csrf\n",
         "ct0=missing-auth\n",
         "{\"username\":\"demo\",\"auth_token\":\"fake-c\",\"ct0\":\"fake-d\"}\n",
         "[{\"name\":\"auth_token\",\"value\":\"fake-e\",\"domain\":\".x.com\"},",
         "{\"name\":\"ct0\",\"value\":\"fake-f\",\"path\":\"/\"}]\n",
         "{\"cookies\":{\"auth_token\":\"fake-g\",\"ct0\":\"\"}}\n",
      );
      let (accounts, summary) = parse_import(text);
      assert_eq!(summary.invalid, 1);
      assert_eq!(accounts.len(), 5);
      assert_eq!(accounts[0].1["lang"], "en");
      assert!(accounts[1].0.ct0.is_empty());
      assert_eq!(accounts[1].0.auth_token, "missing-csrf");
      assert_eq!(accounts[2].0.username, "demo");
      assert_eq!(accounts[3].0.ct0, "fake-f");
      assert_eq!(accounts[4].0.auth_token, "fake-g");
      assert!(accounts[4].0.ct0.is_empty());
   }

   /// A line of the register tool's `sessions.jsonl`, with made-up credentials.
   fn signup_record() -> Value {
      serde_json::json!({
         "username": "briskmeadow1",
         "password": "not-kept",
         "created_at": 1_798_203_443,
         "method": "android",
         "kind": "oauth",
         "oauth_token": "1234567890123456789-abcDEF0123456789abcDEF01234567",
         "oauth_secret": "z9Y8x7W6v5U4t3S2r1Q0p9O8n7M6l5K4j3I2h1G0ABCDE",
         "user_id": "1234567890123456789",
         "device": {
            "brand": "google",
            "model": "Pixel 10 Pro XL",
            "sdkInt": 36,
            "clientUuid": "11111111-2222-4333-8444-555555555555",
            "trustedDeviceId": "66666666-7777-4888-8999-aaaaaaaaaaaa",
            "deviceId": "0123456789abcdef",
            "userAgent": "TwitterAndroid/12.54.2-prod.01 (312542001-r-01) Pixel+10+Pro+XL/16 (Google;Pixel 10 Pro XL;google;mustang;0;;1;2015)",
            "osVersionNumber": "Pixel+10+Pro+XL/16.",
            "app": {
               "version": "12.54.2-prod.01",
               "build": "312542001-r-01",
               "versionCode": "312542001",
               "flavor": "beta",
               "apiVersion": "5"
            },
            "props": { "ro.product.model": "Pixel 10 Pro XL" }
         },
         "contact": { "kind": "email", "value": "someone@example.com" },
         "proxy": { "provider": "evomi", "protocol": "socks5", "ip": "203.0.113.10", "asn": 7018 },
         "keybox_brand": "oneplus",
         "prelude_dispatch_id": "00000000-1111-7222-8333-444444444444",
         "guest_token": "2136446000000000000"
      })
   }

   #[test]
   fn a_registered_account_is_imported_with_its_phone() {
      let record = signup_record();
      let (accounts, summary) = parse_import(&format!("{record}\n{record}\n"));
      assert_eq!((accounts.len(), summary.invalid), (2, 0));
      let (session, jar) = &accounts[0];
      assert!(jar.is_empty() && session.auth_token.is_empty() && session.ct0.is_empty());
      assert_eq!(session.kind, SessionKind::OAuth);
      assert_eq!(session.username, "briskmeadow1");
      assert_eq!(session.oauth_token, record["oauth_token"].as_str().unwrap());
      assert_eq!(session.oauth_secret, record["oauth_secret"].as_str().unwrap());

      // The phone is what was written down, to the last field, and still is
      // once it has been through the store.
      let stored = session_body(session).unwrap();
      let loaded: Session = serde_json::from_value(stored.clone()).unwrap();
      assert_eq!(loaded.signup, session.signup);
      assert_eq!(stored["signup"]["device"], record["device"]);
      assert_eq!(stored["signup"]["guest_token"], record["guest_token"]);
      assert_eq!(stored["signup"]["keybox_brand"], "oneplus");
      // So is all else that was written down of the signup, but no credential.
      for name in ["proxy", "contact", "created_at", "method", "user_id", "prelude_dispatch_id"] {
         assert_eq!(stored["signup"][name], record[name], "{name}");
      }
      for name in ["username", "password", "kind", "oauth_token", "oauth_secret"] {
         assert!(stored["signup"].get(name).is_none(), "{name}");
      }
      assert!(!stored.to_string().contains("not-kept"));

      // One line alone is read the same way.
      assert_eq!(parse_import(&record.to_string()).0.len(), 1);
   }

   #[test]
   fn a_registered_account_missing_what_it_presents_is_skipped() {
      for name in ["oauth_token", "oauth_secret", "guest_token", "username"] {
         let mut record = signup_record();
         record[name] = "".into();
         let (accounts, summary) = parse_import(&record.to_string());
         assert_eq!((accounts.len(), summary.invalid), (0, 1), "{name}");
      }
      for name in ["userAgent", "clientUuid", "trustedDeviceId", "deviceId", "model", "osVersionNumber"] {
         let mut record = signup_record();
         record["device"].as_object_mut().unwrap().remove(name);
         assert_eq!(parse_import(&record.to_string()).1.invalid, 1, "{name}");
      }
      // A header cannot carry a line break, nor the signed JSON a quote.
      for value in ["a\nb", "a\"b"] {
         let mut record = signup_record();
         record["device"]["model"] = value.into();
         assert_eq!(parse_import(&record.to_string()).1.invalid, 1, "{value:?}");
      }
      // A record from before the phone was saved would go out as another one.
      let mut record = signup_record();
      record.as_object_mut().unwrap().remove("device");
      assert_eq!(parse_import(&record.to_string()).1.invalid, 1);
   }

   #[test]
   fn a_phone_brings_the_key_it_enrolled() {
      const ACCOUNT: &str = "1234567890123456789";
      const UUID: &str = "11111111-2222-4333-8444-555555555555";
      let key = p256::SecretKey::random(&mut rand_core::OsRng);
      let private_key = attest_key::write(&key).unwrap();
      let import = |token: String, private_key: &str| {
         let mut record = signup_record();
         record["attestation"] = serde_json::json!({ "token": token, "private_key": private_key });
         let (mut accounts, summary) = parse_import(&record.to_string());
         assert_eq!((accounts.len(), summary.invalid), (1, 0));
         accounts.remove(0).0
      };
      let token = attest_key::token_for(&key, ACCOUNT, UUID, 1_798_240_000);
      let session = import(token.clone(), &private_key);
      let held = session.attestation.as_deref().unwrap();
      assert_eq!((&held.token, &held.private_key), (&token, &private_key));
      assert_eq!(held.expires_at, 1_798_240_000);
      // It is a credential, and no part of what is kept of the signup.
      let stored = session_body(&session).unwrap().to_string();
      assert!(!stored.contains(&token) && !stored.contains(&private_key));
      assert!(!format!("{session:?}").contains(&private_key));

      // One of another account, phone or key is left out, and the account is not.
      let other = p256::SecretKey::random(&mut rand_core::OsRng);
      for token in [
         attest_key::token_for(&key, "99", UUID, 1_798_240_000),
         attest_key::token_for(&key, ACCOUNT, "another-phone", 1_798_240_000),
         attest_key::token_for(&other, ACCOUNT, UUID, 1_798_240_000),
         "not a token".to_owned(),
      ] {
         assert!(import(token, &private_key).attestation.is_none());
      }
   }

   #[test]
   fn parses_one_netscape_jar_with_http_only_and_twid() {
      let text = concat!(
         "\u{feff}# Netscape HTTP Cookie File\r\n",
         "#HttpOnly_.x.com\tTRUE\t/\tTRUE\t0\tauth_token\ttest-auth\r\n",
         ".x.com\tTRUE\t/\tTRUE\t0\tct0\ttest-ct0\r\n",
         ".x.com\tTRUE\t/\tTRUE\t0\ttwid\tu%3D123456\r\n",
         ".x.com\tTRUE\t/\tTRUE\t0\tlang\ten\r\n",
         ".example.org\tTRUE\t/\tTRUE\t0\tauth_token\twrong\r\n",
      );
      let (accounts, summary) = parse_import(text);
      assert_eq!(summary.invalid, 0);
      let [(session, jar)] = accounts.as_slice() else {
         panic!("expected one account")
      };
      assert_eq!(session.username, "x-123456");
      assert_eq!(session.auth_token, "test-auth");
      assert_eq!(session.ct0, "test-ct0");
      assert_eq!(jar.len(), 2);
      assert_eq!(jar["lang"], "en");
   }

   #[test]
   fn a_netscape_jar_needs_auth_token_and_rejects_conflicts() {
      let auth = ".twitter.com\tTRUE\t/\tTRUE\t0\tauth_token\ta";
      let (accounts, summary) = parse_import(auth);
      assert_eq!(summary.invalid, 0);
      assert_eq!(accounts.len(), 1);
      assert_eq!(accounts[0].0.auth_token, "a");
      assert!(accounts[0].0.ct0.is_empty());

      let csrf = ".twitter.com\tTRUE\t/\tTRUE\t0\tct0\tc";
      let conflict = ".x.com\tTRUE\t/\tTRUE\t0\tauth_token\tb";
      let (accounts, summary) = parse_import(&format!("{auth}\n{csrf}\n{conflict}"));
      assert!(accounts.is_empty());
      assert_eq!(summary.invalid, 1);

      let (accounts, summary) = parse_import(csrf);
      assert!(accounts.is_empty());
      assert_eq!(summary.invalid, 1);
   }

   #[test]
   fn legacy_audit_keeps_order_and_pools_but_rejects_id_collisions() {
      let source = "{\"id\":42,\"pool\":\"Search\",\"auth_token\":\"fake\"}\n{\"id\":5,\"\
                    auth_token\":\"fake\"}";
      let (sessions, ids) = audit_legacy(source).unwrap();
      assert_eq!(
         sessions
            .iter()
            .map(|session| session.id)
            .collect::<Vec<_>>(),
         [42, 5]
      );
      assert_eq!(sessions[0].pool, "Search");
      assert_eq!(sessions[1].pool, "");
      assert_eq!(ids.len(), 2);
      assert!(audit_legacy(&format!("{source}\n{{\"id\":42}}")).is_err());
      assert!(audit_legacy(&format!("{source}\ninvalid")).is_err());
   }

   #[test]
   fn sessions_jsonl_signup_preserves_device_and_release() {
      let token = "2136741557504004096-abcDEF0123456789abcDEF01234567";
      let secret = "z9Y8x7W6v5U4t3S2r1Q0p9O8n7M6l5K4j3I2h1G0ABCDE";
      let line = serde_json::json!({
         "username": "synthuser01",
         "password": "synthpassword",
         "created_at": 1_798_273_873,
         "method": "android",
         "kind": "oauth",
         "oauth_token": token,
         "oauth_secret": secret,
         "user_id": "2136741557504004096",
         "device": {
            "brand": "nothing",
            "model": "A069P",
            "release": "17",
            "securityPatch": "2026-09-01",
            "seed": "5a3786d4e19c14df1137adcb6b7eab4bcd24c00748294764460e6fc92d25932e",
            "clientUuid": "b7d0d4a2-6777-4a08-af67-5422dbb82131",
            "trustedDeviceId": "e99fc869-2d41-4872-a156-c2a942735029",
            "deviceId": "226af32b4d872ca5",
            "userAgent": "TwitterAndroid/12.54.3-prod.01 (312543001-r-01) A069P/17 (Nothing;A069P;Nothing;FroggerPro;0;;1;2015)",
            "osVersionNumber": "A069P/17.",
            "app": {
               "version": "12.54.3-prod.01",
               "build": "312543001-r-01",
               "versionCode": "312543001",
               "flavor": "beta",
               "apiVersion": "5",
               "androidRelease": "17"
            },
            "storageTotalBytes": 472_105_342_112_i64,
            "storageFreeBytes": 148_673_251_328_i64
         },
         "keybox_brand": "xiaomi",
         "guest_token": "2136741476402913681",
         "x_attest_token": "eyJ0.e30.c2ln",
         "x_attest_signature": "sig",
         "attest_key_id": "b7d0d4a2-6777-4a08-af67-5422dbb82131-6708306957060358"
      })
      .to_string();

      let (accounts, summary) = parse_import(&line);
      assert_eq!(summary.invalid, 0);
      assert_eq!(accounts.len(), 1);
      let signup = accounts[0].0.signup.as_deref().unwrap();
      assert_eq!(signup.device.model, "A069P");
      assert_eq!(
         signup.device.user_agent,
         "TwitterAndroid/12.54.3-prod.01 (312543001-r-01) A069P/17 \
          (Nothing;A069P;Nothing;FroggerPro;0;;1;2015)"
      );
      assert_eq!(signup.device.client_uuid, "b7d0d4a2-6777-4a08-af67-5422dbb82131");
      assert_eq!(signup.keybox_brand, "xiaomi");
      assert_eq!(
         signup.app_release(),
         Some((
            "12.54.3-prod.01".to_owned(),
            "312543001-r-01".to_owned(),
            "312543001".to_owned(),
         ))
      );
      let signups = imported_signups(&line);
      assert_eq!(signups.len(), 1);
   }

   #[test]
   fn demoted_session_body_keeps_empty_pool_and_records_search_origin() {
      let mut saved: Session =
         serde_json::from_str(r#"{"id":45,"pool":"","demoted_from":"search","auth_token":"a"}"#)
            .unwrap();
      assert!(saved.pool.is_empty());
      assert_eq!(saved.demoted_from, "search");
      let (_, limits) = saved.clone().into_credentials_and_limits();
      assert!(!limits.search_only);
      assert!(limits.demoted_from_search);

      SEARCH.clone_into(&mut saved.pool);
      saved.demoted_from.clear();
      let (_, restored_limits) = saved.into_credentials_and_limits();
      assert!(restored_limits.search_only);
      assert!(!restored_limits.demoted_from_search);
   }

   /// The server process answering the store, if one is.
   async fn backend(store: &AccountStore) -> Option<i32> {
      let row = store
         .client
         .lock()
         .await
         .query_one("SELECT pg_backend_pid()", &[])
         .await
         .ok()?;
      Some(row.get(0))
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn a_connection_the_server_closed_is_reopened() {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      assert!(url.starts_with("host=/tmp/teapot-runtime-test-"));
      let store = AccountStore::connect().await.unwrap();
      let closed = backend(&store).await.unwrap();
      // What a restart does to every session, and recovery from a crashed
      // backend with it.
      let _ = store
         .client
         .lock()
         .await
         .batch_execute("SELECT pg_terminate_backend(pg_backend_pid())")
         .await;
      timeout(Duration::from_secs(10), async {
         while backend(&store).await.is_none_or(|pid| pid == closed) {
            sleep(Duration::from_millis(10)).await;
         }
      })
      .await
      .unwrap();
      store.recent_import_batches().await.unwrap();
   }

   #[test]
   fn parse_signup_with_vault_captures_password_cookies_and_contact() {
      let mut record = signup_record();
      record["email_password"] = serde_json::json!("mailpw123");
      record["auth_token"] = serde_json::json!("a".repeat(40));
      record["ct0"] = serde_json::json!("b".repeat(160));
      record["cookies"] = serde_json::json!({
         "personalization_id": "v1_xyz",
         "guest_id": "v1%3A999"
      });
      let (rows, summary) = parse_import_with_vault(&record.to_string());
      assert_eq!((rows.len(), summary.invalid), (1, 0));
      let (session, jar, vault_opt) = &rows[0];
      assert_eq!(jar.get("personalization_id").map(String::as_str), Some("v1_xyz"));
      let vault = vault_opt.as_ref().expect("vault extracted");
      assert_eq!(vault.username, "briskmeadow1");
      assert_eq!(vault.password, "not-kept");
      assert_eq!(vault.email, "someone@example.com");
      assert_eq!(vault.email_password, "mailpw123");
      assert_eq!(vault.auth_token, "a".repeat(40));
      assert_eq!(vault.ct0, "b".repeat(160));
      assert_eq!(vault.cookies.get("personalization_id").map(String::as_str), Some("v1_xyz"));
      assert!(vault.user_agent().starts_with("TwitterAndroid/"));

      let details = vault.buyer_details();
      let details_s = details.to_string();
      assert!(details_s.contains("TwitterAndroid/"));
      assert!(details_s.contains("request_headers"));
      assert!(!details_s.contains("keybox"));
      assert!(!details_s.contains("castle"));
      assert!(!details_s.contains("attest"));

      let line = vault.format_export_line();
      assert!(line.starts_with("briskmeadow1:not-kept:someone@example.com:mailpw123::1234567890123456789:"));
      assert!(line.contains("TwitterAndroid/"));
      assert!(line.contains("personalization_id=v1_xyz"));

      // Stored account_sessions.body keeps operational signup metadata without password/cookies.
      let stored = session_body(session).unwrap();
      assert!(stored["signup"].get("password").is_none());
      assert!(stored["signup"].get("cookies").is_none());
      assert!(stored["signup"].get("email_password").is_none());
   }
}
