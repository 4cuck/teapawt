//! Search access rules, controlled live by `state.search_gate`.

use std::{
   collections::HashMap,
   sync::{
      LazyLock,
      Mutex,
   },
};

use axum::{
   http::{
      HeaderValue,
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse,
      Redirect,
      Response,
   },
};
use axum_extra::extract::{
   CookieJar,
   cookie::{
      Cookie,
      SameSite,
   },
};
use data_encoding::HEXLOWER;
use ring::hmac;
use serde::Deserialize;
use time::{
   Duration,
   OffsetDateTime,
};

use crate::{
   AppState,
   api::budget,
   config::SearchGateMode,
   passes::limits::{
      Endpoint,
      Limited,
   },
   search_gate::{
      SearchAccess,
      SearchSource,
   },
   types::Prefs,
   views::{
      layout,
      search as search_view,
   },
};

const COOKIE: &str = "search_pass";
// Like paid_search_pass, this must match the CDN's `search_pass=` cookie
// bypass.
const BROWSER_COOKIE: &str = "browser_search_pass";
const BROWSER_ACTION: &str = "browser_search";
pub(super) const BROWSER_ONLY_MESSAGE: &str =
   "This search interface is unavailable during maintenance. Open /search in your browser.";

/// Classify responses including those issued before the search handler.
/// A WebSocket read carries a separate, server-set endpoint extension.
pub(super) fn search_endpoint(path: &str) -> Option<Endpoint> {
   let path = path.strip_suffix("/index.md").unwrap_or(path);
   let mut segments = path.split('/').skip(1);
   match (
      segments.next(),
      segments.next(),
      segments.next(),
      segments.next(),
   ) {
      (Some("api"), Some("search"), None, None) => Some(Endpoint::Api),
      (Some("api"), Some("communities"), Some("search"), None) => Some(Endpoint::CommunityApi),
      (Some("search"), Some("rss"), None, None) => Some(Endpoint::Rss),
      (Some(_), Some("search"), Some("rss"), None) => Some(Endpoint::ProfileRss),
      (Some("search"), None, None, None) => Some(Endpoint::Search),
      (Some("hashtag"), Some(_), None, None) => Some(Endpoint::Hashtag),
      (Some(_), Some("search"), None, None) => Some(Endpoint::Profile),
      (Some(_), Some("status" | "statuses"), Some(_), Some("quotes"))
         if segments.next().is_none() =>
      {
         Some(Endpoint::Quotes)
      },
      _ => None,
   }
}

#[derive(Clone, Copy)]
enum Check<'a> {
   Standard,
   Browser { client: &'a str, paid: bool },
}

impl Check<'_> {
   const fn minutes(self) -> i64 {
      match self {
         Self::Browser { paid: true, .. } => 10,
         _ => 5,
      }
   }

   const fn cookie(self) -> &'static str {
      match self {
         Self::Standard => COOKIE,
         Self::Browser { .. } => BROWSER_COOKIE,
      }
   }

   const fn action(self) -> Option<&'static str> {
      match self {
         Self::Standard => None,
         Self::Browser { .. } => Some(BROWSER_ACTION),
      }
   }

   fn signed_value(self, expiry: i64) -> String {
      match self {
         Self::Standard => expiry.to_string(),
         Self::Browser { client, paid } => format!("{BROWSER_COOKIE}:{client}:{paid}:{expiry}"),
      }
   }
}

static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
   reqwest::Client::builder()
      .timeout(std::time::Duration::from_secs(5))
      .build()
      .expect("turnstile client")
});

/// A token Cloudflare already accepted. A second submit of the same checkbox
/// (a retry, or the redirect that follows the first) is the same pass.
static ACCEPTED: LazyLock<Mutex<HashMap<String, i64>>> =
   LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Deserialize)]
struct Siteverify {
   success:     bool,
   action:      Option<String>,
   #[serde(default, rename = "error-codes")]
   error_codes: Vec<String>,
}

/// Where to send the visitor after the checkbox, and the form that posts it.
pub struct Prompt<'a> {
   pub endpoint: Endpoint,
   pub resume:   &'a str,
   pub action:   &'a str,
   pub fields:   &'a [(&'a str, &'a str)],
}

