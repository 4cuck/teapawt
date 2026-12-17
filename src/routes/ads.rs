//! Uncached ad loader (`/.ads/loader.js`), on-demand Anti-AdBlock Pop script
//! (`/.ads/aab.js`), and status check (`/.ads/status`).
//!
//! Normal HTML pages stay cached at Cloudflare for 60s so X account quota is
//! preserved. Instead of embedding ads in cached HTML, eligible pages load
//! `/.ads/loader.js`, which bypasses Cloudflare and nginx caches and checks
//! the visitor's Search Pass status in memory on every load.

use std::net::SocketAddr;

use axum::{
   Json,
   Router,
   extract::{
      ConnectInfo,
      State,
   },
   http::{
      HeaderMap,
      HeaderValue,
      StatusCode,
      Uri,
      header,
   },
   response::{
      IntoResponse as _,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;

use super::import::no_store;
use crate::{
   AppState,
   ads,
   donations,
   utils::host::{
      current_origin,
      host_label,
   },
};

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/.ads/loader.js", get(loader_js))
      .route("/.ads/aab.js", get(anti_adblock_js))
      .route("/.ads/status", get(status_json))
}

fn referer_is_exempt(headers: &HeaderMap) -> bool {
   let Some(raw) = headers
      .get(header::REFERER)
      .and_then(|value| value.to_str().ok())
   else {
      return false;
   };
   let Ok(uri) = raw.parse::<Uri>() else {
      return false;
   };
   ads::is_exempt_path(uri.path())
}

fn is_verified_bot(state: &AppState, peer: SocketAddr, headers: &HeaderMap) -> bool {
   state.trusted_proxies.contains(&peer.ip())
      && headers
         .get("client-bot")
         .and_then(|value| value.to_str().ok())
         .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

fn exemption_reason(
   state: &AppState,
   peer: SocketAddr,
   jar: &CookieJar,
   headers: &HeaderMap,
) -> Option<&'static str> {
   if state.passes.admits(jar) {
      return Some("search pass");
   }
   if state.passes.is_admin_request(jar) {
      return Some("admin");
   }
   if is_verified_bot(state, peer, headers) {
      return Some("bot");
   }
   if referer_is_exempt(headers) {
      return Some("exempt page");
   }
   if !state.ads.settings().enabled {
      return Some("disabled");
   }
   None
}

fn uncached_js(body: String) -> Response {
   let mut response = (
      StatusCode::OK,
      [(
         header::CONTENT_TYPE,
         HeaderValue::from_static("application/javascript; charset=utf-8"),
      )],
      body,
   )
      .into_response();
   let headers = response.headers_mut();
   no_store(headers);
   headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
   headers.insert(
      "x-robots-tag",
      HeaderValue::from_static("noindex, nofollow"),
   );
   response
}

async fn loader_js(
   State(state): State<AppState>,
   ConnectInfo(peer): ConnectInfo<SocketAddr>,
   jar: CookieJar,
   headers: HeaderMap,
) -> Response {
   if let Some(reason) = exemption_reason(&state, peer, &jar, &headers) {
      return uncached_js(format!("/* ad-free: {reason} */\n"));
   }
   let origin = current_origin(state.config.url_prefix());
   let host = host_label(&origin);
   let price = donations::format_usd(state.passes.price_cents());
   uncached_js(state.ads.render_loader_js(host, &price))
}

async fn anti_adblock_js(
   State(state): State<AppState>,
   ConnectInfo(peer): ConnectInfo<SocketAddr>,
   jar: CookieJar,
   headers: HeaderMap,
) -> Response {
   if let Some(reason) = exemption_reason(&state, peer, &jar, &headers) {
      return uncached_js(format!("/* ad-free: {reason} */\n"));
   }
   let origin = current_origin(state.config.url_prefix());
   let host = host_label(&origin);
   uncached_js(state.ads.render_anti_adblock_js(host))
}

async fn status_json(
   State(state): State<AppState>,
   ConnectInfo(peer): ConnectInfo<SocketAddr>,
   jar: CookieJar,
   headers: HeaderMap,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   let host = host_label(&origin);
   let resolved = state.ads.resolve_for_host(host);
   let reason = exemption_reason(&state, peer, &jar, &headers);
   let mut response = Json(serde_json::json!({
      "domain": resolved.domain,
      "enabled": resolved.enabled,
      "exempt": reason.is_some(),
      "reason": reason,
      "activeFormats": resolved.active_format_names(),
      "tags": {
         "inPagePush": resolved.in_page_push_tag_id,
         "interstitial": resolved.interstitial_tag_id,
         "lightbox": resolved.lightbox_tag_id,
         "pop": resolved.pop_tag_id,
      },
      "cooldowns": {
         "inPagePushMins": resolved.in_page_push_cooldown_mins,
         "interstitialMins": resolved.interstitial_cooldown_mins,
         "lightboxMins": resolved.lightbox_cooldown_mins,
         "popMins": resolved.pop_cooldown_mins,
      },
      "hasExternalAds": resolved.has_external_ads(),
      "hasAnyPlacement": resolved.has_any_placement(),
   }))
   .into_response();
   let resp_headers = response.headers_mut();
   no_store(resp_headers);
   resp_headers.insert(header::VARY, HeaderValue::from_static("Cookie"));
   resp_headers.insert(
      "x-robots-tag",
      HeaderValue::from_static("noindex, nofollow"),
   );
   response
}

#[cfg(test)]
mod tests {
   use axum::http::{
      HeaderMap,
      HeaderValue,
      header,
   };

   use super::referer_is_exempt;

   #[test]
   fn referer_from_search_pass_or_admin_is_treated_as_exempt() {
      for url in [
         "https://xitter.cf/search-pass",
         "https://nitter.cf/search-pass/login",
         "https://teapawt.org/donate",
         "https://teapaw.org/admin/stats/ads",
      ] {
         let mut headers = HeaderMap::new();
         headers.insert(header::REFERER, HeaderValue::from_str(url).unwrap());
         assert!(referer_is_exempt(&headers), "{url}");
      }
      for url in [
         "https://xitter.cf/",
         "https://nitter.gq/elonmusk",
         "https://teapawt.net/jack/status/20",
      ] {
         let mut headers = HeaderMap::new();
         headers.insert(header::REFERER, HeaderValue::from_str(url).unwrap());
         assert!(!referer_is_exempt(&headers), "{url}");
      }
   }
}
