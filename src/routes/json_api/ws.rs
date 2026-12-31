//! Request/response WebSockets for Search Pass clients. A frame can select
//! a registered JSON read, never an arbitrary URL, method, header or
//! credential.
//!
//! Supports standard RFC 7692 `permessage-deflate` compression
//! (`server_no_context_takeover; client_no_context_takeover`) when offered in
//! `Sec-WebSocket-Extensions`, as well as an optional per-call `"compress"`
//! (`"gzip"`, `"deflate"`, or `"zstd"`) parameter returning compressed binary
//! frames for clients without RFC 7692 support.

use std::{
   collections::BTreeMap,
   future::Future,
   io::Write as _,
   sync::Arc,
   time::Duration,
};

use axum::{
   Router,
   body::{
      Body,
      Bytes,
      to_bytes,
   },
   extract::{
      FromRequestParts,
      Request,
      State,
      ws::{
         CloseFrame,
         Message,
         WebSocket,
         WebSocketUpgrade,
         close_code,
         rejection::WebSocketUpgradeRejection,
      },
   },
   http::{
      HeaderMap,
      Method,
      StatusCode,
      Uri,
      Version,
      header::{
         self,
         HeaderValue,
      },
      request::Parts,
   },
   middleware::{
      self,
      Next,
   },
   response::{
      IntoResponse as _,
      Response,
   },
};
use bytes::{
   Buf as _,
   BytesMut,
};
use data_encoding::BASE64;
use flate2::{
   Compress,
   Compression,
   Decompress,
   FlushCompress,
   FlushDecompress,
   Status as FlateStatus,
   write::{
      DeflateEncoder,
      GzEncoder,
   },
};
use futures_util::{
   SinkExt as _,
   StreamExt as _,
   stream::FuturesUnordered,
};
use hyper::upgrade::{
   OnUpgrade,
   Upgraded,
};
use hyper_util::rt::TokioIo;
use ring::digest;
use serde::{
   Deserialize,
   Serialize,
};
use serde_json::{
   Value,
   value::RawValue,
};
use tokio::{
   io::{
      AsyncReadExt as _,
      AsyncWriteExt as _,
   },
   time::{
      Instant,
      MissedTickBehavior,
      interval_at,
      sleep_until,
      timeout,
   },
};
use tower::ServiceExt as _;

use super::{
   Checked,
   Refusal,
   Reply,
   api_read_paths,
   handle,
   numeric_id,
};
use crate::{
   AppState,
   api::budget,
   config::SearchGateMode,
   error::Throttle,
   passes::{
      self,
      ApiKeyHash,
      PassStore,
      limits::Endpoint as SearchEndpoint,
   },
   routes::{
      admin_stats,
      import,
      timing,
   },
   pass_reads::{
      PassReadTracker,
      ReadOutcome,
      ReadSample,
   },
   search_gate::SearchGate,
   stats::StatsStore,
   utils::host,
};

const MAX_REQUEST: usize = 16 * 1024;
const MAX_RESPONSE: usize = 16 * 1024 * 1024;
const MAX_IN_FLIGHT: usize = 4;
const HEARTBEAT: Duration = Duration::from_secs(20);
const PONG_LIMIT: Duration = Duration::from_secs(60);
const WRITE_LIMIT: Duration = Duration::from_secs(10);
/// Minimum payload size (bytes) for RFC 7692 permessage-deflate compression.
const DEFLATE_THRESHOLD: usize = 128;
const WS_GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const DEFLATE_EXTENSION: &str =
   "permessage-deflate; server_no_context_takeover; client_no_context_takeover";
const DEFLATE_TRAILER: [u8; 4] = [0x00, 0x00, 0xFF, 0xFF];
const MAX_CONTROL_PAYLOAD: usize = 125;

type Upgrade = Result<SocketUpgrade, WebSocketUpgradeRejection>;

pub(super) async fn upgrade(
   State(state): State<AppState>,
   uri: Uri,
   headers: HeaderMap,
   ws: Upgrade,
) -> Reply {
   let endpoint = Endpoint {
      passes:     Arc::clone(&state.passes),
      gate:       state.search_gate.clone(),
      admission:  Arc::clone(&state.admission),
      stats:      state.stats.clone(),
      pass_reads: Some(state.pass_reads.clone()),
      origin:     host::current_origin(state.config.url_prefix()),
   };
   endpoint.connect(&uri, &headers, ws, || super::reads().with_state(state))
}

struct Endpoint {
   passes:     Arc<PassStore>,
   gate:       SearchGate,
   admission:  Arc<timing::Admission>,
   stats:      Option<StatsStore>,
   pass_reads: Option<PassReadTracker>,
   origin:     String,
}

