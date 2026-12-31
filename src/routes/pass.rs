//! Search pass pages, checkout, and the crypto and LZT payment notices.

use axum::{
   Form,
   Router,
   body::Bytes,
   extract::{
      OriginalUri,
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
use maud::{
   Markup,
   html,
};
use serde::Deserialize;
use serde_json::Value;
use time::Duration;

use crate::{
   AppState,
   donations,
   passes::{
      self,
      Account,
      Claim,
      Listing,
      NewOrder,
      Payment,
      limits::Market,
   },
   paygate,
   paygate_ledger::CallbackUpdate,
   routes::middleware::same_origin_guard,
   types::Prefs,
   utils::host::current_origin,
   views::{
      layout::PageLayout,
      pass::{
         self as view,
         Notice,
         Tone,
      },
   },
};

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/search-pass", get(page))
      .route("/search-pass/buy", guarded(buy))
      .route("/search-pass/boost", guarded(buy_boost))
      .route("/search-pass/return", get(back_from_checkout))
      .route("/search-pass/login", guarded(login).get(login_page))
      .route("/search-pass/logout", guarded(logout))
      .route("/search-pass/forgot", guarded(forgot).get(forgot_page))
      .route("/search-pass/ips", guarded(addresses))
      .route("/search-pass/keys", guarded(keys))
      .route("/search-pass/email", guarded(email))
      .route("/search-pass/password", guarded(new_password))
      .route("/search-pass/renewal", guarded(stop_renewal))
      .route("/search-pass/grant", guarded(grant))
      .route("/search-pass/gate", guarded(set_search_gate))
      .route("/search-pass/pool-move", guarded(move_search_pool))
      .route("/search-pass/paygate/callback", get(paygate_callback))
      .route("/search-pass/lzt/callback", post(lzt_callback))
}

/// A form post that another site cannot submit.
fn guarded<H, T>(handler: H) -> MethodRouter<AppState>
where
   H: Handler<T, AppState>,
   T: 'static,
{
   post(handler).route_layer(middleware::from_fn(same_origin_guard))
}

fn now() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Logins and account pages must never be stored by Cloudflare or a shared
/// cache.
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
   see(&format!("/search-pass?note={key}"))
}

const fn bad(text: &'static str) -> Notice {
   Notice {
      tone: Tone::Bad,
      text,
   }
}

fn note(key: &str) -> Option<Notice> {
   use Tone::{
      Bad,
      Good,
      Info,
   };
   let (tone, text) = match key {
      "canceled" => (Info, "The payment was canceled. Nothing was charged."),
      "method" => (Bad, "That payment method is not available."),
      "cookies" => {
         (
            Bad,
            "This browser is blocking cookies. An anonymous pass lives in this browser's cookies, \
             so allow cookies for this site or enter an email.",
         )
      },
      "checkout" => {
         (
            Bad,
            "The payment service did not start a checkout. Try again, or use another method.",
         )
      },
      "busy" => {
         (
            Bad,
            "Too many checkouts from this address. Try again in a few minutes.",
         )
      },
      "renews" => (Info, "This pass already renews by card."),
      "boost-login" => (Bad, "Sign in with an active pass to buy Boost packs."),
      "boost-offer" => {
         (
            Info,
            "The price or available packs changed. Review the current offer before trying again. \
             No checkout was started.",
         )
      },
      "added" => (Good, "Address added."),
      "removed" => (Good, "Address removed."),
      "listed" => (Info, "That address is already on the list."),
      "full" => {
         (
            Bad,
            "This pass has as many addresses as it can hold. Remove one first.",
         )
      },
      "bad-ip" => (Bad, "That is not a public IPv4 or IPv6 address."),
      "key-removed" => (Good, "API key revoked."),
      "key-full" => {
         (
            Bad,
            "This pass has as many API keys as it can hold. Revoke one first.",
         )
      },
      "bad-key" => (Bad, "That API key is not on this pass."),
      "email" => (Good, "Recovery email saved."),
      "no-email" => (Good, "Recovery email removed."),
      "bad-email" => (Bad, "That email address does not look right."),
      "stopped" => {
         (
            Good,
            "Card renewal stopped. The pass runs until the date above.",
         )
      },
      "stop-failed" => {
         (
            Bad,
            "Stripe did not stop the renewal. Try again in a minute.",
         )
      },
      "unavailable" => {
         (
            Bad,
            "Something went wrong on our side. Try again in a minute.",
         )
      },
      "gate-pass-only" => {
         (
            Good,
            "Search gate set to Paid pass only. Free visitors are now blocked from search.",
         )
      },
      "gate-turnstile" => {
         (
            Good,
            "Search gate set to Turnstile checkbox. Free visitors must solve a checkbox.",
         )
      },
      "gate-off" => (Good, "Search gate turned off. Search is open to everyone."),
      "gate-admin-only" => {
         (
            Good,
            "Search maintenance mode is ON. Only authenticated administrators may run searches.",
         )
      },
      "gate-browser-maintenance" => {
         (
            Good,
            "Configurable search maintenance is ON. Manage public search and customer HTTP and \
             WebSocket search access in Search maintenance settings.",
         )
      },
      "gate-reset" => {
         (
            Good,
            "Search gate reset to the configuration file's setting.",
         )
      },
      "gate-no-keys" => {
         (
            Bad,
            "This mode requires [turnstile] siteKey and secretKey in the configuration file.",
         )
      },
      "pool-moved-public" => {
         (
            Good,
            "Moved active accounts from search-pass into the public search pool.",
         )
      },
      "pool-moved-pass" => {
         (
            Good,
            "Moved active accounts from the public search pool into search-pass.",
         )
      },
      "pool-move-empty" => {
         (
            Info,
            "No active accounts were available in that pool to move.",
         )
      },
      "pool-move-bad" => (Bad, "Enter a whole number of at least 1 account to move."),
      _ => return None,
   };
   Some(Notice { tone, text })
}

