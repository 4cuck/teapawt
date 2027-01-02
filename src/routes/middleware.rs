//! Request middleware.

use std::net::SocketAddr;

use axum::{
   extract::{
      ConnectInfo,
      MatchedPath,
      Path,
      Request,
      State,
   },
   http::{
      HeaderValue,
      Method,
      StatusCode,
      header,
   },
   middleware::Next,
   response::{
      IntoResponse as _,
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
use time::Duration;

use super::search_gate::{
   BROWSER_ONLY_MESSAGE,
   denied,
   search_endpoint,
};
use crate::{
   AppState,
   api::budget,
   config::SearchGateMode,
   error::Error,
   passes::limits::Channel,
   types::Prefs,
};

fn is_control_or_static_path(path: &str) -> bool {
   if matches!(
      path,
      "/" | "/about"
         | "/contact"
         | "/support"
         | "/help"
         | "/pool-counts"
         | "/robots.txt"
         | "/sitemap.xml"
         | "/llms.txt"
         | "/auth.md"
         | "/openapi.json"
         | "/api"
         | "/api/openapi.json"
         | "/api/ws"
         | "/settings"
         | "/saveprefs"
         | "/enablehls"
         | "/logo.svg"
         | "/logo.png"
         | "/favicon.ico"
         | "/site.webmanifest"
         | "/opensearch.xml"
   ) {
      return true;
   }
   if super::middleware::is_admin_path(path) {
      return true;
   }
   for page in ["/admin", "/search-pass", "/accounts", "/donate", "/import", "/debug", "/ads"] {
      if path == page
         || path
            .strip_prefix(page)
            .is_some_and(|rest| rest.starts_with('/'))
      {
         return true;
      }
   }
   [
      "/.",
      "/css/",
      "/js/",
      "/fonts/",
      "/public/",
      "/md/",
      "/favicon",
      "/android-chrome-",
      "/apple-touch-icon",
      "/sitemap",
   ]
   .iter()
   .any(|prefix| path.starts_with(prefix))
}

fn classify_browser_op(path: &str) -> &'static str {
   if path.starts_with("/pic/") {
      return "browser_pic";
   }
   if path.starts_with("/video/") || path.starts_with("/gif/") {
      return "browser_video";
   }
   if path == "/search" || path.starts_with("/search/") || path.starts_with("/hashtag/") {
      return "browser_search";
   }
   if path == "/explore"
      || path.starts_with("/explore/")
      || path.starts_with("/trending/")
      || path == "/i/trends"
   {
      return "browser_explore";
   }
   if path == "/timeline" || path.starts_with("/timeline/") {
      return "browser_timeline";
   }
   if path.starts_with("/i/lists/") {
      return "browser_list";
   }
   if path.starts_with("/i/communities/") {
      return "browser_community";
   }
   if path.starts_with("/i/spaces/") || path.starts_with("/i/broadcasts/") {
      return "browser_space";
   }
   if path.starts_with("/api/v1/statuses/") || path.starts_with("/embed/") {
      return "browser_embed";
   }
   let mut segs = path.trim_start_matches('/').split('/');
   let _first = segs.next();
   match segs.next() {
      Some("status") => "browser_status",
      Some("lists") => "browser_list",
      Some("with_replies" | "media" | "search" | "following" | "followers" | "reposts") => {
         "browser_profile_tab"
      },
      _ => "browser_profile",
   }
}

fn tracked_api_read(
   method: &Method,
   path: &str,
   wants_markdown: bool,
) -> Option<(&'static str, &'static str)> {
   if let Some(op) = super::json_api::read_op_for_path(path) {
      return Some(("http", op));
   }
   if path == "/mcp" {
      return Some(("agent", "mcp"));
   }
   if path == "/a2a" || path.starts_with("/a2a/") {
      return Some(("agent", "a2a"));
   }
   if !matches!(*method, Method::GET | Method::HEAD) {
      return None;
   }
   if path == "/search/rss" {
      return Some(("rss", "search_rss"));
   }
   if (path == "/rss" || path.ends_with("/rss")) && path != "/hashtag/rss" {
      return Some(("rss", "feed_rss"));
   }
   if is_control_or_static_path(path) {
      return None;
   }
   if path.ends_with(".md") || wants_markdown {
      return Some(("agent", "markdown"));
   }
   Some(("browser", classify_browser_op(path)))
}

/// Refuse any route whose `{id}` cannot be a snowflake before a handler spends
/// cookies, prefs or a session on it.
pub async fn snowflake_guard(
   params: Option<Path<Vec<(String, String)>>>,
   request: Request,
   next: Next,
) -> Response {
   let bad_id = params
      .as_ref()
      .and_then(|path| path.0.iter().find(|pair| pair.0 == "id"))
      .is_some_and(|pair| {
         let id = &pair.1;
         !(1..=19).contains(&id.len()) || !id.bytes().all(|byte| byte.is_ascii_digit())
      });
   if bad_id {
      // An API client reads JSON, so its refusal is not the HTML error page.
      if super::json_api::owns(request.uri().path()) {
         return super::json_api::invalid_id();
      }
      return Error::InvalidUrl("Invalid id".into()).into_response();
   }
   next.run(request).await
}

/// The API key in a feed's own address. The route decides what is a feed, not
/// how the path ends: `/hashtag/rss` is a search page.
fn feed_url_key(request: &Request) -> Option<String> {
   request
      .extensions()
      .get::<MatchedPath>()
      .filter(|route| route.as_str().ends_with("/rss"))?;
   crate::passes::feed_url_key(request.uri().query()?)
}

/// Bind the caller to the request so the API client can bill upstream calls to
/// it and route paid search-pass requests to the dedicated pool without every
/// route having to thread it through.
pub async fn client_middleware(
   State(state): State<AppState>,
   ConnectInfo(peer): ConnectInfo<SocketAddr>,
   request: Request,
   next: Next,
) -> Response {
   let access = state.search_gate.access(None);
   let search_route = search_endpoint(request.uri().path());
   let guarded_search = access.mode == SearchGateMode::BrowserMaintenance
      && search_route.is_some_and(|route| route.channel() == Channel::Browser);
   if guarded_search {
      let verified_bot = state.trusted_proxies.contains(&peer.ip())
         && request
            .headers()
            .get("client-bot")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.trim() == "true");
      if verified_bot
         || request.method() == Method::HEAD
         || request
            .extensions()
            .get::<super::agents::WantsMarkdown>()
            .is_some()
      {
         return denied((StatusCode::FORBIDDEN, BROWSER_ONLY_MESSAGE).into_response());
      }
   }
   let is_get_or_head = matches!(*request.method(), Method::GET | Method::HEAD);
   let path = request.uri().path().to_owned();
   if is_get_or_head
      && let Some((body, content_type)) = state.ads.verification_file(&path)
   {
      return (
         StatusCode::OK,
         [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=300")),
         ],
         body,
      )
         .into_response();
   }
   let origin =
      crate::utils::host::origin_from_headers(request.headers(), state.config.url_prefix());
   let host = crate::utils::host::host_label(&origin).to_owned();
   let ad_ctx = state.ads.page_context(&path, &host);
   let needs_ad_csp = !crate::ads::is_exempt_path(&path) && state.ads.has_external_ads(&host);
   let client = budget::client_from(peer.ip(), request.headers(), &state.trusted_proxies);
   let jar = CookieJar::from_headers(request.headers());
   let url_key = feed_url_key(&request);
   let presented = crate::passes::presented_api_key(request.headers())
      .as_ref()
      .or(url_key.as_ref())
      .and_then(|key| state.passes.accept_key_identity(key));
   let wants_markdown = request
      .extensions()
      .get::<super::agents::WantsMarkdown>()
      .is_some();
   let tracked_read = tracked_api_read(request.method(), &path, wants_markdown);
   let mut response = crate::utils::host::scope(origin, async move {
      crate::ads::scope_page_context(ad_ctx, async move {
         budget::CLIENT
            .scope(client, async move {
               let run = async move {
                  let has_pass = state.passes.admits(&jar);
                  let response = budget::SEARCH_PASS.scope(has_pass, next.run(request)).await;
                  if let Some((transport, op)) = tracked_read
                     && response.status() != StatusCode::UNAUTHORIZED
                     && let Some(identity) = state.passes.identify_request(Some(&jar))
                  {
                     use axum::body::HttpBody as _;
                     let bytes = response
                        .body()
                        .size_hint()
                        .exact()
                        .or_else(|| {
                           response
                              .headers()
                              .get(header::CONTENT_LENGTH)
                              .and_then(|val| val.to_str().ok())
                              .and_then(|val| val.parse::<u64>().ok())
                        })
                        .unwrap_or(0);
                     let client_key = budget::current_client();
                     state.pass_reads.record(crate::pass_reads::ReadSample {
                        account_id:     identity.account_id,
                        key_label:      &identity.key_label,
                        transport,
                        op,
                        outcome:        crate::pass_reads::ReadOutcome::from_status(
                           response.status().as_u16(),
                        ),
                        response_bytes: bytes,
                        client_key:     client_key.as_ref().map(budget::ClientKey::as_str),
                     });
                  }
                  response
               };
               if let Some((account_id, label)) = presented {
                  crate::passes::scope_presented_with_label(account_id, label, run).await
               } else {
                  run.await
               }
            })
            .await
      })
      .await
   })
   .await;
   if needs_ad_csp
      && response.status().is_success()
      && response
         .headers()
         .get(header::CONTENT_TYPE)
         .and_then(|value| value.to_str().ok())
         .is_some_and(|kind| kind.starts_with("text/html"))
      && let Ok(policy) = HeaderValue::from_str(&super::helpers::ad_content_security_policy())
   {
      response
         .headers_mut()
         .insert(header::CONTENT_SECURITY_POLICY, policy);
   }
   if guarded_search
      || url_key.is_some()
      || (access.maintenance_cache_only && search_route.is_some())
   {
      // The same URL can yield a challenge, a free limited page or a pass
      // holder's normal results. Only the internal page store can share data.
      // An address with a key in it has one reader, and has to stop working
      // when the key does.
      super::import::no_store(response.headers_mut());
   } else if !response
      .headers()
      .contains_key("cloudflare-cdn-cache-control")
   {
      let private_or_cookie = response.headers().contains_key(header::SET_COOKIE)
         || response
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|cc| {
               let lower = cc.to_ascii_lowercase();
               lower.contains("no-store")
                  || lower.contains("private")
                  || lower.contains("no-cache")
            });
      if private_or_cookie {
         // Mirror private/no-store into Cloudflare-CDN-Cache-Control so an
         // intermediate proxy rewriting Cache-Control cannot make it cacheable.
         response.headers_mut().insert(
            "cloudflare-cdn-cache-control",
            HeaderValue::from_static("no-store"),
         );
      } else if is_get_or_head && !response.headers().contains_key(header::CACHE_CONTROL) {
         // Default Cloudflare edge TTL (120s) for cacheable 200 responses that
         // did not already specify an age-aware TTL or explicit Cache-Control.
         super::helpers::set_edge_ttl(&mut response, super::helpers::DEFAULT_EDGE_TTL);
      }
   }
   response
}

