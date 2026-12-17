//! Paid search pass: a login, a browser session and whitelisted addresses
//! that skip the search checkbox.
//!
//! Postgres holds every account, order, session and address. This process
//! keeps a copy of who may search, so the gate never waits on the database
//! and a flood of searches never reaches it.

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
   /// Set when a signed-in pass is buying more time.
   pub account_id: Option<i64>,
   pub origin:     &'a str,
}

pub struct Order {
   pub id:           String,
   pub provider:     String,
   pub cents:        i64,
   pub email:        String,
   pub account_id:   Option<i64>,
   pub renewal:      bool,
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
   renewal:    bool,
   email:      String,
   origin:     String,
}

struct Login {
   username:   String,
   password:   String,
   paid_until: i64,
}

pub struct Account {
   pub username:   String,
   pub email:      String,
   pub paid_until: i64,
   pub renews:     bool,
   pub card:       bool,
   pub addresses:  Vec<String>,
   /// Display prefixes (`tpk_` plus 8 hex digits). The secret is not stored.
   pub keys:       Vec<String>,
}

/// Administrator's directory entry. Never includes credentials or key hashes.
pub(crate) struct MaintenanceCustomer {
   pub id:          i64,
   pub username:    String,
   pub email:       String,
   pub paid_until:  i64,
   pub has_api_key: bool,
}

impl Account {
   pub fn is_admin(&self) -> bool {
      self.username == ADMIN_USERNAME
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
   admin_id:   Option<i64>,
   paid_until: HashMap<i64, i64>,
   sessions:   HashMap<String, i64>,
   addresses:  HashMap<String, Vec<i64>>,
   /// SHA-256 of an API key, mapped to the pass that minted it.
   keys:       HashMap<String, i64>,
}

tokio::task_local! {
   /// Set for a request that sent the API key of a pass that is paid up,
   /// carrying the owning account id. The key is checked once where the
   /// request comes in, and every later question about the pass reads this.
   static PRESENTED_KEY: i64;
}

/// Run `future` as a request that sent a live API key owned by `account_id`.
pub async fn scope_presented<F: std::future::Future>(account_id: i64, future: F) -> F::Output {
   PRESENTED_KEY.scope(account_id, future).await
}

/// Account id of the live API key presented on this request, if any.
pub(crate) fn presented_account_id() -> Option<i64> {
   PRESENTED_KEY.try_with(|id| *id).ok()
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

   fn address_active(&self, now: i64) -> bool {
      budget::current_client()
         .and_then(|client| self.addresses.get(client.as_str()))
         .is_some_and(|accounts| accounts.iter().any(|id| self.active(*id, now)))
   }

   /// Whether `hash` is an API key for a pass that is still paid up,
   /// returning the owning account id.
   fn key_account(&self, hash: &str, now: i64) -> Option<i64> {
      let &id = self.keys.get(hash)?;
      self.active(id, now).then_some(id)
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
            for row in db
               .query("SELECT id, username, paid_until FROM pass_accounts", &[])
               .await?
            {
               let id: i64 = row.get(0);
               let username: String = row.get(1);
               let paid_until: i64 = row.get(2);
               if username == ADMIN_USERNAME {
                  index.admin_id = Some(id);
               }
               index.paid_until.insert(id, paid_until);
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
               .query("SELECT key_hash, account_id FROM pass_keys", &[])
               .await?
            {
               index.keys.insert(row.get(0), row.get(1));
            }
            Ok(index)
         })
         .await;
      match loaded {
         Ok(index) => *self.index.write().unwrap_or_else(PoisonError::into_inner) = index,
         Err(err) => tracing::warn!("search passes were not reloaded: {err}"),
      }
   }

   /// Whether this request may search without the checkbox: a signed-in pass,
   /// an API key, or a whitelisted address, any of them still paid up.
   pub fn admits(&self, jar: &CookieJar) -> bool {
      if holds_key() {
         return true;
      }
      let now = now();
      let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
      let by_session = session_hash(jar)
         .and_then(|hash| index.sessions.get(&hash).copied())
         .is_some_and(|id| index.active(id, now));
      by_session || index.address_active(now)
   }

   /// Whether `key` belongs to a pass that is still paid up, returning its
   /// owning account id.
   #[must_use]
   pub fn accept_key_account(&self, key: &str) -> Option<i64> {
      let canonical = secret::canonical_api_key(key)?;
      self.key_owner(&ApiKeyHash(secret::digest(&canonical)))
   }

