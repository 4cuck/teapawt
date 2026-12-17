//! Card, crypto, and LZT Market donations.
//!
//! Secrets stay in the server config or the environment. Nothing here prints
//! them.

use std::{
   path::PathBuf,
   sync::{
      Arc,
      LazyLock,
      Mutex as StdMutex,
   },
   time::{
      Duration,
      Instant,
   },
};

use data_encoding::HEXLOWER;
use ring::{
   hmac,
   rand::{
      SecureRandom,
      SystemRandom,
   },
};
use serde::{
   Deserialize,
   Serialize,
};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::config::DonationsConfig;

pub const MIN_CENTS: i64 = 100;
pub const MAX_CENTS: i64 = 1_000_000;

pub(crate) static HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
   reqwest::Client::builder()
      .timeout(Duration::from_secs(20))
      .build()
      .expect("payment client")
});

#[derive(Debug)]
pub struct PayError(pub String);

impl PayError {
   fn new(message: impl Into<String>) -> Self {
      Self(message.into())
   }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Entry {
   id:           String,
   provider:     String,
   #[serde(default)]
   provider_ref: String,
   cents:        i64,
   status:       String,
   /// Unix time the payment was confirmed. Older ledger rows have no date;
   /// the first time the monthly counter sees them, it stamps "now" so they
   /// belong to the open period and then age out on the 23rd.
   #[serde(default)]
   paid_at:      i64,
}

#[derive(Default, Serialize, Deserialize)]
struct LedgerFile {
   entries: Vec<Entry>,
}

pub struct DonationLedger {
   path: PathBuf,
   lock: Mutex<()>,
}

impl DonationLedger {
   pub fn open(path: &str) -> Arc<Self> {
      Arc::new(Self {
         path: PathBuf::from(path),
         lock: Mutex::new(()),
      })
   }

   pub async fn cents_for(&self, id: &str) -> Option<i64> {
      let file = self.read().await.ok()?;
      file
         .entries
         .iter()
         .find(|entry| entry.id == id)
         .map(|entry| entry.cents)
   }

   pub async fn raised_cents(&self) -> i64 {
      let Ok(file) = self.read().await else {
         return 0;
      };
      file
         .entries
         .iter()
         .filter(|entry| entry.status == "paid")
         .map(|entry| entry.cents.max(0))
         .sum()
   }

   /// Paid total for the open month, which runs from the 23rd through the day
   /// before the next 23rd (UTC). Undated paid rows are stamped once.
   pub async fn raised_this_period(&self) -> (i64, time::OffsetDateTime) {
      let now = time::OffsetDateTime::now_utc();
      let period = donation_period(now);
      let start = period.start.unix_timestamp();
      let end = period.end.unix_timestamp();
      let _guard = self.lock.lock().await;
      let mut file = self.read().await.unwrap_or_default();
      let mut dirty = false;
      for entry in &mut file.entries {
         if entry.status == "paid" && entry.cents > 0 && entry.paid_at <= 0 {
            entry.paid_at = now.unix_timestamp();
            dirty = true;
         }
      }
      if dirty {
         self.write(&file).await;
      }
      let raised = sum_paid_in_window(&file.entries, start, end);
      (raised, period.end)
   }

   pub async fn remember_pending(&self, id: &str, provider: &str, cents: i64) {
      let _guard = self.lock.lock().await;
      let mut file = self.read().await.unwrap_or_default();
      if file.entries.iter().any(|entry| entry.id == id) {
         return;
      }
      file.entries.push(Entry {
         id: id.to_owned(),
         provider: provider.to_owned(),
         provider_ref: String::new(),
         cents,
         status: "pending".to_owned(),
         paid_at: 0,
      });
      self.write(&file).await;
   }