const fn should_degrade_rate_limited_pass(
   endpoint: Endpoint,
   mode: SearchGateMode,
   has_pass: bool,
   has_free_offer: bool,
) -> bool {
   !has_free_offer
      && has_pass
      && matches!(endpoint.channel(), crate::passes::limits::Channel::Browser)
      && !matches!(mode, SearchGateMode::AdminOnly)
}

/// Return the result source whose quota was charged. `Err` is a refusal,
/// a Turnstile prompt, or the redirect that stores a solved check.
/// When a Search Pass user reaches their live rate limit in browser mode,
/// falls back to `SearchSource::Degraded` instead of a rate-limit error page.
pub async fn admit(
   state: &AppState,
   jar: &CookieJar,
   prefs: &Prefs,
   token: Option<&str>,
   prompt: Prompt<'_>,
) -> Result<SearchSource, Response> {
   let (_source, charge) = authorize(state, jar, prefs, token, prompt).await?;
   charge()
}

/// Run every access check before a cache read. Ordinary searches charge
/// immediately in `admit`; Quotes defer the same charge until a cache miss.
pub(super) async fn authorize(
   state: &AppState,
   jar: &CookieJar,
   prefs: &Prefs,
   token: Option<&str>,
   prompt: Prompt<'_>,
) -> Result<(SearchSource, impl FnOnce() -> Result<SearchSource, Response>), Response> {
   let access = state.search_gate.access(None);
   check_browser(state, jar, prefs, token, &prompt, access).await?;
   let has_pass = state.passes.admits(jar);
   let (source, charge) =
      state
         .passes
         .prepare_search(Some(jar), prompt.endpoint, access.public_source());
   let charge_browser = move || {
      match charge() {
         Ok(()) => Ok(source),
         Err((limit, offer)) => {
            if should_degrade_rate_limited_pass(
               prompt.endpoint,
               access.mode,
               has_pass,
               offer.is_some(),
            ) {
               return Ok(SearchSource::Degraded);
            }
            let (title, content) = match offer {
               Some(rates) if access.mode != SearchGateMode::AdminOnly => {
                  let price = crate::donations::format_usd(state.passes.price_cents());
                  (
                     "Free live search limit · Search Pass",
                     search_view::render_free_live_limit(limit, rates, &price),
                  )
               },
               _ => {
                  (
                     "Search limit reached",
                     search_view::render_search_limit(limit),
                  )
               },
            };
            let markup = layout::PageLayout::new(&state.config, title, content)
               .prefs(prefs)
               .referer(prompt.resume)
               .no_ads()
               .render();
            Err(limited(limit, Html(markup.into_string())))
         },
      }
   };
   Ok((source, charge_browser))
}

async fn check_browser(
   state: &AppState,
   jar: &CookieJar,
   prefs: &Prefs,
   token: Option<&str>,
   prompt: &Prompt<'_>,
   access: SearchAccess,
) -> Result<(), Response> {
   let client = (access.mode == SearchGateMode::BrowserMaintenance)
      .then(budget::current_client)
      .flatten();
   let check = match access.mode {
      SearchGateMode::Off => return Ok(()),
      SearchGateMode::AdminOnly => {
         if state.passes.is_admin_request(jar) {
            return Ok(());
         }
         return Err(maintenance(state, prefs, prompt.resume));
      },
      SearchGateMode::PassOnly => {
         if state.passes.admits(jar) {
            return Ok(());
         }
         return Err(pass_required(state, prefs, prompt.resume));
      },
      SearchGateMode::Turnstile => Check::Standard,
      SearchGateMode::BrowserMaintenance => {
         let paid = budget::has_search_pass();
         if !paid && !access.maintenance_public_search {
            return Err(paid_maintenance(state, prefs, prompt.resume));
         }
         let Some(client) = client
            .as_ref()
            .filter(|_| state.config.turnstile.configured())
         else {
            return Err(denied(
               (
                  StatusCode::SERVICE_UNAVAILABLE,
                  "Browser search verification is temporarily unavailable.",
               )
                  .into_response(),
            ));
         };
         Check::Browser {
            client: client.as_str(),
            paid,
         }
      },
   };

   let key = &state.config.config.hmac_key;
   let token = token.filter(|token| !token.is_empty());
   if pass_valid(key, jar, check) || (matches!(check, Check::Standard) && state.passes.admits(jar))
   {
      return if token.is_some() {
         let origin = crate::utils::host::current_origin(state.config.url_prefix());
         Err(redirect(None, &absolute(&origin, prompt.resume)))
      } else {
         Ok(())
      };
   }
   let Some(token) = token else {
      return Err(challenge(state, prefs, prompt, check, false));
   };
   let fresh = verify_action(&state.config.turnstile.secret_key, token, check.action()).await;
   // Maintenance only accepts a fresh token for this widget. A token used in
   // another check, or already redeemed, cannot mint a maintenance cookie.
   let legacy_retry = matches!(check, Check::Standard);
   if fresh.is_ok() || (legacy_retry && already_accepted(token)) {
      if legacy_retry && fresh.is_ok() {
         remember(token);
      }
      tracing::info!("search check passed");
      let cookie = pass_cookie(key, state.config.server.https, check);
      let origin = crate::utils::host::current_origin(state.config.url_prefix());
      return Err(redirect(Some(cookie), &absolute(&origin, prompt.resume)));
   }
   let codes = fresh.unwrap_err();
   tracing::info!(errors = %codes.join(","), "search check failed");
   Err(challenge(state, prefs, prompt, check, true))
}

