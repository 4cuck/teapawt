//! The buyer itself: one task that looks at the pools, the wallet and the
//! stock, and carries each order from the request to the pools.
//!
//! Everything that spends money happens here and nowhere else, one order at
//! a time. The rules that keep it from spending twice:
//!
//! * An order is in the ledger, with its idempotency key, before the seller
//!   hears of it. A request with no clear answer is repeated under that key.
//! * While any order is unfinished, or waits on an operator, no other is
//!   placed.
//! * An order is only ever moved forward. Each step is safe to repeat: the
//!   seller answers a repeated request with the first result, a delivery is
//!   kept until it is imported, and an account already imported is skipped.

use std::{
   collections::HashMap,
   sync::Arc,
   time::Duration,
};

use futures_core::future::BoxFuture;
use ring::rand::{
   SecureRandom as _,
   SystemRandom,
};
use tokio::time::sleep;

use super::{
   LoginPanel,
   Panel,
   ProductPanel,
   SellerPanel,
   Shared,
   Tone,
   describe,
   ledger::{
      Imported,
      Ledger,
      LoginJob,
      LoginStage,
      NewOrder,
      Order,
      ProductVerdict,
      Stage,
      Totals,
      Trigger,
   },
   login::{
      Format,
      JobInfo,
      LoginClient,
      LoginMeta,
      clean_lines,
   },
   plan::{
      self,
      Decision,
      LineKey,
      Market,
      OrderPlan,
      Reading,
      Verdict,
   },
   seller::{
      Meta,
      Seller,
      SellerError,
      order_body,
      order_coupon,
   },
   settings::{
      Destination,
      Settings,
      X_PLATFORMS,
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
   types::AccountPool,
};

/// How long an order request with no clear answer is repeated. The seller
/// keeps a key for a day; long before that, an operator should look instead.
const PLACE_WINDOW: i64 = 30 * 60;
/// How long a paid order may wait on the seller's delivery.
const DELIVERY_WINDOW: i64 = 24 * 60 * 60;
/// The seller's limits are read again this often.
const META_EVERY: i64 = 60 * 60;
/// Orders one round may place: a trial, the rest of that line, and a few
/// more lines if the first ran dry.
const ORDERS_PER_ROUND: usize = 6;
/// Orders shown on the dashboard.
const SHOWN_ORDERS: u32 = 25;
/// X Login jobs shown on the dashboard.
const SHOWN_LOGIN_JOBS: u32 = 15;

/// The account pools, as the engine uses them. A trait so the order pipeline
/// can be run without a live pool.
pub trait Pools: Send + Sync + 'static {
   fn capacity(&self) -> SearchCapacity;
   fn view_capacity(&self) -> ViewCleanCapacity {
      ViewCleanCapacity::default()
   }
   /// Imported accounts that have not joined the live pool yet.
   fn lagging(&self) -> BoxFuture<'_, Result<u64, String>>;
   fn import<'a>(
      &'a self,
      text: &'a str,
      pool: AccountPool,
   ) -> BoxFuture<'a, Result<Imported, String>>;
   fn import_with_source<'a>(
      &'a self,
      text: &'a str,
      pool: AccountPool,
      _source: &'a str,
   ) -> BoxFuture<'a, Result<Imported, String>> {
      self.import(text, pool)
   }
   /// Tell the pool that accounts were imported.
   fn wake(&self);
}

/// The running site's pools.
pub struct LivePools {
   pub api:      ApiClient,
   pub accounts: AccountStore,
}

impl Pools for LivePools {
   fn capacity(&self) -> SearchCapacity {
      self.api.sessions.search_capacity()
   }

   fn view_capacity(&self) -> ViewCleanCapacity {
      self.api.sessions.view_clean_capacity()
   }

   fn lagging(&self) -> BoxFuture<'_, Result<u64, String>> {
      Box::pin(async move {
         let stored = self
            .accounts
            .stats()
            .await
            .map_err(|err| err.to_string())?
            .total;
         let live = i64::try_from(self.api.sessions.len()).unwrap_or(i64::MAX);
         Ok(u64::try_from(stored.saturating_sub(live)).unwrap_or(0))
      })
   }

   fn import<'a>(
      &'a self,
      text: &'a str,
      pool: AccountPool,
   ) -> BoxFuture<'a, Result<Imported, String>> {
      self.import_with_source(text, pool, "autobuy")
   }

   fn import_with_source<'a>(
      &'a self,
      text: &'a str,
      pool: AccountPool,
      source: &'a str,
   ) -> BoxFuture<'a, Result<Imported, String>> {
      Box::pin(async move {
         let summary = self
            .accounts
            .import_text_with_source(text, pool, source)
            .await
            .map_err(|err| err.to_string())?;
         let count = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
         Ok(Imported {
            imported:   count(summary.imported),
            duplicates: count(summary.duplicates),
            invalid:    count(summary.invalid),
         })
      })
   }

   fn wake(&self) {
      self.api.wake_account_reconcile();
   }
}

/// The waits inside one order. Tests set them to nothing.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
   /// Times an order request is sent before the tick gives up on it.
   pub place_attempts: u32,
   /// The wait before each repeat.
   pub place_wait:     Duration,
   /// Times a paid order is asked about before the tick leaves it.
   pub poll_attempts:  u32,
   pub poll_wait:      Duration,
}

impl Default for Timing {
   fn default() -> Self {
      Self {
         place_attempts: 3,
         place_wait:     Duration::from_secs(3),
         poll_attempts:  10,
         poll_wait:      Duration::from_secs(3),
      }
   }
}

/// Where one step left an order.
#[derive(Debug, PartialEq, Eq)]
enum Step {
   /// It moved on a stage, and the next can be tried.
   Next,
   /// Nothing more can be done for it now.
   Wait,
   /// It is over without accounts. `stock_race` when the stock changed
   /// under it, which is worth another look at the stock; `coupon_failed`
   /// when the seller refused the attached coupon code, so the same order can
   /// be placed again without one.
   Over {
      stock_race:    bool,
      coupon_failed: bool,
   },
   /// Its accounts are in the pools.
   Done,
}

