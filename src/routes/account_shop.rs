//! Storefront HTTP routes (`/accounts*`), Auto-Buy JSON API (`/accounts/api/*`),
//! and Admin shop routes (`/admin/stats/shop*`).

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
use time::{
   Duration,
   OffsetDateTime,
};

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
      DeliveredAccount,
      MAX_TOPUP_CENTS,
      MIN_TOPUP_CENTS,
      ORDER_COOKIE,
      SESSION_COOKIE,
      SESSION_DAYS,
      SalePoolKind,
      ShopContactKind,
      ShopError,
      format_usd_cents,
      usd_decimal,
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
const NEW_KEY_COOKIE: &str = "shop_new_key";

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/accounts", get(shop_page))
      .route("/accounts/new", guarded(new_account))
      .route("/accounts/login", guarded(login))
      .route("/accounts/logout", guarded(logout))
      .route("/accounts/topup", guarded(topup))
      .route("/accounts/keys", guarded(manage_keys))
      .route("/accounts/buy", guarded(buy))
      .route("/accounts/return", get(back_from_checkout))
      .route("/accounts/order/{order_id}/download", get(download_order))
      .route("/accounts/paygate/callback", get(paygate_callback))
      .route("/accounts/lzt/callback", post(lzt_callback))
      .route("/accounts/lolz.json", get(lolz_feed))
      .route("/accounts/api/lolz", get(lolz_feed))
      .route("/accounts/api/stock", get(api_stock))
      .route("/accounts/api/account", get(api_account))
      .route("/accounts/api/buy", post(api_buy))
      .route("/accounts/api/topup", post(api_topup))
      .route("/accounts/api/orders/{order_id}", get(api_order))
      .route(admin_view::SHOP_ADMIN_PATH, get(admin_page))
      .route("/admin/stats/shop/price", guarded(admin_set_price))
      .route("/admin/stats/shop/balance", guarded(admin_credit_balance))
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
      "key-created" => (Good, "API key created. Copy it now — it is shown only once."),
      "key-revoked" => (Good, "API key revoked."),
      "key-full" => (Bad, "This account already has the maximum number of API keys."),
      "canceled" => (Info, "The payment was canceled. Nothing was charged."),
      "method" => (Bad, "That payment method is not available."),
      "qty" => (Bad, "Invalid quantity requested."),
      "topup-bad" => (Bad, "Top-up amount must be between $0.50 and $10,000.00."),
      "stock" => (Bad, "Not enough accounts available in the selected pool right now."),
      "balance" => (Bad, "Insufficient account balance. Top up your balance first."),
      "card-min" => (
         Bad,
         "PayGate Card / PayPal requires at least $2.00 total. Increase amount/quantity or use Crypto.",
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
   let signed_in_id = state.account_shop.signed_in(&jar).await;
   let account = match signed_in_id {
      Some(acct_id) => state.account_shop.account_info(acct_id).await.ok().flatten(),
      None => None,
   };
   let orders = match signed_in_id {
      Some(acct_id) => state.account_shop.orders_for_account(acct_id).await.unwrap_or_default(),
      None => Vec::new(),
   };
   let new_num = jar
      .get(NEW_NUM_COOKIE)
      .map(Cookie::value)
      .and_then(account_shop::normalize_account_number);
   let new_key = jar
      .get(NEW_KEY_COOKIE)
      .map(Cookie::value)
      .filter(|k| account_shop::secret::valid_api_key(k))
      .map(str::to_owned);
   let methods = methods_for(&state);
   let age_summary = stats.selling_age_summary(OffsetDateTime::now_utc().unix_timestamp());
   let page = view::ShopPage {
      unit_cents: state.account_shop.price_cents(),
      suspended_unit_cents: state.account_shop.suspended_price_cents(),
      selling_count: stats.selling,
      selling_email_count: stats.selling_email,
      selling_sms_count: stats.selling_phone,
      selling_suspended_count: stats.selling_suspended,
      selling_suspended_email_count: stats.selling_suspended_email,
      selling_suspended_sms_count: stats.selling_suspended_phone,
      reserve_count: stats.reserve,
      reserve_email_count: stats.reserve_email,
      reserve_sms_count: stats.reserve_phone,
      age_summary: &age_summary,
      methods: &methods,
      account: account.as_ref(),
      new_account_number: new_num.as_deref(),
      new_api_key: new_key.as_deref(),
      orders: &orders,
      notice: query.note.as_deref().and_then(note_for),
   };
   let mut jar = jar.add(cookie(&state, CHECK_COOKIE, "1".to_owned(), Duration::days(1)));
   if new_key.is_some() {
      jar = jar.remove(Cookie::build((NEW_KEY_COOKIE, "")).path("/accounts"));
   }
   let markup = PageLayout::new(&state.config, "Buy Android X Accounts", view::render_shop(&page))
      .description("Android X accounts with OAuth, user-agent, cookies, balance top-up, and anonymized numeric order tracking.")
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
            .remove(Cookie::build((NEW_NUM_COOKIE, "")).path("/accounts"))
            .remove(Cookie::build((NEW_KEY_COOKIE, "")).path("/accounts"));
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
      .remove(Cookie::build((NEW_NUM_COOKIE, "")).path("/accounts"))
      .remove(Cookie::build((NEW_KEY_COOKIE, "")).path("/accounts"));
   private((jar, Redirect::to("/accounts?note=logged-out")).into_response())
}

