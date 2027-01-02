//! Storefront & anonymized numeric buyer account system for the `selling`
//! ("for sale") and `selling-suspended` Android account pools.
//!
//! Intentionally separate from Search Pass (`pass_accounts` / `pass_orders`):
//! - Buyers authenticate solely with a generated 16-digit numeric account number
//!   (or optional `sak_` API key derived from it) — zero emails or PII tracked.
//! - Buyers can top up a USD account balance or pay per checkout, and can
//!   auto-buy via the `/accounts/api/*` JSON API.
//! - Multi-account purchases claim candidates from `account_sessions` and run
//!   live pre-sale credential verification before marking `'sold'` and storing
//!   the delivered snapshot in `shop_deliveries`.

pub mod secret;

use std::{
   collections::{
      BTreeMap,
      HashMap,
   },
   env,
   sync::{
      Arc,
      atomic::{
         AtomicI64,
         Ordering,
      },
   },
   time::Duration,
};

use axum_extra::extract::CookieJar;
use serde::Serialize;
use serde_json::Value;
use tokio::{
   sync::Mutex,
   task::JoinSet,
};
use tokio_postgres::{
   Client,
   NoTls,
};

pub use self::secret::{
   format_account_number,
   normalize_account_number,
   valid_order_id,
   valid_token,
};
use crate::{
   accounts::{
      AccountStore,
      ContactFilter,
      Stats,
      VaultRecord,
   },
   api::{
      ApiClient,
      PreSaleCheckVerdict,
   },
   config::Config,
   donations::{
      self,
      HTTP,
      PayError,
   },
   paygate,
   paygate_ledger::{
      NewInvoice,
      PayGateLedger,
   },
   types::AccountPool,
};

pub const DEFAULT_PRICE_CENTS: i64 = 20;
pub const DEFAULT_SUSPENDED_PRICE_CENTS: i64 = 1;
pub const MIN_PRICE_CENTS: i64 = 1;
pub const MAX_PRICE_CENTS: i64 = 100_000;
pub const MIN_TOPUP_CENTS: i64 = 50;
pub const MAX_TOPUP_CENTS: i64 = 1_000_000;
pub const MAX_ORDER_QUANTITY: i32 = 500;
pub const MAX_KEYS: usize = 5;
pub const SESSION_COOKIE: &str = "shop_session";
pub const ORDER_COOKIE: &str = "shop_order";
pub const CHECK_COOKIE: &str = "shop_check";
pub const SESSION_DAYS: i64 = 180;
const DAY: i64 = 86_400;
const PENDING_WINDOW: i64 = 2 * DAY;
const UPKEEP_EVERY: Duration = Duration::from_secs(60);
const RATE_WINDOW: i64 = 600;
const CHECKOUTS_PER_WINDOW: usize = 30;
const LOGINS_PER_WINDOW: usize = 25;
const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS shop_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   price_cents bigint NOT NULL DEFAULT 20,
   suspended_price_cents bigint NOT NULL DEFAULT 1,
   updated_at bigint NOT NULL DEFAULT 0
);
ALTER TABLE shop_settings ADD COLUMN IF NOT EXISTS suspended_price_cents bigint NOT NULL DEFAULT 1;
INSERT INTO shop_settings (id, price_cents, suspended_price_cents, updated_at)
VALUES (1, 20, 1, 0)
ON CONFLICT (id) DO NOTHING;

CREATE TABLE IF NOT EXISTS shop_accounts (
   id bigserial PRIMARY KEY,
   account_hash text NOT NULL UNIQUE,
   balance_cents bigint NOT NULL DEFAULT 0,
   created_at bigint NOT NULL
);
ALTER TABLE shop_accounts ADD COLUMN IF NOT EXISTS balance_cents bigint NOT NULL DEFAULT 0;

CREATE TABLE IF NOT EXISTS shop_sessions (
   token_hash text PRIMARY KEY,
   account_id bigint NOT NULL REFERENCES shop_accounts (id) ON DELETE CASCADE,
   expires_at bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS shop_sessions_expires ON shop_sessions (expires_at);

CREATE TABLE IF NOT EXISTS shop_keys (
   key_hash text PRIMARY KEY,
   account_id bigint NOT NULL REFERENCES shop_accounts (id) ON DELETE CASCADE,
   label text NOT NULL,
   created_at bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS shop_keys_account ON shop_keys (account_id, created_at);

CREATE TABLE IF NOT EXISTS shop_orders (
   id text PRIMARY KEY,
   account_id bigint NOT NULL REFERENCES shop_accounts (id) ON DELETE CASCADE,
   provider text NOT NULL,
   order_kind text NOT NULL DEFAULT 'purchase',
   pool_kind text NOT NULL DEFAULT 'selling',
   contact_kind text NOT NULL DEFAULT 'any',
   quantity integer NOT NULL CHECK (quantity > 0),
   unit_cents bigint NOT NULL CHECK (unit_cents > 0),
   cents bigint NOT NULL CHECK (cents > 0),
   include_details boolean NOT NULL DEFAULT false,
   origin text NOT NULL DEFAULT '',
   claim_hash text NOT NULL,
   checkout_ref text NOT NULL DEFAULT '',
   status text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending', 'paid', 'partial', 'short')),
   provider_ref text NOT NULL DEFAULT '',
   delivered_count integer NOT NULL DEFAULT 0,
   created_at bigint NOT NULL,
   paid_at bigint NOT NULL DEFAULT 0,
   fulfilled_at bigint NOT NULL DEFAULT 0,
   note text NOT NULL DEFAULT ''
);
ALTER TABLE shop_orders ADD COLUMN IF NOT EXISTS pool_kind text NOT NULL DEFAULT 'selling';
ALTER TABLE shop_orders ADD COLUMN IF NOT EXISTS contact_kind text NOT NULL DEFAULT 'any';
ALTER TABLE shop_orders ADD COLUMN IF NOT EXISTS order_kind text NOT NULL DEFAULT 'purchase';
ALTER TABLE shop_orders ADD COLUMN IF NOT EXISTS include_details boolean NOT NULL DEFAULT false;
CREATE UNIQUE INDEX IF NOT EXISTS shop_orders_payment
   ON shop_orders (provider, provider_ref) WHERE provider_ref <> '';
CREATE INDEX IF NOT EXISTS shop_orders_account
   ON shop_orders (account_id, created_at DESC);
CREATE INDEX IF NOT EXISTS shop_orders_pending
   ON shop_orders (created_at) WHERE status = 'pending';

CREATE TABLE IF NOT EXISTS shop_deliveries (
   id bigserial PRIMARY KEY,
   order_id text NOT NULL REFERENCES shop_orders (id) ON DELETE CASCADE,
   source_account_id bigint REFERENCES account_sessions (id) ON DELETE SET NULL,
   username text NOT NULL,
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
   delivered_at bigint NOT NULL
);
CREATE INDEX IF NOT EXISTS shop_deliveries_order
   ON shop_deliveries (order_id, id);
";

#[derive(Debug)]
pub enum ShopError {
   InvalidQuantity,
   InvalidTopupAmount,
   InsufficientStock { available: i64 },
   InsufficientBalance { balance_cents: i64, required_cents: i64 },
   CardMinimum { min_cents: i64 },
   RateLimited,
   ProviderUnavailable,
   TooManyKeys,
   Message(String),
}

impl std::fmt::Display for ShopError {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      match self {
         Self::InvalidQuantity => write!(f, "Quantity must be between 1 and {MAX_ORDER_QUANTITY}."),
         Self::InvalidTopupAmount => {
            write!(
               f,
               "Top-up amount must be between {} and {}.",
               format_usd_cents(MIN_TOPUP_CENTS),
               format_usd_cents(MAX_TOPUP_CENTS)
            )
         },
         Self::InsufficientStock { available } => {
            write!(f, "Only {available} account(s) currently available in the selected pool.")
         },
         Self::InsufficientBalance {
            balance_cents,
            required_cents,
         } => {
            write!(
               f,
               "Insufficient account balance ({} available, {} required). Top up your balance first.",
               format_usd_cents(*balance_cents),
               format_usd_cents(*required_cents)
            )
         },
         Self::CardMinimum { min_cents } => {
            write!(
               f,
               "Card payments through PayGate require at least {} total. Increase amount/quantity or use Crypto.",
               format_usd_cents(*min_cents)
            )
         },
         Self::RateLimited => {
            write!(f, "Too many requests from this address. Try again in a few minutes.")
         },
         Self::ProviderUnavailable => write!(f, "That payment method is not available."),
         Self::TooManyKeys => write!(f, "This account already holds {MAX_KEYS} API keys."),
         Self::Message(msg) => f.write_str(msg),
      }
   }
}

impl From<tokio_postgres::Error> for ShopError {
   fn from(err: tokio_postgres::Error) -> Self {
      Self::Message(format!("postgres: {err}"))
   }
}

impl From<PayError> for ShopError {
   fn from(err: PayError) -> Self {
      Self::Message(err.0)
   }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum SalePoolKind {
   Active,
   Suspended,
}

impl SalePoolKind {
   #[must_use]
   pub fn parse(raw: &str) -> Self {
      match raw.trim().to_ascii_lowercase().as_str() {
         "selling-suspended" | "selling_suspended" | "suspended" => Self::Suspended,
         _ => Self::Active,
      }
   }

   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Active => "selling",
         Self::Suspended => "selling-suspended",
      }
   }

   #[must_use]
   pub const fn account_pool(self) -> AccountPool {
      match self {
         Self::Active => AccountPool::Selling,
         Self::Suspended => AccountPool::SellingSuspended,
      }
   }

   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Active => "Active Android X Account",
         Self::Suspended => "Suspended Android X Account",
      }
   }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub enum ShopContactKind {
   #[default]
   Any,
   Email,
   Sms,
}

