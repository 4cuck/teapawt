//! Storefront HTTP routes (`/accounts*`) and Admin shop routes (`/admin/stats/shop*`).

use std::net::SocketAddr;

use axum::{
   Form,
   Json,
   Router,
   body::Bytes,
   extract::{
      ConnectInfo,
      OriginalUri,
      Path,
      Query,
      State,
   },
   handler::Handler,
   http::{
      HeaderMap,
      HeaderValue,
      StatusCode,
      header,
   },
   middleware,
   response::{
      Html,
      IntoResponse as _,
      Redirect,
      Response,
   },
   routing::{
      MethodRouter,
      get,
      post,
   },
};
use axum_extra::extract::{
   CookieJar,
   cookie::{
      Cookie,
      SameSite,
   },
};
use serde::Deserialize;
use serde_json::Value;
use time::Duration;

use super::{
   admin_stats::forbidden_html,
   import::{
      administrator,
      cross_origin,
   },
   middleware::same_origin_guard,
};
use crate::{
   AppState,
   account_shop::{
      self,
      CHECK_COOKIE,
      ORDER_COOKIE,
      SESSION_COOKIE,
      SESSION_DAYS,
      SalePoolKind,
      ShopError,
      format_usd_cents,
   },
   donations,
   paygate,
   paygate_ledger::CallbackUpdate,
   types::{
      AccountPool,
      Prefs,
   },
   utils::host::current_origin,
   views::{
      account_shop as view,
      admin_stats::shop as admin_view,
      layout::PageLayout,
      pass::{
         Methods,
         Notice,
         Tone,
      },
   },
};

const NEW_NUM_COOKIE: &str = "shop_new_num";

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/accounts", get(shop_page))
      .route("/accounts/new", guarded(new_account))
      .route("/accounts/login", guarded(login))
      .route("/accounts/logout", guarded(logout))
      .route("/accounts/buy", guarded(buy))
      .route("/accounts/return", get(back_from_checkout))
      .route("/accounts/order/{id}/download", get(download_order))
      .route("/accounts/paygate/callback", get(paygate_callback))
      .route("/accounts/lzt/callback", post(lzt_callback))
      .route(admin_view::SHOP_ADMIN_PATH, get(admin_page))
      .route("/admin/stats/shop/price", guarded(admin_set_price))
      .route("/admin/stats/shop/audit", guarded(admin_audit_selling))
      .route("/admin/stats/shop/harvest-suspended", guarded(admin_harvest_suspended))
      .route("/admin/stats/shop/move", guarded(admin_move_pool))
      .route("/admin/stats/shop/export", get(admin_export_pool))
}

fn guarded<H, T>(handler: H) -> MethodRouter<AppState>
where
   H: Handler<T, AppState>,
   T: 'static,
{
   post(handler).route_layer(middleware::from_fn(same_origin_guard))
}

fn private(mut response: Response) -> Response {
   let headers = response.headers_mut();
   headers.insert(
      header::CACHE_CONTROL,
      HeaderValue::from_static("private, no-store"),
   );
   headers.insert(
      "cloudflare-cdn-cache-control",
      HeaderValue::from_static("no-store"),
   );
   headers.insert("cdn-cache-control", HeaderValue::from_static("no-store"));
   response
}

fn see(path: &str) -> Response {
   private(Redirect::to(path).into_response())
}

fn see_note(key: &str) -> Response {
   see(&format!("/accounts?note={key}"))
}

fn client_ip(state: &AppState, headers: &HeaderMap, addr: Option<SocketAddr>) -> String {
   if let Some(ip) = headers
      .get("cf-connecting-ip")
      .and_then(|v| v.to_str().ok())
      .map(str::trim)
      .filter(|s| !s.is_empty())
   {
      return ip.to_owned();
   }
   let _ = state;
   addr.map(|a| a.ip().to_string()).unwrap_or_default()
}

fn methods_for(state: &AppState) -> Methods {
   let keys = &state.config.donations;
   Methods {
      card:         keys.stripe.configured(),
      paygate_card: keys.paygate.card_configured(),
      crypto:       keys.paygate.crypto_configured(),
      lzt:          keys.lzt.configured(),
   }
}