/// What one round of orders did.
#[derive(Debug, Default)]
struct Round {
   orders:          u32,
   accounts:        u64,
   public:          u64,
   pass:            u64,
   spent_usd:       f64,
   /// Why it stopped short of what it wanted, if it did.
   stopped:         Option<String>,
   /// The order it left unfinished, which now holds everything else up.
   unfinished:      Option<Order>,
   /// A configured coupon that the seller refused in this round, causing a
   /// fallback without it.
   coupon_fallback: Option<String>,
}

pub struct Engine {
   seller:          Arc<dyn Seller>,
   login:           Arc<dyn LoginClient>,
   ledger:          Arc<dyn Ledger>,
   pools:           Arc<dyn Pools>,
   shared:          Arc<Shared>,
   timing:          Timing,
   clock:           Arc<dyn Fn() -> i64 + Send + Sync>,
   /// The stored settings have been read. Until then the defaults in memory
   /// are not acted on: a stored "off" must never be mistaken for a missing
   /// row because the database was slow to answer.
   settings_loaded: bool,
   below_since:     Option<i64>,
   meta:            Option<Meta>,
   meta_at:         i64,
   /// The seller's last answer, kept for the dashboard after a later call
   /// fails.
   market:          Option<Market>,
   market_at:       Option<i64>,
   /// The last call failed, so `market` is old and is not acted on.
   seller_error:    Option<String>,
   /// What the last round of orders did, for the dashboard.
   last_round:      Option<(i64, String)>,
   /// The state last written to the log, so each change is logged once.
   logged:          String,
   /// The X Login service's price and limits, read like the seller's meta.
   login_meta:      Option<LoginMeta>,
   login_meta_at:   i64,
   /// The last `/x-login/meta` call failed, with this.
   login_error:     Option<String>,
   /// The X Login section of the dashboard, as of the last look.
   login_panel:     LoginPanel,
}

impl Engine {
   pub(super) fn new(
      seller: Arc<dyn Seller>,
      login: Arc<dyn LoginClient>,
      ledger: Arc<dyn Ledger>,
      pools: Arc<dyn Pools>,
      shared: Arc<Shared>,
      timing: Timing,
      clock: Arc<dyn Fn() -> i64 + Send + Sync>,
   ) -> Self {
      Self {
         seller,
         login,
         ledger,
         pools,
         shared,
         timing,
         clock,
         settings_loaded: false,
         below_since: None,
         meta: None,
         meta_at: 0,
         market: None,
         market_at: None,
         seller_error: None,
         last_round: None,
         logged: String::new(),
         login_meta: None,
         login_meta_at: 0,
         login_error: None,
         login_panel: LoginPanel::default(),
      }
   }

   fn now(&self) -> i64 {
      (self.clock)()
   }

   /// One look at everything, and whatever follows from it.
   pub async fn tick(&mut self) {
      let now = self.now();
      if !self.settings_loaded {
         match self.ledger.load_settings().await {
            Ok(stored) => {
               if let Some(settings) = stored {
                  self.shared.set_settings(settings);
               }
               self.settings_loaded = true;
            },
            Err(err) => {
               self.publish_ledger_down(now, &err);
               return;
            },
         }
      }
      let settings = self.shared.settings();

      // Orders already on their way come first. Nothing else is bought
      // while one of them is unfinished or waits on an operator.
      let mut unfinished = match self.ledger.unfinished().await {
         Ok(orders) => orders,
         Err(err) => {
            self.publish_ledger_down(now, &err);
            return;
         },
      };
      let mut blocker: Option<Order> = None;
      for order in &mut unfinished {
         if order.stage == Stage::Placing && order.trigger == Trigger::Auto && !settings.enabled {
            // Switched off since this was written down. A paid order is
            // still followed to its accounts, but a request that may never
            // have reached the seller is not sent again: that could buy.
            order.note = "Auto-buy was switched off before the seller answered this request, so \
                          it is not repeated. Switch it back on to have it retried."
               .to_owned();
            if self.now() - order.created_at > PLACE_WINDOW {
               self.place(order).await;
            } else {
               self.save(order).await;
            }
         } else if order.stage.in_flight() {
            self.advance(order).await;
         }
         if (order.stage.in_flight() || order.stage == Stage::Review) && blocker.is_none() {
            blocker = Some(order.clone());
         }
      }

      // Read after those orders: one of them may just have been imported,
      // and what it added must be counted before anything more is bought.
      let capacity = self.pools.capacity();
      let view_capacity = self.pools.view_capacity();
      if plan::below_threshold(&settings, capacity, view_capacity) {
         self.below_since.get_or_insert(now);
      } else {
         self.below_since = None;
      }

      self.refresh_market(now).await;
      let manual = self.shared.take_manual();

      let (totals, verdicts) = match self.books(now).await {
         Ok(books) => books,
         Err(err) => {
            self.publish_ledger_down(now, &err);
            return;
         },
      };
      let lagging = self.pools.lagging().await;

      let (tone, state, headline) = if let Some(order) = &blocker {
         if manual.is_some() {
            self.last_round = Some((
               now,
               format!(
                  "Nothing was bought: order #{} has to be finished or dismissed first.",
                  order.id
               ),
            ));
         }
         describe::blocker(order)
      } else if let Some((quantity, override_dest)) = manual {
         let destination = override_dest.unwrap_or(settings.destination);
         let round = self.round(quantity, Trigger::Manual, destination).await;
         self.after_round(&round, quantity, Trigger::Manual, destination)
      } else {
         let reading = Reading {
            now,
            settings: &settings,
            capacity,
            view_capacity,
            below_since: self.below_since,
            last_order_at: totals.last_order_at,
            cooldown_seconds: plan::cooldown_seconds(&settings, totals.failed_streak),
            spent_day_usd: totals.committed_day_usd,
            pool_synced: matches!(lagging, Ok(0)),
            market: self.market.as_ref().filter(|_| self.seller_error.is_none()),
            verdicts: &verdicts,
         };
         match plan::decide(&reading) {
            Decision::Buy { want, .. } if settings.enabled => {
               tracing::info!(
                  destination = settings.destination.as_str(),
                  ceiling = capacity.calls_per_minute(),
                  view_clean = view_capacity.total(),
                  threshold = settings.threshold_per_minute,
                  view_threshold = settings.view_threshold_accounts,
                  owned = capacity.owned(),
                  want,
                  "pool capacity under threshold; buying accounts"
               );
               let round = self
                  .round(want, Trigger::Auto, settings.destination)
                  .await;
               self.after_round(&round, want, Trigger::Auto, settings.destination)
            },
            decision => {
               describe::decision(
                  &decision,
                  &settings,
                  capacity,
                  view_capacity,
                  lagging.as_ref().ok().copied(),
                  self.seller_error.as_deref(),
               )
            },
         }
      };

      // The X Login tool runs on its own, driven by an operator, not by the
      // threshold. Its jobs are carried forward after the order work, and
      // what it imports is counted by the next look like any other import.
      self.login_tick(now).await;

      self.publish(now, tone, state, headline).await;
   }

