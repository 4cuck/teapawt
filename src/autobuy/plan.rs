//! Whether to buy, what, and how much.
//!
//! Nothing here talks to the seller or the database. The engine reads the
//! pools, the wallet and the stock, hands them over, and gets back either an
//! order to place or the reason none is placed. That reason is what the
//! dashboard shows, so each one is worded for the operator.
//!
//! The rule, in one place:
//!
//! * The trigger is the search budget ceiling, the figure the dashboard shows
//!   in calls a minute. Under the threshold for `sustain_minutes`, it is time
//!   to buy.
//! * The amount is what the pools are short of the target, counting every
//!   account they still hold: one waiting to be verified or sitting out a
//!   cooldown is capacity already paid for, and is not bought twice.
//! * Every order is then cut to what the stock, the price cap, the daily budget
//!   and the wallet allow.

use std::collections::HashMap;

use serde::Serialize;

use super::settings::{
   Destination,
   Settings,
};
use crate::api::auth::{
   SEARCH_BUDGET_CALLS,
   SEARCH_BUDGET_MINUTES,
   SearchCapacity,
   ViewCleanCapacity,
};

/// Slack for sums of prices held as `f64`: a thousandth of a cent.
const MONEY_EPSILON: f64 = 0.000_01;

/// One product the seller lists: accounts of one platform in one format.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
pub struct LineKey {
   pub platform:     String,
   pub format_label: String,
   pub parse_type:   String,
}

impl LineKey {
   pub fn new(platform: &str, format_label: &str, parse_type: &str) -> Self {
      Self {
         platform:     platform.to_owned(),
         format_label: format_label.to_owned(),
         parse_type:   parse_type.to_owned(),
      }
   }
}

/// One line of the seller's stock list.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StockLine {
   #[serde(flatten)]
   pub key:        LineKey,
   /// The price as a number, for sums and comparisons.
   pub unit_price: f64,
   /// The price as the seller wrote it, sent back unchanged in an order.
   #[serde(skip)]
   pub price_json: serde_json::Number,
   pub available:  u32,
}

/// What a delivery of a product showed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
   /// Its lines import as accounts.
   Proven,
   /// Most of its lines do not, so it is not bought again until an operator
   /// allows it.
   Blocked,
}

/// The order sizes the seller accepts, from its `/meta`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Limits {
   pub min_quantity: u32,
   pub max_quantity: u32,
}

/// What the seller last said: the wallet, the stock, the order sizes.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Market {
   pub balance_usd: f64,
   pub stock:       Vec<StockLine>,
   pub limits:      Limits,
}

impl Market {
   /// X accounts in stock, whatever their price or format.
   #[must_use]
   pub fn x_accounts(&self) -> u64 {
      self
         .stock
         .iter()
         .filter(|line| super::settings::X_PLATFORMS.contains(&line.key.platform.as_str()))
         .map(|line| u64::from(line.available))
         .sum()
   }
}

/// One order to place.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OrderPlan {
   pub line:     StockLine,
   pub quantity: u32,
   pub cost_usd: f64,
   /// The product has never been delivered, so this order is kept small.
   pub trial:    bool,
}

/// Why no order is placed. Each is a state the dashboard names.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Hold {
   /// The ceiling is at or over the threshold.
   Healthy,
   /// Under the threshold, but not for long enough yet.
   Sustaining {
      below_seconds:  i64,
      needed_seconds: i64,
   },
   /// Under the threshold, and the pools already hold enough accounts to
   /// reach the target once they are verified or back from a cooldown.
   Covered,
   /// Imported accounts have not joined the live pool yet, so the count of
   /// what the pools hold is still short of the truth.
   Syncing,
   /// The last round of orders was too recent.
   Cooldown { remaining_seconds: i64 },
   /// The seller has not answered, so the stock and the wallet are unknown.
   SellerUnknown,
   /// No X account is in stock.
   NoStock,
   /// X accounts are in stock, but none on a platform or in a format the
   /// settings allow.
   Filtered { in_stock: u64 },
   /// What is in stock costs more than the price cap.
   PriceTooHigh { cheapest_usd: f64 },
   /// What is in stock was delivered before and did not import.
   Blocked,
   /// The daily budget is spent.
   BudgetSpent { spent_usd: f64 },
   /// The wallet cannot pay for an order above its reserve.
   BalanceLow { balance_usd: f64 },
}