fn cookie(
   state: &AppState,
   name: &'static str,
   value: String,
   path: &'static str,
   max_age: Duration,
) -> Cookie<'static> {
   Cookie::build((name, value))
      .path(path)
      .http_only(true)
      .secure(state.config.server.https)
      .same_site(SameSite::Lax)
      .max_age(max_age)
      .build()
}

fn session_cookie(state: &AppState, token: String) -> Cookie<'static> {
   cookie(
      state,
      passes::SESSION_COOKIE,
      token,
      "/",
      Duration::days(passes::SESSION_DAYS),
   )
}

/// `(order id, claim token)` from the buyer's cookie.
fn order_cookie(jar: &CookieJar) -> Option<(&str, &str)> {
   let (order, claim) = jar.get(passes::ORDER_COOKIE)?.value().split_once('.')?;
   (passes::valid_order_id(order) && passes::valid_token(claim)).then_some((order, claim))
}

fn methods(state: &AppState) -> view::Methods {
   let keys = &state.config.donations;
   view::Methods {
      card:         keys.stripe.configured(),
      paygate_card: keys.paygate.card_configured(),
      crypto:       keys.paygate.crypto_configured(),
      lzt:          keys.lzt.configured(),
   }
}

fn render(state: &AppState, jar: &CookieJar, title: &str, content: Markup) -> Response {
   let prefs = Prefs::from_cookies(jar, &state.config);
   let markup = PageLayout::new(&state.config, title, content)
      .description("Search Pass for full X search, search RSS feeds, and the JSON API")
      .prefs(&prefs)
      .no_ads()
      .render();
   private(Html(markup.into_string()).into_response())
}

#[derive(Deserialize)]
struct PageQuery {
   note: Option<String>,
}

async fn page(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<PageQuery>,
) -> Response {
   let message = query.note.as_deref().and_then(note);
   if let Some(account_id) = state.passes.signed_in(&jar) {
      match state.passes.account(account_id).await {
         Ok(Some(account)) => {
            if account.is_admin() && state.search_gate.unread() {
               let _ = tokio::time::timeout(
                  std::time::Duration::from_secs(3),
                  state.search_gate.restore(),
               )
               .await;
            }
            return account_page(&state, &jar, &account, message, None);
         },
         Ok(None) => {},
         Err(err) => {
            tracing::warn!("search pass account not read: {err}");
            return buy_page(&state, jar, note("unavailable"));
         },
      }
   }
   // A paid order whose login was never collected: the tab was closed, or
   // the crypto confirmed later.
   if let Some((order_id, _)) = order_cookie(&jar)
      && let Ok(Some(order)) = state.passes.order(order_id).await
      && order.paid
      && !order.renewal
      && order.boost_packs.is_none()
   {
      return see(&format!("/search-pass/return?order={order_id}"));
   }
   buy_page(&state, jar, message)
}

/// Don't sell an upgrade while all customer search is paused. This only
/// affects new purchases, never the limits or a customer's existing boost.
pub(super) fn customer_market(state: &AppState) -> Market {
   use crate::config::SearchGateMode;

   let mut market = state.passes.boost_market();
   let mode = state.search_gate.effective_mode();
   if mode == SearchGateMode::AdminOnly
      || (mode == SearchGateMode::BrowserMaintenance && !state.config.turnstile.configured())
      || !methods(state).any()
   {
      market.settings.sell_boost = false;
   }
   market
}