fn cookie(
   state: &AppState,
   name: &'static str,
   value: String,
   max_age: Duration,
) -> Cookie<'static> {
   let secure = state.config.url_prefix().starts_with("https://");
   Cookie::build((name, value))
      .path("/accounts")
      .http_only(true)
      .same_site(SameSite::Lax)
      .secure(secure)
      .max_age(max_age)
      .build()
}

fn note_for(key: &str) -> Option<Notice> {
   use Tone::{
      Bad,
      Good,
      Info,
   };
   let (tone, text) = match key {
      "created" => (
         Good,
         "Anonymized account number generated. Save it immediately — we do not track emails.",
      ),
      "logged-in" => (Good, "Signed in with your anonymized account number."),
      "bad-number" => (
         Bad,
         "That 16-digit account number was not found. Double-check all 16 digits.",
      ),
      "logged-out" => (Info, "Signed out."),
      "canceled" => (Info, "The payment was canceled. Nothing was charged."),
      "method" => (Bad, "That payment method is not available."),
      "qty" => (Bad, "Invalid quantity requested."),
      "stock" => (Bad, "Not enough accounts available in the for-sale pool right now."),
      "card-min" => (
         Bad,
         "PayGate Card / PayPal requires at least $2.00 total. Increase quantity or use Crypto.",
      ),
      "busy" => (Bad, "Too many requests from this address. Try again in a few minutes."),
      "checkout" => (Bad, "Payment service could not start checkout. Try another method."),
      "cookies" => (Bad, "Your browser blocked cookies. Allow cookies for this site to order."),
      "unavailable" => (Bad, "Something went wrong on our side. Try again in a minute."),
      _ => return None,
   };
   Some(Notice { tone, text })
}

#[derive(Deserialize)]
struct ShopQuery {
   note: Option<String>,
}

async fn shop_page(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<ShopQuery>,
) -> Response {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let stats = state.accounts.stats().await.unwrap_or_default();
   let signed_in_account = state.account_shop.signed_in(&jar).await;
   let orders = match signed_in_account {
      Some(acct_id) => state.account_shop.orders_for_account(acct_id).await.unwrap_or_default(),
      None => Vec::new(),
   };
   let new_num = jar
      .get(NEW_NUM_COOKIE)
      .map(Cookie::value)
      .and_then(account_shop::normalize_account_number);
   let methods = methods_for(&state);
   let page = view::ShopPage {
      unit_cents: state.account_shop.price_cents(),
      suspended_unit_cents: state.account_shop.suspended_price_cents(),
      selling_count: stats.selling,
      selling_suspended_count: stats.selling_suspended,
      reserve_count: stats.reserve,
      methods: &methods,
      signed_in_account,
      new_account_number: new_num.as_deref(),
      orders: &orders,
      notice: query.note.as_deref().and_then(note_for),
   };
   let jar = jar.add(cookie(&state, CHECK_COOKIE, "1".to_owned(), Duration::days(1)));
   let markup = PageLayout::new(&state.config, "Buy Android X Accounts", view::render_shop(&page))
      .description("Android X accounts with OAuth, cookies, and anonymized Mullvad-style order tracking.")
      .prefs(&prefs)
      .referer("/accounts")
      .no_ads()
      .render();
   private((jar, Html(markup.into_string())).into_response())
}

async fn new_account(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   ConnectInfo(addr): ConnectInfo<SocketAddr>,
) -> Response {
   let ip = client_ip(&state, &headers, Some(addr));
   match state.account_shop.create_account(&ip).await {
      Ok((_, number, session_tok)) => {
         let jar = jar
            .add(cookie(
               &state,
               SESSION_COOKIE,
               session_tok,
               Duration::days(SESSION_DAYS),
            ))
            .add(cookie(&state, NEW_NUM_COOKIE, number, Duration::minutes(30)));
         private((jar, Redirect::to("/accounts?note=created")).into_response())
      },
      Err(ShopError::RateLimited) => see_note("busy"),
      Err(err) => {
         tracing::warn!("account shop create_account failed: {err}");
         see_note("unavailable")
      },
   }
}

#[derive(Deserialize)]
struct LoginForm {
   #[serde(default)]
   account_number: String,
}