   /// Record a confirmed payment. A later notice for the same provider
   /// reference replaces the amount, so a partial crypto payment can be
   /// corrected when more arrives, without counting twice.
   pub async fn mark_paid(&self, id: &str, provider: &str, provider_ref: &str, cents: i64) {
      if provider_ref.is_empty() || cents <= 0 {
         return;
      }
      let _guard = self.lock.lock().await;
      let mut file = self.read().await.unwrap_or_default();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      if let Some(entry) = file.entries.iter_mut().find(|entry| {
         entry.status == "paid" && entry.provider == provider && entry.provider_ref == provider_ref
      }) {
         let stamped = entry.stamp_paid(now);
         if entry.cents == cents {
            if stamped {
               self.write(&file).await;
            }
            return;
         }
         entry.cents = cents;
         if !id.is_empty() {
            entry.id = id.to_owned();
         }
         self.write(&file).await;
         return;
      }
      if let Some(entry) = file
         .entries
         .iter_mut()
         .find(|entry| !id.is_empty() && entry.id == id)
      {
         entry.status = "paid".to_owned();
         entry.provider = provider.to_owned();
         entry.provider_ref = provider_ref.to_owned();
         entry.cents = cents;
         entry.stamp_paid(now);
      } else {
         file.entries.push(Entry {
            id: id.to_owned(),
            provider: provider.to_owned(),
            provider_ref: provider_ref.to_owned(),
            cents,
            status: "paid".to_owned(),
            paid_at: now,
         });
      }
      self.write(&file).await;
   }

   async fn read(&self) -> Result<LedgerFile, ()> {
      match tokio::fs::read(&self.path).await {
         Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| ()),
         Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(LedgerFile::default()),
         Err(_) => Err(()),
      }
   }

   async fn write(&self, file: &LedgerFile) {
      let Ok(bytes) = serde_json::to_vec_pretty(file) else {
         return;
      };
      if let Err(err) = tokio::fs::write(&self.path, bytes).await {
         tracing::warn!(path = %self.path.display(), "could not store donations: {err}");
      }
   }
}

pub fn new_donation_id() -> String {
   let mut bytes = [0_u8; 8];
   let _ = SystemRandom::new().fill(&mut bytes);
   format!("don_{}", HEXLOWER.encode(&bytes))
}

pub fn valid_donation_id(id: &str) -> bool {
   let Some(rest) = id.strip_prefix("don_") else {
      return false;
   };
   rest.len() == 16 && rest.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Dollars the visitor typed. `$1` through `$10,000`, at most two decimal
/// places.
pub fn parse_amount_cents(raw: &str) -> Result<i64, &'static str> {
   let raw = raw.trim();
   if raw.is_empty()
      || !raw
         .bytes()
         .all(|byte| byte.is_ascii_digit() || byte == b'.')
   {
      return Err("Enter an amount in dollars, like 25 or 25.50");
   }
   let (whole, frac) = match raw.split_once('.') {
      Some((whole, frac)) => {
         if frac.len() > 2 || frac.is_empty() && whole.is_empty() {
            return Err("Use at most two decimal places");
         }
         (whole, frac)
      },
      None => (raw, ""),
   };
   if whole.is_empty() && frac.is_empty() {
      return Err("Enter an amount in dollars, like 25 or 25.50");
   }
   let dollars: i64 = if whole.is_empty() {
      0
   } else {
      whole.parse().map_err(|_| "That amount is too large")?
   };
   let cents_part: i64 = if frac.is_empty() {
      0
   } else {
      format!("{frac:0<2}").parse().unwrap_or(0)
   };
   let cents = dollars
      .checked_mul(100)
      .and_then(|value| value.checked_add(cents_part))
      .ok_or("That amount is too large")?;
   if cents < MIN_CENTS {
      return Err("The minimum donation is $1");
   }
   if cents > MAX_CENTS {
      return Err("The maximum donation is $10,000");
   }
   Ok(cents)
}

impl Entry {
   /// Keep the original confirmation time. Returns whether a missing date was
   /// filled in.
   fn stamp_paid(&mut self, now: i64) -> bool {
      if self.paid_at > 0 {
         return false;
      }
      self.paid_at = now;
      true
   }
}

fn sum_paid_in_window(entries: &[Entry], start: i64, end: i64) -> i64 {
   entries
      .iter()
      .filter(|entry| entry.status == "paid" && entry.paid_at >= start && entry.paid_at < end)
      .map(|entry| entry.cents.max(0))
      .sum()
}

/// Day of the month the public counter goes back to zero, at 00:00 UTC.
pub const PERIOD_RESET_DAY: u8 = 23;

pub struct DonationPeriod {
   pub start: time::OffsetDateTime,
   pub end:   time::OffsetDateTime,
}