   /// The totals and the product verdicts, read fresh.
   async fn books(&self, now: i64) -> Result<(Totals, HashMap<LineKey, Verdict>), String> {
      let totals = self.ledger.totals(now).await?;
      let verdicts = self
         .ledger
         .verdicts()
         .await?
         .into_iter()
         .map(|(line, product)| (line, product.verdict))
         .collect();
      Ok((totals, verdicts))
   }

   /// Ask the seller for the wallet and the stock. A failed call leaves the
   /// last answer on the dashboard and takes it away from the planner.
   async fn refresh_market(&mut self, now: i64) {
      let seller = Arc::clone(&self.seller);
      if self.meta.is_none() || now - self.meta_at >= META_EVERY {
         match seller.meta().await {
            Ok(meta) => {
               self.meta = Some(meta);
               self.meta_at = now;
            },
            Err(err) => {
               if self.meta.is_none() {
                  self.seller_error = Some(err.summary());
                  return;
               }
               // The limits read earlier still stand.
            },
         }
      }
      let Some(limits) = self.meta.as_ref().map(|meta| meta.limits) else {
         return;
      };
      let balance = seller.balance().await;
      let stock = seller.stock().await;
      match (balance, stock) {
         (Ok(balance_usd), Ok(stock)) => {
            self.market = Some(Market {
               balance_usd,
               stock,
               limits,
            });
            self.market_at = Some(now);
            self.seller_error = None;
         },
         (Err(err), _) | (_, Err(err)) => {
            self.seller_error = Some(err.summary());
         },
      }
   }

   /// Place orders until `want` new accounts are in the pools, or nothing
   /// more can be bought.
   async fn round(&mut self, want: u32, trigger: Trigger, destination: Destination) -> Round {
      let mut round = Round::default();
      let mut remaining = want;
      let mut stock_races = 0;
      let mut skip_coupon = false;
      for _ in 0..ORDERS_PER_ROUND {
         if remaining == 0 {
            break;
         }
         // Read again for every order: the switch may have been turned off,
         // or a cap lowered, while the last one was on its way.
         let settings = self.shared.settings();
         if trigger == Trigger::Auto && !settings.enabled {
            round.stopped = Some("auto-buy was switched off".to_owned());
            break;
         }
         let now = self.now();
         let (totals, verdicts) = match self.books(now).await {
            Ok(books) => books,
            Err(err) => {
               round.stopped = Some(format!("the ledger did not answer ({err})"));
               break;
            },
         };
         let Some(market) = self.market.as_ref().filter(|_| self.seller_error.is_none()) else {
            round.stopped = Some("the seller did not answer".to_owned());
            break;
         };
         let order = match plan::next_order(
            remaining,
            &settings,
            market,
            &verdicts,
            totals.committed_day_usd,
         ) {
            Ok(order) => order,
            Err(hold) => {
               round.stopped = Some(describe::shortage(&hold, &settings));
               break;
            },
         };
         let coupon = (!skip_coupon && !settings.coupon_code.is_empty())
            .then_some(settings.coupon_code.as_str());
         let Some(mut placed) = self.open(&order, trigger, destination, coupon).await else {
            round.stopped = Some("the order could not be written to the ledger".to_owned());
            break;
         };
         self.shared.set_busy(format!(
            "Buying {} accounts ({} / {}) for about ${:.2}{}…",
            order.quantity,
            order.line.key.platform,
            order.line.key.format_label,
            order.cost_usd,
            coupon.map_or_else(String::new, |code| format!(" with coupon {code}"))
         ));
         let mut step = self.advance(&mut placed).await;
         if let Step::Over {
            coupon_failed: true,
            ..
         } = step
         {
            // The seller refused the coupon and charged nothing. Skip the
            // coupon for the rest of this round and retry this order once
            // without it, under a fresh idempotency key.
            skip_coupon = true;
            if round.coupon_fallback.is_none() {
               round.coupon_fallback = coupon.map(str::to_owned);
            }
            if trigger == Trigger::Auto && !self.shared.settings().enabled {
               round.stopped = Some("auto-buy was switched off".to_owned());
               break;
            }
            let code = coupon.unwrap_or("");
            tracing::warn!(
               order = placed.id,
               coupon = code,
               reason = %placed.note,
               "auto-buy coupon refused; retrying order without coupon"
            );
            placed.note = if placed.note.is_empty() {
               "Retried without coupon.".to_owned()
            } else {
               format!("{} Retried without coupon.", placed.note)
            };
            self.save(&mut placed).await;
            let Some(mut retry) = self.open(&order, trigger, destination, None).await else {
               round.stopped = Some("the order could not be written to the ledger".to_owned());
               break;
            };
            self.shared.set_busy(format!(
               "Coupon rejected; buying {} accounts ({} / {}) for about ${:.2} without coupon…",
               order.quantity, order.line.key.platform, order.line.key.format_label, order.cost_usd
            ));
            step = self.advance(&mut retry).await;
            placed = retry;
         }
         // Whatever became of it, the wallet is what the seller last said.
         if let Some(balance_usd) = placed.balance_after_usd
            && let Some(market) = self.market.as_mut()
         {
            market.balance_usd = balance_usd;
         }
         match step {
            Step::Done => {
               let fresh = placed.new_accounts();
               round.orders += 1;
               round.accounts += fresh;
               round.public += u64::from(placed.public.map_or(0, |part| part.imported));
               round.pass += u64::from(placed.pass.map_or(0, |part| part.imported));
               round.spent_usd += placed.total_usd;
               remaining = remaining.saturating_sub(u32::try_from(fresh).unwrap_or(u32::MAX));
               let lines = u64::from(placed.delivered_lines.unwrap_or(0));
               if fresh * 2 < lines {
                  // Paying again for accounts the pool mostly has, or for
                  // lines that are not accounts, helps nobody.
                  round.stopped = Some(format!(
                     "order #{} added only {fresh} new accounts from {lines} lines",
                     placed.id
                  ));
                  break;
               }
            },
            Step::Over {
               stock_race: true, ..
            } if stock_races == 0 => {
               stock_races += 1;
            },
            Step::Over { .. } => {
               round.stopped = Some(format!("order #{} was refused: {}", placed.id, placed.note));
               break;
            },
            Step::Wait | Step::Next => {
               if placed.charged() {
                  round.orders += 1;
                  round.spent_usd += placed.total_usd;
               }
               round.stopped = Some(format!("order #{} is not finished yet", placed.id));
               round.unfinished = Some(placed);
               break;
            },
         }
         // The stock has changed under the order: read it before the next.
         match self.seller.stock().await {
            Ok(stock) => {
               if let Some(market) = self.market.as_mut() {
                  market.stock = stock;
               }
            },
            Err(err) => {
               self.seller_error = Some(err.summary());
               if remaining > 0 {
                  round.stopped = Some("the seller did not answer".to_owned());
               }
               break;
            },
         }
      }
      round
   }

