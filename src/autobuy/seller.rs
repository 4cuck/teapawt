//! The account seller's API: the wallet, the stock, and orders.
//!
//! One contract is followed throughout, the seller's own: an order is placed
//! with an `Idempotency-Key`, and a request that got no clear answer is sent
//! again with the same key and the same bytes, which the seller answers with
//! the original result instead of charging twice. Nothing here chooses to
//! place an order; `engine` does, and writes the key down before it calls.

use std::time::Duration;

use futures_core::future::BoxFuture;
use serde_json::Value;

use super::plan::{
   Limits,
   LineKey,
   StockLine,
};

const API_PATH: &str = "/api/twitter-seller/v1";
/// Reads: the wallet, the stock, one order.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// Placing an order and fetching its accounts. The seller fulfils an order
/// while the request is open.
const ORDER_TIMEOUT: Duration = Duration::from_secs(90);
/// A delivery is a line of text per account. A full order of 5,000 is about
/// two megabytes; anything past this is not a delivery.
const MAX_DELIVERY_BYTES: usize = 16 * 1024 * 1024;

/// What went wrong with one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SellerError {
   /// No answer: the connection failed, or timed out. Whether the request
   /// was acted on is not known.
   Transport(String),
   /// The seller answered with an error.
   Api {
      status:      u16,
      /// `INSUFFICIENT_STOCK`, `UNAUTHORIZED`, … Empty when the answer named
      /// none.
      code:        String,
      message:     String,
      /// Seconds the seller asked for before a retry.
      retry_after: Option<u64>,
      /// Accounts the seller says are left, on an `INSUFFICIENT_STOCK`.
      available:   Option<u32>,
   },
   /// A success whose body was not what the seller's documentation
   /// describes.
   Malformed(String),
}

impl SellerError {
   /// Whether an order request that ended this way may have been carried
   /// out. Such a request is sent again with the same key, never replaced by
   /// a new one.
   #[must_use]
   pub fn leaves_order_in_doubt(&self) -> bool {
      match self {
         Self::Transport(_) | Self::Malformed(_) => true,
         Self::Api { status, code, .. } => {
            *status >= 500 || *status == 429 || code == "REQUEST_IN_PROGRESS"
         },
      }
   }

   /// The stock changed under the order: sold out, or repriced. Nothing was
   /// charged, and a fresh look at the stock may find something to buy.
   #[must_use]
   pub fn is_stock_race(&self) -> bool {
      matches!(self, Self::Api { code, .. } if code == "INSUFFICIENT_STOCK" || code == "STOCK_CHANGED")
   }

   /// The seller refused the attached coupon code (expired, exhausted,
   /// inactive, wrong scope, …). Nothing was charged, so the same order can be
   /// retried without a coupon under a fresh idempotency key.
   #[must_use]
   pub fn is_coupon_error(&self) -> bool {
      let Self::Api {
         status,
         code,
         message,
         ..
      } = self
      else {
         return false;
      };
      if !matches!(*status, 400 | 404 | 409 | 422) {
         return false;
      }
      let upper = code.to_ascii_uppercase();
      if upper.contains("COUPON") || upper.contains("PROMO") || upper.contains("DISCOUNT") {
         return true;
      }
      let lower = message.to_ascii_lowercase();
      if lower.contains("coupon") || lower.contains("promo") {
         return true;
      }
      // On an unrecognised HTTP 400 (none of the documented cart/key errors),
      // retrying without the coupon is still safe because nothing was charged.
      *status == 400
         && !matches!(
            upper.as_str(),
            "INVALID_IDEMPOTENCY_KEY"
               | "EMPTY_CART"
               | "MIN_QTY"
               | "MAX_QTY"
               | "ADJUSTED_BELOW_MIN"
               | "ADJUSTED_ABOVE_MAX"
         )
   }

   /// The key was refused, or the account banned. No call will work until
   /// the operator acts.
   #[must_use]
   pub fn is_refused_key(&self) -> bool {
      matches!(self, Self::Api {
         status: 401 | 403,
         ..
      })
   }

   /// One line for the dashboard and the ledger.
   #[must_use]
   pub fn summary(&self) -> String {
      match self {
         Self::Transport(detail) => format!("no answer from the seller ({detail})"),
         Self::Api {
            status,
            code,
            message,
            ..
         } => {
            match (code.is_empty(), message.is_empty()) {
               (false, false) => format!("{code}: {message}"),
               (false, true) => format!("{code} (HTTP {status})"),
               (true, false) => format!("HTTP {status}: {message}"),
               (true, true) => format!("HTTP {status}"),
            }
         },
         Self::Malformed(detail) => format!("unexpected answer from the seller ({detail})"),
      }
   }
}

impl std::fmt::Display for SellerError {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter.write_str(&self.summary())
   }
}

/// Who the key belongs to and the order sizes it may place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meta {
   pub username: String,
   /// The key's id with its middle hidden, as the seller shows it.
   pub key_id:   String,
   pub limits:   Limits,
}

