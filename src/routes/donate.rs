//! Donation checkouts. Provider secrets are read from config and never
//! rendered.

use axum::{
   Form,
   Router,
   body::Bytes,
   extract::{
      OriginalUri,
      State,
   },
   http::{
      HeaderMap,
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse,
      Response,
   },
   routing::{
      get,
      post,
   },
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;
use serde_json::Value;

use crate::{
   AppState,
   donations::{
      self,
      PayError,
   },
   paygate,
   paygate_ledger::{
      CallbackUpdate,
      NewInvoice,
   },
   types::Prefs,
   views::{
      donate as donate_view,
      layout::PageLayout,
   },
};

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/donate", get(donate_page).post(start_donation))
      .route("/donate/thanks", get(thanks))
      .route("/donate/stripe/webhook", post(stripe_webhook))
      .route("/donate/paygate/callback", get(paygate_callback))
      .route("/donate/lzt/callback", post(lzt_callback))
}

#[derive(Debug, Deserialize)]
struct DonateForm {
   amount:   String,
   provider: String,
}

#[derive(Debug, Deserialize)]
struct DonateQuery {
   canceled: Option<String>,
   error:    Option<String>,
}

#[derive(Debug, Deserialize)]
struct ThanksQuery {
   provider:   Option<String>,
   session_id: Option<String>,
   payment_id: Option<String>,
   id:         Option<String>,
}

async fn donate_page(
   State(state): State<AppState>,
   jar: CookieJar,
   axum::extract::Query(query): axum::extract::Query<DonateQuery>,
) -> Response {
   page(
      &state,
      &jar,
      query.error.as_deref(),
      query.canceled.as_deref() == Some("1"),
   )
   .await
}

async fn page(
   state: &AppState,
   jar: &CookieJar,
   message: Option<&str>,
   canceled: bool,
) -> Response {
   let prefs = Prefs::from_cookies(jar, &state.config);
   let progress =
      donations::month_progress(&state.donations, state.config.donations.goal_cents).await;
   let donations = &state.config.donations;
   let content = donate_view::render_donate_page(
      &progress,
      donations.stripe.configured(),
      donations.paygate.card_configured(),
      donations.paygate.crypto_configured(),
      donations.lzt.configured(),
      message,
      canceled,
   );
   let markup = PageLayout::new(&state.config, "Donate", content)
      .description("Donate to keep xitter.cf online")
      .prefs(&prefs)
      .referer("/donate")
      .no_ads()
      .render();
   let mut response = Html(markup.into_string()).into_response();
   response.headers_mut().insert(
      header::CACHE_CONTROL,
      header::HeaderValue::from_static("private, no-store"),
   );
   response
}