/// The open month. On the 23rd a new period starts; before that, the period
/// that began on the previous 23rd is still open.
pub fn donation_period(now: time::OffsetDateTime) -> DonationPeriod {
   let today = now.date();
   let end = if today.day() >= PERIOD_RESET_DAY {
      let (year, month) = shift_month(today.year(), today.month(), 1);
      reset_instant(year, month)
   } else {
      reset_instant(today.year(), today.month())
   };
   let (year, month) = shift_month(end.year(), end.month(), -1);
   DonationPeriod {
      start: reset_instant(year, month),
      end,
   }
}

fn reset_instant(year: i32, month: time::Month) -> time::OffsetDateTime {
   time::Date::from_calendar_date(year, month, PERIOD_RESET_DAY)
      .expect("the 23rd exists in every month")
      .midnight()
      .assume_utc()
}

fn shift_month(year: i32, month: time::Month, delta: i32) -> (i32, time::Month) {
   let mut index = month as i32 - 1 + delta;
   let mut year = year;
   while index < 0 {
      index += 12;
      year -= 1;
   }
   while index >= 12 {
      index -= 12;
      year += 1;
   }
   (
      year,
      time::Month::try_from(index as u8 + 1).expect("month 1-12"),
   )
}

/// What the homepage and donate page show for the open month.
pub struct MonthProgress {
   pub raised_cents: i64,
   pub goal_cents:   i64,
   /// `YYYY-MM-DD` of the next reset, UTC.
   pub reset_on:     String,
   pub reset_label:  String,
}

impl MonthProgress {
   pub fn percent(&self) -> i64 {
      if self.goal_cents <= 0 {
         return 0;
      }
      self.raised_cents.saturating_mul(100) / self.goal_cents
   }

   pub fn bar_percent(&self) -> i64 {
      self.percent().clamp(0, 100)
   }

   pub fn met(&self) -> bool {
      self.goal_cents > 0 && self.raised_cents >= self.goal_cents
   }
}

pub async fn month_progress(ledger: &DonationLedger, goal_cents: i64) -> MonthProgress {
   let (raised_cents, reset_at) = ledger.raised_this_period().await;
   let format = time::macros::format_description!("[month repr:long] [day padding:none]");
   MonthProgress {
      raised_cents,
      goal_cents,
      reset_on: reset_at.date().to_string(),
      reset_label: reset_at
         .format(format)
         .unwrap_or_else(|_| reset_at.date().to_string()),
   }
}

pub fn format_usd(cents: i64) -> String {
   let cents = cents.max(0);
   if cents % 100 == 0 {
      format!("${}", cents / 100)
   } else {
      format!("${}.{:02}", cents / 100, cents % 100)
   }
}

pub fn dollars_string(cents: i64) -> String {
   format!("{:.2}", cents as f64 / 100.0)
}

pub fn allowed_checkout_url(provider: &str, url: &str) -> bool {
   let Some(host) = url
      .strip_prefix("https://")
      .and_then(|rest| rest.split(['/', '?', '#']).next())
      .filter(|host| !host.is_empty() && !host.contains('@'))
   else {
      return false;
   };
   match provider {
      "stripe" => host == "checkout.stripe.com",
      "lzt" => host == "lzt.market" || host.ends_with(".lzt.market"),
      _ => false,
   }
}

pub async fn stripe_checkout(
   secret_key: &str,
   donation_id: &str,
   cents: i64,
   success_url: &str,
   cancel_url: &str,
) -> Result<String, PayError> {
   let fields = [
      ("mode", "payment".to_owned()),
      ("success_url", success_url.to_owned()),
      ("cancel_url", cancel_url.to_owned()),
      ("client_reference_id", donation_id.to_owned()),
      ("metadata[donation_id]", donation_id.to_owned()),
      ("metadata[source]", "teapawt_donation".to_owned()),
      ("line_items[0][quantity]", "1".to_owned()),
      ("line_items[0][price_data][currency]", "usd".to_owned()),
      ("line_items[0][price_data][unit_amount]", cents.to_string()),
      (
         "line_items[0][price_data][product_data][name]",
         "Donation to nitter.cf".to_owned(),
      ),
   ];
   let body = form_urlencoded::Serializer::new(String::new())
      .extend_pairs(fields.iter().map(|(key, value)| (*key, value.as_str())))
      .finish();
   let response = HTTP
      .post("https://api.stripe.com/v1/checkout/sessions")
      .bearer_auth(secret_key)
      .header("content-type", "application/x-www-form-urlencoded")
      .body(body)
      .send()
      .await
      .map_err(|err| PayError::new(format!("stripe request failed: {err}")))?;
   let status = response.status();
   let payload: Value = response.json().await.unwrap_or(Value::Null);
   if !status.is_success() {
      let message = payload["error"]["message"]
         .as_str()
         .unwrap_or("Stripe rejected the checkout");
      return Err(PayError::new(format!("stripe {status}: {message}")));
   }
   payload["url"]
      .as_str()
      .filter(|url| allowed_checkout_url("stripe", url))
      .map(str::to_owned)
      .ok_or_else(|| PayError::new("stripe did not return a checkout url"))
}