/// The verdict of one look at the pools.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub enum Decision {
   Hold(Hold),
   /// Place `order`, the first of a round that wants `want` accounts.
   Buy {
      order: OrderPlan,
      want:  u32,
   },
}

/// Everything one decision is made from.
pub struct Reading<'a> {
   pub now:              i64,
   pub settings:         &'a Settings,
   pub capacity:         SearchCapacity,
   pub view_capacity:    ViewCleanCapacity,
   /// When the ceiling was first seen under the threshold, if it still is.
   pub below_since:      Option<i64>,
   /// When the last order was placed, whatever became of it.
   pub last_order_at:    Option<i64>,
   /// Seconds that have to pass after it: see [`cooldown_seconds`].
   pub cooldown_seconds: i64,
   /// Spent on orders in the last 24 hours, with the full price of any
   /// order whose outcome is not known.
   pub spent_day_usd:    f64,
   /// Every imported account has joined the live pool.
   pub pool_synced:      bool,
   /// The seller's last answer. `None` when it has not answered.
   pub market:           Option<&'a Market>,
   pub verdicts:         &'a HashMap<LineKey, Verdict>,
}

/// Seconds between two rounds of orders: the cooldown, doubled for each of
/// the latest orders in a row the seller refused, up to six hours. A seller
/// that keeps saying no is asked less and less often.
#[must_use]
pub fn cooldown_seconds(settings: &Settings, failed_streak: u32) -> i64 {
   let base = i64::from(settings.cooldown_minutes) * 60;
   (base << failed_streak.min(6)).min(6 * 3600).max(base)
}

/// Accounts the pools need to hold for `per_minute` calls a minute, rounded
/// up: 2000 a minute is 600 accounts, 2001 is 601.
#[must_use]
pub fn accounts_for(per_minute: u32) -> u64 {
   (u64::from(per_minute) * u64::from(SEARCH_BUDGET_MINUTES))
      .div_ceil(u64::from(SEARCH_BUDGET_CALLS))
}

/// Accounts to buy so the active destination pools hold enough for the target.
#[must_use]
pub fn shortfall(
   settings: &Settings,
   capacity: SearchCapacity,
   view_capacity: ViewCleanCapacity,
) -> u32 {
   match settings.destination {
      Destination::Search => {
         let wanted = accounts_for(settings.target_per_minute);
         let owned = u64::try_from(capacity.owned()).unwrap_or(u64::MAX);
         u32::try_from(wanted.saturating_sub(owned)).unwrap_or(u32::MAX)
      },
      Destination::View => {
         let wanted = u64::from(settings.view_target_accounts);
         let owned = u64::try_from(view_capacity.total()).unwrap_or(u64::MAX);
         u32::try_from(wanted.saturating_sub(owned)).unwrap_or(u32::MAX)
      },
   }
}

/// Whether the active destination pools are under their buy-below threshold.
#[must_use]
pub fn below_threshold(
   settings: &Settings,
   capacity: SearchCapacity,
   view_capacity: ViewCleanCapacity,
) -> bool {
   match settings.destination {
      Destination::Search => {
         let ready = u64::try_from(capacity.ready()).unwrap_or(u64::MAX);
         ready.saturating_mul(u64::from(SEARCH_BUDGET_CALLS))
            < u64::from(settings.threshold_per_minute) * u64::from(SEARCH_BUDGET_MINUTES)
      },
      Destination::View => view_capacity.total() < settings.view_threshold_accounts as usize,
   }
}

/// What the wallet and the daily budget still allow, in dollars.
fn spendable(settings: &Settings, market: &Market, spent_day_usd: f64) -> (f64, f64) {
   let budget_left = (settings.daily_budget_usd - spent_day_usd).max(0.0);
   let wallet_left = (market.balance_usd - settings.reserve_usd).max(0.0);
   (budget_left, wallet_left)
}