async fn start_donation(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<DonateForm>,
) -> Response {
   let cents = match donations::parse_amount_cents(&form.amount) {
      Ok(cents) => cents,
      Err(message) => return page(&state, &jar, Some(message), false).await,
   };
   let provider = form.provider.as_str();
   if !donations::provider_ready(&state.config.donations, provider) {
      return page(
         &state,
         &jar,
         Some("That payment method is not available."),
         false,
      )
      .await;
   }
   if provider == "paygate_card" && cents < paygate::MIN_CARD_CENTS {
      return page(
         &state,
         &jar,
         Some("Card payments through PayGate require a minimum of $2."),
         false,
      )
      .await;
   }
   let id = donations::new_donation_id();
   let base = crate::utils::host::current_origin(state.config.url_prefix());
   let callback_origin = state.config.url_prefix().trim_end_matches('/');
   let cancel = format!("{base}/donate?canceled=1");
   let result = match provider {
      "stripe" => {
         let success =
            format!("{base}/donate/thanks?provider=stripe&session_id={{CHECKOUT_SESSION_ID}}");
         donations::stripe_checkout(
            &state.config.donations.stripe.secret_key,
            &id,
            cents,
            &success,
            &cancel,
         )
         .await
      },
      "paygate_crypto" => {
         let callback = format!("{callback_origin}/donate/paygate/callback?id={id}&mode=crypto");
         let return_path = format!("/donate/thanks?provider=paygate_crypto&id={id}");
         match paygate::crypto_checkout(
            &state.config.donations.paygate,
            cents,
            &base,
            &callback,
            Some(&return_path),
         )
         .await
         {
            Ok(checkout) => {
               state
                  .paygate_ledger
                  .record_created(&NewInvoice {
                     id:              &id,
                     kind:            "donation",
                     provider:        "paygate_crypto",
                     requested_cents: cents,
                     checkout_domain: &checkout.checkout_domain,
                     origin:          &base,
                     email:           "",
                     ipn_token:       &checkout.ipn_token,
                     address_in:      &checkout.address_in,
                  })
                  .await;
               Ok(checkout.url)
            },
            Err(err) => {
               let checkout_domain =
                  paygate::checkout_domain_for_origin(&state.config.donations.paygate, &base)
                     .unwrap_or_default();
               state
                  .paygate_ledger
                  .record_failed(
                     &NewInvoice {
                        id:              &id,
                        kind:            "donation",
                        provider:        "paygate_crypto",
                        requested_cents: cents,
                        checkout_domain: &checkout_domain,
                        origin:          &base,
                        email:           "",
                        ipn_token:       "",
                        address_in:      "",
                     },
                     &err.0,
                  )
                  .await;
               Err(err)
            },
         }
      },
      "paygate_card" => {
         let callback = format!("{callback_origin}/donate/paygate/callback?id={id}&mode=card");
         let return_path = format!("/donate/thanks?provider=paygate_card&id={id}");
         let email = paygate::resolved_card_email(
            "",
            &state.config.donations.paygate,
            &state.config.contact.email,
            &state.config.server.hostname,
         );
         match paygate::card_checkout(
            &state.config.donations.paygate,
            cents,
            &email,
            &base,
            &callback,
            Some(&return_path),
         )
         .await
         {
            Ok(checkout) => {
               state
                  .paygate_ledger
                  .record_created(&NewInvoice {
                     id:              &id,
                     kind:            "donation",
                     provider:        "paygate_card",
                     requested_cents: cents,
                     checkout_domain: &checkout.checkout_domain,
                     origin:          &base,
                     email:           "",
                     ipn_token:       &checkout.ipn_token,
                     address_in:      &checkout.address_in,
                  })
                  .await;
               Ok(checkout.url)
            },
            Err(err) => {
               let checkout_domain =
                  paygate::checkout_domain_for_origin(&state.config.donations.paygate, &base)
                     .unwrap_or_default();
               state
                  .paygate_ledger
                  .record_failed(
                     &NewInvoice {
                        id:              &id,
                        kind:            "donation",
                        provider:        "paygate_card",
                        requested_cents: cents,
                        checkout_domain: &checkout_domain,
                        origin:          &base,
                        email:           "",
                        ipn_token:       "",
                        address_in:      "",
                     },
                     &err.0,
                  )
                  .await;
               Err(err)
            },
         }
      },
      "lzt" => {
         donations::lzt_invoice(
            &state.config.donations.lzt,
            &id,
            cents,
            "Donation to nitter.cf",
            &format!("{base}/donate/thanks?provider=lzt&payment_id={id}"),
            &format!("{base}/donate/lzt/callback"),
         )
         .await
      },
      _ => Err(PayError("unknown provider".into())),
   };
   match result {
      Ok(url) => {
         state.donations.remember_pending(&id, provider, cents).await;
         checkout_handoff(&state, &jar, &url)
      },
      Err(err) => {
         tracing::warn!(provider, "donation checkout failed: {}", err.0);
         page(
            &state,
            &jar,
            Some("The payment service did not start a checkout. Try again, or use another method."),
            false,
         )
         .await
      },
   }
}

fn checkout_handoff(state: &AppState, jar: &CookieJar, url: &str) -> Response {
   let prefs = Prefs::from_cookies(jar, &state.config);
   let markup = PageLayout::new(
      &state.config,
      "Checkout",
      donate_view::render_checkout_handoff(url),
   )
   .prefs(&prefs)
   .referer("/donate")
   .no_ads()
   .render();
   let mut response = Html(markup.into_string()).into_response();
   let headers = response.headers_mut();
   headers.insert(
      header::CACHE_CONTROL,
      header::HeaderValue::from_static("private, no-store"),
   );
   if let Ok(refresh) = header::HeaderValue::from_str(&format!("0; url={url}")) {
      headers.insert(header::REFRESH, refresh);
   }
   response
}