pub async fn stripe_paid_session(
   secret_key: &str,
   session_id: &str,
) -> Result<Option<(String, i64, String)>, PayError> {
   if !session_id.starts_with("cs_") || session_id.len() > 255 {
      return Ok(None);
   }
   let url = format!(
      "https://api.stripe.com/v1/checkout/sessions/{}",
      urlencoding_path(session_id)
   );
   let response = HTTP
      .get(url)
      .bearer_auth(secret_key)
      .send()
      .await
      .map_err(|err| PayError::new(format!("stripe retrieve failed: {err}")))?;
   if !response.status().is_success() {
      return Ok(None);
   }
   let payload: Value = response.json().await.unwrap_or(Value::Null);
   if payload["payment_status"] != "paid" {
      return Ok(None);
   }
   let id = payload["metadata"]["donation_id"]
      .as_str()
      .or_else(|| payload["client_reference_id"].as_str())
      .unwrap_or("")
      .to_owned();
   if !valid_donation_id(&id) {
      return Ok(None);
   }
   let cents = payload["amount_total"].as_i64().unwrap_or(0);
   let reference = payload["id"].as_str().unwrap_or(session_id).to_owned();
   Ok(Some((id, cents, reference)))
}

/// Stripe signs `{timestamp}.{raw_body}` with the webhook secret.
pub fn stripe_signature_ok(payload: &[u8], header: &str, secret: &str) -> bool {
   if secret.is_empty() || header.is_empty() {
      return false;
   }
   let mut timestamp = None;
   let mut signatures = Vec::new();
   for part in header.split(',') {
      let Some((key, value)) = part.trim().split_once('=') else {
         continue;
      };
      match key {
         "t" => timestamp = value.parse::<i64>().ok(),
         "v1" => signatures.push(value),
         _ => {},
      }
   }
   let Some(timestamp) = timestamp else {
      return false;
   };
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   if (now - timestamp).abs() > 300 {
      return false;
   }
   let mut signed = timestamp.to_string().into_bytes();
   signed.push(b'.');
   signed.extend_from_slice(payload);
   let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
   signatures.into_iter().any(|signature| {
      let Ok(bytes) = HEXLOWER.decode(signature.as_bytes()) else {
         return false;
      };
      hmac::verify(&key, &signed, &bytes).is_ok()
   })
}

pub async fn lzt_invoice(
   config: &crate::config::LztDonationConfig,
   order_id: &str,
   cents: i64,
   comment: &str,
   success_url: &str,
   callback_url: &str,
) -> Result<String, PayError> {
   let payload = serde_json::json!({
      "currency": config.currency,
      "amount": dollars_string(cents).parse::<f64>().unwrap_or(0.0),
      "payment_id": order_id,
      "comment": comment,
      "url_success": success_url,
      "url_callback": callback_url,
      "merchant_id": config.merchant_id,
   });
   let response = HTTP
      .post("https://prod-api.lzt.market/invoice")
      .bearer_auth(&config.access_token)
      .json(&payload)
      .send()
      .await
      .map_err(|err| PayError::new(format!("lzt request failed: {err}")))?;
   let status = response.status();
   let body: Value = response.json().await.unwrap_or(Value::Null);
   if !(200..300).contains(&status.as_u16()) {
      let message = body["error"]
         .as_str()
         .or_else(|| body["errors"][0].as_str())
         .unwrap_or("LZT Market rejected the invoice");
      return Err(PayError::new(format!("lzt {status}: {message}")));
   }
   body["invoice"]["url"]
      .as_str()
      .filter(|url| allowed_checkout_url("lzt", url))
      .map(str::to_owned)
      .ok_or_else(|| PayError::new("lzt did not return an invoice url"))
}