fn buy_page(state: &AppState, jar: CookieJar, notice: Option<Notice>) -> Response {
   let price = donations::format_usd(state.passes.price_cents());
   let methods = methods(state);
   let access = state.search_gate.access(None);
   let content = view::render_buy(&view::BuyPage {
      price: &price,
      market: customer_market(state),
      methods: &methods,
      mail: state.passes.mail_enabled(),
      max_addresses: passes::MAX_ADDRESSES,
      search_gate: access.mode,
      api_maintenance: access.api_maintenance,
      notice,
   });
   let jar = jar.add(cookie(
      state,
      passes::CHECK_COOKIE,
      "1".to_owned(),
      "/search-pass",
      Duration::days(1),
   ));
   let response = render(state, &jar, "Search pass", content);
   private((jar, response).into_response())
}

/// `issued` is the pass the admin just handed out, shown once.
fn account_page(
   state: &AppState,
   jar: &CookieJar,
   account: &Account,
   notice: Option<Notice>,
   issued: Option<&view::Issued<'_>>,
) -> Response {
   let price = donations::format_usd(state.passes.price_cents());
   let methods = methods(state);
   let paid_until = passes::date(account.paid_until);
   let current = passes::current_address();
   let search_gate = state.search_gate.status();
   let at = now();
   let active = account.paid_until > at;
   let maintenance_api_allowed =
      active && search_gate.maintenance_api_accounts.contains(&account.id);
   let (public_search_count, pass_search_count) = state.api.sessions.search_pool_counts();
   let admin = account.is_admin().then_some(view::Admin {
      default_days: passes::PASS_DAYS,
      max_days: passes::MAX_GRANT_DAYS,
      issued,
      search_gate: &search_gate,
      public_search_count,
      pass_search_count,
   });
   let content = view::render_account(&view::AccountPage {
      account_id: account.id,
      username: &account.username,
      email: &account.email,
      paid_until: &paid_until,
      active,
      renews: account.renews,
      card: account.card,
      addresses: &account.addresses,
      current: current.as_deref(),
      max_addresses: passes::MAX_ADDRESSES,
      keys: &account.keys,
      max_keys: passes::MAX_KEYS,
      price: &price,
      market: customer_market(state),
      search_override: state.passes.account_override(account.id),
      usage: state.passes.search_usage(account.id),
      boost: account.boost_status(at),
      methods: &methods,
      search_gate: search_gate.mode,
      api_maintenance: search_gate.api_maintenance,
      maintenance_api_allowed,
      mail: state.passes.mail_enabled(),
      notice,
      admin,
   });
   render(state, jar, "Your search pass", content)
}

/// Back to the account page when signed in, otherwise the purchase page.
fn refuse(state: &AppState, jar: CookieJar, signed_in: bool, key: &str) -> Response {
   if signed_in {
      return see_note(key);
   }
   buy_page(state, jar, note(key))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BuyForm {
   #[serde(default)]
   provider: String,
   #[serde(default)]
   email:    String,
}

async fn buy(State(state): State<AppState>, jar: CookieJar, Form(form): Form<BuyForm>) -> Response {
   checkout(&state, jar, &form.provider, &form.email, None).await
}

// A missing pack selection must never start a normal monthly subscription.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BoostForm {
   provider: String,
   boost:    String,
}

async fn buy_boost(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<BoostForm>,
) -> Response {
   checkout(&state, jar, &form.provider, "", Some(&form.boost)).await
}

async fn checkout(
   state: &AppState,
   jar: CookieJar,
   provider: &str,
   email: &str,
   boost: Option<&str>,
) -> Response {
   let account_id = state.passes.signed_in(&jar);
   let signed_in = account_id.is_some();
   if !donations::provider_ready(&state.config.donations, provider) {
      return refuse(state, jar, signed_in, "method");
   }
   let email = if signed_in { "" } else { email.trim() };
   if boost.is_some() {
      if !account_id.is_some_and(|id| state.passes.account_active(id)) {
         return refuse(state, jar, signed_in, "boost-login");
      }
      // The store checks the owner, quantity and price against the database.
      // The access gate and provider configuration live here.
      if !customer_market(state).settings.sell_boost {
         return see_note("boost-offer");
      }
   } else if let Some(id) = account_id {
      if provider == "stripe"
         && matches!(state.passes.account(id).await, Ok(Some(account)) if account.renews)
      {
         return see_note("renews");
      }
   } else if !email.is_empty() && !passes::plausible_email(email) {
      return refuse(state, jar, false, "bad-email");
   } else if email.is_empty() && jar.get(passes::CHECK_COOKIE).is_none() {
      return refuse(state, jar, false, "cookies");
   }
   if !state.passes.allow_checkout() {
      return refuse(state, jar, signed_in, "busy");
   }
   let origin = current_origin(state.config.url_prefix());
   let order = NewOrder {
      provider,
      email,
      account_id,
      boost,
      origin: &origin,
   };
   let (order_id, claim) = match state.passes.create_order(&order).await {
      Ok(Some(created)) => created,
      Ok(None) => return see_note("boost-offer"),
      Err(err) => {
         tracing::warn!("search pass order not stored: {err}");
         return refuse(state, jar, signed_in, "unavailable");
      },
   };
   match state
      .passes
      .checkout(&order_id, &origin, &state.paygate_ledger)
      .await
   {
      Ok(url) => {
         let jar = jar.add(cookie(
            state,
            passes::ORDER_COOKIE,
            format!("{order_id}.{claim}"),
            "/search-pass",
            Duration::days(7),
         ));
         checkout_handoff(state, jar, &url)
      },
      Err(err) => {
         tracing::warn!(provider, "search pass checkout failed: {err}");
         refuse(state, jar, signed_in, "checkout")
      },
   }
}

