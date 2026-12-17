//! Buys X accounts when the search pools run low.
//!
//! The search budget ceiling is the number of verified
//! search accounts times X's documented budget for one. When it stays under
//! the operator's threshold, accounts are bought from the configured seller
//! until the pools hold enough for the target, and each delivery is split
//! between the public search pool and the search-pass pool.
//!
//! * `plan` decides whether to buy, what, and how much. It is pure.
//! * `seller` is the seller's HTTP API.
//! * `ledger` is the record of every order, in Postgres.
//! * `engine` is the one task that places orders and imports deliveries.
//! * `describe` puts the state into words for the dashboard.
//!
//! This module is the handle the rest of the site holds: the dashboard reads
//! a snapshot from it, and the admin routes change settings through it.

mod describe;
mod engine;
mod ledger;
mod login;
mod plan;
mod seller;
mod settings;
#[cfg(test)] pub(crate) mod tests;

use std::{
   sync::{
      Arc,
      Mutex,
      PoisonError,
      RwLock,
      atomic::{
         AtomicU64,
         Ordering,
      },
   },
   time::Duration,
};

use ring::rand::{
   SecureRandom as _,
   SystemRandom,
};
use serde::Serialize;
use tokio::{
   sync::{
      Notify,
      watch,
   },
   time::{
      sleep,
      timeout,
   },
};

pub use self::{
   describe::{
      money,
      price,
      span,
      whole,
   },
   ledger::{
      LoginJob,
      LoginStage,
      LoginTotals,
      Order,
      Stage,
      Totals,
      Trigger,
   },
   plan::{
      Limits,
      LineKey,
      Verdict,
      accounts_for,
   },
   settings::{
      Destination,
      Settings,
      SettingsInput,
      X_PLATFORMS,
   },
};
use self::{
   engine::{
      Engine,
      LivePools,
      Pools,
      Timing,
   },
   ledger::{
      Ledger,
      NewLoginJob,
      PgLedger,
   },
   login::LoginClient,
   seller::{
      HttpSeller,
      Seller,
   },
};
use crate::{
   accounts::AccountStore,
   api::{
      ApiClient,
      auth::{
         SearchCapacity,
         ViewCleanCapacity,
      },
   },
   config::AutobuyConfig,
};

/// The wait after start-up before the first look, so the pool has loaded and
/// the site is answering.
const START_DELAY: Duration = Duration::from_secs(20);
/// The most accounts one press of Buy may ask for.
pub const MANUAL_MAX: u32 = 5000;
/// The most account lines one X Login job may carry, until the seller's own
/// ceiling is read from `/x-login/meta`.
pub const LOGIN_MAX_LINES: u32 = login::DEFAULT_MAX_LINES;
/// How often the look runs while X Login jobs are in flight, so their
/// progress shows without waiting for the whole check interval.
const LOGIN_POLL: Duration = Duration::from_secs(6);

/// How the dashboard colours a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
   Ok,
   Warn,
   Bad,
   Idle,
}

impl Tone {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Ok => "ok",
         Self::Warn => "warn",
         Self::Bad => "bad",
         Self::Idle => "idle",
      }
   }
}

/// What the seller last said, for the dashboard.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct SellerPanel {
   pub username:     String,
   /// The key's id with its middle hidden. Never the key.
   pub key_id:       String,
   pub balance_usd:  Option<f64>,
   /// X accounts in stock, whatever their price or format.
   pub x_in_stock:   Option<u64>,
   /// The cheapest X account in stock.
   pub cheapest_usd: Option<f64>,
   /// Stock lines that are not X accounts, which are never bought.
   pub other_lines:  usize,
   pub limits:       Option<Limits>,
   pub fetched_at:   Option<i64>,
   /// The last call failed, with this. The figures above are from before.
   pub error:        Option<String>,
}