/// The next order of a round that still wants `want` accounts: the cheapest
/// stock the settings allow, cut to what may be spent.
///
/// A product never delivered before gets a trial order first. If its lines
/// import, the next call takes it as proven and orders the rest.
pub fn next_order(
   want: u32,
   settings: &Settings,
   market: &Market,
   verdicts: &HashMap<LineKey, Verdict>,
   spent_day_usd: f64,
) -> Result<OrderPlan, Hold> {
   let floor = market.limits.min_quantity.max(1);
   let in_stock: Vec<&StockLine> = market
      .stock
      .iter()
      .filter(|line| {
         super::settings::X_PLATFORMS.contains(&line.key.platform.as_str())
            && line.available >= floor
            && line.unit_price.is_finite()
            && line.unit_price > 0.0
      })
      .collect();
   if in_stock.is_empty() {
      return Err(Hold::NoStock);
   }
   let allowed: Vec<&StockLine> = in_stock
      .iter()
      .copied()
      .filter(|line| {
         settings.buys_platform(&line.key.platform)
            && settings.filter_admits(&line.key.format_label, &line.key.parse_type)
      })
      .collect();
   if allowed.is_empty() {
      return Err(Hold::Filtered {
         in_stock: in_stock.iter().map(|line| u64::from(line.available)).sum(),
      });
   }
   let mut priced: Vec<&StockLine> = allowed
      .iter()
      .copied()
      .filter(|line| line.unit_price <= settings.max_unit_price_usd + MONEY_EPSILON)
      .collect();
   if priced.is_empty() {
      let cheapest_usd = allowed
         .iter()
         .map(|line| line.unit_price)
         .fold(f64::INFINITY, f64::min);
      return Err(Hold::PriceTooHigh { cheapest_usd });
   }
   priced.retain(|line| verdicts.get(&line.key) != Some(&Verdict::Blocked));
   if priced.is_empty() {
      return Err(Hold::Blocked);
   }
   // Cheapest first; among equals the fuller line, then by name so the pick
   // does not depend on the order the seller listed them in.
   priced.sort_by(|left, right| {
      left
         .unit_price
         .total_cmp(&right.unit_price)
         .then_with(|| right.available.cmp(&left.available))
         .then_with(|| left.key.platform.cmp(&right.key.platform))
         .then_with(|| left.key.format_label.cmp(&right.key.format_label))
         .then_with(|| left.key.parse_type.cmp(&right.key.parse_type))
   });

   let (budget_left, wallet_left) = spendable(settings, market, spent_day_usd);
   let mut refusal = None;
   for line in priced {
      let trial = !verdicts.contains_key(&line.key);
      let mut quantity = want.min(settings.max_order);
      if trial {
         quantity = quantity.min(settings.trial_order);
      }
      // No cap of ours goes under the seller's smallest order, and the line
      // holds at least that many, or it would not be here.
      quantity = quantity
         .max(floor)
         .min(line.available)
         .min(market.limits.max_quantity.max(floor));
      let affordable_by = |dollars: f64| -> u32 {
         let units = ((dollars + MONEY_EPSILON) / line.unit_price).floor();
         if units >= f64::from(u32::MAX) {
            u32::MAX
         } else {
            units.max(0.0) as u32
         }
      };
      let by_budget = affordable_by(budget_left);
      let by_wallet = affordable_by(wallet_left);
      quantity = quantity.min(by_budget).min(by_wallet);
      if quantity >= floor {
         return Ok(OrderPlan {
            line: line.clone(),
            quantity,
            cost_usd: f64::from(quantity) * line.unit_price,
            trial,
         });
      }
      // Too little money for even the smallest order of this line. A dearer
      // line cannot do better, but say which purse ran out.
      refusal.get_or_insert(if by_budget < floor {
         Hold::BudgetSpent {
            spent_usd: spent_day_usd,
         }
      } else {
         Hold::BalanceLow {
            balance_usd: market.balance_usd,
         }
      });
   }
   Err(refusal.unwrap_or(Hold::NoStock))
}

/// Whether to start a round of orders now.
#[must_use]
pub fn decide(reading: &Reading<'_>) -> Decision {
   let settings = reading.settings;
   if !below_threshold(settings, reading.capacity, reading.view_capacity) {
      return Decision::Hold(Hold::Healthy);
   }
   let needed_seconds = i64::from(settings.sustain_minutes) * 60;
   let below_seconds = reading
      .below_since
      .map_or(0, |since| (reading.now - since).max(0));
   if below_seconds < needed_seconds {
      return Decision::Hold(Hold::Sustaining {
         below_seconds,
         needed_seconds,
      });
   }
   let short = shortfall(settings, reading.capacity, reading.view_capacity);
   if short == 0 {
      return Decision::Hold(Hold::Covered);
   }
   if !reading.pool_synced {
      return Decision::Hold(Hold::Syncing);
   }
   if let Some(last) = reading.last_order_at {
      let remaining_seconds = last + reading.cooldown_seconds - reading.now;
      if remaining_seconds > 0 {
         return Decision::Hold(Hold::Cooldown { remaining_seconds });
      }
   }
   let Some(market) = reading.market else {
      return Decision::Hold(Hold::SellerUnknown);
   };
   // An order smaller than `min_order` is not worth placing: a few accounts
   // over the target cost less than the noise of topping up one at a time.
   let want = short.max(settings.min_order);
   match next_order(
      want,
      settings,
      market,
      reading.verdicts,
      reading.spent_day_usd,
   ) {
      Ok(order) => Decision::Buy { order, want },
      Err(hold) => Decision::Hold(hold),
   }
}