/// Page on this site between the buy form and the provider's checkout.
///
/// Answering the form post with a redirect straight to Stripe/PayGate/LZT
/// makes Chromium/Brave run that cross-origin hop through CSP `form-action`
/// (it checks form redirect chains), which does not — and should not — list
/// the payment hosts, so Brave blocked `/search-pass/buy` outright. A normal
/// page that navigates on is not a form submission, so it is not checked.
/// Mirrors `checkout_handoff` in `routes::donate`.
fn checkout_handoff(state: &AppState, jar: CookieJar, url: &str) -> Response {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let markup = PageLayout::new(
      &state.config,
      "Checkout",
      view::render_checkout_handoff(url),
   )
   .description("Search pass checkout")
   .prefs(&prefs)
   .no_ads()
   .render();
   let mut response = Html(markup.into_string()).into_response();
   if let Ok(refresh) = HeaderValue::from_str(&format!("0; url={url}")) {
      response.headers_mut().insert(header::REFRESH, refresh);
   }
   private((jar, response).into_response())
}

#[derive(Deserialize)]
struct ReturnQuery {
   order:      Option<String>,
   session_id: Option<String>,
}

fn show_return(state: &AppState, jar: CookieJar, page: &view::Return<'_>) -> Response {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let refresh = html! { meta http-equiv="refresh" content="10"; };
   let mut layout = PageLayout::new(&state.config, "Search pass", view::render_return(page))
      .description("Search pass checkout")
      .prefs(&prefs)
      .no_ads();
   if matches!(page, view::Return::Waiting) {
      layout = layout.head_extra(&refresh);
   }
   private((jar, Html(layout.render().into_string())).into_response())
}

async fn back_from_checkout(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<ReturnQuery>,
) -> Response {
   let Some(order_id) = query.order.filter(|id| passes::valid_order_id(id)) else {
      return show_return(&state, jar, &view::Return::Unknown);
   };
   let mut order = match state.passes.order(&order_id).await {
      Ok(Some(order)) => order,
      Ok(None) => return show_return(&state, jar, &view::Return::Unknown),
      Err(err) => {
         tracing::warn!("search pass order not read: {err}");
         return refuse(&state, jar, false, "unavailable");
      },
   };
   // The buyer is here to see the login, so it is not mailed from this check.
   if !order.paid
      && state
         .passes
         .check_order(&order, query.session_id.as_deref(), false)
         .await
   {
      match state.passes.order(&order_id).await {
         Ok(Some(paid)) => order = paid,
         _ => return refuse(&state, jar, false, "unavailable"),
      }
   }
   if !order.paid {
      return show_return(&state, jar, &view::Return::Waiting);
   }

   let claim = order_cookie(&jar)
      .filter(|(id, _)| *id == order.id)
      .map(|(_, claim)| claim.to_owned());
   let jar = jar.remove(Cookie::build((passes::ORDER_COOKIE, "")).path("/search-pass"));
   if let Some(packs) = order.boost_packs {
      return show_return(&state, jar, &view::Return::Boosted { packs });
   }
   if order.renewal {
      let paid_until = match order.account_id {
         Some(id) => state.passes.account(id).await.ok().flatten(),
         None => None,
      }
      .map(|account| passes::date(account.paid_until))
      .unwrap_or_default();
      return show_return(&state, jar, &view::Return::Renewed {
         paid_until: &paid_until,
      });
   }

   if let Some(claim) = claim {
      match state.passes.claim(&order.id, &claim).await {
         Ok(Claim::Issued {
            session,
            username,
            password,
            paid_until,
            emailed,
         }) => {
            let jar = jar.add(session_cookie(&state, session));
            let paid_until = passes::date(paid_until);
            let to = emailed.then(|| passes::masked_email(&order.email));
            return show_return(&state, jar, &view::Return::Issued {
               username:   &username,
               password:   &password,
               paid_until: &paid_until,
               emailed:    to.as_deref(),
            });
         },
         Ok(Claim::SignedIn {
            session,
            username,
            paid_until,
         }) => {
            let jar = jar.add(session_cookie(&state, session));
            let paid_until = passes::date(paid_until);
            return show_return(&state, jar, &view::Return::SignedIn {
               username:   &username,
               paid_until: &paid_until,
            });
         },
         Ok(Claim::Refused) => {},
         Err(err) => {
            tracing::warn!("search pass login not handed over: {err}");
            return refuse(&state, jar, false, "unavailable");
         },
      }
   }

   if !order.email.is_empty() && state.passes.mail_enabled() {
      let origin = current_origin(state.config.url_prefix());
      state.passes.send_login(&order, &origin).await;
      let to = passes::masked_email(&order.email);
      return show_return(&state, jar, &view::Return::Emailed { to: &to });
   }
   show_return(&state, jar, &view::Return::OtherBrowser)
}