async fn login(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   ConnectInfo(addr): ConnectInfo<SocketAddr>,
   Form(form): Form<LoginForm>,
) -> Response {
   let ip = client_ip(&state, &headers, Some(addr));
   match state.account_shop.login(&form.account_number, &ip).await {
      Ok(Some((_, session_tok))) => {
         let jar = jar
            .add(cookie(
               &state,
               SESSION_COOKIE,
               session_tok,
               Duration::days(SESSION_DAYS),
            ))
            .remove(Cookie::build((NEW_NUM_COOKIE, "")).path("/accounts"));
         private((jar, Redirect::to("/accounts?note=logged-in")).into_response())
      },
      Ok(None) => see_note("bad-number"),
      Err(ShopError::RateLimited) => see_note("busy"),
      Err(err) => {
         tracing::warn!("account shop login failed: {err}");
         see_note("unavailable")
      },
   }
}

async fn logout(State(state): State<AppState>, jar: CookieJar) -> Response {
   state.account_shop.logout(&jar).await;
   let jar = jar
      .remove(Cookie::build((SESSION_COOKIE, "")).path("/accounts"))
      .remove(Cookie::build((NEW_NUM_COOKIE, "")).path("/accounts"));
   private((jar, Redirect::to("/accounts?note=logged-out")).into_response())
}

#[derive(Deserialize)]
struct BuyForm {
   provider: String,
   #[serde(default = "default_pool_kind")]
   pool:     String,
   #[serde(default = "default_qty")]
   quantity: i32,
}

fn default_pool_kind() -> String {
   "selling".to_owned()
}

const fn default_qty() -> i32 {
   1
}

async fn buy(
   State(state): State<AppState>,
   mut jar: CookieJar,
   headers: HeaderMap,
   ConnectInfo(addr): ConnectInfo<SocketAddr>,
   Form(form): Form<BuyForm>,
) -> Response {
   if jar.get(CHECK_COOKIE).is_none() {
      return see_note("cookies");
   }
   let ip = client_ip(&state, &headers, Some(addr));
   let provider = form.provider.trim();
   if !state.account_shop.provider_ready(provider) {
      return see_note("method");
   }

   let account_id = match state.account_shop.signed_in(&jar).await {
      Some(id) => id,
      None => match state.account_shop.create_account(&ip).await {
         Ok((id, number, session_tok)) => {
            jar = jar
               .add(cookie(
                  &state,
                  SESSION_COOKIE,
                  session_tok,
                  Duration::days(SESSION_DAYS),
               ))
               .add(cookie(&state, NEW_NUM_COOKIE, number, Duration::minutes(30)));
            id
         },
         Err(ShopError::RateLimited) => return see_note("busy"),
         Err(err) => {
            tracing::warn!("auto account create on buy failed: {err}");
            return see_note("unavailable");
         },
      },
   };

   let origin = current_origin(state.config.url_prefix());
   let sale_pool = SalePoolKind::parse(&form.pool);
   let (order_id, claim) = match state
      .account_shop
      .create_order(account_id, provider, sale_pool, form.quantity, &origin, &ip)
      .await
   {
      Ok(created) => created,
      Err(ShopError::InvalidQuantity) => return private((jar, Redirect::to("/accounts?note=qty")).into_response()),
      Err(ShopError::InsufficientStock { .. }) => {
         return private((jar, Redirect::to("/accounts?note=stock")).into_response());
      },
      Err(ShopError::CardMinimum { .. }) => {
         return private((jar, Redirect::to("/accounts?note=card-min")).into_response());
      },
      Err(ShopError::RateLimited) => return private((jar, Redirect::to("/accounts?note=busy")).into_response()),
      Err(ShopError::ProviderUnavailable) => {
         return private((jar, Redirect::to("/accounts?note=method")).into_response());
      },
      Err(err) => {
         tracing::warn!("account shop create_order failed: {err}");
         return private((jar, Redirect::to("/accounts?note=unavailable")).into_response());
      },
   };

   match state.account_shop.checkout(&order_id, &origin).await {
      Ok(url) => {
         let jar = jar.add(cookie(
            &state,
            ORDER_COOKIE,
            format!("{order_id}.{claim}"),
            Duration::days(7),
         ));
         let prefs = Prefs::from_cookies(&jar, &state.config);
         let markup = PageLayout::new(
            &state.config,
            "Checkout",
            view::render_checkout_handoff(&url),
         )
         .description("Android account checkout")
         .prefs(&prefs)
         .no_ads()
         .render();
         let mut resp = Html(markup.into_string()).into_response();
         if let Ok(refresh) = HeaderValue::from_str(&format!("0; url={url}")) {
            resp.headers_mut().insert(header::REFRESH, refresh);
         }
         private((jar, resp).into_response())
      },
      Err(err) => {
         tracing::warn!(provider, order = order_id, "account shop checkout failed: {err}");
         private((jar, Redirect::to("/accounts?note=checkout")).into_response())
      },
   }
}