async fn thanks(
   State(state): State<AppState>,
   jar: CookieJar,
   axum::extract::Query(query): axum::extract::Query<ThanksQuery>,
) -> Response {
   let provider = query.provider.unwrap_or_default();
   let mut confirmed = false;
   if provider == "stripe"
      && let Some(session_id) = query.session_id.as_deref()
      && let Ok(Some((id, cents, reference))) =
         donations::stripe_paid_session(&state.config.donations.stripe.secret_key, session_id).await
   {
      state
         .donations
         .mark_paid(&id, "stripe", &reference, cents)
         .await;
      confirmed = true;
   }
   if provider == "lzt"
      && let Some(payment_id) = query.payment_id.as_deref()
      && donations::valid_donation_id(payment_id)
      && let Ok(Some((converted, reference))) =
         donations::lzt_paid_invoice(&state.config.donations.lzt.access_token, payment_id).await
   {
      let billed = state.donations.cents_for(payment_id).await.unwrap_or(0);
      let cents = donations::lzt_settle_cents(billed, converted);
      if cents > 0 {
         state
            .donations
            .mark_paid(payment_id, "lzt", &reference, cents)
            .await;
         confirmed = true;
      }
   }
   if matches!(provider.as_str(), "paygate_crypto" | "paygate_card")
      && let Some(donation_id) = query.id.as_deref()
      && donations::valid_donation_id(donation_id)
      && state.paygate_ledger.is_paid(donation_id).await
   {
      confirmed = true;
   }
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let content = donate_view::render_thanks(confirmed, &provider);
   let markup = PageLayout::new(&state.config, "Thank you", content)
      .description("Thank you for donating to xitter.cf")
      .prefs(&prefs)
      .referer("/donate")
      .no_ads()
      .render();
   Html(markup.into_string()).into_response()
}

async fn stripe_webhook(
   State(state): State<AppState>,
   headers: HeaderMap,
   body: Bytes,
) -> Response {
   let secret = &state.config.donations.stripe.webhook_secret;
   if secret.is_empty() {
      return StatusCode::SERVICE_UNAVAILABLE.into_response();
   }
   let signature = headers
      .get("stripe-signature")
      .and_then(|value| value.to_str().ok())
      .unwrap_or("");
   if !donations::stripe_signature_ok(&body, signature, secret) {
      return StatusCode::BAD_REQUEST.into_response();
   }
   let Ok(event) = serde_json::from_slice::<Value>(&body) else {
      return StatusCode::BAD_REQUEST.into_response();
   };
   if event["type"] != "checkout.session.completed" {
      return StatusCode::OK.into_response();
   }
   let session = &event["data"]["object"];
   if session["payment_status"] != "paid" {
      return StatusCode::OK.into_response();
   }
   let id = session["metadata"]["donation_id"]
      .as_str()
      .or_else(|| session["client_reference_id"].as_str())
      .unwrap_or("");
   let cents = session["amount_total"].as_i64().unwrap_or(0);
   let reference = session["id"].as_str().unwrap_or("");
   if donations::valid_donation_id(id) && cents > 0 && !reference.is_empty() {
      state
         .donations
         .mark_paid(id, "stripe", reference, cents)
         .await;
      tracing::info!(donation_id = id, cents, "stripe donation paid");
   }
   StatusCode::OK.into_response()
}

fn no_store(mut response: Response) -> Response {
   response.headers_mut().insert(
      header::CACHE_CONTROL,
      header::HeaderValue::from_static("private, no-store"),
   );
   response
}