async fn login_page(State(state): State<AppState>, jar: CookieJar) -> Response {
   if state.passes.signed_in(&jar).is_some() {
      return see("/search-pass");
   }
   render(&state, &jar, "Log in", view::render_login(None))
}

#[derive(Deserialize)]
struct LoginForm {
   #[serde(default)]
   username: String,
   #[serde(default)]
   password: String,
}

async fn login(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<LoginForm>,
) -> Response {
   match state.passes.login(&form.username, &form.password).await {
      Ok(Some(session)) => {
         let jar = jar.add(session_cookie(&state, session));
         private((jar, Redirect::to("/search-pass")).into_response())
      },
      Ok(None) => {
         render(
            &state,
            &jar,
            "Log in",
            view::render_login(Some(bad("That username and password do not match."))),
         )
      },
      Err(err) => {
         tracing::warn!("search pass login failed: {err}");
         render(
            &state,
            &jar,
            "Log in",
            view::render_login(note("unavailable")),
         )
      },
   }
}

async fn logout(State(state): State<AppState>, jar: CookieJar) -> Response {
   state.passes.logout(&jar).await;
   let jar = jar.remove(Cookie::build((passes::SESSION_COOKIE, "")).path("/"));
   private((jar, Redirect::to("/search-pass")).into_response())
}

async fn forgot_page(State(state): State<AppState>, jar: CookieJar) -> Response {
   render(
      &state,
      &jar,
      "Forgot your login",
      view::render_forgot(state.passes.mail_enabled(), false),
   )
}

#[derive(Deserialize)]
struct EmailForm {
   #[serde(default)]
   email: String,
}

async fn forgot(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<EmailForm>,
) -> Response {
   let email = form.email.trim();
   if state.passes.mail_enabled() && passes::plausible_email(email) {
      let origin = current_origin(state.config.url_prefix());
      if let Err(err) = state.passes.forgot(email, &origin).await {
         tracing::warn!("search pass reset not sent: {err}");
      }
   }
   render(
      &state,
      &jar,
      "Forgot your login",
      view::render_forgot(state.passes.mail_enabled(), true),
   )
}

#[derive(Deserialize)]
struct AddressForm {
   #[serde(default)]
   action: String,
   #[serde(default)]
   ip:     String,
}

async fn addresses(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<AddressForm>,
) -> Response {
   let Some(account_id) = state.passes.signed_in(&jar) else {
      return see("/search-pass/login");
   };
   let key = match form.action.as_str() {
      "current" => passes::current_address(),
      "add" => passes::address_key(&form.ip),
      "remove" => {
         return match state
            .passes
            .remove_address(account_id, form.ip.trim())
            .await
         {
            Ok(()) => {
               spawn_pass_ip_sync(&state);
               see_note("removed")
            },
            Err(err) => {
               tracing::warn!("search pass address not removed: {err}");
               see_note("unavailable")
            },
         };
      },
      _ => None,
   };
   let Some(key) = key else {
      return see_note("bad-ip");
   };
   match state.passes.add_address(account_id, &key).await {
      Ok(Listing::Added) => {
         spawn_pass_ip_sync(&state);
         see_note("added")
      },
      Ok(Listing::AlreadyListed) => see_note("listed"),
      Ok(Listing::Full) => see_note("full"),
      Err(err) => {
         tracing::warn!("search pass address not added: {err}");
         see_note("unavailable")
      },
   }
}

fn spawn_pass_ip_sync(state: &AppState) {
   if !state.cloudflare.configured() {
      return;
   }
   let edge = state.cloudflare.clone();
   let ips = state.passes.active_whitelisted_ips();
   tokio::spawn(async move {
      if let Err(err) = edge.sync_pass_ips(&ips).await {
         tracing::warn!("Cloudflare pass IP list sync failed after address update: {err}");
      }
   });
}