impl Endpoint {
   fn connect(
      self,
      uri: &Uri,
      headers: &HeaderMap,
      ws: Upgrade,
      reads: impl FnOnce() -> Router,
   ) -> Reply {
      let access = Access {
         passes:     self.passes,
         gate:       self.gate,
         key:        ApiKeyHash::from_headers(headers),
         pass_reads: self.pass_reads,
      };
      access.check(false)?;
      // An IP grant is ambient browser authority. WebSocket handshakes do
      // not enforce CORS, so reject foreign (including null) origins here.
      let mut origins = headers.get_all(header::ORIGIN).iter();
      if origins
         .next()
         .is_some_and(|origin| origin.as_bytes() != self.origin.as_bytes())
         || origins.next().is_some()
      {
         return Err(Refusal {
            status:      StatusCode::FORBIDDEN,
            code:        "blocked",
            message:     "Cross-origin WebSockets are not allowed.".into(),
            retry_after: None,
         });
      }
      if uri.query().is_some() {
         return Err(Refusal::invalid(
            "Use /api/ws without a query string. Send keys in headers.",
         ));
      }
      let ws = ws.map_err(|_| Refusal::invalid("A WebSocket upgrade is required."))?;
      let client = budget::current_client().ok_or_else(|| Refusal::pass_required(false))?;
      let permit = self
         .admission
         .try_socket()
         .ok_or_else(|| busy("Too many open sockets."))?;
      // Axum's upgrade runs in a fresh task. Restore the trusted client and
      // origin there, and grant the paid tier only for each admitted read.
      // Nothing from the inbound headers or cookies is forwarded.
      let service = reads()
         .layer(middleware::from_fn_with_state(access.clone(), authorize))
         .layer(middleware::from_fn_with_state(
            self.admission,
            timing::admit,
         ))
         .layer(middleware::from_fn_with_state(
            (self.stats, Arc::clone(&access.passes)),
            admin_stats::record_search,
         ));
      let mut response = ws.on_upgrade(move |socket| {
         host::scope(
            self.origin,
            budget::CLIENT.scope(client, async move {
               let _permit = permit;
               serve(socket, service, access).await;
            }),
         )
      });
      import::no_store(response.headers_mut());
      Ok(response)
   }
}

/// Extracted WebSocket upgrade: RFC 7692 `permessage-deflate` over hyper's
/// raw upgraded stream when negotiated, or Axum's `WebSocketUpgrade` otherwise.
pub(super) enum SocketUpgrade {
   Plain(WebSocketUpgrade),
   Deflate {
      accept:     HeaderValue,
      on_upgrade: OnUpgrade,
   },
}

impl SocketUpgrade {
   fn on_upgrade<C, Fut>(self, callback: C) -> Response
   where
      C: FnOnce(Socket) -> Fut + Send + 'static,
      Fut: Future<Output = ()> + Send + 'static,
   {
      match self {
         Self::Plain(ws) => ws
            .read_buffer_size(4096)
            .write_buffer_size(0)
            .max_frame_size(MAX_REQUEST)
            .max_message_size(MAX_REQUEST)
            .on_upgrade(|socket| callback(Socket::Plain(socket))),
         Self::Deflate { accept, on_upgrade } => {
            tokio::spawn(async move {
               let Ok(upgraded) = on_upgrade.await else {
                  return;
               };
               callback(Socket::Deflate(DeflateSocket::new(TokioIo::new(upgraded)))).await;
            });
            Response::builder()
               .status(StatusCode::SWITCHING_PROTOCOLS)
               .header(header::CONNECTION, "upgrade")
               .header(header::UPGRADE, "websocket")
               .header(header::SEC_WEBSOCKET_ACCEPT, accept)
               .header(
                  header::SEC_WEBSOCKET_EXTENSIONS,
                  HeaderValue::from_static(DEFLATE_EXTENSION),
               )
               .body(Body::empty())
               .expect("valid 101 Switching Protocols response")
         },
      }
   }
}

impl<S> FromRequestParts<S> for SocketUpgrade
where
   S: Send + Sync,
{
   type Rejection = WebSocketUpgradeRejection;

   async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
      if parts.version <= Version::HTTP_11
         && parts.method == Method::GET
         && header_contains_token(&parts.headers, header::CONNECTION, "upgrade")
         && header_eq_ci(&parts.headers, header::UPGRADE, "websocket")
         && header_eq_ci(&parts.headers, header::SEC_WEBSOCKET_VERSION, "13")
         && negotiate_permessage_deflate(&parts.headers)
         && let Some(key) = parts.headers.get(header::SEC_WEBSOCKET_KEY)
         && BASE64
            .decode(key.as_bytes().trim_ascii())
            .is_ok_and(|raw| raw.len() == 16)
         && parts.extensions.get::<OnUpgrade>().is_some()
      {
         let accept = accept_header(key.as_bytes());
         if let Some(on_upgrade) = parts.extensions.remove::<OnUpgrade>() {
            return Ok(Self::Deflate { accept, on_upgrade });
         }
      }
      WebSocketUpgrade::from_request_parts(parts, state)
         .await
         .map(Self::Plain)
   }
}

fn header_contains_token(headers: &HeaderMap, name: header::HeaderName, expected: &str) -> bool {
   headers.get_all(name).iter().any(|value| {
      value
         .to_str()
         .ok()
         .is_some_and(|text| {
            text.split(',')
               .any(|token| token.trim().eq_ignore_ascii_case(expected))
         })
   })
}

fn header_eq_ci(headers: &HeaderMap, name: header::HeaderName, expected: &str) -> bool {
   let mut all = headers.get_all(name).iter();
   let Some(first) = all.next() else {
      return false;
   };
   all.next().is_none()
      && first
         .to_str()
         .ok()
         .is_some_and(|text| text.trim().eq_ignore_ascii_case(expected))
}

fn accept_header(key: &[u8]) -> HeaderValue {
   let mut ctx = digest::Context::new(&digest::SHA1_FOR_LEGACY_USE_ONLY);
   ctx.update(key.trim_ascii());
   ctx.update(WS_GUID);
   let encoded = BASE64.encode(ctx.finish().as_ref());
   HeaderValue::from_str(&encoded).expect("base64 SHA-1 accept key is valid ASCII")
}

