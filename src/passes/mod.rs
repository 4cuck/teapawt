//! Paid search pass: a login, a browser session and whitelisted addresses
//! that skip the search checkbox.
//!
//! Postgres holds every account, order, session and address. This process
//! keeps a copy of who may search, so the gate never waits on the database
//! and a flood of searches never reaches it. Visitor search limits share
//! that index, but are enforced in every search-gate mode.

pub(crate) mod limits;
mod mail;
mod pay;
mod secret;

use std::{
   collections::HashMap,
   env,
   net::IpAddr,
   sync::{
      Arc,
      PoisonError,
      RwLock,
   },
   time::Duration,
};

use axum::http::{
   HeaderMap,
   header,
};
use axum_extra::extract::CookieJar;
use tokio::sync::{
   Mutex,
   Semaphore,
};
use tokio_postgres::{
   Client,
   NoTls,
};

pub use self::secret::{
   valid_order_id,
   valid_token,
};
use crate::{
   api::budget::{
      self,
      ClientKey,
   },
   config::Config,
   donations::{
      self,
      PayError,
   },
   paygate,
   paygate_ledger::{
      NewInvoice,
      PayGateLedger,
   },
};

/// Cloudflare skips its cache on search paths only when the Cookie header
/// contains `search_pass=`, so this name has to end that way.
pub const SESSION_COOKIE: &str = "paid_search_pass";
/// `{order id}.{claim token}`: which browser may collect a new login.
pub const ORDER_COOKIE: &str = "pass_order";
/// Set by the purchase page. Missing on the POST means cookies are blocked.
pub const CHECK_COOKIE: &str = "pass_check";
pub const SESSION_DAYS: i64 = 180;
/// What one payment adds. Longer than any month, so a card renewal is in
/// before the pass would lapse.
pub const PASS_DAYS: i64 = 31;
/// A one-time add-on. Only days covered by a paid pass consume this time.
pub const BOOST_DAYS: i64 = 31;
pub const MAX_ADDRESSES: usize = 5;
/// Keys one pass can hold. Each is 256 random bits; the table stores the hash.
pub const MAX_KEYS: usize = 5;
pub const DAY: i64 = 86_400;
/// The pass account that issues passes by hand from its own pass page.
/// Bought logins are always `pass-…`, so no checkout can make this name.
pub const ADMIN_USERNAME: &str = "admin";
/// Longest pass one hand-issued grant can add.
pub const MAX_GRANT_DAYS: i64 = 366;
const HOUR: i64 = 3600;
/// Card and LZT orders are read back from the provider this long.
const PENDING_WINDOW: i64 = 2 * DAY;
/// An emailed reset changes an account's password at most this often.
const RESET_GAP: i64 = 600;
const CHECKOUT_WINDOW: i64 = 600;
const CHECKOUTS_PER_WINDOW: usize = 5;
const UPKEEP_EVERY: Duration = Duration::from_secs(60);
/// Upkeep rounds between subscription checks and between rereads of older
/// open checkouts.
const SLOW_ROUNDS: u64 = 15;
const DESCRIPTION: &str = "Search pass, one month";
const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";

// All pack clocks stop at paid_until. Move each unexpired slot forward by
// the unpaid gap, whether the pass is renewed, gifted or extended by Stripe.
// $2 is the resumption time.
const RESUME_BOOST: &str = "boost_until = CASE WHEN boost_until > paid_until
   THEN boost_until + GREATEST($2 - paid_until, 0) ELSE boost_until END,
   boost_ends = ARRAY(SELECT slot + GREATEST($2 - paid_until, 0)
                      FROM unnest(boost_ends) AS slot WHERE slot > LEAST(paid_until, $2))";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS pass_accounts (
   id bigserial PRIMARY KEY,
   username text NOT NULL UNIQUE,
   password_hash text NOT NULL DEFAULT '',
   email text NOT NULL DEFAULT '',
   paid_until bigint NOT NULL DEFAULT 0,
   stripe_subscription text NOT NULL DEFAULT '',
   renews boolean NOT NULL DEFAULT false,
   reset_at bigint NOT NULL DEFAULT 0,
   created_at bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS pass_accounts_email ON pass_accounts (lower(email)) WHERE email <> '';
ALTER TABLE pass_accounts ADD COLUMN IF NOT EXISTS boost_until bigint NOT NULL DEFAULT 0;
ALTER TABLE pass_accounts ADD COLUMN IF NOT EXISTS boost_ends bigint[] NOT NULL DEFAULT '{}';
ALTER TABLE pass_accounts ADD COLUMN IF NOT EXISTS search_override jsonb;
CREATE TABLE IF NOT EXISTS pass_search_limits (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL
);
CREATE TABLE IF NOT EXISTS pass_orders (
   id text PRIMARY KEY,
   provider text NOT NULL,
   cents bigint NOT NULL,
   email text NOT NULL DEFAULT '',
   origin text NOT NULL DEFAULT '',
   claim_hash text NOT NULL,
   account_id bigint REFERENCES pass_accounts (id),
   renewal boolean NOT NULL DEFAULT false,
   checkout_ref text NOT NULL DEFAULT '',
   status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'paid')),
   provider_ref text NOT NULL DEFAULT '',
   created_at bigint NOT NULL,
   paid_at bigint NOT NULL DEFAULT 0
);
ALTER TABLE pass_orders ADD COLUMN IF NOT EXISTS boost boolean NOT NULL DEFAULT false
   CHECK (NOT boost OR (account_id IS NOT NULL AND NOT renewal));
ALTER TABLE pass_orders ADD COLUMN IF NOT EXISTS boost_packs smallint
   CHECK (boost_packs IS NULL OR (boost AND boost_packs BETWEEN 1 AND 16));
CREATE UNIQUE INDEX IF NOT EXISTS pass_orders_payment ON pass_orders (provider, provider_ref)
   WHERE provider_ref <> '';
CREATE INDEX IF NOT EXISTS pass_orders_pending ON pass_orders (created_at) WHERE status = \
                      'pending';
CREATE TABLE IF NOT EXISTS pass_sessions (
   token_hash text PRIMARY KEY,
   account_id bigint NOT NULL REFERENCES pass_accounts (id) ON DELETE CASCADE,
   expires_at bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS pass_ips (
   client_key text NOT NULL,
   account_id bigint NOT NULL REFERENCES pass_accounts (id) ON DELETE CASCADE,
   created_at bigint NOT NULL,
   PRIMARY KEY (client_key, account_id)
);
CREATE TABLE IF NOT EXISTS pass_keys (
   key_hash text PRIMARY KEY,
   account_id bigint NOT NULL REFERENCES pass_accounts (id) ON DELETE CASCADE,
   label text NOT NULL,
   created_at bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS pass_keys_account ON pass_keys (account_id, created_at);
";

#[derive(Debug)]
pub struct PassError(pub String);

impl std::fmt::Display for PassError {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter.write_str(&self.0)
   }
}

impl From<tokio_postgres::Error> for PassError {
   fn from(err: tokio_postgres::Error) -> Self {
      Self(format!("postgres: {err}"))
   }
}

impl From<PayError> for PassError {
   fn from(err: PayError) -> Self {
      Self(err.0)
   }
}

pub struct NewOrder<'a> {
   pub provider:   &'a str,
   pub email:      &'a str,
   /// Set when a signed-in pass is buying more time or a boost.
   pub account_id: Option<i64>,
   /// The offer displayed to the customer, absent for normal pass orders.
   pub boost:      Option<&'a str>,
   pub origin:     &'a str,
}

pub struct Order {
   pub id:           String,
   pub provider:     String,
   pub cents:        i64,
   pub email:        String,
   pub account_id:   Option<i64>,
   pub renewal:      bool,
   pub boost_packs:  Option<i16>,
   pub checkout_ref: String,
   pub paid:         bool,
}

/// A payment reported by a provider.
pub struct Payment<'a> {
   pub order_id:     &'a str,
   pub provider:     &'a str,
   /// The provider's id for the payment. One payment settles one order.
   pub reference:    &'a str,
   pub cents:        i64,
   pub subscription: Option<&'a str>,
}

struct Settled {
   account_id: i64,
   fresh:      bool,
   new_pass:   bool,
   email:      String,
   origin:     String,
}

struct Login {
   username:   String,
   password:   String,
   paid_until: i64,
}

pub struct Account {
   pub id:         i64,
   pub username:   String,
   pub email:      String,
   pub paid_until: i64,
   pub boosts:     limits::Boosts,
   pub renews:     bool,
   pub card:       bool,
   pub addresses:  Vec<String>,
   /// Display prefixes (`tpk_` plus 8 hex digits). The secret is not stored.
   pub keys:       Vec<String>,
}

/// Administrator's directory entry. Never includes credentials or key hashes.
pub(crate) struct PassCustomer {
   pub id:          i64,
   pub username:    String,
   pub email:       String,
   pub paid_until:  i64,
   pub boost_packs: usize,
   pub has_api_key: bool,
}

impl Account {
   pub fn is_admin(&self) -> bool {
      self.username == ADMIN_USERNAME
   }

   pub(crate) fn boost_status(&self, at: i64) -> limits::BoostStatus {
      self.boosts.status(at.min(self.paid_until))
   }
}

pub enum Claim {
   /// The login was made just now and is shown once.
   Issued {
      session:    String,
      username:   String,
      password:   String,
      paid_until: i64,
      emailed:    bool,
   },
   /// The password went out before, on this page or by email.
   SignedIn {
      session:    String,
      username:   String,
      paid_until: i64,
   },
   Refused,
}

pub enum Listing {
   Added,
   Full,
   AlreadyListed,
}

/// A new API key, or the cap.
pub enum Minted {
   /// The only copy of the secret.
   Created(String),
   Full,
}

/// A pass the operator issued. `password` is `None` when an existing
/// account on that email was extended instead, which keeps its login.
pub struct Granted {
   pub username:   String,
   pub password:   Option<String>,
   pub paid_until: i64,
   pub extended:   bool,
}

#[derive(Default)]
struct Index {
   admin_id:     Option<i64>,
   paid_until:   HashMap<i64, i64>,
   boosts:       HashMap<i64, limits::Boosts>,
   saved_limits: Option<limits::SearchLimits>,
   overrides:    HashMap<i64, limits::SearchOverride>,
   sessions:     HashMap<String, i64>,
   addresses:    HashMap<String, Vec<i64>>,
   /// SHA-256 of an API key, mapped to `(account_id, label)`.
   keys:         HashMap<String, (i64, String)>,
}