   /// What a finished round means for the dashboard and the log.
   fn after_round(
      &mut self,
      round: &Round,
      want: u32,
      trigger: Trigger,
      destination: Destination,
   ) -> (Tone, String, String) {
      let now = self.now();
      let by = match trigger {
         Trigger::Auto => "Auto-buy",
         Trigger::Manual => "Manual buy",
      };
      let mut summary = if round.accounts > 0 || round.orders > 0 {
         format!(
            "{by}: {} new accounts for ${:.2} in {} order{} ({} {}, {} {}).",
            round.accounts,
            round.spent_usd,
            round.orders,
            if round.orders == 1 { "" } else { "s" },
            round.public,
            destination.public_label(),
            round.pass,
            destination.pass_label(),
         )
      } else {
         format!("{by}: nothing was bought.")
      };
      let short = u64::from(want) > round.accounts;
      if let Some(stopped) = round.stopped.as_deref().filter(|_| short) {
         summary.push_str(&format!(" Stopped short of {want}: {stopped}."));
      }
      if let Some(code) = round.coupon_fallback.as_deref()
         && round.accounts > 0
      {
         summary.push_str(&format!(" Coupon {code} was refused; bought without it."));
      }
      tracing::info!(
         trigger = trigger.as_str(),
         wanted = want,
         orders = round.orders,
         accounts = round.accounts,
         public = round.public,
         search_pass = round.pass,
         spent_usd = round.spent_usd,
         stopped = round.stopped.as_deref().unwrap_or(""),
         "account auto-buy round finished"
      );
      self.last_round = Some((now, summary.clone()));
      if let Some(order) = &round.unfinished {
         // What holds the next order up matters more than what this one did.
         return describe::blocker(order);
      }
      if round.accounts > 0 {
         (Tone::Ok, "Bought".to_owned(), summary)
      } else {
         (Tone::Warn, "Nothing bought".to_owned(), summary)
      }
   }

   /// Write an order down, under a new key, before the seller hears of it.
   async fn open(
      &self,
      plan: &OrderPlan,
      trigger: Trigger,
      destination: Destination,
      coupon_code: Option<&str>,
   ) -> Option<Order> {
      let mut bytes = [0_u8; 16];
      SystemRandom::new().fill(&mut bytes).ok()?;
      let new = NewOrder {
         now: self.now(),
         trigger,
         destination,
         trial: plan.trial,
         line: plan.line.key.clone(),
         unit_price_usd: plan.line.unit_price,
         quantity: plan.quantity,
         idempotency_key: format!("tp-{}", data_encoding::HEXLOWER.encode(&bytes)),
         request_body: order_body(&plan.line, plan.quantity, coupon_code),
      };
      match self.ledger.open_order(new).await {
         Ok(order) => Some(order),
         Err(err) => {
            tracing::warn!("auto-buy order was not written to the ledger: {err}");
            None
         },
      }
   }

   /// Save an order's progress. A failed save does not stop the order: what
   /// is in memory is still true, and the next step saves again.
   async fn save(&self, order: &mut Order) {
      order.updated_at = self.now();
      if let Err(err) = self.ledger.save_order(order).await {
         tracing::warn!(
            order = order.id,
            "auto-buy order progress was not saved: {err}"
         );
      }
   }

   /// Carry an order as far as it will go.
   async fn advance(&mut self, order: &mut Order) -> Step {
      // Three stages, each tried once, with room for a delivery that has to
      // be fetched a second time.
      for _ in 0..6 {
         let step = match order.stage {
            Stage::Placing => self.place(order).await,
            Stage::Paid => self.fetch(order).await,
            Stage::Delivered => self.import(order).await,
            Stage::Imported => Step::Done,
            Stage::Failed => {
               Step::Over {
                  stock_race:    false,
                  coupon_failed: false,
               }
            },
            Stage::Review | Stage::Dismissed => Step::Wait,
         };
         if step != Step::Next {
            return step;
         }
      }
      Step::Wait
   }