/// Amount and invoice id of a paid LZT invoice. The caller checks that
/// `payment_id` is one of its own ids.
pub async fn lzt_paid_invoice(
   access_token: &str,
   payment_id: &str,
) -> Result<Option<(i64, String)>, PayError> {
   let url = format!(
      "https://prod-api.lzt.market/invoice?payment_id={}",
      urlencoding_path(payment_id)
   );
   let response = HTTP
      .get(url)
      .bearer_auth(access_token)
      .send()
      .await
      .map_err(|err| PayError::new(format!("lzt retrieve failed: {err}")))?;
   if !response.status().is_success() {
      return Ok(None);
   }
   let body: Value = response.json().await.unwrap_or(Value::Null);
   let invoice = &body["invoice"];
   if invoice["status"]
      .as_str()
      .unwrap_or("")
      .eq_ignore_ascii_case("paid")
   {
      let cents = lzt_invoice_usd_cents(access_token, invoice).await?;
      let reference = invoice["invoice_id"]
         .as_i64()
         .map(|id| id.to_string())
         .or_else(|| invoice["invoice_id"].as_str().map(str::to_owned))
         .unwrap_or_else(|| payment_id.to_owned());
      return Ok(Some((cents, reference)));
   }
   Ok(None)
}

/// USD cents of an LZT invoice.
///
/// The invoice is created in USD, but LZT stores `amount` in rubles and the
/// read API usually leaves `currency` off. A missing currency means rubles.
/// An explicit `usd` amount is already dollars.
pub async fn lzt_invoice_usd_cents(access_token: &str, invoice: &Value) -> Result<i64, PayError> {
   let Some(amount) = lzt_amount_major(invoice.get("amount").unwrap_or(&Value::Null)) else {
      return Err(PayError::new("lzt invoice amount missing"));
   };
   let currency = invoice
      .get("currency")
      .and_then(Value::as_str)
      .unwrap_or("rub")
      .trim()
      .to_ascii_lowercase();
   let usd_per_unit = match currency.as_str() {
      "usd" => 1.0,
      "rub" | "" => lzt_usd_per_rub(access_token).await?,
      other => return Err(PayError::new(format!("unsupported lzt currency: {other}"))),
   };
   lzt_usd_cents(amount, usd_per_unit).ok_or_else(|| PayError::new("lzt amount is out of range"))
}

/// Keep the USD price we billed when it still matches the ruble balance.
///
/// Exchange-rate drift is a few cents. A stored amount that is the ruble
/// figure written down as dollars is not close, and the converted value
/// replaces it.
pub fn lzt_settle_cents(billed_cents: i64, converted_cents: i64) -> i64 {
   if converted_cents <= 0 {
      return billed_cents.max(0);
   }
   if billed_cents <= 0 {
      return converted_cents;
   }
   let gap = billed_cents.abs_diff(converted_cents);
   let slack = (u64::try_from(converted_cents).unwrap_or(0) / 10).max(5);
   if gap <= slack {
      billed_cents
   } else {
      converted_cents
   }
}

fn lzt_amount_major(value: &Value) -> Option<f64> {
   let amount = if let Some(number) = value.as_f64() {
      number
   } else if let Some(number) = value.as_i64() {
      #[expect(clippy::cast_precision_loss, reason = "invoice amounts fit in the f64 mantissa")]
      let amount = number as f64;
      amount
   } else if let Some(text) = value.as_str() {
      text.trim().parse().ok()?
   } else {
      return None;
   };
   (amount.is_finite() && amount > 0.0).then_some(amount)
}

fn lzt_usd_cents(amount_major: f64, usd_per_unit: f64) -> Option<i64> {
   if !amount_major.is_finite()
      || amount_major <= 0.0
      || !usd_per_unit.is_finite()
      || usd_per_unit <= 0.0
   {
      return None;
   }
   let cents = (amount_major * usd_per_unit * 100.0).round();
   #[expect(clippy::cast_precision_loss, reason = "only the magnitude is compared")]
   if !cents.is_finite() || cents <= 0.0 || cents > i64::MAX as f64 {
      return None;
   }
   #[expect(clippy::cast_possible_truncation, reason = "bounded positive USD cents")]
   Some(cents as i64)
}