#[derive(Clone, Debug)]
struct PresentedKey {
   account_id: i64,
   label:      Option<String>,
}

/// Authenticated Search Pass caller resolved from the in-memory index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PassIdentity {
   pub account_id: i64,
   pub auth_kind:  &'static str,
   pub key_label:  String,
}

tokio::task_local! {
   /// Set for a request that sent the API key of a pass that is paid up,
   /// carrying the owning account id and key label. The key is checked once
   /// where the request comes in, and every later question about the pass
   /// reads this.
   static PRESENTED_KEY: PresentedKey;
}

/// Run `future` as a request that sent a live API key owned by `account_id`.
#[cfg(test)]
pub async fn scope_presented<F: std::future::Future>(account_id: i64, future: F) -> F::Output {
   PRESENTED_KEY
      .scope(
         PresentedKey {
            account_id,
            label: None,
         },
         future,
      )
      .await
}

/// Run `future` as a request that sent a live API key owned by `account_id`
/// with its stored key prefix `label` (e.g. `tpk_1a2b3c4d`).
pub async fn scope_presented_with_label<F: std::future::Future>(
   account_id: i64,
   label: String,
   future: F,
) -> F::Output {
   PRESENTED_KEY
      .scope(
         PresentedKey {
            account_id,
            label: Some(label),
         },
         future,
      )
      .await
}

/// Account id of the live API key presented on this request, if any.
pub(crate) fn presented_account_id() -> Option<i64> {
   PRESENTED_KEY.try_with(|key| key.account_id).ok()
}

/// Label of the live API key presented on this request, if any.
pub(crate) fn presented_key_label() -> Option<String> {
   PRESENTED_KEY.try_with(|key| key.label.clone()).ok().flatten()
}

/// Whether this request sent an API key for a pass that is still paid up.
fn holds_key() -> bool {
   presented_account_id().is_some()
}

/// A canonical API key from `Authorization: Bearer` or `X-Api-Key`.
///
/// Anything that is not `tpk_` plus 64 hex digits is ignored, so a guessed
/// or truncated value never reaches the hash table.
#[must_use]
pub fn presented_api_key(headers: &HeaderMap) -> Option<String> {
   let bearer = headers
      .get(header::AUTHORIZATION)
      .and_then(|value| value.to_str().ok())
      .map(str::trim)
      .and_then(|value| {
         value
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bearer "))
            .then(|| value[7..].trim())
      });
   let named = headers
      .get("x-api-key")
      .and_then(|value| value.to_str().ok())
      .map(str::trim);
   bearer
      .into_iter()
      .chain(named)
      .find_map(secret::canonical_api_key)
}

/// The same key from `?key=` in a feed's address. A feed reader on a phone is
/// given an address and can send nothing else: no header, no cookie.
///
/// Only the RSS routes ask for it. Anywhere else, a key in a URL would end up
/// in browser histories and shared links with nothing gained.
#[must_use]
pub fn feed_url_key(query: &str) -> Option<String> {
   form_urlencoded::parse(query.as_bytes())
      .filter(|&(ref name, _)| name == "key")
      .find_map(|(_, value)| secret::canonical_api_key(&value))
}

/// Long-lived connections retain only the key's lookup digest, never the
/// token or a permanent grant. A new lookup sees revocations and expiry.
#[derive(Clone)]
pub(crate) struct ApiKeyHash(String);

impl ApiKeyHash {
   pub(crate) fn from_headers(headers: &HeaderMap) -> Option<Self> {
      presented_api_key(headers).map(|key| Self(secret::digest(&key)))
   }
}

impl Index {
   fn active(&self, account: i64, now: i64) -> bool {
      self
         .paid_until
         .get(&account)
         .is_some_and(|until| *until > now)
   }

   fn address_account(&self, now: i64) -> Option<i64> {
      // The same address may be listed on multiple passes. A reload must
      // not change which allowance it draws from based on SQL row order.
      let client = budget::current_client()?;
      self
         .addresses
         .get(client.as_str())?
         .iter()
         .copied()
         .filter(|&id| self.active(id, now))
         .min()
   }

   fn request_account(&self, jar: Option<&CookieJar>, now: i64) -> Option<i64> {
      presented_account_id()
         .or_else(|| {
            jar.and_then(session_hash)
               .and_then(|hash| self.sessions.get(&hash).copied())
               .filter(|&id| self.active(id, now))
         })
         .or_else(|| self.address_account(now))
   }

   /// Whether `hash` is an API key for a pass that is still paid up,
   /// returning the owning account id and key label.
   fn key_identity(&self, hash: &str, now: i64) -> Option<(i64, String)> {
      let (id, label) = self.keys.get(hash)?;
      self.active(*id, now).then(|| (*id, label.clone()))
   }

   /// Whether `hash` is an API key for a pass that is still paid up,
   /// returning the owning account id.
   #[cfg(test)]
   fn key_account(&self, hash: &str, now: i64) -> Option<i64> {
      self.key_identity(hash, now).map(|(id, _)| id)
   }

   fn request_identity(&self, jar: Option<&CookieJar>, now: i64) -> Option<PassIdentity> {
      if let Some(account_id) = presented_account_id() {
         let key_label = presented_key_label().unwrap_or_else(|| "api_key".to_owned());
         return Some(PassIdentity {
            account_id,
            auth_kind: "api_key",
            key_label,
         });
      }
      if let Some(account_id) = jar
         .and_then(session_hash)
         .and_then(|hash| self.sessions.get(&hash).copied())
         .filter(|&id| self.active(id, now))
      {
         return Some(PassIdentity {
            account_id,
            auth_kind: "cookie",
            key_label: "cookie".to_owned(),
         });
      }
      self.address_account(now).map(|account_id| {
         PassIdentity {
            account_id,
            auth_kind: "ip",
            key_label: "ip".to_owned(),
         }
      })
   }

   /// Whether `hash` is an API key for a pass that is still paid up.
   #[cfg(test)]
   fn key_active(&self, hash: &str, now: i64) -> bool {
      self.key_account(hash, now).is_some()
   }
}

pub struct PassStore {
   config:    Arc<Config>,
   db:        Mutex<Option<Client>>,
   index:     RwLock<Index>,
   searches:  std::sync::Mutex<limits::Counters>,
   /// PBKDF2 runs on blocking threads. This keeps a flood of logins from
   /// taking all of them.
   hashing:   Semaphore,
   checkouts: std::sync::Mutex<HashMap<String, Vec<i64>>>,
}

fn now() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

/// `November 30, 2026`, UTC.
pub fn date(unix: i64) -> String {
   let format = time::macros::format_description!("[month repr:long] [day padding:none], [year]");
   time::OffsetDateTime::from_unix_timestamp(unix)
      .ok()
      .and_then(|at| at.format(format).ok())
      .unwrap_or_default()
}

async fn connect() -> Result<Client, PassError> {
   let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
   let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
   tokio::spawn(async move {
      if let Err(err) = connection.await {
         tracing::warn!("postgres pass connection closed: {err}");
      }
   });
   client.batch_execute(SCHEMA).await?;
   Ok(client)
}

fn session_hash(jar: &CookieJar) -> Option<String> {
   jar.get(SESSION_COOKIE)
      .map(axum_extra::extract::cookie::Cookie::value)
      .filter(|token| secret::valid_token(token))
      .map(secret::digest)
}

impl PassStore {
   pub async fn open(config: Arc<Config>) -> Arc<Self> {
      let store = Arc::new(Self {
         config,
         db: Mutex::new(None),
         index: RwLock::default(),
         searches: std::sync::Mutex::default(),
         hashing: Semaphore::new(4),
         checkouts: std::sync::Mutex::default(),
      });
      store.reload().await;
      store
   }

   /// Run `work` on the connection, opening it first if it is closed.
   async fn with<T>(
      &self,
      work: impl AsyncFnOnce(&mut Client) -> Result<T, PassError>,
   ) -> Result<T, PassError> {
      let mut db = self.db.lock().await;
      if db.as_ref().is_none_or(Client::is_closed) {
         *db = Some(connect().await?);
      }
      let client = db
         .as_mut()
         .ok_or_else(|| PassError("no database connection".into()))?;
      work(client).await
   }

   /// Read who may search back from Postgres.
   pub async fn reload(&self) {
      let now = now();
      let loaded = self
         .with(async |db| {
            let mut index = Index::default();
            index.read_limits(db, self.config.search_limits).await?;
            for row in db
               .query(
                  "SELECT id, username, paid_until, boost_until, search_override, boost_ends FROM \
                   pass_accounts",
                  &[],
               )
               .await?
            {
               let id: i64 = row.get(0);
               let username: String = row.get(1);
               let paid_until: i64 = row.get(2);
               if username == ADMIN_USERNAME {
                  index.admin_id = Some(id);
               }
               index.paid_until.insert(id, paid_until);
               let boost_until: i64 = row.get(3);
               if boost_until > now && paid_until > now {
                  index
                     .boosts
                     .insert(id, limits::Boosts::from_db(boost_until, row.get(5)));
               }
               if let Some(body) = row.get::<_, Option<serde_json::Value>>(4) {
                  match serde_json::from_value::<limits::SearchOverride>(body) {
                     Ok(rule) if rule.validate().is_ok() => {
                        index.overrides.insert(id, rule);
                     },
                     _ => {
                        tracing::warn!(
                           account_id = id,
                           "invalid search override; using plan limits"
                        )
                     },
                  }
               }
            }
            for row in db
               .query(
                  "SELECT token_hash, account_id FROM pass_sessions WHERE expires_at > $1",
                  &[&now],
               )
               .await?
            {
               index.sessions.insert(row.get(0), row.get(1));
            }
            for row in db
               .query("SELECT client_key, account_id FROM pass_ips", &[])
               .await?
            {
               index
                  .addresses
                  .entry(row.get(0))
                  .or_default()
                  .push(row.get(1));
            }
            for row in db
               .query("SELECT key_hash, account_id, label FROM pass_keys", &[])
               .await?
            {
               index.keys.insert(row.get(0), (row.get(1), row.get(2)));
            }
            *self.index.write().unwrap_or_else(PoisonError::into_inner) = index;
            Ok(())
         })
         .await;
      if let Err(err) = loaded {
         tracing::warn!("search passes were not reloaded: {err}");
      }
   }

   /// Whether this request may search without the checkbox: a signed-in pass,
   /// an API key, or a whitelisted address, any of them still paid up.
   pub fn admits(&self, jar: &CookieJar) -> bool {
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .request_account(Some(jar), now())
         .is_some()
   }

