//! Stripe subscriptions for passes and one-time payments for Search Boost.
//! Checkouts and renewals are read back from the API, so no webhook is needed.

use serde_json::Value;

use super::Order;
use crate::donations::{
   self,
   HTTP,
   PayError,
};

const API: &str = "https://api.stripe.com/v1";

pub struct PaidCheckout {
   pub cents:        i64,
   pub subscription: Option<String>,
}

pub struct Renewal {
   /// Paid up, so the pass runs at least to `period_end`.
   pub active:     bool,
   /// Canceled or given up on after failed charges. Nothing more will come.
   pub ended:      bool,
   pub period_end: i64,
   /// Stripe will charge again at `period_end`.
   pub renews:     bool,
}

const fn mode(order: &Order) -> &'static str {
   if order.boost_packs.is_some() {
      "payment"
   } else {
      "subscription"
   }
}

fn checkout_fields(
   order: &Order,
   success_url: &str,
   cancel_url: &str,
) -> Vec<(&'static str, String)> {
   let mut fields = vec![
      ("mode", mode(order).to_owned()),
      ("success_url", success_url.to_owned()),
      ("cancel_url", cancel_url.to_owned()),
      ("client_reference_id", order.id.clone()),
      ("metadata[pass_order]", order.id.clone()),
      ("line_items[0][quantity]", "1".to_owned()),
      ("line_items[0][price_data][currency]", "usd".to_owned()),
      (
         "line_items[0][price_data][unit_amount]",
         order.cents.to_string(),
      ),
      (
         "line_items[0][price_data][product_data][name]",
         if let Some(packs) = order.boost_packs {
            format!("Search Boost × {packs} (one-time)")
         } else {
            "Search pass".to_owned()
         },
      ),
   ];
   if order.boost_packs.is_none() {
      fields.push(("subscription_data[metadata][pass_order]", order.id.clone()));
      fields.push((
         "line_items[0][price_data][recurring][interval]",
         "month".to_owned(),
      ));
   }
   if !order.email.is_empty() {
      fields.push(("customer_email", order.email.clone()));
   }
   fields
}

/// A hosted checkout. Returns its URL and id.
pub async fn checkout(
   secret_key: &str,
   order: &Order,
   success_url: &str,
   cancel_url: &str,
) -> Result<(String, String), PayError> {
   let fields = checkout_fields(order, success_url, cancel_url);
   let session = post(secret_key, "checkout/sessions", &fields).await?;
   let url = session["url"]
      .as_str()
      .filter(|url| donations::allowed_checkout_url("stripe", url))
      .ok_or_else(|| PayError("stripe did not return a checkout url".into()))?;
   let id = session["id"]
      .as_str()
      .ok_or_else(|| PayError("stripe did not return a checkout id".into()))?;
   Ok((url.to_owned(), id.to_owned()))
}

/// The payment and, for a regular pass, subscription. A session made for
/// another order is ignored, so a paid id cannot be replayed onto this one.
pub async fn paid_checkout(
   secret_key: &str,
   session_id: &str,
   order: &Order,
) -> Result<Option<PaidCheckout>, PayError> {
   if !session_id.starts_with("cs_") || session_id.len() > 255 {
      return Ok(None);
   }
   let Some(session) = get(
      secret_key,
      &format!("checkout/sessions/{}", encode(session_id)),
   )
   .await?
   else {
      return Ok(None);
   };
   Ok(paid_details(&session, order))
}

fn paid_details(session: &Value, order: &Order) -> Option<PaidCheckout> {
   if session["mode"] != mode(order)
      || session["payment_status"] != "paid"
      || session["metadata"]["pass_order"] != order.id
      || session["currency"] != "usd"
   {
      return None;
   }
   Some(PaidCheckout {
      cents:        session["amount_total"].as_i64()?,
      subscription: if order.boost_packs.is_some() {
         None
      } else {
         session["subscription"].as_str().map(str::to_owned)
      },
   })
}