#[derive(Deserialize)]
struct KeyForm {
   #[serde(default)]
   action: String,
   #[serde(default)]
   label:  String,
}

async fn keys(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<KeyForm>,
) -> Response {
   let Some(account_id) = state.passes.signed_in(&jar) else {
      return see("/search-pass/login");
   };
   if form.action == "revoke" {
      return match state.passes.revoke_key(account_id, form.label.trim()).await {
         Ok(true) => see_note("key-removed"),
         Ok(false) => see_note("bad-key"),
         Err(err) => {
            tracing::warn!("search pass key not revoked: {err}");
            see_note("unavailable")
         },
      };
   }
   if form.action != "create" {
      return see("/search-pass");
   }
   match state.passes.create_key(account_id).await {
      Ok(passes::Minted::Created(key)) => {
         let origin = current_origin(state.config.url_prefix());
         let access = state.search_gate.access(Some(account_id));
         let search_restricted = match access.mode {
            crate::config::SearchGateMode::BrowserMaintenance => !access.maintenance_api_allowed,
            crate::config::SearchGateMode::AdminOnly => !state.passes.is_admin_request(&jar),
            _ => false,
         };
         render(
            &state,
            &jar,
            "New API key",
            view::render_new_key(&key, &origin, search_restricted),
         )
      },
      Ok(passes::Minted::Full) => see_note("key-full"),
      Err(err) => {
         tracing::warn!("search pass key not minted: {err}");
         see_note("unavailable")
      },
   }
}

async fn email(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<EmailForm>,
) -> Response {
   let Some(account_id) = state.passes.signed_in(&jar) else {
      return see("/search-pass/login");
   };
   let email = form.email.trim();
   if !email.is_empty() && !passes::plausible_email(email) {
      return see_note("bad-email");
   }
   match state.passes.set_email(account_id, email).await {
      Ok(()) => {
         see_note(if email.is_empty() {
            "no-email"
         } else {
            "email"
         })
      },
      Err(err) => {
         tracing::warn!("search pass email not saved: {err}");
         see_note("unavailable")
      },
   }
}

async fn new_password(State(state): State<AppState>, jar: CookieJar) -> Response {
   let Some(account_id) = state.passes.signed_in(&jar) else {
      return see("/search-pass/login");
   };
   let account = match state.passes.account(account_id).await {
      Ok(Some(account)) => account,
      Ok(None) => return see("/search-pass/login"),
      Err(err) => {
         tracing::warn!("search pass account not read: {err}");
         return see_note("unavailable");
      },
   };
   match state.passes.new_password(account_id).await {
      Ok(password) => {
         render(
            &state,
            &jar,
            "New password",
            view::render_new_password(&account.username, &password),
         )
      },
      Err(err) => {
         tracing::warn!("search pass password not changed: {err}");
         see_note("unavailable")
      },
   }
}

async fn stop_renewal(State(state): State<AppState>, jar: CookieJar) -> Response {
   let Some(account_id) = state.passes.signed_in(&jar) else {
      return see("/search-pass/login");
   };
   match state.passes.stop_renewal(account_id).await {
      Ok(()) => see_note("stopped"),
      Err(err) => {
         tracing::warn!("card renewal not stopped: {err}");
         see_note("stop-failed")
      },
   }
}

#[derive(Deserialize)]
struct GrantForm {
   #[serde(default)]
   email: String,
   #[serde(default)]
   days:  String,
}

fn grant_days(raw: &str) -> Option<i64> {
   let raw = raw.trim();
   if raw.is_empty() {
      return Some(passes::PASS_DAYS);
   }
   raw.parse()
      .ok()
      .filter(|days| (1..=passes::MAX_GRANT_DAYS).contains(days))
}

/// Issues a pass by hand. Only the admin account's session may use it.
async fn grant(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<GrantForm>,
) -> Response {
   let Some(account_id) = state.passes.signed_in(&jar) else {
      return see("/search-pass/login");
   };
   let admin = match state.passes.account(account_id).await {
      Ok(Some(account)) if account.is_admin() => account,
      Ok(Some(_)) => return private(StatusCode::NOT_FOUND.into_response()),
      Ok(None) => return see("/search-pass/login"),
      Err(err) => {
         tracing::warn!("search pass account not read: {err}");
         return see_note("unavailable");
      },
   };
   let refuse = |text| account_page(&state, &jar, &admin, Some(bad(text)), None);
   let Some(days) = grant_days(&form.days) else {
      return refuse("Days must be a whole number from 1 to 366.");
   };
   let email = form.email.trim();
   if !email.is_empty() && !passes::plausible_email(email) {
      return refuse("That donor email does not look right.");
   }
   match state.passes.grant(email, days).await {
      Ok(granted) => {
         let origin = current_origin(state.config.url_prefix());
         let paid_until = passes::date(granted.paid_until);
         let issued = view::Issued {
            username: &granted.username,
            password: granted.password.as_deref(),
            paid_until: &paid_until,
            days,
            origin: &origin,
         };
         let notice = Notice {
            tone: Tone::Good,
            text: if granted.extended {
               "Pass extended."
            } else {
               "Pass issued."
            },
         };
         account_page(&state, &jar, &admin, Some(notice), Some(&issued))
      },
      Err(err) => {
         tracing::warn!("admin pass not issued: {err}");
         refuse("The pass was not saved. Check the logs.")
      },
   }
}