/// Whether this visitor may use non-interactive search feeds (search RSS).
#[must_use]
pub fn cleared(state: &AppState, jar: &CookieJar, mode: SearchGateMode) -> bool {
   match mode {
      SearchGateMode::Off => true,
      SearchGateMode::AdminOnly => state.passes.is_admin_request(jar),
      SearchGateMode::PassOnly => state.passes.admits(jar),
      SearchGateMode::Turnstile => {
         pass_valid(&state.config.config.hmac_key, jar, Check::Standard) || state.passes.admits(jar)
      },
      SearchGateMode::BrowserMaintenance => false,
   }
}

/// Whether a cookie-less machine caller (MCP / A2A) may run search right now.
#[must_use]
pub fn admits_non_browser(state: &AppState, mode: SearchGateMode) -> bool {
   match mode {
      SearchGateMode::Off => true,
      SearchGateMode::AdminOnly => state.passes.is_admin_key(),
      SearchGateMode::PassOnly | SearchGateMode::Turnstile => state.passes.admits_address(),
      SearchGateMode::BrowserMaintenance => false,
   }
}

/// An intentional search refusal, including a 503 from maintenance, is not
/// an upstream failure and must not be cached.
pub(super) fn denied(mut response: Response) -> Response {
   response
      .extensions_mut()
      .insert(crate::stats::Outcome::Rejected);
   super::import::no_store(response.headers_mut());
   response
}

/// This is an intentional local refusal, not an upstream rate-limit event.
pub(super) fn limited(limit: Limited, body: impl IntoResponse) -> Response {
   let mut response = (StatusCode::TOO_MANY_REQUESTS, body).into_response();
   let headers = response.headers_mut();
   headers.insert(header::RETRY_AFTER, HeaderValue::from(limit.retry_after));
   headers.insert("x-teapot-search", HeaderValue::from_static("limit"));
   headers.insert(
      "x-teapot-search-window",
      HeaderValue::from_static(limit.cause.code()),
   );
   denied(response)
}

/// Safe for public clients, including agent calls. No pass ID, IP address
/// or shared usage counts. A wait of zero means that window still has room.
pub(super) fn quota_details(limit: Limited) -> serde_json::Value {
   let (minute, hour) = limit.waits();
   serde_json::json!({
      "window": limit.cause.code(),
      "shared_ip": limit.shared_full(),
      "retry_after": limit.retry_after,
      "minute": { "limit": limit.rates.minute, "retry_after": minute },
      "hour": { "limit": limit.rates.hour, "retry_after": hour }
   })
}

/// Maintenance-mode refusal page for HTML search routes (HTTP 503, no-store).
pub fn maintenance(state: &AppState, prefs: &Prefs, referer: &str) -> Response {
   maintenance_page(state, prefs, referer, false)
}