#[derive(Deserialize)]
struct ReturnQuery {
   order:      Option<String>,
   session_id: Option<String>,
}

fn order_cookie(jar: &CookieJar) -> Option<(&str, &str)> {
   jar.get(ORDER_COOKIE)?
      .value()
      .split_once('.')
      .filter(|(id, claim)| account_shop::valid_order_id(id) && account_shop::valid_token(claim))
}

async fn back_from_checkout(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<ReturnQuery>,
) -> Response {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let Some(order_id) = query.order.filter(|id| account_shop::valid_order_id(id)) else {
      let markup = PageLayout::new(
         &state.config,
         "Account Order",
         view::render_return(&view::ReturnPage::Unknown),
      )
      .prefs(&prefs)
      .no_ads()
      .render();
      return private(Html(markup.into_string()).into_response());
   };

   let mut order = match state.account_shop.order(&order_id).await {
      Ok(Some(o)) => o,
      Ok(None) => {
         let markup = PageLayout::new(
            &state.config,
            "Account Order",
            view::render_return(&view::ReturnPage::Unknown),
         )
         .prefs(&prefs)
         .no_ads()
         .render();
         return private(Html(markup.into_string()).into_response());
      },
      Err(_) => return see_note("unavailable"),
   };

   if !order.paid
      && state
         .account_shop
         .check_order(&order, query.session_id.as_deref())
         .await
      && let Ok(Some(updated)) = state.account_shop.order(&order_id).await
   {
      order = updated;
   }

   let new_num = jar
      .get(NEW_NUM_COOKIE)
      .map(Cookie::value)
      .and_then(account_shop::normalize_account_number);

   if !order.paid {
      let refresh = maud::html! { meta http-equiv="refresh" content="6"; };
      let markup = PageLayout::new(
         &state.config,
         "Waiting for payment",
         view::render_return(&view::ReturnPage::Waiting {
            order: &order,
            new_account_number: new_num.as_deref(),
         }),
      )
      .prefs(&prefs)
      .head_extra(&refresh)
      .no_ads()
      .render();
      return private((jar, Html(markup.into_string())).into_response());
   }

   // Ensure caller owns either the signed-in account OR the matching order claim cookie.
   let signed_in = state.account_shop.signed_in(&jar).await;
   let has_claim = order_cookie(&jar)
      .filter(|(id, _)| *id == order.id)
      .is_some();
   let claim_ok = if has_claim {
      let (_, claim) = order_cookie(&jar).expect("checked");
      state.account_shop.claim_matches(&order.id, claim).await
   } else {
      false
   };
   if signed_in != Some(order.account_id) && !claim_ok {
      let markup = PageLayout::new(
         &state.config,
         "Account Order",
         view::render_return(&view::ReturnPage::Unknown),
      )
      .prefs(&prefs)
      .no_ads()
      .render();
      return private(Html(markup.into_string()).into_response());
   }

   // Retry fulfillment idempotently if paid but interrupted before delivery finished.
   if order.fulfilled_at == 0 && order.delivered_count < order.quantity {
      let _ = state
         .account_shop
         .settle_and_fulfill(&order.id, &order.provider, "return-retry", order.cents)
         .await;
   }

   let Some(view_data) = state
      .account_shop
      .order_with_deliveries(&order.id)
      .await
      .ok()
      .flatten()
   else {
      return see_note("unavailable");
   };

   let markup = PageLayout::new(
      &state.config,
      "Accounts Ready",
      view::render_return(&view::ReturnPage::Delivered {
         view:               &view_data,
         new_account_number: new_num.as_deref(),
      }),
   )
   .prefs(&prefs)
   .no_ads()
   .render();
   private((jar, Html(markup.into_string())).into_response())
}

#[derive(Deserialize)]
struct DownloadQuery {
   #[serde(default = "default_txt")]
   format: String,
}