   /// Whether `key` belongs to a pass that is still paid up, returning its
   /// owning account id and stored prefix label.
   #[must_use]
   pub fn accept_key_identity(&self, key: &str) -> Option<(i64, String)> {
      let canonical = secret::canonical_api_key(key)?;
      self.key_owner_with_label(&ApiKeyHash(secret::digest(&canonical)))
   }

   /// Whether `key` belongs to a pass that is still paid up, returning its
   /// owning account id.
   #[must_use]
   pub fn accept_key_account(&self, key: &str) -> Option<i64> {
      self.accept_key_identity(key).map(|(id, _)| id)
   }

   pub(crate) fn key_owner_with_label(&self, hash: &ApiKeyHash) -> Option<(i64, String)> {
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .key_identity(&hash.0, now())
   }

   /// Identify the active Search Pass account backing this request (API key,
   /// signed-in cookie, or whitelisted IP) from the in-memory index.
   #[must_use]
   pub fn identify_request(&self, jar: Option<&CookieJar>) -> Option<PassIdentity> {
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .request_identity(jar, now())
   }

   /// Every whitelisted IP/CIDR key currently backed by at least one paid-up
   /// Search Pass, for syncing Cloudflare's `$teapot_pass_ips` bypass list.
   #[must_use]
   pub fn active_whitelisted_ips(&self) -> Vec<String> {
      let now = now();
      let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
      index
         .addresses
         .iter()
         .filter(|(_, accounts)| accounts.iter().any(|&id| index.active(id, now)))
         .map(|(ip, _)| ip.clone())
         .collect()
   }

   /// Whether `key` belongs to a pass that is still paid up.
   #[must_use]
   pub fn accept_key(&self, key: &str) -> bool {
      self.accept_key_account(key).is_some()
   }

   /// Whether this request is authenticated specifically as the administrator
   /// (via an active admin browser session cookie or an admin-owned API key).
   /// Never matches ordinary paid passes, ordinary API keys, or whitelisted
   /// IPs.
   #[must_use]
   pub fn is_admin_request(&self, jar: &CookieJar) -> bool {
      let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
      let Some(admin_id) = index.admin_id else {
         return false;
      };
      if presented_account_id() == Some(admin_id) {
         return true;
      }
      session_hash(jar).and_then(|hash| index.sessions.get(&hash).copied()) == Some(admin_id)
   }

   /// [`is_admin_request`](Self::is_admin_request) for cookie-less machine
   /// callers: true only when the request sent an active admin-owned API key.
   #[must_use]
   pub fn is_admin_key(&self) -> bool {
      let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
      index
         .admin_id
         .is_some_and(|admin_id| presented_account_id() == Some(admin_id))
   }

   /// [`admits`](Self::admits) for callers that send no cookies: an API key
   /// or a whitelisted address.
   pub fn admits_address(&self) -> bool {
      holds_key() || self.whitelisted()
   }

   pub(crate) fn whitelisted(&self) -> bool {
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .address_account(now())
         .is_some()
   }

   /// The account this browser is signed in to, paid up or not.
   pub fn signed_in(&self, jar: &CookieJar) -> Option<i64> {
      let hash = session_hash(jar)?;
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .sessions
         .get(&hash)
         .copied()
   }

   pub(crate) fn account_active(&self, id: i64) -> bool {
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .active(id, now())
   }

   /// Active customers plus any pinned accounts whose pass has expired.
   /// Maintenance approvals and search allowances pin different sets of IDs.
   pub(crate) async fn pass_customers(
      &self,
      pinned: &[i64],
      search: &str,
      active_after: i64,
      limit: i64,
      offset: i64,
   ) -> Result<Vec<PassCustomer>, PassError> {
      self
         .with(async |db| {
            let rows = db
               .query(
                  "SELECT a.id, a.username, a.email, a.paid_until, a.boost_until,
                          EXISTS (SELECT 1 FROM pass_keys k WHERE k.account_id = a.id), \
                   a.boost_ends
                   FROM pass_accounts a
                   WHERE (a.paid_until > $1 OR a.id = ANY($2))
                     AND ($3 = '' OR a.id::text = ltrim($3, '#')
                                  OR strpos(lower(a.username), lower($3)) > 0
                                  OR strpos(lower(a.email), lower($3)) > 0)
                   ORDER BY (a.id::text = ltrim($3, '#')) DESC, (a.id = ANY($2)) DESC,
                            a.username, a.id LIMIT $4 OFFSET $5",
                  &[&active_after, &pinned, &search, &limit, &offset],
               )
               .await?;
            Ok(rows
               .into_iter()
               .map(|row| {
                  PassCustomer {
                     id:          row.get(0),
                     username:    row.get(1),
                     email:       row.get(2),
                     paid_until:  row.get(3),
                     boost_packs: limits::Boosts::from_db(row.get(4), row.get(6))
                        .status(active_after)
                        .packs,
                     has_api_key: row.get(5),
                  }
               })
               .collect())
         })
         .await
   }

   pub fn price_cents(&self) -> i64 {
      self.config.pass.price_cents
   }

   pub fn mail_enabled(&self) -> bool {
      mail::enabled(&self.config.pass)
   }

   /// Starting a checkout makes an object at the provider and an order that
   /// is read back for two days, so one address gets a few at a time.
   pub fn allow_checkout(&self) -> bool {
      let Some(client) = budget::current_client() else {
         return true;
      };
      let now = now();
      let mut starts = self
         .checkouts
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      starts.retain(|_, times| {
         times.retain(|at| now - at < CHECKOUT_WINDOW);
         !times.is_empty()
      });
      let times = starts.entry(client.as_str().to_owned()).or_default();
      if times.len() >= CHECKOUTS_PER_WINDOW {
         return false;
      }
      times.push(now);
      true
   }

   /// Freeze both price and quantity before handing off to the provider.
   /// None means the displayed upgrade is no longer available; do not start
   /// a checkout at another price or substitute an ordinary subscription.
   pub async fn create_order(
      &self,
      order: &NewOrder<'_>,
   ) -> Result<Option<(String, String)>, PassError> {
      let id = secret::order_id();
      let claim = secret::token();
      let claim_hash = secret::digest(&claim);
      self
         .with(async |db| {
            let at = now();
            let (cents, packs) = if let Some(offer) = order.boost {
               let Some(owner) = order.account_id else {
                  return Ok(None);
               };
               let Some(quote) =
                  limits::match_offer(db, self.config.search_limits, owner, offer, at).await?
               else {
                  return Ok(None);
               };
               (quote.cents, Some(quote.packs as i16))
            } else {
               (self.price_cents(), None)
            };
            db.execute(
               "INSERT INTO pass_orders (id, provider, cents, email, origin, claim_hash, \
                account_id, renewal, created_at, boost, boost_packs) VALUES ($1, $2, $3, $4, $5, \
                $6, $7, $8, $9, $10, $11)",
               &[
                  &id,
                  &order.provider,
                  &cents,
                  &order.email,
                  &order.origin,
                  &claim_hash,
                  &order.account_id,
                  &(order.account_id.is_some() && packs.is_none()),
                  &at,
                  &packs.is_some(),
                  &packs,
               ],
            )
            .await?;
            Ok(Some((id, claim)))
         })
         .await
   }

   /// Open the provider's payment page for an order. Returns its URL.
   pub async fn checkout(
      &self,
      order_id: &str,
      origin: &str,
      paygate_ledger: &PayGateLedger,
   ) -> Result<String, PassError> {
      // The admin can change the offer between order creation and checkout.
      // The provider and settlement must agree on the frozen order price.
      let order = self
         .order(order_id)
         .await?
         .filter(|order| !order.paid)
         .ok_or_else(|| PassError("no pending order".into()))?;
      let cents = order.cents;
      let email = order.email.as_str();
      let keys = &self.config.donations;
      let back = format!("{origin}/search-pass/return?order={order_id}");
      let cancel = format!("{origin}/search-pass?note=canceled");
      let callback_origin = self.config.url_prefix().trim_end_matches('/');
      match order.provider.as_str() {
         "stripe" => {
            let (url, session) = pay::checkout(
               &keys.stripe.secret_key,
               &order,
               &format!("{back}&session_id={{CHECKOUT_SESSION_ID}}"),
               &cancel,
            )
            .await?;
            self
               .with(async |db| {
                  db.execute("UPDATE pass_orders SET checkout_ref = $2 WHERE id = $1", &[
                     &order_id, &session,
                  ])
                  .await?;
                  Ok(())
               })
               .await?;
            Ok(url)
         },
         "paygate_crypto" => {
            let callback = format!("{callback_origin}/search-pass/paygate/callback?order={order_id}");
            let return_path = format!("/search-pass/return?order={order_id}");
            let checkout = match paygate::crypto_checkout(
               &keys.paygate,
               cents,
               origin,
               &callback,
               Some(&return_path),
            )
            .await
            {
               Ok(checkout) => checkout,
               Err(err) => {
                  let checkout_domain =
                     paygate::checkout_domain_for_origin(&keys.paygate, origin).unwrap_or_default();
                  paygate_ledger
                     .record_failed(
                        &NewInvoice {
                           id:              order_id,
                           kind:            "search_pass",
                           provider:        "paygate_crypto",
                           requested_cents: cents,
                           checkout_domain: &checkout_domain,
                           origin,
                           email,
                           ipn_token:       "",
                           address_in:      "",
                        },
                        &err.0,
                     )
                     .await;
                  return Err(err.into());
               },
            };
            paygate_ledger
               .record_created(&NewInvoice {
                  id:              order_id,
                  kind:            "search_pass",
                  provider:        "paygate_crypto",
                  requested_cents: cents,
                  checkout_domain: &checkout.checkout_domain,
                  origin,
                  email,
                  ipn_token:       &checkout.ipn_token,
                  address_in:      &checkout.address_in,
               })
               .await;
            if !checkout.ipn_token.is_empty() {
               self
                  .with(async |db| {
                     db.execute("UPDATE pass_orders SET checkout_ref = $2 WHERE id = $1", &[
                        &order_id,
                        &checkout.ipn_token,
                     ])
                     .await?;
                     Ok(())
                  })
                  .await?;
            }
            Ok(checkout.url)
         },
         "paygate_card" => {
            let callback = format!("{callback_origin}/search-pass/paygate/callback?order={order_id}");
            let return_path = format!("/search-pass/return?order={order_id}");
            let card_email = paygate::resolved_card_email(
               email,
               &keys.paygate,
               &self.config.contact.email,
               &self.config.server.hostname,
            );
            let checkout = match paygate::card_checkout(
               &keys.paygate,
               cents,
               &card_email,
               origin,
               &callback,
               Some(&return_path),
            )
            .await
               {
                  Ok(checkout) => checkout,
                  Err(err) => {
                     let checkout_domain =
                        paygate::checkout_domain_for_origin(&keys.paygate, origin)
                           .unwrap_or_default();
                     paygate_ledger
                        .record_failed(
                           &NewInvoice {
                              id:              order_id,
                              kind:            "search_pass",
                              provider:        "paygate_card",
                              requested_cents: cents,
                              checkout_domain: &checkout_domain,
                              origin,
                              email,
                              ipn_token:       "",
                              address_in:      "",
                           },
                           &err.0,
                        )
                        .await;
                     return Err(err.into());
                  },
               };
            paygate_ledger
               .record_created(&NewInvoice {
                  id:              order_id,
                  kind:            "search_pass",
                  provider:        "paygate_card",
                  requested_cents: cents,
                  checkout_domain: &checkout.checkout_domain,
                  origin,
                  email,
                  ipn_token:       &checkout.ipn_token,
                  address_in:      &checkout.address_in,
               })
               .await;
            if !checkout.ipn_token.is_empty() {
               self
                  .with(async |db| {
                     db.execute("UPDATE pass_orders SET checkout_ref = $2 WHERE id = $1", &[
                        &order_id,
                        &checkout.ipn_token,
                     ])
                     .await?;
                     Ok(())
                  })
                  .await?;
            }
            Ok(checkout.url)
         },
         "lzt" => {
            Ok(donations::lzt_invoice(
               &keys.lzt,
               order_id,
               cents,
               if order.boost_packs.is_some() {
                  "Search Boost, one-time add-on"
               } else {
                  DESCRIPTION
               },
               &back,
               &format!("{origin}/search-pass/lzt/callback"),
            )
            .await?)
         },
         _ => Err(PassError("unknown provider".into())),
      }
   }