#[derive(Deserialize)]
struct KeyForm {
   action: String,
   #[serde(default)]
   label:  String,
}

async fn manage_keys(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<KeyForm>,
) -> Response {
   let Some(acct_id) = state.account_shop.signed_in(&jar).await else {
      return see("/accounts");
   };
   match form.action.as_str() {
      "create" => match state.account_shop.create_api_key(acct_id).await {
         Ok((raw_key, _)) => {
            let jar = jar.add(cookie(&state, NEW_KEY_COOKIE, raw_key, Duration::minutes(5)));
            private((jar, Redirect::to("/accounts?note=key-created")).into_response())
         },
         Err(ShopError::TooManyKeys) => see_note("key-full"),
         Err(_) => see_note("unavailable"),
      },
      "revoke" => {
         let _ = state.account_shop.revoke_api_key(acct_id, &form.label).await;
         see_note("key-revoked")
      },
      _ => see("/accounts"),
   }
}

#[derive(Deserialize)]
struct TopupForm {
   provider:   String,
   amount_usd: String,
}

async fn topup(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   ConnectInfo(addr): ConnectInfo<SocketAddr>,
   Form(form): Form<TopupForm>,
) -> Response {
   if jar.get(CHECK_COOKIE).is_none() {
      return see_note("cookies");
   }
   let Some(acct_id) = state.account_shop.signed_in(&jar).await else {
      return see("/accounts");
   };
   let Some(cents) = parse_usd_cents_bounds(&form.amount_usd, MIN_TOPUP_CENTS, MAX_TOPUP_CENTS) else {
      return see_note("topup-bad");
   };
   let ip = client_ip(&state, &headers, Some(addr));
   let origin = current_origin(state.config.url_prefix());
   let (order_id, claim) = match state
      .account_shop
      .create_topup_order(acct_id, form.provider.trim(), cents, &origin, &ip)
      .await
   {
      Ok(created) => created,
      Err(ShopError::InvalidTopupAmount) => return see_note("topup-bad"),
      Err(ShopError::CardMinimum { .. }) => return see_note("card-min"),
      Err(ShopError::RateLimited) => return see_note("busy"),
      Err(ShopError::ProviderUnavailable) => return see_note("method"),
      Err(err) => {
         tracing::warn!("account shop topup failed: {err}");
         return see_note("unavailable");
      },
   };
   start_checkout_handoff(&state, jar, &order_id, &claim, &origin).await
}

#[derive(Deserialize)]
struct BuyForm {
   provider:        String,
   #[serde(default = "default_pool_kind")]
   pool:            String,
   #[serde(default = "default_contact_kind")]
   contact:         String,
   #[serde(default = "default_qty")]
   quantity:        i32,
   #[serde(default)]
   include_details: Option<String>,
}

fn default_pool_kind() -> String {
   "selling".to_owned()
}

fn default_contact_kind() -> String {
   "any".to_owned()
}

const fn default_qty() -> i32 {
   1
}

