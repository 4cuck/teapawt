//! What the operator sets on `/admin/stats/autobuy`: when to buy, how much, at
//! what price, and where the accounts go.

use serde::{
   Deserialize,
   Serialize,
};

/// The seller's platforms that are X accounts. `email` is Microsoft mailboxes
/// and is never bought, whatever the settings say.
pub const X_PLATFORMS: [&str; 3] = ["web", "android", "ios"];

/// Longest product filter kept.
const FILTER_MAX_CHARS: usize = 120;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
   /// Off, the buyer still reads the wallet and the stock and says what it
   /// would do. It places no order.
   pub enabled:              bool,
   /// Buy when the search budget ceiling is under this, in calls a minute.
   pub threshold_per_minute: u32,
   /// Buy enough accounts to bring the ceiling up to this.
   pub target_per_minute:    u32,
   /// Minutes the ceiling has to stay under the threshold first.
   pub sustain_minutes:      u32,
   /// Minutes between one round of orders and the next.
   pub cooldown_minutes:     u32,
   /// Seconds between two looks at the pools, the wallet and the stock.
   pub check_seconds:        u32,
   /// The fewest accounts worth an order.
   pub min_order:            u32,
   /// The most accounts in one order.
   pub max_order:            u32,
   /// The most accounts in the first order of a product never bought before.
   pub trial_order:          u32,
   /// Stock dearer than this, a unit, is left alone.
   pub max_unit_price_usd:   f64,
   /// The most spent in any 24 hours.
   pub daily_budget_usd:     f64,
   /// Kept in the wallet: an order never takes the balance under this.
   pub reserve_usd:          f64,
   /// The dashboard warns once the balance is under this.
   pub low_balance_usd:      f64,
   /// Share of each delivery that goes to the public search pool. The rest
   /// goes to the search-pass pool.
   pub public_share_percent: f64,
   /// Which of [`X_PLATFORMS`] may be bought.
   pub platforms:            Vec<String>,
   /// When set, only stock whose format or parse type contains this.
   pub product_filter:       String,
}

impl Default for Settings {
   fn default() -> Self {
      Self {
         enabled:              true,
         threshold_per_minute: 2000,
         target_per_minute:    2300,
         sustain_minutes:      3,
         cooldown_minutes:     5,
         check_seconds:        60,
         min_order:            25,
         max_order:            500,
         trial_order:          10,
         max_unit_price_usd:   0.05,
         daily_budget_usd:     20.0,
         reserve_usd:          0.0,
         low_balance_usd:      5.0,
         public_share_percent: 3.0,
         platforms:            X_PLATFORMS.iter().map(|&name| name.to_owned()).collect(),
         product_filter:       String::new(),
      }
   }
}

/// The settings form as it is posted. Every field has to be there: one left
/// out would otherwise be put back to its default without a word.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsInput {
   pub enabled:              bool,
   pub threshold_per_minute: f64,
   pub target_per_minute:    f64,
   pub sustain_minutes:      f64,
   pub cooldown_minutes:     f64,
   pub check_seconds:        f64,
   pub min_order:            f64,
   pub max_order:            f64,
   pub trial_order:          f64,
   pub max_unit_price_usd:   f64,
   pub daily_budget_usd:     f64,
   pub reserve_usd:          f64,
   pub low_balance_usd:      f64,
   pub public_share_percent: f64,
   pub platforms:            Vec<String>,
   pub product_filter:       String,
}

/// A whole number the form sent, inside `low..=high`.
fn whole(value: f64, low: u32, high: u32, name: &str) -> Result<u32, String> {
   if !value.is_finite() || value.fract() != 0.0 {
      return Err(format!("{name} must be a whole number."));
   }
   if value < f64::from(low) || value > f64::from(high) {
      return Err(format!("{name} must be between {low} and {high}."));
   }
   // In range and whole, so the cast is exact.
   Ok(value as u32)
}