   pub async fn order(&self, id: &str) -> Result<Option<Order>, PassError> {
      let row = self
         .with(async |db| {
            Ok(db
               .query_opt(
                  "SELECT provider, cents, email, account_id, renewal, checkout_ref, status, CASE \
                   WHEN boost THEN COALESCE(boost_packs, 1::smallint) END FROM pass_orders WHERE \
                   id = $1",
                  &[&id],
               )
               .await?)
         })
         .await?;
      Ok(row.map(|row| {
         Order {
            id:           id.to_owned(),
            provider:     row.get(0),
            cents:        row.get(1),
            email:        row.get(2),
            account_id:   row.get(3),
            renewal:      row.get(4),
            checkout_ref: row.get(5),
            paid:         row.get::<_, &str>(6) == "paid",
            boost_packs:  row.get(7),
         }
      }))
   }

   /// Ask the provider whether a pending card or LZT order was paid. Crypto
   /// is reported by its IPN instead. `mail` sends a new login to the
   /// order's email; leave it off when the buyer is on the page to see it.
   pub async fn check_order(&self, order: &Order, session_id: Option<&str>, mail: bool) -> bool {
      let keys = &self.config.donations;
      match order.provider.as_str() {
         "stripe" => {
            let session = session_id
               .filter(|id| !id.is_empty())
               .unwrap_or(&order.checkout_ref);
            match pay::paid_checkout(&keys.stripe.secret_key, session, order).await {
               Ok(Some(paid)) => {
                  self
                     .settle(
                        &Payment {
                           order_id:     &order.id,
                           provider:     "stripe",
                           reference:    session,
                           cents:        paid.cents,
                           subscription: paid.subscription.as_deref(),
                        },
                        mail,
                     )
                     .await
               },
               Ok(None) => false,
               Err(err) => {
                  tracing::warn!(order = order.id, "stripe checkout not read: {}", err.0);
                  false
               },
            }
         },
         "lzt" => {
            match donations::lzt_paid_invoice(&keys.lzt.access_token, &order.id).await {
               Ok(Some((converted, reference))) => {
                  let cents = donations::lzt_settle_cents(order.cents, converted);
                  self
                     .settle(
                        &Payment {
                           order_id: &order.id,
                           provider: "lzt",
                           reference: &reference,
                           cents,
                           subscription: None,
                        },
                        mail,
                     )
                     .await
               },
               Ok(None) => false,
               Err(err) => {
                  tracing::warn!(order = order.id, "lzt invoice not read: {}", err.0);
                  false
               },
            }
         },
         _ => false,
      }
   }

   /// Record a payment once and say whether its order is paid. `mail` sends
   /// a new login to the order's email.
   pub async fn settle(&self, payment: &Payment<'_>, mail: bool) -> bool {
      match self.record(payment).await {
         Ok(Some(settled)) => {
            if mail && settled.fresh && settled.new_pass && !settled.email.is_empty() {
               self
                  .deliver(settled.account_id, &settled.email, &settled.origin)
                  .await;
            }
            true
         },
         Ok(None) => false,
         Err(err) => {
            tracing::warn!(
               order = payment.order_id,
               "search pass payment not recorded: {err}"
            );
            false
         },
      }
   }

   async fn record(&self, payment: &Payment<'_>) -> Result<Option<Settled>, PassError> {
      let now = now();
      let username = secret::username();
      let days = PASS_DAYS * DAY;
      let settled = self
         .with(async |db| {
            let tx = db.transaction().await?;
            let Some(row) = tx
               .query_opt(
                  "SELECT provider, cents, email, account_id, renewal, status, origin, boost, \
                   boost_packs FROM pass_orders WHERE id = $1 FOR UPDATE",
                  &[&payment.order_id],
               )
               .await?
            else {
               return Ok(None);
            };
            let owed: i64 = row.get(1);
            let email: String = row.get(2);
            let account_id: Option<i64> = row.get(3);
            let renewal: bool = row.get(4);
            let origin: String = row.get(6);
            let boost: bool = row.get(7);
            let new_pass = !renewal && !boost;
            if row.get::<_, &str>(0) != payment.provider {
               return Ok(None);
            }
            if row.get::<_, &str>(5) == "paid" {
               return Ok(account_id.map(|account_id| {
                  Settled {
                     account_id,
                     fresh: false,
                     new_pass,
                     email,
                     origin,
                  }
               }));
            }
            if payment.cents < owed {
               tracing::warn!(
                  order = payment.order_id,
                  paid = payment.cents,
                  owed,
                  "search pass paid short"
               );
               return Ok(None);
            }
            let account_id = match account_id {
               Some(id) if boost => {
                  // Concurrent callbacks for different orders must not lose
                  // each other's slots. A delayed payment on an expired pass
                  // starts at the frozen pass clock, not wall time.
                  let account = tx
                     .query_one(
                        "SELECT paid_until, boost_until, boost_ends FROM pass_accounts WHERE id = \
                         $1 FOR UPDATE",
                        &[&id],
                     )
                     .await?;
                  let clock = now.min(account.get(0));
                  let boosts = limits::Boosts::from_db(account.get(1), account.get(2));
                  let packs = row.get::<_, Option<i16>>(8);
                  let slots = if packs.is_some() {
                     self
                        .index
                        .read()
                        .unwrap_or_else(PoisonError::into_inner)
                        .saved_limits
                        .unwrap_or(self.config.search_limits)
                        .max_packs
                  } else {
                     // Invoices created before pack selection bought one
                     // period of the original single Boost.
                     1
                  };
                  let (last, others) = boosts.credit(clock, packs.unwrap_or(1) as usize, slots);
                  tx.execute(
                     "UPDATE pass_accounts SET boost_until = $2, boost_ends = $3 WHERE id = $1",
                     &[&id, &last, &others],
                  )
                  .await?;
                  id
               },
               Some(id) if renewal => {
                  tx.execute(
                     &format!(
                        "UPDATE pass_accounts SET {RESUME_BOOST}, paid_until = \
                         GREATEST(paid_until, $2) + $3 WHERE id = $1"
                     ),
                     &[&id, &now, &days],
                  )
                  .await?;
                  id
               },
               None if new_pass => {
                  tx.query_one(
                     "INSERT INTO pass_accounts (username, email, paid_until, created_at) VALUES \
                      ($1, $2, $3, $4) RETURNING id",
                     &[&username, &email, &(now + days), &now],
                  )
                  .await?
                  .get(0)
               },
               _ => return Ok(None),
            };
            if !boost && let Some(subscription) = payment.subscription.filter(|id| !id.is_empty()) {
               tx.execute(
                  "UPDATE pass_accounts SET stripe_subscription = $2, renews = true WHERE id = $1",
                  &[&account_id, &subscription],
               )
               .await?;
            }
            tx.execute(
               "UPDATE pass_orders SET status = 'paid', provider_ref = $2, paid_at = $3, \
                account_id = $4 WHERE id = $1",
               &[&payment.order_id, &payment.reference, &now, &account_id],
            )
            .await?;
            tx.commit().await?;
            Ok(Some(Settled {
               account_id,
               fresh: true,
               new_pass,
               email,
               origin,
            }))
         })
         .await?;
      if settled.as_ref().is_some_and(|settled| settled.fresh) {
         tracing::info!(
            order = payment.order_id,
            provider = payment.provider,
            "search pass paid"
         );
         self.reload().await;
      }
      Ok(settled)
   }

   /// Mail the first login of a paid order to its email, unless it was
   /// already made.
   pub async fn send_login(&self, order: &Order, origin: &str) {
      if let Some(account_id) = order.account_id
         && !order.renewal
         && order.boost_packs.is_none()
         && !order.email.is_empty()
      {
         self.deliver(account_id, &order.email, origin).await;
      }
   }

   /// Make the first password and mail it, unless one was already made.
   async fn deliver(&self, account_id: i64, email: &str, origin: &str) {
      match self.issue_password(account_id).await {
         Ok(Some(login)) => self.mail_login(email, &login, origin),
         Ok(None) => {},
         Err(err) => tracing::warn!(account_id, "search pass login not made: {err}"),
      }
   }

   /// The first password for an account. `None` once one exists, so a page
   /// and a background check cannot each hand out a different one.
   async fn issue_password(&self, account_id: i64) -> Result<Option<Login>, PassError> {
      let password = secret::password();
      let hash = self.hash(password.clone()).await?;
      let row = self
         .with(async |db| {
            Ok(db
               .query_opt(
                  "UPDATE pass_accounts SET password_hash = $2 WHERE id = $1 AND password_hash = \
                   '' RETURNING username, paid_until",
                  &[&account_id, &hash],
               )
               .await?)
         })
         .await?;
      Ok(row.map(|row| {
         Login {
            username: row.get(0),
            password,
            paid_until: row.get(1),
         }
      }))
   }