   /// Send the order request, again if the answer is unclear.
   async fn place(&mut self, order: &mut Order) -> Step {
      if self.now() - order.created_at > PLACE_WINDOW {
         order.stage = Stage::Review;
         order.note = format!(
            "The seller never gave a clear answer to this order request. It may have charged up \
             to ${:.2}: check the wallet and the seller's order history, then dismiss this.",
            f64::from(order.quantity) * order.unit_price_usd
         );
         self.save(order).await;
         tracing::warn!(
            order = order.id,
            "auto-buy order request got no clear answer; waiting on an operator"
         );
         return Step::Wait;
      }
      let seller = Arc::clone(&self.seller);
      let mut unclear = None;
      for attempt in 0..self.timing.place_attempts.max(1) {
         if attempt > 0 {
            sleep(self.timing.place_wait).await;
         }
         match seller
            .place(&order.idempotency_key, &order.request_body)
            .await
         {
            Ok(placed) => {
               order.stage = Stage::Paid;
               order.seller_order_id = placed.order.id;
               order.seller_order_code = placed.order.code;
               order.seller_status = placed.order.status;
               if placed.order.download_ready {
                  "DELIVERED".clone_into(&mut order.seller_status);
               }
               order.paid_quantity = placed.order.quantity;
               order.total_usd = placed.order.total_usd;
               order.balance_after_usd = placed.balance_usd;
               self.save(order).await;
               tracing::info!(
                  order = order.id,
                  seller_order = %order.seller_order_code,
                  quantity = order.paid_quantity,
                  total_usd = order.total_usd,
                  coupon = order_coupon(&order.request_body).as_deref().unwrap_or(""),
                  "auto-buy order placed"
               );
               return Step::Next;
            },
            Err(err) if err.leaves_order_in_doubt() => unclear = Some(err),
            Err(err) => {
               order.stage = Stage::Failed;
               order.note = err.summary();
               self.save(order).await;
               if err.is_refused_key() {
                  self.seller_error = Some(err.summary());
               }
               let coupon_failed =
                  order_coupon(&order.request_body).is_some() && err.is_coupon_error();
               tracing::info!(
                  order = order.id,
                  coupon_failed,
                  "auto-buy order refused: {err}"
               );
               return Step::Over {
                  stock_race: err.is_stock_race(),
                  coupon_failed,
               };
            },
         }
      }
      order.note = format!(
         "No clear answer from the seller yet ({}). The same request is repeated under the same \
          key, so it is charged once at most.",
         unclear.map_or_else(|| "no attempt was made".to_owned(), |err| err.summary())
      );
      self.save(order).await;
      Step::Wait
   }

   /// Wait for the seller to deliver a paid order, and fetch the accounts.
   async fn fetch(&mut self, order: &mut Order) -> Step {
      let seller = Arc::clone(&self.seller);
      let mut ready = order.seller_status == "DELIVERED";
      for attempt in 0..=self.timing.poll_attempts {
         if ready {
            match seller.download(&order.seller_order_id).await {
               Ok(text) => return self.keep(order, &text).await,
               // Not ready after all: ask how the order stands instead.
               Err(SellerError::Api { code, .. }) if code == "DELIVERY_NOT_READY" => {},
               Err(err) => {
                  order.note = format!("The delivery could not be fetched yet: {}.", err.summary());
                  self.save(order).await;
                  return Step::Wait;
               },
            }
         }
         if attempt == self.timing.poll_attempts {
            break;
         }
         if attempt > 0 {
            sleep(self.timing.poll_wait).await;
         }
         match seller.order(&order.seller_order_id).await {
            Ok(info) => {
               order.seller_status.clone_from(&info.status);
               if info.quantity > 0 {
                  order.paid_quantity = info.quantity;
               }
               if info.total_usd > 0.0 {
                  order.total_usd = info.total_usd;
               }
               if matches!(info.status.as_str(), "DELIVERY_FAILED" | "EXPIRED") {
                  order.stage = Stage::Failed;
                  order.note = format!(
                     "The seller reports {} for order {}: paid and not delivered. Check that the \
                      wallet was refunded ${:.2}.",
                     info.status, order.seller_order_code, order.total_usd
                  );
                  self.save(order).await;
                  tracing::warn!(
                     order = order.id,
                     seller_order = %order.seller_order_code,
                     status = %info.status,
                     "auto-buy order was paid and not delivered"
                  );
                  return Step::Over {
                     stock_race:    false,
                     coupon_failed: false,
                  };
               }
               ready = info.download_ready || info.status == "DELIVERED";
            },
            Err(err) => {
               order.note = format!(
                  "Paid, and the seller could not be asked about the delivery: {}.",
                  err.summary()
               );
               self.save(order).await;
               return Step::Wait;
            },
         }
      }
      if self.now() - order.created_at > DELIVERY_WINDOW {
         order.stage = Stage::Review;
         order.note = format!(
            "Paid ${:.2} for order {} and the seller has not delivered it in a day (status {}). \
             Take it up with the seller, then dismiss this.",
            order.total_usd, order.seller_order_code, order.seller_status
         );
         self.save(order).await;
         return Step::Wait;
      }
      order.note = format!(
         "Paid. Waiting for the seller to deliver (status {}).",
         if order.seller_status.is_empty() {
            "unknown"
         } else {
            &order.seller_status
         }
      );
      self.save(order).await;
      Step::Wait
   }

   /// Keep a fetched delivery in the ledger and decide how it is split.
   async fn keep(&mut self, order: &mut Order, text: &str) -> Step {
      let lines = plan::delivery_lines(text);
      if lines.is_empty() {
         order.stage = Stage::Review;
         order.note = format!(
            "The seller delivered an empty file for order {} (${:.2}). Take it up with the \
             seller, then dismiss this.",
            order.seller_order_code, order.total_usd
         );
         self.save(order).await;
         return Step::Wait;
      }
      let carry = match self.ledger.carry().await {
         Ok(carry) => carry,
         Err(err) => {
            order.note =
               format!("Delivered. The ledger did not answer ({err}), so the import waits.");
            return Step::Wait;
         },
      };
      let percent = self.shared.settings().public_share_percent;
      let (quota, carry) = plan::public_quota(lines.len(), percent, carry);
      let count = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
      order.delivered_lines = Some(count(lines.len()));
      order.public_quota = Some(count(quota));
      order.split_carry = Some(carry);
      order.delivery = Some(lines.join("\n"));
      order.stage = Stage::Delivered;
      "DELIVERED".clone_into(&mut order.seller_status);
      self.save(order).await;
      Step::Next
   }