fn default_txt() -> String {
   "txt".to_owned()
}

async fn download_order(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(order_id): Path<String>,
   Query(q): Query<DownloadQuery>,
) -> Response {
   if !account_shop::valid_order_id(&order_id) {
      return StatusCode::NOT_FOUND.into_response();
   }
   let Some(view_data) = state
      .account_shop
      .order_with_deliveries(&order_id)
      .await
      .ok()
      .flatten()
   else {
      return StatusCode::NOT_FOUND.into_response();
   };
   let signed_in = state.account_shop.signed_in(&jar).await;
   let claim_ok = match order_cookie(&jar).filter(|(id, _)| *id == order_id) {
      Some((_, claim)) => state.account_shop.claim_matches(&order_id, claim).await,
      None => false,
   };
   if signed_in != Some(view_data.order.account_id) && !claim_ok {
      return StatusCode::FORBIDDEN.into_response();
   }

   if q.format.eq_ignore_ascii_case("json") {
      let payload = serde_json::json!({
         "order_id": view_data.order.id,
         "quantity": view_data.order.quantity,
         "delivered_count": view_data.order.delivered_count,
         "accounts": view_data.deliveries.iter().map(|d| {
            serde_json::json!({
               "username": d.vault.username,
               "password": d.vault.password,
               "email": d.vault.email,
               "email_password": d.vault.email_password,
               "phone": d.vault.phone,
               "user_id": d.vault.user_id,
               "oauth_token": d.vault.oauth_token,
               "oauth_secret": d.vault.oauth_secret,
               "auth_token": d.vault.auth_token,
               "ct0": d.vault.ct0,
               "cookies": d.vault.merged_cookies(),
               "cookie_header": d.vault.cookies_header(),
               "line": d.vault.format_export_line(),
               "extra": d.vault.extra,
            })
         }).collect::<Vec<_>>()
      });
      let mut resp = Json(payload).into_response();
      if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{order_id}-accounts.json\"")) {
         resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
      }
      return private(resp);
   }

   let text = view_data
      .deliveries
      .iter()
      .map(|d| d.vault.format_export_line())
      .collect::<Vec<_>>()
      .join("\n");
   let mut resp = (
      StatusCode::OK,
      [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
      text,
   )
      .into_response();
   if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{order_id}-accounts.txt\"")) {
      resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
   }
   private(resp)
}