/// An order as the seller describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct OrderInfo {
   /// The 24-hex id the order is fetched by.
   pub id:             String,
   /// The code shown to people, `TS-20261117-0042`.
   pub code:           String,
   /// `PAID`, `DELIVERED`, `DELIVERY_FAILED`, `MANUAL_REVIEW`, `EXPIRED`.
   pub status:         String,
   pub quantity:       u32,
   pub total_usd:      f64,
   pub download_ready: bool,
}

/// A placed order and the wallet after it.
#[derive(Clone, Debug, PartialEq)]
pub struct Placed {
   pub order:       OrderInfo,
   pub balance_usd: Option<f64>,
}

/// The seller, as the engine uses it. A trait so the order pipeline can be
/// run against a seller that charges nothing.
pub trait Seller: Send + Sync + 'static {
   fn meta(&self) -> BoxFuture<'_, Result<Meta, SellerError>>;
   fn balance(&self) -> BoxFuture<'_, Result<f64, SellerError>>;
   fn stock(&self) -> BoxFuture<'_, Result<Vec<StockLine>, SellerError>>;
   /// Place the order in `body` under `key`. Sent again with the same two,
   /// the seller answers with the first result.
   fn place<'a>(
      &'a self,
      key: &'a str,
      body: &'a str,
   ) -> BoxFuture<'a, Result<Placed, SellerError>>;
   fn order<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<OrderInfo, SellerError>>;
   /// The delivered accounts, a line each.
   fn download<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String, SellerError>>;
}

/// The JSON body of an order for `quantity` of `line`, with an optional
/// seller `couponCode`.
///
/// The price goes back as the seller wrote it in the stock list: an order
/// whose price differs is refused as `STOCK_CHANGED`.
#[must_use]
pub fn order_body(line: &StockLine, quantity: u32, coupon_code: Option<&str>) -> String {
   let coupon = coupon_code.map(str::trim).filter(|code| !code.is_empty());
   let mut body = serde_json::json!({
      "cart": [{
         "platform": line.key.platform,
         "formatLabel": line.key.format_label,
         "parseType": line.key.parse_type,
         "unitPriceUsd": line.price_json,
         "quantity": quantity,
      }]
   });
   if let Some(code) = coupon
      && let Some(object) = body.as_object_mut()
   {
      object.insert("couponCode".to_owned(), Value::String(code.to_owned()));
   }
   body.to_string()
}

/// The `couponCode` carried by a stored order body, if any.
#[must_use]
pub fn order_coupon(body: &str) -> Option<String> {
   serde_json::from_str::<Value>(body)
      .ok()
      .and_then(|value| {
         value["couponCode"]
            .as_str()
            .map(str::trim)
            .map(str::to_owned)
      })
      .filter(|code| !code.is_empty())
}