/// Whether `Sec-WebSocket-Extensions` offers a `permessage-deflate` config we
/// can satisfy statelessly with a 15-bit deflate window.
fn negotiate_permessage_deflate(headers: &HeaderMap) -> bool {
   headers.get_all(header::SEC_WEBSOCKET_EXTENSIONS).iter().any(|value| {
      value.to_str().ok().is_some_and(|raw| {
         raw.split(',').any(valid_deflate_offer)
      })
   })
}

fn valid_deflate_offer(offer: &str) -> bool {
   let mut parts = offer.split(';').map(str::trim).filter(|part| !part.is_empty());
   let Some(name) = parts.next() else {
      return false;
   };
   if !name.eq_ignore_ascii_case("permessage-deflate") {
      return false;
   }
   let mut seen_snc = false;
   let mut seen_cnc = false;
   let mut seen_smw = false;
   let mut seen_cmw = false;
   for param in parts {
      let (key, val) = match param.split_once('=') {
         Some((key, raw_val)) => {
            let trimmed = raw_val.trim();
            let unquoted = trimmed
               .strip_prefix('"')
               .and_then(|s| s.strip_suffix('"'))
               .unwrap_or(trimmed);
            (key.trim(), Some(unquoted))
         },
         None => (param, None),
      };
      if key.eq_ignore_ascii_case("server_no_context_takeover") {
         if seen_snc || val.is_some() {
            return false;
         }
         seen_snc = true;
      } else if key.eq_ignore_ascii_case("client_no_context_takeover") {
         if seen_cnc || val.is_some() {
            return false;
         }
         seen_cnc = true;
      } else if key.eq_ignore_ascii_case("server_max_window_bits") {
         // `miniz_oxide` uses a 15-bit LZ77 window; accept only absent or 15.
         if seen_smw || !matches!(val, None | Some("15")) {
            return false;
         }
         seen_smw = true;
      } else if key.eq_ignore_ascii_case("client_max_window_bits") {
         if seen_cmw {
            return false;
         }
         if let Some(bits) = val
            && !bits.parse::<u8>().is_ok_and(|n| (8..=15).contains(&n))
         {
            return false;
         }
         seen_cmw = true;
      } else {
         return false;
      }
   }
   true
}

#[derive(Clone)]
struct Access {
   passes:     Arc<PassStore>,
   gate:       SearchGate,
   key:        Option<ApiKeyHash>,
   pass_reads: Option<PassReadTracker>,
}

impl Access {
   /// Only the current owner of a live key can receive the same maintenance
   /// approval as `/api/search`. An IP grant (`Ok(None)`) has no key owner.
   fn check(&self, search: bool) -> Checked<Option<(i64, String)>> {
      let owner = self
         .key
         .as_ref()
         .and_then(|key| self.passes.key_owner_with_label(key));
      let policy = self.gate.access(owner.as_ref().map(|(id, _)| *id));
      if policy.api_maintenance {
         return Err(Refusal::api_maintenance());
      }
      if owner.is_none() && !self.passes.whitelisted() {
         let mut error = Refusal::pass_required(self.key.is_some());
         if self.key.is_none() {
            error.message = "A Search Pass API key or whitelisted IP address is required.".into();
         }
         return Err(error);
      }
      if search
         && (policy.mode == SearchGateMode::AdminOnly
            || (policy.mode == SearchGateMode::BrowserMaintenance
               && !policy.maintenance_api_allowed))
      {
         return Err(Refusal::search_maintenance(policy.mode));
      }
      Ok(owner)
   }
}