/// One X product: a line in stock, or one that is blocked and sold out.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ProductPanel {
   pub line:       LineKey,
   pub unit_price: Option<f64>,
   pub available:  u32,
   pub verdict:    Option<Verdict>,
   pub note:       String,
   /// `buyable`, `untested`, `blocked`, `platform off`, `filtered out` or
   /// `over price cap`.
   pub standing:   String,
}

/// The X Login section of the dashboard: the service's price, what it has
/// signed in, and the recent jobs.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct LoginPanel {
   /// The service's price and limits were read.
   pub available:          bool,
   /// The service is switched on at the seller.
   pub enabled:            bool,
   pub price_per_1000_usd: Option<f64>,
   pub unit_price_usd:     Option<f64>,
   pub max_job_lines:      Option<u32>,
   /// The last price read failed, with this.
   pub meta_error:         Option<String>,
   /// The job table could not be read, with this.
   pub error:              Option<String>,
   pub totals:             LoginTotals,
   pub jobs:               Vec<LoginJob>,
   /// Jobs still being created, run, or imported.
   pub active:             u32,
}

/// Everything the dashboard shows, as of the last look.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Panel {
   /// A seller is configured. Without one nothing below is filled in.
   pub configured:   bool,
   /// The first look has been taken, so the figures are real.
   pub started:      bool,
   pub settings:     Settings,
   pub tone:         Tone,
   /// A word or two for the badge.
   pub state:        String,
   /// What was seen and what happens next.
   pub headline:     String,
   /// When the last round of orders ended, and what it did.
   pub last_round:    Option<(i64, String)>,
   pub capacity:      SearchCapacity,
   pub view_capacity: ViewCleanCapacity,
   /// Accounts the pools are short of the target.
   pub shortfall:     u32,
   /// Since when the ceiling has been under the threshold.
   pub below_since:  Option<i64>,
   pub checked_at:   Option<i64>,
   pub seller:       SellerPanel,
   pub totals:       Totals,
   pub orders:       Vec<Order>,
   pub products:     Vec<ProductPanel>,
   pub ledger_error: Option<String>,
   /// The X Login tool: price, totals, and recent jobs.
   pub login:        LoginPanel,
}

impl Panel {
   fn blank(configured: bool) -> Self {
      Self {
         configured,
         started: false,
         settings: Settings::default(),
         tone: Tone::Idle,
         state: if configured {
            "Starting".to_owned()
         } else {
            "Not configured".to_owned()
         },
         headline: if configured {
            "The first look at the pools, the wallet and the stock has not been taken yet."
               .to_owned()
         } else {
            "No account seller is configured. Set baseUrl and apiKey under [autobuy] in the \
             configuration file and restart."
               .to_owned()
         },
         last_round: None,
         capacity: SearchCapacity::default(),
         view_capacity: ViewCleanCapacity::default(),
         shortfall: 0,
         below_since: None,
         checked_at: None,
         seller: SellerPanel::default(),
         totals: Totals::default(),
         orders: Vec::new(),
         products: Vec::new(),
         ledger_error: None,
         login: LoginPanel::default(),
      }
   }

   /// The search budget ceiling as of the last look, in calls a minute.
   #[must_use]
   pub fn per_minute(&self) -> f64 {
      self.capacity.calls_per_minute()
   }

   /// An order that waits on an operator, if there is one.
   #[must_use]
   pub fn review(&self) -> Option<&Order> {
      self
         .orders
         .iter()
         .find(|order| order.stage == Stage::Review)
   }
}

/// What the engine and the handle share.
struct Shared {
   settings:   RwLock<Settings>,
   panel:      RwLock<Panel>,
   /// Accounts an operator asked to buy, with optional destination override,
   /// taken by the next look.
   manual:     Mutex<Option<(u32, Option<Destination>)>>,
   wake:       Notify,
   /// Looks begun, and the number of the last one finished.
   begun:      AtomicU64,
   finished:   watch::Sender<u64>,
   /// X Login jobs are in flight, so the look runs more often until they are
   /// done.
   login_busy: std::sync::atomic::AtomicBool,
}