pub(super) fn paid_maintenance(state: &AppState, prefs: &Prefs, referer: &str) -> Response {
   maintenance_page(state, prefs, referer, true)
}

fn maintenance_page(state: &AppState, prefs: &Prefs, referer: &str, paid_only: bool) -> Response {
   let content = search_view::render_search_maintenance(paid_only);
   let markup = layout::PageLayout::new(&state.config, "Search maintenance", content)
      .description("Search is temporarily in maintenance mode.")
      .prefs(prefs)
      .referer(referer)
      .no_ads()
      .render();
   denied(
      (
         StatusCode::SERVICE_UNAVAILABLE,
         axum::response::Html(markup.into_string()),
      )
         .into_response(),
   )
}

/// Paid-only refusal page for HTML search routes.
///
/// Uses HTTP 402 (not 403) and strict `no-store` cache headers so Cloudflare
/// never caches a refusal for visitors who authenticate by IP whitelist, API
/// key, or a freshly signed-in session.
pub fn pass_required(state: &AppState, prefs: &Prefs, referer: &str) -> Response {
   let price = crate::donations::format_usd(state.passes.price_cents());
   let content =
      search_view::render_search_pass_required(&price, super::pass::customer_market(state));
   let markup = layout::PageLayout::new(&state.config, "Search requires a Search Pass", content)
      .description("Search requires an active Search Pass subscription.")
      .prefs(prefs)
      .referer(referer)
      .no_ads()
      .render();
   denied(
      (
         StatusCode::PAYMENT_REQUIRED,
         axum::response::Html(markup.into_string()),
      )
         .into_response(),
   )
}

fn challenge(
   state: &AppState,
   prefs: &Prefs,
   prompt: &Prompt<'_>,
   check: Check<'_>,
   failed: bool,
) -> Response {
   let content = search_view::render_turnstile_prompt(
      &state.config.turnstile.site_key,
      prompt.action,
      prompt.fields,
      check.minutes(),
      check.action(),
      failed,
   );
   let markup = layout::PageLayout::new(&state.config, "Confirm this search", content)
      .prefs(prefs)
      .referer(prompt.resume)
      .no_ads()
      .render();
   // 403, not 200. Cloudflare caches this status for search and does not
   // mix it with the finished results.
   let mut response = (
      StatusCode::FORBIDDEN,
      [(
         header::CACHE_CONTROL,
         HeaderValue::from_static("public, max-age=0, s-maxage=300"),
      )],
      axum::response::Html(markup.into_string()),
   )
      .into_response();
   // A challenge is the gate working, not a failed search. Tagging it keeps it
   // out of the error rate, which otherwise reads 90% on a healthy site because
   // every first-time visitor gets one of these.
   response
      .extensions_mut()
      .insert(crate::stats::Outcome::Challenged);
   if matches!(check, Check::Browser { .. }) {
      super::import::no_store(response.headers_mut());
   }
   response
}

pub(super) fn absolute(origin: &str, url: &str) -> String {
   if url.starts_with("http://") || url.starts_with("https://") {
      url.to_owned()
   } else {
      format!("{origin}{url}")
   }
}

fn redirect(cookie: Option<Cookie<'static>>, url: &str) -> Response {
   let redirect = Redirect::to(url);
   let mut response = if let Some(cookie) = cookie {
      (CookieJar::new().add(cookie), redirect).into_response()
   } else {
      redirect.into_response()
   };
   // The visitor solved the challenge and is being sent to their results. That
   // is a finished request, not an unknown outcome; counting it as "other" made
   // a working gate look like tens of thousands of unexplained responses.
   response
      .extensions_mut()
      .insert(crate::stats::Outcome::Success);
   private(response)
}

fn private(mut response: Response) -> Response {
   response.headers_mut().insert(
      header::CACHE_CONTROL,
      HeaderValue::from_static("private, no-store"),
   );
   response
}