/// A seller order id: 24 hex digits. Checked before one is put in a path.
#[must_use]
pub fn valid_order_id(id: &str) -> bool {
   id.len() == 24 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn text(value: &Value) -> String {
   value.as_str().unwrap_or_default().trim().to_owned()
}

pub(super) fn count(value: &Value) -> Option<u32> {
   value.as_u64().and_then(|count| u32::try_from(count).ok())
}

/// `{"success":false,"errorCode":"…","message":"…"}`, or whatever came with a
/// status that is not a success.
pub(super) fn api_error(status: u16, retry_after: Option<u64>, body: &[u8]) -> SellerError {
   let parsed = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
   // Stock left, summed over the lines of the order. An order here has one.
   let available = parsed["availability"].as_array().map(|lines| {
      lines
         .iter()
         .filter_map(|line| count(&line["availableQuantity"]))
         .fold(0_u32, u32::saturating_add)
   });
   SellerError::Api {
      status,
      code: text(&parsed["errorCode"]),
      message: text(&parsed["message"]).chars().take(240).collect(),
      retry_after,
      available,
   }
}

pub(super) fn parse_meta(body: &Value) -> Result<Meta, SellerError> {
   let limits = &body["limits"];
   let (Some(min_quantity), Some(max_quantity)) = (
      count(&limits["minPurchaseQuantity"]),
      count(&limits["maxPurchaseQuantity"]),
   ) else {
      return Err(SellerError::Malformed(
         "meta without purchase limits".to_owned(),
      ));
   };
   Ok(Meta {
      username: text(&body["user"]["telegramUsername"]),
      key_id:   text(&body["user"]["keyIdMasked"]),
      limits:   Limits {
         min_quantity: min_quantity.max(1),
         max_quantity: max_quantity.max(min_quantity.max(1)),
      },
   })
}

pub(super) fn parse_balance(body: &Value) -> Result<f64, SellerError> {
   body["balanceUsd"]
      .as_f64()
      .filter(|balance| balance.is_finite())
      .ok_or_else(|| SellerError::Malformed("balance without balanceUsd".to_owned()))
}

pub(super) fn parse_stock(body: &Value) -> Result<Vec<StockLine>, SellerError> {
   let Some(items) = body["items"].as_array() else {
      return Err(SellerError::Malformed("stock without items".to_owned()));
   };
   let mut lines = Vec::with_capacity(items.len());
   for item in items {
      // A line that cannot be read is one that cannot be ordered. It is
      // left out, and the rest of the list still stands.
      let (Some(platform), Some(format_label), Some(parse_type)) = (
         item["platform"].as_str(),
         item["formatLabel"].as_str(),
         item["parseType"].as_str(),
      ) else {
         continue;
      };
      let Value::Number(price_json) = &item["unitPriceUsd"] else {
         continue;
      };
      let Some(unit_price) = price_json.as_f64().filter(|price| price.is_finite()) else {
         continue;
      };
      let Some(available) = count(&item["availableCount"]) else {
         continue;
      };
      lines.push(StockLine {
         key: LineKey::new(platform, format_label, parse_type),
         unit_price,
         price_json: price_json.clone(),
         available,
      });
   }
   Ok(lines)
}

/// The `order` object of an order answer. `download_ready` is beside it when
/// the order was just placed and inside it when it is read back.
pub(super) fn parse_order(body: &Value) -> Result<OrderInfo, SellerError> {
   let order = &body["order"];
   let id = text(&order["id"]);
   if !valid_order_id(&id) {
      return Err(SellerError::Malformed(
         "order answer without an order id".to_owned(),
      ));
   }
   let status = text(&order["status"]);
   let download_ready = order["downloadReady"]
      .as_bool()
      .or_else(|| body["delivery"]["downloadReady"].as_bool())
      .unwrap_or(status == "DELIVERED");
   Ok(OrderInfo {
      id,
      code: text(&order["orderCode"]),
      status,
      quantity: count(&order["totalQuantity"]).unwrap_or(0),
      total_usd: order["totalUsd"]
         .as_f64()
         .filter(|total| total.is_finite() && *total >= 0.0)
         .unwrap_or(0.0),
      download_ready,
   })
}

/// The answer to an order request.
///
/// An answer that names an order is an order, whatever else it says: the
/// wallet was charged for it, so it is followed to its delivery even if the
/// status or the `success` flag beside it reads as a failure. Only an answer
/// without one is taken as the refusal it claims to be.
pub(super) fn read_placed(
   status: u16,
   retry_after: Option<u64>,
   body: &[u8],
) -> Result<Placed, SellerError> {
   let parsed = serde_json::from_slice::<Value>(body).unwrap_or(Value::Null);
   if let Ok(order) = parse_order(&parsed) {
      return Ok(Placed {
         order,
         balance_usd: parsed["balanceUsd"]
            .as_f64()
            .filter(|balance| balance.is_finite()),
      });
   }
   if (200..300).contains(&status) && parsed["success"].as_bool() != Some(false) {
      // It says it worked and does not say what it made.
      return Err(SellerError::Malformed(
         "order accepted without an order id".to_owned(),
      ));
   }
   Err(api_error(status, retry_after, body))
}

/// The seller over HTTP.
pub struct HttpSeller {
   http: reqwest::Client,
   base: String,
   key:  String,
}

pub(super) struct Answer {
   pub(super) status:      u16,
   pub(super) retry_after: Option<u64>,
   pub(super) body:        Vec<u8>,
}

impl HttpSeller {
   /// `base` is the seller's address without a path. `None` when the client
   /// cannot be built.
   pub fn new(base: &str, key: &str) -> Option<Self> {
      let http = reqwest::Client::builder()
         .connect_timeout(Duration::from_secs(10))
         .timeout(READ_TIMEOUT)
         .user_agent(concat!("teapot-autobuy/", env!("CARGO_PKG_VERSION")))
         .build()
         .ok()?;
      Some(Self {
         http,
         base: format!("{}{API_PATH}", base.trim_end_matches('/')),
         key: key.to_owned(),
      })
   }

   pub(super) async fn send(
      &self,
      request: reqwest::RequestBuilder,
   ) -> Result<Answer, SellerError> {
      // reqwest's error names the URL, which holds no secret. The key
      // travels in a header and is in neither.
      let transport = |err: reqwest::Error| {
         let kind = if err.is_timeout() {
            "timed out"
         } else if err.is_connect() {
            "could not connect"
         } else {
            "request failed"
         };
         SellerError::Transport(kind.to_owned())
      };
      let mut response = request
         .header("X-Api-Key", &self.key)
         .send()
         .await
         .map_err(transport)?;
      let status = response.status().as_u16();
      let retry_after = response
         .headers()
         .get(reqwest::header::RETRY_AFTER)
         .and_then(|value| value.to_str().ok())
         .and_then(|value| value.trim().parse::<u64>().ok());
      let mut body = Vec::new();
      while let Some(chunk) = response.chunk().await.map_err(transport)? {
         if body.len() + chunk.len() > MAX_DELIVERY_BYTES {
            return Err(SellerError::Malformed("answer too large".to_owned()));
         }
         body.extend_from_slice(&chunk);
      }
      Ok(Answer {
         status,
         retry_after,
         body,
      })
   }

   /// A JSON answer to a call that succeeded.
   pub(super) async fn json(&self, request: reqwest::RequestBuilder) -> Result<Value, SellerError> {
      let answer = self.send(request).await?;
      if !(200..300).contains(&answer.status) {
         return Err(api_error(answer.status, answer.retry_after, &answer.body));
      }
      let body = serde_json::from_slice::<Value>(&answer.body)
         .map_err(|_| SellerError::Malformed("answer is not JSON".to_owned()))?;
      // A 200 that says it failed is still a failure.
      if body["success"].as_bool() == Some(false) {
         return Err(api_error(answer.status, answer.retry_after, &answer.body));
      }
      Ok(body)
   }

   fn get(&self, path: &str) -> reqwest::RequestBuilder {
      self.request(reqwest::Method::GET, path)
   }

   /// A request builder for `path` under the seller's API base. The key is
   /// attached by [`Self::send`], so every call carries it.
   pub(super) fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
      self.http.request(method, format!("{}{path}", self.base))
   }
}

