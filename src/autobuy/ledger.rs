//! The record of every order, kept in Postgres.
//!
//! An order is written here before the seller hears of it, with the key it
//! will be placed under, and each step after that is written as it happens.
//! A process that stops between any two steps starts again from the record:
//! an order request is repeated under its own key, a delivery already
//! fetched is imported from the copy kept here, and accounts already in the
//! pool are skipped as duplicates. Money is spent once and accounts arrive
//! once, whatever was interrupted.

use std::{
   collections::HashMap,
   env,
};

use futures_core::future::BoxFuture;
use serde::Serialize;
use tokio::sync::Mutex;
use tokio_postgres::{
   Client,
   NoTls,
   Row,
};

use super::{
   plan::{
      LineKey,
      Verdict,
   },
   settings::{
      Destination,
      Settings,
   },
};
use crate::accounts::Secret;

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
pub const DAY: i64 = 86_400;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS autobuy_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS autobuy_orders (
   id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
   created_at bigint NOT NULL,
   updated_at bigint NOT NULL,
   trigger text NOT NULL,
   trial boolean NOT NULL DEFAULT false,
   stage text NOT NULL,
   platform text NOT NULL,
   format_label text NOT NULL,
   parse_type text NOT NULL,
   unit_price_usd double precision NOT NULL,
   quantity integer NOT NULL,
   idempotency_key text NOT NULL UNIQUE,
   request_body text NOT NULL,
   seller_order_id text NOT NULL DEFAULT '',
   seller_order_code text NOT NULL DEFAULT '',
   seller_status text NOT NULL DEFAULT '',
   paid_quantity integer NOT NULL DEFAULT 0,
   total_usd double precision NOT NULL DEFAULT 0,
   balance_after_usd double precision,
   delivered_lines integer,
   public_quota integer,
   split_carry double precision,
   public_imported integer,
   public_duplicates integer,
   public_invalid integer,
   pass_imported integer,
   pass_duplicates integer,
   pass_invalid integer,
   note text NOT NULL DEFAULT '',
   delivery text,
   destination text NOT NULL DEFAULT 'search'
);
ALTER TABLE autobuy_orders
   ADD COLUMN IF NOT EXISTS destination text NOT NULL DEFAULT 'search';
CREATE INDEX IF NOT EXISTS autobuy_orders_created ON autobuy_orders (created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS autobuy_orders_open ON autobuy_orders (id)
   WHERE stage IN ('placing', 'paid', 'delivered', 'review');
CREATE TABLE IF NOT EXISTS autobuy_products (
   platform text NOT NULL,
   format_label text NOT NULL,
   parse_type text NOT NULL,
   verdict text NOT NULL,
   note text NOT NULL DEFAULT '',
   updated_at bigint NOT NULL,
   PRIMARY KEY (platform, format_label, parse_type)
);
CREATE TABLE IF NOT EXISTS autobuy_login_jobs (
   id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
   created_at bigint NOT NULL,
   updated_at bigint NOT NULL,
   stage text NOT NULL,
   idempotency_key text NOT NULL UNIQUE,
   lines text,
   line_count integer NOT NULL,
   public_share_percent double precision NOT NULL,
   job_id text NOT NULL DEFAULT '',
   seller_status text NOT NULL DEFAULT '',
   processed integer NOT NULL DEFAULT 0,
   success_count integer NOT NULL DEFAULT 0,
   failed_count integer NOT NULL DEFAULT 0,
   error_count integer NOT NULL DEFAULT 0,
   captured_usd double precision NOT NULL DEFAULT 0,
   refunded_usd double precision NOT NULL DEFAULT 0,
   public_imported integer,
   public_duplicates integer,
   public_invalid integer,
   pass_imported integer,
   pass_duplicates integer,
   pass_invalid integer,
   note text NOT NULL DEFAULT '',
   expires_at bigint,
   destination text NOT NULL DEFAULT 'search'
);
ALTER TABLE autobuy_login_jobs
   ADD COLUMN IF NOT EXISTS destination text NOT NULL DEFAULT 'search';
CREATE INDEX IF NOT EXISTS autobuy_login_jobs_created
   ON autobuy_login_jobs (created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS autobuy_login_jobs_open ON autobuy_login_jobs (id)
   WHERE stage IN ('creating', 'running', 'cancelling', 'delivered');
";

/// Every column but the two that hold credentials or the request.
const BRIEF_COLUMNS: &str =
   "id, created_at, updated_at, trigger, trial, stage, platform, format_label, parse_type, \
    unit_price_usd, quantity, seller_order_id, seller_order_code, seller_status, paid_quantity, \
    total_usd, balance_after_usd, delivered_lines, public_quota, split_carry, public_imported, \
    public_duplicates, public_invalid, pass_imported, pass_duplicates, pass_invalid, note, \
    destination";

/// Every login-job column but the two that hold credentials or the key.
const LOGIN_BRIEF_COLUMNS: &str =
   "id, created_at, updated_at, stage, line_count, public_share_percent, job_id, seller_status, \
    processed, success_count, failed_count, error_count, captured_usd, refunded_usd, \
    public_imported, public_duplicates, public_invalid, pass_imported, pass_duplicates, \
    pass_invalid, note, expires_at, destination";

/// Those columns, and the key and raw lines a job still being created needs.
const LOGIN_FULL_COLUMNS: &str =
   "id, created_at, updated_at, stage, line_count, public_share_percent, job_id, seller_status, \
    processed, success_count, failed_count, error_count, captured_usd, refunded_usd, \
    public_imported, public_duplicates, public_invalid, pass_imported, pass_duplicates, \
    pass_invalid, note, expires_at, destination, idempotency_key, lines";

/// What set an order off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
   /// The ceiling stayed under the threshold.
   Auto,
   /// An operator pressed Buy.
   Manual,
}

impl Trigger {
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Auto => "auto",
         Self::Manual => "manual",
      }
   }

   fn parse(value: &str) -> Self {
      if value == "manual" {
         Self::Manual
      } else {
         Self::Auto
      }
   }
}

/// How far an order has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
   /// Written down. The request may or may not have reached the seller.
   Placing,
   /// The seller holds an order for it, so the wallet was charged. Its
   /// accounts are not fetched yet.
   Paid,
   /// The accounts are fetched and kept in the record. Not all are imported.
   Delivered,
   /// Every account that could be imported is in a pool.
   Imported,
   /// Refused, or paid and never delivered. Nothing to import.
   Failed,
   /// What became of it is not known. Nothing more is bought until an
   /// operator has looked.
   Review,
   /// A review an operator closed.
   Dismissed,
}

impl Stage {
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Placing => "placing",
         Self::Paid => "paid",
         Self::Delivered => "delivered",
         Self::Imported => "imported",
         Self::Failed => "failed",
         Self::Review => "review",
         Self::Dismissed => "dismissed",
      }
   }

   fn parse(value: &str) -> Self {
      match value {
         "placing" => Self::Placing,
         "paid" => Self::Paid,
         "delivered" => Self::Delivered,
         "imported" => Self::Imported,
         "failed" => Self::Failed,
         "dismissed" => Self::Dismissed,
         // A stage this build does not know is one it must not act on.
         _ => Self::Review,
      }
   }

   /// Still on its way: the engine has more to do for it.
   pub const fn in_flight(self) -> bool {
      matches!(self, Self::Placing | Self::Paid | Self::Delivered)
   }
}

/// What one import of one part of a delivery did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Imported {
   /// Accounts added to the pool.
   pub imported:   u32,
   /// Accounts the pool already had.
   pub duplicates: u32,
   /// Lines that are not an account.
   pub invalid:    u32,
}

impl Imported {
   /// Lines that are an account, new or not.
   pub const fn usable(&self) -> u32 {
      self.imported.saturating_add(self.duplicates)
   }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Order {
   pub id:                i64,
   pub created_at:        i64,
   pub updated_at:        i64,
   pub trigger:           Trigger,
   /// Which pool family this order imports into (`search` or `view`).
   pub destination:       Destination,
   /// The first order of a product, kept small.
   pub trial:             bool,
   pub stage:             Stage,
   pub line:              LineKey,
   pub unit_price_usd:    f64,
   /// Accounts asked for.
   pub quantity:          u32,
   /// The key the order is placed under, and placed again under if the
   /// first request got no clear answer.
   #[serde(skip)]
   pub idempotency_key:   String,
   /// The request, byte for byte, so a repeat is the same request.
   #[serde(skip)]
   pub request_body:      String,
   pub seller_order_id:   String,
   pub seller_order_code: String,
   pub seller_status:     String,
   /// Accounts the seller charged for.
   pub paid_quantity:     u32,
   pub total_usd:         f64,
   pub balance_after_usd: Option<f64>,
   /// Account lines in the delivery.
   pub delivered_lines:   Option<u32>,
   /// How many of those lines go to the public pool.
   pub public_quota:      Option<u32>,
   /// The fraction of a public account owed to the next delivery.
   pub split_carry:       Option<f64>,
   pub public:            Option<Imported>,
   pub pass:              Option<Imported>,
   /// What went wrong, or a remark for the operator.
   pub note:              String,
   /// The delivered accounts, kept only until they are imported.
   #[serde(skip)]
   pub delivery:          Option<String>,
}

impl Order {
   /// The seller holds an order for this one, so the wallet paid for it.
   pub fn charged(&self) -> bool {
      !self.seller_order_id.is_empty() && self.stage != Stage::Failed
   }