#[derive(Deserialize)]
struct SearchGateForm {
   #[serde(default)]
   mode: String,
}

/// Switches the live search gate mode. Only the admin account's session may use
/// it.
async fn set_search_gate(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<SearchGateForm>,
) -> Response {
   let Some(account_id) = state.passes.signed_in(&jar) else {
      return see("/search-pass/login");
   };
   match state.passes.account(account_id).await {
      Ok(Some(account)) if account.is_admin() => {},
      Ok(Some(_)) => return private(StatusCode::NOT_FOUND.into_response()),
      Ok(None) => return see("/search-pass/login"),
      Err(err) => {
         tracing::warn!("search pass account not read: {err}");
         return see_note("unavailable");
      },
   }
   let requested = form.mode.trim();
   if requested.eq_ignore_ascii_case("reset") {
      return match state.search_gate.reset().await {
         Ok(_) => see_note("gate-reset"),
         Err(err) => {
            tracing::warn!("search gate reset failed: {err}");
            see_note("unavailable")
         },
      };
   }
   let Some(mode) = crate::config::SearchGateMode::parse(requested) else {
      return see_note("unavailable");
   };
   if mode.requires_turnstile() && !state.config.turnstile.configured() {
      return see_note("gate-no-keys");
   }
   match state.search_gate.save(mode).await {
      Ok(()) => {
         let key = match mode {
            crate::config::SearchGateMode::PassOnly => "gate-pass-only",
            crate::config::SearchGateMode::Turnstile => "gate-turnstile",
            crate::config::SearchGateMode::Off => "gate-off",
            crate::config::SearchGateMode::AdminOnly => "gate-admin-only",
            crate::config::SearchGateMode::BrowserMaintenance => "gate-browser-maintenance",
         };
         see_note(key)
      },
      Err(err) => {
         tracing::warn!("search gate update failed: {err}");
         see_note("unavailable")
      },
   }
}

#[derive(Deserialize)]
struct PoolMoveForm {
   #[serde(default)]
   to:    String,
   #[serde(default)]
   count: String,
}

