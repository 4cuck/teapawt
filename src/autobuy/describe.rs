//! The buyer's state in words, for the dashboard and the log.
//!
//! Every reason an order is not placed gets a sentence here that says what
//! was seen and what happens next, so "why is it not buying" is answered on
//! the page instead of in the source.

use super::{
   Tone,
   ledger::{
      Order,
      Stage,
   },
   plan::{
      self,
      Decision,
      Hold,
   },
   settings::{
      Destination,
      Settings,
   },
};
use crate::{
   api::auth::{
      SearchCapacity,
      ViewCleanCapacity,
   },
   utils::formatters::format_with_commas,
};

/// `1,407` for 1406.6.
#[must_use]
pub fn whole(value: f64) -> String {
   if !value.is_finite() {
      return "0".to_owned();
   }
   format_with_commas(value.round() as i64)
}

/// `$5.36`.
#[must_use]
pub fn money(value: f64) -> String {
   if !value.is_finite() {
      return "$0.00".to_owned();
   }
   let cents = (value.abs() * 100.0).round() as i64;
   format!(
      "{}${}.{:02}",
      if value < 0.0 && cents != 0 { "-" } else { "" },
      format_with_commas(cents / 100),
      cents % 100
   )
}

/// A unit price: `$0.02`, `$0.0048`. Two decimals at least, more when the
/// price needs them.
#[must_use]
pub fn price(value: f64) -> String {
   if !value.is_finite() {
      return "$0.00".to_owned();
   }
   let mut text = format!("{value:.5}");
   while text.ends_with('0')
      && text
         .split('.')
         .nth(1)
         .is_some_and(|fraction| fraction.len() > 2)
   {
      text.pop();
   }
   format!("${text}")
}

/// `45 s`, `3 min`, `2 h 5 min`.
#[must_use]
pub fn span(seconds: i64) -> String {
   let seconds = seconds.max(0);
   if seconds < 60 {
      return format!("{seconds} s");
   }
   // Rounded up, so "next round in 1 min" is never already past.
   let minutes = (seconds + 59) / 60;
   if minutes < 60 {
      return format!("{minutes} min");
   }
   let (hours, minutes) = (minutes / 60, minutes % 60);
   if minutes == 0 {
      format!("{hours} h")
   } else {
      format!("{hours} h {minutes} min")
   }
}

fn plural(count: u64, one: &str, many: &str) -> String {
   format!(
      "{} {}",
      format_with_commas(i64::try_from(count).unwrap_or(i64::MAX)),
      if count == 1 { one } else { many }
   )
}

/// An order that keeps everything else from being bought.
#[must_use]
pub fn blocker(order: &Order) -> (Tone, String, String) {
   if order.stage == Stage::Review {
      (
         Tone::Bad,
         "Needs a look".to_owned(),
         format!(
            "Order #{} needs a look before anything else is bought. {}",
            order.id, order.note
         ),
      )
   } else {
      (
         Tone::Warn,
         "Order in progress".to_owned(),
         format!(
            "Order #{} for {} is not finished, and nothing else is bought until it is. {}",
            order.id,
            plural(u64::from(order.quantity), "account", "accounts"),
            order.note
         ),
      )
   }
}

/// Why a round of orders stopped, as the end of a sentence.
#[must_use]
pub fn shortage(hold: &Hold, settings: &Settings) -> String {
   match hold {
      Hold::NoStock => "the seller has no more X accounts in stock".to_owned(),
      Hold::Filtered { .. } => {
         "what is left in stock is not on a platform or in a format the settings allow".to_owned()
      },
      Hold::PriceTooHigh { cheapest_usd } => {
         format!(
            "what is left in stock costs {} each, over the {} cap",
            price(*cheapest_usd),
            price(settings.max_unit_price_usd)
         )
      },
      Hold::Blocked => "what is left in stock is a product that did not import".to_owned(),
      Hold::BudgetSpent { .. } => {
         format!(
            "the {} daily budget is spent",
            money(settings.daily_budget_usd)
         )
      },
      Hold::BalanceLow { balance_usd } => {
         format!("the wallet is down to {}", money(*balance_usd))
      },
      // The rest are not reasons a round already under way can meet.
      _ => "nothing more could be bought".to_owned(),
   }
}