struct RubRate {
   usd_per_rub: f64,
   at:          Instant,
}

static RUB_RATE: StdMutex<Option<RubRate>> = StdMutex::new(None);
const RUB_RATE_TTL: Duration = Duration::from_secs(60);

async fn lzt_usd_per_rub(access_token: &str) -> Result<f64, PayError> {
   if let Some(rate) = cached_usd_per_rub() {
      return Ok(rate);
   }
   let response = HTTP
      .get("https://prod-api.lzt.market/currency")
      .bearer_auth(access_token)
      .send()
      .await
      .map_err(|err| PayError::new(format!("lzt currency request failed: {err}")))?;
   if !response.status().is_success() {
      return Err(PayError::new(format!(
         "lzt currency lookup failed: {}",
         response.status()
      )));
   }
   let body: Value = response.json().await.unwrap_or(Value::Null);
   let Some(rate) = usd_per_rub_rate(&body) else {
      return Err(PayError::new("lzt ruble rate missing"));
   };
   if let Ok(mut slot) = RUB_RATE.lock() {
      *slot = Some(RubRate {
         usd_per_rub: rate,
         at: Instant::now(),
      });
   }
   Ok(rate)
}

fn cached_usd_per_rub() -> Option<f64> {
   let slot = RUB_RATE.lock().ok()?;
   let rate = slot.as_ref()?;
   (rate.at.elapsed() < RUB_RATE_TTL).then_some(rate.usd_per_rub)
}

/// `currencyList.RUB.rate` is USD for one ruble. Reject a rate that cannot be
/// a ruble quote, so a changed payload cannot be applied as dollars.
fn usd_per_rub_rate(body: &Value) -> Option<f64> {
   let rate = body["currencyList"]["RUB"]["rate"].as_f64()?;
   (rate.is_finite() && (0.005..=0.05).contains(&rate)).then_some(rate)
}

pub fn lzt_secret_ok(header: &str, secret: &str) -> bool {
   bytes_eq(header.as_bytes(), secret.as_bytes())
}

pub fn provider_ready(config: &DonationsConfig, provider: &str) -> bool {
   match provider {
      "stripe" => config.stripe.configured(),
      "paygate_crypto" => config.paygate.crypto_configured(),
      "paygate_card" => config.paygate.card_configured(),
      "lzt" => config.lzt.configured(),
      _ => false,
   }
}