   /// Import a kept delivery: its public share, then the rest.
   async fn import(&mut self, order: &mut Order) -> Step {
      let Some(text) = order.delivery.clone() else {
         // The copy is gone, so the seller is asked for it again.
         order.stage = Stage::Paid;
         "DELIVERED".clone_into(&mut order.seller_status);
         return Step::Next;
      };
      let lines = plan::delivery_lines(&text);
      let quota = usize::try_from(order.public_quota.unwrap_or(0)).unwrap_or(0);
      let (public, pass) = plan::split_delivery(&lines, quota);
      let public_pool = order.destination.public_pool();
      let pass_pool = order.destination.pass_pool();
      let pools = Arc::clone(&self.pools);
      for (part, pool, is_public_part) in [
         (public, public_pool, true),
         (pass, pass_pool, false),
      ] {
         let done = if is_public_part {
            order.public.is_some()
         } else {
            order.pass.is_some()
         };
         if done {
            continue;
         }
         let imported = if part.is_empty() {
            Imported::default()
         } else {
            match pools.import_with_source(&part, pool, "autobuy").await {
               Ok(imported) => imported,
               Err(err) => {
                  order.note = format!(
                     "Delivered, and the accounts could not be imported yet ({err}). They are \
                      kept and tried again."
                  );
                  self.save(order).await;
                  return Step::Wait;
               },
            }
         };
         if is_public_part {
            order.public = Some(imported);
         } else {
            order.pass = Some(imported);
         }
         self.save(order).await;
      }

      let lines = order.delivered_lines.unwrap_or(0);
      let usable = order.usable_lines();
      let fresh = order.new_accounts();
      let invalid =
         order.public.map_or(0, |part| part.invalid) + order.pass.map_or(0, |part| part.invalid);
      let mut remarks = Vec::new();
      if order.paid_quantity > 0 && lines != order.paid_quantity {
         remarks.push(format!(
            "paid for {} and {lines} were delivered",
            order.paid_quantity
         ));
      }
      if invalid > 0 {
         remarks.push(format!("{invalid} lines are not an account"));
      }
      let duplicates = u64::from(usable).saturating_sub(fresh);
      if duplicates > 0 {
         remarks.push(format!("{duplicates} were already in the pools"));
      }
      if let Some(coupon) = order_coupon(&order.request_body) {
         remarks.push(format!("coupon {coupon}"));
      }
      // Whatever was said while it was on its way no longer holds.
      order.note = if remarks.is_empty() {
         String::new()
      } else {
         let mut note = remarks.join(", ");
         if let Some(first) = note.get(..1) {
            note = format!("{}{}.", first.to_uppercase(), &note[1..]);
         }
         note
      };
      order.stage = Stage::Imported;
      order.delivery = None;
      self.save(order).await;
      if fresh > 0 {
         pools.wake();
      }

      // A product whose lines do not import is not bought again.
      let (verdict, note) = if u64::from(usable) * 2 >= u64::from(lines) {
         (
            Verdict::Proven,
            format!("{usable} of {lines} lines imported"),
         )
      } else {
         (
            Verdict::Blocked,
            format!(
               "only {usable} of {lines} delivered lines were an account with an auth_token \
                (order #{})",
               order.id
            ),
         )
      };
      if let Err(err) = self
         .ledger
         .set_verdict(&order.line, verdict, &note, self.now())
         .await
      {
         tracing::warn!("auto-buy product verdict was not saved: {err}");
      }
      tracing::info!(
         order = order.id,
         seller_order = %order.seller_order_code,
         lines,
         public = order.public.map_or(0, |part| part.imported),
         search_pass = order.pass.map_or(0, |part| part.imported),
         duplicates,
         invalid,
         "auto-buy delivery imported"
      );
      Step::Done
   }

   fn publish_ledger_down(&mut self, now: i64, err: &str) {
      let mut panel = self.shared.panel();
      panel.tone = Tone::Bad;
      "Ledger unavailable".clone_into(&mut panel.state);
      panel.headline = format!(
         "The purchase ledger in Postgres did not answer ({err}). Nothing is bought until it does."
      );
      panel.ledger_error = Some(err.to_owned());
      panel.checked_at = Some(now);
      panel.settings = self.shared.settings();
      panel.capacity = self.pools.capacity();
      panel.view_capacity = self.pools.view_capacity();
      self.log_change(&panel.state, &panel.headline);
      self.shared.set_panel(panel);
   }

   /// Put what this tick found on the dashboard.
   async fn publish(&mut self, now: i64, tone: Tone, state: String, headline: String) {
      let settings = self.shared.settings();
      let capacity = self.pools.capacity();
      let view_capacity = self.pools.view_capacity();
      let totals = self.ledger.totals(self.now()).await;
      let orders = self.ledger.recent(SHOWN_ORDERS).await;
      let verdicts = self.ledger.verdicts().await;
      let ledger_error = [
         totals.as_ref().err(),
         orders.as_ref().err(),
         verdicts.as_ref().err(),
      ]
      .into_iter()
      .flatten()
      .next()
      .cloned();
      let verdicts = verdicts.unwrap_or_default();
      let panel = Panel {
         configured: true,
         started: true,
         settings: settings.clone(),
         tone,
         state,
         headline,
         last_round: self.last_round.clone(),
         capacity,
         view_capacity,
         shortfall: plan::shortfall(&settings, capacity, view_capacity),
         below_since: self.below_since,
         checked_at: Some(now),
         seller: self.seller_panel(),
         totals: totals.unwrap_or_default(),
         orders: orders.unwrap_or_default(),
         products: products(self.market.as_ref(), &verdicts, &settings),
         ledger_error,
         login: self.login_panel.clone(),
      };
      self.log_change(&panel.state, &panel.headline);
      self.shared.set_panel(panel);
   }

   // ── X Login: sign accounts in for their auth_token and ct0 ───────────────

   /// Carry every unfinished X Login job forward, refresh the service's
   /// price, and rebuild the dashboard's X Login section.
   async fn login_tick(&mut self, now: i64) {
      if self.login_meta.is_none() || now - self.login_meta_at >= META_EVERY {
         match self.login.meta().await {
            Ok(meta) => {
               self.login_meta = Some(meta);
               self.login_meta_at = now;
               self.login_error = None;
            },
            Err(err) => {
               if self.login_meta.is_none() {
                  self.login_error = Some(err.summary());
               }
            },
         }
      }

      let jobs = match self.ledger.unfinished_login_jobs().await {
         Ok(jobs) => jobs,
         Err(err) => {
            // The job table could not be read. Leave the section's figures as
            // they were, note why, and do not touch the order side.
            self.login_panel.error = Some(err);
            self.shared.set_login_busy(false);
            return;
         },
      };
      let active = !jobs.is_empty();
      for mut job in jobs {
         self.advance_login(&mut job, now).await;
      }
      self.shared.set_login_busy(active);
      self.rebuild_login_panel().await;
   }