impl ShopContactKind {
   #[must_use]
   pub fn parse(raw: &str) -> Self {
      match raw.trim().to_ascii_lowercase().as_str() {
         "email" | "mail" => Self::Email,
         "sms" | "phone" => Self::Sms,
         _ => Self::Any,
      }
   }

   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Any => "any",
         Self::Email => "email",
         Self::Sms => "sms",
      }
   }

   #[must_use]
   pub const fn filter(self) -> ContactFilter {
      match self {
         Self::Any => ContactFilter::Any,
         Self::Email => ContactFilter::Email,
         Self::Sms => ContactFilter::Sms,
      }
   }

   #[must_use]
   pub const fn available(self, stats: &Stats, pool: SalePoolKind) -> i64 {
      match (pool, self) {
         (SalePoolKind::Active, Self::Any) => stats.selling,
         (SalePoolKind::Active, Self::Email) => stats.selling_email,
         (SalePoolKind::Active, Self::Sms) => stats.selling_phone,
         (SalePoolKind::Suspended, Self::Any) => stats.selling_suspended,
         (SalePoolKind::Suspended, Self::Email) => stats.selling_suspended_email,
         (SalePoolKind::Suspended, Self::Sms) => stats.selling_suspended_phone,
      }
   }
}

#[derive(Debug, Clone, Serialize)]
pub struct ShopApiKeyInfo {
   pub label:      String,
   pub created_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShopAccountInfo {
   pub id:            i64,
   pub balance_cents: i64,
   pub keys:          Vec<ShopApiKeyInfo>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShopOrder {
   pub id:              String,
   pub account_id:      i64,
   pub provider:        String,
   pub order_kind:      String,
   pub pool_kind:       String,
   pub contact_kind:    String,
   pub quantity:        i32,
   pub unit_cents:      i64,
   pub cents:           i64,
   pub include_details: bool,
   pub checkout_ref:    String,
   pub status:          String,
   pub paid:            bool,
   pub delivered_count: i32,
   pub created_at:      i64,
   pub paid_at:         i64,
   pub fulfilled_at:    i64,
   pub note:            String,
}

impl ShopOrder {
   #[must_use]
   pub fn is_topup(&self) -> bool {
      self.order_kind == "topup"
   }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeliveredAccount {
   pub id:                i64,
   pub source_account_id: Option<i64>,
   pub vault:             VaultRecord,
   pub delivered_at:      i64,
}

#[derive(Debug, Clone)]
pub struct ShopOrderView {
   pub order:      ShopOrder,
   pub deliveries: Vec<DeliveredAccount>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SellingAuditSummary {
   pub checked:   usize,
   pub valid:     usize,
   pub suspended: usize,
   pub invalid:   usize,
   pub transient: usize,
}

pub struct AccountShop {
   config:                Arc<Config>,
   accounts:              AccountStore,
   api:                   ApiClient,
   paygate_ledger:        PayGateLedger,
   db:                    Mutex<Option<Client>>,
   price_cents:           AtomicI64,
   suspended_price_cents: AtomicI64,
   checkout_attempts:     std::sync::Mutex<HashMap<String, Vec<i64>>>,
   login_attempts:        std::sync::Mutex<HashMap<String, Vec<i64>>>,
   fulfill_locks:         Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

fn now() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Format USD cents cleanly with 2 decimal places, e.g. `$0.20`, `$2.00`.
#[must_use]
pub fn format_usd_cents(cents: i64) -> String {
   let abs = cents.unsigned_abs();
   let dollars = abs / 100;
   let rem = abs % 100;
   if cents < 0 {
      format!("-${dollars}.{rem:02}")
   } else {
      format!("${dollars}.{rem:02}")
   }
}

/// Format USD cents as plain decimal string without `$`, e.g. `"0.20"`, `"1000.00"`.
#[must_use]
pub fn usd_decimal(cents: i64) -> String {
   let abs = cents.unsigned_abs();
   let dollars = abs / 100;
   let rem = abs % 100;
   if cents < 0 {
      format!("-{dollars}.{rem:02}")
   } else {
      format!("{dollars}.{rem:02}")
   }
}

async fn connect() -> Result<Client, ShopError> {
   let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
   let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
   tokio::spawn(async move {
      if let Err(err) = connection.await {
         tracing::warn!("postgres account shop connection closed: {err}");
      }
   });
   client.batch_execute(SCHEMA).await?;
   Ok(client)
}

impl AccountShop {
   pub async fn open(
      config: Arc<Config>,
      accounts: AccountStore,
      api: ApiClient,
      paygate_ledger: PayGateLedger,
   ) -> Arc<Self> {
      let shop = Arc::new(Self {
         config,
         accounts: accounts.clone(),
         api,
         paygate_ledger,
         db: Mutex::new(None),
         price_cents: AtomicI64::new(DEFAULT_PRICE_CENTS),
         suspended_price_cents: AtomicI64::new(DEFAULT_SUSPENDED_PRICE_CENTS),
         checkout_attempts: std::sync::Mutex::default(),
         login_attempts: std::sync::Mutex::default(),
         fulfill_locks: Mutex::new(HashMap::new()),
      });
      if let Err(err) = accounts.recover_stale_selling_claims().await {
         tracing::warn!("could not recover stale selling claims: {err}");
      }
      shop.reload_settings().await;
      shop
   }

   async fn with<T>(
      &self,
      work: impl AsyncFnOnce(&mut Client) -> Result<T, ShopError>,
   ) -> Result<T, ShopError> {
      let mut db = self.db.lock().await;
      if db.as_ref().is_none_or(Client::is_closed) {
         *db = Some(connect().await?);
      }
      let client = db
         .as_mut()
         .ok_or_else(|| ShopError::Message("no database connection".into()))?;
      work(client).await
   }

   pub async fn reload_settings(&self) {
      let res = self
         .with(async |db| {
            let row = db
               .query_opt(
                  "SELECT price_cents, suspended_price_cents FROM shop_settings WHERE id = 1",
                  &[],
               )
               .await?;
            Ok(row.map(|r| (r.get::<_, i64>(0), r.get::<_, i64>(1))))
         })
         .await;
      if let Ok(Some((cents, susp_cents))) = res {
         if (MIN_PRICE_CENTS..=MAX_PRICE_CENTS).contains(&cents) {
            self.price_cents.store(cents, Ordering::Relaxed);
         }
         if (MIN_PRICE_CENTS..=MAX_PRICE_CENTS).contains(&susp_cents) {
            self.suspended_price_cents.store(susp_cents, Ordering::Relaxed);
         }
      }
   }

   #[must_use]
   pub fn price_cents(&self) -> i64 {
      self.price_cents.load(Ordering::Relaxed)
   }

   #[must_use]
   pub fn suspended_price_cents(&self) -> i64 {
      self.suspended_price_cents.load(Ordering::Relaxed)
   }

   #[must_use]
   pub fn price_for(&self, pool: SalePoolKind) -> i64 {
      match pool {
         SalePoolKind::Active => self.price_cents(),
         SalePoolKind::Suspended => self.suspended_price_cents(),
      }
   }

   pub async fn set_prices_cents(
      &self,
      active_cents: i64,
      suspended_cents: i64,
   ) -> Result<(), ShopError> {
      for cents in [active_cents, suspended_cents] {
         if !(MIN_PRICE_CENTS..=MAX_PRICE_CENTS).contains(&cents) {
            return Err(ShopError::Message(format!(
               "Unit price must be between {} and {}.",
               format_usd_cents(MIN_PRICE_CENTS),
               format_usd_cents(MAX_PRICE_CENTS)
            )));
         }
      }
      let ts = now();
      self.with(async |db| {
         db.execute(
            "INSERT INTO shop_settings (id, price_cents, suspended_price_cents, updated_at)
             VALUES (1, $1, $2, $3)
             ON CONFLICT (id) DO UPDATE SET
                price_cents = excluded.price_cents,
                suspended_price_cents = excluded.suspended_price_cents,
                updated_at = excluded.updated_at",
            &[&active_cents, &suspended_cents, &ts],
         )
         .await?;
         Ok(())
      })
      .await?;
      self.price_cents.store(active_cents, Ordering::Relaxed);
      self.suspended_price_cents.store(suspended_cents, Ordering::Relaxed);
      Ok(())
   }

   fn rate_limit_ok(
      map: &std::sync::Mutex<HashMap<String, Vec<i64>>>,
      ip: &str,
      limit: usize,
   ) -> bool {
      if ip.is_empty() {
         return true;
      }
      let now = now();
      let mut guard = map
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let entry = guard.entry(ip.to_owned()).or_default();
      entry.retain(|&ts| now - ts < RATE_WINDOW);
      if entry.len() >= limit {
         return false;
      }
      entry.push(now);
      true
   }

   /// Create a fresh 16-digit anonymized buyer account and open a browser session.
   /// Returns `(account_id, raw_16_digit_account_number, session_token)`.
   pub async fn create_account(&self, client_ip: &str) -> Result<(i64, String, String), ShopError> {
      if !Self::rate_limit_ok(&self.login_attempts, client_ip, LOGINS_PER_WINDOW) {
         return Err(ShopError::RateLimited);
      }
      let created_at = now();
      let session_tok = secret::token();
      let token_hash = secret::digest(&session_tok);
      let expires_at = created_at + SESSION_DAYS * DAY;

      self.with(async |db| {
         for _ in 0..8 {
            let number = secret::account_number();
            let account_hash = secret::digest(&number);
            let row = db
               .query_opt(
                  "INSERT INTO shop_accounts (account_hash, balance_cents, created_at)
                   VALUES ($1, 0, $2)
                   ON CONFLICT (account_hash) DO NOTHING
                   RETURNING id",
                  &[&account_hash, &created_at],
               )
               .await?;
            if let Some(row) = row {
               let account_id: i64 = row.get(0);
               db.execute(
                  "INSERT INTO shop_sessions (token_hash, account_id, expires_at)
                   VALUES ($1, $2, $3)",
                  &[&token_hash, &account_id, &expires_at],
               )
               .await?;
               return Ok((account_id, number, session_tok));
            }
         }
         Err(ShopError::Message("could not generate unique account number".into()))
      })
      .await
   }

   /// Log in using a 16-digit anonymized account number (spaces/dashes allowed).
   pub async fn login(
      &self,
      raw_number: &str,
      client_ip: &str,
   ) -> Result<Option<(i64, String)>, ShopError> {
      if !Self::rate_limit_ok(&self.login_attempts, client_ip, LOGINS_PER_WINDOW) {
         return Err(ShopError::RateLimited);
      }
      let Some(normalized) = secret::normalize_account_number(raw_number) else {
         return Ok(None);
      };
      let account_hash = secret::digest(&normalized);
      let now = now();
      let session_tok = secret::token();
      let token_hash = secret::digest(&session_tok);
      let expires_at = now + SESSION_DAYS * DAY;

      self.with(async |db| {
         let Some(row) = db
            .query_opt(
               "SELECT id FROM shop_accounts WHERE account_hash = $1",
               &[&account_hash],
            )
            .await?
         else {
            return Ok(None);
         };
         let account_id: i64 = row.get(0);
         db.execute(
            "INSERT INTO shop_sessions (token_hash, account_id, expires_at)
             VALUES ($1, $2, $3)",
            &[&token_hash, &account_id, &expires_at],
         )
         .await?;
         Ok(Some((account_id, session_tok)))
      })
      .await
   }

   /// Return the signed-in buyer `account_id` if the `shop_session` cookie is valid.
   pub async fn signed_in(&self, jar: &CookieJar) -> Option<i64> {
      let token = jar
         .get(SESSION_COOKIE)
         .map(axum_extra::extract::cookie::Cookie::value)
         .filter(|t| secret::valid_token(t))?;
      let hash = secret::digest(token);
      let now = now();
      self.with(async |db| {
         let row = db
            .query_opt(
               "SELECT account_id FROM shop_sessions WHERE token_hash = $1 AND expires_at > $2",
               &[&hash, &now],
            )
            .await?;
         Ok(row.map(|r| r.get(0)))
      })
      .await
      .ok()
      .flatten()
   }

   /// Authenticate an API request carrying either a 16-digit account number or
   /// a `sak_...` shop API key.
   pub async fn authenticate_api(&self, raw_credential: &str) -> Result<Option<i64>, ShopError> {
      let trimmed = raw_credential.trim();
      if let Some(canonical_key) = secret::canonical_api_key(trimmed) {
         let key_hash = secret::digest(&canonical_key);
         return self
            .with(async |db| {
               let row = db
                  .query_opt(
                     "SELECT account_id FROM shop_keys WHERE key_hash = $1",
                     &[&key_hash],
                  )
                  .await?;
               Ok(row.map(|r| r.get(0)))
            })
            .await;
      }
      if let Some(normalized) = secret::normalize_account_number(trimmed) {
         let account_hash = secret::digest(&normalized);
         return self
            .with(async |db| {
               let row = db
                  .query_opt(
                     "SELECT id FROM shop_accounts WHERE account_hash = $1",
                     &[&account_hash],
                  )
                  .await?;
               Ok(row.map(|r| r.get(0)))
            })
            .await;
      }
      Ok(None)
   }

   pub async fn account_info(&self, account_id: i64) -> Result<Option<ShopAccountInfo>, ShopError> {
      self.with(async |db| {
         let Some(row) = db
            .query_opt(
               "SELECT balance_cents FROM shop_accounts WHERE id = $1",
               &[&account_id],
            )
            .await?
         else {
            return Ok(None);
         };
         let balance_cents: i64 = row.get(0);
         let key_rows = db
            .query(
               "SELECT label, created_at FROM shop_keys WHERE account_id = $1 ORDER BY created_at ASC",
               &[&account_id],
            )
            .await?;
         let keys = key_rows
            .into_iter()
            .map(|r| ShopApiKeyInfo {
               label:      r.get(0),
               created_at: r.get(1),
            })
            .collect();
         Ok(Some(ShopAccountInfo {
            id: account_id,
            balance_cents,
            keys,
         }))
      })
      .await
   }

   pub async fn create_api_key(&self, account_id: i64) -> Result<(String, String), ShopError> {
      let key = secret::api_key();
      let label = secret::api_key_label(&key).expect("valid api key");
      let key_hash = secret::digest(&key);
      let created_at = now();
      self.with(async |db| {
         let tx = db.transaction().await?;
         let cnt: i64 = tx
            .query_one(
               "SELECT count(*) FROM shop_keys WHERE account_id = $1",
               &[&account_id],
            )
            .await?
            .get(0);
         if cnt >= i64::try_from(MAX_KEYS).unwrap_or(5) {
            return Err(ShopError::TooManyKeys);
         }
         tx.execute(
            "INSERT INTO shop_keys (key_hash, account_id, label, created_at) VALUES ($1, $2, $3, $4)",
            &[&key_hash, &account_id, &label, &created_at],
         )
         .await?;
         tx.commit().await?;
         Ok((key, label))
      })
      .await
   }

   pub async fn revoke_api_key(&self, account_id: i64, label: &str) -> Result<bool, ShopError> {
      if !secret::valid_key_label(label) {
         return Ok(false);
      }
      self.with(async |db| {
         let n = db
            .execute(
               "DELETE FROM shop_keys WHERE account_id = $1 AND label = $2",
               &[&account_id, &label],
            )
            .await?;
         Ok(n > 0)
      })
      .await
   }

   /// Admin helper: credit `add_cents` to an account identified either by its
   /// 16-digit account number (spaces/dashes ok) or internal `#<id>` / `<id>`.
   /// Returns `(account_id, new_balance_cents)`.
   pub async fn admin_credit_balance(
      &self,
      target: &str,
      add_cents: i64,
   ) -> Result<(i64, i64), ShopError> {
      if add_cents == 0 || add_cents.abs() > MAX_TOPUP_CENTS * 10 {
         return Err(ShopError::Message("Enter a non-zero USD adjustment within bounds.".into()));
      }
      let trimmed = target.trim();
      self.with(async |db| {
         let row = if let Some(normalized) = secret::normalize_account_number(trimmed) {
            let hash = secret::digest(&normalized);
            db.query_opt(
               "UPDATE shop_accounts
                SET balance_cents = GREATEST(0, balance_cents + $2)
                WHERE account_hash = $1
                RETURNING id, balance_cents",
               &[&hash, &add_cents],
            )
            .await?
         } else if let Ok(id) = trimmed.trim_start_matches('#').parse::<i64>() {
            db.query_opt(
               "UPDATE shop_accounts
                SET balance_cents = GREATEST(0, balance_cents + $2)
                WHERE id = $1
                RETURNING id, balance_cents",
               &[&id, &add_cents],
            )
            .await?
         } else {
            return Err(ShopError::Message(
               "Enter a 16-digit account number or #account_id.".into(),
            ));
         };
         let Some(r) = row else {
            return Err(ShopError::Message("Buyer account not found.".into()));
         };
         Ok((r.get(0), r.get(1)))
      })
      .await
   }

   pub async fn logout(&self, jar: &CookieJar) {
      let Some(token) = jar
         .get(SESSION_COOKIE)
         .map(axum_extra::extract::cookie::Cookie::value)
         .filter(|t| secret::valid_token(t))
      else {
         return;
      };
      let hash = secret::digest(token);
      let _ = self
         .with(async |db| {
            db.execute("DELETE FROM shop_sessions WHERE token_hash = $1", &[&hash])
               .await?;
            Ok(())
         })
         .await;
   }

   #[must_use]
   pub fn provider_ready(&self, provider: &str) -> bool {
      donations::provider_ready(&self.config.donations, provider)
   }

   /// Create a pending balance top-up order for `cents`.
   pub async fn create_topup_order(
      &self,
      account_id: i64,
      provider: &str,
      cents: i64,
      origin: &str,
      client_ip: &str,
   ) -> Result<(String, String), ShopError> {
      if !(MIN_TOPUP_CENTS..=MAX_TOPUP_CENTS).contains(&cents) {
         return Err(ShopError::InvalidTopupAmount);
      }
      if !self.provider_ready(provider) {
         return Err(ShopError::ProviderUnavailable);
      }
      if provider == "paygate_card" && cents < paygate::MIN_CARD_CENTS {
         return Err(ShopError::CardMinimum {
            min_cents: paygate::MIN_CARD_CENTS,
         });
      }
      if !Self::rate_limit_ok(&self.checkout_attempts, client_ip, CHECKOUTS_PER_WINDOW) {
         return Err(ShopError::RateLimited);
      }
      let id = secret::order_id();
      let claim = secret::token();
      let claim_hash = secret::digest(&claim);
      let created_at = now();
      self.with(async |db| {
         db.execute(
            "INSERT INTO shop_orders (
                id, account_id, provider, order_kind, pool_kind, quantity, unit_cents, cents,
                include_details, origin, claim_hash, created_at
             ) VALUES ($1, $2, $3, 'topup', 'selling', 1, $4, $4, false, $5, $6, $7)",
            &[&id, &account_id, &provider, &cents, &origin, &claim_hash, &created_at],
         )
         .await?;
         Ok((id, claim))
      })
      .await
   }

   /// Create a pending checkout order for `quantity` Android accounts.
   pub async fn create_order(
      &self,
      account_id: i64,
      provider: &str,
      pool: SalePoolKind,
      contact: ShopContactKind,
      quantity: i32,
      include_details: bool,
      origin: &str,
      client_ip: &str,
   ) -> Result<(String, String), ShopError> {
      if !(1..=MAX_ORDER_QUANTITY).contains(&quantity) {
         return Err(ShopError::InvalidQuantity);
      }
      if !self.provider_ready(provider) {
         return Err(ShopError::ProviderUnavailable);
      }
      if !Self::rate_limit_ok(&self.checkout_attempts, client_ip, CHECKOUTS_PER_WINDOW) {
         return Err(ShopError::RateLimited);
      }
      let stats = self
         .accounts
         .stats()
         .await
         .map_err(|e| ShopError::Message(e.to_string()))?;
      let available = contact.available(&stats, pool);
      if available < i64::from(quantity) {
         return Err(ShopError::InsufficientStock { available });
      }
      let unit_cents = self.price_for(pool);
      let cents = unit_cents.saturating_mul(i64::from(quantity));
      if provider == "paygate_card" && cents < paygate::MIN_CARD_CENTS {
         return Err(ShopError::CardMinimum {
            min_cents: paygate::MIN_CARD_CENTS,
         });
      }

      let id = secret::order_id();
      let claim = secret::token();
      let claim_hash = secret::digest(&claim);
      let created_at = now();
      let pool_kind = pool.as_str();
      let contact_kind = contact.as_str();
      self.with(async |db| {
         db.execute(
            "INSERT INTO shop_orders (
                id, account_id, provider, order_kind, pool_kind, contact_kind, quantity,
                unit_cents, cents, include_details, origin, claim_hash, created_at
             ) VALUES ($1, $2, $3, 'purchase', $4, $5, $6, $7, $8, $9, $10, $11, $12)",
            &[
               &id,
               &account_id,
               &provider,
               &pool_kind,
               &contact_kind,
               &quantity,
               &unit_cents,
               &cents,
               &include_details,
               &origin,
               &claim_hash,
               &created_at,
            ],
         )
         .await?;
         Ok((id, claim))
      })
      .await
   }

   /// Purchase `quantity` accounts immediately from `account_id`'s USD balance,
   /// run live pre-sale credential checks, and deliver the verified accounts.
   /// Automatically refunds any undelivered portion back to `balance_cents` if
   /// the pool empties after pre-sale filtering.
   pub async fn buy_with_balance(
      &self,
      account_id: i64,
      pool: SalePoolKind,
      contact: ShopContactKind,
      quantity: i32,
      include_details: bool,
      origin: &str,
      client_ip: &str,
   ) -> Result<ShopOrderView, ShopError> {
      if !(1..=MAX_ORDER_QUANTITY).contains(&quantity) {
         return Err(ShopError::InvalidQuantity);
      }
      if !Self::rate_limit_ok(&self.checkout_attempts, client_ip, CHECKOUTS_PER_WINDOW) {
         return Err(ShopError::RateLimited);
      }
      let stats = self
         .accounts
         .stats()
         .await
         .map_err(|e| ShopError::Message(e.to_string()))?;
      let available = contact.available(&stats, pool);
      if available < i64::from(quantity) {
         return Err(ShopError::InsufficientStock { available });
      }
      let unit_cents = self.price_for(pool);
      let cents = unit_cents.saturating_mul(i64::from(quantity));

      let id = secret::order_id();
      let claim = secret::token();
      let claim_hash = secret::digest(&claim);
      let created_at = now();
      let pool_kind = pool.as_str();
      let contact_kind = contact.as_str();

      self.with(async |db| {
         let tx = db.transaction().await?;
         let Some(acct) = tx
            .query_opt(
               "SELECT balance_cents FROM shop_accounts WHERE id = $1 FOR UPDATE",
               &[&account_id],
            )
            .await?
         else {
            return Err(ShopError::Message("Buyer account not found.".into()));
         };
         let bal: i64 = acct.get(0);
         if bal < cents {
            return Err(ShopError::InsufficientBalance {
               balance_cents:  bal,
               required_cents: cents,
            });
         }
         tx.execute(
            "UPDATE shop_accounts SET balance_cents = balance_cents - $2 WHERE id = $1",
            &[&account_id, &cents],
         )
         .await?;
         tx.execute(
            "INSERT INTO shop_orders (
                id, account_id, provider, order_kind, pool_kind, contact_kind, quantity,
                unit_cents, cents, include_details, origin, claim_hash, status, provider_ref,
                created_at, paid_at
             ) VALUES ($1, $2, 'balance', 'purchase', $3, $4, $5, $6, $7, $8, $9, $10, 'paid', $1, $11, $11)",
            &[
               &id,
               &account_id,
               &pool_kind,
               &contact_kind,
               &quantity,
               &unit_cents,
               &cents,
               &include_details,
               &origin,
               &claim_hash,
               &created_at,
            ],
         )
         .await?;
         tx.commit().await?;
         Ok(())
      })
      .await?;

      let _ = self.settle_and_fulfill(&id, "balance", &id, cents).await?;
      self.order_with_deliveries(&id)
         .await?
         .ok_or_else(|| ShopError::Message("order disappeared".into()))
   }

   /// Start provider checkout for a pending `shop_orders` row (purchase or topup).
   pub async fn checkout(&self, order_id: &str, origin: &str) -> Result<String, ShopError> {
      let order = self
         .order(order_id)
         .await?
         .filter(|o| !o.paid)
         .ok_or_else(|| ShopError::Message("no pending order".into()))?;
      let cents = order.cents;
      let keys = &self.config.donations;
      let back = format!("{origin}/accounts/return?order={order_id}");
      let cancel = format!("{origin}/accounts?note=canceled");
      let callback_origin = self.config.url_prefix().trim_end_matches('/');
      let product_desc = if order.is_topup() {
         format!("Account Balance Top-Up ({})", format_usd_cents(cents))
      } else {
         format!(
            "{} × {}",
            SalePoolKind::parse(&order.pool_kind).label(),
            order.quantity
         )
      };

      match order.provider.as_str() {
         "stripe" => {
            let (url, session) = stripe_shop_checkout(
               &keys.stripe.secret_key,
               &order,
               &product_desc,
               &format!("{back}&session_id={{CHECKOUT_SESSION_ID}}"),
               &cancel,
            )
            .await?;
            self.with(async |db| {
               db.execute(
                  "UPDATE shop_orders SET checkout_ref = $2 WHERE id = $1",
                  &[&order_id, &session],
               )
               .await?;
               Ok(())
            })
            .await?;
            Ok(url)
         },
         "paygate_crypto" => {
            let callback = format!("{callback_origin}/accounts/paygate/callback?order={order_id}");
            let return_path = format!("/accounts/return?order={order_id}");
            let checkout = match paygate::crypto_checkout(
               &keys.paygate,
               cents,
               origin,
               &callback,
               Some(&return_path),
            )
            .await
            {
               Ok(c) => c,
               Err(err) => {
                  let checkout_domain =
                     paygate::checkout_domain_for_origin(&keys.paygate, origin).unwrap_or_default();
                  self.paygate_ledger
                     .record_failed(
                        &NewInvoice {
                           id: order_id,
                           kind: "account_shop",
                           provider: "paygate_crypto",
                           requested_cents: cents,
                           checkout_domain: &checkout_domain,
                           origin,
                           email: "",
                           ipn_token: "",
                           address_in: "",
                        },
                        &err.0,
                     )
                     .await;
                  return Err(err.into());
               },
            };
            self.paygate_ledger
               .record_created(&NewInvoice {
                  id: order_id,
                  kind: "account_shop",
                  provider: "paygate_crypto",
                  requested_cents: cents,
                  checkout_domain: &checkout.checkout_domain,
                  origin,
                  email: "",
                  ipn_token: &checkout.ipn_token,
                  address_in: &checkout.address_in,
               })
               .await;
            if !checkout.ipn_token.is_empty() {
               self.with(async |db| {
                  db.execute(
                     "UPDATE shop_orders SET checkout_ref = $2 WHERE id = $1",
                     &[&order_id, &checkout.ipn_token],
                  )
                  .await?;
                  Ok(())
               })
               .await?;
            }
            Ok(checkout.url)
         },
         "paygate_card" => {
            let callback = format!("{callback_origin}/accounts/paygate/callback?order={order_id}");
            let return_path = format!("/accounts/return?order={order_id}");
            let card_email = paygate::resolved_card_email(
               "",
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
               Ok(c) => c,
               Err(err) => {
                  let checkout_domain =
                     paygate::checkout_domain_for_origin(&keys.paygate, origin).unwrap_or_default();
                  self.paygate_ledger
                     .record_failed(
                        &NewInvoice {
                           id: order_id,
                           kind: "account_shop",
                           provider: "paygate_card",
                           requested_cents: cents,
                           checkout_domain: &checkout_domain,
                           origin,
                           email: "",
                           ipn_token: "",
                           address_in: "",
                        },
                        &err.0,
                     )
                     .await;
                  return Err(err.into());
               },
            };
            self.paygate_ledger
               .record_created(&NewInvoice {
                  id: order_id,
                  kind: "account_shop",
                  provider: "paygate_card",
                  requested_cents: cents,
                  checkout_domain: &checkout.checkout_domain,
                  origin,
                  email: "",
                  ipn_token: &checkout.ipn_token,
                  address_in: &checkout.address_in,
               })
               .await;
            if !checkout.ipn_token.is_empty() {
               self.with(async |db| {
                  db.execute(
                     "UPDATE shop_orders SET checkout_ref = $2 WHERE id = $1",
                     &[&order_id, &checkout.ipn_token],
                  )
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
               &product_desc,
               &back,
               &format!("{origin}/accounts/lzt/callback"),
            )
            .await?)
         },
         _ => Err(ShopError::ProviderUnavailable),
      }
   }

   pub async fn order(&self, id: &str) -> Result<Option<ShopOrder>, ShopError> {
      let row = self
         .with(async |db| {
            Ok(db
               .query_opt(
                  "SELECT account_id, provider, order_kind, pool_kind, contact_kind, quantity,
                          unit_cents, cents, include_details, checkout_ref, status, delivered_count,
                          created_at, paid_at, fulfilled_at, note
                   FROM shop_orders WHERE id = $1",
                  &[&id],
               )
               .await?)
         })
         .await?;
      Ok(row.map(|r| parse_order_row(id.to_owned(), &r)))
   }

   pub async fn claim_matches(&self, order_id: &str, claim: &str) -> bool {
      let hash = secret::digest(claim);
      self.with(async |db| {
         let row = db
            .query_opt(
               "SELECT 1 FROM shop_orders WHERE id = $1 AND claim_hash = $2",
               &[&order_id, &hash],
            )
            .await?;
         Ok(row.is_some())
      })
      .await
      .unwrap_or(false)
   }

   /// Check with Stripe / LZT whether a pending order has been paid and settle it.
   pub async fn check_order(&self, order: &ShopOrder, session_id: Option<&str>) -> bool {
      let keys = &self.config.donations;
      match order.provider.as_str() {
         "stripe" => {
            let session = session_id
               .filter(|id| !id.is_empty())
               .unwrap_or(&order.checkout_ref);
            match stripe_shop_paid(&keys.stripe.secret_key, session, order).await {
               Ok(Some(cents)) => {
                  self.settle_and_fulfill(&order.id, "stripe", session, cents)
                     .await
                     .is_ok()
               },
               Ok(None) => false,
               Err(err) => {
                  tracing::warn!(order = order.id, "stripe shop checkout not read: {}", err.0);
                  false
               },
            }
         },
         "lzt" => {
            match donations::lzt_paid_invoice(&keys.lzt.access_token, &order.id).await {
               Ok(Some((converted, reference))) => {
                  let cents = donations::lzt_settle_cents(order.cents, converted);
                  self.settle_and_fulfill(&order.id, "lzt", &reference, cents)
                     .await
                     .is_ok()
               },
               Ok(None) => false,
               Err(err) => {
                  tracing::warn!(order = order.id, "lzt shop invoice not read: {}", err.0);
                  false
               },
            }
         },
         _ => false,
      }
   }

   async fn order_lock(&self, order_id: &str) -> Arc<Mutex<()>> {
      let mut locks = self.fulfill_locks.lock().await;
      Arc::clone(
         locks
            .entry(order_id.to_owned())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
      )
   }

   /// Record confirmed payment and either credit `balance_cents` (for `topup`)
   /// or verify/deliver `quantity` accounts (for `purchase`). Idempotent across
   /// concurrent callbacks & browser reloads.
   pub async fn settle_and_fulfill(
      &self,
      order_id: &str,
      provider: &str,
      reference: &str,
      paid_cents: i64,
   ) -> Result<ShopOrder, ShopError> {
      let lock = self.order_lock(order_id).await;
      let _guard = lock.lock().await;
      let now_ts = now();

      let (
         account_id,
         order_kind,
         pool_kind_str,
         contact_kind_str,
         quantity,
         unit_cents,
         already_delivered,
         already_fulfilled,
      ) =
         self.with(async |db| {
            let tx = db.transaction().await?;
            let Some(row) = tx
               .query_opt(
                  "SELECT account_id, provider, order_kind, pool_kind, contact_kind, cents,
                          quantity, unit_cents, status, delivered_count, fulfilled_at
                   FROM shop_orders WHERE id = $1 FOR UPDATE",
                  &[&order_id],
               )
               .await?
            else {
               return Err(ShopError::Message("order not found".into()));
            };
            let acct_id: i64 = row.get(0);
            let db_provider: String = row.get(1);
            let order_kind: String = row.get(2);
            let pool_kind: String = row.get(3);
            let contact_kind: String = row.get(4);
            let owed: i64 = row.get(5);
            let qty: i32 = row.get(6);
            let unit_c: i64 = row.get(7);
            let status: String = row.get(8);
            let delivered: i32 = row.get(9);
            let fulfilled_at: i64 = row.get(10);
            if db_provider != provider {
               return Err(ShopError::Message("provider mismatch".into()));
            }
            if status == "pending" {
               if paid_cents < owed {
                  return Err(ShopError::Message("paid short".into()));
               }
               if order_kind == "topup" {
                  tx.execute(
                     "UPDATE shop_accounts SET balance_cents = balance_cents + $2 WHERE id = $1",
                     &[&acct_id, &owed],
                  )
                  .await?;
                  tx.execute(
                     "UPDATE shop_orders
                      SET status = 'paid', provider_ref = $2, paid_at = $3, fulfilled_at = $3,
                          delivered_count = 1
                      WHERE id = $1",
                     &[&order_id, &reference, &now_ts],
                  )
                  .await?;
                  tx.commit().await?;
                  return Ok((acct_id, order_kind, pool_kind, contact_kind, qty, unit_c, 1, true));
               }
               tx.execute(
                  "UPDATE shop_orders
                   SET status = 'paid', provider_ref = $2, paid_at = $3
                   WHERE id = $1",
                  &[&order_id, &reference, &now_ts],
               )
               .await?;
            }
            tx.commit().await?;
            let done_flag = fulfilled_at > 0 || (order_kind != "topup" && delivered >= qty);
            Ok((
               acct_id,
               order_kind,
               pool_kind,
               contact_kind,
               qty,
               unit_c,
               delivered,
               done_flag,
            ))
         })
         .await?;

      if already_fulfilled || order_kind == "topup" {
         return self
            .order(order_id)
            .await?
            .ok_or_else(|| ShopError::Message("order disappeared".into()));
      }

      let sale_pool = SalePoolKind::parse(&pool_kind_str);
      let target_pool = sale_pool.account_pool();
      let allow_suspended = matches!(sale_pool, SalePoolKind::Suspended);
      let contact_filter = ShopContactKind::parse(&contact_kind_str).filter();

      let mut delivered = already_delivered;
      let mut transient_rounds = 0_u32;
      let mut stock_exhausted = false;

      while delivered < quantity {
         let batch_target = usize::try_from(quantity - delivered)
            .unwrap_or(1)
            .min(8);
         let mut claimed = Vec::with_capacity(batch_target);
         for _ in 0..batch_target {
            match self
               .accounts
               .claim_selling_candidate_filtered(target_pool, contact_filter)
               .await
            {
               Ok(Some(c)) => claimed.push(c),
               Ok(None) => {
                  stock_exhausted = true;
                  break;
               },
               Err(err) => {
                  tracing::warn!(order = order_id, "claim selling candidate failed: {err}");
                  break;
               },
            }
         }
         if claimed.is_empty() {
            break;
         }

         let mut set = JoinSet::new();
         for cand in claimed {
            let api = self.api.clone();
            set.spawn(async move {
               let verdict = api.check_selling_account(&cand, allow_suspended).await;
               (cand, verdict)
            });
         }

         let mut batch_had_progress = false;
         let mut batch_only_transient = true;
         while let Some(joined) = set.join_next().await {
            let Ok((cand, verdict)) = joined else {
               continue;
            };
            let id = cand.session.id;
            match verdict {
               PreSaleCheckVerdict::Valid { fresh_cookies } => {
                  batch_only_transient = false;
                  match self.accounts.finalize_selling_sold(id, &fresh_cookies).await {
                     Ok(vault) => {
                        if let Err(err) = self.record_delivery(order_id, id, &vault).await {
                           tracing::error!(
                              order = order_id,
                              account_id = id,
                              "failed to record delivery after marking sold: {err}"
                           );
                        } else {
                           delivered += 1;
                           batch_had_progress = true;
                        }
                     },
                     Err(err) => {
                        tracing::warn!(order = order_id, account_id = id, "finalize sold failed: {err}");
                        let _ = self.accounts.release_selling_claim_for(id, target_pool).await;
                     },
                  }
               },
               PreSaleCheckVerdict::Suspended { reason } => {
                  batch_only_transient = false;
                  tracing::info!(
                     order = order_id,
                     account_id = id,
                     username = %cand.session.username,
                     reason,
                     "moving suspended selling candidate into selling-suspended pool"
                  );
                  let _ = self.accounts.move_selling_to_suspended(id).await;
               },
               PreSaleCheckVerdict::Invalid { reason } => {
                  batch_only_transient = false;
                  tracing::info!(
                     order = order_id,
                     account_id = id,
                     username = %cand.session.username,
                     reason,
                     "retired invalid selling account during pre-sale check"
                  );
                  let _ = self.accounts.mark_selling_rejected(id).await;
               },
               PreSaleCheckVerdict::Transient { reason } => {
                  tracing::warn!(
                     order = order_id,
                     account_id = id,
                     reason,
                     "transient error during pre-sale check; releasing candidate"
                  );
                  let _ = self.accounts.release_selling_claim_for(id, target_pool).await;
               },
            }
         }

         if stock_exhausted {
            break;
         }
         if batch_only_transient && !batch_had_progress {
            transient_rounds += 1;
            if transient_rounds >= 3 {
               break;
            }
         }
      }

      let final_status = if delivered >= quantity { "paid" } else { "partial" };
      let undelivered_refund = if provider == "balance" && stock_exhausted && delivered < quantity {
         i64::from(quantity - delivered).saturating_mul(unit_cents)
      } else {
         0
      };
      let note = if delivered >= quantity {
         String::new()
      } else if stock_exhausted && undelivered_refund > 0 {
         format!(
            "Delivered {delivered} of {quantity} valid accounts (pool ran out after pre-sale filtering); refunded {} for {rem} undelivered to balance.",
            format_usd_cents(undelivered_refund),
            rem = quantity - delivered
         )
      } else if stock_exhausted {
         format!(
            "Delivered {delivered} of {quantity} valid accounts (for-sale pool ran out after pre-sale filtering). Contact https://t.me/let0w0 with order {order_id}."
         )
      } else {
         format!(
            "Delivered {delivered} of {quantity} accounts so far (temporary check retry pending)."
         )
      };
      let fulfilled_ts = if delivered >= quantity || stock_exhausted {
         now()
      } else {
         0
      };

      self.with(async |db| {
         let tx = db.transaction().await?;
         if undelivered_refund > 0 {
            tx.execute(
               "UPDATE shop_accounts SET balance_cents = balance_cents + $2 WHERE id = $1",
               &[&account_id, &undelivered_refund],
            )
            .await?;
         }
         tx.execute(
            "UPDATE shop_orders
             SET delivered_count = $2, status = $3, fulfilled_at = $4, note = $5
             WHERE id = $1",
            &[&order_id, &delivered, &final_status, &fulfilled_ts, &note],
         )
         .await?;
         tx.commit().await?;
         Ok(())
      })
      .await?;

      self.order(order_id)
         .await?
         .ok_or_else(|| ShopError::Message("order missing".into()))
   }

   async fn record_delivery(
      &self,
      order_id: &str,
      source_account_id: i64,
      vault: &VaultRecord,
   ) -> Result<(), ShopError> {
      let delivered_at = now();
      let cookies_json = serde_json::to_value(vault.merged_cookies())
         .map_err(|_| ShopError::Message("invalid cookies json".into()))?;
      // Store only buyer-safe sanitized details in shop_deliveries.extra (never Castle/keybox/attestation).
      let safe_extra = vault.buyer_details();
      self.with(async |db| {
         db.execute(
            "INSERT INTO shop_deliveries (
                order_id, source_account_id, username, password, email, email_password, phone,
                user_id, oauth_token, oauth_secret, auth_token, ct0, cookies, extra, delivered_at
             ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)",
            &[
               &order_id,
               &source_account_id,
               &vault.username,
               &vault.password,
               &vault.email,
               &vault.email_password,
               &vault.phone,
               &vault.user_id,
               &vault.oauth_token,
               &vault.oauth_secret,
               &vault.auth_token,
               &vault.ct0,
               &cookies_json,
               &safe_extra,
               &delivered_at,
            ],
         )
         .await?;
         Ok(())
      })
      .await
   }

   pub async fn order_with_deliveries(
      &self,
      order_id: &str,
   ) -> Result<Option<ShopOrderView>, ShopError> {
      let Some(order) = self.order(order_id).await? else {
         return Ok(None);
      };
      let deliveries = if order.is_topup() {
         Vec::new()
      } else {
         self.deliveries_for_order(order_id).await?
      };
      Ok(Some(ShopOrderView { order, deliveries }))
   }

   pub async fn orders_for_account(&self, account_id: i64) -> Result<Vec<ShopOrderView>, ShopError> {
      let orders = self
         .with(async |db| {
            let rows = db
               .query(
                  "SELECT id, account_id, provider, order_kind, pool_kind, contact_kind, quantity,
                          unit_cents, cents, include_details, checkout_ref, status, delivered_count,
                          created_at, paid_at, fulfilled_at, note
                   FROM shop_orders
                   WHERE account_id = $1
                   ORDER BY created_at DESC
                   LIMIT 50",
                  &[&account_id],
               )
               .await?;
            Ok(rows.iter().map(parse_full_order_row).collect::<Vec<_>>())
         })
         .await?;

      let mut out = Vec::with_capacity(orders.len());
      for order in orders {
         let deliveries = if order.paid && !order.is_topup() {
            self.deliveries_for_order(&order.id).await?
         } else {
            Vec::new()
         };
         out.push(ShopOrderView { order, deliveries });
      }
      Ok(out)
   }

   async fn deliveries_for_order(&self, order_id: &str) -> Result<Vec<DeliveredAccount>, ShopError> {
      self.with(async |db| {
         let rows = db
            .query(
               "SELECT id, source_account_id, username, password, email, email_password, phone,
                       user_id, oauth_token, oauth_secret, auth_token, ct0, cookies, extra,
                       delivered_at
                FROM shop_deliveries
                WHERE order_id = $1
                ORDER BY id ASC",
               &[&order_id],
            )
            .await?;
         Ok(rows
            .into_iter()
            .map(|r| {
               let cookies_val: Value = r.get(12);
               let cookies: BTreeMap<String, String> = cookies_val
                  .as_object()
                  .map(|obj| {
                     obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                        .collect()
                  })
                  .unwrap_or_default();
               let source_id: Option<i64> = r.get(1);
               DeliveredAccount {
                  id: r.get(0),
                  source_account_id: source_id,
                  vault: VaultRecord {
                     account_id: source_id.unwrap_or(0),
                     username: r.get(2),
                     password: r.get(3),
                     email: r.get(4),
                     email_password: r.get(5),
                     phone: r.get(6),
                     user_id: r.get(7),
                     oauth_token: r.get(8),
                     oauth_secret: r.get(9),
                     auth_token: r.get(10),
                     ct0: r.get(11),
                     cookies,
                     extra: r.get(13),
                  },
                  delivered_at: r.get(14),
               }
            })
            .collect())
      })
      .await
   }

   pub async fn recent_orders_admin(&self, limit: i64) -> Result<Vec<ShopOrder>, ShopError> {
      let clamped = limit.clamp(1, 200);
      self.with(async |db| {
         let rows = db
            .query(
               "SELECT id, account_id, provider, order_kind, pool_kind, contact_kind, quantity,
                       unit_cents, cents, include_details, checkout_ref, status, delivered_count,
                       created_at, paid_at, fulfilled_at, note
                FROM shop_orders
                ORDER BY created_at DESC
                LIMIT $1",
               &[&clamped],
            )
            .await?;
         Ok(rows.iter().map(parse_full_order_row).collect())
      })
      .await
   }

   /// Admin-triggered live pre-sale credential check of up to `limit` accounts
   /// in either `selling` (active) or `selling-suspended`, retiring dead/locked
   /// accounts and moving newly suspended active ones into `selling-suspended`.
   pub async fn audit_selling_pool(
      &self,
      pool: AccountPool,
      limit: usize,
   ) -> Result<SellingAuditSummary, ShopError> {
      let allow_suspended = matches!(pool, AccountPool::SellingSuspended);
      let count = limit.clamp(1, 50);
      let mut claimed = Vec::with_capacity(count);
      for _ in 0..count {
         match self.accounts.claim_selling_candidate_for(pool).await {
            Ok(Some(c)) => claimed.push(c),
            Ok(None) => break,
            Err(err) => return Err(ShopError::Message(err.to_string())),
         }
      }
      if claimed.is_empty() {
         return Ok(SellingAuditSummary::default());
      }
      let mut set = JoinSet::new();
      for cand in claimed {
         let api = self.api.clone();
         set.spawn(async move {
            let verdict = api.check_selling_account(&cand, allow_suspended).await;
            (cand, verdict)
         });
      }
      let mut summary = SellingAuditSummary::default();
      while let Some(res) = set.join_next().await {
         let Ok((cand, verdict)) = res else {
            continue;
         };
         summary.checked += 1;
         let id = cand.session.id;
         match verdict {
            PreSaleCheckVerdict::Valid { .. } => {
               summary.valid += 1;
               let _ = self.accounts.release_selling_claim_for(id, pool).await;
            },
            PreSaleCheckVerdict::Suspended { .. } => {
               summary.suspended += 1;
               let _ = self.accounts.move_selling_to_suspended(id).await;
            },
            PreSaleCheckVerdict::Invalid { .. } => {
               summary.invalid += 1;
               let _ = self.accounts.mark_selling_rejected(id).await;
            },
            PreSaleCheckVerdict::Transient { .. } => {
               summary.transient += 1;
               let _ = self.accounts.release_selling_claim_for(id, pool).await;
            },
         }
      }
      Ok(summary)
   }

   pub fn spawn_upkeep(self: &Arc<Self>) {
      let shop = Arc::clone(self);
      tokio::spawn(async move {
         let mut every = tokio::time::interval(UPKEEP_EVERY);
         every.tick().await;
         loop {
            every.tick().await;
            shop.upkeep_once().await;
         }
      });
   }

   async fn upkeep_once(&self) {
      let cutoff = now() - PENDING_WINDOW;
      let pending: Vec<ShopOrder> = self
         .with(async |db| {
            let rows = db
               .query(
                  "SELECT id, account_id, provider, order_kind, pool_kind, contact_kind, quantity,
                          unit_cents, cents, include_details, checkout_ref, status, delivered_count,
                          created_at, paid_at, fulfilled_at, note
                   FROM shop_orders
                   WHERE status = 'pending' AND provider IN ('stripe', 'lzt') AND created_at > $1
                   ORDER BY created_at DESC
                   LIMIT 50",
                  &[&cutoff],
               )
               .await?;
            Ok(rows.iter().map(parse_full_order_row).collect())
         })
         .await
         .unwrap_or_default();
      for order in pending {
         self.check_order(&order, None).await;
      }

      // Prune expired sessions.
      let ts = now();
      let _ = self
         .with(async |db| {
            db.execute("DELETE FROM shop_sessions WHERE expires_at <= $1", &[&ts])
               .await?;
            Ok(())
         })
         .await;
   }
}

fn parse_order_row(id: String, row: &tokio_postgres::Row) -> ShopOrder {
   let status: &str = row.get(10);
   ShopOrder {
      id,
      account_id: row.get(0),
      provider: row.get(1),
      order_kind: row.get(2),
      pool_kind: row.get(3),
      contact_kind: row.get(4),
      quantity: row.get(5),
      unit_cents: row.get(6),
      cents: row.get(7),
      include_details: row.get(8),
      checkout_ref: row.get(9),
      status: status.to_owned(),
      paid: status != "pending",
      delivered_count: row.get(11),
      created_at: row.get(12),
      paid_at: row.get(13),
      fulfilled_at: row.get(14),
      note: row.get(15),
   }
}

fn parse_full_order_row(row: &tokio_postgres::Row) -> ShopOrder {
   let id: String = row.get(0);
   let status: &str = row.get(11);
   ShopOrder {
      id,
      account_id: row.get(1),
      provider: row.get(2),
      order_kind: row.get(3),
      pool_kind: row.get(4),
      contact_kind: row.get(5),
      quantity: row.get(6),
      unit_cents: row.get(7),
      cents: row.get(8),
      include_details: row.get(9),
      checkout_ref: row.get(10),
      status: status.to_owned(),
      paid: status != "pending",
      delivered_count: row.get(12),
      created_at: row.get(13),
      paid_at: row.get(14),
      fulfilled_at: row.get(15),
      note: row.get(16),
   }
}

async fn stripe_shop_checkout(
   secret_key: &str,
   order: &ShopOrder,
   description: &str,
   success_url: &str,
   cancel_url: &str,
) -> Result<(String, String), PayError> {
   let fields = [
      ("mode", "payment".to_owned()),
      ("success_url", success_url.to_owned()),
      ("cancel_url", cancel_url.to_owned()),
      ("client_reference_id", order.id.clone()),
      ("metadata[shop_order]", order.id.clone()),
      ("line_items[0][quantity]", "1".to_owned()),
      ("line_items[0][price_data][currency]", "usd".to_owned()),
      (
         "line_items[0][price_data][unit_amount]",
         order.cents.to_string(),
      ),
      (
         "line_items[0][price_data][product_data][name]",
         description.to_owned(),
      ),
   ];
   let body = form_urlencoded::Serializer::new(String::new())
      .extend_pairs(fields.iter().map(|(k, v)| (*k, v.as_str())))
      .finish();
   let response = HTTP
      .post("https://api.stripe.com/v1/checkout/sessions")
      .bearer_auth(secret_key)
      .header("content-type", "application/x-www-form-urlencoded")
      .body(body)
      .send()
      .await
      .map_err(|err| PayError(format!("stripe request failed: {err}")))?;
   let status = response.status();
   let payload: Value = response.json().await.unwrap_or(Value::Null);
   if !status.is_success() {
      let msg = payload["error"]["message"]
         .as_str()
         .unwrap_or("Stripe rejected the checkout");
      return Err(PayError(format!("stripe {status}: {msg}")));
   }
   let url = payload["url"]
      .as_str()
      .filter(|u| donations::allowed_checkout_url("stripe", u))
      .ok_or_else(|| PayError("stripe did not return a checkout url".into()))?
      .to_owned();
   let id = payload["id"]
      .as_str()
      .ok_or_else(|| PayError("stripe did not return a checkout id".into()))?
      .to_owned();
   Ok((url, id))
}

async fn stripe_shop_paid(
   secret_key: &str,
   session_id: &str,
   order: &ShopOrder,
) -> Result<Option<i64>, PayError> {
   if !session_id.starts_with("cs_") || session_id.len() > 255 {
      return Ok(None);
   }
   let encoded: String = form_urlencoded::byte_serialize(session_id.as_bytes()).collect();
   let response = HTTP
      .get(format!("https://api.stripe.com/v1/checkout/sessions/{encoded}"))
      .bearer_auth(secret_key)
      .send()
      .await
      .map_err(|err| PayError(format!("stripe retrieve failed: {err}")))?;
   if !response.status().is_success() {
      return Ok(None);
   }
   let payload: Value = response.json().await.unwrap_or(Value::Null);
   if payload["mode"] != "payment"
      || payload["payment_status"] != "paid"
      || payload["metadata"]["shop_order"] != order.id
      || payload["currency"] != "usd"
   {
      return Ok(None);
   }
   Ok(payload["amount_total"].as_i64())
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn contact_kind_parses_and_reads_matching_stock() {
      assert_eq!(ShopContactKind::parse("email"), ShopContactKind::Email);
      assert_eq!(ShopContactKind::parse("SMS"), ShopContactKind::Sms);
      assert_eq!(ShopContactKind::parse("phone"), ShopContactKind::Sms);
      assert_eq!(ShopContactKind::parse(""), ShopContactKind::Any);

      let stats = Stats {
         selling:                 10,
         selling_email:           7,
         selling_phone:           3,
         selling_suspended:       5,
         selling_suspended_email: 4,
         selling_suspended_phone: 1,
         ..Stats::default()
      };
      assert_eq!(ShopContactKind::Any.available(&stats, SalePoolKind::Active), 10);
      assert_eq!(ShopContactKind::Email.available(&stats, SalePoolKind::Active), 7);
      assert_eq!(ShopContactKind::Sms.available(&stats, SalePoolKind::Active), 3);
      assert_eq!(ShopContactKind::Sms.available(&stats, SalePoolKind::Suspended), 1);
   }
}