fn urlencoding_path(value: &str) -> String {
   form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

fn bytes_eq(left: &[u8], right: &[u8]) -> bool {
   if left.len() != right.len() || left.is_empty() {
      return false;
   }
   let mut diff = 0_u8;
   for (a, b) in left.iter().zip(right) {
      diff |= a ^ b;
   }
   diff == 0
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn lzt_rubles_are_not_counted_as_dollars() {
      let rate = 0.012_075_75;
      assert_eq!(lzt_usd_cents(524.99, rate), Some(634));
      assert_eq!(lzt_usd_cents(82.81, rate), Some(100));
      assert_eq!(lzt_amount_major(&serde_json::json!("524.99")), Some(524.99));
      assert_eq!(lzt_amount_major(&serde_json::json!("828022.86")), Some(828_022.86));
      let quote = serde_json::json!({"currencyList": {"RUB": {"rate": rate}}});
      assert_eq!(usd_per_rub_rate(&quote), Some(rate));
      assert_eq!(usd_per_rub_rate(&serde_json::json!({"currencyList": {"RUB": {"rate": 1.0}}})), None);
      // The price the visitor chose survives a few cents of rate drift.
      assert_eq!(lzt_settle_cents(2500, 2492), 2500);
      // A ruble total previously stored as dollars is replaced.
      assert_eq!(lzt_settle_cents(52_499, 634), 634);
      assert_eq!(lzt_settle_cents(0, 634), 634);
   }

   #[test]
   fn amount_bounds() {
      assert_eq!(parse_amount_cents("1"), Ok(100));
      assert_eq!(parse_amount_cents("25.5"), Ok(2550));
      assert_eq!(parse_amount_cents("10000"), Ok(1_000_000));
      assert!(parse_amount_cents("0.50").is_err());
      assert!(parse_amount_cents("10000.01").is_err());
      assert!(parse_amount_cents("10.999").is_err());
      assert!(parse_amount_cents("-5").is_err());
   }

   #[test]
   fn stripe_signature_round_trip() {
      let payload = br#"{"id":"evt_test"}"#;
      let secret = "whsec_test";
      let timestamp = time::OffsetDateTime::now_utc().unix_timestamp();
      let mut signed = timestamp.to_string().into_bytes();
      signed.push(b'.');
      signed.extend_from_slice(payload);
      let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
      let digest = HEXLOWER.encode(hmac::sign(&key, &signed).as_ref());
      let header = format!("t={timestamp},v1={digest}");
      assert!(stripe_signature_ok(payload, &header, secret));
      assert!(!stripe_signature_ok(payload, &header, "whsec_other"));
   }

   #[test]
   fn the_counter_resets_on_the_23rd() {
      use time::macros::datetime;
      let mid = donation_period(datetime!(2026-10-19 15:00 UTC));
      assert_eq!(mid.start.date().to_string(), "2026-09-23");
      assert_eq!(mid.end.date().to_string(), "2026-10-23");
      let boundary = donation_period(datetime!(2026-10-23 00:00 UTC));
      assert_eq!(boundary.start.date().to_string(), "2026-10-23");
      assert_eq!(boundary.end.date().to_string(), "2026-11-23");
      let new_year = donation_period(datetime!(2026-01-05 00:00 UTC));
      assert_eq!(new_year.start.date().to_string(), "2025-12-23");
      assert_eq!(new_year.end.date().to_string(), "2026-01-23");
   }

   #[test]
   fn payments_before_this_period_are_left_out() {
      use time::macros::datetime;
      let old = datetime!(2026-08-23 00:00 UTC).unix_timestamp();
      let current = datetime!(2026-09-23 00:00 UTC).unix_timestamp();
      let entries = [
         Entry {
            id:           "a".into(),
            provider:     "stripe".into(),
            provider_ref: "old".into(),
            cents:        1000,
            status:       "paid".into(),
            paid_at:      old,
         },
         Entry {
            id:           "b".into(),
            provider:     "stripe".into(),
            provider_ref: "now".into(),
            cents:        2500,
            status:       "paid".into(),
            paid_at:      current,
         },
         Entry {
            id:           "c".into(),
            provider:     "stripe".into(),
            provider_ref: "wait".into(),
            cents:        9000,
            status:       "pending".into(),
            paid_at:      current,
         },
      ];
      let period = donation_period(datetime!(2026-10-01 00:00 UTC));
      assert_eq!(
         sum_paid_in_window(
            &entries,
            period.start.unix_timestamp(),
            period.end.unix_timestamp()
         ),
         2500
      );
   }

   #[tokio::test]
   async fn undated_payments_join_the_open_month_once() {
      let path = std::env::temp_dir().join(format!("teapot-donations-{}.json", new_donation_id()));
      let ledger = DonationLedger::open(path.to_str().unwrap());
      let file = LedgerFile {
         entries: vec![Entry {
            id:           "don_0123456789abcdef".into(),
            provider:     "stripe".into(),
            provider_ref: "cs_old".into(),
            cents:        500,
            status:       "paid".into(),
            paid_at:      0,
         }],
      };
      ledger.write(&file).await;
      let (raised, _) = ledger.raised_this_period().await;
      assert_eq!(raised, 500);
      let (again, _) = ledger.raised_this_period().await;
      assert_eq!(again, 500);
      let stored = ledger.read().await.unwrap();
      assert!(stored.entries[0].paid_at > 0);
      let _ = tokio::fs::remove_file(path).await;
   }

   #[tokio::test]
   async fn paid_amount_is_counted_once() {
      let path = std::env::temp_dir().join(format!("teapot-donations-{}.json", new_donation_id()));
      let ledger = DonationLedger::open(path.to_str().unwrap());
      ledger
         .remember_pending("don_0123456789abcdef", "stripe", 500)
         .await;
      ledger
         .mark_paid("don_0123456789abcdef", "stripe", "cs_test", 500)
         .await;
      ledger
         .mark_paid("don_0123456789abcdef", "stripe", "cs_test", 500)
         .await;
      assert_eq!(ledger.raised_cents().await, 500);
      let _ = tokio::fs::remove_file(path).await;
   }
}