/// Browsers without `Sec-Fetch-Site` predate 2023, and non-browser clients
/// cannot be lured into a request, so a missing header passes.
fn is_cross_site(request: &Request) -> bool {
   request
      .headers()
      .get("sec-fetch-site")
      .is_some_and(|value| !matches!(value.as_bytes(), b"same-origin" | b"none"))
}

/// Refuse preference writes submitted from another site's form.
pub async fn same_origin_guard(request: Request, next: Next) -> Response {
   if is_cross_site(&request) {
      return Error::InvalidUrl("Settings can only be changed from this site".into())
         .into_response();
   }
   next.run(request).await
}

pub(super) fn is_admin_path(path: &str) -> bool {
   path == "/admin"
      || path.starts_with("/admin/")
      || path == super::import::LEGACY_ADMIN_PATH
      || path.starts_with("/import/admin/")
}

/// Middleware that applies `?prefs=` URL parameter overrides.
///
/// A link from another site could otherwise switch off the media proxy or
/// point redirects elsewhere, so cross-site navigations get no overrides.
/// Admin endpoints must receive their own query parameters without redirects or
/// cookie changes.
pub async fn prefs_middleware(mut request: Request, next: Next) -> Response {
   if is_admin_path(request.uri().path()) || is_cross_site(&request) {
      return next.run(request).await;
   }

   let uri = request.uri().clone();
   let query_string = uri.query().unwrap_or("");

   // Check if ?prefs= parameter exists
   let prefs_param = form_urlencoded::parse(query_string.as_bytes())
      .find(|&(ref key, _)| key == "prefs")
      .map(|(_, val)| val.to_string());

   if let Some(prefs_value) = prefs_param {
      // A feed reader keeps the URL and often drops Set-Cookie, so `?prefs=`
      // on an RSS path has to change this response instead of redirecting.
      if uri.path().ends_with("/rss") {
         inject_cookie_overrides(&mut request, pref_pairs(&prefs_value));
         return next.run(request).await;
      }

      // Parse prefs in "key=val,key2=val2" form
      let mut jar = CookieJar::new();
      let pref_names = Prefs::URL_PREF_NAMES;

      for pair in prefs_value.split(',') {
         let (key, value) = match pair.split_once('=') {
            Some((pkey, pval)) => (pkey, pval),
            None if !pair.is_empty() => (pair, ""),
            _ => continue,
         };

         if pref_names.contains(&key) {
            let cookie = Cookie::build((key.to_owned(), value.to_owned()))
               .path("/")
               .max_age(Duration::days(365))
               .http_only(true)
               .same_site(SameSite::Lax)
               .build();
            jar = jar.add(cookie);
         }
      }

      // Rebuild URL without prefs param
      let path = uri.path();
      let clean_params = form_urlencoded::parse(query_string.as_bytes())
         .filter(|&(ref key, _)| key != "prefs")
         .map(|(key, val)| {
            if val.is_empty() {
               key.to_string()
            } else {
               format!("{key}={val}")
            }
         })
         .collect::<Vec<_>>();
      let redirect_url = if clean_params.is_empty() {
         path.to_owned()
      } else {
         format!("{}?{}", path, clean_params.join("&"))
      };

      return (jar, Redirect::to(&redirect_url)).into_response();
   }

   // Individual preference parameters are transient. Inject them into this
   // request's Cookie header so every existing CookieJar extractor sees the
   // override, without emitting Set-Cookie or changing the URL.
   let overrides = form_urlencoded::parse(query_string.as_bytes())
      .filter(|&(ref key, ref value)| {
         Prefs::URL_PREF_NAMES.contains(&key.as_ref()) && valid_cookie_value(value)
      })
      .map(|(key, value)| (key.into_owned(), value.into_owned()))
      .collect::<Vec<_>>();
   inject_cookie_overrides(&mut request, overrides);

   next.run(request).await
}