/// An amount the form sent, inside `low..=high`.
fn amount(value: f64, low: f64, high: f64, name: &str) -> Result<f64, String> {
   if !value.is_finite() || value < low || value > high {
      return Err(format!("{name} must be between {low} and {high}."));
   }
   Ok(value)
}

impl SettingsInput {
   /// The settings these values make, or the first thing wrong with them.
   pub fn validate(self) -> Result<Settings, String> {
      let threshold_per_minute = whole(
         self.threshold_per_minute,
         1,
         1_000_000,
         "The buy-below threshold",
      )?;
      let target_per_minute = whole(self.target_per_minute, 1, 1_000_000, "The refill target")?;
      if target_per_minute < threshold_per_minute {
         return Err("The refill target cannot be under the buy-below threshold.".to_owned());
      }
      let min_order = whole(self.min_order, 1, 5000, "The smallest order")?;
      let max_order = whole(self.max_order, 1, 5000, "The largest order")?;
      if max_order < min_order {
         return Err("The largest order cannot be under the smallest order.".to_owned());
      }
      let mut platforms = Vec::new();
      for name in X_PLATFORMS {
         if self.platforms.iter().any(|chosen| chosen == name) {
            platforms.push(name.to_owned());
         }
      }
      if let Some(unknown) = self
         .platforms
         .iter()
         .find(|chosen| !X_PLATFORMS.contains(&chosen.as_str()))
      {
         return Err(format!("{unknown:?} is not an X account platform."));
      }
      if platforms.is_empty() {
         return Err("Choose at least one platform to buy from.".to_owned());
      }
      let product_filter = self.product_filter.trim().to_owned();
      if product_filter.chars().count() > FILTER_MAX_CHARS
         || product_filter.chars().any(char::is_control)
      {
         return Err(format!(
            "The product filter must be plain text of at most {FILTER_MAX_CHARS} characters."
         ));
      }
      Ok(Settings {
         enabled: self.enabled,
         threshold_per_minute,
         target_per_minute,
         sustain_minutes: whole(self.sustain_minutes, 0, 1440, "The sustain time")?,
         cooldown_minutes: whole(self.cooldown_minutes, 1, 1440, "The cooldown")?,
         check_seconds: whole(self.check_seconds, 15, 3600, "The check interval")?,
         min_order,
         max_order,
         trial_order: whole(self.trial_order, 1, 1000, "The trial order")?,
         max_unit_price_usd: amount(
            self.max_unit_price_usd,
            0.0001,
            100.0,
            "The highest unit price",
         )?,
         daily_budget_usd: amount(self.daily_budget_usd, 0.0, 1_000_000.0, "The daily budget")?,
         reserve_usd: amount(self.reserve_usd, 0.0, 1_000_000.0, "The wallet reserve")?,
         low_balance_usd: amount(
            self.low_balance_usd,
            0.0,
            1_000_000.0,
            "The low-balance warning",
         )?,
         public_share_percent: amount(
            self.public_share_percent,
            0.0,
            100.0,
            "The public pool share",
         )?,
         platforms,
         product_filter,
      })
   }
}