fn pass_cookie(key: &str, secure: bool, check: Check<'_>) -> Cookie<'static> {
   let secs = check.minutes() * 60;
   let expiry = OffsetDateTime::now_utc().unix_timestamp() + secs;
   let value = format!("{expiry}.{}", sign(key, expiry, check));
   Cookie::build((check.cookie(), value))
      .path("/")
      .http_only(true)
      .secure(secure)
      .same_site(SameSite::Lax)
      .max_age(Duration::seconds(secs))
      .build()
}

fn pass_valid(key: &str, jar: &CookieJar, check: Check<'_>) -> bool {
   let Some(cookie) = jar.get(check.cookie()) else {
      return false;
   };
   let Some((expiry, mac)) = cookie.value().split_once('.') else {
      return false;
   };
   let Ok(expiry) = expiry.parse::<i64>() else {
      return false;
   };
   let now = OffsetDateTime::now_utc().unix_timestamp();
   if expiry <= now || expiry > now + check.minutes() * 60 + 60 {
      return false;
   }
   let Ok(bytes) = HEXLOWER.decode(mac.as_bytes()) else {
      return false;
   };
   hmac::verify(&mac_key(key), check.signed_value(expiry).as_bytes(), &bytes).is_ok()
}

fn sign(key: &str, expiry: i64, check: Check<'_>) -> String {
   HEXLOWER.encode(hmac::sign(&mac_key(key), check.signed_value(expiry).as_bytes()).as_ref())
}

fn mac_key(key: &str) -> hmac::Key {
   hmac::Key::new(hmac::HMAC_SHA256, key.as_bytes())
}

fn token_id(token: &str) -> String {
   HEXLOWER.encode(ring::digest::digest(&ring::digest::SHA256, token.as_bytes()).as_ref())
}

fn remember(token: &str) {
   let now = OffsetDateTime::now_utc().unix_timestamp();
   let mut accepted = ACCEPTED.lock().unwrap_or_else(|err| err.into_inner());
   accepted.retain(|_, at| now - *at < 120);
   accepted.insert(token_id(token), now);
}

fn already_accepted(token: &str) -> bool {
   let now = OffsetDateTime::now_utc().unix_timestamp();
   ACCEPTED
      .lock()
      .unwrap_or_else(|err| err.into_inner())
      .get(&token_id(token))
      .is_some_and(|at| now - *at < 120)
}

pub(super) async fn verify(secret: &str, token: &str) -> Result<(), Vec<String>> {
   verify_action(secret, token, None).await
}

async fn verify_action(secret: &str, token: &str, action: Option<&str>) -> Result<(), Vec<String>> {
   let remoteip = crate::api::budget::current_client().and_then(|client| {
      client
         .as_str()
         .parse::<std::net::IpAddr>()
         .ok()
         .map(|ip| ip.to_string())
   });
   let mut form = vec![("secret", secret), ("response", token)];
   if let Some(ip) = &remoteip {
      form.push(("remoteip", ip.as_str()));
   }
   let response = CLIENT
      .post("https://challenges.cloudflare.com/turnstile/v0/siteverify")
      .form(&form)
      .send()
      .await
      .map_err(|err| {
         tracing::warn!("search check could not reach Cloudflare: {err}");
         vec!["connection".to_owned()]
      })?;
   let body: Siteverify = response.json().await.map_err(|err| {
      tracing::warn!("search check answer was not JSON: {err}");
      vec!["parse".to_owned()]
   })?;
   if !body.success {
      return Err(body.error_codes);
   }
   if action.is_some() && body.action.as_deref() != action {
      return Err(vec!["action-mismatch".to_owned()]);
   }
   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;

   fn jar_with(value: &str) -> CookieJar {
      CookieJar::new().add(Cookie::new(COOKIE, value.to_owned()))
   }

   #[test]
   fn quota_refusals_are_private_and_distinct_from_upstream_failures() {
      use crate::passes::limits::{
         Cause,
         Rates,
         SearchLimits,
         WindowState,
      };
      let limit = Limited {
         rates:       SearchLimits::default().browser_standard,
         cause:       Cause::Hour,
         network:     false,
         retry_after: 1802,
         own:         WindowState {
            used:        Rates {
               minute: 2,
               hour:   240,
            },
            minute_wait: 0,
            hour_wait:   1802,
         },
         shared:      None,
      };
      let body = search_view::render_search_limit(limit).into_string();
      assert!(body.contains("Try again in 30 min 2 sec"));
      assert!(body.contains("Hourly search limit reached"));
      assert!(body.contains("/search-pass#search-limits"));
      assert!(body.contains("https://nitter.cf/contact"));
      assert!(!body.contains("search-pass-offer"));
      let both = Limited {
         cause: Cause::Both,
         network: true,
         retry_after: 1803,
         shared: Some(WindowState {
            used:        Rates {
               minute: 63,
               hour:   241,
            },
            minute_wait: 16,
            hour_wait:   1803,
         }),
         ..limit
      };
      let shared = search_view::render_search_limit(both).into_string();
      assert!(shared.contains("Other passes on this network"));
      assert!(shared.contains("Minute window: 16 sec left. Hour window: 30 min 3 sec left."));
      assert!(!shared.contains("241"));
      assert_eq!(
         quota_details(both),
         serde_json::json!({
            "window": "both", "shared_ip": true, "retry_after": 1803,
            "minute": { "limit": 60, "retry_after": 16 },
            "hour": { "limit": 240, "retry_after": 1803 },
         })
      );
      assert_eq!(
         limited(both, ()).headers()["x-teapot-search-window"],
         "both"
      );
      let response = limited(limit, Html(body));
      assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
      assert_eq!(response.headers()[header::RETRY_AFTER], "1802");
      assert_eq!(
         response.headers()[header::CACHE_CONTROL],
         "private, no-store"
      );
      assert_eq!(response.headers()["cdn-cache-control"], "no-store");
      assert_eq!(response.headers()["x-teapot-search"], "limit");
      assert_eq!(response.headers()["x-teapot-search-window"], "hour");
      assert!(matches!(
         response.extensions().get::<crate::stats::Outcome>(),
         Some(crate::stats::Outcome::Rejected)
      ));
   }

   #[test]
   fn free_live_quota_page_shows_the_current_pass_and_free_retry_time() {
      use crate::passes::limits::{
         Cause,
         Rates,
         SearchLimits,
         WindowState,
      };
      let limit = Limited {
         rates:       SearchLimits::default().public,
         cause:       Cause::Hour,
         network:     false,
         retry_after: 1710,
         own:         WindowState {
            used:        Rates {
               minute: 0,
               hour:   30,
            },
            minute_wait: 0,
            hour_wait:   1710,
         },
         shared:      None,
      };
      let pass = Rates {
         minute: 40,
         hour:   230,
      };
      let body = search_view::render_free_live_limit(limit, pass, "$7.99").into_string();
      assert!(body.contains("Hourly search limit reached"));
      assert!(body.contains("15 searches per minute"));
      assert!(body.contains("30 per hour"));
      assert!(body.contains("Try again for free in <strong>28 min 30 sec"));
      assert!(body.contains("search-pass-offer"));
      assert!(body.contains("$7.99/month"));
      assert!(body.contains("40 live searches per minute"));
      assert!(body.contains("230 per hour"));
      assert!(body.contains("href=\"/search-pass\""));
      assert!(body.contains("href=\"/search-pass/login\""));
      let response = limited(limit, Html(body));
      assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
      assert_eq!(response.headers()[header::RETRY_AFTER], "1710");
      assert_eq!(response.headers()["x-teapot-search-window"], "hour");
      assert_eq!(
         response.headers()[header::CACHE_CONTROL],
         "private, no-store"
      );
   }

   #[test]
   fn search_stays_open_unless_the_checkbox_is_turned_on() {
      let off = crate::config::TurnstileConfig::default();
      assert!(!off.guards_search());

      let keys_only = crate::config::TurnstileConfig {
         search:     false,
         site_key:   "site".into(),
         secret_key: "secret".into(),
      };
      assert!(keys_only.configured());
      assert!(!keys_only.guards_search());

      let on = crate::config::TurnstileConfig {
         search: true,
         ..keys_only
      };
      assert!(on.guards_search());
   }

   #[test]
   fn search_gate_config_resolves_explicit_mode_or_falls_back_to_turnstile() {
      use crate::config::{
         SearchGateConfig,
         SearchGateMode,
         TurnstileConfig,
      };
      let keys_on = TurnstileConfig {
         search:     true,
         site_key:   "site".into(),
         secret_key: "secret".into(),
      };
      assert_eq!(
         SearchGateConfig::default().resolve(&keys_on),
         SearchGateMode::Turnstile
      );
      assert_eq!(
         SearchGateConfig::default().resolve(&TurnstileConfig::default()),
         SearchGateMode::Off
      );
      assert_eq!(
         SearchGateConfig {
            mode: Some(SearchGateMode::PassOnly),
            ..SearchGateConfig::default()
         }
         .resolve(&TurnstileConfig::default()),
         SearchGateMode::PassOnly
      );
      assert_eq!(
         SearchGateConfig {
            mode: Some(SearchGateMode::Off),
            ..SearchGateConfig::default()
         }
         .resolve(&keys_on),
         SearchGateMode::Off
      );
   }

   #[test]
   fn a_pass_lasts_five_minutes() {
      let key = "0123456789abcdef0123456789abcdef";
      let check = Check::Standard;
      let expiry = OffsetDateTime::now_utc().unix_timestamp() + 5 * 60;
      let jar = jar_with(&format!("{expiry}.{}", sign(key, expiry, check)));
      assert!(pass_valid(key, &jar, check));
   }

   #[test]
   fn an_expired_or_rewritten_pass_is_refused() {
      let key = "0123456789abcdef0123456789abcdef";
      let check = Check::Standard;
      let old = OffsetDateTime::now_utc().unix_timestamp() - 1;
      let expired = jar_with(&format!("{old}.{}", sign(key, old, check)));
      assert!(!pass_valid(key, &expired, check));

      let expiry = OffsetDateTime::now_utc().unix_timestamp() + 5 * 60;
      let flipped = expiry + 1;
      let rewritten = jar_with(&format!("{flipped}.{}", sign(key, expiry, check)));
      assert!(!pass_valid(key, &rewritten, check));

      let distant = expiry + 120;
      let too_long = jar_with(&format!("{distant}.{}", sign(key, distant, check)));
      assert!(!pass_valid(key, &too_long, check));
   }

   #[test]
   fn browser_clearance_is_bound_to_the_caller_and_pass_tier() {
      let key = "0123456789abcdef0123456789abcdef";
      let paid = Check::Browser {
         client: "192.0.2.1",
         paid:   true,
      };
      let public = Check::Browser {
         client: "192.0.2.1",
         paid:   false,
      };
      let other = Check::Browser {
         client: "192.0.2.2",
         paid:   true,
      };
      let paid_cookie = pass_cookie(key, true, paid);
      let public_cookie = pass_cookie(key, true, public);
      assert_eq!(paid_cookie.max_age(), Some(Duration::minutes(10)));
      assert_eq!(public_cookie.max_age(), Some(Duration::minutes(5)));
      let jar = CookieJar::new().add(paid_cookie);
      assert!(pass_valid(key, &jar, paid));
      assert!(!pass_valid(key, &jar, public));
      assert!(!pass_valid(key, &jar, other));
      assert!(!pass_valid(key, &jar, Check::Standard));
   }

   #[test]
   fn rate_limited_search_pass_degrades_only_on_browser_non_admin_modes() {
      for ep in [
         Endpoint::Search,
         Endpoint::Hashtag,
         Endpoint::Profile,
         Endpoint::Quotes,
      ] {
         for mode in [
            SearchGateMode::Off,
            SearchGateMode::Turnstile,
            SearchGateMode::PassOnly,
            SearchGateMode::BrowserMaintenance,
         ] {
            assert!(should_degrade_rate_limited_pass(ep, mode, true, false));
         }
         assert!(!should_degrade_rate_limited_pass(
            ep,
            SearchGateMode::AdminOnly,
            true,
            false
         ));
         assert!(!should_degrade_rate_limited_pass(
            ep,
            SearchGateMode::Off,
            false,
            true
         ));
      }
      assert!(!should_degrade_rate_limited_pass(
         Endpoint::Api,
         SearchGateMode::PassOnly,
         true,
         false
      ));
      assert!(!should_degrade_rate_limited_pass(
         Endpoint::Rss,
         SearchGateMode::PassOnly,
         true,
         false
      ));
   }
}
