//! Search Boost is sold in packs, not additional logins. Each pack has its
//! own expiry, measured only while the underlying pass is paid up.

use tokio_postgres::Client;

use super::{
   Allowances,
   Index,
   SearchLimits,
   SearchOverride,
};
use crate::{
   donations,
   passes::{
      BOOST_DAYS,
      DAY,
      PassError,
   },
};

// Even at the largest supported increment, 16 packs fit in the custom
// quota window. Keep the pass_orders.boost_packs constraint in sync.
pub const MAX_PACKS: usize = 16;
pub const MAX_BUYERS: usize = 100_000;

/// The latest expiry stays in the original boost_until column. Older passes
/// and invoices therefore still represent exactly one pack, without a data
/// migration. Other slot end times are stored in boost_ends.
#[derive(Default)]
pub struct Boosts(Vec<i64>);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BoostStatus {
   pub packs:        usize,
   pub expiring:     usize,
   pub next_seconds: i64,
}

impl Boosts {
   pub fn from_db(until: i64, mut others: Vec<i64>) -> Self {
      if until > 0 {
         others.push(until);
      }
      others.sort_unstable();
      Self(others)
   }

   /// Use min(now, paid_until) to show frozen time on a lapsed pass.
   pub fn status(&self, at: i64) -> BoostStatus {
      let active = &self.0[self.0.partition_point(|&end| end <= at)..];
      let Some(&first) = active.first() else {
         return BoostStatus::default();
      };
      BoostStatus {
         packs:        active.len(),
         expiring:     active.partition_point(|&end| end == first),
         next_seconds: first - at,
      }
   }

   /// Normally every purchased pack starts now. If two separately paid
   /// checkouts arrive out of order and exhaust the available slots, extend
   /// the first slot to finish. Never drop paid time or exceed the cap.
   pub fn credit(mut self, at: i64, packs: usize, slots: usize) -> (i64, Vec<i64>) {
      self.0.retain(|&end| end > at);
      for _ in 0..packs {
         if self.0.len() < slots {
            self.0.push(at + BOOST_DAYS * DAY);
         } else {
            self.0[0] += BOOST_DAYS * DAY;
         }
         self.0.sort_unstable();
      }
      (
         self.0.pop().expect("a boost grants at least one pack"),
         self.0,
      )
   }
}

#[derive(Clone, Copy)]
pub struct Market {
   pub settings: SearchLimits,
   /// Unique paid accounts with a running boost, not sessions, pending
   /// invoices, pack count or admin-issued quota overrides.
   pub buyers:   usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quote {
   pub packs: usize,
   pub cents: i64,
   pub total: Allowances,
   owner:     i64,
   owned:     usize,
   increment: Allowances,
}

impl Quote {
   /// A stale-form check, not authority to set the price or choose an owner.
   /// Only an exact match to a newly computed server offer is accepted.
   pub fn offer(self) -> String {
      format!(
         "{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
         self.owner,
         self.owned,
         self.packs,
         self.cents,
         self.total.api.minute,
         self.total.api.hour,
         self.increment.api.minute,
         self.increment.api.hour,
         self.total.browser.minute,
         self.total.browser.hour,
         self.increment.browser.minute,
         self.increment.browser.hour
      )
   }
}

impl Market {
   pub const INTRO_PERCENT: i64 = 95;

   /// Reduce the introductory discount linearly as demand grows. Round once
   /// to the nearest cent, respecting the providers' minimum. A zero threshold
   /// turns off demand pricing, not checkout.
   pub fn unit_cents(self) -> i64 {
      let full = self.settings.boost_price_cents;
      let threshold = self.settings.full_price_at;
      if self.buyers >= threshold {
         return full;
      }
      let denominator = 100 * threshold as i64;
      let numerator =
         Self::INTRO_PERCENT * threshold as i64 + (100 - Self::INTRO_PERCENT) * self.buyers as i64;
      ((full * numerator + denominator / 2) / denominator).max(donations::MIN_CENTS)
   }