/// How many of a delivery's `lines` go to the public pool, and the fraction
/// carried into the next delivery.
///
/// 3% of ten accounts is a third of an account. Rounded away each time, the
/// public pool would get nothing from small orders, so the fraction is kept:
/// over any run of deliveries the public pool's share is `percent` to within
/// one account.
#[must_use]
pub fn public_quota(lines: usize, percent: f64, carry: f64) -> (usize, f64) {
   let percent = if percent.is_finite() {
      percent.clamp(0.0, 100.0)
   } else {
      0.0
   };
   let carry = if carry.is_finite() {
      carry.clamp(0.0, 1.0)
   } else {
      0.0
   };
   let exact = lines as f64 * percent / 100.0 + carry;
   // The epsilon keeps 0.03 * 100, which is 3.0000000000000004 or
   // 2.9999999999999996 depending on the order of operations, at 3.
   let whole = (exact + 1.0e-9).floor().max(0.0);
   let quota = (whole as usize).min(lines);
   let left = (exact - quota as f64).clamp(0.0, 1.0);
   // A full share that could not be handed out (more owed than delivered)
   // is not carried past one account.
   (quota, if left >= 1.0 { 0.0 } else { left })
}

/// Whether line `index` of `lines` is one of the `quota` that go to the
/// public pool. They are spread evenly through the file, and the same
/// arguments always pick the same lines, so an import that is repeated after
/// a crash sorts every account as it did the first time.
#[must_use]
pub const fn is_public(index: usize, lines: usize, quota: usize) -> bool {
   if lines == 0 || quota == 0 || index >= lines {
      return false;
   }
   if quota >= lines {
      return true;
   }
   // Widened so a large delivery cannot overflow the product.
   let lines = lines as u128;
   let quota = quota as u128;
   let index = index as u128;
   (index + 1) * quota / lines > index * quota / lines
}

/// The account lines of a delivery: one per line, blank lines dropped.
#[must_use]
pub fn delivery_lines(text: &str) -> Vec<&str> {
   text
      .trim_start_matches('\u{feff}')
      .lines()
      .map(str::trim)
      .filter(|line| !line.is_empty())
      .collect()
}