/// One decision as a tone, a short state and a sentence. `lagging` is how
/// many imported accounts have not joined the live pool, when that is known.
#[must_use]
pub fn decision(
   decision: &Decision,
   settings: &Settings,
   capacity: SearchCapacity,
   view_capacity: ViewCleanCapacity,
   lagging: Option<u64>,
   seller_error: Option<&str>,
) -> (Tone, String, String) {
   let ceiling = whole(capacity.calls_per_minute());
   let threshold = format_with_commas(i64::from(settings.threshold_per_minute));
   let target = format_with_commas(i64::from(settings.target_per_minute));
   let short = plan::shortfall(settings, capacity, view_capacity);
   let (under, healthy_msg, target_label) = match settings.destination {
      Destination::Search => (
         format!("The search budget ceiling is {ceiling}/min, under the {threshold}/min threshold"),
         format!(
            "The search budget ceiling is {ceiling}/min, at or over the {threshold}/min \
             threshold. Nothing to buy."
         ),
         format!("the {target}/min target"),
      ),
      Destination::View => {
         let held = format_with_commas(view_capacity.total() as i64);
         let pub_clean = format_with_commas(view_capacity.public_ready as i64);
         let pass_clean = format_with_commas(view_capacity.pass_ready as i64);
         let v_thresh = format_with_commas(i64::from(settings.view_threshold_accounts));
         let v_target = format_with_commas(i64::from(settings.view_target_accounts));
         (
            format!(
               "The view-clean pools hold {held} clean accounts ({pub_clean} view-clean · \
                {pass_clean} view-pass), under the {v_thresh} threshold"
            ),
            format!(
               "The view-clean pools hold {held} clean accounts ({pub_clean} view-clean · \
                {pass_clean} view-pass), at or over the {v_thresh} threshold. Nothing to buy."
            ),
            format!("the {v_target}-account target"),
         )
      },
   };

   let (tone, state, text) = match decision {
      Decision::Buy { order, want } => {
         (
            Tone::Warn,
            "Ready to buy",
            format!(
               "{under}. {} would be bought now, starting with {} of {} / {} at {} each.",
               plural(u64::from(*want), "account", "accounts"),
               order.quantity,
               order.line.key.platform,
               order.line.key.format_label,
               price(order.line.unit_price)
            ),
         )
      },
      Decision::Hold(hold) => {
         match hold {
            Hold::Healthy => (Tone::Ok, "Healthy", healthy_msg),
            Hold::Sustaining {
               below_seconds,
               needed_seconds,
            } => {
               (
                  Tone::Warn,
                  "Below threshold",
                  format!(
                     "{under}. It has been for {}; an order follows once it has been for {}.",
                     span(*below_seconds),
                     span(*needed_seconds)
                  ),
               )
            },
            Hold::Covered => {
               let waiting = capacity.public.unverified + capacity.pass.unverified;
               let resting = capacity.public.recovering + capacity.pass.recovering;
               (
                  Tone::Warn,
                  "Waiting on the pools",
                  format!(
                     "{under}, but the search pools already hold {} — {} waiting to be verified, \
                      {} sitting out a cooldown. That is enough for the {target}/min target, so \
                      nothing is bought twice.",
                     plural(capacity.owned() as u64, "account", "accounts"),
                     format_with_commas(waiting as i64),
                     format_with_commas(resting as i64)
                  ),
               )
            },
            Hold::Syncing => {
               (Tone::Warn, "Importing", match lagging {
                  Some(count) => {
                     format!(
                        "{under}. {} imported are still joining the live pool; the next order \
                         waits until they are counted.",
                        plural(count, "account", "accounts")
                     )
                  },
                  None => {
                     format!(
                        "{under}. The account database did not answer, so it is not known what \
                         the pools hold. Nothing is bought until it does."
                     )
                  },
               })
            },
            Hold::Cooldown { remaining_seconds } => {
               (
                  Tone::Warn,
                  "Cooling down",
                  format!(
                     "{under}, and the pools are {} short of {target_label}. The next \
                      round of orders can start in {}.",
                     plural(u64::from(short), "account", "accounts"),
                     span(*remaining_seconds)
                  ),
               )
            },
            Hold::SellerUnknown => {
               (
                  Tone::Bad,
                  "Seller unreachable",
                  format!(
                     "{under}, and the seller did not answer ({}). Nothing is bought until it \
                      does.",
                     seller_error.unwrap_or("no answer yet")
                  ),
               )
            },
            Hold::NoStock => {
               (
                  Tone::Warn,
                  "Waiting for stock",
                  format!(
                     "{under}. The pools are {} short of {target_label} and the seller \
                      has no X accounts in stock. An order goes out as soon as it does.",
                     plural(u64::from(short), "account", "accounts")
                  ),
               )
            },
            Hold::Filtered { in_stock } => {
               (
                  Tone::Warn,
                  "Stock filtered out",
                  format!(
                     "{under}. The seller has {} in stock, none on a platform or in a format the \
                      settings allow.",
                     plural(*in_stock, "X account", "X accounts")
                  ),
               )
            },
            Hold::PriceTooHigh { cheapest_usd } => {
               (
                  Tone::Warn,
                  "Over the price cap",
                  format!(
                     "{under}. The cheapest X accounts in stock cost {} each, over the {} cap.",
                     price(*cheapest_usd),
                     price(settings.max_unit_price_usd)
                  ),
               )
            },
            Hold::Blocked => {
               (
                  Tone::Warn,
                  "Stock blocked",
                  format!(
                     "{under}. The only X accounts in stock are a product whose last delivery did \
                      not import. Allow it again below to try it once more."
                  ),
               )
            },
            Hold::BudgetSpent { spent_usd } => {
               (
                  Tone::Warn,
                  "Daily budget spent",
                  format!(
                     "{under}. {} of the {} daily budget is spent or committed in the last 24 \
                      hours, which leaves too little for an order.",
                     money(*spent_usd),
                     money(settings.daily_budget_usd)
                  ),
               )
            },
            Hold::BalanceLow { balance_usd } => {
               (
                  Tone::Bad,
                  "Wallet too low",
                  format!(
                     "{under}. The wallet holds {}{}, too little for an order. Top it up to keep \
                      buying.",
                     money(*balance_usd),
                     if settings.reserve_usd > 0.0 {
                        format!(" with {} kept back", money(settings.reserve_usd))
                     } else {
                        String::new()
                     }
                  ),
               )
            },
         }
      },
   };
   if settings.enabled {
      (tone, state.to_owned(), text)
   } else {
      // Off, it only says what it sees.
      (
         Tone::Idle,
         "Off".to_owned(),
         format!("Auto-buy is off. {text}"),
      )
   }
}