   pub(crate) fn key_owner(&self, hash: &ApiKeyHash) -> Option<i64> {
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .key_account(&hash.0, now())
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
         .address_active(now())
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

   /// Active customers plus any approved accounts whose pass has expired.
   pub(crate) async fn maintenance_customers(
      &self,
      approved: &[i64],
      search: &str,
      active_after: i64,
      limit: i64,
      offset: i64,
   ) -> Result<Vec<MaintenanceCustomer>, PassError> {
      self
         .with(async |db| {
            let rows = db
               .query(
                  "SELECT a.id, a.username, a.email, a.paid_until,
                          EXISTS (SELECT 1 FROM pass_keys k WHERE k.account_id = a.id)
                   FROM pass_accounts a
                   WHERE (a.paid_until > $1 OR a.id = ANY($2))
                     AND ($3 = '' OR strpos(lower(a.username), lower($3)) > 0
                                  OR strpos(lower(a.email), lower($3)) > 0)
                   ORDER BY (a.id = ANY($2)) DESC, a.username, a.id LIMIT $4 OFFSET $5",
                  &[&active_after, &approved, &search, &limit, &offset],
               )
               .await?;
            Ok(rows
               .into_iter()
               .map(|row| {
                  MaintenanceCustomer {
                     id:          row.get(0),
                     username:    row.get(1),
                     email:       row.get(2),
                     paid_until:  row.get(3),
                     has_api_key: row.get(4),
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

   /// Store a new order. Returns its id and the claim token for the buyer's
   /// cookie.
   pub async fn create_order(&self, order: &NewOrder<'_>) -> Result<(String, String), PassError> {
      let id = secret::order_id();
      let claim = secret::token();
      let claim_hash = secret::digest(&claim);
      let now = now();
      let cents = self.price_cents();
      self
         .with(async |db| {
            db.execute(
               "INSERT INTO pass_orders (id, provider, cents, email, origin, claim_hash, \
                account_id, renewal, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
               &[
                  &id,
                  &order.provider,
                  &cents,
                  &order.email,
                  &order.origin,
                  &claim_hash,
                  &order.account_id,
                  &order.account_id.is_some(),
                  &now,
               ],
            )
            .await?;
            Ok(())
         })
         .await?;
      Ok((id, claim))
   }

   /// Open the provider's payment page for an order. Returns its URL.
   pub async fn checkout(
      &self,
      order_id: &str,
      provider: &str,
      email: &str,
      origin: &str,
      paygate_ledger: &PayGateLedger,
   ) -> Result<String, PassError> {
      let cents = self.price_cents();
      let keys = &self.config.donations;
      let back = format!("{origin}/search-pass/return?order={order_id}");
      let cancel = format!("{origin}/search-pass?note=canceled");
      let callback_origin = self.config.url_prefix().trim_end_matches('/');
      match provider {
         "stripe" => {
            let (url, session) = pay::checkout(
               &keys.stripe.secret_key,
               order_id,
               cents,
               email,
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
               DESCRIPTION,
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
                  "SELECT provider, cents, email, account_id, renewal, checkout_ref, status FROM \
                   pass_orders WHERE id = $1",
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
            match pay::paid_checkout(&keys.stripe.secret_key, session, &order.id).await {
               Ok(Some(paid)) => {
                  self
                     .settle(
                        &Payment {
                           order_id:     &order.id,
                           provider:     "stripe",
                           reference:    session,
                           cents:        paid.cents,
                           subscription: Some(&paid.subscription),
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
            if mail && settled.fresh && !settled.renewal && !settled.email.is_empty() {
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
                  "SELECT provider, cents, email, account_id, renewal, status, origin FROM \
                   pass_orders WHERE id = $1 FOR UPDATE",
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
            if row.get::<_, &str>(0) != payment.provider {
               return Ok(None);
            }
            if row.get::<_, &str>(5) == "paid" {
               return Ok(account_id.map(|account_id| {
                  Settled {
                     account_id,
                     fresh: false,
                     renewal,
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
               Some(id) if renewal => {
                  tx.execute(
                     "UPDATE pass_accounts SET paid_until = GREATEST(paid_until, $2) + $3 WHERE \
                      id = $1",
                     &[&id, &now, &days],
                  )
                  .await?;
                  id
               },
               _ => {
                  tx.query_one(
                     "INSERT INTO pass_accounts (username, email, paid_until, created_at) VALUES \
                      ($1, $2, $3, $4) RETURNING id",
                     &[&username, &email, &(now + days), &now],
                  )
                  .await?
                  .get(0)
               },
            };
            if let Some(subscription) = payment.subscription.filter(|id| !id.is_empty()) {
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
               renewal,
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
          {origin}/search-pass/login\nThe pass runs until {}.\n\nSigned in, you can whitelist the \
          IP address of your feed reader so search RSS works there without cookies.\n",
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
                   = $2 AND status = 'paid' AND NOT renewal",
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
                  "SELECT username, email, paid_until, renews, stripe_subscription <> '' FROM \
                   pass_accounts WHERE id = $1",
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
               username: row.get(0),
               email: row.get(1),
               paid_until: row.get(2),
               renews: row.get(3),
               card: row.get(4),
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
                     "UPDATE pass_accounts SET paid_until = GREATEST(paid_until, $2) + $3 WHERE \
                      id = (SELECT id FROM pass_accounts WHERE lower(email) = lower($1) ORDER BY \
                      id LIMIT 1) RETURNING username, paid_until",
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
                        "UPDATE pass_accounts SET paid_until = GREATEST(paid_until, $2), renews = \
                         $3 WHERE id = $1",
                        &[&id, &until, &state.renews],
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
         index.keys.insert(hash, id);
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
      index.keys.insert("paid".into(), 1);
      index.keys.insert("lapsed".into(), 2);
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

   #[tokio::test]
   async fn a_presented_key_is_visible_to_the_request_it_scopes() {
      let seen = scope_presented(42, async { (holds_key(), presented_account_id()) }).await;
      assert_eq!(seen, (true, Some(42)));
      assert!(!holds_key());
      assert_eq!(presented_account_id(), None);
   }

   #[tokio::test]
   async fn admin_only_check_admits_admin_session_or_admin_key_only() {
      let store = PassStore {
         config:    Arc::new(Config::for_tests()),
         db:        Mutex::new(None),
         index:     RwLock::new(Index::default()),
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