/// Bulk-moves active search accounts between `search-pass` and public `search`.
/// Only the admin account's session may use it.
async fn move_search_pool(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(form): Form<PoolMoveForm>,
) -> Response {
   use crate::types::AccountPool;
   let Some(account_id) = state.passes.signed_in(&jar) else {
      return see("/search-pass/login");
   };
   match state.passes.account(account_id).await {
      Ok(Some(account)) if account.is_admin() => {},
      Ok(Some(_)) => return private(StatusCode::NOT_FOUND.into_response()),
      Ok(None) => return see("/search-pass/login"),
      Err(err) => {
         tracing::warn!("search pass account not read: {err}");
         return see_note("unavailable");
      },
   }
   let Ok(count) = form.count.trim().parse::<usize>() else {
      return see_note("pool-move-bad");
   };
   if count == 0 {
      return see_note("pool-move-bad");
   }
   let (from, to, ok_note) = match AccountPool::parse(&form.to) {
      Some(AccountPool::Search) => {
         (
            AccountPool::SearchPass,
            AccountPool::Search,
            "pool-moved-public",
         )
      },
      Some(AccountPool::SearchPass) => {
         (
            AccountPool::Search,
            AccountPool::SearchPass,
            "pool-moved-pass",
         )
      },
      _ => return see_note("pool-move-bad"),
   };
   match state
      .api
      .sessions
      .move_search_pool_accounts(from, to, count)
      .await
   {
      Ok(summary) => {
         if summary.moved > 0 {
            state.api.wake_search_check();
            see_note(ok_note)
         } else {
            see_note("pool-move-empty")
         }
      },
      Err(err) => {
         tracing::warn!("admin pool transfer failed: {err}");
         see_note("unavailable")
      },
   }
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
      "{}/search-pass/paygate/callback",
      state.config.url_prefix().trim_end_matches('/')
   );
   if !paygate::verify_callback_signature(paygate_cfg, &callback_base, uri.query(), &headers).await
   {
      tracing::warn!("search pass paygate callback signature rejected");
      return private(StatusCode::FORBIDDEN.into_response());
   }
   let Some(cb) = uri.query().and_then(|qs| paygate::parse_callback(qs, "order")) else {
      return private(StatusCode::BAD_REQUEST.into_response());
   };
   if !passes::valid_order_id(&cb.id) {
      return private(StatusCode::BAD_REQUEST.into_response());
   }
   // Coins that are only seen on the chain can still be double spent, so record
   // `sent` for immediate checkout redirect without issuing the pass yet.
   if cb.pending {
      if let Ok(Some(order)) = state.passes.order(&cb.id).await
         && matches!(order.provider.as_str(), "paygate_crypto" | "paygate_card")
         && !order.paid
      {
         state
            .paygate_ledger
            .record_sent(&CallbackUpdate {
               id:                   &order.id,
               kind:                 "search_pass",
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
   let order = match state.passes.order(&cb.id).await {
      Ok(Some(order)) => order,
      Ok(None) => return private((StatusCode::OK, "ok").into_response()),
      Err(err) => {
         tracing::warn!(order = cb.id, "search pass order not read on callback: {err}");
         return private(StatusCode::SERVICE_UNAVAILABLE.into_response());
      },
   };
   if !matches!(order.provider.as_str(), "paygate_crypto" | "paygate_card") {
      return private((StatusCode::OK, "ok").into_response());
   }
   if order.paid {
      return private((StatusCode::OK, "ok").into_response());
   }
   let received_cents =
      match paygate::received_usd_cents(paygate_cfg, &cb.coin, cb.value_coin).await {
         Ok(cents) => cents,
         Err(err) => {
            tracing::warn!(
               order = cb.id,
               coin = cb.coin,
               "search pass paygate price lookup failed: {}",
               err.0
            );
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
            kind:                 "search_pass",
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
      tracing::warn!(
         order = cb.id,
         provider = order.provider,
         coin = cb.coin,
         received_cents,
         owed = order.cents,
         "search pass paygate paid short"
      );
      return private((StatusCode::OK, "ok").into_response());
   };
   let settled = state
      .passes
      .settle(
         &Payment {
            order_id:     &order.id,
            provider:     &order.provider,
            reference:    cb.reference(),
            cents:        settlement_cents,
            subscription: None,
         },
         true,
      )
      .await;
   // Do not acknowledge a callback or mark the invoice paid until the pass
   // or boost is committed. A provider retry is safe for a settled order.
   if !settled {
      return private(StatusCode::SERVICE_UNAVAILABLE.into_response());
   }
   state
      .paygate_ledger
      .record_callback(&CallbackUpdate {
         id:                   &order.id,
         kind:                 "search_pass",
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
   tracing::info!(
      order = order.id,
      provider = order.provider,
      coin = cb.coin,
      address_in = cb.address_in,
      received_cents,
      settlement_cents,
      "search pass paygate callback processed"
   );
   private((StatusCode::OK, "ok").into_response())
}

/// Taken as a hint: the invoice is read back from LZT before it counts.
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
      tracing::warn!("search pass lzt callback rejected");
      return StatusCode::UNAUTHORIZED.into_response();
   }
   let Ok(payload) = serde_json::from_slice::<Value>(&body) else {
      return StatusCode::BAD_REQUEST.into_response();
   };
   let invoice = payload.get("invoice").unwrap_or(&payload);
   let order_id = invoice["payment_id"].as_str().unwrap_or("");
   if passes::valid_order_id(order_id)
      && let Ok(Some(order)) = state.passes.order(order_id).await
      && !order.paid
   {
      state.passes.check_order(&order, None, true).await;
   }
   StatusCode::OK.into_response()
}

#[cfg(test)]
mod tests {
   use axum::{
      body::Body,
      extract::{
         FromRequest as _,
         Request,
      },
   };

   use super::*;

   #[tokio::test]
   async fn subscription_and_boost_forms_are_not_interchangeable() {
      let post = |data: &'static str| {
         Request::post("/search-pass/boost")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(data))
            .unwrap()
      };
      let ordinary = "provider=stripe";
      let upgrade = "provider=stripe&boost=offer";
      assert!(
         Form::<BuyForm>::from_request(post(ordinary), &())
            .await
            .is_ok()
      );
      assert!(
         Form::<BuyForm>::from_request(post(upgrade), &())
            .await
            .is_err()
      );
      assert!(
         Form::<BoostForm>::from_request(post(ordinary), &())
            .await
            .is_err()
      );
      let Form(parsed) = Form::<BoostForm>::from_request(post(upgrade), &())
         .await
         .unwrap();
      assert_eq!(parsed.boost, "offer");
      let extra = "provider=stripe&boost=offer&cents=1&account_id=3";
      assert!(
         Form::<BoostForm>::from_request(post(extra), &())
            .await
            .is_err()
      );
   }
}