#[cfg(test)]
mod tests {
   use std::collections::HashMap;

   use super::*;
   use crate::{
      api::auth::SearchPoolCapacity,
      autobuy::{
         ledger::{
            NewOrder,
            Trigger,
         },
         plan::{
            Limits,
            LineKey,
            Market,
            Reading,
            StockLine,
            Verdict,
         },
      },
   };

   #[test]
   fn figures_read_as_an_operator_writes_them() {
      assert_eq!(whole(1406.6), "1,407");
      assert_eq!(whole(f64::NAN), "0");
      assert_eq!(money(5.36), "$5.36");
      assert_eq!(money(32.8), "$32.80");
      assert_eq!(money(1234.5), "$1,234.50");
      assert_eq!(money(0.004), "$0.00");
      assert_eq!(money(-2.0), "-$2.00");
      assert_eq!(price(0.02), "$0.02");
      assert_eq!(price(0.0048), "$0.0048");
      assert_eq!(price(0.012), "$0.012");
      assert_eq!(price(1.0), "$1.00");
      assert_eq!(span(0), "0 s");
      assert_eq!(span(45), "45 s");
      assert_eq!(span(60), "1 min");
      assert_eq!(span(61), "2 min");
      assert_eq!(span(3600), "1 h");
      assert_eq!(span(7_500), "2 h 5 min");
      assert_eq!(span(-5), "0 s");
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

   /// What the dashboard says for `capacity` and `market`, decided as the
   /// engine decides it.
   fn said(
      settings: &Settings,
      capacity: SearchCapacity,
      market: Option<&Market>,
   ) -> (Tone, String, String) {
      let verdicts: HashMap<LineKey, Verdict> = market
         .into_iter()
         .flat_map(|market| &market.stock)
         .map(|line| (line.key.clone(), Verdict::Proven))
         .collect();
      let reading = Reading {
         now: 10_000,
         settings,
         capacity,
         view_capacity: ViewCleanCapacity::default(),
         below_since: Some(0),
         last_order_at: None,
         cooldown_seconds: 300,
         spent_day_usd: 0.0,
         pool_synced: true,
         market,
         verdicts: &verdicts,
      };
      decision(
         &plan::decide(&reading),
         settings,
         capacity,
         ViewCleanCapacity::default(),
         Some(0),
         Some("could not connect"),
      )
   }

   fn stock(lines: Vec<StockLine>) -> Market {
      Market {
         balance_usd: 32.8,
         stock:       lines,
         limits:      Limits {
            min_quantity: 1,
            max_quantity: 5000,
         },
      }
   }

   fn x_line(available: u32) -> StockLine {
      StockLine {
         key: LineKey::new("web", "v2", "login:pass:auth_token:ct0"),
         unit_price: 0.02,
         price_json: serde_json::Number::from_f64(0.02).unwrap(),
         available,
      }
   }

   #[test]
   fn each_state_says_what_was_seen_and_what_happens_next() {
      let settings = Settings::default();
      let sold_out = stock(Vec::new());

      let (tone, state, text) = said(&settings, pools(700, 0, 0), Some(&sold_out));
      assert_eq!((tone, state.as_str()), (Tone::Ok, "Healthy"));
      assert!(text.contains("2,333/min"), "{text}");

      // The pools as they stood with X sold out.
      let (tone, state, text) = said(&settings, pools(240, 0, 182), Some(&sold_out));
      assert_eq!((tone, state.as_str()), (Tone::Warn, "Waiting for stock"));
      assert!(
         text.contains("800/min, under the 2,000/min threshold"),
         "{text}"
      );
      assert!(
         text.contains("268 accounts short of the 2,300/min target"),
         "{text}"
      );

      let (tone, state, text) = said(&settings, pools(240, 30, 450), Some(&sold_out));
      assert_eq!((tone, state.as_str()), (Tone::Warn, "Waiting on the pools"));
      assert!(text.contains("720 accounts"), "{text}");
      assert!(
         text.contains("450 waiting to be verified, 30 sitting out a cooldown"),
         "{text}"
      );

      let (tone, state, text) = said(&settings, pools(240, 0, 182), None);
      assert_eq!((tone, state.as_str()), (Tone::Bad, "Seller unreachable"));
      assert!(text.contains("could not connect"), "{text}");

      let poor = Market {
         balance_usd: 0.01,
         ..stock(vec![x_line(500)])
      };
      let (tone, state, text) = said(&settings, pools(240, 0, 182), Some(&poor));
      assert_eq!((tone, state.as_str()), (Tone::Bad, "Wallet too low"));
      assert!(text.contains("$0.01"), "{text}");

      let dear = Settings {
         max_unit_price_usd: 0.01,
         ..Settings::default()
      };
      let (_, state, text) = said(&dear, pools(240, 0, 182), Some(&stock(vec![x_line(500)])));
      assert_eq!(state, "Over the price cap");
      assert!(text.contains("$0.02 each, over the $0.01 cap"), "{text}");
   }

   #[test]
   fn switched_off_it_says_what_it_would_do_and_does_not_do_it() {
      let off = Settings {
         enabled: false,
         ..Settings::default()
      };
      let market = stock(vec![x_line(500)]);
      let (tone, state, text) = said(&off, pools(240, 0, 182), Some(&market));
      assert_eq!((tone, state.as_str()), (Tone::Idle, "Off"));
      assert!(text.starts_with("Auto-buy is off. "), "{text}");
      assert!(text.contains("268 accounts would be bought now"), "{text}");
      assert!(text.contains("web / v2 at $0.02 each"), "{text}");

      let (tone, state, text) = said(&off, pools(700, 0, 0), Some(&market));
      assert_eq!((tone, state.as_str()), (Tone::Idle, "Off"));
      assert!(text.contains("Nothing to buy"), "{text}");
   }

   #[test]
   fn an_unfinished_order_is_named_as_what_holds_everything_else() {
      let mut order = NewOrder {
         now:             1_000,
         trigger:         Trigger::Auto,
         destination:     Destination::Search,
         trial:           false,
         line:            LineKey::new("web", "v2", "x"),
         unit_price_usd:  0.02,
         quantity:        268,
         idempotency_key: "tp-1".to_owned(),
         request_body:    "{}".to_owned(),
      }
      .into_order(41);
      order.note = "Paid. Waiting for the seller to deliver (status PAID).".to_owned();
      let (tone, state, text) = blocker(&order);
      assert_eq!((tone, state.as_str()), (Tone::Warn, "Order in progress"));
      assert!(
         text.contains("Order #41 for 268 accounts is not finished"),
         "{text}"
      );

      order.stage = Stage::Review;
      let (tone, state, text) = blocker(&order);
      assert_eq!((tone, state.as_str()), (Tone::Bad, "Needs a look"));
      assert!(text.starts_with("Order #41 needs a look"), "{text}");

      assert_eq!(
         shortage(&Hold::BudgetSpent { spent_usd: 20.0 }, &Settings::default()),
         "the $20.00 daily budget is spent"
      );
   }
}