/// Check after waiting for admission, before even a cache hit, and again
/// before releasing a result if settings changed during a slow request.
async fn authorize(State(access): State<Access>, request: Request, next: Next) -> Reply {
   let op = super::read_op_for_path(request.uri().path()).unwrap_or("ws_read");
   let search = op == "search";
   let owner = access.check(search)?;
   let access_record = access.clone();
   let run = async move {
      let response = budget::SEARCH_PASS.scope(true, next.run(request)).await;
      if let Some(tracker) = &access_record.pass_reads
         && let Some(identity) = access_record.passes.identify_request(None)
      {
         use axum::body::HttpBody as _;
         let bytes = response.body().size_hint().exact().unwrap_or(0);
         let client = budget::current_client();
         tracker.record(ReadSample {
            account_id:     identity.account_id,
            key_label:      &identity.key_label,
            transport:      "ws",
            op,
            outcome:        ReadOutcome::from_status(response.status().as_u16()),
            response_bytes: bytes,
            client_key:     client.as_ref().map(budget::ClientKey::as_str),
         });
      }
      response
   };
   let response = match owner {
      Some((id, label)) => passes::scope_presented_with_label(id, label, run).await,
      None => run.await,
   };
   access.check(search)?;
   Ok(response)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PayloadCompression {
   #[default]
   None,
   Gzip,
   Deflate,
   Zstd,
}

impl PayloadCompression {
   fn parse(raw: Option<&Value>) -> Checked<Self> {
      let Some(value) = raw else {
         return Ok(Self::None);
      };
      let Some(text) = value.as_str() else {
         return Err(Refusal::invalid("compress must be a string."));
      };
      match text {
         "none" => Ok(Self::None),
         "gzip" => Ok(Self::Gzip),
         "deflate" => Ok(Self::Deflate),
         "zstd" => Ok(Self::Zstd),
         _ => Err(Refusal::invalid(
            "compress must be gzip, deflate, zstd, or none.",
         )),
      }
   }

   fn encode(self, payload: &[u8]) -> Option<Vec<u8>> {
      match self {
         Self::None => None,
         Self::Gzip => {
            let mut encoder =
               GzEncoder::new(Vec::with_capacity(payload.len() / 2), Compression::default());
            encoder.write_all(payload).ok()?;
            encoder.finish().ok()
         },
         Self::Deflate => {
            let mut encoder = DeflateEncoder::new(
               Vec::with_capacity(payload.len() / 2),
               Compression::default(),
            );
            encoder.write_all(payload).ok()?;
            encoder.finish().ok()
         },
         Self::Zstd => zstd::stream::encode_all(payload, 3).ok(),
      }
   }
}

#[derive(Deserialize)]
struct Call {
   request_id: Option<String>,
   // Validate parameters separately so a type error still gets a correlated
   // answer, e.g. when a client sends a JSON number instead of an id string.
   #[serde(flatten)]
   params:     BTreeMap<String, Value>,
}

impl Call {
   /// Search operations carry a server-set endpoint marker for telemetry and
   /// socket-concurrency 429 logging. Only `/api/search` is gated by search
   /// maintenance and search quotas.
   fn search_endpoint(&self) -> Option<SearchEndpoint> {
      match self.params.get("op")?.as_str()? {
         "search" => Some(SearchEndpoint::WebSocket),
         "community_search" => Some(SearchEndpoint::CommunityWebSocket),
         _ => None,
      }
   }

   fn string(&self, name: &str) -> Checked<&str> {
      self
         .params
         .get(name)
         .and_then(Value::as_str)
         .ok_or_else(|| Refusal::invalid(format!("{name} must be a string.")))
   }

   fn compression(&self) -> Checked<PayloadCompression> {
      PayloadCompression::parse(self.params.get("compress"))
   }

   /// Substitute only validated single segments into a server-owned path.
   /// Query values are encoded independently, including opaque cursors.
   fn request(&self) -> Checked<Request> {
      let op = self.string("op")?;
      // Allow `user_id` on `user_lists` / `list_memberships` and `list_id`
      // as an alias for `id` on list ops.
      let effective_op = match op {
         "user_lists" if self.params.contains_key("user_id") => "user_lists_by_id",
         "list_memberships" if self.params.contains_key("user_id") => "list_memberships_by_id",
         other => other,
      };
      let (_, template) = api_read_paths()
         .find(|&(name, _)| name == effective_op)
         .ok_or_else(|| Refusal::invalid("Unknown op. See /api#websocket for supported reads."))?;
      let use_list_id = matches!(
         effective_op,
         "list_by_id" | "list_members" | "list_tweets"
      ) && !self.params.contains_key("id")
         && self.params.contains_key("list_id");
      let use_user_id = matches!(
         effective_op,
         "user_lists_by_id" | "list_memberships_by_id"
      ) && !self.params.contains_key("id")
         && self.params.contains_key("user_id");
      let mut path = if template.contains("{id}") {
         let raw_id = if use_list_id {
            self.string("list_id")?
         } else if use_user_id {
            self.string("user_id")?
         } else {
            self.string("id")?
         };
         template.replace("{id}", numeric_id(raw_id, "a numeric")?)
      } else {
         template.to_owned()
      };
      if path.contains("{username}") {
         let name = handle(self.string("username")?)?;
         // Keep this handle distinct from the static /api/users/id/{id} prefix.
         path = path.replace("{username}", if name == "id" { "@id" } else { name });
      }
      if path.contains("{slug}") {
         let slug = super::validate_slug(self.string("slug")?)?;
         path = path.replace("{slug}", slug);
      }
      if path.contains("{tab}") {
         path = path.replace("{tab}", &super::topics::tab(self.string("tab")?)?);
      }
      if path.contains("{section}") {
         let section = super::topics::section(self.string("section")?)?;
         path = path.replace("{section}", section.slug);
      }
      let mut query = form_urlencoded::Serializer::new(String::new());
      for (name, value) in &self.params {
         match (name.as_str(), value) {
            ("op" | "id" | "username" | "tab" | "section" | "compress", Value::String(_)) => {
               continue;
            },
            ("list_id", Value::String(_)) if use_list_id => continue,
            ("user_id", Value::String(_)) if use_user_id => continue,
            ("slug", Value::String(_)) if template.contains("{slug}") => continue,
            (_, Value::String(text)) => query.append_pair(name, text),
            ("count", Value::Number(count)) if count.is_u64() => {
               query.append_pair(name, &count.to_string())
            },
            ("ids", Value::Array(ids)) if op == "tweets" => {
               let ids = ids
                  .iter()
                  .map(|id| {
                     let id = id
                        .as_str()
                        .ok_or_else(|| Refusal::invalid("Post ids must be strings."))?;
                     numeric_id(id, "a post")
                  })
                  .collect::<Checked<Vec<_>>>()?;
               query.append_pair(name, &ids.join(","))
            },
            _ => return Err(Refusal::invalid("Expected a string parameter.")),
         };
      }
      let query = query.finish();
      if !query.is_empty() {
         path.push('?');
         path.push_str(&query);
      }
      let mut request = Request::builder().uri(path);
      if let Some(endpoint) = self.search_endpoint() {
         request = request.extension(endpoint);
      }
      request
         .body(Body::empty())
         .map_err(|_| Refusal::invalid("Invalid request parameters."))
   }
}

#[derive(Serialize)]
struct Answer<'a> {
   #[serde(skip_serializing_if = "Option::is_none")]
   request_id:  Option<&'a str>,
   status:      u16,
   #[serde(skip_serializing_if = "Option::is_none")]
   retry_after: Option<u64>,
   body:        &'a RawValue,
}