fn pref_pairs(prefs_value: &str) -> Vec<(String, String)> {
   let mut pairs = Vec::new();
   for pair in prefs_value.split(',') {
      let (key, value) = match pair.split_once('=') {
         Some((pkey, pval)) => (pkey, pval),
         None if !pair.is_empty() => (pair, ""),
         _ => continue,
      };
      if Prefs::URL_PREF_NAMES.contains(&key) && valid_cookie_value(value) {
         pairs.push((key.to_owned(), value.to_owned()));
      }
   }
   pairs
}

fn inject_cookie_overrides(request: &mut Request, overrides: Vec<(String, String)>) {
   if overrides.is_empty() {
      return;
   }
   let mut cookies = request
      .headers()
      .get(header::COOKIE)
      .and_then(|value| value.to_str().ok())
      .unwrap_or_default()
      .split(';')
      .map(str::trim)
      .filter(|cookie| {
         cookie
            .split_once('=')
            .is_none_or(|(name, _)| !overrides.iter().any(|&(ref key, _)| key == name))
      })
      .filter(|cookie| !cookie.is_empty())
      .map(str::to_owned)
      .collect::<Vec<_>>();
   cookies.extend(
      overrides
         .into_iter()
         .map(|(key, value)| format!("{key}={value}")),
   );
   if let Ok(value) = HeaderValue::from_str(&cookies.join("; ")) {
      request.headers_mut().insert(header::COOKIE, value);
   }
}