   /// Whether the seller was ever sent this order without saying no: it may
   /// have been charged, and nobody knows.
   pub fn in_doubt(&self) -> bool {
      self.seller_order_id.is_empty()
         && matches!(
            self.stage,
            Stage::Placing | Stage::Review | Stage::Dismissed
         )
   }

   /// New accounts this order put in the pools.
   pub fn new_accounts(&self) -> u64 {
      u64::from(self.public.map_or(0, |part| part.imported))
         + u64::from(self.pass.map_or(0, |part| part.imported))
   }

   /// Delivered lines that are an account, new or already held.
   pub fn usable_lines(&self) -> u32 {
      self
         .public
         .map_or(0, |part| part.usable())
         .saturating_add(self.pass.map_or(0, |part| part.usable()))
   }
}

/// An order about to be written down.
#[derive(Clone, Debug)]
pub struct NewOrder {
   pub now:             i64,
   pub trigger:         Trigger,
   pub destination:     Destination,
   pub trial:           bool,
   pub line:            LineKey,
   pub unit_price_usd:  f64,
   pub quantity:        u32,
   pub idempotency_key: String,
   pub request_body:    String,
}

impl NewOrder {
   pub fn into_order(self, id: i64) -> Order {
      Order {
         id,
         created_at: self.now,
         updated_at: self.now,
         trigger: self.trigger,
         destination: self.destination,
         trial: self.trial,
         stage: Stage::Placing,
         line: self.line,
         unit_price_usd: self.unit_price_usd,
         quantity: self.quantity,
         idempotency_key: self.idempotency_key,
         request_body: self.request_body,
         seller_order_id: String::new(),
         seller_order_code: String::new(),
         seller_status: String::new(),
         paid_quantity: 0,
         total_usd: 0.0,
         balance_after_usd: None,
         delivered_lines: None,
         public_quota: None,
         split_carry: None,
         public: None,
         pass: None,
         note: String::new(),
         delivery: None,
      }
   }
}

/// Spending and accounts over one stretch of time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Window {
   pub spent_usd: f64,
   /// New accounts imported.
   pub accounts:  u64,
   /// Orders the seller charged for.
   pub orders:    u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Totals {
   pub day:               Window,
   pub week:              Window,
   pub month:             Window,
   pub all:               Window,
   /// The last 24 hours as the daily budget counts them: what was spent,
   /// plus the full price of any order whose outcome is not known.
   pub committed_day_usd: f64,
   pub public_accounts:   u64,
   pub pass_accounts:     u64,
   /// When the last order was written down, whatever became of it.
   pub last_order_at:     Option<i64>,
   /// When the last order the seller charged for was written down.
   pub last_bought_at:    Option<i64>,
   /// How many of the latest orders in a row were refused.
   pub failed_streak:     u32,
}

impl Totals {
   /// The totals of `orders`, in any order. The Postgres ledger works the
   /// same sums out in SQL; a test holds the two to the same answer.
   pub fn of<'a>(orders: impl IntoIterator<Item = &'a Order>, now: i64) -> Self {
      let mut totals = Self::default();
      let mut latest: Vec<(i64, i64, Stage)> = Vec::new();
      for order in orders {
         latest.push((order.created_at, order.id, order.stage));
         totals.last_order_at = totals.last_order_at.max(Some(order.created_at));
         let age = now - order.created_at;
         if order.in_doubt() && age < DAY {
            totals.committed_day_usd += f64::from(order.quantity) * order.unit_price_usd;
         }
         if !order.charged() {
            continue;
         }
         totals.last_bought_at = totals.last_bought_at.max(Some(order.created_at));
         totals.public_accounts += u64::from(order.public.map_or(0, |part| part.imported));
         totals.pass_accounts += u64::from(order.pass.map_or(0, |part| part.imported));
         let add = |window: &mut Window| {
            window.spent_usd += order.total_usd;
            window.accounts += order.new_accounts();
            window.orders += 1;
         };
         add(&mut totals.all);
         if age < 30 * DAY {
            add(&mut totals.month);
         }
         if age < 7 * DAY {
            add(&mut totals.week);
         }
         if age < DAY {
            add(&mut totals.day);
            totals.committed_day_usd += order.total_usd;
         }
      }
      latest.sort_unstable_by(|left, right| (right.0, right.1).cmp(&(left.0, left.1)));
      totals.failed_streak = u32::try_from(
         latest
            .iter()
            .take_while(|entry| entry.2 == Stage::Failed)
            .count(),
      )
      .unwrap_or(u32::MAX);
      totals
   }
}

/// How far an X Login job has got. Mirrors the seller's own job lifecycle,
/// with two of our own at the ends: `Creating` before the seller has heard
/// of it, and `Imported`/`Failed`/`Cancelled` once we are done with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginStage {
   /// Written down with its lines and key. The create request may or may not
   /// have reached the seller.
   Creating,
   /// The seller is signing the accounts in. Polled until it is done.
   Running,
   /// An operator asked to stop it; the seller is being told.
   Cancelling,
   /// Finished with sessions to fetch. Not all are imported.
   Delivered,
   /// Every session that could be imported is in a pool.
   Imported,
   /// Refused, failed, or expired with nothing to import.
   Failed,
   /// Stopped by an operator with nothing imported.
   Cancelled,
}

impl LoginStage {
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Creating => "creating",
         Self::Running => "running",
         Self::Cancelling => "cancelling",
         Self::Delivered => "delivered",
         Self::Imported => "imported",
         Self::Failed => "failed",
         Self::Cancelled => "cancelled",
      }
   }

   fn parse(value: &str) -> Self {
      match value {
         "creating" => Self::Creating,
         "running" => Self::Running,
         "cancelling" => Self::Cancelling,
         "delivered" => Self::Delivered,
         "imported" => Self::Imported,
         "cancelled" => Self::Cancelled,
         // A stage this build does not know is treated as done, not acted on.
         _ => Self::Failed,
      }
   }

   /// The engine has more to do for it.
   pub const fn in_flight(self) -> bool {
      matches!(
         self,
         Self::Creating | Self::Running | Self::Cancelling | Self::Delivered
      )
   }
}

/// One X Login job: a batch of `username:password:2fa_secret` lines signed in
/// for their `auth_token` and `ct0`, and split into the pools like a
/// delivery.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LoginJob {
   pub id:                   i64,
   pub created_at:           i64,
   pub updated_at:           i64,
   pub stage:                LoginStage,
   /// The key the job is created under, and created again under if the first
   /// request got no clear answer.
   #[serde(skip)]
   pub idempotency_key:      String,
   /// The raw account lines, kept only until the seller has the job.
   #[serde(skip)]
   pub lines:                Option<String>,
   pub line_count:           u32,
   /// The share of signed-in sessions sent to the public pool.
   pub public_share_percent: f64,
   /// Which pool family this job imports into (`search` or `view`).
   pub destination:          Destination,
   /// The seller's id for the job, `xlj_…`.
   pub job_id:               String,
   pub seller_status:        String,
   pub processed:            u32,
   pub success:              u32,
   pub failed:               u32,
   pub errors:               u32,
   pub captured_usd:         f64,
   pub refunded_usd:         f64,
   pub public:               Option<Imported>,
   pub pass:                 Option<Imported>,
   pub note:                 String,
   pub expires_at:           Option<i64>,
}

impl LoginJob {
   /// New sessions this job put in the pools.
   pub fn new_accounts(&self) -> u64 {
      u64::from(self.public.map_or(0, |part| part.imported))
         + u64::from(self.pass.map_or(0, |part| part.imported))
   }

   /// The seller has charged this job's wallet for something.
   pub fn charged(&self) -> bool {
      self.captured_usd > 0.0
   }
}

/// A login job about to be written down.
#[derive(Clone, Debug)]
pub struct NewLoginJob {
   pub now:                  i64,
   pub idempotency_key:      String,
   pub lines:                String,
   pub line_count:           u32,
   pub public_share_percent: f64,
   pub destination:          Destination,
}

impl NewLoginJob {
   pub fn into_job(self, id: i64) -> LoginJob {
      LoginJob {
         id,
         created_at: self.now,
         updated_at: self.now,
         stage: LoginStage::Creating,
         idempotency_key: self.idempotency_key,
         lines: Some(self.lines),
         line_count: self.line_count,
         public_share_percent: self.public_share_percent,
         destination: self.destination,
         job_id: String::new(),
         seller_status: String::new(),
         processed: 0,
         success: 0,
         failed: 0,
         errors: 0,
         captured_usd: 0.0,
         refunded_usd: 0.0,
         public: None,
         pass: None,
         note: String::new(),
         expires_at: None,
      }
   }
}

/// The spending and sessions of every X Login job, for the dashboard.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct LoginTotals {
   /// Jobs the seller charged for.
   pub jobs:             u64,
   pub public_accounts:  u64,
   pub pass_accounts:    u64,
   /// Sessions imported, public and search-pass together.
   pub accounts:         u64,
   pub captured_usd:     f64,
   pub refunded_usd:     f64,
   /// Captured in the last 24 hours.
   pub captured_day_usd: f64,
}