enum Outgoing {
   Text(String),
   /// Already compressed at the application layer (`"compress"`), so RFC 7692
   /// `permessage-deflate` must leave `RSV1=0`.
   CompressedBinary(Bytes),
   Ping(Bytes),
   Pong(Bytes),
   Close(u16, &'static str),
}

enum Incoming {
   Text(String),
   Binary,
   Ping(Bytes),
   Pong,
   Close(Option<u16>),
}

/// Nest the existing JSON (including raw search) without decoding and
/// rebuilding a potentially large object tree.
async fn answer(
   request_id: Option<&str>,
   response: Response,
   compress: PayloadCompression,
) -> Outgoing {
   let (parts, stream) = response.into_parts();
   let retry_after = parts
      .headers
      .get(header::RETRY_AFTER)
      .and_then(|value| value.to_str().ok()?.parse().ok());
   let bytes = to_bytes(stream, MAX_RESPONSE).await.ok();
   let Some(body) = bytes
      .as_deref()
      .and_then(|data| serde_json::from_slice::<&RawValue>(data).ok())
   else {
      return Outgoing::Close(close_code::ERROR, "Could not encode the response.");
   };
   let answer = Answer {
      request_id,
      status: parts.status.as_u16(),
      retry_after,
      body,
   };
   let json = serde_json::to_string(&answer).expect("validated JSON response");
   if let Some(packed) = compress.encode(json.as_bytes()) {
      Outgoing::CompressedBinary(Bytes::from(packed))
   } else {
      Outgoing::Text(json)
   }
}

async fn dispatch(service: Router, call: Call) -> Outgoing {
   let compress = match call.compression() {
      Ok(compress) => compress,
      Err(error) => {
         return answer(
            call.request_id.as_deref(),
            error.into_response(),
            PayloadCompression::None,
         )
         .await;
      },
   };
   let response = match call.request() {
      Ok(request) => service.oneshot(request).await.expect("infallible router"),
      Err(error) => error.into_response(),
   };
   answer(call.request_id.as_deref(), response, compress).await
}

fn busy(message: &'static str) -> Refusal {
   Refusal {
      status:      StatusCode::TOO_MANY_REQUESTS,
      code:        "rate_limited",
      message:     message.into(),
      retry_after: Some((1, Throttle::Socket)),
   }
}

/// Unified socket transport supporting both plain Axum WebSockets and RFC 7692
/// `permessage-deflate` connections.
enum Socket {
   Plain(WebSocket),
   Deflate(DeflateSocket),
}

impl Socket {
   const fn auto_pongs(&self) -> bool {
      matches!(self, Self::Plain(_))
   }

   async fn recv(&mut self) -> Option<Result<Incoming, CloseReason>> {
      match self {
         Self::Plain(ws) => match ws.recv().await {
            Some(Ok(Message::Text(text))) => Some(Ok(Incoming::Text(text.to_string()))),
            Some(Ok(Message::Binary(_))) => Some(Ok(Incoming::Binary)),
            Some(Ok(Message::Ping(payload))) => Some(Ok(Incoming::Ping(payload))),
            Some(Ok(Message::Pong(_))) => Some(Ok(Incoming::Pong)),
            Some(Ok(Message::Close(_))) => Some(Ok(Incoming::Close(None))),
            Some(Err(_)) | None => None,
         },
         Self::Deflate(ds) => ds.recv().await,
      }
   }

   async fn send(&mut self, outgoing: Outgoing) -> bool {
      match self {
         Self::Plain(ws) => {
            let msg = match outgoing {
               Outgoing::Text(text) => Message::Text(text.into()),
               Outgoing::CompressedBinary(bytes) => Message::Binary(bytes),
               Outgoing::Ping(bytes) => Message::Ping(bytes),
               Outgoing::Pong(bytes) => Message::Pong(bytes),
               Outgoing::Close(code, reason) => Message::Close(Some(CloseFrame {
                  code,
                  reason: reason.into(),
               })),
            };
            ws.send(msg).await.is_ok()
         },
         Self::Deflate(ds) => ds.send(outgoing).await.is_ok(),
      }
   }

   async fn flush(&mut self) {
      match self {
         Self::Plain(ws) => {
            let _ = ws.flush().await;
         },
         Self::Deflate(ds) => {
            let _ = ds.stream.flush().await;
         },
      }
   }
}

#[derive(Clone, Copy, Debug)]
struct CloseReason {
   code:   u16,
   reason: &'static str,
}

struct Fragment {
   opcode:     u8,
   compressed: bool,
   data:       Vec<u8>,
}

struct RawFrame {
   fin:     bool,
   rsv1:    bool,
   opcode:  u8,
   payload: Vec<u8>,
}

enum PopFrame {
   Frame(RawFrame),
   NeedMore,
   Close(CloseReason),
}

struct DeflateSocket {
   stream:   TokioIo<Upgraded>,
   read_buf: BytesMut,
   fragment: Option<Fragment>,
}

impl DeflateSocket {
   fn new(stream: TokioIo<Upgraded>) -> Self {
      Self {
         stream,
         read_buf: BytesMut::with_capacity(8192),
         fragment: None,
      }
   }