   pub fn quotes(self, owner: i64, owned: usize) -> impl Iterator<Item = Quote> {
      let unit = self.unit_cents();
      let room = self.settings.max_packs.saturating_sub(owned);
      (1..=room)
         .take_while(move |&packs| {
            self.settings.sell_boost && unit * packs as i64 <= donations::MAX_CENTS
         })
         .map(move |packs| {
            Quote {
               packs,
               cents: unit * packs as i64,
               total: self.settings.rates(owned + packs),
               owner,
               owned,
               increment: self.settings.increment(),
            }
         })
   }
}

impl Index {
   pub(super) fn market(&self, fallback: SearchLimits, at: i64) -> Market {
      Market {
         settings: self.saved_limits.unwrap_or(fallback),
         buyers:   self
            .boosts
            .iter()
            .filter(|(id, boosts)| self.active(**id, at) && boosts.status(at).packs > 0)
            .count(),
      }
   }
}

/// Recheck the offer under the pass store's write lock. Use one committed
/// snapshot for the customer, policy and demand, including payments that
/// committed just before a pass-index reload. No provider call happens here.
pub async fn match_offer(
   db: &Client,
   fallback: SearchLimits,
   owner: i64,
   offer: &str,
   at: i64,
) -> Result<Option<Quote>, PassError> {
   let Some(row) = db
      .query_opt(
         "SELECT boost_until, boost_ends, search_override,
              (SELECT count(*) FROM pass_accounts WHERE paid_until > $2 AND boost_until > $2),
              (SELECT body FROM pass_search_limits WHERE id = 1)
       FROM pass_accounts WHERE id = $1 AND paid_until > $2",
         &[&owner, &at],
      )
      .await?
   else {
      return Ok(None);
   };
   if let Some(body) = row.get::<_, Option<serde_json::Value>>(2)
      && serde_json::from_value::<SearchOverride>(body)
         .ok()
         .is_none_or(|rule| rule.current(at))
   {
      return Ok(None);
   }
   let settings = row
      .get::<_, Option<serde_json::Value>>(4)
      .map(|body| SearchLimits::from_saved(body, fallback))
      .transpose()?
      .unwrap_or(fallback);
   let market = Market {
      settings,
      buyers: row.get::<_, i64>(3) as usize,
   };
   let owned = Boosts::from_db(row.get(0), row.get(1)).status(at).packs;
   Ok(market
      .quotes(owner, owned)
      .find(|quote| quote.offer() == offer))
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::passes::limits::Rates;

   #[test]
   fn live_price_is_bounded_and_current_quotes_are_per_customer_and_quantity() {
      let mut market = Market {
         settings: SearchLimits::default(),
         buyers:   0,
      };
      assert_eq!(market.unit_cents(), 599);
      let first = market.quotes(1, 0).next().unwrap();
      assert_eq!(first.total.api, market.settings.boost);
      assert_eq!(first.total.browser, market.settings.browser_boost);
      let mut changed = market;
      changed.settings.browser_standard.minute -= 1;
      // Same totals with one pack, but a different increment.
      assert_ne!(first.offer(), changed.quotes(1, 0).next().unwrap().offer());
      assert_ne!(first.offer(), market.quotes(2, 0).next().unwrap().offer());
      assert_eq!(market.quotes(1, 0).count(), MAX_PACKS);
      for buyers in 1..=20 {
         let before = market.unit_cents();
         market.buyers = buyers;
         assert!(market.unit_cents() > before);
      }
      assert_eq!(market.unit_cents(), 630);
      assert_ne!(first.offer(), market.quotes(1, 0).next().unwrap().offer());
      market.buyers = usize::MAX;
      assert_eq!(market.unit_cents(), 630);
      let two = market.quotes(1, 1).nth(1).unwrap();
      assert_eq!(two.cents, 1260);
      assert_eq!(two.total.browser, Rates {
         minute: 240,
         hour:   960,
      });
      assert_eq!(two.total.api, Rates {
         minute: 120,
         hour:   480,
      });
      assert_eq!(market.quotes(1, MAX_PACKS).count(), 0);
      market.buyers = 0;
      market.settings.full_price_at = 0;
      assert_eq!(market.unit_cents(), 630);
      market.settings.boost_price_cents = donations::MAX_CENTS;
      assert_eq!(market.quotes(1, 0).count(), 1);
      market.settings.sell_boost = false;
      assert_eq!(market.quotes(1, 0).count(), 0);
   }

   #[test]
   fn packs_expire_independently_and_delayed_orders_preserve_paid_time() {
      let period = BOOST_DAYS * DAY;
      let legacy = Boosts::from_db(period, vec![]);
      let (last, others) = legacy.credit(DAY, 2, 3);
      let three = Boosts::from_db(last, others);
      assert_eq!(three.status(DAY), BoostStatus {
         packs:        3,
         expiring:     1,
         next_seconds: period - DAY,
      });
      assert_eq!(three.status(period).packs, 2);
      assert_eq!(three.status(period + DAY).packs, 0);
      let (last, others) = three.credit(2 * DAY, 1, 3);
      let full = Boosts::from_db(last, others);
      assert_eq!(full.status(2 * DAY).packs, 3);
      assert_eq!(full.status(period + DAY).packs, 1);
      assert_eq!(full.status(2 * period).packs, 0);
   }
}