fn truthy_flag(v: Option<&str>) -> bool {
   v.is_some_and(|raw| {
      let t = raw.trim().to_ascii_lowercase();
      matches!(t.as_str(), "1" | "true" | "yes" | "on")
   })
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
   let sale_pool = SalePoolKind::parse(&form.pool);
   let contact = ShopContactKind::parse(&form.contact);
   let include_details = truthy_flag(form.include_details.as_deref());
   let origin = current_origin(state.config.url_prefix());

   if provider == "balance" {
      let Some(acct_id) = state.account_shop.signed_in(&jar).await else {
         return see_note("balance");
      };
      return match state
         .account_shop
         .buy_with_balance(acct_id, sale_pool, contact, form.quantity, include_details, &origin, &ip)
         .await
      {
         Ok(view_data) => see(&format!("/accounts/return?order={}", view_data.order.id)),
         Err(ShopError::InvalidQuantity) => see_note("qty"),
         Err(ShopError::InsufficientStock { .. }) => see_note("stock"),
         Err(ShopError::InsufficientBalance { .. }) => see_note("balance"),
         Err(ShopError::RateLimited) => see_note("busy"),
         Err(err) => {
            tracing::warn!("account shop balance purchase failed: {err}");
            see_note("unavailable")
         },
      };
   }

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

   let (order_id, claim) = match state
      .account_shop
      .create_order(
         account_id,
         provider,
         sale_pool,
         contact,
         form.quantity,
         include_details,
         &origin,
         &ip,
      )
      .await
   {
      Ok(created) => created,
      Err(ShopError::InvalidQuantity) => {
         return private((jar, Redirect::to("/accounts?note=qty")).into_response());
      },
      Err(ShopError::InsufficientStock { .. }) => {
         return private((jar, Redirect::to("/accounts?note=stock")).into_response());
      },
      Err(ShopError::CardMinimum { .. }) => {
         return private((jar, Redirect::to("/accounts?note=card-min")).into_response());
      },
      Err(ShopError::RateLimited) => {
         return private((jar, Redirect::to("/accounts?note=busy")).into_response());
      },
      Err(ShopError::ProviderUnavailable) => {
         return private((jar, Redirect::to("/accounts?note=method")).into_response());
      },
      Err(err) => {
         tracing::warn!("account shop create_order failed: {err}");
         return private((jar, Redirect::to("/accounts?note=unavailable")).into_response());
      },
   };

   start_checkout_handoff(&state, jar, &order_id, &claim, &origin).await
}

