//! Request/response WebSockets for Search Pass clients. A frame can select
//! a registered JSON read, never an arbitrary URL, method, header or
//! credential.

use std::{
   collections::BTreeMap,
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
      StatusCode,
      Uri,
      header,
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
use futures_util::{
   SinkExt as _,
   StreamExt as _,
   stream::FuturesUnordered,
};
use serde::{
   Deserialize,
   Serialize,
};
use serde_json::{
   Value,
   value::RawValue,
};
use tokio::time::{
   Instant,
   MissedTickBehavior,
   interval_at,
   sleep_until,
   timeout,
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

type Upgrade = Result<WebSocketUpgrade, WebSocketUpgradeRejection>;

pub(super) async fn upgrade(
   State(state): State<AppState>,
   uri: Uri,
   headers: HeaderMap,
   ws: Upgrade,
) -> Reply {
   let endpoint = Endpoint {
      passes:    Arc::clone(&state.passes),
      gate:      state.search_gate.clone(),
      admission: Arc::clone(&state.admission),
      stats:     state.stats.clone(),
      origin:    host::current_origin(state.config.url_prefix()),
   };
   endpoint.connect(&uri, &headers, ws, || super::reads().with_state(state))
}

struct Endpoint {
   passes:    Arc<PassStore>,
   gate:      SearchGate,
   admission: Arc<timing::Admission>,
   stats:     Option<StatsStore>,
   origin:    String,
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
         passes: self.passes,
         gate:   self.gate,
         key:    ApiKeyHash::from_headers(headers),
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
      let mut response = ws
         .read_buffer_size(4096)
         .write_buffer_size(0)
         .max_frame_size(MAX_REQUEST)
         .max_message_size(MAX_REQUEST)
         .on_upgrade(move |socket| {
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

#[derive(Clone)]
struct Access {
   passes: Arc<PassStore>,
   gate:   SearchGate,
   key:    Option<ApiKeyHash>,
}

impl Access {
   /// Only the current owner of a live key can receive the same maintenance
   /// approval as `/api/search`. An IP grant (`Ok(None)`) has no key owner.
   fn check(&self, search: bool) -> Checked<Option<i64>> {
      let owner = self.key.as_ref().and_then(|key| self.passes.key_owner(key));
      let policy = self.gate.access(owner);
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
   let search = request.uri().path() == "/api/search";
   let owner = access.check(search)?;
   let read = budget::SEARCH_PASS.scope(true, next.run(request));
   let response = match owner {
      Some(id) => passes::scope_presented(id, read).await,
      None => read.await,
   };
   access.check(search)?;
   Ok(response)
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

   /// Substitute only validated single segments into a server-owned path.
   /// Query values are encoded independently, including opaque cursors.
   fn request(&self) -> Checked<Request> {
      let op = self.string("op")?;
      let (_, template) = api_read_paths()
         .find(|&(name, _)| name == op)
         .ok_or_else(|| Refusal::invalid("Unknown op. See /api#websocket for supported reads."))?;
      let mut path = if template.contains("{id}") {
         template.replace("{id}", numeric_id(self.string("id")?, "a numeric")?)
      } else if template.contains("{username}") {
         let name = handle(self.string("username")?)?;
         // Keep this handle distinct from the static /api/users/id/{id} prefix.
         template.replace("{username}", if name == "id" { "@id" } else { name })
      } else if template.contains("{tab}") {
         template.replace("{tab}", &super::topics::tab(self.string("tab")?)?)
      } else if template.contains("{section}") {
         let section = super::topics::section(self.string("section")?)?;
         template.replace("{section}", section.slug)
      } else {
         template.to_owned()
      };
      let mut query = form_urlencoded::Serializer::new(String::new());
      for (name, value) in &self.params {
         match (name.as_str(), value) {
            ("op" | "id" | "username" | "tab" | "section", Value::String(_)) => continue,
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

/// Nest the existing JSON (including raw search) without decoding and
/// rebuilding a potentially large object tree.
async fn answer(request_id: Option<&str>, response: Response) -> Message {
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
      return close(close_code::ERROR, "Could not encode the response.");
   };
   let answer = Answer {
      request_id,
      status: parts.status.as_u16(),
      retry_after,
      body,
   };
   Message::text(serde_json::to_string(&answer).expect("validated JSON response"))
}

async fn dispatch(service: Router, call: Call) -> Message {
   let response = match call.request() {
      Ok(request) => service.oneshot(request).await.expect("infallible router"),
      Err(error) => error.into_response(),
   };
   answer(call.request_id.as_deref(), response).await
}

fn busy(message: &'static str) -> Refusal {
   Refusal {
      status:      StatusCode::TOO_MANY_REQUESTS,
      code:        "rate_limited",
      message:     message.into(),
      retry_after: Some((1, Throttle::Socket)),
   }
}

fn close(code: u16, reason: &'static str) -> Message {
   Message::Close(Some(CloseFrame {
      code,
      reason: reason.into(),
   }))
}

async fn serve(mut socket: WebSocket, service: Router, access: Access) {
   let mut pending = FuturesUnordered::new();
   let mut last_pong = Instant::now();
   let mut ticks = interval_at(last_pong + HEARTBEAT, HEARTBEAT);
   ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
   loop {
      // Poll work alongside control frames so a slow read never suppresses
      // heartbeats. Dropping this set on disconnect cancels all pending work.
      let outgoing = tokio::select! {
         () = sleep_until(last_pong + PONG_LIMIT) => close(close_code::AWAY, "Pong timeout"),
         _ = ticks.tick() => {
            if let Err(error) = access.check(false) {
               if error.code == "maintenance" {
                  close(close_code::AGAIN, "API maintenance")
               } else {
                  close(close_code::POLICY, "Search Pass required")
               }
            } else {
               Message::Ping(Bytes::new())
            }
         },
         Some(response) = pending.next(), if !pending.is_empty() => response,
         incoming = socket.recv() => match incoming {
            Some(Ok(Message::Pong(_))) => {
               last_pong = Instant::now();
               continue;
            },
            // Tungstenite automatically responds to control pings.
            Some(Ok(Message::Ping(_))) => continue,
            Some(Ok(Message::Text(text))) => {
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
                     answer(call.request_id.as_deref(), error.into_response()).await
                  },
                  Err(_) => {
                     let error = Refusal::invalid("Send a JSON object with an op and optional string request_id.");
                     answer(None, error.into_response()).await
                  },
               }
            },
            Some(Ok(Message::Binary(_))) => {
               answer(None, Refusal::invalid("Use JSON text frames.").into_response()).await
            },
            Some(Ok(Message::Close(_))) => {
               // Tungstenite queued the peer's close acknowledgement.
               let _ = timeout(WRITE_LIMIT, socket.flush()).await;
               break;
            },
            Some(Err(_)) | None => break,
         },
      };
      let closing = matches!(outgoing, Message::Close(_));
      if !matches!(
         timeout(WRITE_LIMIT, socket.send(outgoing)).await,
         Ok(Ok(()))
      ) || closing
      {
         break;
      }
   }
}

#[cfg(test)] mod tests;
