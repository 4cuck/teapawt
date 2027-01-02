//! `PayGate.to` Crypto Payment Processor API and Card Payment Gateway API.
//!
//! Both flows are unauthenticated (no API key), use the operator's dedicated
//! `PayGate` API endpoint and own checkout domain, and notify this server via
//! signed `GET` callbacks (`X-PayGate-Signature`, RSA-2048 SHA-256 PKCS#1 v1.5).

use std::{
   collections::HashMap,
   convert::Infallible,
   future::Future,
   pin::Pin,
   sync::{
      Arc,
      LazyLock,
      RwLock,
   },
   task::{
      Context,
      Poll,
   },
   time::{
      Duration,
      Instant,
   },
};

use axum::{
   extract::Request,
   http::{
      HeaderMap,
      HeaderName,
      HeaderValue,
      StatusCode,
      header,
   },
   response::{
      IntoResponse as _,
      Response,
   },
};
use data_encoding::BASE64;
use http_body_util::{
   BodyExt as _,
   Limited,
};
use percent_encoding::{
   AsciiSet,
   NON_ALPHANUMERIC,
   utf8_percent_encode,
};
use reqwest::redirect::Policy as RedirectPolicy;
use ring::signature::{
   RSA_PKCS1_2048_8192_SHA256,
   UnparsedPublicKey,
};
use serde_json::{
   Map,
   Value,
};
use tower::Service;

use crate::{
   account_shop,
   config::{
      Config,
      PayGateDonationConfig,
   },
   donations::{
      self,
      HTTP,
      PayError,
      dollars_string,
   },
   passes,
   paygate_ledger::PayGateLedger,
   utils::host::{
      APEX_HOSTS,
      host_label,
   },
};

/// Minimum USD cents for `PayGate` Card Gateway providers (lowest active minimum
/// in `control/provider-status/` is $2 USD).
pub const MIN_CARD_CENTS: i64 = 200;

/// Official `PayGate.to` callback signing public key (`X-PayGate-Key-Id: v1`),
/// published at `https://paygate.to/docs/paygate_callback_public.pem`.
pub const PAYGATE_PUBLIC_KEY_V1_PEM: &str = "\
-----BEGIN PUBLIC KEY-----
MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAsSTZxO5ze2B2QdkfYUuI
1KgBKcwuKfYq35ktaJFH0m3EfUQhn+6qgTsYHedF/49uFm6UP20tm3/mhwVfcTIa
vdfZhBtcQhyRAa4RDvHlrobZ0y/no99uPqOMLwOCgSRE6LPOpz2hOBM0/p1MX9UV
NiR7XuWDP+JPWEaI0agBK0hEzaEC1foyHv+QgjrM4Mt/1oXl0PDFbP5hVIg6rc7j
q8c4+cyC/iEPWraWnFipBDHA01svSkUoAB8WxlFDwaJ2dh5k1hRlYH2fbZOaGqIh
g1Vxb9qrSEEAZh/PxAtK7NkksvxyPa5eRQpCAyO7LJ2xKOuZ8iFJnI4+iJ76IHRR
TwIDAQAB
-----END PUBLIC KEY-----";

const PAYGATE_PUBLIC_KEY_URL: &str = "https://paygate.to/docs/paygate_callback_public.pem";
const KEY_REFRESH_COOLDOWN: Duration = Duration::from_secs(300);
const MAX_CACHED_KEYS: usize = 16;
const PRICE_CACHE_TTL: Duration = Duration::from_secs(60);
const MAX_PROXY_BODY_BYTES: usize = 4 * 1024 * 1024;

static PROXY_HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
   reqwest::Client::builder()
      .timeout(Duration::from_secs(30))
      .redirect(RedirectPolicy::none())
      .build()
      .expect("paygate checkout proxy client")
});

/// RFC 3986 unreserved characters stay unencoded; everything else (including
/// `:`, `/`, `?`, `=`, `&`, `+`, `@`, spaces) is percent-encoded.
const QUERY_ENCODE_SET: &AsciiSet = &NON_ALPHANUMERIC
   .remove(b'-')
   .remove(b'.')
   .remove(b'_')
   .remove(b'~');

/// RSA encryption OID `1.2.840.113549.1.1.1` encoded as DER TLV.
const RSA_ENCRYPTION_OID: &[u8] = &[
   0x06, 0x09, 0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x01,
];

#[derive(Debug, Clone)]
pub struct PayGateCheckout {
   pub url:             String,
   pub ipn_token:       String,
   pub checkout_domain: String,
   pub address_in:      String,
}

#[derive(Debug, Clone)]
pub struct PayGateCallback {
   pub id:                   String,
   pub mode:                 String,
   pub coin:                 String,
   pub value_coin:           f64,
   pub value_coin_raw:       String,
   pub value_forwarded_coin: String,
   pub txid_in:              String,
   pub txid_out:             String,
   pub address_in:           String,
   pub pending:              bool,
}

#[derive(Debug, Clone)]
pub struct PaymentStatus {
   pub status:     String,
   pub value_coin: String,
   pub txid_in:    String,
   pub txid_out:   String,
   pub coin:       String,
}

impl PayGateCallback {
   /// Idempotency key for this payment (`txid_in`, falling back to `txid_out`).
   pub fn reference(&self) -> &str {
      if self.txid_in.is_empty() {
         &self.txid_out
      } else {
         &self.txid_in
      }
   }
}

struct KeyCache {
   keys:       HashMap<String, Vec<u8>>,
   last_fetch: Option<Instant>,
}

static KEY_CACHE: LazyLock<RwLock<KeyCache>> = LazyLock::new(|| {
   let mut keys = HashMap::new();
   if let Some(der) = pem_to_rsa_pkcs1_der(PAYGATE_PUBLIC_KEY_V1_PEM) {
      keys.insert("v1".to_owned(), der);
   }
   RwLock::new(KeyCache {
      keys,
      last_fetch: None,
   })
});

static PRICE_CACHE: LazyLock<RwLock<HashMap<String, (f64, Instant)>>> =
   LazyLock::new(|| RwLock::new(HashMap::new()));

/// Pick the `PayGate` checkout domain for a visitor's current origin.
///
/// When `checkoutDomain` is one of this instance's built-in `checkout.<apex>`
/// hosts, each mirror sends visitors to its own matching `checkout.<apex>`
/// subdomain (for example `https://nitter.cf` -> `checkout.nitter.cf`).
/// External checkout domains (such as a `*.workers.dev` worker) are returned
/// unchanged.
pub fn checkout_domain_for_origin(
   config: &PayGateDonationConfig,
   request_origin: &str,
) -> Option<String> {
   let configured = config.normalized_checkout_domain()?;
   if is_local_checkout_host(&configured) {
      let host = host_label(request_origin).to_ascii_lowercase();
      let apex = host.strip_prefix("www.").unwrap_or(&host);
      if APEX_HOSTS.contains(&apex) {
         return Some(format!("checkout.{apex}"));
      }
   }
   Some(configured)
}

/// If a request's `Host` or `X-Forwarded-Host` targets one of the built-in
/// `checkout.<domain>` reverse-proxy subdomains, return that hostname.
pub fn checkout_proxy_host(
   headers: &HeaderMap,
   config: &PayGateDonationConfig,
) -> Option<String> {
   let configured = config.normalized_checkout_domain();
   for name in [header::HOST, HeaderName::from_static("x-forwarded-host")] {
      let Some(raw) = headers.get(&name).and_then(|value| value.to_str().ok()) else {
         continue;
      };
      let candidate = raw
         .split(',')
         .next()
         .unwrap_or("")
         .split(':')
         .next()
         .unwrap_or("")
         .trim()
         .to_ascii_lowercase();
      if candidate.is_empty() {
         continue;
      }
      if is_local_checkout_host(&candidate) {
         return Some(candidate);
      }
      if configured.as_deref() == Some(candidate.as_str()) && candidate.starts_with("checkout.") {
         return Some(candidate);
      }
   }
   None
}

fn is_local_checkout_host(host: &str) -> bool {
   host
      .strip_prefix("checkout.")
      .is_some_and(|apex| APEX_HOSTS.contains(&apex))
}

/// Outermost Tower service that intercepts `checkout.<domain>` traffic before
/// teapot's CSP, anti-DDoS, and path-normalization layers and reverse-proxies
/// it verbatim to the configured `PayGate` dedicated API endpoint.
#[derive(Clone)]
pub struct CheckoutProxyService<S> {
   config: Arc<Config>,
   ledger: PayGateLedger,
   inner:  S,
}

impl<S> CheckoutProxyService<S> {
   pub const fn new(config: Arc<Config>, ledger: PayGateLedger, inner: S) -> Self {
      Self {
         config,
         ledger,
         inner,
      }
   }
}