impl Shared {
   fn new(configured: bool) -> Self {
      Self {
         settings:   RwLock::new(Settings::default()),
         panel:      RwLock::new(Panel::blank(configured)),
         manual:     Mutex::new(None),
         wake:       Notify::new(),
         begun:      AtomicU64::new(0),
         finished:   watch::Sender::new(0),
         login_busy: std::sync::atomic::AtomicBool::new(false),
      }
   }

   fn set_login_busy(&self, busy: bool) {
      self.login_busy.store(busy, Ordering::Relaxed);
   }

   fn login_busy(&self) -> bool {
      self.login_busy.load(Ordering::Relaxed)
   }

   fn settings(&self) -> Settings {
      self
         .settings
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .clone()
   }

   fn set_settings(&self, settings: Settings) {
      *self
         .settings
         .write()
         .unwrap_or_else(PoisonError::into_inner) = settings;
   }

   fn panel(&self) -> Panel {
      self
         .panel
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .clone()
   }

   fn set_panel(&self, panel: Panel) {
      *self.panel.write().unwrap_or_else(PoisonError::into_inner) = panel;
   }

   /// Say on the dashboard that an order is being placed right now.
   fn set_busy(&self, headline: String) {
      let mut panel = self.panel.write().unwrap_or_else(PoisonError::into_inner);
      panel.tone = Tone::Warn;
      "Buying".clone_into(&mut panel.state);
      panel.headline = headline;
   }

   fn take_manual(&self) -> Option<(u32, Option<Destination>)> {
      self
         .manual
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .take()
   }

   /// Run one look, numbered so a caller can wait for one that began after
   /// it asked.
   async fn look(&self, engine: &mut Engine) {
      let number = self.begun.fetch_add(1, Ordering::SeqCst) + 1;
      engine.tick().await;
      self.finished.send_replace(number);
   }
}

/// The buyer, as the rest of the site holds it.
#[derive(Clone)]
pub struct AutoBuy {
   shared: Arc<Shared>,
   /// `None` without a configured seller: nothing runs, nothing is stored.
   ledger: Option<Arc<dyn Ledger>>,
}

fn unix_now() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

impl AutoBuy {
   /// Start the buyer if a seller is configured. Without one this is a
   /// handle that says so and does nothing.
   pub fn start(config: &AutobuyConfig, api: ApiClient, accounts: AccountStore) -> Self {
      let seller = config
         .configured()
         .then(|| HttpSeller::new(&config.base_url, &config.api_key))
         .flatten();
      let Some(seller) = seller else {
         return Self {
            shared: Arc::new(Shared::new(false)),
            ledger: None,
         };
      };
      // One client, held as the order seller and as the X Login service: both
      // speak to the same address under the same key.
      let seller = Arc::new(seller);
      let (handle, engine) = Self::assemble(
         Arc::clone(&seller) as Arc<dyn Seller>,
         seller as Arc<dyn LoginClient>,
         Arc::new(PgLedger::new()),
         Arc::new(LivePools { api, accounts }),
         Timing::default(),
         Arc::new(unix_now),
      );
      tokio::spawn(run(Arc::clone(&handle.shared), engine));
      tracing::info!(seller = %config.base_url, "account auto-buy started");
      handle
   }

   /// The handle and the engine it drives, not yet running.
   fn assemble(
      seller: Arc<dyn Seller>,
      login: Arc<dyn LoginClient>,
      ledger: Arc<dyn Ledger>,
      pools: Arc<dyn Pools>,
      timing: Timing,
      clock: Arc<dyn Fn() -> i64 + Send + Sync>,
   ) -> (Self, Engine) {
      let shared = Arc::new(Shared::new(true));
      let engine = Engine::new(
         seller,
         login,
         Arc::clone(&ledger),
         pools,
         Arc::clone(&shared),
         timing,
         clock,
      );
      (
         Self {
            shared,
            ledger: Some(ledger),
         },
         engine,
      )
   }