impl LoginTotals {
   /// The totals of `jobs`, in any order. The Postgres ledger works the same
   /// sums out in SQL; a test holds the two to the same answer.
   pub fn of<'a>(jobs: impl IntoIterator<Item = &'a LoginJob>, now: i64) -> Self {
      let mut totals = Self::default();
      for job in jobs {
         totals.captured_usd += job.captured_usd;
         totals.refunded_usd += job.refunded_usd;
         if now - job.created_at < DAY {
            totals.captured_day_usd += job.captured_usd;
         }
         if !job.charged() {
            continue;
         }
         totals.jobs += 1;
         totals.public_accounts += u64::from(job.public.map_or(0, |part| part.imported));
         totals.pass_accounts += u64::from(job.pass.map_or(0, |part| part.imported));
      }
      totals.accounts = totals.public_accounts + totals.pass_accounts;
      totals
   }
}

/// What a product's last delivery showed, with the remark that goes with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ProductVerdict {
   pub verdict:    Verdict,
   pub note:       String,
   pub updated_at: i64,
}

/// The record, as the engine and the dashboard use it. A trait so the order
/// pipeline can be run without a database.
pub trait Ledger: Send + Sync + 'static {
   /// The stored settings. `Ok(None)` is the database saying there are none,
   /// which is different from it not answering.
   fn load_settings(&self) -> BoxFuture<'_, Result<Option<Settings>, String>>;
   fn save_settings<'a>(
      &'a self,
      settings: &'a Settings,
      now: i64,
   ) -> BoxFuture<'a, Result<(), String>>;
   /// Write an order down before it is placed.
   fn open_order(&self, new: NewOrder) -> BoxFuture<'_, Result<Order, String>>;
   fn save_order<'a>(&'a self, order: &'a Order) -> BoxFuture<'a, Result<(), String>>;
   /// Orders the engine is not done with, and ones waiting on an operator,
   /// oldest first, whole.
   fn unfinished(&self) -> BoxFuture<'_, Result<Vec<Order>, String>>;
   /// The latest orders, newest first, without their requests or deliveries.
   fn recent(&self, limit: u32) -> BoxFuture<'_, Result<Vec<Order>, String>>;
   fn totals(&self, now: i64) -> BoxFuture<'_, Result<Totals, String>>;
   /// The fraction of a public account the last delivery left owing.
   fn carry(&self) -> BoxFuture<'_, Result<f64, String>>;
   fn verdicts(&self) -> BoxFuture<'_, Result<HashMap<LineKey, ProductVerdict>, String>>;
   fn set_verdict<'a>(
      &'a self,
      line: &'a LineKey,
      verdict: Verdict,
      note: &'a str,
      now: i64,
   ) -> BoxFuture<'a, Result<(), String>>;
   /// Forget what is known of a product. `true` when there was something.
   fn clear_verdict<'a>(&'a self, line: &'a LineKey) -> BoxFuture<'a, Result<bool, String>>;
   /// Close an order that waits on an operator. `true` when one was.
   fn dismiss(&self, id: i64, now: i64) -> BoxFuture<'_, Result<bool, String>>;

   /// Write an X Login job down, with its lines and key, before the seller
   /// hears of it.
   fn open_login_job(&self, new: NewLoginJob) -> BoxFuture<'_, Result<LoginJob, String>>;
   fn save_login_job<'a>(&'a self, job: &'a LoginJob) -> BoxFuture<'a, Result<(), String>>;
   /// Mark a job for cancellation. `true` when it was still going.
   fn request_login_cancel(&self, id: i64, now: i64) -> BoxFuture<'_, Result<bool, String>>;
   /// Jobs the engine is not done with, oldest first, with their lines.
   fn unfinished_login_jobs(&self) -> BoxFuture<'_, Result<Vec<LoginJob>, String>>;
   /// The latest jobs, newest first, without their lines or key.
   fn recent_login_jobs(&self, limit: u32) -> BoxFuture<'_, Result<Vec<LoginJob>, String>>;
   fn login_totals(&self, now: i64) -> BoxFuture<'_, Result<LoginTotals, String>>;
}

fn db_error(err: tokio_postgres::Error) -> String {
   // The server's message for a failed statement names columns and
   // constraints, never a bound value.
   match err.as_db_error() {
      Some(db) => format!("postgres: {}", db.message()),
      None => "postgres: connection failed".to_owned(),
   }
}

fn to_i32(value: u32) -> i32 {
   i32::try_from(value).unwrap_or(i32::MAX)
}

fn from_i32(value: i32) -> u32 {
   u32::try_from(value).unwrap_or(0)
}

fn part(row: &Row, first: usize) -> Result<Option<Imported>, tokio_postgres::Error> {
   let imported: Option<i32> = row.try_get(first)?;
   let duplicates: Option<i32> = row.try_get(first + 1)?;
   let invalid: Option<i32> = row.try_get(first + 2)?;
   Ok(imported.map(|imported| {
      Imported {
         imported:   from_i32(imported),
         duplicates: from_i32(duplicates.unwrap_or(0)),
         invalid:    from_i32(invalid.unwrap_or(0)),
      }
   }))
}

/// An order from a row of [`BRIEF_COLUMNS`].
fn brief(row: &Row) -> Result<Order, tokio_postgres::Error> {
   let trigger: String = row.try_get(3)?;
   let stage: String = row.try_get(5)?;
   let platform: String = row.try_get(6)?;
   let format_label: String = row.try_get(7)?;
   let parse_type: String = row.try_get(8)?;
   let destination: String = row.try_get(27)?;
   Ok(Order {
      id:                row.try_get(0)?,
      created_at:        row.try_get(1)?,
      updated_at:        row.try_get(2)?,
      trigger:           Trigger::parse(&trigger),
      destination:       Destination::from_stored(&destination),
      trial:             row.try_get(4)?,
      stage:             Stage::parse(&stage),
      line:              LineKey {
         platform,
         format_label,
         parse_type,
      },
      unit_price_usd:    row.try_get(9)?,
      quantity:          from_i32(row.try_get(10)?),
      idempotency_key:   String::new(),
      request_body:      String::new(),
      seller_order_id:   row.try_get(11)?,
      seller_order_code: row.try_get(12)?,
      seller_status:     row.try_get(13)?,
      paid_quantity:     from_i32(row.try_get(14)?),
      total_usd:         row.try_get(15)?,
      balance_after_usd: row.try_get(16)?,
      delivered_lines:   row.try_get::<_, Option<i32>>(17)?.map(from_i32),
      public_quota:      row.try_get::<_, Option<i32>>(18)?.map(from_i32),
      split_carry:       row.try_get(19)?,
      public:            part(row, 20)?,
      pass:              part(row, 23)?,
      note:              row.try_get(26)?,
      delivery:          None,
   })
}

/// A login job from a row of [`LOGIN_BRIEF_COLUMNS`]. Its key and lines are
/// left empty; [`login_full`] reads those too.
fn login_brief(row: &Row) -> Result<LoginJob, tokio_postgres::Error> {
   let stage: String = row.try_get(3)?;
   let destination: String = row.try_get(22)?;
   Ok(LoginJob {
      id:                   row.try_get(0)?,
      created_at:           row.try_get(1)?,
      updated_at:           row.try_get(2)?,
      stage:                LoginStage::parse(&stage),
      idempotency_key:      String::new(),
      lines:                None,
      line_count:           from_i32(row.try_get(4)?),
      public_share_percent: row.try_get(5)?,
      destination:          Destination::from_stored(&destination),
      job_id:               row.try_get(6)?,
      seller_status:        row.try_get(7)?,
      processed:            from_i32(row.try_get(8)?),
      success:              from_i32(row.try_get(9)?),
      failed:               from_i32(row.try_get(10)?),
      errors:               from_i32(row.try_get(11)?),
      captured_usd:         row.try_get(12)?,
      refunded_usd:         row.try_get(13)?,
      public:               part(row, 14)?,
      pass:                 part(row, 17)?,
      note:                 row.try_get(20)?,
      expires_at:           row.try_get(21)?,
   })
}

/// A login job from a row of [`LOGIN_FULL_COLUMNS`], key and lines included.
fn login_full(row: &Row) -> Result<LoginJob, tokio_postgres::Error> {
   let mut job = login_brief(row)?;
   job.idempotency_key = row.try_get(23)?;
   job.lines = row.try_get::<_, Option<String>>(24)?;
   Ok(job)
}

/// The Postgres ledger. One connection, opened when first needed and again
/// whenever the server has closed it.
pub struct PgLedger {
   db: Mutex<Option<Client>>,
}

impl PgLedger {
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
            tracing::warn!("postgres auto-buy connection closed");
         }
      });
      client.batch_execute(SCHEMA).await?;
      Ok(client)
   }

   /// Run `work` on the connection, opening it first if it is closed.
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

impl Default for PgLedger {
   fn default() -> Self {
      Self::new()
   }
}