impl Settings {
   /// The settings as stored, with anything out of range put back in range.
   ///
   /// A row written by an older build, or edited by hand, is read through
   /// this, so no value the buyer acts on is one the form would have refused.
   #[must_use]
   pub fn repaired(mut self) -> Self {
      let default = Self::default();
      let money = |value: f64, fallback: f64, high: f64| {
         if value.is_finite() && (0.0..=high).contains(&value) {
            value
         } else {
            fallback
         }
      };
      self.threshold_per_minute = self.threshold_per_minute.clamp(1, 1_000_000);
      self.target_per_minute = self
         .target_per_minute
         .clamp(self.threshold_per_minute, 1_000_000);
      self.sustain_minutes = self.sustain_minutes.min(1440);
      self.cooldown_minutes = self.cooldown_minutes.clamp(1, 1440);
      self.check_seconds = self.check_seconds.clamp(15, 3600);
      self.min_order = self.min_order.clamp(1, 5000);
      self.max_order = self.max_order.clamp(self.min_order, 5000);
      self.trial_order = self.trial_order.clamp(1, 1000);
      self.max_unit_price_usd = if self.max_unit_price_usd.is_finite()
         && (0.0001..=100.0).contains(&self.max_unit_price_usd)
      {
         self.max_unit_price_usd
      } else {
         default.max_unit_price_usd
      };
      self.daily_budget_usd = money(self.daily_budget_usd, default.daily_budget_usd, 1_000_000.0);
      self.reserve_usd = money(self.reserve_usd, default.reserve_usd, 1_000_000.0);
      self.low_balance_usd = money(self.low_balance_usd, default.low_balance_usd, 1_000_000.0);
      self.public_share_percent = money(
         self.public_share_percent,
         default.public_share_percent,
         100.0,
      );
      let chosen: Vec<String> = X_PLATFORMS
         .iter()
         .filter(|&&name| self.platforms.iter().any(|stored| stored == name))
         .map(|&name| name.to_owned())
         .collect();
      self.platforms = if chosen.is_empty() {
         default.platforms
      } else {
         chosen
      };
      self.product_filter = self
         .product_filter
         .trim()
         .chars()
         .filter(|char| !char.is_control())
         .take(FILTER_MAX_CHARS)
         .collect();
      self
   }

   /// Whether stock on `platform` may be bought at all.
   #[must_use]
   pub fn buys_platform(&self, platform: &str) -> bool {
      X_PLATFORMS.contains(&platform) && self.platforms.iter().any(|name| name == platform)
   }