   /// What the dashboard shows.
   #[must_use]
   pub fn panel(&self) -> Panel {
      let mut panel = self.shared.panel();
      // The settings on the page are the ones in force now, not the ones the
      // last look happened to read.
      panel.settings = self.shared.settings();
      panel
   }

   fn ledger(&self) -> Result<&Arc<dyn Ledger>, String> {
      self
         .ledger
         .as_ref()
         .ok_or_else(|| "No account seller is configured.".to_owned())
   }

   /// Store new settings and put them in force. They stay as they were if
   /// they cannot be stored: settings that would be gone after a restart are
   /// not ones to act on now.
   ///
   /// The next look follows them. [`Self::check_now`] takes it at once.
   pub async fn save_settings(&self, settings: Settings) -> Result<(), String> {
      let ledger = self.ledger()?;
      // What `SettingsInput::validate` made is left as it is by this.
      let settings = settings.repaired();
      ledger
         .save_settings(&settings, unix_now())
         .await
         .map_err(|err| format!("The settings could not be stored ({err})."))?;
      self.shared.set_settings(settings.clone());
      tracing::info!(
         enabled = settings.enabled,
         threshold = settings.threshold_per_minute,
         target = settings.target_per_minute,
         daily_budget_usd = settings.daily_budget_usd,
         max_unit_price_usd = settings.max_unit_price_usd,
         public_share_percent = settings.public_share_percent,
         coupon_code = %settings.coupon_code,
         "account auto-buy settings changed"
      );
      Ok(())
   }

   /// Take a look now, and wait up to `patience` for it. `false` when it
   /// had not finished by then, or when nothing is running.
   pub async fn check_now(&self, patience: Duration) -> bool {
      if self.ledger.is_none() {
         return false;
      }
      // The next look to begin is the first that sees what was just asked.
      let wanted = self.shared.begun.load(Ordering::SeqCst) + 1;
      let mut finished = self.shared.finished.subscribe();
      self.shared.wake.notify_one();
      timeout(patience, finished.wait_for(|&number| number >= wanted))
         .await
         .is_ok_and(|seen| seen.is_ok())
   }

   /// Ask for `quantity` accounts to be bought now into the currently configured
   /// destination pools.
   pub async fn buy_now(&self, quantity: u32, patience: Duration) -> Result<bool, String> {
      self.buy_now_for(quantity, None, patience).await
   }

   /// Ask for `quantity` accounts to be bought now into `destination` (or the
   /// configured destination when `None`), whatever the ceiling, within the
   /// price cap, daily budget, and wallet reserve.
   pub async fn buy_now_for(
      &self,
      quantity: u32,
      destination: Option<Destination>,
      patience: Duration,
   ) -> Result<bool, String> {
      self.ledger()?;
      if quantity == 0 || quantity > MANUAL_MAX {
         return Err(format!("Ask for between 1 and {MANUAL_MAX} accounts."));
      }
      *self
         .shared
         .manual
         .lock()
         .unwrap_or_else(PoisonError::into_inner) = Some((quantity, destination));
      tracing::info!(
         quantity,
         destination = destination.map(Destination::as_str).unwrap_or("default"),
         "manual account purchase requested"
      );
      Ok(self.check_now(patience).await)
   }

   /// Let a blocked product be tried again, with a trial order.
   pub async fn allow_product(&self, line: &LineKey) -> Result<bool, String> {
      let cleared = self
         .ledger()?
         .clear_verdict(line)
         .await
         .map_err(|err| format!("The product could not be allowed ({err})."))?;
      if cleared {
         tracing::info!(
            platform = %line.platform,
            format = %line.format_label,
            "account auto-buy product allowed again"
         );
      }
      Ok(cleared)
   }