impl Seller for HttpSeller {
   fn meta(&self) -> BoxFuture<'_, Result<Meta, SellerError>> {
      Box::pin(async move { parse_meta(&self.json(self.get("/meta")).await?) })
   }

   fn balance(&self) -> BoxFuture<'_, Result<f64, SellerError>> {
      Box::pin(async move { parse_balance(&self.json(self.get("/wallet/balance")).await?) })
   }

   fn stock(&self) -> BoxFuture<'_, Result<Vec<StockLine>, SellerError>> {
      Box::pin(async move { parse_stock(&self.json(self.get("/stock")).await?) })
   }

   fn place<'a>(
      &'a self,
      key: &'a str,
      body: &'a str,
   ) -> BoxFuture<'a, Result<Placed, SellerError>> {
      Box::pin(async move {
         let request = self
            .http
            .post(format!("{}/orders", self.base))
            .timeout(ORDER_TIMEOUT)
            .header("Idempotency-Key", key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body.to_owned());
         let answer = self.send(request).await?;
         read_placed(answer.status, answer.retry_after, &answer.body)
      })
   }

   fn order<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<OrderInfo, SellerError>> {
      Box::pin(async move {
         if !valid_order_id(id) {
            return Err(SellerError::Malformed("not an order id".to_owned()));
         }
         parse_order(&self.json(self.get(&format!("/orders/{id}"))).await?)
      })
   }

   fn download<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<String, SellerError>> {
      Box::pin(async move {
         if !valid_order_id(id) {
            return Err(SellerError::Malformed("not an order id".to_owned()));
         }
         let request = self
            .get(&format!("/orders/{id}/download"))
            .timeout(ORDER_TIMEOUT);
         let answer = self.send(request).await?;
         if !(200..300).contains(&answer.status) {
            return Err(api_error(answer.status, answer.retry_after, &answer.body));
         }
         String::from_utf8(answer.body)
            .map_err(|_| SellerError::Malformed("delivery is not text".to_owned()))
      })
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   // Example answers matching the seller's v1 JSON shape.
   const META: &str = r#"{"success":true,"service":"Twitter Seller API","version":"v1","baseUrl":"http://203.0.113.7:5000","docsUrl":"http://203.0.113.7:5000/api/twitter-seller/v1/docs","openApiUrl":"http://203.0.113.7:5000/api/twitter-seller/v1/openapi.json","user":{"telegramUserId":1000000001,"telegramUsername":"example_buyer","keyIdMasked":"0000...ffff"},"limits":{"minPurchaseQuantity":1,"maxPurchaseQuantity":5000,"minTopUpUsd":5.0}}"#;
   const BALANCE: &str = r#"{"success":true,"balanceUsd":32.800000,"telegramUserId":1000000001,"telegramUsername":"example_buyer","updatedAtUtc":"2026-12-02T07:26:47.161Z"}"#;
   const STOCK: &str = r#"{"success":true,"count":3,"items":[{"platform":"email","formatLabel":"Hotmail Graph | Short Lived (1-5 Hours)","parseType":"email----password----clientId----token----recoveryEmail","unitPriceUsd":0.00480,"availableCount":290},{"platform":"web","formatLabel":"v2","parseType":"email_pass","unitPriceUsd":0.02000,"availableCount":1200},{"platform":"web","formatLabel":"broken"}]}"#;
   const NO_STOCK: &str = r#"{"success":false,"message":"Requested quantity exceeds available stock for one or more items.","errorCode":"INSUFFICIENT_STOCK","requiredUsd":null,"balanceUsd":null,"shortfallUsd":null,"order":null,"delivery":null,"availability":[{"platform":"web","formatLabel":"v2","parseType":"email_pass","unitPriceUsd":0.02,"requestedQuantity":50,"availableQuantity":12}],"adjustedCart":[]}"#;
   // From the seller's documentation: no X order could be placed to see one.
   const PLACED: &str = r#"{"success":true,"message":"Purchase completed and delivered.","errorCode":null,"requiredUsd":0.60,"balanceUsd":23.90,"shortfallUsd":0.0,"order":{"id":"673a0f2c7a8f4d2c9e9c2111","orderCode":"TS-20261117-0042","status":"DELIVERED","totalQuantity":50,"totalUsd":0.60,"adjustedFromRequested":false,"createdAtUtc":"2026-11-17T10:20:00Z","paidAtUtc":"2026-11-17T10:20:00Z","deliveredAtUtc":"2026-11-17T10:20:01Z"},"delivery":{"success":true,"message":"Delivered.","attempts":1,"downloadReady":true,"downloadUrl":"http://203.0.113.7:5000/api/twitter-seller/v1/orders/673a0f2c7a8f4d2c9e9c2111/download"},"availability":null,"adjustedCart":null}"#;
   const READ_BACK: &str = r#"{"success":true,"order":{"id":"673a0f2c7a8f4d2c9e9c2111","orderCode":"TS-20261117-0042","status":"PAID","totalQuantity":50,"totalUsd":0.60,"methodId":"WALLET","paymentSource":"WALLET","createdAtUtc":"2026-11-17T10:20:00Z","paidAtUtc":"2026-11-17T10:20:00Z","deliveredAtUtc":null,"lastDeliveryError":null,"lines":[],"downloadReady":false,"downloadUrl":null}}"#;

   fn json(text: &str) -> Value {
      serde_json::from_str(text).unwrap()
   }

   #[test]
   fn reads_the_wallet_the_limits_and_the_stock() {
      let meta = parse_meta(&json(META)).unwrap();
      assert_eq!(meta.username, "example_buyer");
      assert_eq!(meta.key_id, "0000...ffff");
      assert_eq!(meta.limits, Limits {
         min_quantity: 1,
         max_quantity: 5000,
      });
      assert!((parse_balance(&json(BALANCE)).unwrap() - 32.8).abs() < 1.0e-9);

      // The third line has no price or count, and is left out.
      let stock = parse_stock(&json(STOCK)).unwrap();
      assert_eq!(stock.len(), 2);
      assert_eq!(stock[0].key.platform, "email");
      assert_eq!(stock[0].available, 290);
      assert!((stock[0].unit_price - 0.0048).abs() < 1.0e-12);
      assert_eq!(stock[1].key, LineKey::new("web", "v2", "email_pass"));
      assert_eq!(stock[1].available, 1200);

      assert!(parse_meta(&json(r#"{"success":true}"#)).is_err());
      assert!(parse_balance(&json(r#"{"success":true}"#)).is_err());
      assert!(parse_stock(&json(r#"{"success":true}"#)).is_err());
   }

   #[test]
   fn an_order_carries_the_stock_line_and_its_price_unchanged() {
      let stock = parse_stock(&json(STOCK)).unwrap();
      let body = json(&order_body(&stock[1], 100, None));
      assert_eq!(
         body,
         serde_json::json!({"cart": [{
            "platform": "web",
            "formatLabel": "v2",
            "parseType": "email_pass",
            "unitPriceUsd": 0.02,
            "quantity": 100
         }]})
      );
      assert_eq!(order_coupon(&order_body(&stock[1], 100, None)), None);
      assert_eq!(order_coupon(&order_body(&stock[1], 100, Some("  "))), None);
      // The same line and quantity always make the same bytes, which is what
      // lets a repeat of the request be recognised as one.
      assert_eq!(
         order_body(&stock[1], 100, None),
         order_body(&stock[1], 100, None)
      );
      assert_eq!(
         json(&order_body(&stock[0], 7, None))["cart"][0]["unitPriceUsd"],
         serde_json::json!(0.0048)
      );
      // When a coupon is set it goes in top-level `couponCode`.
      let with_coupon = order_body(&stock[1], 100, Some("  B0N10 "));
      assert_eq!(json(&with_coupon)["couponCode"], serde_json::json!("B0N10"));
      assert_eq!(order_coupon(&with_coupon).as_deref(), Some("B0N10"));
   }

   #[test]
   fn reads_an_order_just_placed_and_one_read_back() {
      let placed = parse_order(&json(PLACED)).unwrap();
      assert_eq!(placed, OrderInfo {
         id:             "673a0f2c7a8f4d2c9e9c2111".to_owned(),
         code:           "TS-20261117-0042".to_owned(),
         status:         "DELIVERED".to_owned(),
         quantity:       50,
         total_usd:      0.6,
         download_ready: true,
      });
      let pending = parse_order(&json(READ_BACK)).unwrap();
      assert_eq!(pending.status, "PAID");
      assert!(!pending.download_ready);

      // A success that names no order cannot be acted on, and the request
      // behind it is one whose outcome is in doubt.
      let nameless = parse_order(&json(r#"{"success":true,"order":{"status":"PAID"}}"#));
      assert!(nameless.as_ref().unwrap_err().leaves_order_in_doubt());
      for id in [
         "",
         "673a0f2c7a8f4d2c9e9c211",
         "../673a0f2c7a8f4d2c9e9c21",
         "673a0f2c7a8f4d2c9e9c211g",
      ] {
         assert!(!valid_order_id(id), "{id}");
      }
   }

   #[test]
   fn an_error_says_whether_the_order_may_have_gone_through() {
      let sold_out = api_error(409, None, NO_STOCK.as_bytes());
      assert_eq!(sold_out, SellerError::Api {
         status:      409,
         code:        "INSUFFICIENT_STOCK".to_owned(),
         message:     "Requested quantity exceeds available stock for one or more items."
            .to_owned(),
         retry_after: None,
         available:   Some(12),
      });
      assert!(sold_out.is_stock_race());
      assert!(!sold_out.leaves_order_in_doubt());
      assert!(sold_out.summary().starts_with("INSUFFICIENT_STOCK: "));

      // Refused outright: nothing was charged, and a new order may follow.
      for (status, body) in [
         (
            400,
            r#"{"success":false,"errorCode":"EMPTY_CART","message":"Cart is required."}"#,
         ),
         (
            409,
            r#"{"success":false,"errorCode":"INSUFFICIENT_BALANCE","message":"Insufficient wallet balance."}"#,
         ),
         (
            409,
            r#"{"success":false,"errorCode":"IDEMPOTENCY_KEY_CONFLICT","message":"x"}"#,
         ),
         (
            401,
            r#"{"success":false,"errorCode":"UNAUTHORIZED","message":"x"}"#,
         ),
      ] {
         let error = api_error(status, None, body.as_bytes());
         assert!(!error.leaves_order_in_doubt(), "{body}");
         assert!(!error.is_stock_race(), "{body}");
      }
      assert!(api_error(401, None, b"").is_refused_key());
      assert!(api_error(403, None, b"{}").is_refused_key());

      // Documented and future coupon refusals: nothing was charged, safe to
      // retry without a coupon under a new key.
      let bad_coupon = api_error(
         400,
         None,
         br#"{"success":false,"errorCode":"COUPON_INVALID","message":"Coupon expired."}"#,
      );
      assert!(bad_coupon.is_coupon_error());
      assert!(!bad_coupon.leaves_order_in_doubt());
      assert!(!bad_coupon.is_stock_race());
      assert!(
         api_error(
            400,
            None,
            br#"{"success":false,"errorCode":"PROMO_EXPIRED","message":"Expired."}"#,
         )
         .is_coupon_error()
      );
      assert!(
         api_error(
            409,
            None,
            br#"{"success":false,"errorCode":"COUPON_EXHAUSTED","message":"Used up."}"#,
         )
         .is_coupon_error()
      );
      // Cart/key/balance/stock/auth/server errors are never blamed on a coupon.
      for non_coupon in [
         sold_out,
         api_error(400, None, br#"{"errorCode":"EMPTY_CART"}"#),
         api_error(400, None, br#"{"errorCode":"MIN_QTY"}"#),
         api_error(409, None, br#"{"errorCode":"INSUFFICIENT_BALANCE"}"#),
         api_error(401, None, br#"{"errorCode":"UNAUTHORIZED"}"#),
         api_error(500, None, br#"{"errorCode":"COUPON_INVALID"}"#),
         SellerError::Transport("timed out".to_owned()),
      ] {
         assert!(!non_coupon.is_coupon_error(), "{non_coupon}");
      }

      // No clear answer: the same request is sent again, under the same key.
      let in_progress = api_error(
         409,
         None,
         br#"{"success":false,"errorCode":"REQUEST_IN_PROGRESS","message":"x"}"#,
      );
      for error in [
         in_progress,
         api_error(429, Some(7), b"{}"),
         api_error(500, None, b"<html>oops</html>"),
         api_error(502, None, b""),
         SellerError::Transport("timed out".to_owned()),
         SellerError::Malformed("answer is not JSON".to_owned()),
      ] {
         assert!(error.leaves_order_in_doubt(), "{error}");
      }
      assert_eq!(api_error(502, None, b"").summary(), "HTTP 502");
   }

   #[test]
   fn an_answer_that_names_an_order_is_followed_whatever_else_it_says() {
      let placed = read_placed(200, None, PLACED.as_bytes()).unwrap();
      assert_eq!(placed.order.code, "TS-20261117-0042");
      assert!((placed.balance_usd.unwrap() - 23.9).abs() < 1.0e-9);

      // Charged, with the delivery beside it reported as failed.
      let paid = r#"{"success":false,"message":"Delivery pending.","order":{"id":"673a0f2c7a8f4d2c9e9c2111","orderCode":"TS-1","status":"PAID","totalQuantity":5,"totalUsd":0.1},"delivery":{"success":false,"downloadReady":false}}"#;
      for status in [200, 409, 500] {
         let placed = read_placed(status, None, paid.as_bytes()).unwrap();
         assert_eq!(placed.order.status, "PAID");
         assert!(!placed.order.download_ready);
         assert_eq!(placed.balance_usd, None);
      }

      // No order named: a refusal is a refusal, and a success that made
      // nothing is a request to send again.
      let sold_out = read_placed(409, None, NO_STOCK.as_bytes()).unwrap_err();
      assert!(sold_out.is_stock_race());
      let refused = read_placed(200, None, br#"{"success":false,"errorCode":"MIN_QTY"}"#);
      assert!(!refused.unwrap_err().leaves_order_in_doubt());
      for body in [&br#"{"success":true}"#[..], b"", b"<html>"] {
         let unclear = read_placed(200, None, body).unwrap_err();
         assert!(unclear.leaves_order_in_doubt());
      }
   }

   mod over_http {
      use std::sync::{
         Arc,
         Mutex,
      };

      use axum::{
         Router,
         extract::{
            Path,
            State,
         },
         http::{
            HeaderMap,
            StatusCode,
            header,
         },
         response::{
            IntoResponse as _,
            Response,
         },
         routing::{
            get,
            post,
         },
      };

      use super::*;

      const KEY: &str = "tsa_live_0123456789abcdef_synthetic";
      const ORDER: &str = "673a0f2c7a8f4d2c9e9c2111";
      const DELIVERY: &str =
         "user1:pass:mail@example.com:token:ct0\nuser2:pass:mail@example.com:token:ct0\n";

      /// Every order request the stand-in received: its key and its body.
      type Received = Arc<Mutex<Vec<(String, String)>>>;

      fn json(status: StatusCode, body: &'static str) -> Response {
         (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
      }

      /// `Some` refusal unless the request carries the key.
      fn keyless(headers: &HeaderMap) -> Option<Response> {
         (headers.get("x-api-key").and_then(|key| key.to_str().ok()) != Some(KEY)).then(|| {
            json(
               StatusCode::UNAUTHORIZED,
               r#"{"success":false,"errorCode":"UNAUTHORIZED","message":"Missing or invalid API key."}"#,
            )
         })
      }

      async fn place(
         State(received): State<Received>,
         headers: HeaderMap,
         body: String,
      ) -> Response {
         if let Some(refusal) = keyless(&headers) {
            return refusal;
         }
         let key = headers
            .get("idempotency-key")
            .and_then(|key| key.to_str().ok())
            .unwrap_or_default()
            .to_owned();
         let json_type = headers
            .get(header::CONTENT_TYPE)
            .and_then(|kind| kind.to_str().ok())
            == Some("application/json");
         received.lock().unwrap().push((key.clone(), body));
         if !json_type {
            return json(StatusCode::UNSUPPORTED_MEDIA_TYPE, "{}");
         }
         match key.as_str() {
            "tp-sold-out" => json(StatusCode::CONFLICT, NO_STOCK),
            "tp-busy" => {
               (
                  StatusCode::TOO_MANY_REQUESTS,
                  [(header::RETRY_AFTER, "7")],
                  r#"{"success":false,"errorCode":"RATE_LIMITED","message":"Slow down."}"#,
               )
                  .into_response()
            },
            "tp-broken" => (StatusCode::BAD_GATEWAY, "<html>bad gateway</html>").into_response(),
            _ => json(StatusCode::OK, PLACED),
         }
      }

      async fn order(headers: HeaderMap, Path(id): Path<String>) -> Response {
         if let Some(refusal) = keyless(&headers) {
            return refusal;
         }
         if id == ORDER {
            json(StatusCode::OK, READ_BACK)
         } else {
            json(
               StatusCode::NOT_FOUND,
               r#"{"success":false,"errorCode":"ORDER_NOT_FOUND","message":"Order not found."}"#,
            )
         }
      }

      async fn download(headers: HeaderMap, Path(id): Path<String>) -> Response {
         if let Some(refusal) = keyless(&headers) {
            return refusal;
         }
         if id == ORDER {
            (
               [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
               DELIVERY,
            )
               .into_response()
         } else {
            json(
               StatusCode::CONFLICT,
               r#"{"success":false,"errorCode":"DELIVERY_NOT_READY","message":"Not delivered yet."}"#,
            )
         }
      }

      /// A stand-in for the seller on a local port, answering with the
      /// seller's own bodies. Returns its address and what it was sent.
      async fn stand_in() -> (String, Received) {
         let received = Received::default();
         let guarded = |body: &'static str| {
            move |headers: HeaderMap| {
               async move { keyless(&headers).unwrap_or_else(|| json(StatusCode::OK, body)) }
            }
         };
         let app = Router::new()
            .route("/api/twitter-seller/v1/meta", get(guarded(META)))
            .route(
               "/api/twitter-seller/v1/wallet/balance",
               get(guarded(BALANCE)),
            )
            .route("/api/twitter-seller/v1/stock", get(guarded(STOCK)))
            .route("/api/twitter-seller/v1/orders", post(place))
            .route("/api/twitter-seller/v1/orders/{id}", get(order))
            .route("/api/twitter-seller/v1/orders/{id}/download", get(download))
            .with_state(Arc::clone(&received));
         let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
         let address = format!("http://{}", listener.local_addr().unwrap());
         tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
         (address, received)
      }

      #[tokio::test]
      async fn every_call_carries_the_key_and_reads_the_sellers_answer() {
         let (address, received) = stand_in().await;
         // A trailing slash on the configured address changes nothing.
         let seller = HttpSeller::new(&format!("{address}/"), KEY).unwrap();

         assert_eq!(seller.meta().await.unwrap().username, "example_buyer");
         assert!((seller.balance().await.unwrap() - 32.8).abs() < 1.0e-9);
         let stock = seller.stock().await.unwrap();
         assert_eq!(stock.len(), 2);

         // An order: the key, the content type and the body, as written.
         let body = order_body(&stock[1], 50, None);
         let placed = seller.place("tp-0123456789abcdef", &body).await.unwrap();
         assert_eq!(placed.order.id, ORDER);
         assert!(placed.order.download_ready);
         assert!((placed.balance_usd.unwrap() - 23.9).abs() < 1.0e-9);
         assert_eq!(*received.lock().unwrap(), [(
            "tp-0123456789abcdef".to_owned(),
            body.clone()
         )]);

         assert_eq!(seller.order(ORDER).await.unwrap().status, "PAID");
         assert_eq!(seller.download(ORDER).await.unwrap(), DELIVERY);

         // Refusals arrive as what the seller called them.
         let sold_out = seller.place("tp-sold-out", &body).await.unwrap_err();
         assert!(sold_out.is_stock_race());
         assert_eq!(
            sold_out.summary(),
            "INSUFFICIENT_STOCK: Requested quantity exceeds available stock for one or more items."
         );
         let busy = seller.place("tp-busy", &body).await.unwrap_err();
         assert!(matches!(
            &busy,
            SellerError::Api { status: 429, code, retry_after: Some(7), .. } if code == "RATE_LIMITED"
         ));
         assert!(busy.leaves_order_in_doubt());
         let broken = seller.place("tp-broken", &body).await.unwrap_err();
         assert!(broken.leaves_order_in_doubt());
         assert_eq!(broken.summary(), "HTTP 502");

         let other = "0".repeat(24);
         let missing = seller.order(&other).await.unwrap_err();
         assert!(
            matches!(&missing, SellerError::Api { status: 404, code, .. } if code == "ORDER_NOT_FOUND")
         );
         let unready = seller.download(&other).await.unwrap_err();
         assert!(matches!(&unready, SellerError::Api { code, .. } if code == "DELIVERY_NOT_READY"));
         // An id that is not one never reaches the seller.
         assert!(matches!(
            seller.order("../meta").await,
            Err(SellerError::Malformed(_))
         ));
         assert!(matches!(
            seller.download("x").await,
            Err(SellerError::Malformed(_))
         ));
      }

      #[tokio::test]
      async fn a_wrong_key_and_a_dead_address_are_told_apart() {
         let (address, received) = stand_in().await;
         let stranger = HttpSeller::new(&address, "tsa_live_wrong").unwrap();
         for refused in [
            stranger.meta().await.map(|_| ()).unwrap_err(),
            stranger.balance().await.map(|_| ()).unwrap_err(),
            stranger.stock().await.map(|_| ()).unwrap_err(),
            stranger
               .place("tp-0123456789abcdef", "{}")
               .await
               .map(|_| ())
               .unwrap_err(),
            stranger.download(ORDER).await.map(|_| ()).unwrap_err(),
         ] {
            assert!(refused.is_refused_key(), "{refused}");
            assert!(!refused.leaves_order_in_doubt(), "{refused}");
            // What is shown never includes the key.
            assert!(!refused.summary().contains("tsa_live"), "{refused}");
         }
         assert!(received.lock().unwrap().is_empty());

         // Nothing listens here: no answer, so an order sent would be in doubt.
         let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
         let dead = format!("http://{}", listener.local_addr().unwrap());
         drop(listener);
         let nobody = HttpSeller::new(&dead, KEY).unwrap();
         let error = nobody.balance().await.unwrap_err();
         assert_eq!(
            error,
            SellerError::Transport("could not connect".to_owned())
         );
         assert!(error.leaves_order_in_doubt());
         assert!(!error.summary().contains(KEY));
      }

      /// The real seller, read-only: the key's owner, the wallet and the
      /// stock. Places nothing. Run by hand with the two variables set.
      #[tokio::test]
      #[ignore = "calls the live seller; needs TEAPOT_AUTOBUY_TEST_URL and TEAPOT_AUTOBUY_TEST_KEY"]
      async fn the_live_seller_answers_as_documented() {
         let seller = HttpSeller::new(
            &std::env::var("TEAPOT_AUTOBUY_TEST_URL").unwrap(),
            &std::env::var("TEAPOT_AUTOBUY_TEST_KEY").unwrap(),
         )
         .unwrap();
         let meta = seller.meta().await.unwrap();
         assert!(!meta.username.is_empty());
         assert!(meta.limits.min_quantity >= 1);
         assert!(meta.limits.max_quantity >= meta.limits.min_quantity);
         let balance = seller.balance().await.unwrap();
         assert!(balance >= 0.0);
         let stock = seller.stock().await.unwrap();
         for line in &stock {
            assert!(line.unit_price > 0.0, "{line:?}");
            assert!(["web", "android", "ios", "email"].contains(&line.key.platform.as_str()));
         }
         let unknown = seller.order(&"0".repeat(24)).await.unwrap_err();
         assert!(
            matches!(&unknown, SellerError::Api { status: 404, code, .. } if code == "ORDER_NOT_FOUND")
         );
         eprintln!(
            "live seller: @{} key {} limits {:?} balance ${balance:.2}, {} stock lines: {:?}",
            meta.username,
            meta.key_id,
            meta.limits,
            stock.len(),
            stock
               .iter()
               .map(|line| {
                  (
                     line.key.platform.as_str(),
                     line.key.format_label.as_str(),
                     line.unit_price,
                     line.available,
                  )
               })
               .collect::<Vec<_>>()
         );
      }
   }
}