   /// Whether the product filter lets this stock line through.
   #[must_use]
   pub fn filter_admits(&self, format_label: &str, parse_type: &str) -> bool {
      if self.product_filter.is_empty() {
         return true;
      }
      let wanted = self.product_filter.to_lowercase();
      format_label.to_lowercase().contains(&wanted) || parse_type.to_lowercase().contains(&wanted)
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn form() -> SettingsInput {
      SettingsInput {
         enabled:              true,
         threshold_per_minute: 2000.0,
         target_per_minute:    2300.0,
         sustain_minutes:      3.0,
         cooldown_minutes:     5.0,
         check_seconds:        60.0,
         min_order:            25.0,
         max_order:            500.0,
         trial_order:          10.0,
         max_unit_price_usd:   0.05,
         daily_budget_usd:     20.0,
         reserve_usd:          0.0,
         low_balance_usd:      5.0,
         public_share_percent: 3.0,
         platforms:            vec!["ios".to_owned(), "web".to_owned()],
         product_filter:       "  auth_token ".to_owned(),
      }
   }

   #[test]
   fn the_defaults_are_what_the_form_would_accept() {
      let defaults = Settings::default();
      assert!(defaults.enabled);
      assert_eq!(defaults.threshold_per_minute, 2000);
      assert!((defaults.public_share_percent - 3.0).abs() < f64::EPSILON);
      assert_eq!(defaults.clone().repaired(), defaults);
      // A stored row from before a field existed still loads.
      let partial: Settings = serde_json::from_str(r#"{"enabled":false}"#).unwrap();
      assert!(!partial.enabled);
      assert_eq!(partial.threshold_per_minute, 2000);
   }

   #[test]
   fn a_valid_form_is_kept_as_sent_with_platforms_in_a_fixed_order() {
      let settings = form().validate().unwrap();
      assert_eq!(settings.platforms, ["web", "ios"]);
      assert_eq!(settings.product_filter, "auth_token");
      assert!(settings.buys_platform("web"));
      assert!(!settings.buys_platform("android"));
      assert!(settings.filter_admits("v2", "login:pass:AUTH_TOKEN:ct0"));
      assert!(!settings.filter_admits("v2", "email_pass"));
   }

   #[test]
   fn email_is_never_a_platform_to_buy() {
      let mut input = form();
      input.platforms.push("email".to_owned());
      assert!(input.validate().unwrap_err().contains("email"));

      // Not through a stored row either.
      let stored = Settings {
         platforms: vec!["email".to_owned(), "web".to_owned()],
         ..Settings::default()
      }
      .repaired();
      assert_eq!(stored.platforms, ["web"]);
      assert!(!stored.buys_platform("email"));
      let only_email = Settings {
         platforms: vec!["email".to_owned()],
         ..Settings::default()
      };
      assert!(!only_email.buys_platform("email"));
   }

   #[test]
   fn a_form_with_a_bad_value_names_it_and_changes_nothing() {
      let cases: [(fn(&mut SettingsInput), &str); 9] = [
         (|input| input.threshold_per_minute = 0.0, "threshold"),
         (|input| input.threshold_per_minute = 12.5, "whole number"),
         (|input| input.target_per_minute = 1999.0, "refill target"),
         (|input| input.max_order = 10.0, "largest order"),
         (|input| input.check_seconds = 5.0, "check interval"),
         (|input| input.max_unit_price_usd = 0.0, "unit price"),
         (|input| input.daily_budget_usd = f64::NAN, "daily budget"),
         (
            |input| input.public_share_percent = 101.0,
            "public pool share",
         ),
         (|input| input.platforms.clear(), "at least one platform"),
      ];
      for (spoil, expected) in cases {
         let mut input = form();
         spoil(&mut input);
         let error = input.validate().unwrap_err();
         assert!(error.contains(expected), "{error}");
      }
   }

   #[test]
   fn a_form_missing_a_field_is_refused_instead_of_defaulted() {
      let complete = serde_json::json!({
         "enabled": false, "threshold_per_minute": 2000, "target_per_minute": 2300,
         "sustain_minutes": 3, "cooldown_minutes": 5, "check_seconds": 60, "min_order": 25,
         "max_order": 500, "trial_order": 10, "max_unit_price_usd": 0.05,
         "daily_budget_usd": 20, "reserve_usd": 0, "low_balance_usd": 5,
         "public_share_percent": 3, "platforms": ["web"], "product_filter": ""
      });
      assert!(serde_json::from_value::<SettingsInput>(complete.clone()).is_ok());
      let mut missing = complete.clone();
      missing.as_object_mut().unwrap().remove("daily_budget_usd");
      assert!(serde_json::from_value::<SettingsInput>(missing).is_err());
      let mut extra = complete;
      extra["api_key"] = serde_json::json!("x");
      assert!(serde_json::from_value::<SettingsInput>(extra).is_err());
   }

   #[test]
   fn a_stored_row_out_of_range_is_put_back_in_range() {
      let repaired = Settings {
         threshold_per_minute: 0,
         target_per_minute: 0,
         cooldown_minutes: 0,
         check_seconds: 1,
         min_order: 900,
         max_order: 3,
         trial_order: 0,
         max_unit_price_usd: f64::INFINITY,
         daily_budget_usd: -4.0,
         public_share_percent: 250.0,
         product_filter: "x".repeat(500),
         ..Settings::default()
      }
      .repaired();
      assert_eq!(repaired.threshold_per_minute, 1);
      assert_eq!(repaired.target_per_minute, 1);
      assert_eq!(repaired.cooldown_minutes, 1);
      assert_eq!(repaired.check_seconds, 15);
      assert_eq!(repaired.max_order, 900);
      assert_eq!(repaired.trial_order, 1);
      assert!((repaired.max_unit_price_usd - 0.05).abs() < f64::EPSILON);
      assert!((repaired.daily_budget_usd - 20.0).abs() < f64::EPSILON);
      assert!((repaired.public_share_percent - 3.0).abs() < f64::EPSILON);
      assert_eq!(repaired.product_filter.chars().count(), 120);
   }
}