   fn mail_login(&self, email: &str, login: &Login, origin: &str) {
      let origin = if origin.is_empty() {
         self.config.url_prefix()
      } else {
         origin
      };
      let site = crate::utils::host::host_label(origin);
      let text = format!(
         "Your search pass for {site}:\n\nUsername: {}\nPassword: {}\n\nSign in at \
          {origin}/search-pass/login\nThe pass runs until {}.\n\nSigned in, you can make an API \
          key for your feed reader, or whitelist its IP address, so RSS works there without \
          cookies.\n",
         login.username,
         login.password,
         date(login.paid_until),
      );
      mail::send(
         &self.config.pass,
         email,
         &format!("Your {site} search pass"),
         &text,
      );
   }

   /// Hand the login for a paid order to the browser that started it.
   pub async fn claim(&self, order_id: &str, claim: &str) -> Result<Claim, PassError> {
      if !secret::valid_token(claim) {
         return Ok(Claim::Refused);
      }
      let claim_hash = secret::digest(claim);
      let row = self
         .with(async |db| {
            Ok(db
               .query_opt(
                  "SELECT account_id, email, origin FROM pass_orders WHERE id = $1 AND claim_hash \
                   = $2 AND status = 'paid' AND NOT renewal AND NOT boost",
                  &[&order_id, &claim_hash],
               )
               .await?)
         })
         .await?;
      let Some((Some(account_id), email, origin)) = row.map(|row| {
         (
            row.get::<_, Option<i64>>(0),
            row.get::<_, String>(1),
            row.get::<_, String>(2),
         )
      }) else {
         return Ok(Claim::Refused);
      };
      let issued = self.issue_password(account_id).await?;
      let session = self.start_session(account_id).await?;
      if let Some(login) = issued {
         let emailed = !email.is_empty() && self.mail_enabled();
         if emailed {
            self.mail_login(&email, &login, &origin);
         }
         return Ok(Claim::Issued {
            session,
            username: login.username,
            password: login.password,
            paid_until: login.paid_until,
            emailed,
         });
      }
      let Some(account) = self.account(account_id).await? else {
         return Ok(Claim::Refused);
      };
      Ok(Claim::SignedIn {
         session,
         username: account.username,
         paid_until: account.paid_until,
      })
   }

   async fn start_session(&self, account_id: i64) -> Result<String, PassError> {
      let token = secret::token();
      let hash = secret::digest(&token);
      let expires = now() + SESSION_DAYS * DAY;
      self
         .with(async |db| {
            db.execute(
               "INSERT INTO pass_sessions (token_hash, account_id, expires_at) VALUES ($1, $2, $3)",
               &[&hash, &account_id, &expires],
            )
            .await?;
            Ok(())
         })
         .await?;
      self.reload().await;
      Ok(token)
   }

   /// A new session token for a matching username and password.
   pub async fn login(&self, username: &str, password: &str) -> Result<Option<String>, PassError> {
      let username = username.trim().to_ascii_lowercase();
      if username.is_empty() || username.len() > 64 || password.is_empty() || password.len() > 256 {
         return Ok(None);
      }
      let row = self
         .with(async |db| {
            Ok(db
               .query_opt(
                  "SELECT id, password_hash FROM pass_accounts WHERE username = $1",
                  &[&username],
               )
               .await?)
         })
         .await?;
      let Some(row) = row else {
         return Ok(None);
      };
      let id: i64 = row.get(0);
      let stored: String = row.get(1);
      if stored.is_empty() || !self.verify(password.trim().to_owned(), stored).await {
         return Ok(None);
      }
      self.start_session(id).await.map(Some)
   }

   pub async fn logout(&self, jar: &CookieJar) {
      let Some(hash) = session_hash(jar) else {
         return;
      };
      let removed = self
         .with(async |db| {
            db.execute("DELETE FROM pass_sessions WHERE token_hash = $1", &[&hash])
               .await?;
            Ok(())
         })
         .await;
      if let Err(err) = removed {
         tracing::warn!("search pass session not removed: {err}");
      }
      self.reload().await;
   }

   pub async fn account(&self, id: i64) -> Result<Option<Account>, PassError> {
      self
         .with(async |db| {
            let Some(row) = db
               .query_opt(
                  "SELECT username, email, paid_until, renews, stripe_subscription <> '', \
                   boost_until, boost_ends FROM pass_accounts WHERE id = $1",
                  &[&id],
               )
               .await?
            else {
               return Ok(None);
            };
            let addresses = db
               .query(
                  "SELECT client_key FROM pass_ips WHERE account_id = $1 ORDER BY created_at",
                  &[&id],
               )
               .await?
               .iter()
               .map(|address| address.get(0))
               .collect();
            let keys = db
               .query(
                  "SELECT label FROM pass_keys WHERE account_id = $1 ORDER BY created_at",
                  &[&id],
               )
               .await?
               .iter()
               .map(|key| key.get(0))
               .collect();
            Ok(Some(Account {
               id,
               username: row.get(0),
               email: row.get(1),
               paid_until: row.get(2),
               renews: row.get(3),
               card: row.get(4),
               boosts: limits::Boosts::from_db(row.get(5), row.get(6)),
               addresses,
               keys,
            }))
         })
         .await
   }

   pub async fn add_address(&self, account_id: i64, key: &str) -> Result<Listing, PassError> {
      let now = now();
      let added = self
         .with(async |db| {
            let tx = db.transaction().await?;
            // Two adds for one account wait on each other, so the cap holds.
            tx.execute("SELECT 1 FROM pass_accounts WHERE id = $1 FOR UPDATE", &[
               &account_id,
            ])
            .await?;
            let listed = tx
               .query("SELECT client_key FROM pass_ips WHERE account_id = $1", &[
                  &account_id,
               ])
               .await?;
            if listed.iter().any(|row| row.get::<_, &str>(0) == key) {
               return Ok(Listing::AlreadyListed);
            }
            if listed.len() >= MAX_ADDRESSES {
               return Ok(Listing::Full);
            }
            tx.execute(
               "INSERT INTO pass_ips (client_key, account_id, created_at) VALUES ($1, $2, $3)",
               &[&key, &account_id, &now],
            )
            .await?;
            tx.commit().await?;
            Ok(Listing::Added)
         })
         .await?;
      if matches!(added, Listing::Added) {
         self.reload().await;
      }
      Ok(added)
   }

   /// Mint a key. The returned string is the only copy; Postgres keeps the
   /// hash.
   pub async fn create_key(&self, account_id: i64) -> Result<Minted, PassError> {
      let now = now();
      let created = self
         .with(async |db| {
            let tx = db.transaction().await?;
            tx.execute("SELECT 1 FROM pass_accounts WHERE id = $1 FOR UPDATE", &[
               &account_id,
            ])
            .await?;
            let count: i64 = tx
               .query_one("SELECT count(*) FROM pass_keys WHERE account_id = $1", &[
                  &account_id,
               ])
               .await?
               .get(0);
            if count >= i64::try_from(MAX_KEYS).unwrap_or(i64::MAX) {
               return Ok(Minted::Full);
            }
            let mut tries = 0_u8;
            let (token, hash, label) = loop {
               tries += 1;
               if tries > 8 {
                  return Err(PassError("could not mint a key".into()));
               }
               let token = secret::api_key();
               let Some(label) = secret::api_key_label(&token) else {
                  continue;
               };
               let hash = secret::digest(&token);
               let clash = tx
                  .query_opt(
                     "SELECT 1 FROM pass_keys WHERE key_hash = $1 OR (account_id = $2 AND label = \
                      $3)",
                     &[&hash, &account_id, &label],
                  )
                  .await?;
               if clash.is_none() {
                  break (token, hash, label);
               }
            };
            tx.execute(
               "INSERT INTO pass_keys (key_hash, account_id, label, created_at) VALUES ($1, $2, \
                $3, $4)",
               &[&hash, &account_id, &label, &now],
            )
            .await?;
            tx.commit().await?;
            Ok(Minted::Created(token))
         })
         .await?;
      if matches!(created, Minted::Created(_)) {
         self.reload().await;
      }
      Ok(created)
   }

   /// Drop one key by the label shown on the account page.
   pub async fn revoke_key(&self, account_id: i64, label: &str) -> Result<bool, PassError> {
      if !secret::valid_key_label(label) {
         return Ok(false);
      }
      let removed = self
         .with(async |db| {
            Ok(db
               .execute(
                  "DELETE FROM pass_keys WHERE account_id = $1 AND label = $2",
                  &[&account_id, &label],
               )
               .await?)
         })
         .await?;
      if removed > 0 {
         self.reload().await;
      }
      Ok(removed > 0)
   }

   pub async fn remove_address(&self, account_id: i64, key: &str) -> Result<(), PassError> {
      self
         .with(async |db| {
            db.execute(
               "DELETE FROM pass_ips WHERE account_id = $1 AND client_key = $2",
               &[&account_id, &key],
            )
            .await?;
            Ok(())
         })
         .await?;
      self.reload().await;
      Ok(())
   }

   pub async fn set_email(&self, account_id: i64, email: &str) -> Result<(), PassError> {
      self
         .with(async |db| {
            db.execute("UPDATE pass_accounts SET email = $2 WHERE id = $1", &[
               &account_id,
               &email,
            ])
            .await?;
            Ok(())
         })
         .await
   }

   /// Replace the password. Returns the new one, which is shown once.
   pub async fn new_password(&self, account_id: i64) -> Result<String, PassError> {
      let password = secret::password();
      let hash = self.hash(password.clone()).await?;
      self
         .with(async |db| {
            db.execute(
               "UPDATE pass_accounts SET password_hash = $2 WHERE id = $1",
               &[&account_id, &hash],
            )
            .await?;
            Ok(())
         })
         .await?;
      Ok(password)
   }