async fn paygate_callback(
   State(state): State<AppState>,
   OriginalUri(uri): OriginalUri,
   headers: HeaderMap,
) -> Response {
   let paygate_cfg = &state.config.donations.paygate;
   if !paygate_cfg.configured() {
      return private(StatusCode::SERVICE_UNAVAILABLE.into_response());
   }
   let callback_base = format!(
      "{}/accounts/paygate/callback",
      state.config.url_prefix().trim_end_matches('/')
   );
   if !paygate::verify_callback_signature(paygate_cfg, &callback_base, uri.query(), &headers).await
   {
      tracing::warn!("account shop paygate callback signature rejected");
      return private(StatusCode::FORBIDDEN.into_response());
   }
   let Some(cb) = uri.query().and_then(|qs| paygate::parse_callback(qs, "order")) else {
      return private(StatusCode::BAD_REQUEST.into_response());
   };
   if !account_shop::valid_order_id(&cb.id) {
      return private(StatusCode::BAD_REQUEST.into_response());
   }

   if cb.pending {
      if let Ok(Some(order)) = state.account_shop.order(&cb.id).await
         && matches!(order.provider.as_str(), "paygate_crypto" | "paygate_card")
         && !order.paid
      {
         state
            .paygate_ledger
            .record_sent(&CallbackUpdate {
               id:                   &order.id,
               kind:                 "account_shop",
               provider:             &order.provider,
               status:               "sent",
               requested_cents:      order.cents,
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
      }
      return private((StatusCode::OK, "ok").into_response());
   }

   let order = match state.account_shop.order(&cb.id).await {
      Ok(Some(o)) => o,
      Ok(None) => return private((StatusCode::OK, "ok").into_response()),
      Err(err) => {
         tracing::warn!(order = cb.id, "account shop order not read on callback: {err}");
         return private(StatusCode::SERVICE_UNAVAILABLE.into_response());
      },
   };
   if !matches!(order.provider.as_str(), "paygate_crypto" | "paygate_card") {
      return private((StatusCode::OK, "ok").into_response());
   }
   if order.paid && order.fulfilled_at > 0 {
      return private((StatusCode::OK, "ok").into_response());
   }

   let received_cents =
      match paygate::received_usd_cents(paygate_cfg, &cb.coin, cb.value_coin).await {
         Ok(cents) => cents,
         Err(err) => {
            tracing::warn!(order = cb.id, coin = cb.coin, "account shop paygate price lookup failed: {}", err.0);
            return private(StatusCode::SERVICE_UNAVAILABLE.into_response());
         },
      };
   let Some(settlement_cents) =
      paygate::pass_settlement_cents(&order.provider, received_cents, order.cents)
   else {
      state
         .paygate_ledger
         .record_callback(&CallbackUpdate {
            id:                   &order.id,
            kind:                 "account_shop",
            provider:             &order.provider,
            status:               "short",
            requested_cents:      order.cents,
            received_cents,
            coin:                 &cb.coin,
            value_coin:           &cb.value_coin_raw,
            value_forwarded_coin: &cb.value_forwarded_coin,
            txid_in:              &cb.txid_in,
            txid_out:             &cb.txid_out,
            address_in:           &cb.address_in,
            origin:               state.config.url_prefix(),
         })
         .await;
      return private((StatusCode::OK, "ok").into_response());
   };

   if state
      .account_shop
      .settle_and_fulfill(&order.id, &order.provider, cb.reference(), settlement_cents)
      .await
      .is_err()
   {
      return private(StatusCode::SERVICE_UNAVAILABLE.into_response());
   }

   state
      .paygate_ledger
      .record_callback(&CallbackUpdate {
         id:                   &order.id,
         kind:                 "account_shop",
         provider:             &order.provider,
         status:               "paid",
         requested_cents:      order.cents,
         received_cents,
         coin:                 &cb.coin,
         value_coin:           &cb.value_coin_raw,
         value_forwarded_coin: &cb.value_forwarded_coin,
         txid_in:              &cb.txid_in,
         txid_out:             &cb.txid_out,
         address_in:           &cb.address_in,
         origin:               state.config.url_prefix(),
      })
      .await;
   private((StatusCode::OK, "ok").into_response())
}

async fn lzt_callback(
   State(state): State<AppState>,
   headers: HeaderMap,
   body: Bytes,
) -> Response {
   let secret = &state.config.donations.lzt.secret_key;
   if secret.is_empty() {
      return StatusCode::SERVICE_UNAVAILABLE.into_response();
   }
   let provided = headers
      .get("x-secret-key")
      .and_then(|v| v.to_str().ok())
      .unwrap_or("");
   if !donations::lzt_secret_ok(provided, secret) {
      return StatusCode::UNAUTHORIZED.into_response();
   }
   let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
      return StatusCode::BAD_REQUEST.into_response();
   };
   let invoice = payload.get("invoice").unwrap_or(&payload);
   let order_id = invoice["payment_id"].as_str().unwrap_or("");
   if account_shop::valid_order_id(order_id)
      && let Ok(Some(order)) = state.account_shop.order(order_id).await
      && !order.paid
   {
      state.account_shop.check_order(&order, None).await;
   }
   StatusCode::OK.into_response()
}

// ── Admin Routes (/admin/stats/shop*) ───────────────────────────────────────

#[derive(Deserialize)]
struct AdminShopQuery {
   ok:  Option<String>,
   err: Option<String>,
}

async fn admin_page(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(q): Query<AdminShopQuery>,
) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return forbidden_html(&theme);
   }
   let stats = state.accounts.stats().await.unwrap_or_default();
   let orders = state.account_shop.recent_orders_admin(50).await.unwrap_or_default();
   let notice = q
      .ok
      .as_deref()
      .map(|m| (true, m))
      .or_else(|| q.err.as_deref().map(|m| (false, m)));
   let page = admin_view::AdminShopPage {
      unit_cents: state.account_shop.price_cents(),
      suspended_unit_cents: state.account_shop.suspended_price_cents(),
      stats,
      orders: &orders,
      notice,
   };
   private(Html(admin_view::shop_admin(&theme, &page).into_string()).into_response())
}