async fn start_checkout_handoff(
   state: &AppState,
   jar: CookieJar,
   order_id: &str,
   claim: &str,
   origin: &str,
) -> Response {
   match state.account_shop.checkout(order_id, origin).await {
      Ok(url) => {
         let jar = jar.add(cookie(
            state,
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
         tracing::warn!(order = order_id, "account shop checkout failed: {err}");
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

   if !order.is_topup() && order.fulfilled_at == 0 && order.delivered_count < order.quantity {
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

   let balance_cents = state
      .account_shop
      .account_info(order.account_id)
      .await
      .ok()
      .flatten()
      .map(|a| a.balance_cents);

   let markup = PageLayout::new(
      &state.config,
      if order.is_topup() { "Balance Credited" } else { "Accounts Ready" },
      view::render_return(&view::ReturnPage::Delivered {
         view:               &view_data,
         balance_cents,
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
   format:  String,
   #[serde(default)]
   details: Option<String>,
}

fn default_txt() -> String {
   "txt".to_owned()
}

fn serialize_delivered_account(d: &DeliveredAccount, include_details: bool) -> Value {
   let mut obj = serde_json::Map::new();
   obj.insert("username".to_owned(), Value::String(d.vault.username.clone()));
   obj.insert("password".to_owned(), Value::String(d.vault.password.clone()));
   obj.insert("email".to_owned(), Value::String(d.vault.email.clone()));
   obj.insert(
      "email_password".to_owned(),
      Value::String(d.vault.email_password.clone()),
   );
   obj.insert("phone".to_owned(), Value::String(d.vault.phone.clone()));
   obj.insert("user_id".to_owned(), Value::String(d.vault.user_id.clone()));
   obj.insert(
      "oauth_token".to_owned(),
      Value::String(d.vault.oauth_token.clone()),
   );
   obj.insert(
      "oauth_secret".to_owned(),
      Value::String(d.vault.oauth_secret.clone()),
   );
   obj.insert(
      "auth_token".to_owned(),
      Value::String(d.vault.auth_token.clone()),
   );
   obj.insert("ct0".to_owned(), Value::String(d.vault.ct0.clone()));
   obj.insert(
      "user_agent".to_owned(),
      Value::String(d.vault.user_agent().to_owned()),
   );
   obj.insert(
      "cookies".to_owned(),
      serde_json::to_value(d.vault.merged_cookies()).unwrap_or(Value::Null),
   );
   obj.insert(
      "cookie_header".to_owned(),
      Value::String(d.vault.cookies_header()),
   );
   obj.insert(
      "line".to_owned(),
      Value::String(d.vault.format_export_line()),
   );
   if include_details {
      obj.insert("details".to_owned(), d.vault.buyer_details());
   }
   Value::Object(obj)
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

   let with_details = truthy_flag(q.details.as_deref()) || view_data.order.include_details;

   if q.format.eq_ignore_ascii_case("json") {
      let payload = serde_json::json!({
         "order_id": view_data.order.id,
         "pool": view_data.order.pool_kind,
         "quantity": view_data.order.quantity,
         "delivered_count": view_data.order.delivered_count,
         "include_details": with_details,
         "accounts": view_data
            .deliveries
            .iter()
            .map(|d| serialize_delivered_account(d, with_details))
            .collect::<Vec<_>>()
      });
      let mut resp = Json(payload).into_response();
      if let Ok(cd) = HeaderValue::from_str(&format!("attachment; filename=\"{order_id}-accounts.json\"")) {
         resp.headers_mut().insert(header::CONTENT_DISPOSITION, cd);
      }
      return private(resp);
   }

   let text = if with_details {
      view_data
         .deliveries
         .iter()
         .map(|d| {
            let line = d.vault.format_export_line();
            let details = d.vault.buyer_details();
            format!("{line}\n# details={details}")
         })
         .collect::<Vec<_>>()
         .join("\n")
   } else {
      view_data
         .deliveries
         .iter()
         .map(|d| d.vault.format_export_line())
         .collect::<Vec<_>>()
         .join("\n")
   };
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

// ── Auto-Buy JSON API (/accounts/api/*) ─────────────────────────────────────

fn api_error(status: StatusCode, code: &str, message: &str) -> Response {
   private((
      status,
      Json(serde_json::json!({
         "ok": false,
         "error": code,
         "message": message,
      })),
   )
      .into_response())
}

fn extract_api_credential(headers: &HeaderMap) -> Option<&str> {
   if let Some(auth) = headers
      .get(header::AUTHORIZATION)
      .and_then(|v| v.to_str().ok())
      .map(str::trim)
      && auth.len() > 7
      && auth[..7].eq_ignore_ascii_case("bearer ")
   {
      return Some(auth[7..].trim());
   }
   if let Some(k) = headers.get("x-shop-key").and_then(|v| v.to_str().ok()) {
      let t = k.trim();
      if !t.is_empty() {
         return Some(t);
      }
   }
   if let Some(n) = headers.get("x-account-number").and_then(|v| v.to_str().ok()) {
      let t = n.trim();
      if !t.is_empty() {
         return Some(t);
      }
   }
   None
}

async fn authenticate_api_caller(state: &AppState, headers: &HeaderMap) -> Result<i64, Response> {
   let Some(cred) = extract_api_credential(headers) else {
      return Err(api_error(
         StatusCode::UNAUTHORIZED,
         "unauthorized",
         "Send Authorization: Bearer <16-digit-account-number-or-sak_key>, X-Account-Number, or X-Shop-Key.",
      ));
   };
   match state.account_shop.authenticate_api(cred).await {
      Ok(Some(id)) => Ok(id),
      Ok(None) => Err(api_error(
         StatusCode::UNAUTHORIZED,
         "invalid_credentials",
         "Account number or API key was not recognized.",
      )),
      Err(err) => {
         tracing::warn!("api auth error: {err}");
         Err(api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "Could not verify credentials.",
         ))
      },
   }
}

async fn api_stock(State(state): State<AppState>) -> Response {
   let stats = state.accounts.stats().await.unwrap_or_default();
   let active_cents = state.account_shop.price_cents();
   let susp_cents = state.account_shop.suspended_price_cents();
   let age_summary = stats.selling_age_summary(OffsetDateTime::now_utc().unix_timestamp());
   private(Json(serde_json::json!({
      "ok": true,
      "origin": "Personal / Autoreg (self-registered)",
      "age": age_summary,
      "selling": {
         "count": stats.selling,
         "email_count": stats.selling_email,
         "sms_count": stats.selling_phone,
         "price_cents": active_cents,
         "price_usd": usd_decimal(active_cents),
      },
      "selling_suspended": {
         "count": stats.selling_suspended,
         "email_count": stats.selling_suspended_email,
         "sms_count": stats.selling_suspended_phone,
         "price_cents": susp_cents,
         "price_usd": usd_decimal(susp_cents),
      },
      "reserve": {
         "count": stats.reserve,
         "email_count": stats.reserve_email,
         "sms_count": stats.reserve_phone,
      },
      "format": "username:password:email:email_password:phone:user_id:oauth_token:oauth_secret:auth_token:ct0:user_agent:cookies",
      "policy": {
         "checked_before_delivery": true,
         "guarantees": false,
         "refunds": false,
         "telegram_support": view::TELEGRAM_SUPPORT_URL,
      }
   })).into_response())
}

fn build_lolz_feed_json(
   stats: crate::accounts::Stats,
   active_cents: i64,
   susp_cents: i64,
   now: OffsetDateTime,
) -> Value {
   let age_summary = stats.selling_age_summary(now.unix_timestamp());
   let updated = format!(
      "{:04}-{:02}-{:02} {:02}:{:02} UTC",
      now.year(),
      u8::from(now.month()),
      now.day(),
      now.hour(),
      now.minute()
   );
   let mut lines = Vec::new();
   if stats.selling > 0 {
      lines.push(format!(
         "✓ X (Twitter) Active Android Account / Активный Android-аккаунт — ${} USD (in stock / в наличии: {} pcs. / шт. | Email: {}, SMS: {})",
         usd_decimal(active_cents),
         stats.selling,
         stats.selling_email,
         stats.selling_phone
      ));
   }
   if stats.selling_suspended > 0 {
      lines.push(format!(
         "✓ X (Twitter) Suspended Android Account / Заблокированный Android-аккаунт — ${} USD (in stock / в наличии: {} pcs. / шт. | Email: {}, SMS: {})",
         usd_decimal(susp_cents),
         stats.selling_suspended,
         stats.selling_suspended_email,
         stats.selling_suspended_phone
      ));
   }
   if lines.is_empty() {
      lines.push("• Currently out of stock (0 pcs.) / Нет в наличии (0 шт.) — https://nitter.cf/accounts | Telegram: @let0w0".to_owned());
   }
   lines.push("• Origin / Происхождение: Personal / Autoreg (Личный / Авторег, self-registered / собственная регистрация)".to_owned());
   lines.push(format!("• Rest / Age / Отлега: {age_summary}"));
   lines.push("• Export / Формат: username:password:email:email_password:phone:user_id:oauth_token:oauth_secret:auth_token:ct0:user_agent:cookies + JSON".to_owned());
   lines.push(format!("Updated / Обновлено: {updated}"));

   let rules = format!(
      "1. Origin / Происхождение: Personal / Autoreg (Личный / Авторег, self-registered via our open-source Android autoreg / собственная регистрация).\n\
       2. Rest / Age / Отлега: {age_summary} (0 followers, empty profiles / пустые профили, 0 подписчиков).\n\
       3. Pre-sale check / Проверка: Live credentials checked right before delivery / Валидность проверяется перед самой выдачей.\n\
       4. Policy / Гарантии: High-risk digital goods — zero guarantees and zero refunds after delivery / Гарантий и возвратов после выдачи нет.\n\
       5. Payment / Оплата: Lolzteam Guarantor / Safe Deal accepted; instant auto-buy at https://nitter.cf/accounts (Stripe, Crypto, LZT) / Гарант Lolzteam принимается.\n\
       6. Support / Поддержка: Telegram only / Только Telegram: {} (do not email / на почту не писать).",
      view::TELEGRAM_SUPPORT_URL
   );

   serde_json::json!({
      "assortment": lines.join("\n"),
      "rules": rules,
   })
}

async fn lolz_feed(State(state): State<AppState>) -> Response {
   let stats = state.accounts.stats().await.unwrap_or_default();
   let active_cents = state.account_shop.price_cents();
   let susp_cents = state.account_shop.suspended_price_cents();
   let payload = build_lolz_feed_json(stats, active_cents, susp_cents, OffsetDateTime::now_utc());
   private(Json(payload).into_response())
}

async fn api_account(State(state): State<AppState>, headers: HeaderMap) -> Response {
   let acct_id = match authenticate_api_caller(&state, &headers).await {
      Ok(id) => id,
      Err(resp) => return resp,
   };
   let Some(info) = state.account_shop.account_info(acct_id).await.ok().flatten() else {
      return api_error(StatusCode::NOT_FOUND, "not_found", "Account not found.");
   };
   let orders = state
      .account_shop
      .orders_for_account(acct_id)
      .await
      .unwrap_or_default();
   private(Json(serde_json::json!({
      "ok": true,
      "account_id": info.id,
      "balance_cents": info.balance_cents,
      "balance_usd": usd_decimal(info.balance_cents),
      "recent_orders": orders.into_iter().take(20).map(|v| {
         serde_json::json!({
            "order_id": v.order.id,
            "kind": v.order.order_kind,
            "pool": v.order.pool_kind,
            "contact": v.order.contact_kind,
            "provider": v.order.provider,
            "quantity": v.order.quantity,
            "delivered_count": v.order.delivered_count,
            "cents": v.order.cents,
            "status": v.order.status,
            "created_at": v.order.created_at,
         })
      }).collect::<Vec<_>>(),
   })).into_response())
}

#[derive(Deserialize)]
struct ApiBuyRequest {
   #[serde(default = "default_pool_kind")]
   pool:            String,
   #[serde(default = "default_contact_kind")]
   contact:         String,
   #[serde(default = "default_qty")]
   quantity:        i32,
   #[serde(default)]
   include_details: bool,
}

async fn api_buy(
   State(state): State<AppState>,
   headers: HeaderMap,
   ConnectInfo(addr): ConnectInfo<SocketAddr>,
   body: Bytes,
) -> Response {
   let acct_id = match authenticate_api_caller(&state, &headers).await {
      Ok(id) => id,
      Err(resp) => return resp,
   };
   let Ok(req) = serde_json::from_slice::<ApiBuyRequest>(&body) else {
      return api_error(
         StatusCode::BAD_REQUEST,
         "invalid_json",
         "Expected JSON {\"pool\":\"selling\"|\"selling-suspended\",\"contact\":\"any\"|\"email\"|\"sms\",\"quantity\":1..500,\"include_details\":false}.",
      );
   };
   let ip = client_ip(&state, &headers, Some(addr));
   let origin = current_origin(state.config.url_prefix());
   let sale_pool = SalePoolKind::parse(&req.pool);
   let contact = ShopContactKind::parse(&req.contact);

   let view_data = match state
      .account_shop
      .buy_with_balance(acct_id, sale_pool, contact, req.quantity, req.include_details, &origin, &ip)
      .await
   {
      Ok(v) => v,
      Err(ShopError::InvalidQuantity) => {
         return api_error(StatusCode::BAD_REQUEST, "invalid_quantity", "Quantity must be between 1 and 500.");
      },
      Err(ShopError::InsufficientStock { available }) => {
         return private((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
               "ok": false,
               "error": "insufficient_stock",
               "available": available,
               "message": format!("Only {available} account(s) available in selected pool."),
            })),
         )
            .into_response());
      },
      Err(ShopError::InsufficientBalance {
         balance_cents,
         required_cents,
      }) => {
         return private((
            StatusCode::PAYMENT_REQUIRED,
            Json(serde_json::json!({
               "ok": false,
               "error": "insufficient_balance",
               "balance_cents": balance_cents,
               "required_cents": required_cents,
               "message": format!(
                  "Insufficient balance ({} available, {} required).",
                  format_usd_cents(balance_cents),
                  format_usd_cents(required_cents)
               ),
            })),
         )
            .into_response());
      },
      Err(ShopError::RateLimited) => {
         return api_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "Too many requests; retry shortly.");
      },
      Err(err) => {
         tracing::warn!("api_buy failed: {err}");
         return api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", &err.to_string());
      },
   };

   let balance_cents = state
      .account_shop
      .account_info(acct_id)
      .await
      .ok()
      .flatten()
      .map_or(0, |a| a.balance_cents);
   let charged_cents = i64::from(view_data.order.delivered_count).saturating_mul(view_data.order.unit_cents);

   private(Json(serde_json::json!({
      "ok": true,
      "order_id": view_data.order.id,
      "pool": view_data.order.pool_kind,
      "contact": view_data.order.contact_kind,
      "status": view_data.order.status,
      "requested": view_data.order.quantity,
      "delivered_count": view_data.order.delivered_count,
      "unit_cents": view_data.order.unit_cents,
      "charged_cents": charged_cents,
      "balance_cents": balance_cents,
      "balance_usd": usd_decimal(balance_cents),
      "note": view_data.order.note,
      "accounts": view_data
         .deliveries
         .iter()
         .map(|d| serialize_delivered_account(d, req.include_details))
         .collect::<Vec<_>>()
   })).into_response())
}

#[derive(Deserialize)]
struct ApiOrderQuery {
   #[serde(default)]
   include_details: Option<String>,
   #[serde(default)]
   details:         Option<String>,
}

async fn api_order(
   State(state): State<AppState>,
   headers: HeaderMap,
   Path(order_id): Path<String>,
   Query(q): Query<ApiOrderQuery>,
) -> Response {
   let acct_id = match authenticate_api_caller(&state, &headers).await {
      Ok(id) => id,
      Err(resp) => return resp,
   };
   if !account_shop::valid_order_id(&order_id) {
      return api_error(StatusCode::NOT_FOUND, "not_found", "Invalid order id.");
   }
   let Some(view_data) = state
      .account_shop
      .order_with_deliveries(&order_id)
      .await
      .ok()
      .flatten()
   else {
      return api_error(StatusCode::NOT_FOUND, "not_found", "Order not found.");
   };
   if view_data.order.account_id != acct_id {
      return api_error(StatusCode::FORBIDDEN, "forbidden", "Order belongs to another account.");
   }
   let with_details = truthy_flag(q.include_details.as_deref())
      || truthy_flag(q.details.as_deref())
      || view_data.order.include_details;
   private(Json(serde_json::json!({
      "ok": true,
      "order_id": view_data.order.id,
      "kind": view_data.order.order_kind,
      "pool": view_data.order.pool_kind,
      "contact": view_data.order.contact_kind,
      "status": view_data.order.status,
      "quantity": view_data.order.quantity,
      "delivered_count": view_data.order.delivered_count,
      "unit_cents": view_data.order.unit_cents,
      "cents": view_data.order.cents,
      "note": view_data.order.note,
      "accounts": view_data
         .deliveries
         .iter()
         .map(|d| serialize_delivered_account(d, with_details))
         .collect::<Vec<_>>()
   })).into_response())
}

#[derive(Deserialize)]
struct ApiTopupRequest {
   #[serde(default = "default_crypto")]
   provider:   String,
   amount_usd: String,
}

fn default_crypto() -> String {
   "paygate_crypto".to_owned()
}

async fn api_topup(
   State(state): State<AppState>,
   headers: HeaderMap,
   ConnectInfo(addr): ConnectInfo<SocketAddr>,
   body: Bytes,
) -> Response {
   let acct_id = match authenticate_api_caller(&state, &headers).await {
      Ok(id) => id,
      Err(resp) => return resp,
   };
   let Ok(req) = serde_json::from_slice::<ApiTopupRequest>(&body) else {
      return api_error(
         StatusCode::BAD_REQUEST,
         "invalid_json",
         "Expected JSON {\"provider\":\"paygate_crypto\"|\"paygate_card\"|\"stripe\"|\"lzt\",\"amount_usd\":\"10.00\"}.",
      );
   };
   let Some(cents) = parse_usd_cents_bounds(&req.amount_usd, MIN_TOPUP_CENTS, MAX_TOPUP_CENTS) else {
      return api_error(
         StatusCode::BAD_REQUEST,
         "invalid_amount",
         "amount_usd must be between 0.50 and 10000.00.",
      );
   };
   let ip = client_ip(&state, &headers, Some(addr));
   let origin = current_origin(state.config.url_prefix());
   let (order_id, _) = match state
      .account_shop
      .create_topup_order(acct_id, req.provider.trim(), cents, &origin, &ip)
      .await
   {
      Ok(created) => created,
      Err(ShopError::CardMinimum { min_cents }) => {
         return api_error(
            StatusCode::BAD_REQUEST,
            "card_minimum",
            &format!("PayGate Card requires at least {}.", format_usd_cents(min_cents)),
         );
      },
      Err(ShopError::ProviderUnavailable) => {
         return api_error(StatusCode::BAD_REQUEST, "provider_unavailable", "Payment provider not enabled.");
      },
      Err(ShopError::RateLimited) => {
         return api_error(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "Too many requests; retry shortly.");
      },
      Err(err) => {
         return api_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", &err.to_string());
      },
   };
   match state.account_shop.checkout(&order_id, &origin).await {
      Ok(checkout_url) => private(Json(serde_json::json!({
         "ok": true,
         "order_id": order_id,
         "cents": cents,
         "amount_usd": usd_decimal(cents),
         "checkout_url": checkout_url,
      })).into_response()),
      Err(err) => api_error(StatusCode::BAD_GATEWAY, "checkout_failed", &err.to_string()),
   }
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
struct BalanceForm {
   target:     String,
   amount_usd: String,
}

async fn admin_credit_balance(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Form(form): Form<BalanceForm>,
) -> Response {
   if cross_origin(&headers, &current_origin(state.config.url_prefix()))
      || !administrator(&state, &jar).await
   {
      return StatusCode::FORBIDDEN.into_response();
   }
   let Some(add_cents) = parse_signed_usd_cents(&form.amount_usd) else {
      return see("/admin/stats/shop?err=Enter+a+valid+non-zero+USD+amount+such+as+1000.00");
   };
   match state
      .account_shop
      .admin_credit_balance(&form.target, add_cents)
      .await
   {
      Ok((acct_id, new_bal)) => {
         let msg: String = form_urlencoded::byte_serialize(
            format!(
               "Updated account #{} by {} (new balance: {}).",
               acct_id,
               format_usd_cents(add_cents),
               format_usd_cents(new_bal)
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
               "user_agent": v.user_agent(),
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
   parse_usd_cents_bounds(raw, account_shop::MIN_PRICE_CENTS, account_shop::MAX_PRICE_CENTS)
}

fn parse_usd_cents_bounds(raw: &str, min_cents: i64, max_cents: i64) -> Option<i64> {
   let clean = raw.trim().trim_start_matches('$');
   if clean.is_empty() {
      return None;
   }
   let val: f64 = clean.parse().ok()?;
   if !val.is_finite() || val <= 0.0 || val > 100_000.0 {
      return None;
   }
   #[expect(clippy::cast_possible_truncation, reason = "bounded positive cents")]
   let cents = (val * 100.0).round() as i64;
   (cents >= min_cents && cents <= max_cents).then_some(cents)
}

fn parse_signed_usd_cents(raw: &str) -> Option<i64> {
   let clean = raw.trim().replace('$', "");
   if clean.is_empty() {
      return None;
   }
   let val: f64 = clean.parse().ok()?;
   if !val.is_finite() || val.abs() > 100_000.0 {
      return None;
   }
   #[expect(clippy::cast_possible_truncation, reason = "bounded cents")]
   let cents = (val * 100.0).round() as i64;
   (cents != 0).then_some(cents)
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
      assert_eq!(parse_signed_usd_cents("1000.00"), Some(100_000));
      assert_eq!(parse_signed_usd_cents("-5.50"), Some(-550));
   }

   #[test]
   fn api_delivery_includes_user_agent_always_and_details_only_when_opted_in() {
      use crate::accounts::VaultRecord;
      let mut cookies = std::collections::BTreeMap::new();
      cookies.insert("personalization_id".to_owned(), "v1_abc".to_owned());
      let d = DeliveredAccount {
         id: 1,
         source_account_id: Some(9),
         delivered_at: 1_798_000_000,
         vault: VaultRecord {
            account_id: 9,
            username: "u".to_owned(),
            password: "p".to_owned(),
            email: "e@x.com".to_owned(),
            email_password: "ep".to_owned(),
            phone: String::new(),
            user_id: "123".to_owned(),
            oauth_token: "123-tok".to_owned(),
            oauth_secret: "sec".to_owned(),
            auth_token: String::new(),
            ct0: String::new(),
            cookies,
            extra: serde_json::json!({
               "user_agent": "TwitterAndroid/12.54.4-prod.01",
               "request_details": {
                  "user_agent": "TwitterAndroid/12.54.4-prod.01",
                  "request_headers": { "user-agent": "TwitterAndroid/12.54.4-prod.01" }
               }
            }),
         },
      };
      let minimal = serialize_delivered_account(&d, false);
      assert_eq!(minimal["user_agent"], "TwitterAndroid/12.54.4-prod.01");
      assert!(minimal.get("details").is_none());

      let full = serialize_delivered_account(&d, true);
      assert_eq!(full["user_agent"], "TwitterAndroid/12.54.4-prod.01");
      assert!(full.get("details").is_some());
      assert_eq!(full["details"]["request_headers"]["user-agent"], "TwitterAndroid/12.54.4-prod.01");
   }

   #[tokio::test]
   async fn order_download_and_api_order_routes_bypass_snowflake_guard() {
      use axum::{
         body::Body,
         http::Request,
         middleware,
      };
      use tower::ServiceExt as _;

      let app = Router::new()
         .route("/accounts/order/{order_id}/download", get(|| async { StatusCode::OK }))
         .route("/accounts/api/orders/{order_id}", get(|| async { StatusCode::OK }))
         .layer(middleware::from_fn(crate::routes::middleware::snowflake_guard));

      for uri in [
         "/accounts/order/acc_771732e10482725e/download?format=json&details=1",
         "/accounts/order/acc_771732e10482725e/download?format=txt",
         "/accounts/api/orders/acc_771732e10482725e?include_details=1",
      ] {
         let resp = app
            .clone()
            .oneshot(Request::get(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
         assert_eq!(resp.status(), StatusCode::OK, "blocked by snowflake_guard: {uri}");
      }
   }

   #[test]
   fn lolz_feed_contains_plain_text_assortment_and_rules_without_out_of_stock_items() {
      let mut stats = crate::accounts::Stats::default();
      stats.selling = 364;
      stats.selling_email = 364;
      stats.selling_min_imported_at = 1_798_880_000;
      stats.selling_max_imported_at = 1_798_883_600;
      let now = OffsetDateTime::from_unix_timestamp(1_798_887_200).unwrap();
      let payload = build_lolz_feed_json(stats, 20, 1, now);
      let assortment = payload["assortment"].as_str().unwrap();
      let rules = payload["rules"].as_str().unwrap();
      assert!(assortment.contains("in stock / в наличии: 364 pcs. / шт."));
      assert!(!assortment.contains("Suspended Android Account"));
      assert!(assortment.contains("Personal / Autoreg"));
      assert!(assortment.contains("Личный / Авторег"));
      assert!(assortment.contains("Updated / Обновлено: "));
      assert!(rules.contains("Origin / Происхождение: Personal / Autoreg"));
      assert!(rules.contains("https://t.me/let0w0"));
   }
}