   /// Cancellation-safe read: only `read_buf` is awaited, never partial frame
   /// slicing across awaits, so `tokio::select!` cannot lose buffered bytes.
   async fn recv(&mut self) -> Option<Result<Incoming, CloseReason>> {
      loop {
         match self.try_pop_frame() {
            PopFrame::Frame(frame) => match self.handle_frame(frame) {
               Ok(Some(incoming)) => return Some(Ok(incoming)),
               Ok(None) => continue,
               Err(reason) => return Some(Err(reason)),
            },
            PopFrame::Close(reason) => return Some(Err(reason)),
            PopFrame::NeedMore => {
               if self.read_buf.len() > MAX_REQUEST + 16 {
                  return Some(Err(CloseReason {
                     code:   close_code::SIZE,
                     reason: "Frame too large",
                  }));
               }
               match self.stream.read_buf(&mut self.read_buf).await {
                  Ok(0) | Err(_) => return None,
                  Ok(_) => continue,
               }
            },
         }
      }
   }

   fn try_pop_frame(&mut self) -> PopFrame {
      let buf = &self.read_buf[..];
      if buf.len() < 2 {
         return PopFrame::NeedMore;
      }
      let b0 = buf[0];
      let b1 = buf[1];
      let fin = (b0 & 0x80) != 0;
      let rsv1 = (b0 & 0x40) != 0;
      let rsv2_3 = (b0 & 0x30) != 0;
      let opcode = b0 & 0x0F;
      let masked = (b1 & 0x80) != 0;
      let len7 = b1 & 0x7F;
      if rsv2_3 || !masked {
         return PopFrame::Close(CloseReason {
            code:   close_code::PROTOCOL,
            reason: "Protocol error",
         });
      }
      let (payload_len, mut pos) = match len7 {
         0..=125 => (usize::from(len7), 2_usize),
         126 => {
            if buf.len() < 4 {
               return PopFrame::NeedMore;
            }
            let len = u16::from_be_bytes([buf[2], buf[3]]);
            if len < 126 {
               return PopFrame::Close(CloseReason {
                  code:   close_code::PROTOCOL,
                  reason: "Non-minimal length",
               });
            }
            (usize::from(len), 4)
         },
         127 => {
            if buf.len() < 10 {
               return PopFrame::NeedMore;
            }
            let raw = u64::from_be_bytes([
               buf[2], buf[3], buf[4], buf[5], buf[6], buf[7], buf[8], buf[9],
            ]);
            if (raw >> 63) != 0 || raw < 65_536 {
               return PopFrame::Close(CloseReason {
                  code:   close_code::PROTOCOL,
                  reason: "Invalid extended length",
               });
            }
            if raw > MAX_REQUEST as u64 {
               return PopFrame::Close(CloseReason {
                  code:   close_code::SIZE,
                  reason: "Frame too large",
               });
            }
            (usize::try_from(raw).unwrap_or(usize::MAX), 10)
         },
         _ => unreachable!(),
      };
      if payload_len > MAX_REQUEST {
         return PopFrame::Close(CloseReason {
            code:   close_code::SIZE,
            reason: "Frame too large",
         });
      }
      let is_control = (opcode & 0x08) != 0;
      if is_control && (!fin || rsv1 || payload_len > MAX_CONTROL_PAYLOAD) {
         return PopFrame::Close(CloseReason {
            code:   close_code::PROTOCOL,
            reason: "Invalid control frame",
         });
      }
      if buf.len() < pos + 4 + payload_len {
         return PopFrame::NeedMore;
      }
      let mask = [buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]];
      pos += 4;
      let mut payload = buf[pos..pos + payload_len].to_vec();
      for (idx, byte) in payload.iter_mut().enumerate() {
         *byte ^= mask[idx & 3];
      }
      self.read_buf.advance(pos + payload_len);
      PopFrame::Frame(RawFrame {
         fin,
         rsv1,
         opcode,
         payload,
      })
   }

   fn handle_frame(&mut self, frame: RawFrame) -> Result<Option<Incoming>, CloseReason> {
      match frame.opcode {
         0x08 => {
            let code = validate_close_payload(&frame.payload)?;
            Ok(Some(Incoming::Close(code)))
         },
         0x09 => Ok(Some(Incoming::Ping(Bytes::from(frame.payload)))),
         0x0A => Ok(Some(Incoming::Pong)),
         0x01 | 0x02 => {
            if self.fragment.is_some() {
               return Err(CloseReason {
                  code:   close_code::PROTOCOL,
                  reason: "Unexpected data frame mid-message",
               });
            }
            if frame.fin {
               self.finish_data(frame.opcode, frame.rsv1, frame.payload)
                  .map(Some)
            } else {
               self.fragment = Some(Fragment {
                  opcode:     frame.opcode,
                  compressed: frame.rsv1,
                  data:       frame.payload,
               });
               Ok(None)
            }
         },
         0x00 => {
            if frame.rsv1 {
               return Err(CloseReason {
                  code:   close_code::PROTOCOL,
                  reason: "RSV1 on continuation frame",
               });
            }
            let Some(mut frag) = self.fragment.take() else {
               return Err(CloseReason {
                  code:   close_code::PROTOCOL,
                  reason: "Unexpected continuation frame",
               });
            };
            if frag.data.len() + frame.payload.len() > MAX_REQUEST {
               return Err(CloseReason {
                  code:   close_code::SIZE,
                  reason: "Message too large",
               });
            }
            frag.data.extend_from_slice(&frame.payload);
            if frame.fin {
               self.finish_data(frag.opcode, frag.compressed, frag.data)
                  .map(Some)
            } else {
               self.fragment = Some(frag);
               Ok(None)
            }
         },
         _ => Err(CloseReason {
            code:   close_code::PROTOCOL,
            reason: "Unsupported opcode",
         }),
      }
   }