impl<S> Service<Request> for CheckoutProxyService<S>
where
   S: Service<Request, Response = Response, Error = Infallible> + Clone + Send + 'static,
   S::Future: Send + 'static,
{
   type Response = Response;
   type Error = Infallible;
   type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

   fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
      self.inner.poll_ready(cx)
   }

   fn call(&mut self, req: Request) -> Self::Future {
      if let Some(host) = checkout_proxy_host(req.headers(), &self.config.donations.paygate) {
         let config = Arc::clone(&self.config);
         let ledger = self.ledger.clone();
         return Box::pin(async move {
            Ok(proxy_checkout_request(&config.donations.paygate, &ledger, &host, req).await)
         });
      }
      let fut = self.inner.call(req);
      Box::pin(fut)
   }
}

/// Reverse-proxy a request arriving on `checkout.<domain>` to the operator's
/// dedicated `PayGate` API endpoint over HTTPS, keeping method, path, raw query
/// string, body, and redirects intact without exposing the dedicated endpoint.
///
/// Also answers `/__teapot_status?id=...` locally so the hosted checkout page
/// can automatically redirect the buyer back to `/search-pass/return` or
/// `/donate/thanks` as soon as the verified callback settles the order.
pub async fn proxy_checkout_request(
   config: &PayGateDonationConfig,
   ledger: &PayGateLedger,
   checkout_host: &str,
   request: Request,
) -> Response {
   if request.uri().path() == "/__teapot_status" {
      return local_status_response(ledger, request.uri().query()).await;
   }

   let Some(api_endpoint) = config.normalized_api_endpoint_for_checkout(checkout_host) else {
      return no_store_text(
         StatusCode::SERVICE_UNAVAILABLE,
         "PayGate checkout endpoint is not configured yet.",
      );
   };

   let (parts, body) = request.into_parts();
   let path = parts.uri.path().to_owned();
   let site_apex = checkout_host
      .strip_prefix("checkout.")
      .filter(|apex| APEX_HOSTS.contains(apex))
      .unwrap_or("xitter.cf");

   // Bare root on checkout.<domain>: send visitors straight back to the site.
   if path == "/" && matches!(parts.method, axum::http::Method::GET | axum::http::Method::HEAD) {
      return no_store_redirect(&format!("https://{site_apex}/search-pass"));
   }

   let (upstream_query, return_path) = strip_return_path(parts.uri.query());
   let return_url = return_path
      .as_deref()
      .and_then(|rel| build_return_url(checkout_host, rel));
   let invoice_id = return_path
      .as_deref()
      .and_then(extract_invoice_id_from_return_path);
   let is_hosted_page = matches!(path.as_str(), "/crypto/hosted.php" | "/pay.php");

   // Already paid or broadcast (mempool sent): redirect immediately so a user
   // hitting Back or reopening a link can never pay the same invoice twice.
   if is_hosted_page
      && parts.method == axum::http::Method::GET
      && let Some(ref id) = invoice_id
      && let Some(ref dest) = return_url
      && matches!(ledger.status_of(id).await.as_deref(), Some("paid" | "sent"))
   {
      return no_store_redirect(dest);
   }

   // Append `pending=1` on `/crypto/{ticker}/wallet.php` so PayGate notifies us
   // as soon as a crypto tx hits the mempool for instant redirect back to the site.
   let effective_query = append_pending_flag_to_wallet_query(&path, upstream_query);
   let upstream_url = match effective_query {
      Some(qs) if !qs.is_empty() => format!("https://{api_endpoint}{path}?{qs}"),
      _ => format!("https://{api_endpoint}{path}"),
   };

   let Ok(method) = reqwest::Method::from_bytes(parts.method.as_str().as_bytes()) else {
      return no_store_text(StatusCode::METHOD_NOT_ALLOWED, "Unsupported method");
   };

   let body_bytes = match Limited::new(body, MAX_PROXY_BODY_BYTES).collect().await {
      Ok(collected) => collected.to_bytes(),
      Err(_) => return no_store_text(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large"),
   };

   let mut builder = PROXY_HTTP.request(method, upstream_url);
   for name in [
      header::ACCEPT,
      header::ACCEPT_ENCODING,
      header::ACCEPT_LANGUAGE,
      header::CONTENT_TYPE,
      header::COOKIE,
      header::IF_MODIFIED_SINCE,
      header::IF_NONE_MATCH,
      header::ORIGIN,
      header::RANGE,
      header::REFERER,
      header::USER_AGENT,
      HeaderName::from_static("x-requested-with"),
   ] {
      // Request uncompressed HTML on hosted checkout pages so we can inject
      // the dark theme stylesheet and the auto-redirect watcher cleanly.
      if is_hosted_page && name == header::ACCEPT_ENCODING {
         continue;
      }
      for value in parts.headers.get_all(&name) {
         builder = builder.header(name.as_str(), value.as_bytes());
      }
   }

   if let Some(country) = parts
      .headers
      .get("cf-ipcountry")
      .and_then(|value| value.to_str().ok())
      .map(str::trim)
      .filter(|code| {
         code.len() == 2
            && code.bytes().all(|byte| byte.is_ascii_alphabetic())
            && !code.eq_ignore_ascii_case("XX")
            && !code.eq_ignore_ascii_case("T1")
      })
   {
      builder = builder.header("PGTO-IPCountry", country.to_ascii_uppercase());
   }

   if let Some(client_ip) = parts
      .headers
      .get("cf-connecting-ip")
      .or_else(|| parts.headers.get("x-forwarded-for"))
      .and_then(|value| value.to_str().ok())
      .and_then(|raw| raw.split(',').next())
      .map(str::trim)
      .filter(|ip| !ip.is_empty())
   {
      builder = builder.header("X-Forwarded-For", client_ip);
   }

   if !body_bytes.is_empty() {
      builder = builder.body(body_bytes);
   }

   let upstream = match builder.send().await {
      Ok(resp) => resp,
      Err(err) => {
         tracing::warn!(host = checkout_host, "paygate checkout proxy failed: {err}");
         return no_store_text(StatusCode::BAD_GATEWAY, "Payment gateway unavailable");
      },
   };

   let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
   let is_html = upstream
      .headers()
      .get(reqwest::header::CONTENT_TYPE)
      .and_then(|value| value.to_str().ok())
      .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/html"));
   let is_encoded = upstream
      .headers()
      .contains_key(reqwest::header::CONTENT_ENCODING);

   let mut out_headers = HeaderMap::new();
   let endpoint_origin = format!("https://{api_endpoint}");
   let checkout_origin = format!("https://{checkout_host}");
   for (name, value) in upstream.headers() {
      if is_hop_by_hop_header(name.as_str()) {
         continue;
      }
      let Ok(axum_name) = HeaderName::from_bytes(name.as_str().as_bytes()) else {
         continue;
      };
      if axum_name == header::LOCATION
         && let Ok(loc) = value.to_str()
         && let Some(rest) = loc.strip_prefix(&endpoint_origin)
      {
         let rewritten = format!("{checkout_origin}{rest}");
         if let Ok(header_val) = HeaderValue::from_str(&rewritten) {
            out_headers.append(axum_name, header_val);
            continue;
         }
      }
      if let Ok(axum_val) = HeaderValue::from_bytes(value.as_bytes()) {
         out_headers.append(axum_name, axum_val);
      }
   }

   if is_dynamic_checkout_path(&path) || !status.is_success() {
      out_headers.insert(
         header::CACHE_CONTROL,
         HeaderValue::from_static("private, no-store"),
      );
      out_headers.insert(
         HeaderName::from_static("cloudflare-cdn-cache-control"),
         HeaderValue::from_static("no-store"),
      );
   }

   let Ok(resp_bytes) = upstream.bytes().await else {
      return no_store_text(StatusCode::BAD_GATEWAY, "Payment gateway stream failed");
   };

   if is_hosted_page
      && status == StatusCode::OK
      && is_html
      && !is_encoded
      && let Ok(html_text) = std::str::from_utf8(&resp_bytes)
   {
      let fallback_return = format!("https://{site_apex}/search-pass");
      let target_url = return_url.as_deref().unwrap_or(&fallback_return);
      let themed = inject_dark_theme(html_text, &path);
      let transformed = inject_return_script(&themed, site_apex, target_url, invoice_id.as_deref());
      return (status, out_headers, transformed).into_response();
   }

   (status, out_headers, resp_bytes).into_response()
}

fn no_store_redirect(location: &str) -> Response {
   let mut headers = HeaderMap::new();
   if let Ok(val) = HeaderValue::from_str(location) {
      headers.insert(header::LOCATION, val);
   }
   headers.insert(
      header::CACHE_CONTROL,
      HeaderValue::from_static("private, no-store"),
   );
   headers.insert(
      HeaderName::from_static("cloudflare-cdn-cache-control"),
      HeaderValue::from_static("no-store"),
   );
   (StatusCode::FOUND, headers).into_response()
}

async fn local_status_response(ledger: &PayGateLedger, raw_query: Option<&str>) -> Response {
   let id = raw_query
      .and_then(|qs| {
         form_urlencoded::parse(qs.as_bytes())
            .find(|(key, _)| key == "id")
            .map(|(_, value)| value.trim().to_owned())
      })
      .unwrap_or_default();
   let valid = passes::valid_order_id(&id)
      || donations::valid_donation_id(&id)
      || account_shop::valid_order_id(&id);
   let state = if valid {
      ledger
         .status_of(&id)
         .await
         .unwrap_or_else(|| "pending".to_owned())
   } else {
      "none".to_owned()
   };
   let paid = state == "paid";
   let body = format!(r#"{{"paid":{paid},"state":"{state}"}}"#);
   (
      StatusCode::OK,
      [
         (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
         ),
         (
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
         ),
         (
            HeaderName::from_static("cloudflare-cdn-cache-control"),
            HeaderValue::from_static("no-store"),
         ),
      ],
      body,
   )
      .into_response()
}

/// Append `pending=1` when `hosted.php` generates a per-coin wallet via
/// `/crypto/{ticker}/wallet.php` so `PayGate` fires a signed mempool callback as
/// soon as the buyer broadcasts the transaction.
fn append_pending_flag_to_wallet_query(path: &str, query: Option<String>) -> Option<String> {
   let Some(rest) = path
      .strip_prefix("/crypto/")
      .and_then(|tail| tail.strip_suffix("/wallet.php"))
   else {
      return query;
   };
   let valid_ticker = !rest.is_empty()
      && rest.split('/').count() <= 2
      && rest.split('/').all(|seg| {
         !seg.is_empty()
            && seg
               .bytes()
               .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
      });
   if !valid_ticker {
      return query;
   }
   match query {
      Some(qs) if !qs.is_empty() => {
         if qs.split('&').any(|part| part.starts_with("pending=")) {
            Some(qs)
         } else {
            Some(format!("{qs}&pending=1"))
         }
      },
      _ => Some("pending=1".to_owned()),
   }
}

/// Remove our internal `return_path` parameter from the raw query string
/// without touching or re-encoding any other parameter bytes.
fn strip_return_path(raw_query: Option<&str>) -> (Option<String>, Option<String>) {
   let Some(qs) = raw_query else {
      return (None, None);
   };
   let mut kept = Vec::new();
   let mut return_path = None;
   for part in qs.split('&') {
      if let Some(encoded_val) = part.strip_prefix("return_path=") {
         if let Some((_, decoded)) = form_urlencoded::parse(part.as_bytes()).next() {
            return_path = Some(decoded.into_owned());
         } else {
            return_path = Some(encoded_val.to_owned());
         }
      } else if !part.is_empty() {
         kept.push(part);
      }
   }
   let remaining = (!kept.is_empty()).then(|| kept.join("&"));
   (remaining, return_path)
}

/// Only allow relative return paths to `/search-pass/return` or `/donate/thanks`
/// on the matching apex host so open redirects and script injection are impossible.
fn build_return_url(checkout_host: &str, return_path: &str) -> Option<String> {
   let apex = checkout_host.strip_prefix("checkout.")?;
   if !APEX_HOSTS.contains(&apex) {
      return None;
   }
   let allowed_prefix = return_path.starts_with("/search-pass/return?order=pas_")
      || return_path.starts_with("/accounts/return?order=acc_")
      || return_path.starts_with("/donate/thanks?provider=");
   if !allowed_prefix
      || return_path.len() > 160
      || return_path.contains("//")
      || !return_path.bytes().all(|byte| {
         byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'?' | b'=' | b'&' | b'_' | b'-')
      })
   {
      return None;
   }
   Some(format!("https://{apex}{return_path}"))
}

fn extract_invoice_id_from_return_path(return_path: &str) -> Option<String> {
   let (_, qs) = return_path.split_once('?')?;
   for (key, value) in form_urlencoded::parse(qs.as_bytes()) {
      if (key == "order" && (passes::valid_order_id(&value) || account_shop::valid_order_id(&value)))
         || (key == "id" && donations::valid_donation_id(&value))
      {
         return Some(value.into_owned());
      }
   }
   None
}

const CRYPTO_DARK_THEME_CSS: &str = r"<style id='tp-dark-theme'>
:root {
  color-scheme: dark;
  --ink: #e6edf3;
  --ink-soft: #9aa6b8;
  --ink-faint: #6c788a;
  --line: #27303d;
  --line-soft: #1c232d;
  --surface: #12161c;
  --surface-2: #181e27;
  --accent: #4c7dff;
  --accent-ink: #93b4ff;
  --accent-wash: #1a253b;
  --paid: #159978;
  --warn-ink: #f8c66e;
  --warn-wash: #292012;
  --danger: #f87171;
  --danger-wash: #2a1517;
  --shadow: 0 2px 6px rgba(0,0,0,.45), 0 24px 48px -20px rgba(0,0,0,.78);
}
body {
  background: radial-gradient(1100px 620px at 50% -12%, #18202c 0%, #0d1015 55%, #07090c 100%) fixed, #090b0f !important;
  color: var(--ink) !important;
}
.container { background: var(--surface) !important; border-color: var(--line) !important; }
.coin-select__search:focus { background-color: #1d2531 !important; }
.coin-select__list { scrollbar-color: #364152 transparent !important; }
.coin-select__list::-webkit-scrollbar-thumb { background: #364152 !important; border-color: var(--surface) !important; }
.coin-select__icon, .coin-select__badge, textarea#paymentAddress, .copy-button {
  background: var(--surface-2) !important;
  border-color: var(--line) !important;
  color: var(--ink) !important;
}
.coin-select__badge, .copy-button { color: var(--accent-ink) !important; border-color: #2b3c63 !important; }
.coin-option:hover { border-color: #385087 !important; }
.copy-button:hover { background: var(--accent-wash) !important; border-color: var(--accent) !important; }
.tooltip .tooltip-text { background-color: #e6edf3 !important; color: #0d1015 !important; }
.tooltip .tooltip-text::after { border-color: #e6edf3 transparent transparent transparent !important; }
.error { border-color: #5c2327 !important; }
.payment-detail p[style*='text-align'] { border-color: #4f3d1b !important; }
.success-overlay { background: rgba(7,9,12,.86) !important; }
#qrcode img { background: #ffffff !important; border-color: var(--line) !important; }
</style>";

const CARD_DARK_THEME_CSS: &str = r"<style id='tp-dark-theme'>
:root { color-scheme: dark; }
body {
  background: radial-gradient(1100px 620px at 50% -12%, #18202c 0%, #0d1015 55%, #07090c 100%) fixed, #090b0f !important;
  color: #e6edf3 !important;
}
.container {
  background: #12161c !important;
  border: 1px solid #27303d !important;
  box-shadow: 0 24px 48px rgba(0,0,0,.68) !important;
  color: #e6edf3 !important;
}
.title { color: #f0f6fc !important; }
.subtitle, .legalstuff, .legalstuff p, .legalstuff a { color: #9aa6b8 !important; }
.selectable-div {
  background: #181e27 !important;
  border-color: #27303d !important;
  color: #e6edf3 !important;
}
.selectable-div::before {
  background: linear-gradient(90deg, transparent, rgba(255,255,255,.08), transparent) !important;
}
.selectable-div:hover {
  border-color: #43536b !important;
  box-shadow: 0 10px 24px rgba(0,0,0,.45) !important;
}
.selectable-div.selected {
  border-color: #4c7dff !important;
  background: linear-gradient(135deg, #17233a 0%, #1d2f52 100%) !important;
  box-shadow: 0 8px 22px rgba(76,125,255,.28) !important;
}
.payment-label { color: #e6edf3 !important; }
.payment-icons {
  background: rgba(255,255,255,.94) !important;
  padding: 6px 10px !important;
  border-radius: 10px !important;
}
.amount-section { background: linear-gradient(160deg, #12866b 0%, #0d6a52 100%) !important; }
.pay-button {
  background: linear-gradient(135deg, #3b66f5 0%, #2b46d9 100%) !important;
  color: #ffffff !important;
}
.pay-button:hover { background: linear-gradient(135deg, #4c7dff 0%, #3b66f5 100%) !important; }
.success-overlay { background: rgba(7,9,12,.86) !important; }
.success-content { background: #12161c !important; border: 1px solid #27303d !important; color: #e6edf3 !important; }
.success-title { color: #f0f6fc !important; }
.success-message { color: #9aa6b8 !important; }
#noproviderav { color: #f87171 !important; }
</style>";

fn inject_dark_theme(html: &str, path: &str) -> String {
   let css = if path == "/pay.php" {
      CARD_DARK_THEME_CSS
   } else {
      CRYPTO_DARK_THEME_CSS
   };
   if let Some(pos) = html.to_ascii_lowercase().rfind("</head>") {
      let mut out = String::with_capacity(html.len() + css.len());
      out.push_str(&html[..pos]);
      out.push_str(css);
      out.push_str(&html[pos..]);
      out
   } else {
      format!("{css}{html}")
   }
}

fn inject_return_script(
   html: &str,
   site_apex: &str,
   return_url: &str,
   invoice_id: Option<&str>,
) -> String {
   let id_js = invoice_id.unwrap_or("");
   let label = if return_url.contains("/search-pass/") {
      "Continue to your Search Pass"
   } else if return_url.contains("/accounts/") {
      "Continue to your accounts"
   } else {
      "Return to site"
   };
   let script = format!(
      r#"<style id="tp-checkout-bar-style">
body{{flex-direction:column !important;justify-content:flex-start !important;padding-top:0 !important;}}
#tp-checkout-bar{{position:sticky;top:0;z-index:2147483640;width:100%;margin-bottom:24px;display:flex;align-items:center;justify-content:space-between;gap:10px;flex-wrap:wrap;padding:10px 18px;background:rgba(18,22,28,.95);backdrop-filter:blur(8px);color:#e6edf3;border-bottom:1px solid #27303d;font:13px/1.4 -apple-system,BlinkMacSystemFont,"Segoe UI",Roboto,Helvetica,Arial,sans-serif;box-shadow:0 2px 12px rgba(0,0,0,.45)}}
#tp-checkout-bar .tp-left{{display:flex;align-items:center;gap:10px;flex-wrap:wrap}}
#tp-checkout-bar .tp-brand{{font-weight:700;color:#f0f6fc}}
#tp-checkout-bar .tp-meta{{color:#9aa6b8;font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:12px}}
#tp-checkout-bar .tp-pill{{padding:3px 10px;border-radius:999px;font-size:12px;font-weight:600;background:#1a253b;border:1px solid #2b3c63;color:#93b4ff}}
#tp-checkout-bar .tp-pill.ok{{background:#102b24;border-color:#159978;color:#4fd1a5}}
#tp-checkout-bar a.tp-back{{color:#93b4ff;text-decoration:none;font-weight:600;padding:5px 11px;border:1px solid #2b3c63;border-radius:6px;background:#181e27}}
#tp-checkout-bar a.tp-back:hover{{border-color:#4c7dff;background:#1a253b;color:#fff}}
</style>
<script id="tp-checkout-helper">(function(){{
var target="{return_url}",id="{id_js}",site="{site_apex}",done=false;
var bar=document.createElement('div');bar.id='tp-checkout-bar';
var left=document.createElement('div');left.className='tp-left';
var brand=document.createElement('span');brand.className='tp-brand';brand.textContent=site+' Checkout';left.appendChild(brand);
if(id){{var meta=document.createElement('span');meta.className='tp-meta';meta.textContent=id;left.appendChild(meta);}}
var pill=document.createElement('span');pill.className='tp-pill';pill.textContent='Waiting for payment \u2014 you will return to '+site+' automatically';left.appendChild(pill);
var back=document.createElement('a');back.className='tp-back';back.href=target;back.textContent='\u2190 Return to '+site;
bar.appendChild(left);bar.appendChild(back);
if(document.body){{document.body.insertBefore(bar,document.body.firstChild);}}
function addBtn(){{var box=document.querySelector('#successOverlay .success-content');if(!box||document.getElementById('tpReturnBtn'))return;var a=document.createElement('a');a.id='tpReturnBtn';a.href=target;a.textContent='{label} \u2192';a.style.cssText='display:inline-block;margin-top:18px;padding:11px 20px;border-radius:10px;background:#12866b;color:#fff;font-weight:600;text-decoration:none;font-size:14px;';box.appendChild(a);}}
function go(msg){{if(done)return;done=true;pill.className='tp-pill ok';pill.textContent=msg||'Payment received! Redirecting to '+site+'\u2026';back.textContent='{label} \u2192';addBtn();setTimeout(function(){{window.location.replace(target);}},1000);}}
function poll(){{if(done||!id)return;fetch('/__teapot_status?id='+encodeURIComponent(id),{{cache:'no-store'}}).then(function(r){{return r.ok?r.json():null;}}).then(function(d){{if(!d)return;if(d.paid||d.state==='paid'){{go('Payment confirmed! Redirecting to '+site+'\u2026');}}else if(d.state==='sent'){{go('Payment sent! Detected on blockchain \u2014 redirecting to '+site+'\u2026');}}}}).catch(function(){{}});}}
if(id){{setInterval(poll,3000);setTimeout(poll,1500);}}
var ov=document.getElementById('successOverlay');
if(ov&&window.MutationObserver){{new MutationObserver(function(){{if(done)return;var st=window.getComputedStyle(ov);if(st.display!=='none'){{addBtn();var title=ov.querySelector('.success-title');var txt=title?title.textContent.toLowerCase():'';if(txt.indexOf('incorrect')===-1&&txt.indexOf('insufficient')===-1){{go('Payment received! Redirecting to '+site+'\u2026');}}}}}}).observe(ov,{{attributes:true,attributeFilter:['style','class']}});}}
}})();</script>"#
   );

   if let Some(pos) = html.to_ascii_lowercase().rfind("</body>") {
      let mut out = String::with_capacity(html.len() + script.len());
      out.push_str(&html[..pos]);
      out.push_str(&script);
      out.push_str(&html[pos..]);
      out
   } else {
      format!("{html}{script}")
   }
}

fn no_store_text(status: StatusCode, body: &'static str) -> Response {
   (
      status,
      [
         (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
         ),
         (
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, no-store"),
         ),
         (
            HeaderName::from_static("cloudflare-cdn-cache-control"),
            HeaderValue::from_static("no-store"),
         ),
      ],
      body,
   )
      .into_response()
}

fn is_hop_by_hop_header(name: &str) -> bool {
   matches!(
      name.to_ascii_lowercase().as_str(),
      "connection"
         | "keep-alive"
         | "proxy-authenticate"
         | "proxy-authorization"
         | "te"
         | "trailer"
         | "transfer-encoding"
         | "upgrade"
         | "content-length"
         | "alt-svc"
   )
}

fn is_dynamic_checkout_path(path: &str) -> bool {
   let lower = path.to_ascii_lowercase();
   let is_static_asset = [
      ".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg", ".ico", ".css", ".js", ".woff", ".woff2",
      ".ttf",
   ]
   .iter()
   .any(|ext| lower.ends_with(ext));
   !is_static_asset
}

/// Create a `PayGate` Hosted Multi-Coin Crypto checkout (`POST
/// /crypto/multi-hosted-wallet.php` -> `https://{checkout_domain}/crypto/hosted.php`).
pub async fn crypto_checkout(
   config: &PayGateDonationConfig,
   cents: i64,
   request_origin: &str,
   callback_url: &str,
   return_path: Option<&str>,
) -> Result<PayGateCheckout, PayError> {
   let checkout_domain = checkout_domain_for_origin(config, request_origin)
      .ok_or_else(|| PayError("paygate checkout domain is not configured".into()))?;
   let api_endpoint = config
      .normalized_api_endpoint_for_checkout(&checkout_domain)
      .ok_or_else(|| PayError("paygate api endpoint is not configured".into()))?;
   let wallets = config.crypto_wallets();
   if wallets.is_empty() {
      return Err(PayError("paygate has no crypto payout wallets configured".into()));
   }

   let amount = dollars_string(cents)
      .parse::<f64>()
      .map_err(|_| PayError("invalid payment amount".into()))?;
   let mut payload = Map::new();
   for (key, address) in wallets {
      payload.insert(key.to_owned(), Value::String(address.to_owned()));
   }
   payload.insert("fiat_amount".to_owned(), Value::from(amount));
   payload.insert("fiat_currency".to_owned(), Value::String("USD".to_owned()));
   payload.insert("callback".to_owned(), Value::String(callback_url.to_owned()));

   let response = HTTP
      .post(format!("https://{api_endpoint}/crypto/multi-hosted-wallet.php"))
      .json(&Value::Object(payload))
      .send()
      .await
      .map_err(|err| PayError(format!("paygate crypto wallet request failed: {err}")))?;
   let status = response.status();
   let body: Value = response.json().await.unwrap_or(Value::Null);
   if !status.is_success() {
      let message = error_message(&body, "PayGate rejected the crypto wallet request");
      return Err(PayError(format!("paygate crypto {status}: {message}")));
   }

   let raw_token = body["payment_token"]
      .as_str()
      .ok_or_else(|| PayError("paygate did not return a payment_token".into()))?;
   let token = encode_or_passthrough_token(raw_token)
      .ok_or_else(|| PayError("paygate returned an invalid payment_token".into()))?;
   let ipn_token = body["ipn_token"]
      .as_str()
      .unwrap_or_default()
      .to_owned();

   let mut url = format!(
      "https://{checkout_domain}/crypto/hosted.php?payment_token={token}&domain={}",
      encode_query(&checkout_domain)
   );
   if config.add_fees {
      url.push_str("&add_fees=1");
   }
   append_branding(&mut url, config);
   if let Some(rel) = return_path
      && !rel.is_empty()
   {
      url.push_str("&return_path=");
      url.push_str(&encode_query(rel));
   }

   if !allowed_checkout_host(&url, &checkout_domain) {
      return Err(PayError("paygate checkout url failed host validation".into()));
   }
   Ok(PayGateCheckout {
      url,
      ipn_token,
      checkout_domain,
      address_in: String::new(),
   })
}

/// Create a `PayGate` Card Gateway Multi-Provider checkout (`GET
/// /control/wallet.php` -> `https://{checkout_domain}/pay.php`).
pub async fn card_checkout(
   config: &PayGateDonationConfig,
   cents: i64,
   email: &str,
   request_origin: &str,
   callback_url: &str,
   return_path: Option<&str>,
) -> Result<PayGateCheckout, PayError> {
   if !config.cards {
      return Err(PayError("paygate card payments are disabled".into()));
   }
   let checkout_domain = checkout_domain_for_origin(config, request_origin)
      .ok_or_else(|| PayError("paygate checkout domain is not configured".into()))?;
   let api_endpoint = config
      .normalized_api_endpoint_for_checkout(&checkout_domain)
      .ok_or_else(|| PayError("paygate api endpoint is not configured".into()))?;
   let evm = config.evm.trim();
   if evm.is_empty() {
      return Err(PayError("paygate evm wallet is not configured".into()));
   }

   let wallet_url = format!(
      "https://{api_endpoint}/control/wallet.php?address={}&callback={}",
      encode_query(evm),
      encode_query(callback_url)
   );
   let response = HTTP
      .get(wallet_url)
      .send()
      .await
      .map_err(|err| PayError(format!("paygate card wallet request failed: {err}")))?;
   let status = response.status();
   let body: Value = response.json().await.unwrap_or(Value::Null);
   if !status.is_success() {
      let message = error_message(&body, "PayGate rejected the card wallet request");
      return Err(PayError(format!("paygate card {status}: {message}")));
   }

   let raw_address_in = body["address_in"]
      .as_str()
      .ok_or_else(|| PayError("paygate did not return an encrypted address_in".into()))?;
   let address_in = encode_or_passthrough_token(raw_address_in)
      .ok_or_else(|| PayError("paygate returned an invalid address_in".into()))?;
   let ipn_token = body["ipn_token"]
      .as_str()
      .unwrap_or_default()
      .to_owned();
   let polygon_address_in = body["polygon_address_in"]
      .as_str()
      .unwrap_or_default()
      .to_owned();

   let mut url = format!(
      "https://{checkout_domain}/pay.php?address={address_in}&amount={}&email={}&currency=USD&domain={}",
      dollars_string(cents),
      encode_query(email),
      encode_query(&checkout_domain)
   );
   append_branding(&mut url, config);
   if let Some(rel) = return_path
      && !rel.is_empty()
   {
      url.push_str("&return_path=");
      url.push_str(&encode_query(rel));
   }

   if !allowed_checkout_host(&url, &checkout_domain) {
      return Err(PayError("paygate checkout url failed host validation".into()));
   }
   Ok(PayGateCheckout {
      url,
      ipn_token,
      checkout_domain,
      address_in: polygon_address_in,
   })
}

/// On-demand casual payment status check via `PayGate`'s `payment-status.php`
/// endpoint (used only from the admin panel, never polled automatically).
pub async fn check_payment_status(
   config: &PayGateDonationConfig,
   provider: &str,
   checkout_host: &str,
   ipn_token: &str,
   ticker: Option<&str>,
) -> Result<PaymentStatus, PayError> {
   let clean_token = encode_or_passthrough_token(ipn_token.trim())
      .ok_or_else(|| PayError("missing or invalid ipn_token".into()))?;
   let api_endpoint = config
      .normalized_api_endpoint_for_checkout(checkout_host)
      .or_else(|| config.any_api_endpoint())
      .ok_or_else(|| PayError("paygate api endpoint is not configured".into()))?;

   let url = if provider == "paygate_card" {
      format!("https://{api_endpoint}/control/payment-status.php?ipn_token={clean_token}")
   } else {
      let raw_ticker = ticker.map_or("", str::trim);
      let clean_ticker = coin_to_ticker(raw_ticker)
         .ok_or_else(|| PayError("enter a valid coin ticker (for example polygon/usdc, sol/sol, or btc)".into()))?;
      format!(
         "https://{api_endpoint}/crypto/payment-status.php?ipn_token={clean_token}&ticker={}",
         encode_query(&clean_ticker)
      )
   };

   let response = HTTP
      .get(url)
      .send()
      .await
      .map_err(|err| PayError(format!("paygate status lookup failed: {err}")))?;
   let status = response.status();
   let body: Value = response.json().await.unwrap_or(Value::Null);
   if !status.is_success() {
      let message = error_message(&body, "PayGate rejected the payment status request");
      return Err(PayError(format!("paygate status {status}: {message}")));
   }

   Ok(PaymentStatus {
      status:     body["status"].as_str().unwrap_or("unknown").to_owned(),
      value_coin: json_scalar_string(&body["value_coin"]),
      txid_in:    body["txid_in"].as_str().unwrap_or_default().to_owned(),
      txid_out:   body["txid_out"].as_str().unwrap_or_default().to_owned(),
      coin:       body["coin"].as_str().unwrap_or_default().to_owned(),
   })
}

fn json_scalar_string(value: &Value) -> String {
   if let Some(text) = value.as_str() {
      return text.to_owned();
   }
   if let Some(num) = value.as_f64() {
      return num.to_string();
   }
   if let Some(num) = value.as_i64() {
      return num.to_string();
   }
   String::new()
}

/// Resolve the email passed to `PayGate`'s `pay.php?email=...` when a visitor
/// checks out anonymously or on `/donate`.
pub fn resolved_card_email(
   buyer_email: &str,
   config: &PayGateDonationConfig,
   contact_email: &str,
   hostname: &str,
) -> String {
   let buyer = buyer_email.trim();
   if !buyer.is_empty() {
      return buyer.to_owned();
   }
   let configured = config.card_email.trim();
   if !configured.is_empty() {
      return configured.to_owned();
   }
   let contact = contact_email.trim();
   if !contact.is_empty() {
      return contact.to_owned();
   }
   let host = hostname
      .split(':')
      .next()
      .unwrap_or("localhost")
      .trim();
   format!("noreply@{}", if host.is_empty() { "localhost" } else { host })
}

/// Verify `PayGate`'s `X-PayGate-Signature` (RSA-2048 SHA-256 PKCS#1 v1.5) over
/// the exact registered callback URL plus the raw, unparsed query string.
///
/// Fails closed on missing or invalid signatures. Supports key rotation via
/// `X-PayGate-Key-Id` with a cooldown-protected fetch of the published PEM.
pub async fn verify_callback_signature(
   config: &PayGateDonationConfig,
   registered_callback_base: &str,
   raw_query: Option<&str>,
   headers: &HeaderMap,
) -> bool {
   let Some(signature_b64) = headers
      .get("x-paygate-signature")
      .and_then(|value| value.to_str().ok())
      .map(str::trim)
      .filter(|value| !value.is_empty())
   else {
      return false;
   };
   let Ok(signature) = BASE64.decode(signature_b64.as_bytes()) else {
      return false;
   };

   let signed = build_signed_url(registered_callback_base, raw_query);
   let key_id = headers
      .get("x-paygate-key-id")
      .and_then(|value| value.to_str().ok())
      .map(str::trim)
      .filter(|value| !value.is_empty())
      .unwrap_or("v1");

   // 1. Optional operator-configured PEM override.
   let custom_pem = config.callback_public_key.trim();
   if !custom_pem.is_empty()
      && let Some(der) = pem_to_rsa_pkcs1_der(custom_pem)
      && verify_rsa_der(&der, signed.as_bytes(), &signature)
   {
      return true;
   }

   // 2. Cached published key by `X-PayGate-Key-Id`.
   let cached_der = KEY_CACHE
      .read()
      .ok()
      .and_then(|cache| cache.keys.get(key_id).cloned());
   if let Some(der) = cached_der {
      return verify_rsa_der(&der, signed.as_bytes(), &signature);
   }

   // 3. Unknown key id: key rotation fetch (rate-limited to avoid outbound spam).
   let should_fetch = KEY_CACHE.write().is_ok_and(|mut cache| {
      let now = Instant::now();
      let ready = cache
         .last_fetch
         .is_none_or(|last| now.duration_since(last) >= KEY_REFRESH_COOLDOWN);
      if ready {
         cache.last_fetch = Some(now);
      }
      ready
   });
   if !should_fetch {
      return false;
   }

   let Ok(response) = HTTP.get(PAYGATE_PUBLIC_KEY_URL).send().await else {
      return false;
   };
   if !response.status().is_success() {
      return false;
   }
   let Ok(pem) = response.text().await else {
      return false;
   };
   let Some(der) = pem_to_rsa_pkcs1_der(&pem) else {
      return false;
   };
   if !verify_rsa_der(&der, signed.as_bytes(), &signature) {
      return false;
   }
   if let Ok(mut cache) = KEY_CACHE.write()
      && cache.keys.len() < MAX_CACHED_KEYS
   {
      cache.keys.insert(key_id.to_owned(), der);
   }
   true
}

/// Pure synchronous verification helper for tests and offline verification.
#[cfg(test)]
pub fn verify_signature_with_pem(pem: &str, signed_url: &str, signature_b64: &str) -> bool {
   let Some(der) = pem_to_rsa_pkcs1_der(pem) else {
      return false;
   };
   let Ok(signature) = BASE64.decode(signature_b64.trim().as_bytes()) else {
      return false;
   };
   verify_rsa_der(&der, signed_url.as_bytes(), &signature)
}

/// Parse `PayGate` callback query parameters from the raw query string.
pub fn parse_callback(raw_query: &str, id_param: &str) -> Option<PayGateCallback> {
   let mut id = String::new();
   let mut mode = String::new();
   let mut coin = String::new();
   let mut value_coin_raw = String::new();
   let mut value_forwarded_coin = String::new();
   let mut txid_in = String::new();
   let mut txid_out = String::new();
   let mut address_in = String::new();
   let mut pending = false;

   for (key, value) in form_urlencoded::parse(raw_query.as_bytes()) {
      match key.as_ref() {
         param if param == id_param => value.trim().clone_into(&mut id),
         "mode" => mode = value.trim().to_ascii_lowercase(),
         "coin" => coin = value.trim().to_ascii_lowercase(),
         "value_coin" => value.trim().clone_into(&mut value_coin_raw),
         "value_forwarded_coin" => value.trim().clone_into(&mut value_forwarded_coin),
         "txid_in" => value.trim().clone_into(&mut txid_in),
         "txid_out" => value.trim().clone_into(&mut txid_out),
         "address_in" => value.trim().clone_into(&mut address_in),
         "pending" => pending = value.trim() == "1",
         _ => {},
      }
   }

   let value_coin: f64 = value_coin_raw.parse().ok()?;
   if id.is_empty() || !value_coin.is_finite() || value_coin <= 0.0 {
      return None;
   }
   if txid_in.is_empty() && txid_out.is_empty() {
      return None;
   }

   Some(PayGateCallback {
      id,
      mode,
      coin,
      value_coin,
      value_coin_raw,
      value_forwarded_coin,
      txid_in,
      txid_out,
      address_in,
      pending,
   })
}

/// Convert a `PayGate` callback's `(coin, value_coin)` into USD cents using
/// `PayGate`'s `/crypto/{ticker}/info.php` price feed (with a 60s cache and a
/// 1:1 USD fallback for USD-pegged stablecoins if the price lookup fails).
pub async fn received_usd_cents(
   config: &PayGateDonationConfig,
   coin: &str,
   value_coin: f64,
) -> Result<i64, PayError> {
   if !value_coin.is_finite() || value_coin <= 0.0 {
      return Err(PayError("invalid value_coin".into()));
   }
   let stablecoin = is_usd_stablecoin(coin);
   let price_usd = match coin_to_ticker(coin) {
      Some(ticker) => {
         match fetch_coin_price_usd(config, &ticker).await {
            Ok(price) => price,
            Err(_) if stablecoin => 1.0,
            Err(err) => return Err(err),
         }
      },
      None if stablecoin => 1.0,
      None => return Err(PayError(format!("unrecognized paygate coin ticker: {coin}"))),
   };
   #[expect(clippy::cast_possible_truncation, reason = "bounded positive USD cents")]
   let cents = (value_coin * price_usd * 100.0).round() as i64;
   if cents <= 0 {
      return Err(PayError("received value rounds to zero cents".into()));
   }
   Ok(cents)
}

/// Check whether a `PayGate` payment covers a Search Pass order, allowing small
/// price-drift tolerance for crypto (5%) and provider-fee tolerance for card
/// on-ramps (15%) while blocking URL amount tampering and short payments.
pub fn pass_settlement_cents(
   provider: &str,
   received_cents: i64,
   owed_cents: i64,
) -> Option<i64> {
   if owed_cents <= 0 || received_cents <= 0 {
      return None;
   }
   let min_percent = match provider {
      "paygate_crypto" => 95,
      "paygate_card" => 85,
      _ => return None,
   };
   let min_acceptable = owed_cents.saturating_mul(min_percent) / 100;
   if received_cents < min_acceptable {
      return None;
   }
   if received_cents >= owed_cents {
      Some(received_cents)
   } else {
      Some(owed_cents)
   }
}

/// Validate that a `PayGate` checkout URL points over HTTPS to the configured
/// checkout domain.
pub fn allowed_checkout_host(url: &str, expected_host: &str) -> bool {
   let Some(host) = url
      .strip_prefix("https://")
      .and_then(|rest| rest.split(['/', '?', '#']).next())
      .filter(|host| !host.is_empty() && !host.contains('@'))
   else {
      return false;
   };
   host.eq_ignore_ascii_case(expected_host)
}

async fn fetch_coin_price_usd(
   config: &PayGateDonationConfig,
   ticker: &str,
) -> Result<f64, PayError> {
   let now = Instant::now();
   if let Ok(cache) = PRICE_CACHE.read()
      && let Some(&(price, fetched_at)) = cache.get(ticker)
      && now.duration_since(fetched_at) < PRICE_CACHE_TTL
   {
      return Ok(price);
   }

   let api_endpoint = config
      .any_api_endpoint()
      .ok_or_else(|| PayError("paygate api endpoint is not configured".into()))?;
   let response = HTTP
      .get(format!("https://{api_endpoint}/crypto/{ticker}/info.php"))
      .send()
      .await
      .map_err(|err| PayError(format!("paygate info lookup failed for {ticker}: {err}")))?;
   let status = response.status();
   if !status.is_success() {
      return Err(PayError(format!("paygate info {ticker} returned {status}")));
   }
   let body: Value = response.json().await.unwrap_or(Value::Null);
   let price = json_f64(&body["prices"]["USD"])
      .filter(|value| value.is_finite() && *value > 0.0)
      .ok_or_else(|| PayError(format!("paygate info {ticker} missing prices.USD")))?;

   if let Ok(mut cache) = PRICE_CACHE.write() {
      cache.insert(ticker.to_owned(), (price, now));
   }
   Ok(price)
}

fn build_signed_url(registered_callback_base: &str, raw_query: Option<&str>) -> String {
   match raw_query {
      Some(qs) if !qs.is_empty() => format!("{registered_callback_base}?{qs}"),
      _ => registered_callback_base.to_owned(),
   }
}

fn verify_rsa_der(pkcs1_der: &[u8], message: &[u8], signature: &[u8]) -> bool {
   UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, pkcs1_der)
      .verify(message, signature)
      .is_ok()
}

/// Convert `PayGate`'s underscore callback `coin` value (e.g. `polygon_usdc`,
/// `avax-c_avax`, `btc`) into a validated `/crypto/{ticker}/info.php` path.
pub fn coin_to_ticker(coin: &str) -> Option<String> {
   let clean = coin.trim().to_ascii_lowercase();
   if clean.is_empty() {
      return None;
   }
   let ticker = clean.replacen('_', "/", 1);
   let mut parts = ticker.split('/');
   let first = parts.next()?;
   let second = parts.next();
   if parts.next().is_some() {
      return None;
   }
   let valid_segment = |seg: &str| {
      !seg.is_empty()
         && seg != "."
         && seg != ".."
         && !seg.contains("..")
         && seg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
   };
   if !valid_segment(first) || second.is_some_and(|seg| !valid_segment(seg)) {
      return None;
   }
   Some(ticker)
}

pub fn is_usd_stablecoin(coin: &str) -> bool {
   let lower = coin.trim().to_ascii_lowercase();
   let token = lower.rsplit_once('_').map_or(lower.as_str(), |(_, tok)| tok);
   matches!(
      token,
      "usdc" | "usdc.e" | "usdt" | "usdt0" | "dai" | "pyusd" | "tusd" | "usdd" | "usd1"
   )
}

fn append_branding(url: &mut String, config: &PayGateDonationConfig) {
   for (param, value) in [
      ("logo", config.logo.trim()),
      ("background", config.background.trim()),
      ("theme", config.theme.trim()),
      ("button", config.button.trim()),
   ] {
      if !value.is_empty() {
         url.push('&');
         url.push_str(param);
         url.push('=');
         url.push_str(&encode_query(value));
      }
   }
}

/// `PayGate` returns `payment_token` and `address_in` already percent-encoded;
/// re-encoding them breaks the checkout call. Pass already-encoded tokens
/// through byte-for-byte, encode unencoded base64 tokens, and reject anything
/// that could inject query delimiters.
fn encode_or_passthrough_token(raw: &str) -> Option<String> {
   if raw.is_empty()
      || raw.bytes().any(|byte| {
         byte.is_ascii_whitespace()
            || byte.is_ascii_control()
            || matches!(byte, b'&' | b'?' | b'#')
      })
   {
      return None;
   }
   if raw.contains('%') {
      let bytes = raw.as_bytes();
      let mut i = 0;
      while i < bytes.len() {
         if bytes[i] == b'%' {
            if i + 2 >= bytes.len()
               || !bytes[i + 1].is_ascii_hexdigit()
               || !bytes[i + 2].is_ascii_hexdigit()
            {
               return None;
            }
            i += 3;
         } else if bytes[i].is_ascii_alphanumeric()
            || matches!(bytes[i], b'-' | b'.' | b'_' | b'~')
         {
            i += 1;
         } else {
            return None;
         }
      }
      return Some(raw.to_owned());
   }
   Some(encode_query(raw))
}

fn encode_query(value: &str) -> String {
   utf8_percent_encode(value, QUERY_ENCODE_SET).to_string()
}

fn error_message<'a>(body: &'a Value, fallback: &'a str) -> &'a str {
   body["error"]
      .as_str()
      .or_else(|| body["message"].as_str())
      .unwrap_or(fallback)
}

fn json_f64(value: &Value) -> Option<f64> {
   if let Some(number) = value.as_f64() {
      return Some(number);
   }
   if let Some(number) = value.as_i64() {
      #[expect(clippy::cast_precision_loss, reason = "price values are small decimals")]
      return Some(number as f64);
   }
   value.as_str()?.parse().ok()
}

/// Extract the PKCS#1 `RSAPublicKey` DER bytes expected by `ring` from either
/// a `BEGIN PUBLIC KEY` (X.509 `SubjectPublicKeyInfo`) or `BEGIN RSA PUBLIC KEY`
/// (PKCS#1) PEM block.
pub fn pem_to_rsa_pkcs1_der(pem: &str) -> Option<Vec<u8>> {
   let (is_spki, body) = extract_pem_block(pem)?;
   let der = BASE64.decode(body.as_bytes()).ok()?;
   if is_spki {
      spki_der_to_rsa_pkcs1(&der).map(<[u8]>::to_vec)
   } else {
      // Basic sanity check: PKCS#1 RSAPublicKey is a DER SEQUENCE.
      let (tag, _, rest) = read_der_tlv(&der)?;
      (tag == 0x30 && rest.is_empty()).then_some(der)
   }
}

fn extract_pem_block(pem: &str) -> Option<(bool, String)> {
   let (is_spki, begin, end) = if pem.contains("-----BEGIN PUBLIC KEY-----") {
      (true, "-----BEGIN PUBLIC KEY-----", "-----END PUBLIC KEY-----")
   } else if pem.contains("-----BEGIN RSA PUBLIC KEY-----") {
      (
         false,
         "-----BEGIN RSA PUBLIC KEY-----",
         "-----END RSA PUBLIC KEY-----",
      )
   } else {
      return None;
   };
   let start = pem.find(begin)? + begin.len();
   let tail = &pem[start..];
   let stop = tail.find(end)?;
   let compact: String = tail[..stop]
      .chars()
      .filter(|ch| !ch.is_ascii_whitespace())
      .collect();
   (!compact.is_empty()).then_some((is_spki, compact))
}

fn spki_der_to_rsa_pkcs1(spki: &[u8]) -> Option<&[u8]> {
   let (outer_tag, outer_val, outer_rest) = read_der_tlv(spki)?;
   if outer_tag != 0x30 || !outer_rest.is_empty() {
      return None;
   }
   let (alg_tag, alg_val, after_alg) = read_der_tlv(outer_val)?;
   if alg_tag != 0x30 || !alg_val.starts_with(RSA_ENCRYPTION_OID) {
      return None;
   }
   let (bits_tag, bits_val, after_bits) = read_der_tlv(after_alg)?;
   if bits_tag != 0x03 || !after_bits.is_empty() || bits_val.len() < 2 || bits_val[0] != 0x00 {
      return None;
   }
   let pkcs1 = &bits_val[1..];
   let (seq_tag, _, seq_rest) = read_der_tlv(pkcs1)?;
   (seq_tag == 0x30 && seq_rest.is_empty()).then_some(pkcs1)
}

fn read_der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
   let &tag = input.first()?;
   let &len_byte = input.get(1)?;
   let (len, header_len) = if len_byte < 0x80 {
      (usize::from(len_byte), 2_usize)
   } else {
      let count = usize::from(len_byte & 0x7F);
      if count == 0 || count > 4 {
         return None;
      }
      let len_bytes = input.get(2..2 + count)?;
      if len_bytes[0] == 0 {
         return None;
      }
      let mut len = 0_usize;
      for &byte in len_bytes {
         len = (len << 8) | usize::from(byte);
      }
      if len < 0x80 {
         return None;
      }
      (len, 2 + count)
   };
   let end = header_len.checked_add(len)?;
   let value = input.get(header_len..end)?;
   let rest = input.get(end..)?;
   Some((tag, value, rest))
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn shipped_v1_public_key_parses_to_pkcs1_der() {
      let der = pem_to_rsa_pkcs1_der(PAYGATE_PUBLIC_KEY_V1_PEM).expect("valid v1 SPKI PEM");
      // 2048-bit RSA public key in PKCS#1 DER is ~270 bytes.
      assert!((260..=280).contains(&der.len()));
      assert_eq!(der[0], 0x30);
   }

   #[test]
   fn encoded_tokens_pass_through_without_double_encoding() {
      let already = "eE5A43DAkczRwxoW3IL7sGsRh6CiMx4kkTCccr6n%2FYMTGhy9b1eeIJLTr9Lho64fJTIeOfgsnJNNc%2FarqtR1jw%3D%3D";
      assert_eq!(encode_or_passthrough_token(already).as_deref(), Some(already));

      let unencoded = "abc+def/ghi==";
      assert_eq!(
         encode_or_passthrough_token(unencoded).as_deref(),
         Some("abc%2Bdef%2Fghi%3D%3D")
      );

      assert_eq!(encode_or_passthrough_token("abc&domain=evil.com"), None);
      assert_eq!(encode_or_passthrough_token("bad%2Gescape"), None);
      assert_eq!(encode_or_passthrough_token(""), None);
   }

   #[test]
   fn coin_to_ticker_handles_all_paygate_formats() {
      assert_eq!(coin_to_ticker("btc").as_deref(), Some("btc"));
      assert_eq!(coin_to_ticker("polygon_usdc").as_deref(), Some("polygon/usdc"));
      assert_eq!(
         coin_to_ticker("arbitrum_usdc.e").as_deref(),
         Some("arbitrum/usdc.e")
      );
      assert_eq!(coin_to_ticker("avax-c_avax").as_deref(), Some("avax-c/avax"));
      assert_eq!(coin_to_ticker("../etc/passwd"), None);
      assert_eq!(coin_to_ticker("a_b_c"), None);
   }

   #[test]
   fn callback_parser_extracts_fields_and_pending_flag() {
      let qs = "id=don_0123456789abcdef&mode=crypto&coin=polygon_usdc&value_coin=25.5&txid_in=0xabc&txid_out=0xdef&address_in=0x123&pending=0";
      let cb = parse_callback(qs, "id").expect("valid callback");
      assert_eq!(cb.id, "don_0123456789abcdef");
      assert_eq!(cb.mode, "crypto");
      assert_eq!(cb.coin, "polygon_usdc");
      assert!((cb.value_coin - 25.5).abs() < 1e-9);
      assert_eq!(cb.reference(), "0xabc");
      assert!(!cb.pending);

      let pending_qs = "order=ord_1&coin=btc&value_coin=0.001&txid_in=abc&pending=1";
      let pending_cb = parse_callback(pending_qs, "order").expect("pending callback");
      assert!(pending_cb.pending);
   }

   #[test]
   fn pass_settlement_tolerance_blocks_tampering_and_allows_fees() {
      // Search pass = $6.70 (670 cents).
      assert_eq!(pass_settlement_cents("paygate_crypto", 670, 670), Some(670));
      assert_eq!(pass_settlement_cents("paygate_crypto", 640, 670), Some(670));
      assert_eq!(pass_settlement_cents("paygate_crypto", 600, 670), None);

      assert_eq!(pass_settlement_cents("paygate_card", 615, 670), Some(670));
      assert_eq!(pass_settlement_cents("paygate_card", 570, 670), Some(670));
      assert_eq!(pass_settlement_cents("paygate_card", 200, 670), None);
   }

   #[test]
   fn checkout_domain_matches_each_mirror_and_proxy_matches_all_seven() {
      let mut cfg = PayGateDonationConfig {
         checkout_domain: "checkout.xitter.cf".into(),
         ..PayGateDonationConfig::default()
      };

      assert_eq!(
         checkout_domain_for_origin(&cfg, "https://nitter.cf").as_deref(),
         Some("checkout.nitter.cf")
      );
      assert_eq!(
         checkout_domain_for_origin(&cfg, "https://www.teapawt.org").as_deref(),
         Some("checkout.teapawt.org")
      );
      assert_eq!(
         checkout_domain_for_origin(&cfg, "https://unknown.example").as_deref(),
         Some("checkout.xitter.cf")
      );

      for apex in APEX_HOSTS {
         let mut headers = HeaderMap::new();
         headers.insert(
            header::HOST,
            HeaderValue::from_str(&format!("checkout.{apex}")).unwrap(),
         );
         assert_eq!(
            checkout_proxy_host(&headers, &cfg).as_deref(),
            Some(format!("checkout.{apex}").as_str())
         );
      }

      let mut normal = HeaderMap::new();
      normal.insert(header::HOST, HeaderValue::from_static("nitter.cf"));
      assert_eq!(checkout_proxy_host(&normal, &cfg), None);

      // External checkout domain (e.g. Cloudflare Worker) is not rewritten per mirror.
      cfg.checkout_domain = "paygate-api.example.workers.dev".into();
      assert_eq!(
         checkout_domain_for_origin(&cfg, "https://nitter.cf").as_deref(),
         Some("paygate-api.example.workers.dev")
      );
   }

   #[tokio::test]
   async fn checkout_proxy_returns_503_no_store_when_api_endpoint_unset() {
      use axum::{
         Router,
         body::Body,
         routing::get,
      };
      use tower::ServiceExt as _;

      let config = Arc::new(Config::for_tests());
      let ledger = PayGateLedger::open();
      let inner = Router::new().route("/", get(|| async { "home" }));
      let svc = CheckoutProxyService::new(config, ledger, inner);

      let checkout_resp = svc
         .clone()
         .oneshot(
            Request::builder()
               .uri("/pay.php?address=test")
               .header(header::HOST, "checkout.nitter.cf")
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();
      assert_eq!(checkout_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
      assert_eq!(
         checkout_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|value| value.to_str().ok()),
         Some("private, no-store")
      );

      let normal_resp = svc
         .oneshot(
            Request::builder()
               .uri("/")
               .header(header::HOST, "nitter.cf")
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();
      assert_eq!(normal_resp.status(), StatusCode::OK);
      let body = normal_resp.into_body().collect().await.unwrap().to_bytes();
      assert_eq!(body, "home");
   }

   #[test]
   fn return_path_stripping_validation_and_injection() {
      let (kept, rel) = strip_return_path(Some(
         "payment_token=abc%2B123%3D&domain=checkout.nitter.cf&return_path=%2Fsearch-pass%2Freturn%3Forder%3Dpas_0123456789abcdef&add_fees=1",
      ));
      assert_eq!(
         kept.as_deref(),
         Some("payment_token=abc%2B123%3D&domain=checkout.nitter.cf&add_fees=1")
      );
      assert_eq!(
         rel.as_deref(),
         Some("/search-pass/return?order=pas_0123456789abcdef")
      );

      let target = build_return_url("checkout.nitter.cf", rel.as_deref().unwrap()).unwrap();
      assert_eq!(
         target,
         "https://nitter.cf/search-pass/return?order=pas_0123456789abcdef"
      );
      assert_eq!(
         extract_invoice_id_from_return_path(rel.as_deref().unwrap()).as_deref(),
         Some("pas_0123456789abcdef")
      );

      // Reject open redirects & XSS attempts.
      assert_eq!(build_return_url("checkout.nitter.cf", "//evil.com"), None);
      assert_eq!(
         build_return_url("checkout.nitter.cf", "/search-pass/return?order=pas_1\"><script>"),
         None
      );
      assert_eq!(
         build_return_url("checkout.evil.com", "/search-pass/return?order=pas_0123456789abcdef"),
         None
      );

      let injected = inject_return_script(
         "<html><head></head><body><div>ok</div></body></html>",
         "nitter.cf",
         &target,
         Some("pas_0123456789abcdef"),
      );
      assert!(injected.contains("/__teapot_status?id="));
      assert!(injected.contains("tp-checkout-bar"));
      assert!(injected.contains(&target));
      assert!(injected.ends_with("</body></html>"));

      assert_eq!(
         append_pending_flag_to_wallet_query(
            "/crypto/sol/sol/wallet.php",
            Some("address=E5ek&callback=https%3A%2F%2Fxitter.cf".into())
         )
         .as_deref(),
         Some("address=E5ek&callback=https%3A%2F%2Fxitter.cf&pending=1")
      );
      assert_eq!(
         append_pending_flag_to_wallet_query(
            "/crypto/btc/wallet.php",
            Some("address=bc1&pending=1".into())
         )
         .as_deref(),
         Some("address=bc1&pending=1")
      );
      assert_eq!(
         append_pending_flag_to_wallet_query("/crypto/hosted.php", Some("a=1".into())).as_deref(),
         Some("a=1")
      );

      let themed = inject_dark_theme(&injected, "/crypto/hosted.php");
      assert!(themed.contains("id='tp-dark-theme'"));
      assert!(themed.contains("#qrcode img { background: #ffffff !important;"));
      assert!(inject_dark_theme("<head></head>", "/pay.php").contains(".selectable-div"));
   }

   #[test]
   fn rsa_signature_verifies_real_openssl_pkcs1_sha256_signature() {
      use std::{
         env,
         fs,
         process::{
            self,
            Command,
         },
      };

      let dir = env::temp_dir().join(format!("paygate-sig-test-{}", process::id()));
      let _ = fs::create_dir_all(&dir);
      let priv_path = dir.join("priv.pem");
      let pub_path = dir.join("pub.pem");
      let msg_path = dir.join("msg.txt");
      let sig_path = dir.join("sig.bin");

      let keygen = Command::new("openssl")
         .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
            "-out",
            priv_path.to_str().unwrap(),
         ])
         .status();
      if !keygen.is_ok_and(|status| status.success()) {
         let _ = fs::remove_dir_all(&dir);
         return;
      }

      assert!(
         Command::new("openssl")
            .args([
               "pkey",
               "-in",
               priv_path.to_str().unwrap(),
               "-pubout",
               "-out",
               pub_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success()
      );

      let signed_url = "https://xitter.cf/donate/paygate/callback?id=don_0123456789abcdef&mode=card&value_coin=25.00&coin=polygon_usdc&txid_in=0xabc&address_out=%7B%220x1%22%3A%220.99%22%7D";
      fs::write(&msg_path, signed_url.as_bytes()).unwrap();

      assert!(
         Command::new("openssl")
            .args([
               "dgst",
               "-sha256",
               "-sign",
               priv_path.to_str().unwrap(),
               "-out",
               sig_path.to_str().unwrap(),
               msg_path.to_str().unwrap(),
            ])
            .status()
            .unwrap()
            .success()
      );

      let pem = fs::read_to_string(&pub_path).unwrap();
      let sig_bytes = fs::read(&sig_path).unwrap();
      let sig_b64 = BASE64.encode(&sig_bytes);

      assert!(verify_signature_with_pem(&pem, signed_url, &sig_b64));
      // One changed byte (e.g. lowercased percent escape) MUST fail.
      let altered = signed_url.replace("%7B", "%7b");
      assert!(!verify_signature_with_pem(&pem, &altered, &sig_b64));
      // Wrong key (official v1 key) MUST fail.
      assert!(!verify_signature_with_pem(
         PAYGATE_PUBLIC_KEY_V1_PEM,
         signed_url,
         &sig_b64
      ));

      let _ = fs::remove_dir_all(&dir);
   }
}