fn valid_cookie_value(value: &str) -> bool {
   value.len() <= 512
      && value
         .bytes()
         .all(|byte| matches!(byte, 0x21 | 0x23..=0x2B | 0x2D..=0x3A | 0x3C..=0x5B | 0x5D..=0x7E))
}

#[cfg(test)]
mod tests {
   use axum::{
      Router,
      body::Body,
      http::{
         Request,
         StatusCode,
         header,
      },
      middleware,
      response::IntoResponse,
      routing::get,
   };
   use axum_extra::extract::CookieJar;
   use http_body_util::BodyExt as _;
   use tower::ServiceExt as _;

   use super::{
      feed_url_key,
      prefs_middleware,
      snowflake_guard,
   };

   #[tokio::test]
   async fn only_feeds_take_a_key_from_their_address() {
      let mut app = Router::new();
      for route in [
         "/{username}",
         "/{username}/rss",
         "/{username}/search/rss",
         "/{username}/status/{id}/rss",
         "/search",
         "/search/rss",
         "/i/lists/{id}/rss",
         "/hashtag/{tag}",
         "/explore/{tab}",
         "/api/users/{username}",
      ] {
         app = app.route(route, get(|| async { "" }));
      }
      let app = app.layer(middleware::from_fn(
         |request: axum::extract::Request, _: middleware::Next| {
            async move { feed_url_key(&request).unwrap_or_default() }
         },
      ));
      let key = format!("tpk_{}", "ab".repeat(32));
      for (path, feed) in [
         ("/jack/rss", true),
         ("/jack/search/rss", true),
         ("/jack/status/20/rss", true),
         ("/search/rss", true),
         ("/i/lists/7/rss", true),
         ("/jack", false),
         ("/rss", false),
         ("/search", false),
         ("/hashtag/rss", false),
         ("/explore/rss", false),
         ("/api/users/rss", false),
      ] {
         let response = app
            .clone()
            .oneshot(
               Request::builder()
                  .uri(format!("{path}?q=x&key={key}"))
                  .body(Body::empty())
                  .unwrap(),
            )
            .await
            .unwrap();
         let found = response.into_body().collect().await.unwrap().to_bytes();
         assert_eq!(found, if feed { key.as_str() } else { "" }, "{path}");
      }
   }