   /// Move one job as far as it goes this look: created, then polled, then
   /// its sessions imported. Each step is safe to repeat.
   async fn advance_login(&mut self, job: &mut LoginJob, now: i64) {
      loop {
         let step = match job.stage {
            LoginStage::Creating => self.login_create(job, now).await,
            LoginStage::Running | LoginStage::Cancelling => self.login_poll(job, now).await,
            LoginStage::Delivered => self.login_import(job, now).await,
            LoginStage::Imported | LoginStage::Failed | LoginStage::Cancelled => Step::Wait,
         };
         if step != Step::Next {
            break;
         }
      }
   }

   /// Create the job with the seller, under its own key. A create with no
   /// clear answer keeps the lines and is sent again next look.
   async fn login_create(&mut self, job: &mut LoginJob, now: i64) -> Step {
      let lines = job.lines.as_deref().map(clean_lines).unwrap_or_default();
      if lines.is_empty() {
         job.stage = LoginStage::Failed;
         "No valid username:password:2fa_secret lines to submit.".clone_into(&mut job.note);
         job.lines = None;
         job.updated_at = now;
         self.save_login(job).await;
         return Step::Done;
      }
      match self.login.create(&job.idempotency_key, &lines).await {
         Ok(created) => {
            job.job_id = created.job_id;
            job.seller_status = created.status;
            job.expires_at = created.expires_at.or(job.expires_at);
            job.stage = LoginStage::Running;
            // The seller holds the lines now; our copy is dropped.
            job.lines = None;
            job.note = String::new();
            job.updated_at = now;
            self.save_login(job).await;
            tracing::info!(
               job = job.id,
               seller_job = %job.job_id,
               lines = job.line_count,
               "x-login job created"
            );
            Step::Next
         },
         Err(err) if err.leaves_order_in_doubt() => {
            job.note = format!("Waiting to reach the seller ({}).", err.summary());
            job.updated_at = now;
            self.save_login(job).await;
            Step::Wait
         },
         Err(err) => {
            job.stage = LoginStage::Failed;
            job.note = format!("The seller refused the job: {}.", err.summary());
            job.lines = None;
            job.updated_at = now;
            self.save_login(job).await;
            tracing::info!(job = job.id, "x-login job refused: {}", err.summary());
            Step::Done
         },
      }
   }

   /// Poll a running or cancelling job. When the seller is done, send it to be
   /// imported if it has sessions, or close it out.
   async fn login_poll(&mut self, job: &mut LoginJob, now: i64) -> Step {
      let cancelling = job.stage == LoginStage::Cancelling;
      if job.job_id.is_empty() {
         // Asked to stop before it ever reached the seller.
         job.stage = LoginStage::Cancelled;
         "Cancelled before it was submitted.".clone_into(&mut job.note);
         job.lines = None;
         job.updated_at = now;
         self.save_login(job).await;
         return Step::Done;
      }
      if cancelling {
         // The seller treats a repeated cancel as the same request.
         let _ = self.login.cancel(&job.job_id).await;
      }
      match self.login.job(&job.job_id).await {
         Ok(info) => {
            apply_job_info(job, &info);
            job.updated_at = now;
            if !info.settled() {
               self.save_login(job).await;
               return Step::Wait;
            }
            // Finished on the seller's side. Successful sessions are fetched
            // even from a job that was cancelled: those lines were charged.
            if info.results_available && info.success > 0 {
               job.stage = LoginStage::Delivered;
               self.save_login(job).await;
               Step::Next
            } else {
               job.stage = if cancelling {
                  LoginStage::Cancelled
               } else {
                  LoginStage::Failed
               };
               job.note = outcome_note(&info);
               self.save_login(job).await;
               Step::Done
            }
         },
         Err(err) => {
            job.note = format!("Waiting on the seller ({}).", err.summary());
            job.updated_at = now;
            self.save_login(job).await;
            Step::Wait
         },
      }
   }

   /// Fetch the signed-in sessions and import them into the pools, split like
   /// a delivery. Kept and retried if the import cannot be done yet.
   async fn login_import(&mut self, job: &mut LoginJob, now: i64) -> Step {
      let text = match self.login.download(&job.job_id, Format::Success).await {
         Ok(text) => text,
         Err(err) if err.leaves_order_in_doubt() => {
            job.note = format!("Signed in; fetching the sessions ({}).", err.summary());
            job.updated_at = now;
            self.save_login(job).await;
            return Step::Wait;
         },
         Err(err) => {
            job.stage = LoginStage::Failed;
            job.note = format!(
               "Signed in, but the sessions could not be fetched: {}.",
               err.summary()
            );
            job.updated_at = now;
            self.save_login(job).await;
            return Step::Done;
         },
      };
      let lines = plan::delivery_lines(&text);
      let share = (job.public_share_percent / 100.0).clamp(0.0, 1.0);
      let quota = (lines.len() as f64 * share).round() as usize;
      let quota = quota.min(lines.len());
      let (public, pass) = plan::split_delivery(&lines, quota);
      let public_pool = job.destination.public_pool();
      let pass_pool = job.destination.pass_pool();
      for (part, pool, is_public_part) in [
         (public, public_pool, true),
         (pass, pass_pool, false),
      ] {
         let done = if is_public_part {
            job.public.is_some()
         } else {
            job.pass.is_some()
         };
         if done {
            continue;
         }
         let imported = if part.is_empty() {
            Imported::default()
         } else {
            match self.pools.import_with_source(&part, pool, "x-login").await {
               Ok(imported) => imported,
               Err(err) => {
                  job.note = format!(
                     "Signed in, and the sessions could not be imported yet ({err}). They are \
                      kept and tried again."
                  );
                  job.updated_at = now;
                  self.save_login(job).await;
                  return Step::Wait;
               },
            }
         };
         if is_public_part {
            job.public = Some(imported);
         } else {
            job.pass = Some(imported);
         }
         self.save_login(job).await;
      }

      let fresh = job.new_accounts();
      let public = job.public.map_or(0, |part| part.imported);
      let pass = job.pass.map_or(0, |part| part.imported);
      let usable = u64::from(job.public.map_or(0, |part| part.usable()))
         + u64::from(job.pass.map_or(0, |part| part.usable()));
      let duplicates = usable.saturating_sub(fresh);
      job.stage = LoginStage::Imported;
      job.note = format!(
         "{} signed in → {public} {}, {pass} {}{}.",
         job.success,
         job.destination.public_label(),
         job.destination.pass_label(),
         if duplicates > 0 {
            format!(" ({duplicates} already held)")
         } else {
            String::new()
         }
      );
      job.updated_at = now;
      self.save_login(job).await;
      if fresh > 0 {
         self.pools.wake();
      }
      tracing::info!(
         job = job.id,
         seller_job = %job.job_id,
         signed_in = job.success,
         public,
         search_pass = pass,
         "x-login sessions imported"
      );
      Step::Done
   }