   /// Mail a fresh password to every pass under `email`. Sessions and
   /// addresses keep working, so a stranger who knows the email only sends
   /// its owner a new login.
   pub async fn forgot(&self, email: &str, origin: &str) -> Result<(), PassError> {
      let now = now();
      let cutoff = now - RESET_GAP;
      let rows = self
         .with(async |db| {
            Ok(db
               .query(
                  "SELECT id FROM pass_accounts WHERE lower(email) = lower($1) AND reset_at <= $2",
                  &[&email, &cutoff],
               )
               .await?)
         })
         .await?;
      for row in rows {
         let id: i64 = row.get(0);
         let password = secret::password();
         let hash = self.hash(password.clone()).await?;
         let updated = self
            .with(async |db| {
               Ok(db
                  .query_opt(
                     "UPDATE pass_accounts SET password_hash = $2, reset_at = $3 WHERE id = $1 \
                      AND reset_at <= $4 RETURNING username, paid_until",
                     &[&id, &hash, &now, &cutoff],
                  )
                  .await?)
            })
            .await?;
         if let Some(account) = updated {
            let login = Login {
               username: account.get(0),
               password,
               paid_until: account.get(1),
            };
            self.mail_login(email, &login, origin);
         }
      }
      Ok(())
   }

   /// Cancel the card subscription at the end of the paid month.
   pub async fn stop_renewal(&self, account_id: i64) -> Result<(), PassError> {
      let subscription: String = self
         .with(async |db| {
            Ok(db
               .query_one(
                  "SELECT stripe_subscription FROM pass_accounts WHERE id = $1",
                  &[&account_id],
               )
               .await?
               .get(0))
         })
         .await?;
      pay::stop_renewal(&self.config.donations.stripe.secret_key, &subscription).await?;
      self
         .with(async |db| {
            db.execute("UPDATE pass_accounts SET renews = false WHERE id = $1", &[
               &account_id,
            ])
            .await?;
            Ok(())
         })
         .await
   }

   async fn hash(&self, password: String) -> Result<String, PassError> {
      let _permit = self
         .hashing
         .acquire()
         .await
         .map_err(|err| PassError(err.to_string()))?;
      tokio::task::spawn_blocking(move || secret::hash_password(&password))
         .await
         .map_err(|err| PassError(err.to_string()))
   }

   /// A pass the operator hands out by hand, for a donation made before
   /// passes existed. A new account with its own login, `days` long, or
   /// that many days added to the account already on this email.
   pub async fn grant(&self, email: &str, days: i64) -> Result<Granted, PassError> {
      let email = email.trim().to_owned();
      let now = now();
      let length = days * DAY;
      let existing = if email.is_empty() {
         None
      } else {
         self
            .with(async |db| {
               Ok(db
                  .query_opt(
                     &format!(
                        "UPDATE pass_accounts SET {RESUME_BOOST}, paid_until = \
                         GREATEST(paid_until, $2) + $3 WHERE id = (SELECT id FROM pass_accounts \
                         WHERE lower(email) = lower($1) ORDER BY id LIMIT 1) RETURNING username, \
                         paid_until"
                     ),
                     &[&email, &now, &length],
                  )
                  .await?)
            })
            .await?
      };
      if let Some(row) = existing {
         self.reload().await;
         return Ok(Granted {
            username:   row.get(0),
            password:   None,
            paid_until: row.get(1),
            extended:   true,
         });
      }
      let username = secret::username();
      let password = secret::password();
      let hash = self.hash(password.clone()).await?;
      let paid_until = now + length;
      self
         .with(async |db| {
            db.execute(
               "INSERT INTO pass_accounts (username, password_hash, email, paid_until, \
                created_at) VALUES ($1, $2, $3, $4, $5)",
               &[&username, &hash, &email, &paid_until, &now],
            )
            .await?;
            Ok(())
         })
         .await?;
      self.reload().await;
      tracing::info!(days, "search pass granted by hand");
      Ok(Granted {
         username,
         password: Some(password),
         paid_until,
         extended: false,
      })
   }

   async fn verify(&self, password: String, stored: String) -> bool {
      let Ok(_permit) = self.hashing.acquire().await else {
         return false;
      };
      tokio::task::spawn_blocking(move || secret::verify_password(&password, &stored))
         .await
         .unwrap_or(false)
   }

   /// Reload the index, read open checkouts back, follow card renewals and
   /// drop expired sessions.
   pub fn spawn_upkeep(self: &Arc<Self>) {
      let store = Arc::clone(self);
      tokio::spawn(async move {
         let mut round = 0_u64;
         loop {
            tokio::time::sleep(UPKEEP_EVERY).await;
            store.reload().await;
            store.check_pending(round).await;
            if round.is_multiple_of(SLOW_ROUNDS) {
               store.follow_renewals().await;
               store.prune().await;
            }
            round += 1;
         }
      });
   }

   async fn check_pending(&self, round: u64) {
      let now = now();
      let since = now - PENDING_WINDOW;
      let rows = self
         .with(async |db| {
            Ok(db
               .query(
                  "SELECT id, created_at FROM pass_orders WHERE status = 'pending' AND provider \
                   IN ('stripe', 'lzt') AND created_at > $1 ORDER BY created_at DESC LIMIT 200",
                  &[&since],
               )
               .await?)
         })
         .await;
      let rows = match rows {
         Ok(rows) => rows,
         Err(err) => {
            tracing::warn!("open search pass orders not read: {err}");
            return;
         },
      };
      for row in rows {
         let id: String = row.get(0);
         let created: i64 = row.get(1);
         if now - created > HOUR && !round.is_multiple_of(SLOW_ROUNDS) {
            continue;
         }
         if let Ok(Some(order)) = self.order(&id).await {
            self.check_order(&order, None, true).await;
         }
      }
   }

   async fn follow_renewals(&self) {
      let key = &self.config.donations.stripe.secret_key;
      if key.is_empty() {
         return;
      }
      let rows = self
         .with(async |db| {
            Ok(db
               .query(
                  "SELECT id, stripe_subscription FROM pass_accounts WHERE stripe_subscription <> \
                   ''",
                  &[],
               )
               .await?)
         })
         .await;
      let rows = match rows {
         Ok(rows) => rows,
         Err(err) => {
            tracing::warn!("card renewals not read: {err}");
            return;
         },
      };
      for row in rows {
         let id: i64 = row.get(0);
         let subscription: String = row.get(1);
         let renewal = match pay::renewal(key, &subscription).await {
            Ok(renewal) => renewal,
            Err(err) => {
               tracing::warn!(account_id = id, "card renewal not read: {}", err.0);
               continue;
            },
         };
         let saved = match renewal {
            Some(state) if state.active => {
               let until = state.period_end + DAY;
               self
                  .with(async |db| {
                     db.execute(
                        &format!(
                           "UPDATE pass_accounts SET {RESUME_BOOST}, paid_until = \
                            GREATEST(paid_until, $3), renews = $4 WHERE id = $1"
                        ),
                        &[&id, &now().min(until), &until, &state.renews],
                     )
                     .await?;
                     Ok(())
                  })
                  .await
            },
            // Past due: Stripe is still retrying the card.
            Some(state) if !state.ended => continue,
            _ => {
               self
                  .with(async |db| {
                     db.execute(
                        "UPDATE pass_accounts SET stripe_subscription = '', renews = false WHERE \
                         id = $1",
                        &[&id],
                     )
                     .await?;
                     Ok(())
                  })
                  .await
            },
         };
         if let Err(err) = saved {
            tracing::warn!(account_id = id, "card renewal not saved: {err}");
         }
      }
      self.reload().await;
   }

   async fn prune(&self) {
      let now = now();
      let pruned = self
         .with(async |db| {
            db.execute("DELETE FROM pass_sessions WHERE expires_at < $1", &[&now])
               .await?;
            Ok(())
         })
         .await;
      if let Err(err) = pruned {
         tracing::warn!("expired search pass sessions not removed: {err}");
      }
   }

   #[cfg(test)]
   pub(crate) fn for_tests(
      admin_id: Option<i64>,
      active_accounts: &[i64],
      sessions: &[(&str, i64)],
      addresses: &[(&str, i64)],
   ) -> Self {
      let until = now() + 3600;
      let mut index = Index {
         admin_id,
         ..Index::default()
      };
      for &id in active_accounts {
         index.paid_until.insert(id, until);
      }
      for &(token, id) in sessions {
         index.sessions.insert(secret::digest(token), id);
      }
      for &(client_key, id) in addresses {
         index
            .addresses
            .entry(client_key.to_owned())
            .or_default()
            .push(id);
      }
      Self {
         config:    Arc::new(Config::for_tests()),
         db:        Mutex::new(None),
         index:     RwLock::new(index),
         searches:  std::sync::Mutex::default(),
         hashing:   Semaphore::new(1),
         checkouts: std::sync::Mutex::new(HashMap::new()),
      }
   }

   #[cfg(test)]
   pub(crate) fn test_token() -> String {
      secret::token()
   }

   #[cfg(test)]
   pub(crate) fn set_test_key(&self, key: &str, owner: Option<i64>) {
      let mut index = self.index.write().unwrap();
      let hash = secret::digest(key);
      if let Some(id) = owner {
         let label = key.get(..12).unwrap_or(key).to_owned();
         index.keys.insert(hash, (id, label));
      } else {
         index.keys.remove(&hash);
      }
   }
}

/// The whitelist entry for a typed address: the address itself, or the /64
/// an IPv6 address sits in, as the request side keys callers.
pub fn address_key(raw: &str) -> Option<String> {
   let ip = raw.trim().parse::<IpAddr>().ok()?.to_canonical();
   public(ip).then(|| ClientKey::from_ip(ip).as_str().to_owned())
}

/// This request's own entry. Loopback and private callers only ever reach
/// this process from the inside.
pub fn current_address() -> Option<String> {
   let client = budget::current_client()?;
   let key = client.as_str();
   let ip = key
      .strip_suffix("/64")
      .unwrap_or(key)
      .parse::<IpAddr>()
      .ok()?;
   public(ip).then(|| key.to_owned())
}

fn public(ip: IpAddr) -> bool {
   match ip {
      IpAddr::V4(v4) => {
         let [first, second, ..] = v4.octets();
         let shared = first == 100 && (64..128).contains(&second);
         !(v4.is_private()
            || v4.is_loopback()
            || v4.is_link_local()
            || v4.is_unspecified()
            || v4.is_broadcast()
            || v4.is_multicast()
            || v4.is_documentation()
            || shared)
      },
      IpAddr::V6(v6) => {
         let [first, second, ..] = v6.segments();
         let unique_local = first & 0xFE00 == 0xFC00;
         let link_local = first & 0xFFC0 == 0xFE80;
         let documentation = first == 0x2001 && second == 0x0DB8;
         !(v6.is_loopback()
            || v6.is_unspecified()
            || v6.is_multicast()
            || unique_local
            || link_local
            || documentation)
      },
   }
}