   /// Close an order that waits on an operator, so buying can go on.
   pub async fn dismiss(&self, order: i64) -> Result<bool, String> {
      let dismissed = self
         .ledger()?
         .dismiss(order, unix_now())
         .await
         .map_err(|err| format!("The order could not be dismissed ({err})."))?;
      if dismissed {
         tracing::info!(order, "account auto-buy order dismissed by an operator");
      }
      Ok(dismissed)
   }

   /// Submit account lines to the seller's X Login tool, which signs them in
   /// and returns `auth_token` and `ct0`. The job is written down first, then
   /// the next look creates it with the seller and carries it to the pools.
   /// Returns a line for the operator about what was queued.
   pub async fn submit_logins(&self, text: &str, patience: Duration) -> Result<String, String> {
      self.submit_logins_for(text, None, patience).await
   }

   pub async fn submit_logins_for(
      &self,
      text: &str,
      destination: Option<Destination>,
      patience: Duration,
   ) -> Result<String, String> {
      let ledger = self.ledger()?;
      let lines = login::clean_lines(text);
      if lines.is_empty() {
         return Err(
            "Paste one username:password:2fa_secret per line. None of what was pasted looked like \
             an account."
               .to_owned(),
         );
      }
      let ceiling = self
         .shared
         .panel()
         .login
         .max_job_lines
         .unwrap_or(LOGIN_MAX_LINES);
      if lines.len() > ceiling as usize {
         return Err(format!(
            "That is {} lines; a job takes at most {ceiling}. Split it into smaller batches.",
            lines.len()
         ));
      }
      let count = u32::try_from(lines.len()).unwrap_or(u32::MAX);
      let settings = self.shared.settings();
      let dest = destination.unwrap_or(settings.destination);
      let new = NewLoginJob {
         now:                  unix_now(),
         idempotency_key:      new_key("tpl"),
         lines:                lines.join("\n"),
         line_count:           count,
         public_share_percent: settings.public_share_percent,
         destination:          dest,
      };
      let job = ledger
         .open_login_job(new)
         .await
         .map_err(|err| format!("The job could not be written down ({err})."))?;
      tracing::info!(
         job = job.id,
         lines = count,
         "x-login job queued by an operator"
      );
      // Let the next look create it, so the operator sees it start.
      self.check_now(patience).await;
      Ok(format!(
         "Signing in {count} account{}. The job appears below and updates as it runs.",
         if count == 1 { "" } else { "s" }
      ))
   }

   /// Ask the X Login tool to stop a job. `true` when it was still going. The
   /// next look tells the seller and closes it out.
   pub async fn cancel_login(&self, id: i64) -> Result<bool, String> {
      let requested = self
         .ledger()?
         .request_login_cancel(id, unix_now())
         .await
         .map_err(|err| format!("The job could not be cancelled ({err})."))?;
      if requested {
         tracing::info!(
            job = id,
            "x-login job cancellation requested by an operator"
         );
      }
      Ok(requested)
   }
}

/// A fresh idempotency key, `prefix-<32 hex>`. Empty bytes on the rare chance
/// the system source fails, which the caller still stores and retries under.
fn new_key(prefix: &str) -> String {
   let mut bytes = [0_u8; 16];
   let _ = SystemRandom::new().fill(&mut bytes);
   format!("{prefix}-{}", data_encoding::HEXLOWER.encode(&bytes))
}

/// Look, wait, look again, for as long as the process runs.
async fn run(shared: Arc<Shared>, mut engine: Engine) {
   tokio::select! {
      () = sleep(START_DELAY) => {},
      () = shared.wake.notified() => {},
   }
   loop {
      shared.look(&mut engine).await;
      let interval = Duration::from_secs(u64::from(shared.settings().check_seconds.max(15)));
      // While X Login jobs are running, look often enough to show their
      // progress, without changing the order cadence.
      let wait = if shared.login_busy() {
         interval.min(LOGIN_POLL)
      } else {
         interval
      };
      tokio::select! {
         () = sleep(wait) => {},
         () = shared.wake.notified() => {},
      }
   }
}