/// Where a subscription stands. `None` when Stripe no longer knows it.
pub async fn renewal(secret_key: &str, subscription: &str) -> Result<Option<Renewal>, PayError> {
   if !subscription.starts_with("sub_") {
      return Ok(None);
   }
   let Some(sub) = get(
      secret_key,
      &format!("subscriptions/{}", encode(subscription)),
   )
   .await?
   else {
      return Ok(None);
   };
   let status = sub["status"].as_str().unwrap_or_default();
   // API versions from 2025 keep the period on the subscription item.
   let period_end = sub["current_period_end"]
      .as_i64()
      .or_else(|| sub["items"]["data"][0]["current_period_end"].as_i64())
      .unwrap_or(0);
   Ok(Some(Renewal {
      active: matches!(status, "active" | "trialing"),
      ended: matches!(status, "canceled" | "unpaid" | "incomplete_expired"),
      period_end,
      renews: !sub["cancel_at_period_end"].as_bool().unwrap_or(false) && sub["cancel_at"].is_null(),
   }))
}

/// Let the paid month run out without another charge.
pub async fn stop_renewal(secret_key: &str, subscription: &str) -> Result<(), PayError> {
   if !subscription.starts_with("sub_") {
      return Err(PayError("not a subscription id".into()));
   }
   post(
      secret_key,
      &format!("subscriptions/{}", encode(subscription)),
      &[("cancel_at_period_end", "true".to_owned())],
   )
   .await
   .map(|_| ())
}

async fn post(secret_key: &str, path: &str, fields: &[(&str, String)]) -> Result<Value, PayError> {
   let body = form_urlencoded::Serializer::new(String::new())
      .extend_pairs(fields.iter().map(|(key, value)| (*key, value.as_str())))
      .finish();
   let response = HTTP
      .post(format!("{API}/{path}"))
      .bearer_auth(secret_key)
      .header("content-type", "application/x-www-form-urlencoded")
      .body(body)
      .send()
      .await
      .map_err(|err| PayError(format!("stripe request failed: {err}")))?;
   let status = response.status();
   let payload: Value = response.json().await.unwrap_or(Value::Null);
   if !status.is_success() {
      let message = payload["error"]["message"]
         .as_str()
         .unwrap_or("Stripe refused the request");
      return Err(PayError(format!("stripe {status}: {message}")));
   }
   Ok(payload)
}

async fn get(secret_key: &str, path: &str) -> Result<Option<Value>, PayError> {
   let response = HTTP
      .get(format!("{API}/{path}"))
      .bearer_auth(secret_key)
      .send()
      .await
      .map_err(|err| PayError(format!("stripe request failed: {err}")))?;
   let status = response.status();
   if status == reqwest::StatusCode::NOT_FOUND {
      return Ok(None);
   }
   if !status.is_success() {
      return Err(PayError(format!("stripe {status}")));
   }
   Ok(Some(response.json().await.unwrap_or(Value::Null)))
}

fn encode(value: &str) -> String {
   form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
   use std::collections::HashMap;

   use serde_json::json;

   use super::*;

   #[test]
   fn boosts_are_one_time_payments_and_never_replace_a_subscription() {
      let mut order = Order {
         id:           "order".into(),
         provider:     "stripe".into(),
         cents:        995,
         email:        String::new(),
         account_id:   Some(4),
         renewal:      false,
         boost_packs:  Some(2),
         checkout_ref: String::new(),
         paid:         false,
      };
      let fields = |item: &Order| {
         checkout_fields(item, "success", "cancel")
            .into_iter()
            .collect::<HashMap<_, _>>()
      };
      let boost = fields(&order);
      assert_eq!(boost["mode"], "payment");
      assert_eq!(boost["line_items[0][quantity]"], "1");
      assert!(boost["line_items[0][price_data][product_data][name]"].contains("× 2"));
      assert_eq!(boost["line_items[0][price_data][unit_amount]"], "995");
      assert!(
         !boost
            .keys()
            .any(|key| key.contains("recurring") || key.contains("subscription"))
      );
      let mut session = json!({
         "mode": "payment", "payment_status": "paid", "currency": "usd",
         "amount_total": 995, "subscription": "sub_other", "metadata": {"pass_order": "order"}
      });
      assert!(
         paid_details(&session, &order)
            .unwrap()
            .subscription
            .is_none()
      );
      order.boost_packs = None;
      assert!(paid_details(&session, &order).is_none());
      let pass = fields(&order);
      assert_eq!(pass["mode"], "subscription");
      assert_eq!(
         pass["line_items[0][price_data][recurring][interval]"],
         "month"
      );
      session["mode"] = json!("subscription");
      assert_eq!(
         paid_details(&session, &order)
            .unwrap()
            .subscription
            .as_deref(),
         Some("sub_other")
      );
      session["metadata"]["pass_order"] = json!("other");
      assert!(paid_details(&session, &order).is_none());
   }
}