impl Ledger for PgLedger {
   fn load_settings(&self) -> BoxFuture<'_, Result<Option<Settings>, String>> {
      Box::pin(async move {
         let body = self
            .with(async |db| {
               db.query_opt("SELECT body FROM autobuy_settings WHERE id = 1", &[])
                  .await?
                  .map(|row| row.try_get::<_, serde_json::Value>(0))
                  .transpose()
            })
            .await?;
         match body {
            None => Ok(None),
            // Only an object is settings. Anything else that happens to
            // deserialize would come out as the defaults, which say "on".
            Some(body) if body.is_object() => {
               serde_json::from_value::<Settings>(body)
                  .map(|settings| Some(settings.repaired()))
                  .map_err(|_| "the stored auto-buy settings cannot be read".to_owned())
            },
            Some(_) => Err("the stored auto-buy settings cannot be read".to_owned()),
         }
      })
   }

   fn save_settings<'a>(
      &'a self,
      settings: &'a Settings,
      now: i64,
   ) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let body = serde_json::to_value(settings)
            .map_err(|_| "the auto-buy settings cannot be stored".to_owned())?;
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO autobuy_settings (id, body, updated_at) VALUES (1, $1, $2)
                   ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body, updated_at = \
                   EXCLUDED.updated_at",
                  &[&body, &now],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn open_order(&self, new: NewOrder) -> BoxFuture<'_, Result<Order, String>> {
      Box::pin(async move {
         let id = self
            .with(async |db| {
               db.query_one(
                  "INSERT INTO autobuy_orders
                      (created_at, updated_at, trigger, trial, stage, platform, format_label,
                       parse_type, unit_price_usd, quantity, idempotency_key, request_body,
                       destination)
                   VALUES ($1, $1, $2, $3, 'placing', $4, $5, $6, $7, $8, $9, $10, $11)
                   RETURNING id",
                  &[
                     &new.now,
                     &new.trigger.as_str(),
                     &new.trial,
                     &new.line.platform,
                     &new.line.format_label,
                     &new.line.parse_type,
                     &new.unit_price_usd,
                     &to_i32(new.quantity),
                     &new.idempotency_key,
                     &new.request_body,
                     &new.destination.as_str(),
                  ],
               )
               .await?
               .try_get::<_, i64>(0)
            })
            .await?;
         Ok(new.into_order(id))
      })
   }

   fn save_order<'a>(&'a self, order: &'a Order) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let changed = self
            .with(async |db| {
               db.execute(
                  "UPDATE autobuy_orders SET
                      updated_at = $2, stage = $3, seller_order_id = $4, seller_order_code = $5,
                      seller_status = $6, paid_quantity = $7, total_usd = $8,
                      balance_after_usd = $9, delivered_lines = $10, public_quota = $11,
                      split_carry = $12, public_imported = $13, public_duplicates = $14,
                      public_invalid = $15, pass_imported = $16, pass_duplicates = $17,
                      pass_invalid = $18, note = $19, delivery = $20
                   WHERE id = $1",
                  &[
                     &order.id,
                     &order.updated_at,
                     &order.stage.as_str(),
                     &order.seller_order_id,
                     &order.seller_order_code,
                     &order.seller_status,
                     &to_i32(order.paid_quantity),
                     &order.total_usd,
                     &order.balance_after_usd,
                     &order.delivered_lines.map(to_i32),
                     &order.public_quota.map(to_i32),
                     &order.split_carry,
                     &order.public.map(|part| to_i32(part.imported)),
                     &order.public.map(|part| to_i32(part.duplicates)),
                     &order.public.map(|part| to_i32(part.invalid)),
                     &order.pass.map(|part| to_i32(part.imported)),
                     &order.pass.map(|part| to_i32(part.duplicates)),
                     &order.pass.map(|part| to_i32(part.invalid)),
                     &order.note,
                     &Secret(order.delivery.as_deref()),
                  ],
               )
               .await
            })
            .await?;
         if changed == 1 {
            Ok(())
         } else {
            Err(format!("order {} is not in the ledger", order.id))
         }
      })
   }

   fn unfinished(&self) -> BoxFuture<'_, Result<Vec<Order>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.query(
                  &format!(
                     "SELECT {BRIEF_COLUMNS}, idempotency_key, request_body, delivery
                      FROM autobuy_orders
                      WHERE stage IN ('placing', 'paid', 'delivered', 'review')
                      ORDER BY id"
                  ),
                  &[],
               )
               .await?
               .iter()
               .map(|row| {
                  let mut order = brief(row)?;
                  order.idempotency_key = row.try_get(28)?;
                  order.request_body = row.try_get(29)?;
                  order.delivery = row.try_get(30)?;
                  Ok(order)
               })
               .collect()
            })
            .await
      })
   }

   fn recent(&self, limit: u32) -> BoxFuture<'_, Result<Vec<Order>, String>> {
      Box::pin(async move {
         let limit = i64::from(limit.clamp(1, 500));
         self
            .with(async |db| {
               db.query(
                  &format!(
                     "SELECT {BRIEF_COLUMNS} FROM autobuy_orders
                      ORDER BY created_at DESC, id DESC LIMIT $1"
                  ),
                  &[&limit],
               )
               .await?
               .iter()
               .map(brief)
               .collect()
            })
            .await
      })
   }

   fn totals(&self, now: i64) -> BoxFuture<'_, Result<Totals, String>> {
      Box::pin(async move {
         let day = now - DAY;
         let week = now - 7 * DAY;
         let month = now - 30 * DAY;
         self
            .with(async |db| {
               // `charged` and `in_doubt` are `Order::charged` and
               // `Order::in_doubt`, and each window is open at its old end,
               // as `Totals::of` has it.
               let row = db
                  .query_one(
                     "WITH o AS (
                         SELECT *,
                            seller_order_id <> '' AND stage <> 'failed' AS charged,
                            seller_order_id = ''
                               AND stage IN ('placing', 'review', 'dismissed') AS in_doubt,
                            COALESCE(public_imported, 0)::bigint
                               + COALESCE(pass_imported, 0)::bigint AS new_accounts
                         FROM autobuy_orders
                      )
                      SELECT
                         COALESCE(SUM(total_usd) FILTER (WHERE charged AND created_at > $1), 0),
                         COALESCE(SUM(new_accounts) FILTER (WHERE charged AND created_at > $1), \
                      0)::bigint,
                         COUNT(*) FILTER (WHERE charged AND created_at > $1),
                         COALESCE(SUM(total_usd) FILTER (WHERE charged AND created_at > $2), 0),
                         COALESCE(SUM(new_accounts) FILTER (WHERE charged AND created_at > $2), \
                      0)::bigint,
                         COUNT(*) FILTER (WHERE charged AND created_at > $2),
                         COALESCE(SUM(total_usd) FILTER (WHERE charged AND created_at > $3), 0),
                         COALESCE(SUM(new_accounts) FILTER (WHERE charged AND created_at > $3), \
                      0)::bigint,
                         COUNT(*) FILTER (WHERE charged AND created_at > $3),
                         COALESCE(SUM(total_usd) FILTER (WHERE charged), 0),
                         COALESCE(SUM(new_accounts) FILTER (WHERE charged), 0)::bigint,
                         COUNT(*) FILTER (WHERE charged),
                         COALESCE(SUM(quantity * unit_price_usd)
                            FILTER (WHERE in_doubt AND created_at > $1), 0),
                         COALESCE(SUM(COALESCE(public_imported, 0)::bigint)
                            FILTER (WHERE charged), 0)::bigint,
                         COALESCE(SUM(COALESCE(pass_imported, 0)::bigint)
                            FILTER (WHERE charged), 0)::bigint,
                         MAX(created_at),
                         MAX(created_at) FILTER (WHERE charged)
                      FROM o",
                     &[&day, &week, &month],
                  )
                  .await?;
               let window = |first: usize| -> Result<Window, tokio_postgres::Error> {
                  Ok(Window {
                     spent_usd: row.try_get(first)?,
                     accounts:  u64::try_from(row.try_get::<_, i64>(first + 1)?).unwrap_or(0),
                     orders:    u64::try_from(row.try_get::<_, i64>(first + 2)?).unwrap_or(0),
                  })
               };
               let day = window(0)?;
               let in_doubt_usd: f64 = row.try_get(12)?;
               // The newest orders, to count how many in a row were refused.
               let stages = db
                  .query(
                     "SELECT stage FROM autobuy_orders ORDER BY created_at DESC, id DESC LIMIT 64",
                     &[],
                  )
                  .await?;
               let mut failed_streak = 0_u32;
               for stage in &stages {
                  if stage.try_get::<_, String>(0)? != "failed" {
                     break;
                  }
                  failed_streak += 1;
               }
               Ok(Totals {
                  day,
                  week: window(3)?,
                  month: window(6)?,
                  all: window(9)?,
                  committed_day_usd: day.spent_usd + in_doubt_usd,
                  public_accounts: u64::try_from(row.try_get::<_, i64>(13)?).unwrap_or(0),
                  pass_accounts: u64::try_from(row.try_get::<_, i64>(14)?).unwrap_or(0),
                  last_order_at: row.try_get(15)?,
                  last_bought_at: row.try_get(16)?,
                  failed_streak,
               })
            })
            .await
      })
   }

   fn carry(&self) -> BoxFuture<'_, Result<f64, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               Ok(db
                  .query_opt(
                     "SELECT split_carry FROM autobuy_orders WHERE split_carry IS NOT NULL
                      ORDER BY id DESC LIMIT 1",
                     &[],
                  )
                  .await?
                  .map(|row| row.try_get::<_, f64>(0))
                  .transpose()?
                  .unwrap_or(0.0))
            })
            .await
      })
   }

   fn verdicts(&self) -> BoxFuture<'_, Result<HashMap<LineKey, ProductVerdict>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.query(
                  "SELECT platform, format_label, parse_type, verdict, note, updated_at
                   FROM autobuy_products",
                  &[],
               )
               .await?
               .iter()
               .map(|row| {
                  let verdict: String = row.try_get(3)?;
                  Ok((
                     LineKey {
                        platform:     row.try_get(0)?,
                        format_label: row.try_get(1)?,
                        parse_type:   row.try_get(2)?,
                     },
                     ProductVerdict {
                        // Anything but a plain "proven" keeps the product
                        // out, which is the side to be wrong on.
                        verdict:    if verdict == "proven" {
                           Verdict::Proven
                        } else {
                           Verdict::Blocked
                        },
                        note:       row.try_get(4)?,
                        updated_at: row.try_get(5)?,
                     },
                  ))
               })
               .collect()
            })
            .await
      })
   }

   fn set_verdict<'a>(
      &'a self,
      line: &'a LineKey,
      verdict: Verdict,
      note: &'a str,
      now: i64,
   ) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let verdict = match verdict {
            Verdict::Proven => "proven",
            Verdict::Blocked => "blocked",
         };
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO autobuy_products
                      (platform, format_label, parse_type, verdict, note, updated_at)
                   VALUES ($1, $2, $3, $4, $5, $6)
                   ON CONFLICT (platform, format_label, parse_type) DO UPDATE SET
                      verdict = EXCLUDED.verdict, note = EXCLUDED.note,
                      updated_at = EXCLUDED.updated_at",
                  &[
                     &line.platform,
                     &line.format_label,
                     &line.parse_type,
                     &verdict,
                     &note,
                     &now,
                  ],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn clear_verdict<'a>(&'a self, line: &'a LineKey) -> BoxFuture<'a, Result<bool, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute(
                  "DELETE FROM autobuy_products
                   WHERE platform = $1 AND format_label = $2 AND parse_type = $3",
                  &[&line.platform, &line.format_label, &line.parse_type],
               )
               .await
               .map(|removed| removed > 0)
            })
            .await
      })
   }

   fn dismiss(&self, id: i64, now: i64) -> BoxFuture<'_, Result<bool, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute(
                  "UPDATE autobuy_orders SET stage = 'dismissed', updated_at = $2, delivery = NULL
                   WHERE id = $1 AND stage = 'review'",
                  &[&id, &now],
               )
               .await
               .map(|changed| changed > 0)
            })
            .await
      })
   }

   fn open_login_job(&self, new: NewLoginJob) -> BoxFuture<'_, Result<LoginJob, String>> {
      Box::pin(async move {
         let id = self
            .with(async |db| {
               db.query_one(
                  "INSERT INTO autobuy_login_jobs
                      (created_at, updated_at, stage, idempotency_key, lines, line_count,
                       public_share_percent, destination)
                   VALUES ($1, $1, 'creating', $2, $3, $4, $5, $6)
                   RETURNING id",
                  &[
                     &new.now,
                     &new.idempotency_key,
                     &Secret(&new.lines),
                     &to_i32(new.line_count),
                     &new.public_share_percent,
                     &new.destination.as_str(),
                  ],
               )
               .await?
               .try_get::<_, i64>(0)
            })
            .await?;
         Ok(new.into_job(id))
      })
   }

   fn save_login_job<'a>(&'a self, job: &'a LoginJob) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let lines = job.lines.as_ref().map(Secret);
         let public = job.public.map(|part| to_i32(part.imported));
         let public_duplicates = job.public.map(|part| to_i32(part.duplicates));
         let public_invalid = job.public.map(|part| to_i32(part.invalid));
         let pass = job.pass.map(|part| to_i32(part.imported));
         let pass_duplicates = job.pass.map(|part| to_i32(part.duplicates));
         let pass_invalid = job.pass.map(|part| to_i32(part.invalid));
         self
            .with(async |db| {
               db.execute(
                  "UPDATE autobuy_login_jobs SET
                      updated_at = $2, stage = $3, lines = $4, job_id = $5, seller_status = $6,
                      processed = $7, success_count = $8, failed_count = $9, error_count = $10,
                      captured_usd = $11, refunded_usd = $12, public_imported = $13,
                      public_duplicates = $14, public_invalid = $15, pass_imported = $16,
                      pass_duplicates = $17, pass_invalid = $18, note = $19, expires_at = $20
                   WHERE id = $1",
                  &[
                     &job.id,
                     &job.updated_at,
                     &job.stage.as_str(),
                     &lines,
                     &job.job_id,
                     &job.seller_status,
                     &to_i32(job.processed),
                     &to_i32(job.success),
                     &to_i32(job.failed),
                     &to_i32(job.errors),
                     &job.captured_usd,
                     &job.refunded_usd,
                     &public,
                     &public_duplicates,
                     &public_invalid,
                     &pass,
                     &pass_duplicates,
                     &pass_invalid,
                     &job.note,
                     &job.expires_at,
                  ],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn request_login_cancel(&self, id: i64, now: i64) -> BoxFuture<'_, Result<bool, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute(
                  "UPDATE autobuy_login_jobs SET stage = 'cancelling', updated_at = $2
                   WHERE id = $1 AND stage IN ('creating', 'running')",
                  &[&id, &now],
               )
               .await
               .map(|changed| changed > 0)
            })
            .await
      })
   }

   fn unfinished_login_jobs(&self) -> BoxFuture<'_, Result<Vec<LoginJob>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let rows = db
                  .query(
                     &format!(
                        "SELECT {LOGIN_FULL_COLUMNS} FROM autobuy_login_jobs
                         WHERE stage IN ('creating', 'running', 'cancelling', 'delivered')
                         ORDER BY id ASC"
                     ),
                     &[],
                  )
                  .await?;
               rows.iter().map(login_full).collect()
            })
            .await
      })
   }

   fn recent_login_jobs(&self, limit: u32) -> BoxFuture<'_, Result<Vec<LoginJob>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let rows = db
                  .query(
                     &format!(
                        "SELECT {LOGIN_BRIEF_COLUMNS} FROM autobuy_login_jobs
                         ORDER BY created_at DESC, id DESC LIMIT $1"
                     ),
                     &[&i64::from(limit)],
                  )
                  .await?;
               rows.iter().map(login_brief).collect()
            })
            .await
      })
   }

   fn login_totals(&self, now: i64) -> BoxFuture<'_, Result<LoginTotals, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let row = db
                  .query_one(
                     "SELECT
                         COUNT(*) FILTER (WHERE captured_usd > 0),
                         COALESCE(SUM(public_imported) FILTER (WHERE captured_usd > 0), 0),
                         COALESCE(SUM(pass_imported) FILTER (WHERE captured_usd > 0), 0),
                         COALESCE(SUM(captured_usd), 0),
                         COALESCE(SUM(refunded_usd), 0),
                         COALESCE(SUM(captured_usd) FILTER (WHERE created_at >= $1), 0)
                      FROM autobuy_login_jobs",
                     &[&(now - DAY)],
                  )
                  .await?;
               let jobs = u64::try_from(row.try_get::<_, i64>(0)?).unwrap_or(0);
               let public_accounts = u64::try_from(row.try_get::<_, i64>(1)?).unwrap_or(0);
               let pass_accounts = u64::try_from(row.try_get::<_, i64>(2)?).unwrap_or(0);
               Ok(LoginTotals {
                  jobs,
                  public_accounts,
                  pass_accounts,
                  accounts: public_accounts + pass_accounts,
                  captured_usd: row.try_get(3)?,
                  refunded_usd: row.try_get(4)?,
                  captured_day_usd: row.try_get(5)?,
               })
            })
            .await
      })
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   pub(crate) fn order(id: i64, created_at: i64, stage: Stage) -> Order {
      NewOrder {
         now:             created_at,
         trigger:         Trigger::Auto,
         destination:     Destination::Search,
         trial:           false,
         line:            LineKey::new("web", "v2", "login:pass:auth_token:ct0"),
         unit_price_usd:  0.02,
         quantity:        100,
         idempotency_key: format!("tp-{id:032x}"),
         request_body:    "{}".to_owned(),
      }
      .into_order(id)
      .with_stage(stage)
   }

   impl Order {
      fn with_stage(mut self, stage: Stage) -> Self {
         self.stage = stage;
         if matches!(stage, Stage::Paid | Stage::Delivered | Stage::Imported) {
            self.seller_order_id = format!("{:024x}", self.id);
            self.paid_quantity = self.quantity;
            self.total_usd = f64::from(self.quantity) * self.unit_price_usd;
         }
         if stage == Stage::Imported {
            self.public = Some(Imported {
               imported:   3,
               duplicates: 0,
               invalid:    0,
            });
            self.pass = Some(Imported {
               imported:   95,
               duplicates: 1,
               invalid:    1,
            });
         }
         self
      }
   }

   #[test]
   fn totals_count_what_was_charged_and_budget_what_may_have_been() {
      let now = 100 * DAY;
      let mut refunded = order(6, now - 50, Stage::Failed);
      // Paid and never delivered: the seller put the money back.
      refunded.seller_order_id = "673a0f2c7a8f4d2c9e9c2111".to_owned();
      refunded.total_usd = 2.0;
      let orders = [
         order(1, now - 40 * DAY, Stage::Imported),
         order(2, now - 10 * DAY, Stage::Imported),
         order(3, now - 2 * DAY, Stage::Imported),
         order(4, now - 3600, Stage::Imported),
         order(5, now - 600, Stage::Placing),
         refunded,
         order(7, now - 40, Stage::Failed),
         order(8, now - 30, Stage::Failed),
      ];
      let totals = Totals::of(&orders, now);
      assert_eq!(totals.day, Window {
         spent_usd: 2.0,
         accounts:  98,
         orders:    1,
      });
      assert_eq!(totals.week.orders, 2);
      assert_eq!(totals.month.orders, 3);
      assert_eq!(totals.all.orders, 4);
      assert!((totals.all.spent_usd - 8.0).abs() < 1.0e-9);
      assert_eq!(totals.all.accounts, 392);
      assert_eq!(totals.public_accounts, 12);
      assert_eq!(totals.pass_accounts, 380);
      // The order still being placed may have been charged: the budget
      // counts its full price until it is known.
      assert!((totals.committed_day_usd - 4.0).abs() < 1.0e-9);
      assert_eq!(totals.last_order_at, Some(now - 30));
      assert_eq!(totals.last_bought_at, Some(now - 3600));
      assert_eq!(totals.failed_streak, 3);

      assert_eq!(Totals::of(&[], now), Totals::default());
   }

   #[test]
   fn an_order_in_doubt_stays_in_the_budget_after_it_is_dismissed() {
      let now = 100 * DAY;
      for stage in [Stage::Placing, Stage::Review, Stage::Dismissed] {
         let unclear = order(1, now - 60, stage);
         assert!(unclear.in_doubt(), "{stage:?}");
         assert!(!unclear.charged(), "{stage:?}");
         let totals = Totals::of(&[unclear], now);
         assert!((totals.committed_day_usd - 2.0).abs() < 1.0e-9, "{stage:?}");
         assert_eq!(totals.day.orders, 0, "{stage:?}");
      }
      // A review of an order the seller did name is a charge, not a doubt.
      let mut named = order(2, now - 60, Stage::Review);
      named.seller_order_id = "673a0f2c7a8f4d2c9e9c2111".to_owned();
      named.total_usd = 1.5;
      assert!(named.charged());
      assert!(!named.in_doubt());
      assert!((Totals::of(&[named], now).committed_day_usd - 1.5).abs() < 1.0e-9);
      // A refusal costs nothing.
      let refused = order(3, now - 60, Stage::Failed);
      assert!(!refused.charged() && !refused.in_doubt());
      assert!(Totals::of(&[refused], now).committed_day_usd.abs() < 1.0e-9);
   }

   #[test]
   fn stages_and_triggers_round_trip_and_an_unknown_stage_waits_on_an_operator() {
      for stage in [
         Stage::Placing,
         Stage::Paid,
         Stage::Delivered,
         Stage::Imported,
         Stage::Failed,
         Stage::Review,
         Stage::Dismissed,
      ] {
         assert_eq!(Stage::parse(stage.as_str()), stage);
      }
      assert_eq!(Stage::parse("refunding"), Stage::Review);
      assert!(
         Stage::Placing.in_flight() && Stage::Paid.in_flight() && Stage::Delivered.in_flight()
      );
      assert!(!Stage::Review.in_flight() && !Stage::Imported.in_flight());
      for trigger in [Trigger::Auto, Trigger::Manual] {
         assert_eq!(Trigger::parse(trigger.as_str()), trigger);
      }
   }

   #[test]
   fn an_order_shown_on_the_dashboard_carries_no_key_request_or_accounts() {
      let mut shown = order(9, 1_000, Stage::Delivered);
      shown.delivery = Some("user:pass:mail:0123456789abcdef0123456789abcdef01234567".to_owned());
      shown.request_body = r#"{"cart":[]}"#.to_owned();
      let json = serde_json::to_string(&shown).unwrap();
      assert!(!json.contains("0123456789abcdef"));
      assert!(!json.contains("idempotency"));
      assert!(!json.contains("cart"));
      assert!(!json.contains("delivery\""));
      assert!(json.contains("\"stage\":\"delivered\""));
   }

   /// A ledger on the isolated test cluster, emptied.
   pub(crate) async fn isolated() -> PgLedger {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      assert!(
         url.starts_with("host=/tmp/teapot-runtime-test-"),
         "refusing to run against {url}"
      );
      let ledger = PgLedger::new();
      ledger
         .with(async |db| {
            db.batch_execute(
               "TRUNCATE autobuy_settings, autobuy_orders, autobuy_products, autobuy_login_jobs \
                RESTART IDENTITY",
            )
            .await
         })
         .await
         .unwrap();
      ledger
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn the_postgres_ledger_stores_and_sums_as_the_one_in_memory_does() {
      let ledger = isolated().await;
      let now = 100 * DAY;

      // Settings: none stored is said as such, then they round-trip.
      assert_eq!(ledger.load_settings().await.unwrap(), None);
      let settings = Settings {
         enabled: false,
         threshold_per_minute: 1800,
         public_share_percent: 2.5,
         platforms: vec!["web".to_owned(), "ios".to_owned()],
         product_filter: "auth_token".to_owned(),
         ..Settings::default()
      };
      ledger.save_settings(&settings, now).await.unwrap();
      assert_eq!(
         ledger.load_settings().await.unwrap(),
         Some(settings.clone())
      );
      ledger
         .save_settings(&Settings::default(), now)
         .await
         .unwrap();
      assert_eq!(
         ledger.load_settings().await.unwrap(),
         Some(Settings::default())
      );

      // An order is written down whole, and its key is taken once.
      let line = LineKey::new("web", "v2 | cookies", "login:pass:mail:auth_token:ct0:2fa");
      let new = |at: i64, key: &str| {
         NewOrder {
            now:             at,
            trigger:         Trigger::Auto,
            destination:     Destination::Search,
            trial:           false,
            line:            line.clone(),
            unit_price_usd:  0.02,
            quantity:        100,
            idempotency_key: key.to_owned(),
            request_body:    r#"{"cart":[{"quantity":100}]}"#.to_owned(),
         }
      };
      let mut first = ledger
         .open_order(new(now - 3600, "tp-first"))
         .await
         .unwrap();
      assert_eq!(first.id, 1);
      assert_eq!(first.stage, Stage::Placing);
      assert!(ledger.open_order(new(now, "tp-first")).await.is_err());
      assert_eq!(ledger.unfinished().await.unwrap(), [first.clone()]);
      assert!((ledger.totals(now).await.unwrap().committed_day_usd - 2.0).abs() < 1.0e-9);

      // Each step is kept, the delivery with it.
      first.stage = Stage::Delivered;
      first.updated_at = now - 3500;
      first.seller_order_id = "673a0f2c7a8f4d2c9e9c2111".to_owned();
      first.seller_order_code = "TS-20261202-0001".to_owned();
      first.seller_status = "DELIVERED".to_owned();
      first.paid_quantity = 100;
      first.total_usd = 2.0;
      first.balance_after_usd = Some(30.8);
      first.delivered_lines = Some(100);
      first.public_quota = Some(3);
      first.split_carry = Some(0.25);
      first.public = Some(Imported {
         imported:   3,
         duplicates: 0,
         invalid:    0,
      });
      first.note = "Delivered, and the accounts could not be imported yet.".to_owned();
      first.delivery = Some("user:pass:mail:0123:4567:2FA\nother:line".to_owned());
      ledger.save_order(&first).await.unwrap();
      assert_eq!(ledger.unfinished().await.unwrap(), [first.clone()]);
      assert!((ledger.carry().await.unwrap() - 0.25).abs() < 1.0e-12);
      // The dashboard's copy has neither the request nor the accounts.
      let shown = ledger.recent(10).await.unwrap();
      assert_eq!(shown.len(), 1);
      assert_eq!(shown[0].delivery, None);
      assert_eq!(shown[0].request_body, "");
      assert_eq!(shown[0].idempotency_key, "");
      assert_eq!(shown[0].public, first.public);
      assert_eq!(shown[0].pass, None);

      first.stage = Stage::Imported;
      first.pass = Some(Imported {
         imported:   95,
         duplicates: 1,
         invalid:    1,
      });
      first.note = "1 lines are not an account, 1 were already in the pools.".to_owned();
      first.delivery = None;
      ledger.save_order(&first).await.unwrap();
      assert!(ledger.unfinished().await.unwrap().is_empty());
      let missing = Order {
         id: 999,
         ..first.clone()
      };
      assert!(ledger.save_order(&missing).await.is_err());

      // Orders of every kind and age: the sums SQL makes are the sums the
      // memory ledger makes from the same rows.
      let mut all = vec![first];
      let ages = [
         (40 * DAY, Stage::Imported),
         (10 * DAY, Stage::Imported),
         (2 * DAY, Stage::Imported),
         (DAY, Stage::Imported),
         (DAY - 1, Stage::Imported),
         (7 * DAY, Stage::Imported),
         (7 * DAY - 1, Stage::Paid),
         (30 * DAY - 1, Stage::Delivered),
         (5000, Stage::Review),
         (4000, Stage::Dismissed),
         (3000, Stage::Placing),
         (2000, Stage::Failed),
         (900, Stage::Failed),
         (800, Stage::Failed),
      ];
      for (index, (age, stage)) in ages.into_iter().enumerate() {
         let mut order = ledger
            .open_order(new(now - age, &format!("tp-{index}")))
            .await
            .unwrap();
         let filled = super::tests::order(order.id, order.created_at, stage);
         order.stage = filled.stage;
         order.seller_order_id = filled.seller_order_id;
         order.paid_quantity = filled.paid_quantity;
         order.total_usd = filled.total_usd + index as f64 * 0.01;
         order.public = filled.public;
         order.pass = filled.pass;
         order.split_carry = Some(index as f64 / 100.0);
         ledger.save_order(&order).await.unwrap();
         all.push(order);
      }
      // A paid order the seller never delivered, and one in review that the
      // seller did name.
      let mut refunded = ledger
         .open_order(new(now - 700, "tp-refunded"))
         .await
         .unwrap();
      refunded.stage = Stage::Failed;
      refunded.seller_order_id = "673a0f2c7a8f4d2c9e9c2222".to_owned();
      refunded.total_usd = 2.0;
      ledger.save_order(&refunded).await.unwrap();
      all.push(refunded);
      let mut named = ledger.open_order(new(now - 600, "tp-named")).await.unwrap();
      named.stage = Stage::Review;
      named.seller_order_id = "673a0f2c7a8f4d2c9e9c3333".to_owned();
      named.total_usd = 1.5;
      ledger.save_order(&named).await.unwrap();
      all.push(named);

      let from_sql = ledger.totals(now).await.unwrap();
      let from_rows = Totals::of(&all, now);
      let close = |left: f64, right: f64| (left - right).abs() < 1.0e-9;
      for (sql, rows) in [
         (from_sql.day, from_rows.day),
         (from_sql.week, from_rows.week),
         (from_sql.month, from_rows.month),
         (from_sql.all, from_rows.all),
      ] {
         assert!(close(sql.spent_usd, rows.spent_usd), "{sql:?} {rows:?}");
         assert_eq!((sql.accounts, sql.orders), (rows.accounts, rows.orders));
      }
      assert!(close(
         from_sql.committed_day_usd,
         from_rows.committed_day_usd
      ));
      assert_eq!(from_sql.public_accounts, from_rows.public_accounts);
      assert_eq!(from_sql.pass_accounts, from_rows.pass_accounts);
      assert_eq!(from_sql.last_order_at, from_rows.last_order_at);
      assert_eq!(from_sql.last_bought_at, from_rows.last_bought_at);
      assert_eq!(from_sql.failed_streak, from_rows.failed_streak);
      // And they are not all zero: the comparison is of real figures.
      assert!(from_sql.day.orders >= 2 && from_sql.week.orders > from_sql.day.orders);
      assert!(from_sql.month.orders > from_sql.week.orders);
      assert!(from_sql.all.orders > from_sql.month.orders);
      assert!(from_sql.committed_day_usd > from_sql.day.spent_usd);
      assert_eq!(from_sql.failed_streak, 0);
      assert_eq!(from_sql.last_order_at, Some(now - 600));

      // What waits on the engine or on an operator, oldest first.
      let waiting = ledger.unfinished().await.unwrap();
      assert_eq!(
         waiting.iter().map(|order| order.stage).collect::<Vec<_>>(),
         [
            Stage::Paid,
            Stage::Delivered,
            Stage::Review,
            Stage::Placing,
            Stage::Review
         ]
      );
      assert!(
         waiting
            .iter()
            .all(|order| !order.idempotency_key.is_empty())
      );
      // The newest three, newest first. (The refused duplicate key above
      // used up an id, so they are read back from what was written.)
      let newest = ledger.recent(3).await.unwrap();
      let written: Vec<i64> = all.iter().rev().take(3).map(|order| order.id).collect();
      assert_eq!(
         newest.iter().map(|order| order.id).collect::<Vec<_>>(),
         written
      );
      assert_eq!(newest[0].stage, Stage::Review);
      assert_eq!(newest[1].stage, Stage::Failed);
      // The last order that set a carry is the one the next split reads.
      assert!((ledger.carry().await.unwrap() - 0.13).abs() < 1.0e-12);

      // Only an order in review can be dismissed, and only once.
      let review = waiting[2].id;
      assert!(ledger.dismiss(review, now).await.unwrap());
      assert!(!ledger.dismiss(review, now).await.unwrap());
      assert!(!ledger.dismiss(1, now).await.unwrap());
      assert!(!ledger.dismiss(12345, now).await.unwrap());
      assert_eq!(ledger.unfinished().await.unwrap().len(), 4);

      // Product verdicts: set, changed, read, cleared.
      assert!(ledger.verdicts().await.unwrap().is_empty());
      ledger
         .set_verdict(&line, Verdict::Blocked, "only 0 of 10 lines", now)
         .await
         .unwrap();
      let other = LineKey::new("ios", "v2", "x");
      ledger
         .set_verdict(&other, Verdict::Proven, "10 of 10", now)
         .await
         .unwrap();
      ledger
         .set_verdict(&line, Verdict::Proven, "100 of 100 lines imported", now + 5)
         .await
         .unwrap();
      let verdicts = ledger.verdicts().await.unwrap();
      assert_eq!(verdicts.len(), 2);
      assert_eq!(verdicts[&line], ProductVerdict {
         verdict:    Verdict::Proven,
         note:       "100 of 100 lines imported".to_owned(),
         updated_at: now + 5,
      });
      assert!(ledger.clear_verdict(&line).await.unwrap());
      assert!(!ledger.clear_verdict(&line).await.unwrap());
      assert_eq!(ledger.verdicts().await.unwrap().len(), 1);

      // A stored row an older build wrote, or a hand edited, is repaired on
      // the way in instead of being acted on as it is.
      ledger
         .with(async |db| {
            db.execute(
               "UPDATE autobuy_settings SET body = \
                \'{\"enabled\":true,\"threshold_per_minute\":0,\"platforms\":[\"email\"]}\'",
               &[],
            )
            .await
         })
         .await
         .unwrap();
      let repaired = ledger.load_settings().await.unwrap().unwrap();
      assert_eq!(repaired.threshold_per_minute, 1);
      assert_eq!(repaired.platforms, ["web", "android", "ios"]);
      // A row that is not settings at all is an error, never the defaults.
      for unreadable in ["[]", "\"on\"", "{\"enabled\":\"yes\"}"] {
         ledger
            .with(async |db| {
               db.execute("UPDATE autobuy_settings SET body = $1::text::jsonb", &[
                  &unreadable,
               ])
               .await
            })
            .await
            .unwrap();
         assert!(ledger.load_settings().await.is_err(), "{unreadable}");
      }
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn the_postgres_ledger_keeps_login_jobs_and_sums_them() {
      let ledger = isolated().await;
      let now = 100 * DAY;

      // A job is written down with its lines and key; the key is taken once.
      let mut job = ledger
         .open_login_job(NewLoginJob {
            now:                  now - 60,
            idempotency_key:      "tpl-first".to_owned(),
            lines:                "a:pass:SECRET\nb:pass:SECRET".to_owned(),
            line_count:           2,
            public_share_percent: 3.0,
            destination:          Destination::Search,
         })
         .await
         .unwrap();
      assert_eq!(job.id, 1);
      assert_eq!(job.stage, LoginStage::Creating);
      assert!(
         ledger
            .open_login_job(NewLoginJob {
               now,
               idempotency_key: "tpl-first".to_owned(),
               lines: "x".to_owned(),
               line_count: 1,
               public_share_percent: 3.0,
               destination: Destination::Search,
            })
            .await
            .is_err()
      );

      // While creating, it comes back whole, with its lines and key.
      let unfinished = ledger.unfinished_login_jobs().await.unwrap();
      assert_eq!(unfinished.len(), 1);
      assert_eq!(unfinished[0].idempotency_key, "tpl-first");
      assert_eq!(
         unfinished[0].lines.as_deref(),
         Some("a:pass:SECRET\nb:pass:SECRET")
      );

      // It runs, is imported, and the lines are dropped.
      job.stage = LoginStage::Imported;
      job.updated_at = now;
      job.lines = None;
      job.job_id = "xlj_abc123".to_owned();
      "completed".clone_into(&mut job.seller_status);
      job.processed = 2;
      job.success = 2;
      job.captured_usd = 0.002;
      job.public = Some(Imported {
         imported:   1,
         duplicates: 0,
         invalid:    0,
      });
      job.pass = Some(Imported {
         imported:   1,
         duplicates: 0,
         invalid:    0,
      });
      job.expires_at = Some(now + 3 * DAY);
      ledger.save_login_job(&job).await.unwrap();

      // Nothing unfinished now; the recent list holds it without its secrets.
      assert!(ledger.unfinished_login_jobs().await.unwrap().is_empty());
      let recent = ledger.recent_login_jobs(10).await.unwrap();
      assert_eq!(recent.len(), 1);
      assert_eq!(recent[0].stage, LoginStage::Imported);
      assert_eq!(recent[0].success, 2);
      assert!(recent[0].idempotency_key.is_empty() && recent[0].lines.is_none());
      assert_eq!(recent[0].job_id, "xlj_abc123");

      // The totals match what one would sum by hand.
      let totals = ledger.login_totals(now).await.unwrap();
      assert_eq!(totals, LoginTotals::of(&recent, now));
      assert_eq!(totals.jobs, 1);
      assert_eq!(totals.accounts, 2);
      assert_eq!((totals.public_accounts, totals.pass_accounts), (1, 1));
      assert!((totals.captured_usd - 0.002).abs() < 1.0e-9);
      assert!((totals.captured_day_usd - 0.002).abs() < 1.0e-9);

      // A second job that is still creating can be marked for cancellation,
      // and once only.
      let waiting = ledger
         .open_login_job(NewLoginJob {
            now,
            idempotency_key: "tpl-second".to_owned(),
            lines: "c:pass:SECRET".to_owned(),
            line_count: 1,
            public_share_percent: 3.0,
            destination: Destination::Search,
         })
         .await
         .unwrap();
      assert!(ledger.request_login_cancel(waiting.id, now).await.unwrap());
      assert!(!ledger.request_login_cancel(waiting.id, now).await.unwrap());
      let cancelling = ledger.unfinished_login_jobs().await.unwrap();
      assert_eq!(cancelling.len(), 1);
      assert_eq!(cancelling[0].stage, LoginStage::Cancelling);
   }

   /// The real account store behind the pools, with a ceiling set by hand.
   struct StorePools {
      store:    crate::accounts::AccountStore,
      capacity: crate::api::auth::SearchCapacity,
   }

   impl crate::autobuy::engine::Pools for StorePools {
      fn capacity(&self) -> crate::api::auth::SearchCapacity {
         self.capacity
      }

      fn lagging(&self) -> BoxFuture<'_, Result<u64, String>> {
         Box::pin(async { Ok(0) })
      }

      fn import<'a>(
         &'a self,
         text: &'a str,
         pool: crate::types::AccountPool,
      ) -> BoxFuture<'a, Result<Imported, String>> {
         Box::pin(async move {
            let summary = self
               .store
               .import_text(text, pool)
               .await
               .map_err(|err| err.to_string())?;
            Ok(Imported {
               imported:   u32::try_from(summary.imported).unwrap(),
               duplicates: u32::try_from(summary.duplicates).unwrap(),
               invalid:    u32::try_from(summary.invalid).unwrap(),
            })
         })
      }

      fn wake(&self) {}
   }

   /// Accounts in the store by pool: public search, search-pass, the rest.
   async fn stored(db: &Client) -> (i64, i64, i64) {
      let row = db
         .query_one(
            "SELECT count(*) FILTER (WHERE body->>\'pool\' = \'search\'),
                    count(*) FILTER (WHERE body->>\'pool\' = \'search-pass\'),
                    count(*) FILTER (WHERE body->>\'pool\' NOT IN (\'search\', \'search-pass\'))
             FROM account_sessions",
            &[],
         )
         .await
         .unwrap();
      (row.get(0), row.get(1), row.get(2))
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn a_round_lands_in_the_real_account_store_and_the_postgres_ledger() {
      use std::sync::{
         Arc,
         atomic::{
            AtomicI64,
            Ordering,
         },
      };

      use crate::{
         api::auth::{
            SearchCapacity,
            SearchPoolCapacity,
         },
         autobuy::{
            AutoBuy,
            engine::{
               Pools,
               Timing,
            },
            login::LoginClient,
            seller::Seller,
            tests::{
               FakeLoginClient,
               FakeSeller,
               Fault,
               Goods,
            },
         },
      };

      let ledger = Arc::new(isolated().await);
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      let (db, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
      tokio::spawn(connection);
      let store = crate::accounts::AccountStore::connect().await.unwrap();
      let sessions = env::temp_dir().join(format!("teapot-autobuy-{}.jsonl", std::process::id()));
      std::fs::write(&sessions, "").unwrap();
      store
         .migrate_legacy(sessions.to_str().unwrap(), "")
         .await
         .unwrap();
      std::fs::remove_file(&sessions).unwrap();
      db.batch_execute(
         "TRUNCATE account_sessions, account_cookies, account_import_batches RESTART IDENTITY \
          CASCADE",
      )
      .await
      .unwrap();

      ledger
         .save_settings(
            &Settings {
               sustain_minutes: 0,
               ..Settings::default()
            },
            1,
         )
         .await
         .unwrap();
      let seller = Arc::new(FakeSeller::new(32.8));
      seller.stock_up("web", "v2", 0.02, 500, Goods::Accounts);
      // The answer to the first order is lost once on its way back.
      seller.fault(Fault::AnswerLost, 1);
      let clock = Arc::new(AtomicI64::new(1_800_000_000));
      let assemble = || {
         let ticking = Arc::clone(&clock);
         AutoBuy::assemble(
            Arc::clone(&seller) as Arc<dyn Seller>,
            Arc::new(FakeLoginClient::new()) as Arc<dyn LoginClient>,
            Arc::clone(&ledger) as Arc<dyn Ledger>,
            Arc::new(StorePools {
               store:    store.clone(),
               capacity: SearchCapacity {
                  public: SearchPoolCapacity::default(),
                  pass:   SearchPoolCapacity {
                     ready:      240,
                     recovering: 0,
                     unverified: 182,
                     overdue:    0,
                  },
               },
            }) as Arc<dyn Pools>,
            Timing {
               place_attempts: 3,
               place_wait:     std::time::Duration::ZERO,
               poll_attempts:  2,
               poll_wait:      std::time::Duration::ZERO,
            },
            Arc::new(move || ticking.load(Ordering::SeqCst)),
         )
      };

      // The pools are 268 short: a trial of ten, then the rest.
      let (handle, mut engine) = assemble();
      engine.tick().await;
      let panel = handle.panel();
      assert_eq!(panel.state, "Bought", "{}", panel.headline);
      assert_eq!(
         panel.last_round.as_ref().unwrap().1,
         "Auto-buy: 268 new accounts for $5.36 in 2 orders (8 public, 260 search-pass)."
      );
      assert_eq!(seller.charges(), 2);
      // In the account store, by pool: 3% public, the rest search-pass.
      assert_eq!(stored(&db).await, (8, 260, 0));
      // In the ledger: both orders done, and no delivery kept.
      let orders = ledger.recent(10).await.unwrap();
      assert_eq!(orders.len(), 2);
      assert!(orders.iter().all(|order| order.stage == Stage::Imported));
      let kept: i64 = db
         .query_one(
            "SELECT count(*) FROM autobuy_orders WHERE delivery IS NOT NULL",
            &[],
         )
         .await
         .unwrap()
         .get(0);
      assert_eq!(kept, 0);
      let totals = ledger.totals(clock.load(Ordering::SeqCst)).await.unwrap();
      assert!((totals.day.spent_usd - 5.36).abs() < 1.0e-9);
      assert_eq!((totals.public_accounts, totals.pass_accounts), (8, 260));
      assert_eq!(
         ledger.verdicts().await.unwrap()[&orders[0].line].verdict,
         Verdict::Proven
      );
      // The store read the delivered lines as the accounts they are.
      let named: i64 = db
         .query_one(
            "SELECT count(*) FROM account_sessions
             WHERE body->>\'username\' LIKE \'user%\' AND length(body->>\'auth_token\') = 40
               AND length(body->>\'ct0\') = 160 AND body->>\'kind\' = \'cookie\'",
            &[],
         )
         .await
         .unwrap()
         .get(0);
      assert_eq!(named, 268);

      // A delivery kept in the ledger and imported again after a restart
      // adds nothing: every account is already there.
      db.execute(
         "UPDATE autobuy_orders SET stage = \'delivered\', public_imported = NULL, \
          public_duplicates = NULL, public_invalid = NULL, pass_imported = NULL, pass_duplicates \
          = NULL, pass_invalid = NULL, delivery = $1 WHERE id = 2",
         &[&(0..258)
            .map(|index| {
               let number = 200_000 + index;
               format!(
                  "user{number}:pass{number}:mail{number}@example.com:{number:040x}:{number:\
                   0160x}:JBSWY3DPEHPK3PXP"
               )
            })
            .collect::<Vec<_>>()
            .join("\n")],
      )
      .await
      .unwrap();
      clock.fetch_add(60, Ordering::SeqCst);
      let (handle, mut engine) = assemble();
      engine.tick().await;
      assert_eq!(stored(&db).await, (8, 260, 0));
      let again = ledger.recent(10).await.unwrap();
      let redone = again.iter().find(|order| order.id == 2).unwrap();
      assert_eq!(redone.stage, Stage::Imported);
      assert_eq!(redone.public.unwrap(), Imported {
         imported:   0,
         duplicates: 8,
         invalid:    0,
      });
      assert_eq!(redone.pass.unwrap(), Imported {
         imported:   0,
         duplicates: 250,
         invalid:    0,
      });
      assert_eq!(seller.charges(), 2);
      assert!(handle.panel().started);

      // The stored settings are what the next start reads.
      let off = Settings {
         enabled: false,
         ..handle.panel().settings
      };
      handle.save_settings(off.clone()).await.unwrap();
      let (restarted, mut engine) = assemble();
      assert!(
         restarted.panel().settings.enabled,
         "defaults until the ledger is read"
      );
      engine.tick().await;
      assert_eq!(restarted.panel().settings, off);
      assert_eq!(restarted.panel().state, "Off");
   }
}