/// Loose on purpose. It only has to reach the sender as one recipient.
pub fn plausible_email(raw: &str) -> bool {
   raw.len() <= 254
      && !raw.contains(|ch: char| {
         ch.is_whitespace() || ch.is_control() || "<>\"',;:()[]\\".contains(ch)
      })
      && raw.split_once('@').is_some_and(|(local, domain)| {
         !local.is_empty()
            && !domain.contains('@')
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
      })
}

/// `reader@example.com` shown as `r***@example.com`.
pub fn masked_email(email: &str) -> String {
   let Some((local, domain)) = email.split_once('@') else {
      return String::new();
   };
   let first = local.chars().next().map(String::from).unwrap_or_default();
   format!("{first}***@{domain}")
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::search_gate::SearchSource;

   #[test]
   fn whitelist_keys_follow_the_request_side() {
      assert_eq!(address_key(" 203.0.113.9 "), None);
      assert_eq!(address_key("8.8.8.8").as_deref(), Some("8.8.8.8"));
      assert_eq!(address_key("::ffff:8.8.4.4").as_deref(), Some("8.8.4.4"));
      assert_eq!(
         address_key("2a01:4f8:1:2:3:4:5:6").as_deref(),
         Some("2a01:4f8:1:2::/64")
      );
      assert_eq!(address_key("127.0.0.1"), None);
      assert_eq!(address_key("10.1.2.3"), None);
      assert_eq!(address_key("100.64.0.1"), None);
      assert_eq!(address_key("fe80::1"), None);
      assert_eq!(address_key("not an ip"), None);
   }

   #[test]
   fn emails_reach_the_sender_as_one_recipient() {
      assert!(plausible_email("reader@example.com"));
      assert!(!plausible_email("a@b.com, c@d.com"));
      assert!(!plausible_email("a@b.com\nBcc: c@d.com"));
      assert!(!plausible_email("nobody"));
      assert!(!plausible_email("a@localhost"));
      assert_eq!(masked_email("reader@example.com"), "r***@example.com");
   }

   #[test]
   fn a_session_or_address_counts_only_while_paid() {
      let now = 1_000_000;
      let mut index = Index::default();
      index.paid_until.insert(1, now + 10);
      index.paid_until.insert(2, now - 10);
      assert!(index.active(1, now));
      assert!(!index.active(2, now));
      assert!(!index.active(3, now));
   }

   #[test]
   fn dates_read_as_words() {
      assert_eq!(date(1_796_083_200), "December 1, 2026");
   }

   #[test]
   fn a_key_admits_only_while_the_pass_is_paid() {
      let now = 1_000_000;
      let mut index = Index::default();
      index.paid_until.insert(1, now + 10);
      index.paid_until.insert(2, now - 10);
      index.keys.insert("paid".into(), (1, "tpk_paid0001".into()));
      index.keys.insert("lapsed".into(), (2, "tpk_lapsed02".into()));
      assert!(index.key_active("paid", now));
      assert!(!index.key_active("lapsed", now));
      assert!(!index.key_active("missing", now));
   }

   #[test]
   fn api_keys_come_from_the_bearer_or_header_and_nowhere_else() {
      let key = secret::api_key();
      let mut headers = HeaderMap::new();
      headers.insert(
         header::AUTHORIZATION,
         format!("Bearer {key}").parse().unwrap(),
      );
      assert_eq!(presented_api_key(&headers).as_deref(), Some(key.as_str()));

      let mut headers = HeaderMap::new();
      headers.insert("x-api-key", key.to_ascii_uppercase().parse().unwrap());
      assert_eq!(presented_api_key(&headers).as_deref(), Some(key.as_str()));

      let mut headers = HeaderMap::new();
      headers.insert("x-api-key", "tpk_abcd".parse().unwrap());
      assert!(presented_api_key(&headers).is_none());
      headers.insert(
         header::AUTHORIZATION,
         format!("Bearer {key}").parse().unwrap(),
      );
      assert_eq!(presented_api_key(&headers).as_deref(), Some(key.as_str()));
   }

   #[test]
   fn a_feed_address_carries_an_api_key_in_its_key_parameter() {
      let key = secret::api_key();
      for query in [
         format!("key={key}"),
         format!("q=from%3Anasa&key={}", key.to_ascii_uppercase()),
         // Pasted with a space after it, or behind one that was cut short.
         format!("key={key}%20&cursor=abc"),
         format!("key=tpk_abcd&key={key}"),
      ] {
         assert_eq!(
            feed_url_key(&query).as_deref(),
            Some(key.as_str()),
            "{query}"
         );
      }
      for query in [
         String::new(),
         "key=".to_owned(),
         "key=tpk_abcd".to_owned(),
         format!("q={key}"),
         format!("apikey={key}"),
      ] {
         assert!(feed_url_key(&query).is_none(), "{query}");
      }
   }

   #[tokio::test]
   async fn a_presented_key_is_visible_to_the_request_it_scopes() {
      let seen = scope_presented(42, async { (holds_key(), presented_account_id()) }).await;
      assert_eq!(seen, (true, Some(42)));
      assert!(!holds_key());
      assert_eq!(presented_account_id(), None);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_LIMITS_DATABASE_URL pointing at a fresh pg_virtualenv -t cluster"]
   async fn search_boost_settlement_and_limit_settings_survive_reload() {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      let (db, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
      tokio::spawn(connection);
      let dir: String = db
         .query_one("SHOW data_directory", &[])
         .await
         .unwrap()
         .get(0);
      assert!(dir.starts_with("/tmp/pg_virtualenv."));

      let config = Arc::new(Config::for_tests());
      let store = PassStore::open(Arc::clone(&config)).await;
      let mut order = NewOrder {
         provider:   "stripe",
         email:      "pass@example.org",
         account_id: None,
         boost:      None,
         origin:     "https://teapot.test",
      };
      let (first, _) = store.create_order(&order).await.unwrap().unwrap();
      let customer = store
         .record(&Payment {
            order_id:     &first,
            provider:     "stripe",
            reference:    "first",
            cents:        store.price_cents(),
            subscription: Some("sub_base"),
         })
         .await
         .unwrap()
         .unwrap();
      let id = customer.account_id;
      let before = store.account(id).await.unwrap().unwrap();
      assert!(customer.new_pass && before.renews && before.boost_status(now()).packs == 0);

      let mut policy = config.search_limits;
      policy.public = limits::Rates {
         minute: 2,
         hour:   13,
      };
      policy.public_degraded = limits::Rates {
         minute: 5,
         hour:   27,
      };
      policy.public_api = limits::Rates {
         minute: 1,
         hour:   12,
      };
      policy.public_degraded_api = limits::Rates {
         minute: 3,
         hour:   18,
      };
      policy.browser_standard = limits::Rates {
         minute: 4,
         hour:   20,
      };
      policy.browser_boost = limits::Rates {
         minute: 9,
         hour:   50,
      };
      policy.standard.minute = 1;
      policy.boost_price_cents = 995;
      store.set_search_limits(Some(policy)).await.unwrap();
      let quote = store.boost_market().quotes(id, 0).nth(1).unwrap();
      assert_eq!(quote.cents, 1890);
      let offer = quote.offer();
      order.boost = Some(&offer);
      assert!(store.create_order(&order).await.unwrap().is_none());
      order.account_id = Some(id);
      for invalid in [
         String::new(),
         quote.offer().replace(":1890:", ":100:"),
         store
            .boost_market()
            .quotes(id + 1, 0)
            .next()
            .unwrap()
            .offer(),
      ] {
         let wrong = NewOrder {
            boost: Some(&invalid),
            ..order
         };
         assert!(store.create_order(&wrong).await.unwrap().is_none());
      }
      let (boost, token) = store.create_order(&order).await.unwrap().unwrap();
      let saved = store.order(&boost).await.unwrap().unwrap();
      assert_eq!(saved.boost_packs, Some(2));
      assert!(!saved.renewal && !saved.paid);
      assert_eq!(saved.cents, quote.cents);
      assert_eq!(store.boost_market().buyers, 0);
      scope_presented(id, async {
         store
            .take_search(None, limits::Endpoint::Api, SearchSource::Live)
            .unwrap();
         assert!(
            store
               .take_search(None, limits::Endpoint::Api, SearchSource::Live)
               .is_err()
         );
         store
            .take_search(None, limits::Endpoint::Search, SearchSource::Live)
            .unwrap();
      })
      .await;

      // In-flight invoices keep their original price. Do not accept a stale
      // offer for a new order, or grant anything on a short payment.
      policy.browser_boost.minute += 1;
      store.set_search_limits(Some(policy)).await.unwrap();
      assert!(store.create_order(&order).await.unwrap().is_none());
      policy.boost_price_cents = 1200;
      store.set_search_limits(Some(policy)).await.unwrap();
      assert!(store.create_order(&order).await.unwrap().is_none());
      policy.sell_boost = false;
      store.set_search_limits(Some(policy)).await.unwrap();
      let mut payment = Payment {
         order_id:     &boost,
         provider:     "stripe",
         reference:    "one-off",
         cents:        quote.cents - 1,
         subscription: None,
      };
      assert!(!store.settle(&payment, false).await);
      assert_eq!(
         store
            .account(id)
            .await
            .unwrap()
            .unwrap()
            .boost_status(now())
            .packs,
         0
      );
      payment.cents = quote.cents;
      let start = now();
      assert!(store.settle(&payment, false).await);
      assert!(store.settle(&payment, false).await);
      let after = store.account(id).await.unwrap().unwrap();
      assert_eq!(before.paid_until, after.paid_until);
      assert!(after.renews && after.card);
      let status = after.boost_status(start);
      assert_eq!((status.packs, status.expiring), (2, 2));
      assert!((start..=now()).contains(&(start + status.next_seconds - BOOST_DAYS * DAY)));
      assert!(matches!(
         store.claim(&boost, &token).await.unwrap(),
         Claim::Refused
      ));
      assert_eq!(store.search_usage(id).api.minute, 1);
      assert_eq!(store.search_usage(id).browser.minute, 1);
      scope_presented(id, async {
         store
            .take_search(None, limits::Endpoint::Api, SearchSource::Live)
            .unwrap()
      })
      .await;

      let restarted = PassStore::open(Arc::clone(&config)).await;
      assert_eq!(restarted.boost_market().settings, policy);
      assert_eq!(restarted.limits_panel(60).market.buyers, 1);
      for source in [SearchSource::Live, SearchSource::Degraded] {
         let rates = policy.public_rates(source);
         for (endpoint, rates) in [
            (limits::Endpoint::Search, rates.browser),
            (limits::Endpoint::Rss, rates.api),
         ] {
            for _ in 0..rates.minute {
               restarted.take_search(None, endpoint, source).unwrap();
            }
            let blocked = restarted.take_search(None, endpoint, source).unwrap_err();
            assert_eq!(blocked.rates, rates);
         }
      }
      restarted.set_search_limits(None).await.unwrap();
      assert_eq!(restarted.boost_market().settings, config.search_limits);
      assert_eq!(restarted.limits_panel(60).market.buyers, 1);
      assert_eq!(restarted.boost_market().unit_cents(), 600);
      scope_presented(id, async {
         for _ in 0..90 {
            restarted
               .take_search(None, limits::Endpoint::Api, SearchSource::Live)
               .unwrap();
         }
         let block = restarted
            .take_search(None, limits::Endpoint::Api, SearchSource::Live)
            .unwrap_err();
         assert_eq!(block.rates, config.search_limits.rates(2).api);
      })
      .await;

      // A lapse longer than both remaining packs must still preserve each
      // independent clock when the base pass is renewed.
      let expired = now() - 20 * DAY;
      db.execute(
         "UPDATE pass_accounts SET paid_until = $2, boost_until = $3, boost_ends = $4 WHERE id = \
          $1",
         &[&id, &expired, &(expired + 3 * DAY), &vec![expired + DAY]],
      )
      .await
      .unwrap();
      restarted.reload().await;
      assert_eq!(restarted.limits_panel(60).market.buyers, 0);
      assert_eq!(restarted.boost_market().unit_cents(), 599);
      let unlimited = limits::SearchOverride {
         limit:   limits::AccountLimit::Unlimited,
         through: None,
      };
      assert!(
         !restarted
            .set_account_override(id, Some(unlimited))
            .await
            .unwrap()
      );
      assert_eq!(
         restarted
            .account(id)
            .await
            .unwrap()
            .unwrap()
            .boost_status(now()),
         limits::BoostStatus {
            packs:        2,
            expiring:     1,
            next_seconds: DAY,
         }
      );
      order.boost = None;
      let (renewal, _) = restarted.create_order(&order).await.unwrap().unwrap();
      let resumed = now();
      assert!(
         restarted
            .settle(
               &Payment {
                  order_id:     &renewal,
                  provider:     "stripe",
                  reference:    "renewal",
                  cents:        restarted.price_cents(),
                  subscription: None,
               },
               false
            )
            .await
      );
      let active = restarted.account(id).await.unwrap().unwrap();
      let status = active.boost_status(resumed);
      assert_eq!(status.packs, 2);
      assert!((resumed..=now()).contains(&(resumed + status.next_seconds - DAY)));
      assert_eq!(active.boost_status(resumed + 2 * DAY).packs, 1);
      assert_eq!(restarted.limits_panel(60).market.buyers, 1);
      let previous = restarted
         .boost_market()
         .quotes(id, 2)
         .next()
         .unwrap()
         .offer();
      check_private_limits(&db, config, &restarted, id).await;

      // The second customer has now lapsed. A pending single-Boost invoice
      // from the old checkout has no pack count. Once paid, it must resume
      // as one pack and invalidate other customers' old quotes.
      let other: i64 = db
         .query_one(
            "INSERT INTO pass_accounts (username, paid_until, created_at) VALUES ('pass-legacy', \
             $1, $2) RETURNING id",
            &[&(now() + DAY), &now()],
         )
         .await
         .unwrap()
         .get(0);
      db.execute(
         "INSERT INTO pass_orders (id, provider, cents, claim_hash, account_id, boost, \
          created_at) VALUES ('legacy', 'stripe', 670, '', $1, true, $2)",
         &[&other, &now()],
      )
      .await
      .unwrap();
      assert_eq!(
         restarted
            .order("legacy")
            .await
            .unwrap()
            .unwrap()
            .boost_packs,
         Some(1)
      );
      let payment = Payment {
         order_id:     "legacy",
         provider:     "stripe",
         reference:    "legacy-payment",
         cents:        670,
         subscription: None,
      };
      assert!(restarted.settle(&payment, false).await);
      assert_eq!(
         restarted
            .account(other)
            .await
            .unwrap()
            .unwrap()
            .boost_status(now())
            .packs,
         1
      );
      let market = restarted.boost_market();
      assert_eq!(market.buyers, 2);
      order.boost = Some(&previous);
      assert!(restarted.create_order(&order).await.unwrap().is_none());
      let fresh = market.quotes(id, 2).next().unwrap().offer();
      order.boost = Some(&fresh);
      let (top_up, _) = restarted.create_order(&order).await.unwrap().unwrap();
      let payment = Payment {
         order_id: &top_up,
         reference: "top-up",
         cents: market.unit_cents(),
         ..payment
      };
      assert!(restarted.settle(&payment, false).await);
      assert_eq!(
         restarted
            .account(id)
            .await
            .unwrap()
            .unwrap()
            .boost_status(now())
            .packs,
         3
      );
      assert_eq!(restarted.boost_market().buyers, 2);
   }

   // Exercise the second customer in the same disposable database so these
   // changes can also be checked against the first customer's paid Boost.
   async fn check_private_limits(db: &Client, config: Arc<Config>, store: &PassStore, other: i64) {
      use limits::{
         AccountLimit,
         Allowances,
         Endpoint,
         Rates,
         SearchOverride,
      };

      let paid = now() + 5 * DAY;
      let id: i64 = db
         .query_one(
            "INSERT INTO pass_accounts (username, email, paid_until, boost_until, created_at) \
             VALUES ('pass-special', 'private@example.org', $1, $1, $2) RETURNING id",
            &[&paid, &now()],
         )
         .await
         .unwrap()
         .get(0);
      store.reload().await;
      for query in ["PASS-special", "PRIVATE@example.org", &format!("#{id}")] {
         let rows = store
            .pass_customers(&[], query, now(), 10, 0)
            .await
            .unwrap();
         assert_eq!(rows[0].id, id);
      }
      let custom = SearchOverride {
         limit:   AccountLimit::Custom(Allowances {
            browser: Rates {
               minute: 800,
               hour:   2100,
            },
            api:     Rates {
               minute: 1_000,
               hour:   20_000,
            },
         }),
         through: time::OffsetDateTime::now_utc().date().next_day(),
      };
      assert!(
         !store
            .set_account_override(i64::MAX, Some(custom))
            .await
            .unwrap()
      );
      assert!(store.set_account_override(id, Some(custom)).await.unwrap());
      assert_eq!(store.account_override(id), Some(custom));
      assert_eq!(store.account_override(other), None);
      store.set_search_limits(None).await.unwrap();
      let restarted = PassStore::open(config).await;
      assert_eq!(restarted.account_override(id), Some(custom));
      // The override doesn't cancel a previously paid Boost.
      assert_eq!(restarted.limits_panel(60).market.buyers, 2);
      let offer = restarted
         .boost_market()
         .quotes(id, 1)
         .next()
         .unwrap()
         .offer();
      let order = NewOrder {
         provider:   "stripe",
         email:      "",
         account_id: Some(id),
         boost:      Some(&offer),
         origin:     "https://teapot.test",
      };
      assert!(restarted.create_order(&order).await.unwrap().is_none());
      let unlimited = SearchOverride {
         limit:   AccountLimit::Unlimited,
         through: None,
      };
      assert!(
         restarted
            .set_account_override(id, Some(unlimited))
            .await
            .unwrap()
      );
      restarted.reload().await;
      assert_eq!(restarted.account_override(id), Some(unlimited));
      scope_presented(id, async {
         for _ in 0..31 {
            restarted
               .take_search(None, Endpoint::Api, SearchSource::Live)
               .unwrap();
         }
         assert!(restarted.set_account_override(id, None).await.unwrap());
         let blocked = restarted
            .take_search(None, Endpoint::WebSocket, SearchSource::Live)
            .unwrap_err();
         assert_eq!(blocked.rates, restarted.boost_market().settings.boost);
      })
      .await;
      restarted.reload().await;
      assert_eq!(restarted.account_override(id), None);
      let account = restarted.account(id).await.unwrap().unwrap();
      assert_eq!(account.boost_status(paid - 1).packs, 1);
      assert_eq!(account.paid_until, paid);
      assert!(
         restarted
            .set_account_override(id, Some(unlimited))
            .await
            .unwrap()
      );
      db.execute("UPDATE pass_accounts SET paid_until = 0 WHERE id = $1", &[
         &id,
      ])
      .await
      .unwrap();
      restarted.reload().await;
      assert_eq!(restarted.account_override(id), None);
      let pinned = restarted
         .pass_customers(&[id], "", now(), 1, 0)
         .await
         .unwrap();
      assert_eq!(pinned[0].id, id);
      assert!(restarted.set_account_override(id, None).await.unwrap());
      assert!(!restarted.limits_panel(60).overrides.contains_key(&id));
   }

   #[tokio::test]
   async fn admin_only_check_admits_admin_session_or_admin_key_only() {
      let store = PassStore {
         config:    Arc::new(Config::for_tests()),
         db:        Mutex::new(None),
         index:     RwLock::new(Index::default()),
         searches:  std::sync::Mutex::default(),
         hashing:   Semaphore::new(1),
         checkouts: std::sync::Mutex::new(HashMap::new()),
      };
      let admin_tok = secret::token();
      let user_tok = secret::token();
      {
         let mut idx = store.index.write().unwrap();
         idx.admin_id = Some(1);
         idx.paid_until.insert(1, now() + 3600);
         idx.paid_until.insert(2, now() + 3600);
         idx.sessions.insert(secret::digest(&admin_tok), 1);
         idx.sessions.insert(secret::digest(&user_tok), 2);
      }

      let admin_jar = CookieJar::new().add(axum_extra::extract::cookie::Cookie::new(
         SESSION_COOKIE,
         admin_tok,
      ));
      let user_jar = CookieJar::new().add(axum_extra::extract::cookie::Cookie::new(
         SESSION_COOKIE,
         user_tok,
      ));
      let empty_jar = CookieJar::new();

      assert!(store.is_admin_request(&admin_jar));
      assert!(!store.is_admin_request(&user_jar));
      assert!(!store.is_admin_request(&empty_jar));

      // Admin API key passes even without cookies; regular pass API key fails.
      let admin_by_key = scope_presented(1, async {
         (store.is_admin_request(&empty_jar), store.is_admin_key())
      })
      .await;
      assert_eq!(admin_by_key, (true, true));

      let user_by_key = scope_presented(2, async {
         (store.is_admin_request(&empty_jar), store.is_admin_key())
      })
      .await;
      assert_eq!(user_by_key, (false, false));
   }
}