#[derive(Deserialize)]
struct PriceForm {
   price_usd:           String,
   #[serde(default)]
   suspended_price_usd: String,
}

async fn admin_set_price(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Form(form): Form<PriceForm>,
) -> Response {
   if cross_origin(&headers, &current_origin(state.config.url_prefix()))
      || !administrator(&state, &jar).await
   {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Some(cents) = parse_usd_cents(&form.price_usd) else {
      return see("/admin/stats/shop?err=Enter+a+valid+active+USD+price+such+as+0.20");
   };
   let susp_cents = if form.suspended_price_usd.trim().is_empty() {
      state.account_shop.suspended_price_cents()
   } else {
      let Some(parsed) = parse_usd_cents(&form.suspended_price_usd) else {
         return see("/admin/stats/shop?err=Enter+a+valid+suspended+USD+price+such+as+0.01");
      };
      parsed
   };
   match state.account_shop.set_prices_cents(cents, susp_cents).await {
      Ok(()) => {
         let msg: String = form_urlencoded::byte_serialize(
            format!(
               "Updated prices: {} active / {} suspended.",
               format_usd_cents(cents),
               format_usd_cents(susp_cents)
            )
            .as_bytes(),
         )
         .collect();
         see(&format!("/admin/stats/shop?ok={msg}"))
      },
      Err(err) => {
         let msg: String = form_urlencoded::byte_serialize(err.to_string().as_bytes()).collect();
         see(&format!("/admin/stats/shop?err={msg}"))
      },
   }
}

#[derive(Deserialize)]
struct AuditForm {
   #[serde(default = "default_pool_kind")]
   pool: String,
}

async fn admin_audit_selling(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Form(form): Form<AuditForm>,
) -> Response {
   if cross_origin(&headers, &current_origin(state.config.url_prefix()))
      || !administrator(&state, &jar).await
   {
      return StatusCode::FORBIDDEN.into_response();
   }
   let target_pool = match AccountPool::parse(&form.pool) {
      Some(AccountPool::SellingSuspended) => AccountPool::SellingSuspended,
      _ => AccountPool::Selling,
   };
   match state.account_shop.audit_selling_pool(target_pool, 25).await {
      Ok(sum) => {
         let msg: String = form_urlencoded::byte_serialize(
            format!(
               "Checked {} {} account(s): {} valid, {} moved to suspended, {} retired invalid, {} transient.",
               sum.checked,
               target_pool.as_str(),
               sum.valid,
               sum.suspended,
               sum.invalid,
               sum.transient
            )
            .as_bytes(),
         )
         .collect();
         see(&format!("/admin/stats/shop?ok={msg}"))
      },
      Err(err) => {
         let msg: String = form_urlencoded::byte_serialize(err.to_string().as_bytes()).collect();
         see(&format!("/admin/stats/shop?err={msg}"))
      },
   }
}

#[derive(Deserialize)]
struct HarvestForm {
   #[serde(default = "default_harvest_count")]
   count: usize,
}

const fn default_harvest_count() -> usize {
   200
}

async fn admin_harvest_suspended(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Form(form): Form<HarvestForm>,
) -> Response {
   if cross_origin(&headers, &current_origin(state.config.url_prefix()))
      || !administrator(&state, &jar).await
   {
      return StatusCode::FORBIDDEN.into_response();
   }
   let count = form.count.clamp(1, 5000);
   match state
      .accounts
      .harvest_operational_suspended_to_selling(count)
      .await
   {
      Ok(ids) => {
         if !ids.is_empty() {
            state.api.sessions.remove_sessions(&ids);
         }
         let msg: String = form_urlencoded::byte_serialize(
            format!(
               "Harvested {} suspended operational account(s) into selling-suspended.",
               ids.len()
            )
            .as_bytes(),
         )
         .collect();
         see(&format!("/admin/stats/shop?ok={msg}"))
      },
      Err(err) => {
         let msg: String = form_urlencoded::byte_serialize(err.to_string().as_bytes()).collect();
         see(&format!("/admin/stats/shop?err={msg}"))
      },
   }
}

#[derive(Deserialize)]
struct MoveForm {
   from:  String,
   to:    String,
   count: usize,
}

async fn admin_move_pool(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Form(form): Form<MoveForm>,
) -> Response {
   if cross_origin(&headers, &current_origin(state.config.url_prefix()))
      || !administrator(&state, &jar).await
   {
      return StatusCode::FORBIDDEN.into_response();
   }
   let (Some(from), Some(to)) = (AccountPool::parse(&form.from), AccountPool::parse(&form.to)) else {
      return see("/admin/stats/shop?err=Invalid+pool+selected");
   };
   if from == to || form.count == 0 {
      return see("/admin/stats/shop?err=Choose+two+different+pools+and+a+positive+count");
   }
   match state
      .api
      .sessions
      .move_pool_accounts(from, to, form.count)
      .await
   {
      Ok(summary) => {
         if summary.moved > 0 && to.is_operational() {
            state.api.wake_account_reconcile();
         }
         if summary.moved > 0 && to.is_search() {
            state.api.wake_search_check();
         }
         let msg: String = form_urlencoded::byte_serialize(
            format!(
               "Moved {} account(s) from {} to {}.",
               summary.moved, summary.from, summary.to
            )
            .as_bytes(),
         )
         .collect();
         see(&format!("/admin/stats/shop?ok={msg}"))
      },
      Err(err) => {
         let msg: String = form_urlencoded::byte_serialize(err.to_string().as_bytes()).collect();
         see(&format!("/admin/stats/shop?err={msg}"))
      },
   }
}

#[derive(Deserialize)]
struct ExportQuery {
   #[serde(default = "default_reserve")]
   pool:   String,
   #[serde(default = "default_txt")]
   format: String,
}

fn default_reserve() -> String {
   "reserve".to_owned()
}

async fn admin_export_pool(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(q): Query<ExportQuery>,
) -> Response {
   if !administrator(&state, &jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Some(pool) = AccountPool::parse(&q.pool) else {
      return (StatusCode::BAD_REQUEST, "Unknown pool").into_response();
   };
   let rows = match state.accounts.list_vault_by_pool(pool, 5000).await {
      Ok(r) => r,
      Err(err) => return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response(),
   };
   let pool_name = pool.as_str();
   if q.format.eq_ignore_ascii_case("json") {
      let payload = serde_json::json!({
         "pool": pool_name,
         "count": rows.len(),
         "accounts": rows.iter().map(|v| {
            serde_json::json!({
               "id": v.account_id,
               "username": v.username,
               "password": v.password,
               "email": v.email,
               "email_password": v.email_password,
               "phone": v.phone,
               "user_id": v.user_id,
               "oauth_token": v.oauth_token,
               "oauth_secret": v.oauth_secret,
               "auth_token": v.auth_token,
               "ct0": v.ct0,
               "cookies": v.merged_cookies(),
               "cookie_header": v.cookies_header(),
               "line": v.format_export_line(),
               "extra": v.extra,
            })
         }).collect::<Vec<_>>()
      });
      let mut resp = Json(payload).into_response();
      if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{pool_name}-accounts.json\"")) {
         resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
      }
      return private(resp);
   }

   let text = rows
      .iter()
      .map(crate::accounts::VaultRecord::format_export_line)
      .collect::<Vec<_>>()
      .join("\n");
   let mut resp = (
      StatusCode::OK,
      [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
      text,
   )
      .into_response();
   if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{pool_name}-accounts.txt\"")) {
      resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
   }
   private(resp)
}

fn parse_usd_cents(raw: &str) -> Option<i64> {
   let clean = raw.trim().trim_start_matches('$');
   if clean.is_empty() {
      return None;
   }
   let val: f64 = clean.parse().ok()?;
   if !val.is_finite() || val <= 0.0 || val > 1000.0 {
      return None;
   }
   #[expect(clippy::cast_possible_truncation, reason = "bounded positive cents")]
   let cents = (val * 100.0).round() as i64;
   (cents >= account_shop::MIN_PRICE_CENTS && cents <= account_shop::MAX_PRICE_CENTS).then_some(cents)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn parses_usd_prices_to_exact_cents() {
      assert_eq!(parse_usd_cents("0.20"), Some(20));
      assert_eq!(parse_usd_cents("$0.2"), Some(20));
      assert_eq!(parse_usd_cents("1.50"), Some(150));
      assert_eq!(parse_usd_cents("0.01"), Some(1));
      assert_eq!(parse_usd_cents("0"), None);
      assert_eq!(parse_usd_cents("-1"), None);
   }
}