   fn finish_data(
      &self,
      opcode: u8,
      compressed: bool,
      payload: Vec<u8>,
   ) -> Result<Incoming, CloseReason> {
      let data = if compressed {
         inflate_permessage(&payload, MAX_REQUEST)?
      } else {
         payload
      };
      if opcode == 0x02 {
         return Ok(Incoming::Binary);
      }
      String::from_utf8(data)
         .map(Incoming::Text)
         .map_err(|_| CloseReason {
            code:   close_code::INVALID,
            reason: "Invalid UTF-8",
         })
   }

   async fn send(&mut self, outgoing: Outgoing) -> std::io::Result<()> {
      match outgoing {
         Outgoing::Text(text) => {
            let plain = text.as_bytes();
            if plain.len() >= DEFLATE_THRESHOLD
               && let Some(packed) = deflate_permessage(plain)
               && packed.len() < plain.len()
            {
               return self.write_frame(0x01, true, &packed).await;
            }
            self.write_frame(0x01, false, plain).await
         },
         Outgoing::CompressedBinary(bytes) => self.write_frame(0x02, false, &bytes).await,
         Outgoing::Ping(bytes) => self.write_frame(0x09, false, &bytes).await,
         Outgoing::Pong(bytes) => self.write_frame(0x0A, false, &bytes).await,
         Outgoing::Close(code, reason) => {
            let mut payload = Vec::with_capacity(2 + reason.len());
            payload.extend_from_slice(&code.to_be_bytes());
            payload.extend_from_slice(reason.as_bytes());
            self.write_frame(0x08, false, &payload).await
         },
      }
   }

   async fn write_frame(&mut self, opcode: u8, rsv1: bool, payload: &[u8]) -> std::io::Result<()> {
      let mut header = [0_u8; 10];
      header[0] = 0x80 | (u8::from(rsv1) << 6) | (opcode & 0x0F);
      let hdr_len = if payload.len() <= 125 {
         header[1] = u8::try_from(payload.len()).unwrap_or(125);
         2
      } else if payload.len() <= usize::from(u16::MAX) {
         header[1] = 126;
         let len = u16::try_from(payload.len()).unwrap_or(u16::MAX).to_be_bytes();
         header[2..4].copy_from_slice(&len);
         4
      } else {
         header[1] = 127;
         let len = u64::try_from(payload.len()).unwrap_or(u64::MAX).to_be_bytes();
         header[2..10].copy_from_slice(&len);
         10
      };
      self.stream.write_all(&header[..hdr_len]).await?;
      if !payload.is_empty() {
         self.stream.write_all(payload).await?;
      }
      self.stream.flush().await
   }
}

fn validate_close_payload(payload: &[u8]) -> Result<Option<u16>, CloseReason> {
   if payload.is_empty() {
      return Ok(None);
   }
   if payload.len() == 1 {
      return Err(CloseReason {
         code:   close_code::PROTOCOL,
         reason: "Truncated close frame",
      });
   }
   let code = u16::from_be_bytes([payload[0], payload[1]]);
   let valid_code = (1000..=4999).contains(&code)
      && !matches!(code, 1004 | 1005 | 1006 | 1015 | 1016..=2999);
   if !valid_code || str::from_utf8(&payload[2..]).is_err() {
      return Err(CloseReason {
         code:   close_code::PROTOCOL,
         reason: "Invalid close payload",
      });
   }
   Ok(Some(code))
}

/// Compress one message per RFC 7692 (`FlushCompress::Sync` and strip trailing
/// `0x00 0x00 0xFF 0xFF`).
fn deflate_permessage(plain: &[u8]) -> Option<Vec<u8>> {
   let mut compressor = Compress::new(Compression::default(), false);
   let mut out = Vec::with_capacity((plain.len() / 2).max(64));
   let mut offset = 0;
   while offset < plain.len() {
      if out.capacity() - out.len() < 64 {
         out.reserve(plain.len() - offset + 64);
      }
      let before_in = compressor.total_in();
      let status = compressor
         .compress_vec(&plain[offset..], &mut out, FlushCompress::None)
         .ok()?;
      offset += usize::try_from(compressor.total_in() - before_in).unwrap_or(0);
      if status == FlateStatus::BufError && out.len() == out.capacity() {
         out.reserve(1024);
      }
   }
   loop {
      if out.capacity() - out.len() < 64 {
         out.reserve(256);
      }
      let before_out = compressor.total_out();
      let status = compressor
         .compress_vec(&[], &mut out, FlushCompress::Sync)
         .ok()?;
      let produced = compressor.total_out() - before_out;
      if produced == 0 && out.ends_with(&DEFLATE_TRAILER) {
         break;
      }
      if status == FlateStatus::Ok && out.len() < out.capacity() && out.ends_with(&DEFLATE_TRAILER) {
         break;
      }
      out.reserve(256);
   }
   if out.ends_with(&DEFLATE_TRAILER) {
      out.truncate(out.len() - DEFLATE_TRAILER.len());
      Some(out)
   } else {
      None
   }
}