async fn paygate_callback(
   State(state): State<AppState>,
   OriginalUri(uri): OriginalUri,
   headers: HeaderMap,
) -> Response {
   let paygate_cfg = &state.config.donations.paygate;
   if !paygate_cfg.configured() {
      return no_store(StatusCode::SERVICE_UNAVAILABLE.into_response());
   }
   let callback_base = format!(
      "{}/donate/paygate/callback",
      state.config.url_prefix().trim_end_matches('/')
   );
   if !paygate::verify_callback_signature(paygate_cfg, &callback_base, uri.query(), &headers).await
   {
      tracing::warn!("paygate donation callback signature rejected");
      return no_store(StatusCode::FORBIDDEN.into_response());
   }
   let Some(cb) = uri.query().and_then(|qs| paygate::parse_callback(qs, "id")) else {
      return no_store(StatusCode::BAD_REQUEST.into_response());
   };
   if !donations::valid_donation_id(&cb.id) {
      return no_store(StatusCode::BAD_REQUEST.into_response());
   }
   let provider = if cb.mode == "card" {
      "paygate_card"
   } else {
      "paygate_crypto"
   };
   if cb.pending {
      let requested_cents = state.donations.cents_for(&cb.id).await.unwrap_or(0);
      state
         .paygate_ledger
         .record_sent(&CallbackUpdate {
            id:                   &cb.id,
            kind:                 "donation",
            provider,
            status:               "sent",
            requested_cents,
            received_cents:       0,
            coin:                 &cb.coin,
            value_coin:           &cb.value_coin_raw,
            value_forwarded_coin: "",
            txid_in:              &cb.txid_in,
            txid_out:             "",
            address_in:           &cb.address_in,
            origin:               state.config.url_prefix(),
         })
         .await;
      return no_store((StatusCode::OK, "ok").into_response());
   }
   let cents = match paygate::received_usd_cents(paygate_cfg, &cb.coin, cb.value_coin).await {
      Ok(cents) => cents,
      Err(err) => {
         tracing::warn!(
            donation_id = cb.id,
            coin = cb.coin,
            "paygate donation price lookup failed: {}",
            err.0
         );
         return no_store(StatusCode::SERVICE_UNAVAILABLE.into_response());
      },
   };
   let requested_cents = state.donations.cents_for(&cb.id).await.unwrap_or(cents);
   state
      .donations
      .mark_paid(&cb.id, provider, cb.reference(), cents)
      .await;
   state
      .paygate_ledger
      .record_callback(&CallbackUpdate {
         id:                   &cb.id,
         kind:                 "donation",
         provider,
         status:               "paid",
         requested_cents,
         received_cents:       cents,
         coin:                 &cb.coin,
         value_coin:           &cb.value_coin_raw,
         value_forwarded_coin: &cb.value_forwarded_coin,
         txid_in:              &cb.txid_in,
         txid_out:             &cb.txid_out,
         address_in:           &cb.address_in,
         origin:               state.config.url_prefix(),
      })
      .await;
   tracing::info!(
      donation_id = cb.id,
      provider,
      coin = cb.coin,
      address_in = cb.address_in,
      cents,
      "paygate donation received"
   );
   no_store((StatusCode::OK, "ok").into_response())
}

async fn lzt_callback(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
   let secret = &state.config.donations.lzt.secret_key;
   if secret.is_empty() {
      return StatusCode::SERVICE_UNAVAILABLE.into_response();
   }
   let provided = headers
      .get("x-secret-key")
      .and_then(|value| value.to_str().ok())
      .unwrap_or("");
   if !donations::lzt_secret_ok(provided, secret) {
      tracing::warn!("lzt callback rejected");
      return StatusCode::UNAUTHORIZED.into_response();
   }
   let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
      return StatusCode::BAD_REQUEST.into_response();
   };
   let invoice = if payload.get("invoice").is_some() {
      &payload["invoice"]
   } else {
      &payload
   };
   let status = invoice["status"]
      .as_str()
      .unwrap_or("")
      .to_ascii_lowercase();
   if status != "paid" {
      return StatusCode::OK.into_response();
   }
   let id = invoice["payment_id"].as_str().unwrap_or("");
   let reference = invoice["invoice_id"]
      .as_i64()
      .map(|value| value.to_string())
      .or_else(|| invoice["invoice_id"].as_str().map(str::to_owned))
      .unwrap_or_else(|| id.to_owned());
   let billed = state.donations.cents_for(id).await.unwrap_or(0);
   let cents = match donations::lzt_invoice_usd_cents(
      &state.config.donations.lzt.access_token,
      invoice,
   )
   .await
   {
      Ok(converted) => donations::lzt_settle_cents(billed, converted),
      Err(err) => {
         tracing::warn!(donation_id = id, "lzt donation amount not converted: {}", err.0);
         if billed > 0 {
            billed
         } else {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
         }
      },
   };
   if donations::valid_donation_id(id) && cents > 0 {
      state
         .donations
         .mark_paid(id, "lzt", &reference, cents)
         .await;
      tracing::info!(donation_id = id, cents, "lzt donation paid");
   }
   StatusCode::OK.into_response()
}