   async fn preference_value(jar: CookieJar) -> impl IntoResponse {
      jar.get("mp4Playback")
         .map_or_else(String::new, |cookie| cookie.value().to_owned())
         .into_response()
   }

   #[tokio::test]
   async fn individual_preference_query_overrides_only_current_request() {
      let app = Router::new()
         .route("/", get(preference_value))
         .layer(middleware::from_fn(prefs_middleware));
      let response = app
         .oneshot(
            Request::builder()
               .uri("/?mp4Playback=on")
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();

      assert_eq!(response.status(), StatusCode::OK);
      assert!(response.headers().get(header::SET_COOKIE).is_none());
      let body = response.into_body().collect().await.unwrap().to_bytes();
      assert_eq!(body, "on");
   }

   #[tokio::test]
   async fn admin_paths_do_not_apply_url_preferences() {
      let mut app = Router::new();
      let paths = [
         "/admin/import",
         "/import/admin",
         "/admin/stats",
         "/admin/stats/data",
      ];
      for path in paths {
         app = app.route(path, get(preference_value));
      }
      let app = app.layer(middleware::from_fn(prefs_middleware));
      for path in paths {
         for query in ["prefs=mp4Playback%3Don", "mp4Playback=on"] {
            let response = app
               .clone()
               .oneshot(
                  Request::builder()
                     .uri(format!("{path}?{query}"))
                     .body(Body::empty())
                     .unwrap(),
               )
               .await
               .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}?{query}");
            assert!(!response.headers().contains_key(header::SET_COOKIE));
            assert!(
               response
                  .into_body()
                  .collect()
                  .await
                  .unwrap()
                  .to_bytes()
                  .is_empty()
            );
         }
      }
   }

   #[tokio::test]
   async fn snowflake_guard_rejects_a_non_numeric_id() {
      let app = Router::new()
         .route("/i/status/{id}", get(|| async { "ok" }))
         .layer(middleware::from_fn(snowflake_guard));
      let response = app
         .oneshot(
            Request::builder()
               .uri("/i/status/nope")
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();

      assert_eq!(response.status(), StatusCode::BAD_REQUEST);
   }

   #[tokio::test]
   async fn snowflake_guard_allows_a_numeric_id() {
      let app = Router::new()
         .route("/i/status/{id}", get(|| async { "ok" }))
         .layer(middleware::from_fn(snowflake_guard));
      let response = app
         .oneshot(
            Request::builder()
               .uri("/i/status/20")
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();

      assert_eq!(response.status(), StatusCode::OK);
   }

   #[test]
   fn tracked_api_read_classifies_api_browser_rss_agent_and_skips_static() {
      use super::{
         Method,
         tracked_api_read,
      };
      assert_eq!(
         tracked_api_read(&Method::GET, "/api/search", false),
         Some(("http", "search"))
      );
      assert_eq!(
         tracked_api_read(&Method::POST, "/mcp", false),
         Some(("agent", "mcp"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/jack/rss", false),
         Some(("rss", "feed_rss"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/hashtag/rss", false),
         Some(("browser", "browser_search"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/jack", false),
         Some(("browser", "browser_profile"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/jack/status/20", false),
         Some(("browser", "browser_status"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/jack/with_replies", false),
         Some(("browser", "browser_profile_tab"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/search", false),
         Some(("browser", "browser_search"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/pic/enc/abc", false),
         Some(("browser", "browser_pic"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/video/enc/abc", false),
         Some(("browser", "browser_video"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/jack", true),
         Some(("agent", "markdown"))
      );
      assert_eq!(
         tracked_api_read(&Method::GET, "/administer", false),
         Some(("browser", "browser_profile"))
      );
      // Skipped static/control/admin/account paths
      for skip in [
         "/",
         "/css/style.css",
         "/js/admin-stats.js",
         "/favicon.ico",
         "/admin/stats/api-reads",
         "/search-pass",
         "/search-pass/login",
         "/donate",
         "/about",
         "/contact",
         "/api",
         "/api/ws",
         "/.ddos-check",
      ] {
         assert_eq!(tracked_api_read(&Method::GET, skip, false), None, "{skip}");
      }
      assert_eq!(tracked_api_read(&Method::POST, "/jack", false), None);
   }
}