/// Decompress one RFC 7692 `permessage-deflate` message up to `limit` bytes.
fn inflate_permessage(compressed: &[u8], limit: usize) -> Result<Vec<u8>, CloseReason> {
   let mut input = Vec::with_capacity(compressed.len() + DEFLATE_TRAILER.len());
   input.extend_from_slice(compressed);
   input.extend_from_slice(&DEFLATE_TRAILER);

   let mut decompressor = Decompress::new(false);
   let mut out = Vec::with_capacity((compressed.len() * 3).clamp(64, limit));
   let mut offset = 0;
   loop {
      if out.len() > limit {
         return Err(CloseReason {
            code:   close_code::SIZE,
            reason: "Decompressed message too large",
         });
      }
      if out.capacity() == out.len() {
         let room = (limit + 1).saturating_sub(out.len());
         if room == 0 {
            return Err(CloseReason {
               code:   close_code::SIZE,
               reason: "Decompressed message too large",
            });
         }
         out.reserve(room.min(4096));
      }
      let before_in = decompressor.total_in();
      let before_out = decompressor.total_out();
      let flush = if offset < input.len() {
         FlushDecompress::None
      } else {
         FlushDecompress::Sync
      };
      let status = decompressor
         .decompress_vec(&input[offset..], &mut out, flush)
         .map_err(|_| CloseReason {
            code:   close_code::INVALID,
            reason: "Invalid compressed payload",
         })?;
      offset += usize::try_from(decompressor.total_in() - before_in).unwrap_or(0);
      if out.len() > limit {
         return Err(CloseReason {
            code:   close_code::SIZE,
            reason: "Decompressed message too large",
         });
      }
      if status == FlateStatus::StreamEnd {
         break;
      }
      if offset >= input.len()
         && decompressor.total_out() == before_out
         && out.len() < out.capacity()
      {
         break;
      }
   }
   Ok(out)
}

async fn serve(mut socket: Socket, service: Router, access: Access) {
   let mut pending = FuturesUnordered::new();
   let mut last_pong = Instant::now();
   let mut ticks = interval_at(last_pong + HEARTBEAT, HEARTBEAT);
   ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
   loop {
      // Poll work alongside control frames so a slow read never suppresses
      // heartbeats. Dropping this set on disconnect cancels all pending work.
      let outgoing = tokio::select! {
         () = sleep_until(last_pong + PONG_LIMIT) => Outgoing::Close(close_code::AWAY, "Pong timeout"),
         _ = ticks.tick() => {
            if let Err(error) = access.check(false) {
               if error.code == "maintenance" {
                  Outgoing::Close(close_code::AGAIN, "API maintenance")
               } else {
                  Outgoing::Close(close_code::POLICY, "Search Pass required")
               }
            } else {
               Outgoing::Ping(Bytes::new())
            }
         },
         Some(response) = pending.next(), if !pending.is_empty() => response,
         incoming = socket.recv() => match incoming {
            Some(Ok(Incoming::Pong)) => {
               last_pong = Instant::now();
               continue;
            },
            Some(Ok(Incoming::Ping(payload))) => {
               if socket.auto_pongs() {
                  continue;
               }
               Outgoing::Pong(payload)
            },
            Some(Ok(Incoming::Text(text))) => {
               match serde_json::from_str::<Call>(&text) {
                  Ok(call) if pending.len() < MAX_IN_FLIGHT => {
                     pending.push(dispatch(service.clone(), call));
                     continue;
                  },
                  Ok(call) => {
                     let error = busy("Wait for an outstanding request to finish.");
                     // No internal GET is dispatched, so the middleware
                     // cannot observe this refusal. Count only search frames.
                     if let Some(endpoint) = call.search_endpoint() {
                        access.passes.record_other_429(endpoint, Throttle::Socket, Some(1));
                     }
                     answer(call.request_id.as_deref(), error.into_response(), PayloadCompression::None).await
                  },
                  Err(_) => {
                     let error = Refusal::invalid("Send a JSON object with an op and optional string request_id.");
                     answer(None, error.into_response(), PayloadCompression::None).await
                  },
               }
            },
            Some(Ok(Incoming::Binary)) => {
               answer(
                  None,
                  Refusal::invalid("Use JSON text frames.").into_response(),
                  PayloadCompression::None,
               )
               .await
            },
            Some(Ok(Incoming::Close(code))) => {
               if !socket.auto_pongs() {
                  let _ = timeout(
                     WRITE_LIMIT,
                     socket.send(Outgoing::Close(code.unwrap_or(close_code::NORMAL), "")),
                  )
                  .await;
               }
               let _ = timeout(WRITE_LIMIT, socket.flush()).await;
               break;
            },
            Some(Err(CloseReason { code, reason })) => Outgoing::Close(code, reason),
            None => break,
         },
      };
      let closing = matches!(outgoing, Outgoing::Close(..));
      if !matches!(timeout(WRITE_LIMIT, socket.send(outgoing)).await, Ok(true)) || closing {
         break;
      }
   }
}

#[cfg(test)] mod tests;