   async fn save_login(&self, job: &LoginJob) {
      if let Err(err) = self.ledger.save_login_job(job).await {
         tracing::warn!(job = job.id, "x-login job progress was not saved: {err}");
      }
   }

   async fn rebuild_login_panel(&mut self) {
      let jobs = self.ledger.recent_login_jobs(SHOWN_LOGIN_JOBS).await;
      let totals = self.ledger.login_totals(self.now()).await;
      let error = jobs.as_ref().err().or(totals.as_ref().err()).cloned();
      let jobs = jobs.unwrap_or_default();
      let active =
         u32::try_from(jobs.iter().filter(|job| job.stage.in_flight()).count()).unwrap_or(u32::MAX);
      self.login_panel = LoginPanel {
         available: self.login_meta.is_some(),
         enabled: self.login_meta.as_ref().is_none_or(|meta| meta.enabled),
         price_per_1000_usd: self.login_meta.as_ref().map(|meta| meta.price_per_1000_usd),
         unit_price_usd: self.login_meta.as_ref().map(|meta| meta.unit_price_usd),
         max_job_lines: self.login_meta.as_ref().map(|meta| meta.max_job_lines),
         meta_error: self.login_error.clone(),
         error,
         totals: totals.unwrap_or_default(),
         jobs,
         active,
      };
   }

   fn seller_panel(&self) -> SellerPanel {
      let market = self.market.as_ref();
      SellerPanel {
         username:     self
            .meta
            .as_ref()
            .map(|meta| meta.username.clone())
            .unwrap_or_default(),
         key_id:       self
            .meta
            .as_ref()
            .map(|meta| meta.key_id.clone())
            .unwrap_or_default(),
         balance_usd:  market.map(|market| market.balance_usd),
         x_in_stock:   market.map(Market::x_accounts),
         cheapest_usd: market.and_then(|market| {
            market
               .stock
               .iter()
               .filter(|line| {
                  X_PLATFORMS.contains(&line.key.platform.as_str()) && line.available > 0
               })
               .map(|line| line.unit_price)
               .min_by(f64::total_cmp)
         }),
         other_lines:  market.map_or(0, |market| {
            market
               .stock
               .iter()
               .filter(|line| !X_PLATFORMS.contains(&line.key.platform.as_str()))
               .count()
         }),
         limits:       self.meta.as_ref().map(|meta| meta.limits),
         fetched_at:   self.market_at,
         error:        self.seller_error.clone(),
      }
   }

   /// Log a state the first time it is seen, not every minute it lasts.
   fn log_change(&mut self, state: &str, headline: &str) {
      if self.logged != state {
         state.clone_into(&mut self.logged);
         tracing::info!(state, "account auto-buy: {headline}");
      }
   }
}

/// The X products to show: everything in stock, then anything blocked that
/// is not, so a block can be lifted while the product is sold out.
/// Copy a job's progress across from the seller's latest answer.
fn apply_job_info(job: &mut LoginJob, info: &JobInfo) {
   info.status.clone_into(&mut job.seller_status);
   job.processed = info.processed;
   job.success = info.success;
   job.failed = info.failed;
   job.errors = info.errors;
   job.captured_usd = info.captured_usd;
   job.refunded_usd = info.refunded_usd;
   if let Some(at) = info.expires_at {
      job.expires_at = Some(at);
   }
}

/// What came of a job that ended with nothing to import.
fn outcome_note(info: &JobInfo) -> String {
   let mut note = format!(
      "{} processed — {} signed in, {} failed",
      info.processed, info.success, info.failed
   );
   if info.errors > 0 {
      note.push_str(&format!(", {} errored (free)", info.errors));
   }
   note.push('.');
   note
}

fn products(
   market: Option<&Market>,
   verdicts: &HashMap<LineKey, ProductVerdict>,
   settings: &Settings,
) -> Vec<ProductPanel> {
   let mut shown = Vec::new();
   for line in market.into_iter().flat_map(|market| &market.stock) {
      if !X_PLATFORMS.contains(&line.key.platform.as_str()) {
         continue;
      }
      let known = verdicts.get(&line.key);
      let standing = if known.is_some_and(|product| product.verdict == Verdict::Blocked) {
         "blocked"
      } else if !settings.buys_platform(&line.key.platform) {
         "platform off"
      } else if !settings.filter_admits(&line.key.format_label, &line.key.parse_type) {
         "filtered out"
      } else if line.unit_price > settings.max_unit_price_usd + 0.000_01 {
         "over price cap"
      } else if known.is_none() {
         "untested"
      } else {
         "buyable"
      };
      shown.push(ProductPanel {
         line:       line.key.clone(),
         unit_price: Some(line.unit_price),
         available:  line.available,
         verdict:    known.map(|product| product.verdict),
         note:       known
            .map(|product| product.note.clone())
            .unwrap_or_default(),
         standing:   standing.to_owned(),
      });
   }
   let mut sold_out: Vec<ProductPanel> = verdicts
      .iter()
      .filter(|(line, product)| {
         product.verdict == Verdict::Blocked && !shown.iter().any(|row| &row.line == *line)
      })
      .map(|(line, product)| {
         ProductPanel {
            line:       line.clone(),
            unit_price: None,
            available:  0,
            verdict:    Some(product.verdict),
            note:       product.note.clone(),
            standing:   "blocked".to_owned(),
         }
      })
      .collect();
   sold_out.sort_by(|left, right| {
      (
         &left.line.platform,
         &left.line.format_label,
         &left.line.parse_type,
      )
         .cmp(&(
            &right.line.platform,
            &right.line.format_label,
            &right.line.parse_type,
         ))
   });
   shown.extend(sold_out);
   shown
}