/// A delivery cut in two: the lines for the public pool, then the lines for
/// the search-pass pool.
#[must_use]
pub fn split_delivery(lines: &[&str], quota: usize) -> (String, String) {
   let mut public = String::new();
   let mut pass = String::new();
   for (index, line) in lines.iter().enumerate() {
      let part = if is_public(index, lines.len(), quota) {
         &mut public
      } else {
         &mut pass
      };
      part.push_str(line);
      part.push('\n');
   }
   (public, pass)
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::api::auth::SearchPoolCapacity;

   pub(crate) fn line(platform: &str, format: &str, price: f64, available: u32) -> StockLine {
      StockLine {
         key: LineKey::new(platform, format, "login:pass:mail:auth_token:ct0:2fa"),
         unit_price: price,
         price_json: serde_json::Number::from_f64(price).unwrap(),
         available,
      }
   }

   fn market(balance_usd: f64, stock: Vec<StockLine>) -> Market {
      Market {
         balance_usd,
         stock,
         limits: Limits {
            min_quantity: 1,
            max_quantity: 5000,
         },
      }
   }

   fn pools(ready: usize, recovering: usize, unverified: usize) -> SearchCapacity {
      SearchCapacity {
         public: SearchPoolCapacity::default(),
         pass:   SearchPoolCapacity {
            ready,
            recovering,
            unverified,
            overdue: 0,
         },
      }
   }

   fn proven(lines: &[&StockLine]) -> HashMap<LineKey, Verdict> {
      lines
         .iter()
         .map(|line| (line.key.clone(), Verdict::Proven))
         .collect()
   }

   struct Scene {
      settings:      Settings,
      capacity:      SearchCapacity,
      below_since:   Option<i64>,
      last_order_at: Option<i64>,
      failed_streak: u32,
      spent_day_usd: f64,
      pool_synced:   bool,
      market:        Option<Market>,
      verdicts:      HashMap<LineKey, Verdict>,
   }

   impl Scene {
      /// 240 accounts verified and 182 waiting, as the pools stood the day
      /// this was written, with 500 proven accounts in stock at two cents.
      fn new() -> Self {
         let stock = line("web", "v2", 0.02, 500);
         Self {
            settings:      Settings::default(),
            capacity:      pools(240, 0, 182),
            below_since:   Some(0),
            last_order_at: None,
            failed_streak: 0,
            spent_day_usd: 0.0,
            pool_synced:   true,
            verdicts:      proven(&[&stock]),
            market:        Some(market(32.8, vec![stock])),
         }
      }

      fn decide_at(&self, now: i64) -> Decision {
         decide(&Reading {
            now,
            settings: &self.settings,
            capacity: self.capacity,
            view_capacity: ViewCleanCapacity::default(),
            below_since: self.below_since,
            last_order_at: self.last_order_at,
            cooldown_seconds: cooldown_seconds(&self.settings, self.failed_streak),
            spent_day_usd: self.spent_day_usd,
            pool_synced: self.pool_synced,
            market: self.market.as_ref(),
            verdicts: &self.verdicts,
         })
      }

      fn decide(&self) -> Decision {
         self.decide_at(10_000)
      }
   }

   fn bought(decision: &Decision) -> (u32, u32) {
      match decision {
         Decision::Buy { order, want } => (order.quantity, *want),
         Decision::Hold(hold) => panic!("expected an order, got {hold:?}"),
      }
   }

   #[test]
   fn two_thousand_a_minute_is_six_hundred_accounts() {
      assert_eq!(accounts_for(2000), 600);
      assert_eq!(accounts_for(2001), 601);
      assert_eq!(accounts_for(2300), 690);
      assert_eq!(accounts_for(0), 0);
      assert!(below_threshold(
         &Settings::default(),
         pools(599, 0, 0),
         ViewCleanCapacity::default()
      ));
      assert!(!below_threshold(
         &Settings::default(),
         pools(600, 0, 0),
         ViewCleanCapacity::default()
      ));
   }

   #[test]
   fn under_the_threshold_it_buys_what_the_pools_are_short_of_the_target() {
      let scene = Scene::new();
      // 690 accounts make 2300 a minute; the pools hold 240 + 182.
      assert_eq!(
         shortfall(&scene.settings, scene.capacity, ViewCleanCapacity::default()),
         268
      );
      let decision = scene.decide();
      assert_eq!(bought(&decision), (268, 268));
      let Decision::Buy { order, .. } = decision else {
         unreachable!()
      };
      assert!(!order.trial);
      assert!((order.cost_usd - 5.36).abs() < 1.0e-9);
      assert_eq!(order.line.key.platform, "web");
   }

   #[test]
   fn at_or_over_the_threshold_nothing_is_bought() {
      let mut scene = Scene::new();
      scene.capacity = pools(600, 0, 0);
      assert_eq!(scene.decide(), Decision::Hold(Hold::Healthy));
      scene.capacity = pools(5000, 0, 0);
      assert_eq!(scene.decide(), Decision::Hold(Hold::Healthy));
   }

   #[test]
   fn a_dip_has_to_last_before_it_is_acted_on() {
      let mut scene = Scene::new();
      scene.below_since = Some(9_900);
      assert_eq!(
         scene.decide_at(10_000),
         Decision::Hold(Hold::Sustaining {
            below_seconds:  100,
            needed_seconds: 180,
         })
      );
      assert!(matches!(scene.decide_at(10_080), Decision::Buy { .. }));
      // No sustain time: the first reading under the threshold is enough,
      // even before the engine has stamped when it began.
      scene.settings.sustain_minutes = 0;
      scene.below_since = None;
      assert!(matches!(scene.decide_at(10_000), Decision::Buy { .. }));
   }

   #[test]
   fn accounts_already_in_the_pools_are_not_bought_twice() {
      let mut scene = Scene::new();
      // 240 verified and 450 just imported: under the threshold for now,
      // and nothing to buy.
      scene.capacity = pools(240, 0, 450);
      assert_eq!(scene.decide(), Decision::Hold(Hold::Covered));
      // The same holds for verified accounts sitting out a cooldown.
      scene.capacity = pools(240, 450, 0);
      assert_eq!(scene.decide(), Decision::Hold(Hold::Covered));
      // One short of the target is a shortfall again, and is rounded up to
      // an order worth placing.
      scene.capacity = pools(240, 0, 449);
      assert_eq!(bought(&scene.decide()), (25, 25));
   }

   #[test]
   fn an_import_still_joining_the_pool_holds_the_next_order() {
      let mut scene = Scene::new();
      scene.pool_synced = false;
      assert_eq!(scene.decide(), Decision::Hold(Hold::Syncing));
   }

   #[test]
   fn one_round_of_orders_per_cooldown() {
      let mut scene = Scene::new();
      scene.last_order_at = Some(9_900);
      assert_eq!(
         scene.decide_at(10_000),
         Decision::Hold(Hold::Cooldown {
            remaining_seconds: 200,
         })
      );
      assert!(matches!(scene.decide_at(10_200), Decision::Buy { .. }));
   }

   #[test]
   fn a_seller_that_keeps_refusing_is_asked_less_often() {
      let settings = Settings::default();
      assert_eq!(cooldown_seconds(&settings, 0), 300);
      assert_eq!(cooldown_seconds(&settings, 1), 600);
      assert_eq!(cooldown_seconds(&settings, 3), 2_400);
      // Six hours at most, however long the streak.
      assert_eq!(cooldown_seconds(&settings, 6), 19_200);
      assert_eq!(cooldown_seconds(&settings, 7), 19_200);
      assert_eq!(cooldown_seconds(&settings, u32::MAX), 19_200);
      let slow = Settings {
         cooldown_minutes: 120,
         ..Settings::default()
      };
      assert_eq!(cooldown_seconds(&slow, 0), 7_200);
      assert_eq!(cooldown_seconds(&slow, 5), 21_600);
      // A cooldown set longer than six hours is never shortened.
      let slower = Settings {
         cooldown_minutes: 1440,
         ..Settings::default()
      };
      assert_eq!(cooldown_seconds(&slower, 4), 86_400);

      let mut scene = Scene::new();
      scene.last_order_at = Some(9_900);
      scene.failed_streak = 2;
      assert_eq!(
         scene.decide_at(10_500),
         Decision::Hold(Hold::Cooldown {
            remaining_seconds: 600,
         })
      );
   }

   #[test]
   fn without_word_from_the_seller_nothing_is_ordered() {
      let mut scene = Scene::new();
      scene.market = None;
      assert_eq!(scene.decide(), Decision::Hold(Hold::SellerUnknown));
   }

   #[test]
   fn microsoft_mailboxes_are_never_bought() {
      let mut scene = Scene::new();
      // The stock list as the seller sent it with X sold out.
      scene.market = Some(market(32.8, vec![
         line(
            "email",
            "Hotmail Graph | Short Lived (1-5 Hours)",
            0.0048,
            290,
         ),
         line(
            "email",
            "Outlook Trusted-IMAP/POP | Long Lived (3-6+ Months)",
            0.018,
            77,
         ),
      ]));
      assert_eq!(scene.decide(), Decision::Hold(Hold::NoStock));
      assert_eq!(scene.market.as_ref().unwrap().x_accounts(), 0);
      // Not even with every platform ticked and the mailboxes marked proven.
      let mailbox = line(
         "email",
         "Hotmail Graph | Short Lived (1-5 Hours)",
         0.0048,
         290,
      );
      scene.verdicts = proven(&[&mailbox]);
      scene.settings.platforms.push("email".to_owned());
      assert_eq!(scene.decide(), Decision::Hold(Hold::NoStock));
   }

   #[test]
   fn the_cheapest_allowed_line_is_bought() {
      let mut scene = Scene::new();
      let dear = line("web", "aged", 0.04, 900);
      let cheap = line("ios", "v2", 0.015, 300);
      let over = line("android", "premium", 0.20, 900);
      scene.verdicts = proven(&[&dear, &cheap, &over]);
      scene.market = Some(market(32.8, vec![dear, cheap, over]));
      let Decision::Buy { order, want } = scene.decide() else {
         panic!("expected an order")
      };
      assert_eq!(want, 268);
      assert_eq!(order.line.key.platform, "ios");
      assert_eq!(order.quantity, 268);

      // With iOS unticked the next cheapest allowed line is taken.
      scene.settings.platforms = vec!["web".to_owned(), "android".to_owned()];
      let Decision::Buy { order, .. } = scene.decide() else {
         panic!("expected an order")
      };
      assert_eq!(order.line.key.format_label, "aged");
   }

   #[test]
   fn an_order_is_cut_to_the_stock_the_cap_and_the_money() {
      let mut scene = Scene::new();
      let stock = line("web", "v2", 0.02, 100);
      scene.verdicts = proven(&[&stock]);
      scene.market = Some(market(32.8, vec![stock]));
      // Only 100 in stock.
      assert_eq!(bought(&scene.decide()), (100, 268));

      let mut scene = Scene::new();
      scene.settings.max_order = 150;
      assert_eq!(bought(&scene.decide()), (150, 268));

      // $20 a day, $18 of it spent: a hundred accounts at two cents.
      let mut scene = Scene::new();
      scene.spent_day_usd = 18.0;
      assert_eq!(bought(&scene.decide()), (100, 268));

      // $3 in the wallet with $1 kept back.
      let mut scene = Scene::new();
      scene.market.as_mut().unwrap().balance_usd = 3.0;
      scene.settings.reserve_usd = 1.0;
      assert_eq!(bought(&scene.decide()), (100, 268));

      // The seller's own largest order.
      let mut scene = Scene::new();
      scene.market.as_mut().unwrap().limits.max_quantity = 40;
      assert_eq!(bought(&scene.decide()), (40, 268));
   }

   #[test]
   fn the_reason_nothing_can_be_bought_is_named() {
      let mut scene = Scene::new();
      scene.market.as_mut().unwrap().stock.clear();
      assert_eq!(scene.decide(), Decision::Hold(Hold::NoStock));

      let mut scene = Scene::new();
      scene.settings.platforms = vec!["ios".to_owned()];
      assert_eq!(
         scene.decide(),
         Decision::Hold(Hold::Filtered { in_stock: 500 })
      );

      let mut scene = Scene::new();
      scene.settings.product_filter = "cookies".to_owned();
      assert_eq!(
         scene.decide(),
         Decision::Hold(Hold::Filtered { in_stock: 500 })
      );

      let mut scene = Scene::new();
      scene.settings.max_unit_price_usd = 0.01;
      assert_eq!(
         scene.decide(),
         Decision::Hold(Hold::PriceTooHigh { cheapest_usd: 0.02 })
      );

      let mut scene = Scene::new();
      for verdict in scene.verdicts.values_mut() {
         *verdict = Verdict::Blocked;
      }
      assert_eq!(scene.decide(), Decision::Hold(Hold::Blocked));

      let mut scene = Scene::new();
      scene.spent_day_usd = 20.0;
      assert_eq!(
         scene.decide(),
         Decision::Hold(Hold::BudgetSpent { spent_usd: 20.0 })
      );

      let mut scene = Scene::new();
      scene.market.as_mut().unwrap().balance_usd = 0.01;
      assert_eq!(
         scene.decide(),
         Decision::Hold(Hold::BalanceLow { balance_usd: 0.01 })
      );

      // The seller will not sell fewer than ten, and only six are left.
      let mut scene = Scene::new();
      let market = scene.market.as_mut().unwrap();
      market.limits.min_quantity = 10;
      market.stock[0].available = 6;
      assert_eq!(scene.decide(), Decision::Hold(Hold::NoStock));
   }

   #[test]
   fn a_product_never_delivered_gets_a_small_first_order() {
      let mut scene = Scene::new();
      scene.verdicts.clear();
      let Decision::Buy { order, want } = scene.decide() else {
         panic!("expected an order")
      };
      assert!(order.trial);
      assert_eq!(order.quantity, 10);
      assert_eq!(want, 268);

      // Proven by that delivery, the rest of the round is ordered in full.
      let market = scene.market.clone().unwrap();
      let verdicts = proven(&[&market.stock[0]]);
      let rest = next_order(258, &scene.settings, &market, &verdicts, 0.2).unwrap();
      assert!(!rest.trial);
      assert_eq!(rest.quantity, 258);
   }

   #[test]
   fn a_blocked_line_is_passed_over_for_the_next_one() {
      let mut scene = Scene::new();
      let junk = line("web", "login-pass only", 0.005, 900);
      let good = line("web", "v2", 0.02, 500);
      scene.verdicts = proven(&[&good]);
      scene.verdicts.insert(junk.key.clone(), Verdict::Blocked);
      scene.market = Some(market(32.8, vec![junk, good]));
      let Decision::Buy { order, .. } = scene.decide() else {
         panic!("expected an order")
      };
      assert_eq!(order.line.key.format_label, "v2");
   }

   #[test]
   fn a_line_too_dear_for_the_money_left_gives_way_to_nothing_dearer() {
      // Half a cent left in the budget buys nothing at two cents.
      let mut scene = Scene::new();
      scene.spent_day_usd = 19.995;
      assert!(matches!(
         scene.decide(),
         Decision::Hold(Hold::BudgetSpent { .. })
      ));
   }

   #[test]
   fn three_percent_goes_public_and_the_rest_to_search_pass() {
      // The split the operator asked for: 3 of 100, 97 to paying customers.
      assert_eq!(public_quota(100, 3.0, 0.0), (3, 0.0));
      let (quota, carry) = public_quota(250, 3.0, 0.0);
      assert_eq!(quota, 7);
      assert!((carry - 0.5).abs() < 1.0e-9);
      // The half account carried over lands in the next delivery.
      let (quota, carry) = public_quota(250, 3.0, carry);
      assert_eq!(quota, 8);
      assert!(carry.abs() < 1.0e-9);
   }

   #[test]
   fn small_deliveries_still_add_up_to_the_share() {
      // Ten accounts at a time is a third of an account each: the public
      // pool gets one in every fourth delivery, 30 of 1000 in all.
      let mut carry = 0.0;
      let mut public = 0;
      let mut handed = Vec::new();
      for _ in 0..100 {
         let (quota, next) = public_quota(10, 3.0, carry);
         carry = next;
         public += quota;
         handed.push(quota);
      }
      assert_eq!(public, 30);
      assert_eq!(&handed[..8], [0, 0, 0, 1, 0, 0, 1, 0]);

      // Odd sizes drift by less than one account over any run.
      let mut carry = 0.0;
      let mut public = 0;
      let mut total = 0;
      for size in [1, 7, 33, 268, 10, 499, 2, 180] {
         let (quota, next) = public_quota(size, 3.0, carry);
         assert!(quota <= size);
         carry = next;
         public += quota;
         total += size;
         let owed = total as f64 * 0.03;
         assert!((owed - public as f64 - carry).abs() < 1.0e-6);
         assert!((0.0..1.0).contains(&carry));
      }
   }

   #[test]
   fn the_share_is_clamped_and_never_exceeds_the_delivery() {
      assert_eq!(public_quota(40, 0.0, 0.0), (0, 0.0));
      assert_eq!(public_quota(40, 100.0, 0.0), (40, 0.0));
      assert_eq!(public_quota(40, 250.0, 0.0), (40, 0.0));
      assert_eq!(public_quota(40, f64::NAN, f64::NAN), (0, 0.0));
      assert_eq!(public_quota(0, 3.0, 0.4).0, 0);
      // More owed than was delivered: the delivery goes public, and what is
      // left over is never a whole account or more.
      let (quota, carry) = public_quota(1, 100.0, 0.9);
      assert_eq!(quota, 1);
      assert!((carry - 0.9).abs() < 1.0e-9);
      let (quota, carry) = public_quota(2, 100.0, 0.9);
      assert_eq!(quota, 2);
      assert!((0.0..1.0).contains(&carry));
   }

   #[test]
   fn the_public_lines_are_spread_through_the_delivery_and_always_the_same() {
      let chosen: Vec<usize> = (0..100).filter(|&index| is_public(index, 100, 3)).collect();
      assert_eq!(chosen, [33, 66, 99]);
      for (lines, quota) in [(1, 1), (10, 0), (10, 10), (7, 3), (268, 8), (5000, 150)] {
         let count = (0..lines)
            .filter(|&index| is_public(index, lines, quota))
            .count();
         assert_eq!(count, quota, "{quota} of {lines}");
      }
      assert!(!is_public(0, 0, 3));
      assert!(!is_public(12, 10, 3));

      let text = "\u{feff}a:1\r\n\r\n  b:2  \nc:3\n\nd:4\n";
      let lines = delivery_lines(text);
      assert_eq!(lines, ["a:1", "b:2", "c:3", "d:4"]);
      let (public, pass) = split_delivery(&lines, 1);
      assert_eq!(public, "d:4\n");
      assert_eq!(pass, "a:1\nb:2\nc:3\n");
      // Split again, every line lands where it did.
      assert_eq!(split_delivery(&lines, 1), (public, pass));
   }
}
