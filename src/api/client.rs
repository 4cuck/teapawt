use std::{
   borrow::Cow,
   collections::HashMap,
   fmt,
   iter,
   result::Result as StdResult,
   sync::{
      Arc,
      Mutex as StdMutex,
      atomic::{
         AtomicU64,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use axum::http::header;
use bytes::Bytes;
use serde::{
   Deserialize,
   de::DeserializeOwned,
};
use tokio::{
   sync::{
      Semaphore,
      watch,
   },
   time::{
      interval,
      sleep,
      timeout,
   },
};

use super::{
   ProxyPool,
   SessionLease,
   SessionPool,
   SuspensionProbe,
   TidClient,
   android,
   budget::{
      self,
      ClientBudget,
   },
   cookies::Jar,
   endpoints,
   exit_limits,
   http::{
      Egress,
      HttpClient,
      ProxyConfig,
      Purpose,
   },
   latency::Latency,
   log_events::{
      self,
      Event,
   },
   methods::{
      RequestMethods,
      Verb,
   },
   operations::Operations,
   parser,
   timeline_route::TimelineRoutes,
   timezone::Timezones,
};
use crate::{
   accounts::AccountStore,
   api::{
      cookies::EditorCookie,
      schema::{
         AboutAccountData,
         ApiError,
         AudioSpace,
         AudioSpaceData,
         SidebarUserRecommendationsData,
         AudioSpaceMetadata,
         AudioSpaceParticipant,
         BroadcastMetadata,
         BroadcastQueryData,
         BroadcastsData,
         ConversationData,
         EditHistoryData,
         GqlResponse,
         ListByIdData,
         ListBySlugData,
         ListMembersData,
         UserListsData,
         ListTimelineData,
         LiveStreamStatus,
         ProfileSpotlightsData,
         RetweetersData,
         SearchTimelineData,
         TweetData,
         TweetResultsByRestIdsData,
         UserResultData,
         UserTimelineData,
      },
   },
   config::Config,
   error::{
      Error,
      Result,
      TwitterError,
   },
   pressure::Pressure,
   residential_proxies::{
      ResidentialProxies,
      SearchOutcome,
      classify_http_fault,
      classify_transport_fault,
   },
   types::{
      ANDROID_PREFIX,
      AccountContext,
      Article,
      CardKind,
      Conversation,
      EditHistory,
      List,
      POST_PREFIX,
      PaginatedResult,
      PhotoRail,
      Profile,
      SessionKind,
      Timeline,
      Translation,
      Tweet,
      User,
      is_app_call,
      is_community_op,
      is_list_op,
      is_suspended_closed_profile_op,
      key_for,
      operation_name,
   },
   utils::formatters,
};

/// True when the 429 carries X's account window rather than a bare edge page.
fn account_rate_window(headers: &axum::http::HeaderMap) -> bool {
   headers.get("x-rate-limit-remaining").is_some()
      || headers
         .get(header::CONTENT_TYPE)
         .and_then(|value| value.to_str().ok())
         .is_some_and(|value| value.to_ascii_lowercase().contains("json"))
}

/// Empty or HTML 429 with no account window. Those are the proxy IP, and
/// retrying more cookies on that same path only burns the pool.
fn ip_throttle(body: &str, account_window: bool) -> bool {
   if account_window {
      return false;
   }
   let body = body.trim_start();
   body.is_empty() || body.starts_with('<')
}

/// Count an answer that asks its client to hold back, and say what it asked
/// once a minute.
///
/// X's web client obeys a `backoff-policy` header on any answer: `backoff`
/// holds every call to that host for up to ten seconds, `serial-duration`
/// has them go one at a time for up to ten minutes, `serial-delay` apart.
/// It is the only thing in the client that slows it down; a 429 it only
/// shows the reader. No answer recorded here has carried one, so nothing
/// obeys it yet. This is how it would be known that X has started to ask.
fn note_backoff_asked(
   headers: &axum::http::HeaderMap,
   status: axum::http::StatusCode,
   endpoint: &str,
) {
   static LAST_SAID: AtomicU64 = AtomicU64::new(0);
   let Some(policy) = headers.get("backoff-policy") else {
      return;
   };
   log_events::note(Event::BackoffAsked);
   let now = time::OffsetDateTime::now_utc()
      .unix_timestamp()
      .unsigned_abs();
   let last = LAST_SAID.load(Ordering::Relaxed);
   if now.saturating_sub(last) >= 60
      && LAST_SAID
         .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
         .is_ok()
   {
      tracing::warn!(
         operation = operation_name(endpoint),
         status = status.as_u16(),
         policy = policy.to_str().unwrap_or("<not text>"),
         "X asked its client to back off, which the web client obeys and this does not yet"
      );
   }
}

/// How long an exit is given to say where it is.
const EXIT_ZONE_TIMEOUT: Duration = Duration::from_secs(15);

/// How long the first call through an exit waits for it to say where it is
/// before it goes out saying the configured zone. A lookup through a healthy
/// proxy answers in well under a second.
const FIRST_ZONE_WAIT: Duration = Duration::from_secs(4);

/// The most that is read of what an exit answers. A zone, or a few fields of
/// JSON around one, is a few hundred bytes.
const EXIT_ZONE_ANSWER: usize = 16 * 1024;

/// What an exit is known by where its time zone is kept: the proxy and the
/// login it is reached with, which for a residential provider names the one
/// session, or the server's own address.
fn exit_name(egress: &Egress) -> String {
   egress.proxy.as_ref().map_or_else(
      || "direct".to_owned(),
      |proxy| {
         format!(
            "{}:{}:{}",
            proxy.host,
            proxy.port,
            proxy.username.as_deref().unwrap_or_default()
         )
      },
   )
}

/// What `lookup` answers when it is asked through `egress`: where that exit
/// is, as the lookup puts it. `None` when it could not be asked in time or
/// answered an error.
async fn what_exit_says(lookups: &HttpClient, lookup: &str, egress: &Egress) -> Option<String> {
   // Asked as a page a person opened, not as a call from x.com.
   let mut page = header::HeaderMap::new();
   if let Some(accept) = super::browser::profile_header(egress.session, "accept")
      && let Ok(accept) = header::HeaderValue::from_str(&accept)
   {
      page.insert(header::ACCEPT, accept);
   }
   page.insert(
      "sec-fetch-dest",
      header::HeaderValue::from_static("document"),
   );
   page.insert(
      "sec-fetch-mode",
      header::HeaderValue::from_static("navigate"),
   );
   let asked = async {
      let response = lookups.get_on(lookup, &page, Some(egress)).await.ok()?;
      if !response.status().is_success() {
         return None;
      }
      let body = response.bytes_limited(EXIT_ZONE_ANSWER).await.ok()?;
      String::from_utf8(body.into()).ok()
   };
   timeout(EXIT_ZONE_TIMEOUT, asked).await.ok().flatten()
}

/// What a refusal says to wait, as X's edge writes it: whole seconds.
fn retry_after(headers: &axum::http::HeaderMap) -> Option<Duration> {
   headers
      .get(header::RETRY_AFTER)?
      .to_str()
      .ok()?
      .trim()
      .parse()
      .ok()
      .map(Duration::from_secs)
}

/// Whether a 429 that carries no account window is the edge's rate limit
/// on a visitor: Cloudflare's "Error 1015, you are being rate limited"
/// page, or any such 429 that says how long to wait. An empty one that says
/// nothing is left to be read as it was.
///
/// It is never X refusing the account ([`exit_limits`]). On 2026-12-16
/// every one of these met with an idle account was that page; the account
/// was answered the same call through three other exits at once, and at
/// once through the same exit when the call left out Cloudflare's clearance
/// cookie.
fn edge_ban(body: &str, waits: Option<Duration>) -> bool {
   waits.is_some() || body.trim_start().starts_with('<')
}

/// A search spends a `SearchTimeline` call and is never served from cache.
const SEARCH_COST: f64 = 2.0;
/// First try plus this many replacements when the account itself is rejected
/// or out of quota. An empty answer gets one other account, since X refuses
/// some accounts an operation it serves to the rest.
const GRAPHQL_REPLACEMENTS: usize = 2;
/// Per-account 429 (JSON / `x-rate-limit-*`). HTML 429s are the WAF and must
/// not walk the pool — that used to zero every cookie for 15 minutes.
const RATE_LIMIT_REPLACEMENTS: usize = 5;
/// How long a call waits for its account's `x-attest-token` to be minted,
/// which is five round trips to X.
const ATTEST_PATIENCE: Duration = Duration::from_secs(8);
/// A token this close to its end is sent while the next one is minted.
/// Matches the Android app's ~41.5m refresh cadence on 60m tokens.
const ATTEST_RENEW_SECS: i64 = 1200;
/// A token this close to its end is not sent: X may read it after it is over.
const ATTEST_MARGIN_SECS: i64 = 15;
/// A token X refuses this soon after it was minted is refused for its key.
const ATTEST_TRIED_SECS: i64 = 600;
/// X's codes for what is wrong with a call or an account and not with a key: a
/// timeout, the sign-in, a suspension, the rate, X itself, the guest token, a
/// lock.
const NOT_THE_KEY: [i64; 10] = [29, 32, 63, 64, 88, 89, 130, 131, BAD_GUEST_TOKEN, 326];
/// How long an account that could not be attested sits a query out.
const ATTEST_REST: Duration = Duration::from_secs(300);
/// How long an account X gave no guest token goes without before it asks again.
const GUEST_RETRY_MS: i64 = 60_000;
/// X's code for a guest token it does not take.
const BAD_GUEST_TOKEN: i64 = 239;
/// The app's three attestation calls, as version 12.53.0 names them.
const ATTEST_NONCE: &str = "zzQeVYqY0YBwSsAob6OW0A/GenerateAttestationNonce";
const ATTEST_ENROL: &str = "v6CsrFXQ7FPp4sYx_HoHoQ/VerifyAndroidAttestationKeysMutation";
const ATTEST_EXCHANGE: &str =
   "dEq8__uuPra7tYj1S8TVZQ/ExchangeClientDataForAttestationTokenMutation";
const ATTEST_PI_V2: &str = "kIZuMiSO-bVnDaehC_cN7w/GenerateAttestationTokenV2";
/// Second copies of slow calls in flight at once. In a steady state about
/// one call in ten is hedged; this cap keeps a sudden slowdown at X from
/// doubling every call while the latency window catches up.
const MAX_HEDGES: usize = 48;
/// How often the upstream latency summary is logged.
const LATENCY_REPORT_EVERY: Duration = Duration::from_secs(60);
/// How often exits are ranked by how far their answers trail the fleet.
const EXIT_RANK_EVERY: Duration = Duration::from_secs(15);
const ACCOUNT_RECONCILE_EVERY: Duration = Duration::from_secs(10);

/// An answer about the thing asked for, or a refusal that must not be
/// followed by another attempt.
const fn settles_the_call(err: &Error) -> bool {
   matches!(
      err,
      Error::NotFound(_)
         | Error::UserNotFound(_)
         | Error::UserSuspended(_)
         | Error::ProtectedUser(_)
         | Error::UpstreamForbidden
         | Error::TweetNotFound(_)
         | Error::InvalidUrl(_)
         | Error::SearchDenylisted
   )
}

/// Edge 502/503/504, including an empty body and a stream the proxy reset.
fn is_gateway_blip(message: &str) -> bool {
   message.starts_with("Status 502")
      || message.starts_with("Status 503")
      || message.starts_with("Status 504")
}

/// X's `400 invalid JSON body`: the 400 it returns in bursts for a GraphQL
/// read sent as a `POST`, though teapot's body is valid JSON and X never
/// refuses the `GET` its web client sends for the same query. Seen across
/// every read an operator set to `POST` (`TweetDetail`, the profile
/// timelines, `Retweeters`, …), never for a `GET`. [`ApiClient::graphql_request_inner`]
/// retries the call once as that `GET` when it sees this.
fn is_invalid_json_body(message: &str) -> bool {
   message.starts_with("Status 400") && message.contains("invalid JSON body")
}

/// True when a `SearchTimeline` error is a transport, network, proxy, timeout,
/// or response-stream failure that should rotate to a fresh untried search
/// account instead of failing immediately or reusing the same account.
fn is_search_account_retryable_error(err: &Error) -> bool {
   match err {
      Error::Http(_) | Error::Io(_) => true,
      Error::Internal(message) => {
         !message.starts_with("invalid ") && !message.starts_with("graphql ")
      },
      _ => false,
   }
}

/// The `rawQuery` inside a SearchTimeline variables string, trimmed so a
/// pasted query cannot flood the log.
fn search_query_of(variables: &str) -> String {
   serde_json::from_str::<serde_json::Value>(variables)
      .ok()
      .and_then(|value| {
         value
            .get("rawQuery")
            .or_else(|| value.get("query"))?
            .as_str()
            .map(str::to_owned)
      })
      .map(|query| query.chars().take(120).collect())
      .unwrap_or_default()
}

/// True when a `SearchTimeline` request asks for a non-empty pagination
/// `cursor` (scrolling down inside an already-opened search).
fn is_paged_search_variables(variables: &str) -> bool {
   serde_json::from_str::<serde_json::Value>(variables)
      .ok()
      .and_then(|value| value.get("cursor")?.as_str().map(|s| !s.is_empty()))
      .unwrap_or(false)
}

/// True when a `SearchTimeline` request asks for a tweet search (`Latest`,
/// `Top`, or `Media`) rather than `People` or `Lists`.
///
/// Suspended accounts still answer `People` and `Lists` with HTTP 200 and
/// results, while answering every tweet search with `"Internal server error"`
/// on `search_by_raw_query.search_timeline.timeline`.
fn is_tweet_search_variables(variables: &str) -> bool {
   #[derive(Deserialize)]
   struct ProductOnly<'a> {
      #[serde(borrow)]
      product: Option<Cow<'a, str>>,
   }
   serde_json::from_str::<ProductOnly<'_>>(variables)
      .ok()
      .and_then(|parsed| parsed.product)
      .is_none_or(|product| !matches!(product.as_ref(), "People" | "Lists"))
}

/// Stable non-zero hash of the normalized `rawQuery` inside `SearchTimeline`
/// variables, ignoring case, surrounding whitespace, tab, and pagination
/// cursor so repeating one bad query across tabs or pages never counts as two
/// distinct failing queries.
fn search_query_hash(variables: &str) -> u64 {
   let raw = search_query_of(variables);
   let normalized = raw.trim();
   let mut hash = 0xCBF2_9CE4_8422_2325_u64;
   for byte in normalized.bytes() {
      hash ^= u64::from(byte.to_ascii_lowercase());
      hash = hash.wrapping_mul(0x100_0000_01B3);
   }
   hash.max(1)
}

enum WireStr<'a> {
   Borrowed(&'a str),
   Shared(Arc<str>),
   Owned(String),
}

impl WireStr<'_> {
   fn as_str(&self) -> &str {
      match self {
         Self::Borrowed(value) => value,
         Self::Shared(value) => value,
         Self::Owned(value) => value,
      }
   }
}

struct WireOp<'a> {
   path:             WireStr<'a>,
   features:         WireStr<'a>,
   encoded_features: WireStr<'a>,
   /// The request goes out as a `POST`. Read once for the whole call: the
   /// transaction id is signed with the verb and refusals are kept by it, so
   /// a choice saved while a call is in flight must not change it midway.
   post:             bool,
}

/// Whether a query has no features to send: its features are the empty
/// object, as they are for an operation the web client declares with no
/// feature switches.
fn has_no_features(features: &str) -> bool {
   features.trim() == "{}"
}

/// A `GET`'s URL as X's web client writes it: the variables, then the
/// features where the query has any, then its field toggles.
///
/// `encoded_features` is `None` for a query with no features, and the
/// parameter is then left out, not sent empty. In the Chrome recording of
/// 2026-12-16 every query whose operation declares no feature switches goes
/// out as `?variables=…` and nothing more, `NFLSchedule` among them, and
/// `HomeTimeline` sends the 42 its operation declares. Until 2026-12-18 such
/// a query went out from here with `&features=%7B%7D`.
fn graphql_get_url(
   base_url: &str,
   path: &str,
   variables: &str,
   encoded_features: Option<&str>,
   field_toggles: Option<&str>,
) -> String {
   let encoded_toggles = field_toggles.map(endpoints::encoded_field_toggles);
   let toggles_len = encoded_toggles
      .as_deref()
      .map_or(0, |toggles| "&fieldToggles=".len() + toggles.len());
   let mut url = String::with_capacity(
      base_url.len()
         + 1
         + path.len()
         + "?variables=".len()
         + variables.len().saturating_mul(2)
         + encoded_features.map_or(0, |features| "&features=".len() + features.len())
         + toggles_len,
   );
   url.push_str(base_url);
   url.push('/');
   url.push_str(path);
   url.push_str("?variables=");
   for chunk in form_urlencoded::byte_serialize(variables.as_bytes()) {
      url.push_str(as_the_web_client_writes(chunk));
   }
   if let Some(features) = encoded_features {
      url.push_str("&features=");
      url.push_str(features);
   }
   if let Some(ref toggles) = encoded_toggles {
      url.push_str("&fieldToggles=");
      url.push_str(toggles);
   }
   url
}

/// One piece of a form-encoded value, as the web client writes it in a
/// request's query.
///
/// The web client writes its query with `encodeURIComponent`, and the
/// browser's URL then escapes the apostrophe. A form's encoding differs from
/// that in five characters. A space is `%20` where a form writes `+`: a
/// search for `lol memes` is `lol%20memes` in the Chrome recordings. Only a
/// space comes out of the serializer as `+`; a plus sign in the text is
/// already `%2B`. And `!`, `~`, `(` and `)` are left as they are, where a
/// form escapes them: a search for `(from:nasa) launch!` goes out with its
/// brackets. It is the rule the search page's own address is written by
/// (`endpoints::search_referer`).
fn as_the_web_client_writes(chunk: &str) -> &str {
   match chunk {
      "+" => "%20",
      "%21" => "!",
      "%7E" => "~",
      "%28" => "(",
      "%29" => ")",
      other => other,
   }
}

fn validate_json_object<'a>(field: &str, input: &'a str) -> Result<&'a str> {
   let trimmed = input.trim();
   if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
      return Err(Error::Internal(format!(
         "graphql {field}: expected JSON object"
      )));
   }
   serde_json::from_str::<serde::de::IgnoredAny>(input)
      .map_err(|err| Error::Internal(format!("graphql {field}: {err}")))?;
   Ok(trimmed)
}

/// The query id a wire path (`id/Name`) opens with.
fn query_id_of(path: &str) -> Option<&str> {
   path
      .split_once('/')
      .map(|(id, _)| id)
      .filter(|id| !id.is_empty())
}

/// A `POST`'s body as X's web client writes it: the variables, the query's
/// features and field toggles, and last the id of the query.
///
/// The web client names the query twice on a `POST`, in the path and as
/// `queryId` at the end of the body. Both GraphQL `POST`s Chrome 159 made in
/// the recording of 2026-12-16 end with it, the same id as their path:
/// `HomeLatestTimeline` is `variables`, `features`, `fieldToggles`,
/// `queryId`, and a mutation with neither features nor toggles is
/// `variables`, `queryId`. Until 2026-12-18 it was left out here, on every
/// query sent as a `POST`: a body the web client does not write.
///
/// The web client sends `SearchTimeline` as a `GET` in every recording, so
/// there is no `POST` of it to copy. This is how it writes the ones it does
/// send.
///
/// `features` is `None` for a query that has none, and the key is then left
/// out, as the mutation's body leaves it out and as a `GET` leaves out the
/// parameter ([`graphql_get_url`]).
fn graphql_post_body(
   query_id: Option<&str>,
   variables: &str,
   features: Option<&str>,
   field_toggles: Option<&str>,
) -> Result<Bytes> {
   let variables = validate_json_object("variables", variables)?;
   let features = features
      .map(|features| validate_json_object("features", features))
      .transpose()?;
   let field_toggles = field_toggles
      .map(|toggles| validate_json_object("fieldToggles", toggles))
      .transpose()?;

   let features_len = features.map_or(0, |features| r#","features":"#.len() + features.len());
   let toggles_len = field_toggles.map_or(0, |toggles| r#","fieldToggles":"#.len() + toggles.len());
   let id_len = query_id.map_or(0, |id| r#","queryId":"""#.len() + id.len());
   let mut out = Vec::with_capacity(
      r#"{"variables":"#.len() + variables.len() + features_len + toggles_len + id_len + 1,
   );
   out.extend_from_slice(br#"{"variables":"#);
   out.extend_from_slice(variables.as_bytes());
   if let Some(features) = features {
      out.extend_from_slice(br#","features":"#);
      out.extend_from_slice(features.as_bytes());
   }
   if let Some(toggles) = field_toggles {
      out.extend_from_slice(br#","fieldToggles":"#);
      out.extend_from_slice(toggles.as_bytes());
   }
   if let Some(id) = query_id {
      out.extend_from_slice(br#","queryId":"#);
      // Quoted as JSON quotes it, whatever the id holds.
      serde_json::to_writer(&mut out, id)
         .map_err(|err| Error::Internal(format!("graphql queryId: {err}")))?;
   }
   out.push(b'}');
   Ok(Bytes::from(out))
}

/// How much of a call's variables a log line repeats.
const LOGGED_VARIABLES_CHARS: usize = 400;

/// A call's variables as a log line shows them: the first of them, with a
/// character that does not print written out as its escape. One X will not
/// take in a body is likely to be one that does not show otherwise.
fn logged_variables(variables: &str) -> String {
   let mut shown = String::with_capacity(variables.len().min(LOGGED_VARIABLES_CHARS * 2));
   for (index, shown_char) in variables.chars().enumerate() {
      if index == LOGGED_VARIABLES_CHARS {
         shown.push('…');
         break;
      }
      let hidden = shown_char.is_control()
         || (shown_char.is_whitespace() && shown_char != ' ')
         || matches!(
            shown_char,
            '\u{ad}'
               | '\u{200b}'..='\u{200f}'
               | '\u{202a}'..='\u{202e}'
               | '\u{2060}'..='\u{2064}'
               | '\u{feff}'
               | '\u{fff9}'..='\u{ffff}'
         );
      if hidden {
         shown.extend(shown_char.escape_unicode());
      } else {
         shown.push(shown_char);
      }
   }
   shown
}

/// The search endpoint chosen by `methods` and `sessions`: `SearchTimeline` as
/// the app (`android::SEARCH_KEY`) whenever `registered_phone` is true or
/// `methods.send_as()` covers search; otherwise the web client's `SearchTimeline`.
fn probe_search_key(
   methods: &RequestMethods,
   sessions: &SessionPool,
   registered_phone: bool,
) -> &'static str {
   if registered_phone {
      return android::SEARCH_KEY;
   }
   android::key_for(methods.send_as(), endpoints::GRAPH_SEARCH_TIMELINE)
      .unwrap_or_else(|| search_order(sessions.search_pacing().effective_request_mode()).0)
}

/// The key a search is made under in `mode` and the key it goes on to, as
/// [`ApiClient::search_endpoint_order`] describes.
const fn search_order(
   mode: crate::types::SearchRequestMode,
) -> (&'static str, Option<&'static str>) {
   use crate::types::SearchRequestMode;
   match mode {
      SearchRequestMode::Get => (endpoints::GRAPH_SEARCH_TIMELINE, None),
      SearchRequestMode::Post => (endpoints::GRAPH_SEARCH_TIMELINE_POST, None),
      SearchRequestMode::Both => {
         (
            endpoints::GRAPH_SEARCH_TIMELINE,
            Some(endpoints::GRAPH_SEARCH_TIMELINE_POST),
         )
      },
   }
}

/// The key a `POST` of `endpoint` is asked for and counted under.
fn post_key(endpoint: &str) -> String {
   format!("{POST_PREFIX}{endpoint}")
}

/// Whether a call made under the key `endpoint` goes out as a POST with its
/// variables in the body.
///
/// The key says. X counts a query's `GET` and its `POST` against separate
/// 15-minute windows, so a `POST` is asked for under the endpoint with
/// [`POST_PREFIX`] in front, which keeps its window apart from the `GET`'s
/// in the pool, and that prefix is the verb. [`query_order`] puts it there
/// for the queries an operator set to `POST` or to both on
/// `/admin/stats/pacing`, and the search request mode does for
/// `SearchTimeline` ([`endpoints::GRAPH_SEARCH_TIMELINE_POST`]). The
/// prefix is dropped again before the path is sent.
///
/// Only a cookie session posts. An OAuth session signs its query string.
fn sends_post(kind: SessionKind, endpoint: &str) -> bool {
   kind == SessionKind::Cookie && endpoint.starts_with(POST_PREFIX)
}

/// The key a call to `endpoint` is made under, and the key to go on to when
/// no account is left for the first or X answered it nothing.
///
/// A `GET` is asked for under the endpoint and a `POST` under the endpoint
/// with [`POST_PREFIX`] in front: X counts them against separate windows,
/// and the pool keeps them under the two keys. A query set to one verb has
/// that key and no other. One set to both takes them in turn, with the
/// other to fall back on, so each window carries half its calls. While the
/// pool has no account left for one of the two, every call starts on the
/// other: asked for first, the spent one would be turned away, and counted
/// and logged as a call out of quota, before the call went out the way that
/// still has room.
///
/// Where calls go out as X's Android app and it has a query for this one,
/// that is the one way it is sent. There is no web client's to fall back on:
/// an operator who chose the app chose not to send that.
async fn query_order<'a>(
   methods: &RequestMethods,
   sessions: &SessionPool,
   endpoint: &'a str,
) -> (Cow<'a, str>, Option<Cow<'a, str>>) {
   if let Some(app) = android::key_for(methods.send_as(), endpoint) {
      return (Cow::Borrowed(app), None);
   }
   // A caller that already chose the `POST` key is sent as it asked.
   if endpoint.starts_with(POST_PREFIX) {
      return (Cow::Borrowed(endpoint), None);
   }
   let name = operation_name(endpoint);
   match methods.verb(name) {
      Verb::Get => (Cow::Borrowed(endpoint), None),
      Verb::Post => (Cow::Owned(post_key(endpoint)), None),
      Verb::Both => {
         let post = post_key(endpoint);
         let get_has = sessions.has_budget(endpoint).await;
         let post_has = sessions.has_budget(&post).await;
         let post_first = match (get_has, post_has) {
            (true, false) => false,
            (false, true) => true,
            // Either would do, or neither will: the turn decides.
            (true, true) | (false, false) => methods.post_turn(name),
         };
         if post_first {
            (Cow::Owned(post), Some(Cow::Borrowed(endpoint)))
         } else {
            (Cow::Borrowed(endpoint), Some(Cow::Owned(post)))
         }
      },
   }
}

#[cfg(test)]
mod order_tests {
   use super::*;
   use crate::api::methods::{
      Budget,
      Verbs,
   };

   fn account(id: i64) -> crate::types::Session {
      crate::types::Session {
         id,
         username: format!("view_{id}"),
         kind: SessionKind::Cookie,
         auth_token: format!("a{id}"),
         ct0: format!("c{id}"),
         ..crate::types::Session::default()
      }
   }

   /// A pool of two view accounts, and the verbs its calls go by.
   async fn pool() -> (SessionPool, RequestMethods) {
      let pool = SessionPool::empty_for_pacing_tests();
      assert_eq!(pool.append_sessions(vec![account(1), account(2)]).await, 2);
      let methods = pool.request_methods().clone();
      (pool, methods)
   }

   /// The keys of one call, as owned strings.
   async fn order(
      methods: &RequestMethods,
      pool: &SessionPool,
      endpoint: &str,
   ) -> (String, Option<String>) {
      let (first, second) = query_order(methods, pool, endpoint).await;
      (first.into_owned(), second.map(Cow::into_owned))
   }

   #[tokio::test]
   async fn a_query_set_to_one_verb_has_one_key() {
      let (pool, methods) = pool().await;
      let get = endpoints::GRAPH_TWEET_DETAIL;
      let post = post_key(get);

      methods.set(Verbs::all(Verb::Get));
      assert_eq!(order(&methods, &pool, get).await, (get.to_owned(), None));
      methods.set(Verbs::all(Verb::Post));
      assert_eq!(order(&methods, &pool, get).await, (post.clone(), None));
      // Asked for under the POST key already, it is not prefixed again.
      assert_eq!(order(&methods, &pool, &post).await, (post.clone(), None));
      methods.set(Verbs::all(Verb::Get));
      assert_eq!(order(&methods, &pool, &post).await, (post, None));
      // A query that is no operation here goes as it always did.
      methods.set(Verbs::all(Verb::Both));
      let other = "someId/NotListed";
      assert_eq!(
         order(&methods, &pool, other).await,
         (other.to_owned(), None)
      );
   }

   /// Where calls go out as X's Android app, one it has a query for has that
   /// one key, whatever the verbs say, and nothing to fall back on.
   #[tokio::test]
   async fn a_call_that_goes_out_as_the_android_app_has_its_one_key() {
      use crate::api::methods::SendAs;

      let (pool, methods) = pool().await;
      let app = |endpoint: &str| {
         android::key_for(SendAs::Android, endpoint)
            .unwrap()
            .to_owned()
      };
      for verb in [Verb::Get, Verb::Post, Verb::Both] {
         methods.set(Verbs::all(verb));
         methods.set_send_as(SendAs::Android);
         for query in android::QUERIES {
            let endpoint = format!("anId/{}", operation_name(query.key));
            assert_eq!(
               order(&methods, &pool, &endpoint).await,
               (query.key.to_owned(), None)
            );
         }
         let detail = endpoints::GRAPH_TWEET_DETAIL;
         assert_eq!(order(&methods, &pool, detail).await, (app(detail), None));
         // What the app is not asked goes out by its verb, as ever.
         let (first, _) = order(&methods, &pool, endpoints::GRAPH_FOLLOWING).await;
         assert!(!is_app_call(&first), "{first}");
         // Searches alone: a post's page is the web client's.
         methods.set_send_as(SendAs::AndroidSearch);
         let (first, _) = order(&methods, &pool, detail).await;
         assert!(!is_app_call(&first), "{first}");
      }

      // Phone-created accounts probe SearchTimeline as the Android app even when
      // `SendAs` is `Web`, while cookie accounts follow `SendAs`.
      methods.set_send_as(SendAs::Web);
      assert_eq!(
         probe_search_key(&methods, &pool, true),
         android::SEARCH_KEY
      );
      assert_eq!(
         probe_search_key(&methods, &pool, false),
         endpoints::GRAPH_SEARCH_TIMELINE
      );
      methods.set_send_as(SendAs::AndroidSearch);
      assert_eq!(
         probe_search_key(&methods, &pool, false),
         android::SEARCH_KEY
      );
   }

   #[tokio::test]
   async fn a_query_sent_both_ways_takes_turns_and_falls_back_on_the_other() {
      let (pool, methods) = pool().await;
      methods.set(Verbs::all(Verb::Both));
      let get = endpoints::GRAPH_TWEET_DETAIL;
      let post = post_key(get);
      let post_first = (post.clone(), Some(get.to_owned()));
      let get_first = (get.to_owned(), Some(post.clone()));

      // Every account has both windows: the POST, then the GET, in turn.
      for _ in 0..3 {
         assert_eq!(order(&methods, &pool, get).await, post_first);
         assert_eq!(order(&methods, &pool, get).await, get_first);
      }
      // Another query's turns are its own.
      let other = endpoints::GRAPH_FOLLOWERS;
      assert_eq!(
         order(&methods, &pool, other).await,
         (post_key(other), Some(other.to_owned()))
      );
      assert_eq!(order(&methods, &pool, get).await, post_first);
      assert_eq!(order(&methods, &pool, get).await, get_first);
   }

   /// With no account left to post from, a call that started on the `POST`
   /// would be turned away and counted as out of quota before it went out
   /// as the `GET` that still has room. Every call starts on the `GET`.
   #[tokio::test]
   async fn every_call_starts_on_the_verb_that_still_has_an_account() {
      let (pool, methods) = pool().await;
      methods.set(Verbs::all(Verb::Both));
      let get = endpoints::GRAPH_TWEET_DETAIL;
      let post = post_key(get);
      let post_first = (post.clone(), Some(get.to_owned()));
      let get_first = (get.to_owned(), Some(post.clone()));
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;

      // Both accounts have spent the POST window. The pool has not been
      // read for it yet, so the first call still reads it and finds out.
      for id in [1, 2] {
         pool.update_session_limit(id, &post, 300, 0, reset).await;
      }
      for _ in 0..4 {
         assert_eq!(order(&methods, &pool, get).await, get_first);
      }
      assert_eq!(methods.budget("TweetDetail", true), Budget::Seen(false));
      assert_eq!(methods.budget("TweetDetail", false), Budget::Seen(true));

      // The other way about, read from a call that was turned away: the
      // GET has no account left, as the caller found when it asked.
      methods.note_budget("TweetDetail", false, false);
      methods.note_budget("TweetDetail", true, true);
      for _ in 0..4 {
         assert_eq!(order(&methods, &pool, get).await, post_first);
      }
      // Neither has an account: the turn decides, and the caller is told
      // what the pool tells it.
      methods.note_budget("TweetDetail", true, false);
      let neither = [
         order(&methods, &pool, get).await,
         order(&methods, &pool, get).await,
      ];
      assert!(neither.contains(&post_first) && neither.contains(&get_first));

      // A query on the shared window is turned to its GET by what another
      // query spent of it.
      let media = endpoints::GRAPH_USER_MEDIA_V2;
      for id in [1, 2] {
         pool
            .update_session_limit(id, &post_key(endpoints::GRAPH_RETWEETERS), 187, 0, reset)
            .await;
      }
      for _ in 0..3 {
         assert_eq!(
            order(&methods, &pool, media).await,
            (media.to_owned(), Some(post_key(media)))
         );
      }
   }
}

#[cfg(test)]
#[test]
fn a_call_is_posted_when_its_key_says_so_and_only_from_a_cookie_session() {
   for endpoint in [
      endpoints::GRAPH_LIST_TWEETS,
      endpoints::GRAPH_TWEET_DETAIL,
      endpoints::GRAPH_USER_BY_ID,
      endpoints::GRAPH_COMMUNITY,
      endpoints::GRAPH_SEARCH_TIMELINE,
      endpoints::GRAPH_SEARCH_LISTS,
      // Whatever id the operation is sent under.
      "someLiveId/TweetDetail",
   ] {
      // Asked for under its endpoint, it is a GET.
      assert!(!sends_post(SessionKind::Cookie, endpoint), "{endpoint}");
      assert!(!sends_post(SessionKind::OAuth, endpoint), "{endpoint}");
      // Under the POST key it is a POST, and the two keys are two windows.
      let post = post_key(endpoint);
      assert!(sends_post(SessionKind::Cookie, &post), "{post}");
      assert_eq!(operation_name(&post), operation_name(endpoint));
      assert_eq!(post.strip_prefix(POST_PREFIX), Some(endpoint));
      // Only a cookie session posts. An OAuth session signs its query
      // string, and is counted against the GET's window.
      assert!(!sends_post(SessionKind::OAuth, &post), "{post}");
      assert_eq!(key_for(&post, SessionKind::OAuth), endpoint);
   }
   // The search query's POST key is made the same way.
   assert_eq!(
      post_key(endpoints::GRAPH_SEARCH_TIMELINE),
      endpoints::GRAPH_SEARCH_TIMELINE_POST
   );
   assert!(sends_post(
      SessionKind::Cookie,
      endpoints::GRAPH_SEARCH_TIMELINE_POST
   ));
}

#[derive(Clone, Copy, Debug, Default)]
struct ResponseLimits {
   /// `x-rate-limit-remaining <= 0` with a future `x-rate-limit-reset`, so the
   /// session's real window is already recorded as exhausted.
   limit_recorded:   bool,
   /// `x-rate-limit-remaining <= 0` was present on the response headers, even
   /// if `x-rate-limit-reset` was missing or slightly skewed.
   header_exhausted: bool,
}

fn is_denylisted(message: &str) -> bool {
   message.contains("QueryDenylistedFailure") || message.contains("Query is denylisted")
}

fn is_rate_limit_error(err: &ApiError) -> bool {
   matches!(
      TwitterError::from_code(err.code),
      Some(TwitterError::RateLimited)
   ) || err.message.to_ascii_lowercase().contains("rate limit")
}

fn is_session_error(err: &ApiError) -> bool {
   matches!(
      TwitterError::from_code(err.code),
      Some(TwitterError::Locked | TwitterError::InvalidToken | TwitterError::BadToken)
   )
}

enum SearchDataField {
   Result,
   List,
   Other,
}

impl<'de> Deserialize<'de> for SearchDataField {
   fn deserialize<D>(deserializer: D) -> StdResult<Self, D::Error>
   where
      D: serde::Deserializer<'de>,
   {
      deserializer.deserialize_str(SearchDataFieldVisitor)
   }
}

struct SearchDataFieldVisitor;

#[expect(
   clippy::missing_trait_methods,
   reason = "serde Visitor defaults reject non-string keys"
)]
impl serde::de::Visitor<'_> for SearchDataFieldVisitor {
   type Value = SearchDataField;

   fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str("a JSON object key")
   }

   fn visit_str<E>(self, value: &str) -> StdResult<SearchDataField, E>
   where
      E: serde::de::Error,
   {
      Ok(match value {
         "tweet_results" | "user_results" => SearchDataField::Result,
         "list" => SearchDataField::List,
         _ => SearchDataField::Other,
      })
   }
}

/// Streaming zero-allocation scanner that succeeds iff a JSON value under
/// `"data"` contains no `tweet_results`, `user_results`, or `"list": { ... }`.
/// Returns an error immediately to short-circuit as soon as a result is seen.
struct SearchScan {
   reject_object: bool,
}

impl<'de> serde::de::DeserializeSeed<'de> for SearchScan {
   type Value = ();

   fn deserialize<D>(self, deserializer: D) -> StdResult<(), D::Error>
   where
      D: serde::Deserializer<'de>,
   {
      deserializer.deserialize_any(self)
   }
}

#[expect(
   clippy::missing_trait_methods,
   reason = "serde Visitor defaults handle unused scalar types"
)]
impl<'de> serde::de::Visitor<'de> for SearchScan {
   type Value = ();

   fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str("a JSON value")
   }

   fn visit_bool<E>(self, _value: bool) -> StdResult<(), E>
   where
      E: serde::de::Error,
   {
      Ok(())
   }

   fn visit_i64<E>(self, _value: i64) -> StdResult<(), E>
   where
      E: serde::de::Error,
   {
      Ok(())
   }

   fn visit_u64<E>(self, _value: u64) -> StdResult<(), E>
   where
      E: serde::de::Error,
   {
      Ok(())
   }

   fn visit_f64<E>(self, _value: f64) -> StdResult<(), E>
   where
      E: serde::de::Error,
   {
      Ok(())
   }

   fn visit_str<E>(self, _value: &str) -> StdResult<(), E>
   where
      E: serde::de::Error,
   {
      Ok(())
   }

   fn visit_unit<E>(self) -> StdResult<(), E>
   where
      E: serde::de::Error,
   {
      Ok(())
   }

   fn visit_seq<A>(self, mut seq: A) -> StdResult<(), A::Error>
   where
      A: serde::de::SeqAccess<'de>,
   {
      while seq
         .next_element_seed(Self {
            reject_object: false,
         })?
         .is_some()
      {}
      Ok(())
   }

   fn visit_map<A>(self, mut map: A) -> StdResult<(), A::Error>
   where
      A: serde::de::MapAccess<'de>,
   {
      if self.reject_object {
         return Err(serde::de::Error::custom("found"));
      }
      while let Some(field) = map.next_key::<SearchDataField>()? {
         match field {
            SearchDataField::Result => return Err(serde::de::Error::custom("found")),
            SearchDataField::List => {
               map.next_value_seed(Self {
                  reject_object: true,
               })?;
            },
            SearchDataField::Other => {
               map.next_value_seed(Self {
                  reject_object: false,
               })?;
            },
         }
      }
      Ok(())
   }
}

struct SearchRootKey(bool);

impl<'de> Deserialize<'de> for SearchRootKey {
   fn deserialize<D>(deserializer: D) -> StdResult<Self, D::Error>
   where
      D: serde::Deserializer<'de>,
   {
      deserializer.deserialize_str(SearchRootKeyVisitor).map(Self)
   }
}

struct SearchRootKeyVisitor;

#[expect(
   clippy::missing_trait_methods,
   reason = "serde Visitor defaults reject non-string keys"
)]
impl serde::de::Visitor<'_> for SearchRootKeyVisitor {
   type Value = bool;

   fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str("a JSON object key")
   }

   fn visit_str<E>(self, value: &str) -> StdResult<bool, E>
   where
      E: serde::de::Error,
   {
      Ok(value == "data")
   }
}

struct SearchRoot;

impl<'de> Deserialize<'de> for SearchRoot {
   fn deserialize<D>(deserializer: D) -> StdResult<Self, D::Error>
   where
      D: serde::Deserializer<'de>,
   {
      deserializer.deserialize_map(SearchRootVisitor)
   }
}

struct SearchRootVisitor;

#[expect(
   clippy::missing_trait_methods,
   reason = "serde Visitor defaults reject non-object roots"
)]
impl<'de> serde::de::Visitor<'de> for SearchRootVisitor {
   type Value = SearchRoot;

   fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
      formatter.write_str("a GraphQL response object")
   }

   fn visit_map<A>(self, mut map: A) -> StdResult<SearchRoot, A::Error>
   where
      A: serde::de::MapAccess<'de>,
   {
      while let Some(SearchRootKey(is_data)) = map.next_key()? {
         if is_data {
            map.next_value_seed(SearchScan {
               reject_object: false,
            })?;
         } else {
            map.next_value::<serde::de::IgnoredAny>()?;
         }
      }
      Ok(SearchRoot)
   }
}

/// A decoded search page with no tweet, user, or list results is inconclusive
/// about account health.
pub(super) fn search_answer_is_empty(bytes: &[u8]) -> bool {
   serde_json::from_slice::<SearchRoot>(bytes).is_ok()
}

/// X's own message when it failed a search on its side: `search_timeline`
/// came back empty with an error on its `timeline` field, in practice
/// "Internal server error".
///
/// This is a statement about the query or X's backend, never about the
/// account. One query that trips it gets the same answer from every account
/// it is sent to, 80 ms apart, and an account that got it answers its next
/// search with posts. It was read as a suspension, which moved 364 working
/// accounts out of search in two days, six per query, and retired 61 of them.
///
/// Rate-limit, denylist, credential-lock, and suspension errors are excluded so
/// they go through the normal error path and switch accounts rather than
/// turning into an empty page.
fn search_timeline_failure<'a>(bytes: &[u8], errors: &'a [ApiError]) -> Option<&'a str> {
   let failure = errors.iter().find(|err| {
      err.path.as_slice() == ["search_by_raw_query", "search_timeline", "timeline"]
         && !is_denylisted(&err.message)
         && !is_rate_limit_error(err)
         && !is_session_error(err)
         && !matches!(
            TwitterError::from_code(err.code),
            Some(TwitterError::UserSuspended)
         )
   })?;
   serde_json::from_slice::<serde_json::Value>(bytes)
      .is_ok_and(|body| {
         body
            .pointer("/data/search_by_raw_query/search_timeline")
            .and_then(serde_json::Value::as_object)
            .is_some_and(serde_json::Map::is_empty)
      })
      .then_some(failure.message.as_str())
}

/// Shown when X does not know the cursor a search was paged with.
const SEARCH_CURSOR_REFUSED: &str = "X does not know that cursor. It is not one this search \
                                     returned, or it has expired. Start again from the first page.";
/// How much of X's own wording about a refused search is passed on.
const SEARCH_REFUSAL_DETAIL_CHARS: usize = 160;

/// Closed-gate token X returns on `SearchTimeline` when the requesting
/// account is suspended into read-only mode. Each tab has a gate of its own:
/// `LatestTabSrpDenySuspendedUsers`, `TopTabSrpDenySuspendedUsers`.
const SUSPENDED_SEARCH_GATE: &str = "TabSrpDenySuspendedUsers";

/// True when X's `SearchTimeline` error explicitly identifies the requesting
/// account as suspended (no corroboration or canary needed).
fn is_suspended_search_gate(message: &str) -> bool {
   message.contains(SUSPENDED_SEARCH_GATE)
}

/// What to tell the caller when X refused a search as a bad request: a cursor
/// it does not know, or a query it will not run. `None` for a failure that is
/// X's own or the account's.
///
/// X reports these on the same `timeline` field as "Internal server error",
/// as `InvalidArgument: MalformedCursor: …` and `InvalidArgument: BadRequest:
/// …`. The answer does not depend on the account. In four days of logs no
/// such search was answered by another account: nine in ten were refused by
/// all six tried, 80 ms apart, and the rest stopped before the sixth.
///
/// Read as six failed accounts, each one rested six for 45 s. On 2026-12-02
/// that left no search account three times: after eleven over-long queries
/// in ten seconds, and twice after a client sent some thirty cursors in half
/// a minute that no search here had returned. Each time every search, by
/// anyone, was answered 429 for the next 10 to 16 s.
///
/// `InvalidArgument: ProductDisabled: … (LatestTabSrpDenySuspendedUsers)` is
/// not one of these. That is X refusing a suspended account, and the next
/// account answers the same search.
fn search_request_refusal(message: &str) -> Option<String> {
   let reason = message
      .strip_prefix("InvalidArgument:")
      .unwrap_or(message)
      .trim_start();
   if reason.starts_with("MalformedCursor") {
      return Some(SEARCH_CURSOR_REFUSED.to_owned());
   }
   let detail = reason
      .strip_prefix("BadRequest")?
      .trim_start_matches(':')
      .trim()
      .chars()
      .filter(|ch| !ch.is_control())
      .take(SEARCH_REFUSAL_DETAIL_CHARS)
      .collect::<String>();
   Some(if detail.is_empty() {
      "X refused that search as a bad request.".to_owned()
   } else {
      format!("X refused that search: {detail}")
   })
}

/// The errors that fail a request. X returns the page plus an error for
/// each field it could not fill, such as a list banner it cannot decode or
/// one post's long-form text. Such an error names the field in `path`, so
/// with `data` present the rest of the page stands. Denylisted queries,
/// rate-limit errors, and session credential rejections always keep their
/// meaning wherever X reports them.
fn request_errors(errors: &[ApiError], has_data: bool) -> Vec<ApiError> {
   errors
      .iter()
      .filter(|err| {
         let one_field = !err.path.is_empty() || err.message.contains("DecodeException");
         let critical =
            is_denylisted(&err.message) || is_rate_limit_error(err) || is_session_error(err);
         !(has_data && one_field && !critical)
      })
      .map(|err| {
         ApiError {
            code:    err.code,
            message: err.message.clone(),
            path:    err.path.clone(),
         }
      })
      .collect()
}

/// Community-cache strings are written by third parties, so cap them before
/// they reach a page.
fn clamp_community_value(value: Option<String>) -> String {
   value
      .map(|value| value.trim().chars().take(100).collect())
      .unwrap_or_default()
}

fn space_id_from_url(url: &str) -> Option<&str> {
   url.split("/spaces/")
      .nth(1)?
      .split(['/', '?', '#'])
      .next()
      .filter(|id| !id.is_empty())
}

fn millis_to_time(milliseconds: i64) -> Option<time::OffsetDateTime> {
   time::OffsetDateTime::from_unix_timestamp(milliseconds.checked_div(1_000)?).ok()
}

fn audio_space_status(metadata: &AudioSpaceMetadata) -> String {
   match metadata.state.as_deref() {
      Some("NotStarted") => {
         metadata
            .scheduled_start
            .and_then(millis_to_time)
            .map_or_else(
               || "Scheduled".to_owned(),
               |time| format!("Scheduled · {}", formatters::format_tweet_time(time)),
            )
      },
      Some("Running") => {
         metadata
            .total_live_listeners
            .filter(|count| *count > 0)
            .map_or_else(
               || "Live now".to_owned(),
               |count| {
                  format!(
                     "Live now · {} listening",
                     formatters::abbreviate_number(count)
                  )
               },
            )
      },
      Some("Ended" | "TimedOut") if metadata.is_space_available_for_replay.unwrap_or(false) => {
         metadata
            .total_replay_watched
            .filter(|count| *count > 0)
            .map_or_else(
               || "Replay available".to_owned(),
               |count| {
                  format!(
                     "Replay available · {} plays",
                     formatters::abbreviate_number(count)
                  )
               },
            )
      },
      Some("Ended" | "TimedOut") => "Space ended".to_owned(),
      _ => String::new(),
   }
}

fn audio_space_host(metadata: &AudioSpaceMetadata) -> String {
   let Some(user) = metadata
      .creator_results
      .as_ref()
      .and_then(|results| results.result.as_deref())
   else {
      return "X Space".to_owned();
   };
   let name = user
      .core
      .as_ref()
      .and_then(|core| core.name.as_deref())
      .or_else(|| {
         let legacy = user.legacy.as_ref()?;
         legacy.name.as_deref()
      })
      .unwrap_or_default();
   let username = user
      .core
      .as_ref()
      .and_then(|core| core.screen_name.as_deref())
      .or_else(|| {
         let legacy = user.legacy.as_ref()?;
         legacy.screen_name.as_deref()
      })
      .unwrap_or_default();

   hosted_by(name, username).unwrap_or_else(|| "X Space".to_owned())
}

fn hosted_by(name: &str, username: &str) -> Option<String> {
   match (name.is_empty(), username.is_empty()) {
      (false, false) => Some(format!("Hosted by {name} (@{username})")),
      (false, true) => Some(format!("Hosted by {name}")),
      (true, false) => Some(format!("Hosted by @{username}")),
      (true, true) => None,
   }
}

fn broadcast_id_from_url(url: &str) -> Option<&str> {
   url.split("/broadcasts/")
      .nth(1)?
      .split(['/', '?', '#'])
      .next()
      .filter(|id| !id.is_empty())
}

fn broadcast_status(metadata: &BroadcastMetadata) -> String {
   // The player uses `Running` / `Ended`, the REST preview `RUNNING` / `ENDED`.
   let (label, count, unit) = if metadata.state.eq_ignore_ascii_case("running") {
      ("Live now", metadata.total_watching, "watching")
   } else if metadata.state.eq_ignore_ascii_case("ended") {
      let label = if metadata.available_for_replay {
         "Replay available"
      } else {
         "Broadcast ended"
      };
      (label, metadata.total_watched, "views")
   } else {
      return String::new();
   };
   match count {
      Some(n) if n > 0 => format!("{label} · {} {unit}", formatters::abbreviate_number(n)),
      _ => label.to_owned(),
   }
}

fn article_tweet_data<'a>(data: &'a ConversationData, tweet_id: &str) -> Option<&'a TweetData> {
   let raw = data
      .tweet_result
      .as_ref()
      .and_then(|nested| nested.result.as_deref())
      .or_else(|| {
         data
            .threaded_conversation_with_injections_v2
            .as_ref()?
            .instructions
            .iter()
            .filter_map(|instruction| instruction.entries.as_deref())
            .flatten()
            .find(|entry| {
               entry
                  .entry_id_str()
                  .starts_with(&format!("tweet-{tweet_id}"))
            })
            .and_then(|entry| entry.tweet_result())
      })?;

   raw.tweet.as_deref().or(Some(raw))
}

/// Cloudflare's "you have been blocked" page. That is the exit IP, not the
/// account.
pub(super) fn cloudflare_ip_ban(status: axum::http::StatusCode, body: &str) -> bool {
   if status.as_u16() != 403 {
      return false;
   }
   let lower = body.to_ascii_lowercase();
   lower.contains("sorry, you have been blocked")
      || lower.contains("attention required")
      || lower.contains("cf-error-details")
}

fn cloudflare_ray(body: &str) -> Option<String> {
   let tail = body.split("Ray ID:").nth(1)?;
   let mut run = String::new();
   for ch in tail.chars() {
      if ch.is_ascii_hexdigit() {
         run.push(ch);
         if run.len() == 16 {
            return Some(run);
         }
      } else if !run.is_empty() {
         run.clear();
      }
   }
   None
}

/// What to write in a log. A Cloudflare HTML page is one line, not the
/// document.
///
/// Only a body that actually starts with markup is called HTML. Reporting
/// every long body as an "HTML error page" described X's own JSON refusals as
/// edge blocks, which sent a search for a 403 in the wrong direction.
fn log_upstream(body: &str) -> String {
   let trimmed = body.trim_start();
   if trimmed.starts_with('<') {
      if let Some(ray) = cloudflare_ray(body) {
         return format!("Cloudflare block page, ray {ray}");
      }
      return format!("HTML error page, {} bytes", body.len());
   }
   if body.len() > 240 {
      return format!("{} bytes: {}", body.len(), &body[..240.min(body.len())]);
   }
   body.to_owned()
}

/// Only for HTTP failures left after the specific response handlers. A
/// refusal is terminal, before even preparing a diagnostic from the body.
fn unclassified_http_detail(status: axum::http::StatusCode, body: &str) -> Result<String> {
   if status == axum::http::StatusCode::FORBIDDEN {
      return Err(Error::UpstreamForbidden);
   }
   Ok(log_upstream(body))
}

/// The `ct0` in one `set-cookie` line, when it is the one X just issued.
pub(super) fn ct0_cookie(value: &header::HeaderValue) -> Option<String> {
   let text = value.to_str().ok()?;
   let (pair, _) = text.split_once(';').unwrap_or((text, ""));
   let (name, cookie) = pair.split_once('=')?;
   (name.trim() == "ct0" && !cookie.trim().is_empty()).then(|| cookie.trim().to_owned())
}

/// Whether the app's own way of signing in is known for an account: its `OAuth`
/// 1.0a token. One held as cookies alone has none.
fn has_app_token(credentials: &crate::types::SessionCredentials) -> bool {
   !credentials.oauth_token.is_empty() && !credentials.oauth_secret.is_empty()
}

/// What an account signs its app calls in with. The ids its phone goes by are
/// drawn from it.
fn app_credential(credentials: &crate::types::SessionCredentials) -> &str {
   if has_app_token(credentials) {
      &credentials.oauth_token
   } else {
      &credentials.auth_token
   }
}

/// Let an account through to a call made as a browser.
///
/// One created on a phone goes out as the app or not at all. It is handed no
/// such call to begin with ([`crate::types::SessionCredentials::makes`]); this
/// is where the headers of every one of them are made.
pub(super) fn browser_account(credentials: &crate::types::SessionCredentials) -> Result<()> {
   if credentials.signup.is_none() {
      return Ok(());
   }
   tracing::warn!(session_id = credentials.id, "a phone's account was kept off a browser call");
   Err(Error::NotAttested)
}

/// The brand of keybox an account signed up through, where that is known.
fn made_with(
   credentials: &crate::types::SessionCredentials,
) -> Option<super::attestation::Brand> {
   super::attestation::Brand::parse_family(&credentials.signup.as_ref()?.keybox_brand)
}

/// The app's headers on a call an account makes, before the ones that sign it
/// in ([`android::headers`]).
///
/// An account imported with the phone it was created on presents that phone,
/// whatever its keybox or credential would have made of it.
pub(super) fn app_headers(
   credentials: &crate::types::SessionCredentials,
   form: android::Form,
   polling: bool,
   guest: Option<&str>,
   device: Option<&super::attestation::Device>,
   attest: Option<&str>,
) -> Result<header::HeaderMap> {
   let mut headers = android::headers(
      credentials.id,
      app_credential(credentials),
      form,
      polling,
      guest,
      device,
      attest,
   )?;
   if let Some(signup) = credentials.signup.as_deref() {
      android::present(&mut headers, &signup.device)?;
   }
   Ok(headers)
}

/// Put `auth_token` and, when this account has one, `ct0` on a cookie request.
///
/// An account imported with only `auth_token` sends that cookie alone. X then
/// answers 403 code 353 and issues a `ct0` in `Set-Cookie`. Sending an empty
/// `ct0=` pair is not that request: X treats it as a csrf cookie that does
/// not match.
pub(super) fn install_csrf(
   headers: &mut header::HeaderMap,
   auth_token: &str,
   ct0: &str,
) -> Result<()> {
   if !ct0.is_empty() {
      headers.insert(
         "x-csrf-token",
         ct0.parse()
            .map_err(|_| Error::Internal("invalid ct0 header value".into()))?,
      );
   }
   let cookie = if ct0.is_empty() {
      format!("auth_token={auth_token}")
   } else {
      format!("auth_token={auth_token}; ct0={ct0}")
   };
   headers.insert(
      header::COOKIE,
      cookie
         .parse()
         .map_err(|_| Error::Internal("invalid cookie header value".into()))?,
   );
   Ok(())
}

fn signup_proxies_txt_port(signup: &crate::types::Signup) -> Option<u16> {
   let (provider, session) = signup.proxy_hint()?;
   if !provider.eq_ignore_ascii_case("proxies_txt") {
      return None;
   }
   session.parse::<u16>().ok().or_else(|| {
      signup
         .rest
         .get("proxy")
         .and_then(|v| v.get("port"))
         .and_then(serde_json::Value::as_u64)
         .and_then(|p| u16::try_from(p).ok())
   })
}

fn is_tapered_search_count(
   residential: &crate::residential_proxies::ResidentialProxies,
   searches_completed: u64,
) -> bool {
   let taper = residential.taper_after_searches();
   taper > 0 && searches_completed >= u64::from(taper)
}

fn resolve_search_proxy(
   sessions: &SessionPool,
   residential: &crate::residential_proxies::ResidentialProxies,
   proxies: Option<&ProxyPool>,
   session_id: i64,
   searches_completed: u64,
) -> Option<(ProxyConfig, bool)> {
   if is_tapered_search_count(residential, searches_completed) {
      return None;
   }
   if residential.enabled() && residential.maintain_signup_ip()
      && let Some(pool) = proxies
      && let Some(creds) = sessions.credentials(session_id)
      && let Some(signup) = creds.signup.as_deref()
      && let Some(port) = signup_proxies_txt_port(signup)
      && pool.has_port(port)
   {
      return Some((pool.for_port(port), false));
   }
   residential.proxy_for_account(session_id).map(|p| (p, true))
}

fn reconcile_residential_for_pool(
   sessions: &SessionPool,
   residential: &crate::residential_proxies::ResidentialProxies,
   proxies: Option<&ProxyPool>,
) {
   let maintain_signup = residential.maintain_signup_ip();
   let mut tapered = Vec::new();
   let hints: Vec<(i64, Option<(String, String)>)> = sessions
      .search_session_ids()
      .into_iter()
      .filter_map(|id| {
         if is_tapered_search_count(residential, sessions.search_total_count(id)) {
            tapered.push(id);
            return None;
         }
         let creds = sessions.credentials(id);
         if maintain_signup
            && let Some(c) = creds.as_ref()
            && let Some(signup) = c.signup.as_deref()
            && let Some(port) = signup_proxies_txt_port(signup)
            && proxies.is_some_and(|p| p.has_port(port))
         {
            return None;
         }
         let hint = creds.and_then(|c| {
            c.signup
               .as_deref()
               .and_then(crate::types::Signup::proxy_hint)
               .map(|(p, s)| (p.to_owned(), s.to_owned()))
         });
         Some((id, hint))
      })
      .collect();
   if !tapered.is_empty() {
      residential.release_accounts(tapered);
   }
   residential.ensure_assignments_with_hints(
      hints
         .iter()
         .map(|(id, hint)| (*id, hint.as_ref().map(|(p, s)| (p.as_str(), s.as_str())))),
   );
}

pub(super) fn twitter_error_code(body: &str) -> Option<i64> {
   #[derive(Deserialize)]
   struct ErrorCheck {
      errors: Option<Vec<CodeOnly>>,
   }
   #[derive(Deserialize)]
   struct CodeOnly {
      #[serde(default)]
      code: i64,
   }
   serde_json::from_str::<ErrorCheck>(body)
      .ok()?
      .errors?
      .into_iter()
      .map(|error| error.code)
      .find(|code| *code != 0)
}

/// A 1.1 call's refusal to show this account someone else's data:
/// `{"request":"/1.1/friends/ids.json","error":"Not authorized."}`.
///
/// It names the request and carries no `errors` array. X's verdict on the
/// token itself always has one (code 32 or 89), so that is never read as
/// this.
fn target_not_authorized(body: &str) -> bool {
   #[derive(Deserialize)]
   struct Refused {
      request: String,
      error:   String,
   }
   twitter_error_code(body).is_none()
      && serde_json::from_str::<Refused>(body).is_ok_and(|refused| {
         !refused.request.is_empty()
            && refused
               .error
               .trim_end_matches('.')
               .eq_ignore_ascii_case("not authorized")
      })
}

#[cfg(test)]
#[test]
fn a_closed_target_is_not_a_dead_token() {
   assert!(target_not_authorized(
      r#"{"request":"\/1.1\/friends\/ids.json","error":"Not authorized."}"#
   ));
   // X's verdict on the token itself still benches the account, and so does
   // any 401 whose body is not exactly this refusal.
   for dead in [
      r#"{"errors":[{"code":32,"message":"Could not authenticate you."}]}"#,
      r#"{"errors":[{"code":89,"message":"Invalid or expired token."}]}"#,
      r#"{"request":"\/1.1\/friends\/ids.json","error":"Not authorized.","errors":[{"code":89}]}"#,
      r#"{"error":"Not authorized."}"#,
      r#"{"request":"\/1.1\/friends\/ids.json","error":"Something else."}"#,
      "",
      "<html>401</html>",
   ] {
      assert!(!target_not_authorized(dead), "{dead}");
   }
}

/// The endpoint of a call an account makes about itself, whichever of X's
/// clients it goes out as.
fn own_endpoint(key: &str) -> &str {
   key.strip_prefix(ANDROID_PREFIX).unwrap_or(key)
}

fn is_settings_not_found(endpoint: &str, body: &str) -> bool {
   own_endpoint(endpoint) == endpoints::ACCOUNT_SETTINGS && twitter_error_code(body) == Some(34)
}

fn is_settings_probe_endpoint(endpoint: &str) -> bool {
   let endpoint = own_endpoint(endpoint);
   endpoint == endpoints::ACCOUNT_SETTINGS
      || endpoint == endpoints::VERIFY_CREDENTIALS
      || endpoint == endpoints::SEARCH_SAFETY
      || endpoint.starts_with("strato/")
}

/// What a 403 code 64 on `endpoint` says about the account that was refused.
fn refusal_probe(endpoint: &str) -> SuspensionProbe {
   let name = operation_name(endpoint);
   if is_settings_probe_endpoint(endpoint) {
      SuspensionProbe::Settings
   } else if is_community_op(name) {
      SuspensionProbe::Communities
   } else if is_list_op(name) {
      SuspensionProbe::Lists
   } else if is_suspended_closed_profile_op(name) {
      SuspensionProbe::ProfileTimeline
   } else {
      SuspensionProbe::Data
   }
}

#[cfg(test)]
#[test]
fn a_refused_community_call_is_told_from_a_refused_read() {
   for community in [
      endpoints::GRAPH_COMMUNITY,
      endpoints::GRAPH_COMMUNITY_TWEETS,
      endpoints::GRAPH_COMMUNITY_MEDIA,
      endpoints::GRAPH_COMMUNITY_HASHTAGS,
      endpoints::GRAPH_COMMUNITY_MEMBERS,
      endpoints::GRAPH_COMMUNITY_MODERATORS,
   ] {
      assert_eq!(
         refusal_probe(community),
         SuspensionProbe::Communities,
         "{community}"
      );
   }
   // A query id X has moved on from is the same operation.
   assert_eq!(
      refusal_probe("someOtherId/CommunityQuery"),
      SuspensionProbe::Communities
   );
   for list in [
      endpoints::GRAPH_LIST_BY_ID,
      endpoints::GRAPH_LIST_BY_SLUG,
      endpoints::GRAPH_LIST_TWEETS,
      endpoints::GRAPH_LIST_MEMBERS,
      "someOtherId/ListLatestTweetsTimeline",
   ] {
      assert_eq!(refusal_probe(list), SuspensionProbe::Lists, "{list}");
   }
   for profile_op in [
      endpoints::GRAPH_USER_TWEETS,
      endpoints::GRAPH_USER,
      endpoints::GRAPH_USER_TWEETS_AND_REPLIES,
      endpoints::GRAPH_USER_TWEETS_AND_REPLIES_V2,
      endpoints::GRAPH_USER_ORIGINALS,
      endpoints::GRAPH_USER_REPLIES,
      endpoints::GRAPH_USER_MEDIA,
      endpoints::GRAPH_TWEET_DETAIL,
      endpoints::GRAPH_TWEETS_BY_IDS,
      endpoints::GRAPH_FOLLOWERS,
      endpoints::GRAPH_FOLLOWING,
      endpoints::GRAPH_GENERIC_TIMELINE,
   ] {
      assert_eq!(
         refusal_probe(profile_op),
         SuspensionProbe::ProfileTimeline,
         "{profile_op}"
      );
   }
   for read in [
      endpoints::GRAPH_USER_BY_ID,
      endpoints::GRAPH_PROFILE_SPOTLIGHTS,
      endpoints::GRAPH_USER_MEDIA_V2,
      endpoints::GRAPH_USER_REPOSTS,
      endpoints::GRAPH_RETWEETERS,
      endpoints::GRAPH_SEARCH_TIMELINE,
      endpoints::GRAPH_AUDIO_SPACE,
   ] {
      assert_eq!(refusal_probe(read), SuspensionProbe::Data, "{read}");
   }
   assert_eq!(
      refusal_probe(endpoints::ACCOUNT_SETTINGS),
      SuspensionProbe::Settings
   );
}

#[cfg(test)]
#[test]
fn code_34_is_special_only_for_account_settings() {
   let missing = r#"{"errors":[{"code":34}]}"#;
   assert!(is_settings_not_found(endpoints::ACCOUNT_SETTINGS, missing));
   assert!(is_settings_not_found(android::SETTINGS_KEY, missing));
   assert!(!is_settings_not_found(
      endpoints::GRAPH_SEARCH_TIMELINE,
      missing
   ));
   assert!(!is_settings_not_found(endpoints::ACCOUNT_SETTINGS, ""));
   assert!(!is_settings_not_found(
      endpoints::ACCOUNT_SETTINGS,
      r#"{"errors":[{"code":64}]}"#
   ));
}

#[cfg(test)]
#[test]
fn auxiliary_endpoints_use_settings_suspension_probe() {
   assert!(is_settings_probe_endpoint(endpoints::ACCOUNT_SETTINGS));
   assert!(is_settings_probe_endpoint(endpoints::VERIFY_CREDENTIALS));
   assert!(is_settings_probe_endpoint(endpoints::SEARCH_SAFETY));
   assert!(is_settings_probe_endpoint(endpoints::STRATO_TRANSLATE));
   // As the app's they are the same two calls, and none of its queries is.
   for own in [android::SETTINGS_KEY, android::SAFETY_KEY] {
      assert!(is_app_call(own) && is_settings_probe_endpoint(own), "{own}");
      assert_eq!(refusal_probe(own), SuspensionProbe::Settings, "{own}");
   }
   for query in android::QUERIES {
      assert!(!is_settings_probe_endpoint(query.key), "{}", query.key);
   }
   assert!(!is_settings_probe_endpoint(
      endpoints::GRAPH_SEARCH_TIMELINE
   ));
   assert!(!is_settings_probe_endpoint(endpoints::GRAPH_USER_TWEETS));
}

/// The body an answer was read from.
#[derive(Clone)]
pub(super) enum AnswerBody {
   /// The text of it.
   Text(Bytes),
   /// X's Android app's, in the web client's shape ([`android::web_answer`]).
   /// Hardly anything asks for the text of one, so it has none until then.
   Tree(Arc<serde_json::Value>),
}

impl AnswerBody {
   fn envelope<T: DeserializeOwned>(&self) -> serde_json::Result<GqlResponse<T>> {
      match self {
         Self::Text(bytes) => serde_json::from_slice(bytes),
         Self::Tree(tree) => GqlResponse::deserialize(&**tree),
      }
   }

   pub(super) fn text(&self) -> Bytes {
      match self {
         Self::Text(bytes) => bytes.clone(),
         Self::Tree(tree) => Bytes::from(tree.to_string()),
      }
   }
}

const INFLIGHT_SHARDS: usize = 64;

#[derive(Clone)]
pub(super) enum InflightAnswer {
   Pending,
   Body(AnswerBody),
   Forbidden,
}

type InflightShard = StdMutex<HashMap<String, watch::Sender<InflightAnswer>>>;

fn inflight_shard_index(key: &str) -> usize {
   let mut hash = 0xCBF2_9CE4_8422_2325_u64;
   for byte in key.as_bytes() {
      hash ^= u64::from(*byte);
      hash = hash.wrapping_mul(0x100_0000_01B3);
   }
   let mixed = (hash ^ (hash >> 33)).wrapping_mul(0xFF51_AFD7_ED55_8CCD);
   usize::try_from((mixed >> 58) % (INFLIGHT_SHARDS as u64)).unwrap_or(0)
}

struct InflightCoalescer {
   shards: Box<[InflightShard]>,
}

impl InflightCoalescer {
   fn new() -> Self {
      let shards = iter::repeat_with(|| StdMutex::new(HashMap::new()))
         .take(INFLIGHT_SHARDS)
         .collect::<Vec<_>>()
         .into_boxed_slice();
      Self { shards }
   }

   fn join_or_lead(self: &Arc<Self>, key: String) -> InflightTicket {
      let shard_index = inflight_shard_index(&key);
      let mut map = self.shards[shard_index]
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      if let Some(tx) = map.get(&key) {
         let rx = tx.subscribe();
         drop(map);
         return InflightTicket::Follower(rx);
      }
      let (tx, _rx) = watch::channel(InflightAnswer::Pending);
      map.insert(key.clone(), tx.clone());
      drop(map);
      InflightTicket::Leader(InflightGuard {
         coalescer: Arc::clone(self),
         shard_index,
         key,
         tx: Some(tx),
      })
   }

   fn remove_at(&self, shard_index: usize, key: &str) {
      if let Ok(mut map) = self.shards[shard_index].lock() {
         map.remove(key);
      }
   }

   #[cfg(test)]
   fn len(&self) -> usize {
      self
         .shards
         .iter()
         .map(|shard| {
            shard
               .lock()
               .unwrap_or_else(std::sync::PoisonError::into_inner)
               .len()
         })
         .sum()
   }

   #[cfg(test)]
   fn is_empty(&self) -> bool {
      self.len() == 0
   }
}

pub(super) enum InflightTicket {
   Leader(InflightGuard),
   Follower(watch::Receiver<InflightAnswer>),
}

impl InflightTicket {
   /// Followers can fetch independently if the leader disappears without an
   /// answer. A denial is an answer and must not poll the follower's request.
   async fn resolve<T: DeserializeOwned>(
      self,
      request: impl Future<Output = Result<(T, AnswerBody)>>,
   ) -> Result<(T, AnswerBody)> {
      match self {
         Self::Leader(guard) => {
            let result = request.await;
            match &result {
               Ok((_, body)) => guard.complete(InflightAnswer::Body(body.clone())),
               Err(Error::UpstreamForbidden) => guard.complete(InflightAnswer::Forbidden),
               Err(_) => {},
            }
            result
         },
         Self::Follower(mut rx) => {
            if rx.changed().await.is_ok() {
               let answer = rx.borrow_and_update().clone();
               match answer {
                  InflightAnswer::Forbidden => return Err(Error::UpstreamForbidden),
                  InflightAnswer::Body(body) => {
                     if let Ok(parsed) = ApiClient::parse_coalesced(&body) {
                        return Ok((parsed, body));
                     }
                  },
                  InflightAnswer::Pending => {},
               }
            }
            request.await
         },
      }
   }
}

pub(super) struct InflightGuard {
   coalescer:   Arc<InflightCoalescer>,
   shard_index: usize,
   key:         String,
   tx:          Option<watch::Sender<InflightAnswer>>,
}

impl InflightGuard {
   fn complete(mut self, answer: InflightAnswer) {
      self.coalescer.remove_at(self.shard_index, &self.key);
      if let Some(tx) = self.tx.take() {
         let _ = tx.send(answer);
      }
   }
}

impl Drop for InflightGuard {
   fn drop(&mut self) {
      if self.tx.is_some() {
         self.coalescer.remove_at(self.shard_index, &self.key);
      }
   }
}

/// The `x-attest-token` each account holds, and the lock its mint is made
/// under, so that calls made at once wait for one mint.
#[derive(Default)]
struct AttestState {
   tokens:  HashMap<i64, AttestCached>,
   minting: HashMap<i64, Arc<tokio::sync::Mutex<()>>>,
   /// What accounts carry now in place of the guest token they signed up
   /// under, and the lock each asks X for the next one under.
   guests:  HashMap<i64, HeldGuest>,
   asking:  HashMap<i64, Arc<tokio::sync::Mutex<()>>>,
}

/// A guest token asked for in place of the one an account signed up under.
struct HeldGuest {
   /// `None` when X gave none, or refused the last one.
   token:       Option<Arc<str>>,
   /// While there is none, X is not asked before this, in unix milliseconds.
   retry_at_ms: i64,
}

/// What an account does for a guest token on its next call.
#[derive(Debug, PartialEq, Eq)]
enum Guest {
   Carry(Arc<str>),
   /// X gave none a moment ago. The app sends none either once it has been
   /// restarted signed in, and X answers its searches.
   Without,
   Ask,
}

impl Guest {
   /// `held` takes the place of `own`, the one the account signed up under.
   fn next(own: &str, held: Option<&HeldGuest>, now_ms: i64) -> Self {
      let token = match held {
         None => Some(Arc::from(own)),
         Some(held) if held.token.is_none() && now_ms < held.retry_at_ms => return Self::Without,
         Some(held) => held.token.clone(),
      };
      token
         .filter(|token| android::guest_is_live(token, now_ms))
         .map_or(Self::Ask, Self::Carry)
   }
}

/// What an answer with no token in it says of the key it was asked by.
fn unminted(said: &serde_json::Value) -> Unminted {
   let code = said
      .pointer("/errors/0/code")
      .and_then(serde_json::Value::as_i64);
   if code.is_some_and(|code| NOT_THE_KEY.contains(&code)) {
      Unminted::Unanswered
   } else {
      Unminted::Refused
   }
}

fn now_ms() -> i64 {
   (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

#[derive(Clone)]
struct AttestCached {
   token:      Arc<str>,
   /// 0 once X has refused the token.
   expires_at: i64,
   /// 0 for one that was minted before this start, or came with the account.
   minted_at:  i64,
   /// The phone X minted it for. It is not sent from another.
   device:     super::attestation::Device,
   /// The key X enrolled for it, which signs what the phone posts and has the
   /// next token minted.
   key:        Arc<super::attestation::Forged>,
}

impl AttestCached {
   /// As it is kept for the next start.
   fn kept(&self) -> Option<crate::types::Attestation> {
      Some(crate::types::Attestation {
         private_key: self.key.private_key()?,
         token:       self.token.to_string(),
         expires_at:  self.expires_at,
      })
   }
}

/// Why X minted no token by a key.
enum Unminted {
   /// It said nothing of the key: no answer, or one about something else.
   Unanswered,
   Refused,
}

/// Who makes an attestation call, and where from.
struct AttestCaller<'a> {
   credentials: &'a crate::types::SessionCredentials,
   device:      &'a super::attestation::Device,
   guest:       &'a str,
   via:         &'a Egress,
   /// The token a phone still holds and its key, when it is renewing it.
   held:        Option<(Arc<str>, Arc<super::attestation::Forged>)>,
}

/// Twitter/X API client.
#[derive(Clone)]
pub struct ApiClient {
   pub(crate) client:              HttpClient,
   /// The same exits as X's Android app reaches them, for the calls that go
   /// out as its.
   pub(super) app:                 HttpClient,
   /// Operator keyboxes, and the phone each account presents through them.
   keyboxes:                       Arc<crate::keyboxes::KeyboxPool>,
   /// Per-account `x-attest-token`, minted when a call first needs it and kept
   /// for its hour. Empty while no keybox is usable: the header is then left
   /// out.
   attest:                         Arc<StdMutex<AttestState>>,
   /// Cover traffic that makes a search account look like a live app, not a
   /// bare scraper ([`super::liveness`]).
   liveness:                       Arc<super::liveness::Liveness>,
   /// Configurable per-account pacing for clearing NSFW / search-safety
   /// filters ([`super::filters`]).
   filter_sync:                    Arc<super::filters::FilterSync>,
   /// Configurable per-account pacing for `search_check` verification probes
   /// ([`super::search_check`]).
   search_check:                   Arc<super::search_check::SearchCheck>,
   pub(crate) sessions:            SessionPool,
   /// Where the keys of imported phones are kept from one start to the next.
   accounts:                       AccountStore,
   proxies:                        Option<Arc<ProxyPool>>,
   tid:                            TidClient,
   operations:                     Operations,
   budget:                         ClientBudget,
   /// Retweeter lists per caller, on whatever `clientBudget` says.
   list_budget:                    ClientBudget,
   pub(crate) tid_enabled:         bool,
   denylist:                       super::search_denylist::SearchDenylist,
   latency:                        Arc<Latency>,
   hedges:                         Arc<Semaphore>,
   /// Which call served each first profile page, reported every minute.
   timeline_routes:                Arc<TimelineRoutes>,
   /// How far the minute's fallback share is past the flood trigger. The
   /// Anti-DDoS gate reads it on every request.
   pressure:                       Arc<Pressure>,
   /// Coalesces identical concurrent in-flight GraphQL calls; entries live
   /// only while the upstream request is in flight and are removed on drop.
   inflight:                       Arc<InflightCoalescer>,
   telemetry:                      Option<crate::stats::StatsStore>,
   /// Cloudflare JSD solver + the circuit breaker that disables it after one
   /// failure. Search attaches the `cf_clearance` it mints.
   clearance:                      super::clearance::ClearanceGate,
   pub(crate) cookies:             Arc<Jar>,
   /// Set when accounts arrive through `/import`, so their filters are turned
   /// off as soon as they are in the pool instead of on the next rescan.
   pub(crate) filter_wakeup:       Arc<tokio::sync::Notify>,
   /// Set when accounts arrive through `/import` or an operator moves some
   /// into a search pool, so unverified search accounts are checked right
   /// away instead of waiting for the next periodic scan. An account the pool
   /// itself moves there is checked alone, as it arrives
   /// ([`SessionPool::search_arrivals`]).
   pub(crate) search_check_wakeup: Arc<tokio::sync::Notify>,
   /// Wakes the account reconciliation task immediately after `/import`.
   reconcile_wakeup:               Arc<tokio::sync::Notify>,
   /// The verb a cookie session sends each query as: `[graphqlMethods]` to
   /// begin with, then whatever an operator saved on `/admin/stats/pacing`.
   /// The pool holds the same handle.
   methods:                        RequestMethods,
   /// Search-only residential proxy pool. Search accounts leave through
   /// their assigned provider's sticky session; everything else keeps the
   /// SOCKS5 exits.
   pub(super) residential:         ResidentialProxies,
   /// The time zone each account says its browser is in, in the `timezone`
   /// header X's web client sends on every call.
   timezones:                      Timezones,
   /// Asks an exit where it is, where that is what the accounts say. A
   /// client of its own: it holds no account's cookies, so none is shown to
   /// what is asked, and it knows no pool of exits, so an answer from a
   /// lookup can never park one or be sent again through another.
   lookups:                        HttpClient,
   /// Settings for linking imported Grok Plus accounts to X accounts.
   pub(crate) grok_link_config:    crate::config::GrokLinkConfig,
   /// Set from `main` so background reconciles adopt newer app releases when
   /// phone-created accounts arrive outside `/import/admin`.
   android_version:                Arc<std::sync::OnceLock<Arc<crate::android_version::AppVersion>>>,
}

impl ApiClient {
   /// Identity headers (user agent, client hints, languages, encodings) come
   /// from each session's browser profile, so none are set here.
   pub async fn new(
      config: &Config,
      sessions: SessionPool,
      proxies: Option<ProxyPool>,
      fallback_proxies: Vec<ProxyConfig>,
      accounts: AccountStore,
      residential: ResidentialProxies,
   ) -> Result<Self> {
      // Direct first, on the server's own address. apiProxy is only the
      // residential exit used after an HTML 429.
      let mut client = HttpClient::new("", "", Purpose::Api);
      if !config.config.api_proxy.is_empty() {
         client = client.with_fallback_proxy(&config.config.api_proxy, &config.config.proxy_auth);
      } else if let Some(ref pool) = proxies {
         client = client.with_default_proxy(pool.first());
      }
      if let Some(ref pool) = proxies {
         client = client.with_primary_proxies(pool.all());
      }
      if !fallback_proxies.is_empty() {
         client = client.with_fallback_proxies(fallback_proxies);
      }
      // Every account keeps the cookies X hands it, so a `guest_id` or `twid`
      // set on one answer is sent back on the next call instead of being
      // dropped. Nothing is fetched to fill this: it only reads the responses
      // the calls in hand already receive.
      let cookies = Jar::from_store(&accounts).await?;
      cookies.spawn_flusher(accounts.clone());
      client = client.with_cookies(Arc::clone(&cookies));

      let proxies = proxies.map(Arc::new);
      let operations = Operations::load();
      // The script chunks are fetched by a client of their own, and it leaves
      // through the same exits as everything else: abs.twimg.com is X's edge,
      // and a chunk fetched from this host's own address is a signal a browser
      // never sends.
      let mut scripts = HttpClient::new("", "", Purpose::Script);
      if let Some(ref pool) = proxies {
         scripts = scripts.with_primary_proxies(pool.all());
      }
      let tid = TidClient::new(
         client.clone(),
         scripts,
         sessions.clone(),
         proxies.clone(),
         operations.clone(),
      );

      let denylist_path = std::env::var("TEAPOT_SEARCH_DENYLIST")
         .unwrap_or_else(|_| "search-denylist.json".to_owned());
      // Accounts that arrive through `/import` are reconciled into the pool
      // immediately when woken or every ten seconds; `filter_wakeup` tells
      // the filter sync they are there and `search_check_wakeup` wakes the
      // search audit so newly imported search accounts do not wait half an hour.
      let filter_wakeup = Arc::new(tokio::sync::Notify::new());
      let search_check_wakeup = Arc::new(tokio::sync::Notify::new());
      let reconcile_wakeup = Arc::new(tokio::sync::Notify::new());
      let android_version = Arc::new(std::sync::OnceLock::new());
      // One handle on the verbs, held with the pool that reports by them.
      // The file's choice to begin with: `graphql_methods` puts the one an
      // operator saved in force before the first request is served.
      let methods = sessions.request_methods().clone();
      methods.set(config.graphql_methods.verbs());
      // X's edge bans an exit, not an account. The pool is told how many
      // exits there are and which each account leaves through, before the
      // first call is handed out.
      sessions
         .exit_limits()
         .set_exits(proxies.as_ref().map_or(1, |pool| pool.ports().len()));
      Self::assign_exits(&sessions, proxies.as_deref());
      Self::spawn_account_reconcile(
         accounts.clone(),
         sessions.clone(),
         Arc::clone(&cookies),
         Arc::clone(&filter_wakeup),
         Arc::clone(&search_check_wakeup),
         Arc::clone(&reconcile_wakeup),
         residential.clone(),
         proxies.clone(),
         Arc::clone(&android_version),
      );

      Ok(Self {
         accounts,
         app: client.for_app(),
         keyboxes: crate::keyboxes::KeyboxPool::open().await,
         attest: Arc::default(),
         liveness: super::liveness::Liveness::open().await,
         filter_sync: super::filters::FilterSync::open().await,
         search_check: super::search_check::SearchCheck::open().await,
         client,
         sessions,
         proxies,
         tid,
         operations,
         budget: ClientBudget::new(config.config.client_budget),
         list_budget: ClientBudget::with_tiers(true, &budget::LIST_PAGE_TIERS),
         tid_enabled: !config.config.disable_tid,
         denylist: super::search_denylist::SearchDenylist::load(denylist_path),
         latency: Arc::new(Latency::default()),
         hedges: Arc::new(Semaphore::new(MAX_HEDGES)),
         timeline_routes: Arc::new(TimelineRoutes::default()),
         // The file's limits to begin with. `gate` puts the ones an operator
         // saved on the dashboard in force before the first minute is judged.
         pressure: Arc::new(Pressure::with_limits(crate::gate::limits(
            &config.anti_ddos,
            config.turnstile.configured(),
         ))),
         inflight: Arc::new(InflightCoalescer::new()),
         telemetry: None,
         clearance: super::clearance::ClearanceGate::new(config.config.search_clearance),
         cookies,
         filter_wakeup,
         search_check_wakeup,
         reconcile_wakeup,
         methods,
         residential,
         timezones: Timezones::new(
            &config.config.timezone,
            config.config.timezone_from_exit,
            &config.config.timezone_lookup,
         )
         .map_err(Error::InvalidConfig)?,
         lookups: HttpClient::new("", "", Purpose::Api),
         grok_link_config: config.grok_link.clone(),
         android_version,
      })
   }

   /// The `timezone` header this account's calls carry, as X's web client
   /// sends it: the configured zone, or, where exits are asked where they
   /// are, the zone of the exit the account's work leaves through.
   ///
   /// A browser's zone does not follow its address from one call to the
   /// next, so an account says one zone on all it does: a search account
   /// that of the residential session its searches leave through, any other
   /// that of the exit it is pinned to. The first call through an exit
   /// waits a moment for it to say where it is; one that does not answer
   /// in that time has the configured zone said for it.
   pub(super) async fn timezone_header(&self, session_id: i64) -> Option<header::HeaderValue> {
      if !self.timezones.from_exit() {
         return self.timezones.configured();
      }
      let residential = self
         .sessions
         .is_search_session(session_id)
         .then(|| self.search_proxy_for(session_id))
         .flatten();
      let egress = residential.map_or_else(
         || self.egress_for_id(session_id),
         |proxy| {
            Egress {
               session: session_id,
               proxy:   Some(proxy),
            }
         },
      );
      let exit = exit_name(&egress);
      if let Some(zone) = self.timezones.settled(&exit) {
         return Some(zone);
      }
      if self.timezones.should_ask(&exit) {
         self.ask_where(exit.clone(), egress);
      }
      self
         .timezones
         .first_answer(&exit, FIRST_ZONE_WAIT)
         .await;
      self.timezones.header(&exit)
   }

   /// Ask one exit, through itself, where it is, and keep its zone. It is
   /// asked off the path of the call that found it unasked, so the asking
   /// outlives that call.
   fn ask_where(&self, exit: String, egress: Egress) {
      let (zones, lookups) = (self.timezones.clone(), self.lookups.clone());
      tokio::spawn(async move {
         let answer = what_exit_says(&lookups, zones.lookup(), &egress).await;
         // Its host and port only: a residential exit's name is its login.
         let (host, port) = egress
            .proxy
            .as_ref()
            .map_or(("direct", 0), |proxy| (proxy.host.as_str(), proxy.port));
         match zones.answered(&exit, answer.as_deref()) {
            Some(zone) => {
               tracing::info!(
                  host,
                  port,
                  zone,
                  "an exit said where it is; its accounts say that time zone"
               );
            },
            None => {
               tracing::warn!(
                  host,
                  port,
                  fallback = zones
                     .header(&exit)
                     .as_ref()
                     .and_then(|zone| zone.to_str().ok())
                     .unwrap_or_default(),
                  "an exit could not be asked where it is; its accounts say the zone they said, \
                   and it is asked again later"
               );
            },
         }
      });
   }

   /// Ask every exit of the pool where it is, and wait a moment for what
   /// they answer, before the accounts on them are handed calls. Nothing is
   /// asked, and nothing waited for, where every account says the
   /// configured zone.
   pub async fn learn_exit_zones(&self) {
      if !self.timezones.from_exit() {
         return;
      }
      let exits = self
         .proxies
         .as_ref()
         .map_or_else(|| vec![None], |pool| pool.all().into_iter().map(Some).collect());
      let mut asked = Vec::with_capacity(exits.len());
      for proxy in exits {
         let egress = Egress { session: 0, proxy };
         let exit = exit_name(&egress);
         if self.timezones.should_ask(&exit) {
            self.ask_where(exit.clone(), egress);
         }
         asked.push(exit);
      }
      let _ = timeout(FIRST_ZONE_WAIT * 2, async {
         for exit in &asked {
            self.timezones.first_answer(exit, FIRST_ZONE_WAIT * 2).await;
         }
      })
      .await;
      let answered = asked
         .iter()
         .filter(|exit| self.timezones.settled(exit).is_some())
         .count();
      tracing::info!(
         exits = asked.len(),
         answered,
         lookup = self.timezones.lookup(),
         "exits asked where they are, for the time zone their accounts say"
      );
   }

   /// The search-only residential proxy pool, for startup assignment.
   #[must_use]
   pub fn residential(&self) -> &ResidentialProxies {
      &self.residential
   }

   /// The verb each GraphQL query goes out as, for the page that sets it.
   #[must_use]
   pub const fn request_methods(&self) -> &RequestMethods {
      &self.methods
   }

   pub(crate) fn with_telemetry(mut self, telemetry: Option<crate::stats::StatsStore>) -> Self {
      self.telemetry = telemetry;
      self
   }

   pub(crate) fn with_android_version(
      self,
      version: Arc<crate::android_version::AppVersion>,
   ) -> Self {
      let _ = self.android_version.set(version);
      self
   }

   /// The pool-pressure verdict the Anti-DDoS gate reads.
   #[must_use]
   pub fn pressure(&self) -> &Arc<Pressure> {
      &self.pressure
   }

   /// The clearance flow's state, for the admin dashboard.
   #[must_use]
   pub fn clearance_status(&self) -> super::clearance::ClearanceStatus {
      self.clearance.status()
   }

   /// Before a search, make sure this session holds a fresh `cf_clearance`.
   ///
   /// Solving visits x.com, reads Cloudflare's JSD challenge and posts the
   /// oneshot; the cookie it returns lands in the session's jar and is sent on
   /// the search that follows. This is best-effort and never blocks search: a
   /// session that already has a fresh cookie, a non-Chrome identity, a failed
   /// solve in the last minute, or a tripped breaker returns at once. A
   /// changed challenge trips the breaker, and so does a long run of other
   /// failures. After that no further x.com clearance requests are made and
   /// search continues without the cookie.
   pub(crate) async fn ensure_search_clearance(&self, session: &SessionLease) {
      if session.kind != SessionKind::Cookie || !self.clearance.should_solve(session.id) {
         return;
      }
      // The JSD payload describes a Chrome desktop; only mint for Chrome
      // sessions so the token names the browser the requests present as.
      let identity = super::browser::identity_for(session.id);
      if identity.engine != super::browser::Engine::Chrome {
         return;
      }
      let Some(user_agent) = super::browser::profile_header(session.id, "user-agent") else {
         return;
      };
      let info = super::clearance::ClientInfo {
         user_agent,
         accept: super::browser::profile_header(session.id, "accept").unwrap_or_default(),
         sec_ch_ua: super::browser::profile_header(session.id, "sec-ch-ua").unwrap_or_default(),
         sec_ch_ua_platform: super::browser::profile_header(session.id, "sec-ch-ua-platform")
            .unwrap_or_else(|| super::browser::sec_ch_ua_platform(identity.os)),
         navigator_platform: super::browser::navigator_platform(identity.os).to_owned(),
      };

      // One solve at a time. Re-check under the permit: a sibling may have
      // minted for this session, or tripped the breaker, while we waited.
      let _permit = self.clearance.solve_permit().await;
      if !self.clearance.should_solve(session.id) {
         return;
      }
      self.clearance.record_attempt();
      // The clearance cookie is minted for a search, so it leaves through
      // the same residential exit the search itself will use.
      let egress = self.egress_for_search(session);
      let target = super::clearance::ClearanceTarget::x_com();
      match super::clearance::solve(&self.client, &egress, &info, &target).await {
         Ok(_cookie) => {
            self.clearance.mark_ok(session.id);
            tracing::info!(session_id = session.id, "cf_clearance minted for search");
         },
         Err(err) if err.is_changed() => {
            // Cloudflare changed the challenge: every solve would fail the same
            // way, so disable the whole flow until restart (one strike).
            let reason = err.reason();
            self.clearance.record_failure(&err);
            self.clearance.trip(reason);
            tracing::warn!(
               session_id = session.id,
               reason = %reason,
               "cf_clearance challenge changed; disabling the clearance flow until restart"
            );
         },
         Err(err) => {
            // A one-off (bad response, network blip, declined mint): keep the
            // flow alive and let another session retry. Only a long streak of
            // these trips the breaker, so a persistent fault stops hammering.
            // The HTML shell is the exception: it arrives in bursts and must
            // not move the streak, and this session waits out a backoff so the
            // next search does not immediately fetch it again.
            self.clearance.defer_retry(session.id);
            let reason = err.reason();
            let streak = self.clearance.record_failure(&err);
            if err.is_shell() {
               tracing::info!(
                  session_id = session.id,
                  reason = %reason,
                  "cf_clearance solve skipped (html shell); flow stays enabled"
               );
               return;
            }
            if streak >= super::clearance::max_failure_streak() {
               self.clearance.trip(&format!(
                  "{streak} consecutive clearance failures; last: {reason}"
               ));
               tracing::warn!(
                  session_id = session.id,
                  streak,
                  reason = %reason,
                  "too many consecutive cf_clearance failures; disabling the clearance flow until restart"
               );
            } else {
               tracing::info!(
                  session_id = session.id,
                  streak,
                  reason = %reason,
                  "cf_clearance solve failed (transient); flow stays enabled"
               );
            }
         },
      }
   }

   pub(crate) async fn cookie_snapshot(&self, session_id: i64) -> Option<Vec<EditorCookie>> {
      let (auth_token, ct0) = self.sessions.cookie_credentials(session_id)?;
      if auth_token.is_empty() {
         return None;
      }
      let cookies = self.cookies.snapshot(session_id).await;
      Some(super::cookies::export_cookies(cookies, auth_token, ct0))
   }

   pub(crate) async fn search_budget_estimate(&self) -> f64 {
      // The documented SearchTimeline budget is 50 calls in 15 minutes. The
      // account auto-buyer reads the same count, so the ceiling it acts on
      // is the one the dashboard shows.
      self.sessions.search_capacity().calls_per_minute()
   }

   /// Wake the account reconciliation task so newly imported accounts join the
   /// live pool without waiting for the periodic tick.
   pub fn wake_account_reconcile(&self) {
      self.reconcile_wakeup.notify_one();
   }

   /// Wake the search check task so newly added search accounts start verifying
   /// without waiting for the periodic scan.
   pub fn wake_search_check(&self) {
      self.search_check_wakeup.notify_one();
   }

   /// Tell the pool which exit each account leaves through, by the exit's
   /// place among the pool's ports. With no pool there is one address, and
   /// every account's exit is the first, as the pool takes it to be.
   fn assign_exits(pool: &SessionPool, proxies: Option<&ProxyPool>) {
      let Some(proxies) = proxies else {
         return;
      };
      let ports = proxies.ports();
      pool.assign_exits(|id| {
         ports
            .binary_search(&proxies.port_for(id))
            .ok()
            .and_then(|at| u16::try_from(at).ok())
      });
   }

   #[expect(
      clippy::too_many_arguments,
      reason = "the reconcile task owns a handle on each thing an imported account is added to"
   )]
   fn spawn_account_reconcile(
      store: AccountStore,
      pool: SessionPool,
      cookies: Arc<Jar>,
      filter_wakeup: Arc<tokio::sync::Notify>,
      search_check_wakeup: Arc<tokio::sync::Notify>,
      reconcile_wakeup: Arc<tokio::sync::Notify>,
      residential: ResidentialProxies,
      proxies: Option<Arc<ProxyPool>>,
      android_version: Arc<std::sync::OnceLock<Arc<crate::android_version::AppVersion>>>,
   ) {
      tokio::spawn(async move {
         let mut every = interval(ACCOUNT_RECONCILE_EVERY);
         every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
         every.tick().await;
         loop {
            tokio::select! {
               _ = every.tick() => {},
               () = reconcile_wakeup.notified() => {},
            }
            match Self::reconcile_accounts(
               &store,
               &pool,
               &cookies,
               &residential,
               proxies.as_deref(),
               android_version.get(),
            )
            .await
            {
               Ok(0) => {},
               Ok(added) => {
                  tracing::info!(added, "added imported accounts to the live pool");
                  // The new accounts' exits, before they are handed a call.
                  Self::assign_exits(&pool, proxies.as_deref());
                  // New accounts hide NSFW media until their settings are
                  // written, and new search accounts need verification before
                  // serving visitors, so both background workers are woken.
                  filter_wakeup.notify_one();
                  search_check_wakeup.notify_one();
               },
               Err(err) => tracing::warn!("could not reconcile imported accounts: {err}"),
            }
         }
      });
   }

   async fn reconcile_accounts(
      store: &AccountStore,
      pool: &SessionPool,
      cookies: &Jar,
      residential: &ResidentialProxies,
      proxies: Option<&ProxyPool>,
      android_version: Option<&Arc<crate::android_version::AppVersion>>,
   ) -> Result<usize> {
      // Inventory is append-only for operational pools. Avoid fetching
      // credentials and cookies at steady state; compare operational_total()
      // against pool.len() so untouched reserve/selling/sold accounts never
      // enter SessionPool or trigger redundant loads.
      if store.stats().await?.operational_total() <= i64::try_from(pool.len()).unwrap_or(i64::MAX) {
         return Ok(0);
      }
      let known = pool
         .session_ids()
         .into_iter()
         .collect::<std::collections::HashSet<_>>();
      let mut new = store.load_operational().await?;
      new.retain(|session| !known.contains(&session.id));
      if new.is_empty() {
         return Ok(0);
      }
      // New search accounts get a matching signup residential provider (if
      // active, keeping their sticky signup session) or a random active
      // provider BEFORE entering the session pool, so `search_check` and
      // `filters` never jump a freshly registered account onto SOCKS5.
      // Accounts created on a `proxies.txt` exit keep their signup port directly.
      let maintain_signup = residential.maintain_signup_ip();
      let new_search_hints: Vec<(i64, Option<(String, String)>)> = new
         .iter()
         .filter(|session| crate::types::AccountPool::from_stored(&session.pool).is_search())
         .filter(|session| {
            !(maintain_signup
               && session
                  .signup
                  .as_deref()
                  .and_then(signup_proxies_txt_port)
                  .is_some_and(|port| proxies.is_some_and(|p| p.has_port(port))))
         })
         .map(|session| {
            let hint = session
               .signup
               .as_deref()
               .and_then(crate::types::Signup::proxy_hint)
               .map(|(prov, sess)| (prov.to_owned(), sess.to_owned()));
            (session.id, hint)
         })
         .collect();
      let signups: Vec<crate::types::Signup> = new
         .iter()
         .filter_map(|session| session.signup.as_deref().cloned())
         .collect();
      cookies
         .seed_imports(&new, store.load_cookies().await?)
         .await;
      residential.ensure_assignments_with_hints(
         new_search_hints
            .iter()
            .map(|(id, hint)| (*id, hint.as_ref().map(|(p, s)| (p.as_str(), s.as_str())))),
      );
      // ProxyPool's immutable legacy pins and deterministic mappings are
      // already defined for these ids. No lease can see an unbound slot.
      let added = pool.append_sessions(new).await;
      if added > 0 {
         if let Some(app_version) = android_version
            && !signups.is_empty()
            && app_version.adopt_from_signups(&signups).await
         {
            app_version.spawn_id_refresh();
         }
      }
      Ok(added)
   }

   /// Warm the transaction ID client and live GraphQL query IDs in the
   /// background at startup so the first user request does not block on them.
   pub fn spawn_tid_warmup(&self) {
      if !self.tid_enabled {
         return;
      }
      let tid = self.tid.clone();
      tokio::spawn(async move {
         tid.warmup().await;
      });
   }

   /// Log how long X takes per operation, how often a second copy went out
   /// and won, and which exits are parked. Exits are also ranked by how far
   /// their answers trail the fleet, and accounts on the slow ones go last.
   pub fn spawn_latency_report(&self) {
      let api = self.clone();
      tokio::spawn(async move {
         let mut every = interval(LATENCY_REPORT_EVERY);
         every.tick().await;
         loop {
            every.tick().await;
            for line in api.latency.report() {
               tracing::info!("upstream {line}");
            }
            if let Some(line) = log_events::report() {
               tracing::info!("upstream events {line}");
            }
            for line in api.sessions.queue_report().await {
               tracing::info!("account queue {line}");
            }
            for line in api.sessions.exit_limits().report(exit_limits::now_ms()) {
               tracing::info!("exit limits {line}");
            }
            let eligible_accounts = api.user_timeline_accounts().await;
            let report = api.timeline_routes.report(eligible_accounts);
            // A minute with no first page is still a minute of the window
            // the flood share is taken over.
            let (off_primary, total) = report
               .as_ref()
               .map_or((0, 0), |report| (report.off_primary, report.total));
            match api
               .pressure
               .observe(off_primary, total, crate::pressure::now())
            {
               Some(crate::pressure::Change::Raised { share, cause }) => {
                  let window_minutes = api.pressure.window_minutes();
                  let trigger = match cause {
                     crate::pressure::Cause::Spike => {
                        format!("flood over the last {window_minutes} min")
                     },
                     crate::pressure::Cause::Sustained => "sustained fallback streak".to_owned(),
                  };
                  tracing::warn!(
                     share,
                     cause = ?cause,
                     window_minutes,
                     hold_minutes = api.pressure.hold_minutes(),
                     "Anti-DDoS gate on ({trigger}): {share}% of profile pages ran past the \
                      account pool; every visitor is checked until the flood stops"
                  );
               },
               Some(crate::pressure::Change::Lifted) => {
                  tracing::info!("Anti-DDoS gate off: the pool keeps up with demand again");
               },
               None => {},
            }
            if let Some(report) = report {
               if report.fallback_needed {
                  tracing::warn!("profile timelines {}", report.line);
               } else {
                  tracing::info!("profile timelines {}", report.line);
               }
            }
            for (client, stack) in [("web", &api.client), ("Android app", &api.app)] {
               let parked = stack.parked_exits();
               if !parked.is_empty() {
                  tracing::info!(client, ?parked, "proxy exits parked (port, seconds left)");
               }
            }
         }
      });
      if self.proxies.is_none() {
         return;
      }
      let ranker = self.clone();
      tokio::spawn(async move {
         let mut every = interval(EXIT_RANK_EVERY);
         let mut going_last = Vec::new();
         loop {
            every.tick().await;
            let slow = ranker.latency.slow_exits();
            let mut ports = slow.iter().map(|&(port, _)| port).collect::<Vec<_>>();
            let accounts = ranker.sessions.mark_slow_exits(|id| {
               ranker
                  .pinned_port(id)
                  .is_some_and(|port| ports.contains(&port))
            });
            ports.sort_unstable();
            if ports == going_last {
               continue;
            }
            if slow.is_empty() {
               tracing::info!("every proxy exit answers in step with the fleet again");
            } else {
               tracing::info!(
                  ?slow,
                  accounts,
                  "proxy exits trail the fleet (port, ms behind); their accounts go last"
               );
            }
            going_last = ports;
         }
      });
   }

   /// The proxy port this account is pinned to, when there is a SOCKS pool.
   pub(super) fn pinned_port(&self, session_id: i64) -> Option<u16> {
      self.proxies.as_ref().map(|pool| pool.port_for(session_id))
   }

   pub(super) fn inflight_key(
      endpoint: &str,
      variables: &str,
      field_toggles: Option<&str>,
   ) -> String {
      format!(
         "{endpoint}\0{variables}\0{}",
         field_toggles.unwrap_or_default()
      )
   }

   pub(super) fn join_or_lead(&self, key: String) -> InflightTicket {
      self.inflight.join_or_lead(key)
   }

   fn parse_coalesced<T>(body: &AnswerBody) -> Result<T>
   where
      T: DeserializeOwned,
   {
      let resp = body
         .envelope::<T>()
         .map_err(|err| Error::Internal(format!("Response parse error: {err}")))?;
      resp
         .data
         .ok_or_else(|| Error::Internal("Response parse error: missing data".into()))
   }

   /// The browser and proxy a request for this session goes out as.
   /// Search sessions always share one sticky exit (`app_exit`) so GraphQL
   /// calls, telemetry, and `SearchTimeline` never split across datacenter and
   /// residential IPs.
   pub(crate) fn egress_for(&self, session: &SessionLease) -> Egress {
      self.app_exit(session.id)
   }

   pub(crate) fn egress_for_with_kind(&self, session: &SessionLease) -> (Egress, bool) {
      self.app_exit_with_kind(session.id)
   }

   pub(crate) fn egress_for_id(&self, session_id: i64) -> Egress {
      Egress {
         session: session_id,
         proxy:   self
            .proxies
            .as_ref()
            .map(|pool| pool.for_session(session_id)),
      }
   }

   /// The browser and proxy a `SearchTimeline` call for this session goes
   /// out as, along with whether it routes over a slower residential provider
   /// (which gets a longer header stall budget than datacenter exits).
   pub(crate) fn egress_for_search(&self, session: &SessionLease) -> Egress {
      self.search_egress_with_kind(session).0
   }

   fn search_egress_with_kind(&self, session: &SessionLease) -> (Egress, bool) {
      match self.search_proxy_for_count(session.id, session.prior_searches) {
         Some((proxy, is_residential)) => {
            (
               Egress {
                  session: session.id,
                  proxy:   Some(proxy),
               },
               is_residential,
            )
         },
         None => (self.egress_for_id(session.id), false),
      }
   }

   fn is_tapered_count(&self, searches_completed: u64) -> bool {
      let taper = self.residential.taper_after_searches();
      taper > 0 && searches_completed >= u64::from(taper)
   }

   fn search_proxy_for(&self, session_id: i64) -> Option<ProxyConfig> {
      self.search_proxy_for_with_kind(session_id).map(|(p, _)| p)
   }

   fn search_proxy_for_with_kind(&self, session_id: i64) -> Option<(ProxyConfig, bool)> {
      self.search_proxy_for_count(session_id, self.sessions.search_total_count(session_id))
   }

   fn search_proxy_for_count(
      &self,
      session_id: i64,
      searches_completed: u64,
   ) -> Option<(ProxyConfig, bool)> {
      resolve_search_proxy(
         &self.sessions,
         &self.residential,
         self.proxies.as_deref(),
         session_id,
         searches_completed,
      )
   }

   pub(crate) fn reconcile_residential_assignments(&self) {
      reconcile_residential_for_pool(&self.sessions, &self.residential, self.proxies.as_deref());
   }

   pub(crate) async fn bearer_and_tid(
      &self,
      session_id: i64,
      strict_per_session: bool,
      api_path: &str,
   ) -> (&'static str, Option<String>) {
      self
         .bearer_and_tid_for(session_id, strict_per_session, "GET", api_path)
         .await
   }

   /// Same as [`Self::bearer_and_tid`], with the method the request goes out
   /// as. X hashes the method into the transaction ID, so a POST signed with
   /// the GET variant is refused with a bodyless 404 or a bare code 34.
   pub(crate) async fn bearer_and_tid_for(
      &self,
      session_id: i64,
      strict_per_session: bool,
      method: &str,
      api_path: &str,
   ) -> (&'static str, Option<String>) {
      if !self.tid_enabled {
         return (endpoints::BEARER_TOKEN_NO_TID, None);
      }
      self
         .tid
         .generate_for_session(session_id, strict_per_session, method, api_path)
         .await
         .map_or((endpoints::BEARER_TOKEN_NO_TID, None), |tid| {
            (endpoints::BEARER_TOKEN, Some(tid))
         })
   }

   /// Check for API-level errors in the raw response bytes.
   ///
   /// For the GraphQL path the envelope is parsed once and its `errors` go
   /// through [`map_api_errors`](Self::map_api_errors) directly; this is for
   /// bodies that are only ever inspected for an error.
   pub(super) fn check_api_errors(bytes: &[u8]) -> Result<()> {
      #[derive(Deserialize)]
      struct ErrorCheck {
         #[serde(default)]
         errors: Vec<ApiError>,
      }

      let Ok(check) = serde_json::from_slice::<ErrorCheck>(bytes) else {
         return Ok(());
      };
      Self::map_api_errors(&check.errors)
   }

   /// Turn the first of X's `errors` into the matching [`Error`].
   fn map_api_errors(errors: &[ApiError]) -> Result<()> {
      let Some(error) = errors.first() else {
         return Ok(());
      };

      if is_denylisted(&error.message) {
         return Err(Error::SearchDenylisted);
      }

      if is_rate_limit_error(error) {
         return Err(Error::RateLimited);
      }

      if error.code == 214 && error.message.contains("Unknown request cursor") {
         return Err(Error::InvalidUrl(
            "This page has expired. Go back and try again.".into(),
         ));
      }

      if let Some(twitter_err) = TwitterError::from_code(error.code) {
         return match twitter_err {
            TwitterError::UserNotFound | TwitterError::NoUserMatches => {
               Err(Error::UserNotFound(error.message.clone()))
            },
            TwitterError::ProtectedUser => Err(Error::ProtectedUser(error.message.clone())),
            TwitterError::UserSuspended => Err(Error::UserSuspended(error.message.clone())),
            TwitterError::RateLimited => Err(Error::RateLimited),
            TwitterError::TweetNotFound
            | TwitterError::TweetUnavailable
            | TwitterError::NoStatusFound
            | TwitterError::TweetUnavailable421
            | TwitterError::TweetCensored => Err(Error::TweetNotFound(error.message.clone())),
            // 326 is *our* cookie session locked, not the profile the reader
            // opened. Mapping it to UserSuspended made live accounts look
            // banned until a refresh hit a different session.
            TwitterError::Locked | TwitterError::InvalidToken | TwitterError::BadToken => {
               Err(Error::SessionRejected(error.message.clone()))
            },
         };
      }

      Err(Error::TwitterApi(format!(
         "Error {}: {}",
         error.code, error.message
      )))
   }

   /// Make a GraphQL request to the Twitter API.
   ///
   /// Identical concurrent calls in flight at the same instant share one
   /// upstream request; the in-flight entry is removed immediately upon
   /// completion so nothing is stored in memory after the request finishes.
   async fn graphql_request<T>(
      &self,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
   ) -> Result<T>
   where
      T: DeserializeOwned,
   {
      self
         .graphql_answer(endpoint, variables, features, field_toggles)
         .await
         .map(|(data, _)| data)
   }

   /// The key a search is made under and, where the mode has one, the key
   /// it goes on to: the live [`crate::types::SearchRequestMode`].
   ///
   /// In `Both` mode a search is a `GET`, which is what X's web client
   /// sends: all 52 searches in the Chrome recordings of 2026-12-16 and
   /// 2026-12-18 are. The `POST` is what it goes on to, on another account,
   /// when the `GET` was refused or answered nothing, or no account has a
   /// `GET` left in its window. X keeps a window of 50 for each verb, so the
   /// mode has the room of both.
   ///
   /// Until 2026-12-18 it took the verbs in turn, and every second search
   /// was a `POST`, which no browser sends for this query.
   ///
   /// The mode is the web client's. X's Android app has one way to search,
   /// and a search that goes out as the app's has nothing to go on to.
   fn search_endpoint_order(&self) -> (&'static str, Option<&'static str>) {
      android::key_for(self.methods.send_as(), endpoints::GRAPH_SEARCH_TIMELINE).map_or_else(
         || search_order(self.sessions.search_pacing().effective_request_mode()),
         |app| (app, None),
      )
   }

   /// Bucket key used by operator probes and `search_check`. Phone-created
   /// accounts always probe as the Android app even when `SendAs` is `Web`.
   pub(super) fn search_probe_endpoint_for(&self, registered_phone: bool) -> &'static str {
      probe_search_key(&self.methods, &self.sessions, registered_phone)
   }

   /// [`graphql_request`](Self::graphql_request), and the body the answer was
   /// read from: what X sent, byte for byte, with only its compression undone.
   ///
   /// A caller that joined a request already in flight gets that request's
   /// successful body or the denial alone, never a refusal body.
   ///
   /// The body of a call that went out as X's Android app is in the web
   /// client's shape, and not X's own bytes. One that has to be X's own
   /// ([`android::as_web`]) is a request of its own and joins no other.
   async fn graphql_answer<T>(
      &self,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
   ) -> Result<(T, AnswerBody)>
   where
      T: DeserializeOwned,
   {
      let mut key = Self::inflight_key(endpoint, variables, field_toggles);
      if android::is_as_web() {
         key.insert_str(0, "web\0");
      }
      if endpoint.ends_with("/SearchTimeline") && budget::has_search_pass() {
         key.insert_str(0, "pass\0");
      }
      self
         .join_or_lead(key)
         .resolve(self.fetch_graphql_answer(endpoint, variables, features, field_toggles))
         .await
   }

   /// The key in force for a call that is made on one named account and has
   /// no second try: X's Android app's where calls go out as that, or else
   /// `endpoint` for a `GET`, its `POST` key for a `POST`, and each in turn
   /// for a query that goes out both ways.
   pub(super) fn query_key<'a>(&self, endpoint: &'a str) -> Cow<'a, str> {
      if let Some(app) = android::key_for(self.methods.send_as(), endpoint) {
         return Cow::Borrowed(app);
      }
      let name = operation_name(endpoint);
      let post = match self.methods.verb(name) {
         Verb::Get => false,
         Verb::Post => true,
         Verb::Both => self.methods.post_turn(name),
      };
      if post && !endpoint.starts_with(POST_PREFIX) {
         Cow::Owned(post_key(endpoint))
      } else {
         Cow::Borrowed(endpoint)
      }
   }

   async fn fetch_graphql_answer<T: DeserializeOwned>(
      &self,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
   ) -> Result<(T, AnswerBody)> {
      let is_search = endpoint.ends_with("/SearchTimeline");
      // The key the call is made under, and the one to go on to: the search
      // query's from its request mode, any other query's from its verb.
      let (first, second) = if is_search {
         let (first, second) = self.search_endpoint_order();
         (Cow::Borrowed(first), second.map(Cow::Borrowed))
      } else {
         query_order(&self.methods, &self.sessions, endpoint).await
      };
      let mut primary: &str = &first;
      let mut secondary: Option<&str> = second.as_deref();

      let mut tried_ids = Vec::new();
      let leased = match secondary {
         // A query sent both ways costs its caller the same either way, and
         // takes whichever verb has an account free now: it does not wait in
         // line one way while an account sits idle the other way. Where the
         // pool has no account left for the first, that is noted, and the
         // call goes on to the other below.
         Some(other) if !is_search => {
            match self.charge(primary).await {
               Ok(()) => {
                  let (key, leased) = self.sessions.acquire_either(primary, other).await;
                  if leased.is_err() {
                     self.refund(primary).await;
                  } else if key != primary {
                     (primary, secondary) = (other, Some(primary));
                  }
                  leased
               },
               Err(err) => Err(err),
            }
         },
         _ => self.charged_session(primary, None).await,
      };
      let outcome = match leased {
         Ok(session) => {
            self
               .graphql_request_with_session_excluding(
                  session,
                  primary,
                  variables,
                  features,
                  field_toggles,
                  None,
                  &mut tried_ids,
               )
               .await
         },
         Err(err) => Err(err),
      };

      match outcome {
         Err(err)
            if secondary.is_some()
               && (matches!(
                  err,
                  Error::RateLimited | Error::TransientUpstream | Error::NoSessions
               ) || (is_search && is_search_account_retryable_error(&err))) =>
         {
            let fallback = secondary.expect("checked is_some");
            // Never reuse any account that was already attempted on `primary`.
            let mut spare = self
               .charged_session_where(fallback, None, |id| !tried_ids.contains(&id))
               .await;
            // Search does not go back to an account that failed it. Any other
            // query's two verbs are two windows at X, so where the pool has
            // no account left untried, one that had nothing left the first
            // way, or answered nothing, is still asked the other way.
            if !is_search && !tried_ids.is_empty() && matches!(spare, Err(Error::NoSessions)) {
               spare = self.charged_session(fallback, None).await;
            }
            let session = match spare {
               Ok(session) => session,
               Err(Error::NoSessions) if !matches!(err, Error::NoSessions) => return Err(err),
               Err(fallback_err) => return Err(fallback_err),
            };
            self
               .graphql_request_with_session_excluding(
                  session,
                  fallback,
                  variables,
                  features,
                  field_toggles,
                  None,
                  &mut tried_ids,
               )
               .await
         },
         other => other,
      }
   }

   /// `retry_kind` pins the replacement when the caller picked the endpoint and
   /// variables from the first session's kind, since an OAuth request retried
   /// through a cookie session would still send the OAuth endpoint.
   async fn graphql_request_with_session<T>(
      &self,
      session: SessionLease,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
      retry_kind: Option<SessionKind>,
   ) -> Result<(T, AnswerBody)>
   where
      T: DeserializeOwned,
   {
      let mut tried_ids = Vec::new();
      self
         .graphql_request_with_session_excluding(
            session,
            endpoint,
            variables,
            features,
            field_toggles,
            retry_kind,
            &mut tried_ids,
         )
         .await
   }

   #[expect(
      clippy::too_many_arguments,
      reason = "internal retry driver shares `tried_ids` across primary and spillover search buckets"
   )]
   async fn graphql_request_with_session_excluding<T>(
      &self,
      session: SessionLease,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
      retry_kind: Option<SessionKind>,
      tried_ids: &mut Vec<i64>,
   ) -> Result<(T, AnswerBody)>
   where
      T: DeserializeOwned,
   {
      let is_search = endpoint.ends_with("/SearchTimeline");
      let is_tweet_search = is_search && is_tweet_search_variables(variables);
      if !tried_ids.contains(&session.id) {
         tried_ids.push(session.id);
      }
      let mut bad_ports = Vec::new();
      let mut failed_search_sessions = Vec::new();
      let (answered_on, mut last) = self
         .hedged_attempt(
            session,
            endpoint,
            variables,
            features,
            field_toggles,
            retry_kind,
         )
         .await;
      let mut session = Some(answered_on);

      // Quota failures, ambiguous search 404s, and SearchTimeline backend
      // failures may walk up to RATE_LIMIT_REPLACEMENTS distinct fallback
      // accounts. Other errors keep their smaller limits inside the match.
      // Every failed account is recorded in `tried_ids` so it is never reused.
      for replacement in 0..RATE_LIMIT_REPLACEMENTS {
         let (session_id, session_kind) = {
            let current = session.as_ref().expect("active lease during retry loop");
            (current.id, current.kind)
         };
         if !tried_ids.contains(&session_id) {
            tried_ids.push(session_id);
         }
         if matches!(last, Err(Error::SearchTimelineFailed))
            && !failed_search_sessions.contains(&session_id)
         {
            failed_search_sessions.push(session_id);
         }
         let empty = matches!(
            last,
            Err(Error::TransientUpstream | Error::SearchRefused | Error::SearchTimelineFailed)
         );
         let exit_fault = matches!(&last, Err(Error::IpThrottled))
            || matches!(&last, Err(Error::TwitterApi(message)) if is_gateway_blip(message))
            || matches!(&last, Err(Error::Internal(message)) if message == "API headers stalled");
         if exit_fault
            && let Some(port) = self.pinned_port(session_id)
            && !bad_ports.contains(&port)
         {
            bad_ports.push(port);
         }
         let retry = match &last {
            Err(Error::SessionRejected(_)) if replacement < GRAPHQL_REPLACEMENTS => true,
            Err(Error::SearchRefused) => session_kind == SessionKind::Cookie,
            Err(Error::SearchTimelineFailed) => {
               session_kind == SessionKind::Cookie
                  && self
                     .sessions
                     .has_unlimited_excluding(endpoint, retry_kind, tried_ids)
                     .await
            },
            Err(Error::TransientUpstream) => {
               session_kind == SessionKind::Cookie
                  && (replacement == 0 || (is_search && replacement < GRAPHQL_REPLACEMENTS))
            },
            // A 502/503/504 is the edge dropping the stream, not this account's
            // quota. Try another untried session. Do not mark the first as
            // refused: that path is for an account X answers with an empty 404.
            Err(Error::TwitterApi(message))
               if is_gateway_blip(message)
                  && (replacement == 0 || (is_search && replacement < GRAPHQL_REPLACEMENTS)) =>
            {
               true
            },
            // Headers never arrived, so the pooled connection is the thing
            // that stalled. Another account is pinned to another exit.
            Err(Error::Internal(message))
               if message == "API headers stalled"
                  && (replacement == 0 || (is_search && replacement < GRAPHQL_REPLACEMENTS)) =>
            {
               true
            },
            // Any network/transport/proxy/timeout/stream error on search
            // rotates straight to a different untried account instead of
            // retrying the failed account.
            Err(err)
               if is_search
                  && replacement < GRAPHQL_REPLACEMENTS
                  && is_search_account_retryable_error(err) =>
            {
               true
            },
            // On SearchTimeline, 403 code 64 means the requesting search
            // account was suspended (not a user profile); move to another.
            Err(Error::UserSuspended(_)) if is_search && replacement < GRAPHQL_REPLACEMENTS => true,
            // The exit IP was blocked. Keep moving to other accounts, which are
            // pinned to other exits, instead of handing the 429 to the visitor.
            Err(Error::IpThrottled) => true,
            // X refused that account the call and is not refusing the thing
            // asked for. The account is off such calls now, so each try
            // lands on one that has not been refused yet.
            Err(Error::AccountRefused) => true,
            // This account could not prove its phone. The next one may.
            Err(Error::NotAttested) => true,
            Err(Error::RateLimited) => {
               self
                  .sessions
                  .has_unlimited_excluding(endpoint, retry_kind, tried_ids)
                  .await
            },
            _ => false,
         };
         if !retry {
            break;
         }

         if !empty {
            log_events::note(Event::SessionRetry);
            tracing::debug!(
               session_id,
               endpoint,
               "session unusable, retrying on another"
            );
         }
         drop(session.take());
         self.charge(endpoint).await?;
         let next_session = if bad_ports.is_empty() {
            self
               .sessions
               .acquire_where(endpoint, retry_kind, |id| !tried_ids.contains(&id))
               .await
         } else {
            match self
               .sessions
               .acquire_where(endpoint, retry_kind, |id| {
                  !tried_ids.contains(&id)
                     && self
                        .pinned_port(id)
                        .is_none_or(|port| !bad_ports.contains(&port))
               })
               .await
            {
               Ok(next) => Ok(next),
               Err(Error::NoSessions) => {
                  self
                     .sessions
                     .acquire_where(endpoint, retry_kind, |id| !tried_ids.contains(&id))
                     .await
               },
               Err(err) => Err(err),
            }
         };
         let next = match next_session {
            Ok(next) => next,
            Err(_) if matches!(last, Err(Error::SearchRefused)) => {
               self.refund(endpoint).await;
               return Err(Error::SearchRefused);
            },
            Err(_) if matches!(last, Err(Error::SearchTimelineFailed)) => {
               self.refund(endpoint).await;
               break;
            },
            // Never degrade an upstream rate limit into `TransientUpstream`.
            Err(Error::NoSessions | Error::TransientUpstream | Error::RateLimited)
               if matches!(last, Err(Error::RateLimited)) =>
            {
               self.refund(endpoint).await;
               return Err(Error::RateLimited);
            },
            Err(err) => {
               self.refund(endpoint).await;
               return Err(err);
            },
         };
         if !tried_ids.contains(&next.id) {
            tried_ids.push(next.id);
         }
         let (answered_on, next_last) = self
            .hedged_attempt(
               next,
               endpoint,
               variables,
               features,
               field_toggles,
               retry_kind,
            )
            .await;
         session = Some(answered_on);
         last = next_last;
      }

      if matches!(last, Err(Error::SearchTimelineFailed))
         && let Some(ref current) = session
         && !failed_search_sessions.contains(&current.id)
      {
         failed_search_sessions.push(current.id);
      }

      if is_tweet_search && !failed_search_sessions.is_empty() {
         let corroborated = last.is_ok();
         let query_hash = search_query_hash(variables);
         for failed_id in failed_search_sessions {
            let action = self
               .sessions
               .record_search_timeline_failure(failed_id, endpoint, query_hash, corroborated)
               .await;
            if action == super::auth::SearchFailureAction::NeedsCanary {
               self.spawn_search_failure_canary(failed_id);
            }
         }
      }

      // An ambiguous search 404 quarantines its account. Only generic
      // transient failures can retry after refreshing the operation ID.
      // For `SearchTimeline`, never reuse the account that just failed: drop
      // its lease and acquire a fresh untried account under the new query id.
      // The Android app's query is not one of the web client's, and says
      // nothing of their ids.
      if let Some(current) = session.as_ref()
         && current.kind == SessionKind::Cookie
         && !is_app_call(endpoint)
         && matches!(last, Err(Error::TransientUpstream))
      {
         let before = self
            .wire_operation(current, endpoint, features)
            .path
            .as_str()
            .to_owned();
         self.tid.recheck_operations().await;
         let after = self
            .wire_operation(current, endpoint, features)
            .path
            .as_str()
            .to_owned();
         if after != before {
            tracing::info!(
               from = %before,
               to = %after,
               "X answered nothing for a retired query id; sending under the new one"
            );
            if is_search {
               drop(session.take());
               if let Ok(fresh) = self
                  .sessions
                  .acquire_where(endpoint, retry_kind, |id| !tried_ids.contains(&id))
                  .await
               {
                  if !tried_ids.contains(&fresh.id) {
                     tried_ids.push(fresh.id);
                  }
                  last = self
                     .graphql_request_inner(&fresh, endpoint, variables, features, field_toggles)
                     .await;
                  session = Some(fresh);
               }
            } else {
               last = self
                  .graphql_request_inner(current, endpoint, variables, features, field_toggles)
                  .await;
            }
         }
      }

      if let Some(ref current) = session
         && let Ok((_, ref body)) = last
      {
         if is_search {
            if is_tweet_search {
               let non_empty = !search_answer_is_empty(&body.text());
               self.sessions.record_tweet_search_ok(current.id, non_empty);
               if non_empty {
                  self.sessions.mark_verified(current.id, endpoint).await;
               }
            }
         } else {
            self.sessions.mark_verified(current.id, endpoint).await;
         }
      }
      last
   }

   /// Run one background `"news"` tweet search after an account hit repeated
   /// uncorroborated `"Internal server error"` failures while other accounts
   /// were healthy. A healthy account answers `"news"` and resets its streak; a
   /// suspended account fails it and is moved to the view pool.
   fn spawn_search_failure_canary(&self, session_id: i64) {
      let api = self.clone();
      tokio::spawn(async move {
         let outcome = timeout(
            Duration::from_secs(25),
            api.probe_search_capable(session_id),
         )
         .await;
         match outcome {
            Ok(Ok(true)) => {
               api.sessions.record_tweet_search_ok(session_id, true);
            },
            Ok(Err(Error::SearchTimelineFailed)) if api.sessions.tweet_search_healthy() => {
               tracing::info!(
                  session_id,
                  "search account failed canary query with Internal server error; moving to view \
                   pool"
               );
               api.sessions
                  .demote_to_view(
                     session_id,
                     Some(crate::stats::Restriction::SearchBanned),
                     "SearchTimeline failed canary query with Internal server error",
                  )
                  .await;
            },
            Ok(Err(Error::SessionRejected(_))) => {
               api.sessions.mark_rejected(session_id).await;
            },
            _ => {},
         }
         api.sessions.finish_search_canary(session_id);
      });
   }

   /// The first attempt of a call, plus a second copy on another account and
   /// exit once it has run past most of its operation's recent answers.
   /// The first good answer is kept and the other copy is dropped. The copy
   /// is not billed to the caller: it buys latency, not another page.
   async fn hedged_attempt<T>(
      &self,
      session: SessionLease,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
      retry_kind: Option<SessionKind>,
   ) -> (SessionLease, Result<(T, AnswerBody)>)
   where
      T: DeserializeOwned,
   {
      let first_id = session.id;
      // Search already has a bounded fallback. A hedge would spend that
      // fallback before we know if the first page is legitimately empty.
      if endpoint.ends_with("/SearchTimeline") {
         return self
            .timed_attempt(session, endpoint, variables, features, field_toggles)
            .await;
      }
      let Some(delay) = self.latency.hedge_delay(endpoint) else {
         return self
            .timed_attempt(session, endpoint, variables, features, field_toggles)
            .await;
      };
      // Boxed: two request futures side by side would double the size of
      // every handler future that awaits this one.
      let mut first =
         Box::pin(self.timed_attempt(session, endpoint, variables, features, field_toggles));
      tokio::select! {
         biased;
         done = &mut first => return done,
         () = sleep(delay) => {},
      }

      let Ok(permit) = Arc::clone(&self.hedges).try_acquire_owned() else {
         return first.await;
      };
      let first_port = self.pinned_port(first_id);
      let Some(spare) = self.sessions.try_acquire_where(endpoint, retry_kind, |id| {
         id != first_id && (first_port.is_none() || self.pinned_port(id) != first_port)
      }) else {
         return first.await;
      };
      self.latency.hedged(endpoint);
      let mut second =
         Box::pin(self.timed_attempt(spare, endpoint, variables, features, field_toggles));
      // A refusal from either copy is final, even if the other copy has
      // already returned a retryable failure.
      let outcome = tokio::select! {
         done = &mut first => {
            if done.1.as_ref().is_err_and(|err| !settles_the_call(err)) {
               let other = second.await;
               if other.1.is_ok() {
                  self.latency.rescued(endpoint);
                  other
               } else if matches!(other.1, Err(Error::UpstreamForbidden)) {
                  other
               } else {
                  done
               }
            } else {
               done
            }
         },
         done = &mut second => {
            if done.1.is_ok() {
               self.latency.rescued(endpoint);
               done
            } else if matches!(done.1, Err(Error::UpstreamForbidden)) {
               done
            } else {
               first.await
            }
         },
      };
      drop(permit);
      outcome
   }

   /// One attempt. Report both successful and failed elapsed times.
   async fn timed_attempt<T>(
      &self,
      session: SessionLease,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
   ) -> (SessionLease, Result<(T, AnswerBody)>)
   where
      T: DeserializeOwned,
   {
      let started = Instant::now();
      let result = self
         .graphql_request_inner(&session, endpoint, variables, features, field_toggles)
         .await;
      // The query was not answered, so there is no answer to time and no exit
      // to judge by it.
      if matches!(result, Err(Error::NotAttested)) {
         return (session, result);
      }
      let elapsed = started.elapsed();
      if result.is_ok() {
         self
            .latency
            .record(endpoint, elapsed, self.pinned_port(session.id));
      } else {
         self.latency.failed(endpoint, elapsed);
      }
      if endpoint.ends_with("/SearchTimeline") {
         // Per-provider response times, health, and suspension rates for
         // /admin/stats/proxies. Only attempts that actually went out
         // through a residential binding are counted (post-taper SOCKS5 calls
         // are excluded even if an old binding existed).
         if session.used_residential.load(Ordering::Relaxed) {
            let (outcome, error) = match &result {
               Ok(_) => (SearchOutcome::Success, None),
               Err(Error::RateLimited) => (SearchOutcome::RateLimited, None),
               Err(Error::UpstreamForbidden) => (SearchOutcome::Failure, None),
               Err(Error::UserSuspended(_) | Error::AccountRefused) => {
                  (SearchOutcome::Suspended, None)
               },
               Err(err) => (SearchOutcome::Failure, Some(err.to_string())),
            };
            self
               .residential
               .record_result(session.id, elapsed, outcome, error);
         }
         if self.is_tapered_count(self.sessions.search_total_count(session.id)) {
            self.residential.release_accounts([session.id]);
         }
      }
      (session, result)
   }

   /// Take a session for one upstream call, billing the caller first.
   ///
   /// The only way to reach X, so a caller cannot spend quota by taking a
   /// route that forgot to charge. Billing precedes acquisition so a spent
   /// caller neither holds a lease nor waits on a permit, and a lease that
   /// never materialises is refunded rather than charged for nothing.
   pub(crate) async fn charged_session(
      &self,
      endpoint: &str,
      kind: Option<SessionKind>,
   ) -> Result<SessionLease> {
      self.charge(endpoint).await?;
      match self.sessions.acquire(endpoint, kind).await {
         Ok(session) => Ok(session),
         Err(err) => {
            self.refund(endpoint).await;
            Err(err)
         },
      }
   }

   /// Same as [`Self::charged_session`], restricting acquisition to sessions
   /// accepted by `accept` (e.g. excluding accounts already tried on a primary
   /// search bucket before spilling over).
   async fn charged_session_where(
      &self,
      endpoint: &str,
      kind: Option<SessionKind>,
      accept: impl Fn(i64) -> bool + Send,
   ) -> Result<SessionLease> {
      self.charge(endpoint).await?;
      match self.sessions.acquire_where(endpoint, kind, accept).await {
         Ok(session) => Ok(session),
         Err(err) => {
            self.refund(endpoint).await;
            Err(err)
         },
      }
   }

   /// [`charged_session`](Self::charged_session) that never queues: `None`
   /// when every account with quota is mid-call, so the caller can take a
   /// route with spare quota instead. Nothing stays billed without a lease.
   pub(crate) async fn charged_free_session(&self, endpoint: &str) -> Result<Option<SessionLease>> {
      self.charge(endpoint).await?;
      let free = self.sessions.acquire_free(endpoint, None).await;
      if !matches!(free, Ok(Some(_))) {
         self.refund(endpoint).await;
      }
      free
   }

   /// [`charged_session`](Self::charged_session) where the endpoint depends on
   /// which kind of session is chosen.
   pub(crate) async fn charged_session_by_kind(
      &self,
      cookie_api: &str,
      oauth_api: &str,
   ) -> Result<SessionLease> {
      self.charge(cookie_api).await?;
      match self.sessions.acquire_by_kind(cookie_api, oauth_api).await {
         Ok(session) => Ok(session),
         Err(err) => {
            self.refund(cookie_api).await;
            Err(err)
         },
      }
   }

   /// Give back what [`charge`](Self::charge) took for a call that never ran.
   async fn refund(&self, endpoint: &str) {
      if let Some(client) = budget::current_client() {
         let cost = Self::cost_of(endpoint);
         for budget in self.budgets_for(endpoint) {
            budget.refund(&client, cost).await;
         }
      }
   }

   /// Charge the caller for one page of an account list: followers, following,
   /// or a community's members.
   ///
   /// These pages hang off every profile and community the way retweeter
   /// lists hang off every post, and a crawler walks them the same way, so
   /// they spend from the budget `Retweeters` already uses. It is charged
   /// here, by the page, and not by endpoint: `Following` is also what the
   /// JSON API calls for pass holders, who are not held to it.
   pub async fn charge_list_page(&self) -> Result<()> {
      let Some(client) = budget::current_client() else {
         return Ok(());
      };
      if self.list_budget.try_spend(&client, 1.0).await {
         Ok(())
      } else {
         tracing::debug!(?client, "list page budget exhausted");
         Err(Error::ClientBudgetExhausted)
      }
   }

   /// Give back what [`charge_list_page`](Self::charge_list_page) took for a
   /// page X did not answer.
   pub async fn refund_list_page(&self) {
      if let Some(client) = budget::current_client() {
         self.list_budget.refund(&client, 1.0).await;
      }
   }

   /// Every budget a call to `endpoint` is charged against, whichever verb
   /// or client its key is for.
   fn budgets_for(&self, endpoint: &str) -> impl Iterator<Item = &ClientBudget> {
      let list_page = operation_name(endpoint) == operation_name(endpoints::GRAPH_RETWEETERS);
      iter::once(&self.budget).chain(list_page.then_some(&self.list_budget))
   }

   /// Sessions that can still open a profile timeline (`UserTweets`).
   pub async fn user_timeline_accounts(&self) -> usize {
      self
         .sessions
         .available_for(endpoints::GRAPH_USER_TWEETS)
         .await
   }

   /// Explicit community searches by pass holders cost no client tokens.
   /// The public fallback and live SearchTimeline keep their existing cost.
   /// This also determines the refund if no session was available.
   fn cost_of(endpoint: &str) -> f64 {
      if matches!(
         endpoint,
         endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH
            | endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH_LATEST
      ) && budget::has_search_pass()
      {
         0.0
      } else if endpoint.contains("SearchTimeline") {
         SEARCH_COST
      } else {
         1.0
      }
   }

   /// Charge one upstream call to the caller of the current request.
   ///
   /// Called before a session is acquired, so a spent caller neither takes a
   /// lease nor waits on a permit, and once per attempt so a retry costs what
   /// it spends.
   async fn charge(&self, endpoint: &str) -> Result<()> {
      let Some(client) = budget::current_client() else {
         return Ok(());
      };
      let cost = Self::cost_of(endpoint);
      if cost == 0.0 {
         return Ok(());
      }
      let mut charged = Vec::new();
      for budget in self.budgets_for(endpoint) {
         if !budget.try_spend(&client, cost).await {
            for paid in charged {
               ClientBudget::refund(paid, &client, cost).await;
            }
            tracing::debug!(?client, endpoint, "client budget exhausted");
            return Err(Error::ClientBudgetExhausted);
         }
         charged.push(budget);
      }

      Ok(())
   }

   /// Inner implementation of [`graphql_request`].
   ///
   /// A bodyless 404 is how X refuses a client transaction ID it will not
   /// accept, and it answers the same request without one, so the call is
   /// repeated on this session the other way before the caller burns a second
   /// account on it. The refusal is kept only when the call then works without
   /// an ID, and dropped when it works with one again, so an empty answer
   /// that has nothing to do with the ID cannot pin a path to one form.
   pub(super) async fn graphql_request_inner<T>(
      &self,
      session: &SessionLease,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
   ) -> Result<(T, AnswerBody)>
   where
      T: DeserializeOwned,
   {
      // The key this session spends, as the pool read it when it was leased.
      let endpoint = key_for(endpoint, session.kind);
      let is_search = endpoint.ends_with("/SearchTimeline");
      // What the web client has and X's Android app does not: a clearance
      // from Cloudflare's check, a transaction id, and query ids to be read
      // from its scripts.
      let from_web = session.kind == SessionKind::Cookie && !is_app_call(endpoint);
      // Search rides a cf_clearance cookie. Mint one for this session first
      // (no-op once it has a fresh one, or once the breaker has tripped).
      if is_search && from_web {
         self.ensure_search_clearance(session).await;
      }
      let sent_tid = self.tid_enabled && from_web;
      // A cookie session sends the web client's own id for a query. One
      // that has never been read from the web client has only the compiled
      // id, as old as this build, so the web client is read first.
      if from_web && self.operations.unread(endpoint) {
         self.tid.read_operations_first().await;
      }
      let wire = self.wire_operation(session, endpoint, features);
      let path = format!("/i/api/graphql/{}", wire.path.as_str());
      // POST endpoints carry the method in the TID signature; key the refusal
      // cache on the actual method so a stale GET entry never suppresses a TID
      // on a POST request.
      let method = if wire.post { "POST" } else { "GET" };
      let refused = sent_tid && self.tid.is_refused(method, &path).await;
      if is_search
         && !from_web
         && self.liveness.enabled()
         && is_tweet_search_variables(variables)
         && !is_paged_search_variables(variables)
      {
         self
            .pre_search_liveness(session, &search_query_of(variables))
            .await;
      }
      let mut result = self
         .graphql_attempt(session, endpoint, &wire, variables, field_toggles, !refused)
         .await;

      // Never replay a failed `SearchTimeline` call on the same account.
      // Neither an invalid query nor an unclassified access denial says
      // anything about the account's health.
      if is_search {
         if let Err(ref err) = result
            && !matches!(err, Error::InvalidUrl(_) | Error::UpstreamForbidden)
         {
            let rest_secs = if matches!(err, Error::SearchTimelineFailed) {
               super::auth::SEARCH_UNCORROBORATED_FAIL_REST_SECS
            } else {
               super::auth::SEARCH_FAILURE_REST_SECS
            };
            self
               .sessions
               .rest_search_failure(session.id, endpoint, rest_secs);
         }
         return result;
      }

      if sent_tid && matches!(result, Err(Error::TransientUpstream)) {
         if refused {
            self.tid.clear_refused(method, &path).await;
         }
         result = self
            .graphql_attempt(session, endpoint, &wire, variables, field_toggles, refused)
            .await;
         if result.is_ok() && !refused && self.tid.note_refused(method, &path).await {
            tracing::info!(
               endpoint,
               "X answers this call without a transaction id and refuses one"
            );
         }
         if let Err(ref err) = result
            && !matches!(err, Error::TransientUpstream | Error::UpstreamForbidden)
         {
            tracing::warn!(
               session_id = session.id,
               endpoint,
               "no answer from X with or without a transaction id: {err}"
            );
         }
      }

      // X returns `400 invalid JSON body` in bursts for a GraphQL read sent as
      // a POST, though teapot's body is valid JSON and X never refuses the GET
      // its web client sends for the same query. Retry the call once as that
      // GET, on the same account, so the refusal does not reach the reader. The
      // retry keeps the POST endpoint key it was charged under, as the TID
      // retry above does: the local spend was already refunded by the refusal.
      // X's Android app has no `GET` for the query it posts.
      if wire.post
         && from_web
         && matches!(&result, Err(Error::TwitterApi(message)) if is_invalid_json_body(message))
      {
         let get_wire = WireOp {
            path:             WireStr::Borrowed(wire.path.as_str()),
            features:         WireStr::Borrowed(wire.features.as_str()),
            encoded_features: WireStr::Borrowed(wire.encoded_features.as_str()),
            post:             false,
         };
         let get_refused = sent_tid && self.tid.is_refused("GET", &path).await;
         result = self
            .graphql_attempt(session, endpoint, &get_wire, variables, field_toggles, !get_refused)
            .await;
         if result.is_ok() {
            tracing::debug!(
               session_id = session.id,
               endpoint,
               "POST refused with invalid JSON body; recovered as a GET"
            );
         }
      }

      result
   }

   /// The `id/Name` path and features to send for `endpoint`, and the verb
   /// to send them with. A cookie session is the web client, so it sends the
   /// web client's current id and features once they have been read; until
   /// then, and for OAuth sessions, the compiled ones go out.
   fn wire_operation<'a>(
      &self,
      session: &SessionLease,
      endpoint: &'a str,
      features: &'a str,
   ) -> WireOp<'a> {
      // The Android app's own query and its own features. `endpoint` names it
      // as the web client's, whose current id must not be sent for it.
      if let Some(query) = android::query(endpoint) {
         return WireOp {
            path:             WireStr::Borrowed(query.path),
            features:         WireStr::Borrowed(query.features),
            // The query writes its own URL ([`android::Query::request`]).
            encoded_features: WireStr::Borrowed(""),
            post:             query.post,
         };
      }
      let post = sends_post(session.kind, endpoint);
      let wire_endpoint = endpoint.strip_prefix(POST_PREFIX).unwrap_or(endpoint);
      if session.kind == SessionKind::Cookie
         && let Some(live) = self.operations.resolve(wire_endpoint)
      {
         return WireOp {
            path: WireStr::Shared(live.path),
            features: WireStr::Shared(live.features),
            encoded_features: WireStr::Shared(live.encoded_features),
            post,
         };
      }
      let encoded_features = match endpoints::encoded_features(features) {
         Cow::Borrowed(value) => WireStr::Borrowed(value),
         Cow::Owned(value) => WireStr::Owned(value),
      };
      WireOp {
         path: WireStr::Borrowed(wire_endpoint),
         features: WireStr::Borrowed(features),
         encoded_features,
         post,
      }
   }

   /// One request. `endpoint` keys the session's rate-limit bookkeeping and
   /// stays the compiled name; `wire` is what goes in the URL, and the verb.
   async fn graphql_attempt<T>(
      &self,
      session: &SessionLease,
      endpoint: &str,
      wire: &WireOp<'_>,
      variables: &str,
      field_toggles: Option<&str>,
      with_tid: bool,
   ) -> Result<(T, AnswerBody)>
   where
      T: DeserializeOwned,
   {
      let path = wire.path.as_str();
      let features = wire.features.as_str();
      let base_url = match session.kind {
         SessionKind::OAuth => endpoints::API_URL,
         SessionKind::Cookie => endpoints::GRAPHQL_URL,
      };

      let use_post = wire.post;
      let method = if use_post { "POST" } else { "GET" };

      let from_app = android::query(endpoint);

      // The web client names no features for a query that has none. An
      // OAuth session is not the web client, and goes on as it did.
      let featureless = session.kind == SessionKind::Cookie && has_no_features(features);
      let mut plain = Vec::new();
      let (url, body, polling) = if let Some(query) = from_app {
         let built = query.request(variables)?;
         plain = built.plain;
         (built.url, Bytes::from(built.body), built.polling)
      } else if use_post {
         (
            format!("{base_url}/{path}"),
            graphql_post_body(
               query_id_of(path),
               variables,
               (!featureless).then_some(features),
               field_toggles,
            )?,
            false,
         )
      } else {
         (
            graphql_get_url(
               base_url,
               path,
               variables,
               (!featureless).then_some(wire.encoded_features.as_str()),
               field_toggles,
            ),
            Bytes::new(),
            false,
         )
      };
      let is_search = endpoint.ends_with("/SearchTimeline");
      // SearchTimeline and search-session app calls both ride the account's
      // sticky exit (`search_proxy_for`), which may be a slower residential proxy.
      let (egress, using_residential) = if is_search {
         let (egress, is_res) = self.search_egress_with_kind(session);
         session
            .used_residential
            .store(is_res, std::sync::atomic::Ordering::Relaxed);
         (egress, is_res)
      } else {
         self.egress_for_with_kind(session)
      };
      let headers = if from_app.is_some() {
         let form = if use_post {
            android::Form::Post
         } else {
            android::Form::Get
         };
         self
            .android_headers(session, method, &url, "", form, polling)
            .await
            .map(|headers| {
               if use_post {
                  self.attest_body(session, headers, &plain)
               } else {
                  headers
               }
            })
      } else {
         self
            .graphql_headers(
               session,
               method,
               base_url,
               path,
               variables,
               features,
               field_toggles,
               with_tid,
            )
            .await
      };
      let headers = match headers {
         Ok(headers) => headers,
         Err(Error::NoTransactionId) => {
            self.sessions.refund_if_metered(session, endpoint).await;
            self.sessions.rest_search_failure(session.id, endpoint, 60);
            return Err(Error::SearchRefused);
         },
         Err(Error::NotAttested) => {
            self.sessions.refund_if_metered(session, endpoint).await;
            self.sessions.sit_out(session.id, endpoint, ATTEST_REST);
            return Err(Error::NotAttested);
         },
         Err(err) => return Err(err),
      };

      let transport_fault = |err: &Error| -> Option<crate::residential_proxies::ProxyFault> {
         if is_search && using_residential && self.residential.enabled() {
            classify_transport_fault(&err.to_string())
         } else {
            None
         }
      };
      // The header budget applies to either verb. SearchTimeline is never
      // replayed by the HTTP layer, whichever verb it goes out as: an account
      // that failed a search is not asked again. Any other query is replayed
      // on a stall or a dropped connection as a POST just as it is as a GET.
      // It reads and changes nothing, so the verb an operator chose for it
      // does not cost it the second connection.
      const RESIDENTIAL_HEADER_DEADLINE: Duration = Duration::from_secs(8);
      let base_deadline = self.latency.header_deadline(endpoint);
      let deadline = Some(if using_residential {
         base_deadline.max(RESIDENTIAL_HEADER_DEADLINE)
      } else {
         base_deadline
      });
      let stack = self.stack_for(endpoint);
      let sent = if use_post && is_search {
         stack
            .post_once_on_with_deadline(&url, &headers, body, Some(&egress), deadline)
            .await
      } else if use_post {
         stack
            .post_query_on_with_deadline(&url, &headers, body, Some(&egress), deadline)
            .await
      } else if is_search {
         stack
            .get_once_on_with_deadline(&url, &headers, Some(&egress), deadline)
            .await
      } else {
         stack
            .get_on_with_deadline(&url, &headers, Some(&egress), deadline)
            .await
      };
      let response = match sent {
         Ok(response) => response,
         Err(err) => {
            self.sessions.refund_if_metered(session, endpoint).await;
            if let Some(fault) = transport_fault(&err) {
               self.residential.note_fault(session.id, fault);
               return Err(Error::TransientUpstream);
            }
            return Err(err);
         },
      };
      let (bytes, response_limits) = self
         .account_response_inner(
            session,
            endpoint,
            Some((path, variables)),
            using_residential,
            response,
         )
         .await?;
      // From here on an answer is read, kept and shared in one shape,
      // whichever way it was sent.
      let body = match from_app.and_then(|query| android::web_answer(query, &bytes)) {
         // What a search came back as is told from the text of it, more than
         // once, and a raw search is answered with that.
         Some(tree) if is_search => AnswerBody::Text(tree.to_string().into()),
         Some(tree) => AnswerBody::Tree(Arc::new(tree)),
         None => AnswerBody::Text(bytes),
      };

      if let AnswerBody::Text(bytes) = &body
         && is_search
         && bytes.iter().all(u8::is_ascii_whitespace)
      {
         tracing::warn!(
            session_id = session.id,
            operation_id = path.rsplit_once('/').map_or("", |(id, _)| id),
            body_bytes = bytes.len(),
            "search succeeded at HTTP level but returned no JSON body"
         );
         return Err(Error::SearchRefused);
      }

      // One pass over a body that can run to several megabytes: the envelope
      // carries `errors` beside `data`, so the error check no longer costs a
      // second full tokenisation. If X's error document does not fit the
      // envelope, the cheap error-only parse still names the failure.
      let resp = match body.envelope::<T>() {
         Ok(resp) => resp,
         Err(err) => {
            if let Err(api_err) = Self::check_api_errors(&body.text()) {
               if let Error::SessionRejected(said) = api_err {
                  return Err(self.credentials_refused(session, endpoint, said).await);
               } else if matches!(api_err, Error::RateLimited) {
                  if response_limits.limit_recorded {
                     self.sessions.record_event(
                        crate::stats::AccountEvent::new(
                           session.id,
                           crate::stats::Restriction::RateLimited,
                           endpoint,
                           "Upstream GraphQL response reported rate limit exceeded",
                        )
                        .upstream(200, Some(88)),
                     );
                  } else {
                     self
                        .sessions
                        .mark_endpoint_limited(session.id, endpoint)
                        .await;
                  }
                  if endpoint.ends_with("/SearchTimeline") {
                     self
                        .sessions
                        .record_search_outcome(
                           session.id,
                           endpoint,
                           crate::stats::SearchAccountOutcome::RateLimited,
                        )
                        .await;
                  }
               }
               return Err(api_err);
            }
            return Err(Error::Internal(format!("Response parse error: {err}")));
         },
      };

      // X failed `SearchTimeline` on its `timeline` field (typically "Internal
      // server error"). Suspended accounts answer every tweet search this way
      // while X also occasionally fails an individual query this way. Rest the
      // account immediately so concurrent requests pick another account, and
      // return a dedicated error so the caller does not waste a second TID-less
      // retry on the same account or degrade the failure into a false empty
      // page; corroboration and canary checks decide whether to demote it.
      if endpoint.ends_with("/SearchTimeline")
         && let Some(message) = search_timeline_failure(&body.text(), &resp.errors)
      {
         // X refused the search itself, and would from any account. The
         // account is not rested and no other is tried: the caller is told
         // what X would not take, once, instead of "try again".
         if let Some(reason) = search_request_refusal(message) {
            log_events::note(Event::SearchRejected);
            tracing::debug!(
               session_id = session.id,
               query = search_query_of(variables),
               error = message,
               "X refused this search as a bad request"
            );
            return Err(Error::InvalidUrl(reason));
         }
         // X explicitly named the account as suspended via the search gate.
         // Mark it suspended and move it to the view pool immediately instead
         // of resting and re-failing it multiple times; the retry loop rotates
         // straight to another search account.
         if is_suspended_search_gate(message) {
            tracing::info!(
               session_id = session.id,
               session_user = %session.username,
               proxy_port = self.pinned_port(session.id).unwrap_or(0),
               query = search_query_of(variables),
               error = message,
               "X refused search via suspended-users gate; marking account suspended"
            );
            self.sessions.record_event(
               crate::stats::AccountEvent::new(
                  session.id,
                  crate::stats::Restriction::Suspended,
                  endpoint,
                  "SearchTimeline refused by suspended-users gate",
               )
               .upstream(200, Some(-1)),
            );
            self
               .sessions
               .note_suspended(
                  session.id,
                  SuspensionProbe::SearchGate,
                  None,
                  "SearchTimeline refused by suspended-users gate",
               )
               .await;
            return Err(Error::AccountRefused);
         }
         tracing::info!(
            session_id = session.id,
            session_user = %session.username,
            proxy_port = self.pinned_port(session.id).unwrap_or(0),
            query = search_query_of(variables),
            error = message,
            "X failed this search on its side"
         );
         log_events::note(Event::SearchFailed);
         self.sessions.rest_search_failure(
            session.id,
            endpoint,
            super::auth::SEARCH_UNCORROBORATED_FAIL_REST_SECS,
         );
         return Err(Error::SearchTimelineFailed);
      }

      let serious = request_errors(&resp.errors, resp.data.is_some());
      if serious.len() < resp.errors.len() {
         tracing::debug!(
            endpoint,
            fields = resp.errors.len() - serious.len(),
            "X left some fields of the answer empty"
         );
      }
      let api_check = Self::map_api_errors(&serious);
      if let Err(Error::SessionRejected(said)) = api_check {
         return Err(self.credentials_refused(session, endpoint, said).await);
      }
      if matches!(api_check, Err(Error::RateLimited)) {
         if response_limits.limit_recorded {
            self.sessions.record_event(
               crate::stats::AccountEvent::new(
                  session.id,
                  crate::stats::Restriction::RateLimited,
                  endpoint,
                  "Upstream GraphQL response reported rate limit exceeded",
               )
               .upstream(200, Some(88)),
            );
         } else {
            self
               .sessions
               .mark_endpoint_limited(session.id, endpoint)
               .await;
         }
         if endpoint.ends_with("/SearchTimeline") {
            self
               .sessions
               .record_search_outcome(
                  session.id,
                  endpoint,
                  crate::stats::SearchAccountOutcome::RateLimited,
               )
               .await;
         }
      }
      api_check?;

      let data = resp
         .data
         .ok_or_else(|| Error::Internal("Response parse error: missing data".into()))?;
      if endpoint.ends_with("/SearchTimeline") {
         let empty_search = search_answer_is_empty(&body.text());
         if empty_search && response_limits.header_exhausted {
            // The account reached its rate limit (`x-rate-limit-remaining: 0`)
            // and X answered with an empty timeline. Switch to another account
            // instead of returning a false empty page.
            if !response_limits.limit_recorded {
               self.sessions.rest_endpoint(session.id, endpoint).await;
            }
            self.sessions.record_event(
               crate::stats::AccountEvent::new(
                  session.id,
                  crate::stats::Restriction::RateLimited,
                  endpoint,
                  "Search returned empty at x-rate-limit-remaining=0; switching to another account",
               )
               .upstream(200, None),
            );
            self
               .sessions
               .record_search_outcome(
                  session.id,
                  endpoint,
                  crate::stats::SearchAccountOutcome::RateLimited,
               )
               .await;
            log_events::note(Event::Account429);
            tracing::debug!(
               session_id = session.id,
               session_user = %session.username,
               endpoint,
               "search returned empty at rate limit; switching to another account"
            );
            return Err(Error::RateLimited);
         }
         // A valid empty page is a result, not a transport error or suspension signal.
         if empty_search {
            tracing::info!(
               session_id = session.id,
               session_user = %session.username,
               proxy_port = self.pinned_port(session.id).unwrap_or(0),
               query = search_query_of(variables),
               "search came back with no posts"
            );
            log_events::note(Event::SearchEmpty);
            self
               .sessions
               .record_search_outcome(
                  session.id,
                  endpoint,
                  crate::stats::SearchAccountOutcome::Empty,
               )
               .await;
         } else {
            self
               .sessions
               .record_search_outcome(
                  session.id,
                  endpoint,
                  crate::stats::SearchAccountOutcome::NonEmpty,
               )
               .await;
         }
      }
      // X answered this account the query, so whatever it refused it before
      // it is not refusing it now. Noted here and not on the status line: a
      // search that comes back empty with nothing left in its window is a
      // 200 too, and is one more refusal.
      self.sessions.note_answered(session.id, endpoint);
      if endpoint.ends_with("/SearchTimeline") && self.liveness.enabled() {
         let bytes = body.text();
         if let Ok(text) = std::str::from_utf8(&bytes) {
            self.note_search_liveness(session.id, search_query_of(variables), text);
         }
      }
      Ok((data, body))
   }

   /// Every authenticated call to X goes through here, or its 429s and refused
   /// credentials never reach the pool. The flag reports whether the headers
   /// recorded a real window, so a code 88 does not overwrite one.
   pub(crate) async fn account_response(
      &self,
      session: &SessionLease,
      endpoint: &str,
      response: super::http::Response,
   ) -> Result<(bytes::Bytes, bool)> {
      let (bytes, limits) = self
         .account_response_inner(session, endpoint, None, false, response)
         .await?;
      self.sessions.note_answered(session.id, endpoint);
      Ok((bytes, limits.limit_recorded))
   }

   async fn account_response_inner(
      &self,
      session: &SessionLease,
      endpoint: &str,
      graphql_request: Option<(&str, &str)>,
      using_residential: bool,
      response: super::http::Response,
   ) -> Result<(bytes::Bytes, ResponseLimits)> {
      note_backoff_asked(response.headers(), response.status(), endpoint);
      let response_limits = if let Some(remaining) =
         response.headers().get("x-rate-limit-remaining")
         && let Ok(remaining_str) = remaining.to_str()
         && let Ok(remaining_val) = remaining_str.parse::<i32>()
      {
         let limit = response
            .headers()
            .get("x-rate-limit-limit")
            .and_then(|hv| hv.to_str().ok())
            .and_then(|sv| sv.parse().ok())
            .unwrap_or(0);
         let reset = response
            .headers()
            .get("x-rate-limit-reset")
            .and_then(|hv| hv.to_str().ok())
            .and_then(|sv| sv.parse().ok())
            .unwrap_or(0);

         self.sessions.disarm_meter(session);
         self
            .sessions
            .update_session_limit(session.id, endpoint, limit, remaining_val, reset)
            .await;
         // The pool keeps one window for the `POST`s X counts together, by
         // a list of which those are. The size X names gives a query away
         // when it is no longer counted where the list has it.
         if graphql_request.is_some()
            && sends_post(session.kind, endpoint)
            && let Some(expected) = self
               .methods
               .unexpected_post_window(operation_name(endpoint), limit)
         {
            tracing::warn!(
               operation = operation_name(endpoint),
               limit,
               expected,
               "X counted this POST against a window of another size than the one listed for it; \
                its window may be kept with the wrong queries until api::methods is corrected"
            );
         }
         ResponseLimits {
            limit_recorded:   remaining_val <= 0
               && reset > time::OffsetDateTime::now_utc().unix_timestamp(),
            header_exhausted: remaining_val <= 0,
         }
      } else {
         ResponseLimits::default()
      };

      if !response.status().is_success() {
         let status = response.status();
         // Headers have to be read before `text` consumes the response.
         // An empty or HTML body is only an IP block when X did not also
         // send an account window. Search 429s often arrive with
         // `x-rate-limit-*` and no body; treating those as an IP block
         // skipped the other accounts that still had budget and returned
         // 429 to the visitor.
         let account_window = account_rate_window(response.headers());
         // How long the edge says an address is banned, when that is what
         // this turns out to be.
         let waits = retry_after(response.headers());
         // A csrf rejection carries the replacement token in its own
         // `set-cookie`, read here before the body is taken.
         let fresh_ct0 = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .find_map(ct0_cookie);
         let content_type = response.headers().get(header::CONTENT_TYPE).cloned();
         let collected = response.bytes().await;
         let body_bytes = collected.as_ref().ok().map(bytes::Bytes::len);
         let body = collected
            .ok()
            .and_then(|bytes| String::from_utf8(bytes.into()).ok())
            .unwrap_or_default();

         if cloudflare_ip_ban(status, &body) {
            let ray = cloudflare_ray(&body);
            let egress = self.egress_for(session);
            if let Some(proxy) = egress.proxy.as_ref()
               && self.stack_for(endpoint).ban_exit(proxy)
            {
               tracing::warn!(
                  port = proxy.port,
                  ray = ray.as_deref().unwrap_or(""),
                  "Cloudflare blocked this proxy exit; disabling it"
               );
            } else {
               tracing::warn!(
                  ray = ray.as_deref().unwrap_or(""),
                  "Cloudflare blocked this request"
               );
            }
            self.sessions.refund_if_metered(session, endpoint).await;
            return Err(Error::IpThrottled);
         }

         // A residential provider answering for a search with bad
         // credentials (407) or a drained bandwidth quota is kicked out of
         // rotation and its accounts are rebound to another provider. The
         // account itself is not at fault, so the spend is refunded and the
         // search retries on another account.
         if endpoint.ends_with("/SearchTimeline")
            && using_residential
            && self.residential.enabled()
            && self.residential.provider_for_account(session.id).is_some()
            && let Some(fault) = classify_http_fault(status.as_u16(), &body)
         {
            tracing::warn!(
               session_id = session.id,
               status = status.as_u16(),
               fault = fault.label(),
               "residential proxy provider failed a search; kicking it out of rotation"
            );
            self.residential.note_fault(session.id, fault);
            self.sessions.refund_if_metered(session, endpoint).await;
            self.sessions.disarm_meter(session);
            return Err(Error::TransientUpstream);
         }

         if status.as_u16() == 429 {
            if ip_throttle(&body, account_window) {
               // Cloudflare's rate-limit page, which says how long it lasts.
               // The edge is refusing a visitor this query, not X the
               // account ([`exit_limits`]): the account is given the call
               // back and sits the query out for the time the page says,
               // with nothing held against it, and the caller sends the
               // call again on an account that leaves through another exit.
               //
               // Search is left as it was. It leaves through exits of its
               // own, and its accounts are rested by what a search did.
               if !endpoint.ends_with("/SearchTimeline")
                  && edge_ban(&body, waits)
                  && let Some(exit) = self.sessions.exit_of(session.id)
                  && let Some(ban) = self
                     .sessions
                     .exit_limits()
                     .query(operation_name(endpoint))
                     .banned(exit, waits, exit_limits::now_ms())
               {
                  if ban.news {
                     tracing::debug!(
                        port = self.pinned_port(session.id).unwrap_or_default(),
                        operation = operation_name(endpoint),
                        secs = ban.secs,
                        sent_in_ten_secs = ban.in_ten_secs,
                        sent_in_a_minute = ban.in_a_minute,
                        "the edge answered this exit with its rate-limit page for the query"
                     );
                  }
                  log_events::note(Event::Edge429);
                  self
                     .sessions
                     .sit_out(session.id, endpoint, Duration::from_secs(ban.secs));
                  self.sessions.refund_if_metered(session, endpoint).await;
                  return Err(Error::IpThrottled);
               }
               // A bare 429 while the exit is still being served is X
               // refusing this account the call. Refunded, it stayed the
               // fullest account and was picked again about a thousand
               // times a minute, each pick a visitor's retry and often a 429.
               let egress = self.egress_for(session);
               if self.stack_for(endpoint).exit_still_served(&egress) {
                  self.sessions.disarm_meter(session);
                  let rest_secs = self.sessions.rest_endpoint(session.id, endpoint).await;
                  if endpoint.ends_with("/SearchTimeline") {
                     self
                        .sessions
                        .record_search_outcome(
                           session.id,
                           endpoint,
                           crate::stats::SearchAccountOutcome::RateLimited,
                        )
                        .await;
                  }
                  log_events::note(Event::Bare429);
                  tracing::debug!(
                     session_id = session.id,
                     session_user = %session.username,
                     endpoint,
                     rest_secs,
                     "X refused this account the call with a bare 429; resting it"
                  );
                  return Err(Error::RateLimited);
               }
               // The HTTP layer has parked the exit and tried another.
               log_events::note(Event::Edge429);
               tracing::debug!(
                  session_id = session.id,
                  session_user = %session.username,
                  endpoint,
                  "X edge rate-limited this proxy exit"
               );
               self.sessions.refund_if_metered(session, endpoint).await;
               return Err(Error::IpThrottled);
            }
            let shown = log_upstream(&body);
            log_events::note(Event::Account429);
            tracing::debug!(
               session_id = session.id,
               session_user = %session.username,
               endpoint,
               "API request failed: {status} - {shown}"
            );
            self.sessions.disarm_meter(session);
            if response_limits.limit_recorded {
               self.sessions.record_event(
                  crate::stats::AccountEvent::new(
                     session.id,
                     crate::stats::Restriction::RateLimited,
                     endpoint,
                     "Upstream returned HTTP 429 with rate-limit window exhausted",
                  )
                  .upstream(status.as_u16(), twitter_error_code(&body)),
               );
            } else {
               self
                  .sessions
                  .mark_endpoint_limited(session.id, endpoint)
                  .await;
            }
            if endpoint.ends_with("/SearchTimeline") {
               self
                  .sessions
                  .record_search_outcome(
                     session.id,
                     endpoint,
                     crate::stats::SearchAccountOutcome::RateLimited,
                  )
                  .await;
            }
            return Err(Error::RateLimited);
         }

         // 401 is a dead token. 403 + code 326 is a locked cookie session.
         // Anything else 403 is a resource denial and must not sideline the
         // session or the next reader will think the *profile* is gone.
         //
         // A 403 with an HTML body and no X error code is the edge refusing
         // this request, not the account: Cloudflare answers a 269-byte block
         // page this way, and reading it as dead credentials benched healthy
         // accounts for good. Only a JSON 403 can carry X's own verdict.
         //
         // One 401 is not a dead token either. A 1.1 call about another
         // account, such as its follow lists, is answered 401 when that
         // account is protected. X is refusing the resource; its verdict on
         // the token comes as an `errors` array. Benching on it would cost
         // one healthy account for every protected account an API client
         // asks about, so it is passed on as what it is.
         if status.as_u16() == 401 && target_not_authorized(&body) {
            let shown = log_upstream(&body);
            tracing::debug!(
               session_id = session.id,
               endpoint,
               "X will not show this account the target: {shown}"
            );
            self.sessions.disarm_meter(session);
            return Err(Error::ProtectedUser(format!("Status {status}: {shown}")));
         }
         // X does not take this account's `x-attest-token`. The answer names no
         // code, so it would pass for a refusal of what was asked and reach the
         // visitor. The token is dropped, and another account makes the call.
         if is_app_call(endpoint) && status.as_u16() == 403 && body.contains("invalid attestation")
         {
            tracing::warn!(
               session_id = session.id,
               endpoint,
               "X refused this account's x-attest-token"
            );
            self.refuse_attest_token(session);
            self.sessions.refund_if_metered(session, endpoint).await;
            self.sessions.sit_out(session.id, endpoint, ATTEST_REST);
            return Err(Error::NotAttested);
         }
         // X does not take the guest token beside the account's own sign-in.
         // That is no word on the account, whose next call asks for another.
         if is_app_call(endpoint)
            && session.signup.is_some()
            && twitter_error_code(&body) == Some(BAD_GUEST_TOKEN)
         {
            tracing::debug!(
               session_id = session.id,
               endpoint,
               "X refused this account's guest token"
            );
            self.drop_signup_guest(session);
            self.sessions.refund_if_metered(session, endpoint).await;
            return Err(Error::NotAttested);
         }
         // A call as X's Android app is signed in with a web client's cookies
         // ([`android`]), which X can stop taking from the app on any day and
         // from every account at once. What would be the end of the account
         // had its web client been told it is then no more than a rest from
         // this one query. X's own replacement for a `ct0` is still taken. So
         // is its word that the account is suspended, to a write of the
         // account's own settings: that costs it nothing but the next write.
         let cookie_on_app = is_app_call(endpoint)
            && session.kind == SessionKind::Cookie
            && session.signup.is_none();
         let own_suspension =
            is_settings_probe_endpoint(endpoint) && twitter_error_code(&body) == Some(64);
         if cookie_on_app
            && fresh_ct0.is_none()
            && !own_suspension
            && (status.as_u16() == 401
               || (status.as_u16() == 403 && twitter_error_code(&body).is_some()))
         {
            self.sessions.disarm_meter(session);
            let said = format!("Status {status}: {}", log_upstream(&body));
            return Err(self.credentials_refused(session, endpoint, said).await);
         }
         if status.as_u16() == 401
            || (status.as_u16() == 403
               && matches!(twitter_error_code(&body), Some(326 | 89 | 32)))
         {
            let shown = log_upstream(&body);
            tracing::error!(
               session_id = session.id,
               session_user = %session.username,
               "API request failed: {status} - {shown}"
            );
            self.sessions.record_event(
               crate::stats::AccountEvent::new(
                  session.id,
                  crate::stats::Restriction::CredentialsRejected,
                  endpoint,
                  "Upstream rejected account credentials",
               )
               .upstream(status.as_u16(), twitter_error_code(&body)),
            );
            self.sessions.disarm_meter(session);
            self.sessions.mark_rejected(session.id).await;
            return Err(Error::SessionRejected(format!("Status {status}: {shown}")));
         }

         if status.as_u16() == 403 && twitter_error_code(&body) == Some(353) {
            // The ct0 this account holds is no longer the one x.com accepts.
            // The rejection itself carries the replacement in its set-cookie,
            // so an account still in rotation recovers on this call: no page
            // load of x.com, and no second request. Only an account X answers
            // without a token is taken out of rotation.
            //
            // An account already in the stale pool stays there. Adopting the
            // cookie here would put it back into rotation on the next
            // accidental 353. An operator resurrects it from settings instead.
            let current_ct0 = self
               .sessions
               .ct0(session.id)
               .unwrap_or_else(|| session.ct0.clone());
            if !self.sessions.is_ct0_dead(session.id) {
               match fresh_ct0.filter(|ct0| ct0 != &current_ct0) {
                  Some(ct0) => self.sessions.hold_ct0(session.id, ct0),
                  None => self.sessions.mark_ct0_dead(session.id).await,
               }
            }
            self.sessions.refund_if_metered(session, endpoint).await;
            return Err(Error::TransientUpstream);
         }

         // 403 + code 64 is X refusing this account itself ("not permitted to
         // access this feature"): the account is suspended. A suspended account
         // cannot search, so one reserved for search joins the view pool, where
         // its cookie may still read profiles. The view attempt is the only one
         // it gets: if that comes back suspended too, the account is retired and
         // nothing is asked of it again — no search, no view, and no daily
         // settings probe to re-learn a verdict already known.
         let code = twitter_error_code(&body);
         if status.as_u16() == 403 && code == Some(64) {
            // Self-service and auxiliary endpoints (settings, credentials,
            // searchSafety, and strato calls such as translation) are gated
            // separately from search and profile reads: X returns code 64
            // there for accounts that answer SearchTimeline and UserTweets
            // with 200 and posts. Route them through the Settings probe so
            // they only pace filter sync, never benching or demoting the
            // account.
            //
            // Community calls are gated a third way: X refuses them to every
            // suspended account and still shows that account profiles. The
            // refusal marks the account, which keeps it off community calls,
            // and never retires it. The reader is not told an account is
            // suspended either, since it is not the one they asked about:
            // the call goes to another account. A list call is handled the
            // same way, so a suspended account is found out on the first one
            // and never tried on a list again.
            let probe = refusal_probe(endpoint);
            if probe != SuspensionProbe::Settings {
               self.sessions.record_event(
                  crate::stats::AccountEvent::new(
                     session.id,
                     crate::stats::Restriction::Suspended,
                     endpoint,
                     "Upstream reports account suspension or access refusal",
                  )
                  .upstream(status.as_u16(), code),
               );
            }
            let shown = log_upstream(&body);
            tracing::debug!(
               session_id = session.id,
               session_user = %session.username,
               endpoint,
               "X refuses this account: {shown}"
            );
            self.sessions.disarm_meter(session);
            let evidence = match probe {
               SuspensionProbe::Settings => "Settings write refused (code 64)",
               SuspensionProbe::Communities => "Community call refused (code 64)",
               SuspensionProbe::Lists => "List call refused (code 64)",
               SuspensionProbe::ProfileTimeline => "Profile/timeline call refused (code 64)",
               // `None` restriction: the event above already recorded it.
               SuspensionProbe::Data => "Account suspended",
               SuspensionProbe::SearchGate => "SearchTimeline refused by suspended-users gate",
            };
            self
               .sessions
               .note_suspended(session.id, probe, None, evidence)
               .await;
            // HTTP 403 code 64 is ALWAYS X refusing *our* requesting session
            // ("Your account is suspended and is not permitted to access this
            // feature"), never the target profile or post the visitor opened.
            // Settings probes still report `UserSuspended` to the filter-sync
            // and admin probe callers; every data/community/list/search call
            // returns `AccountRefused` so the retry loop rotates straight to a
            // healthy account instead of showing a live profile as suspended.
            if probe != SuspensionProbe::Settings {
               return Err(Error::AccountRefused);
            }
            return Err(Error::UserSuspended(format!("Status {status}: {shown}")));
         }

         // Empty or HTML 404s are X/WAF blips, not a missing tweet or user.
         // JSON 404s can still be a real gone resource.
         if status.as_u16() == 404 {
            if body.trim().is_empty() || serde_json::from_str::<serde_json::Value>(&body).is_err() {
               if endpoint.ends_with("/SearchTimeline") {
                  let (wire_path, variables) = graphql_request.unwrap_or_default();
                  let operation_id = wire_path.rsplit_once('/').map_or("", |(id, _)| id);
                  tracing::info!(
                     session_id = session.id,
                     session_user = %session.username,
                     proxy_port = self.pinned_port(session.id).unwrap_or(0),
                     query = search_query_of(variables),
                     operation_id,
                     client = %if is_app_call(endpoint) {
                        "Android app".to_owned()
                     } else {
                        super::browser::identity_for(session.id).to_string()
                     },
                     http_status = status.as_u16(),
                     content_type = content_type.as_ref().and_then(|v| v.to_str().ok()).unwrap_or(""),
                     ?body_bytes,
                     "search came back as an empty 404"
                  );
                  log_events::note(Event::SearchEmpty);
                  // The app's query answered nothing says that its id is no
                  // more, or that X will not have the app asked for. It is
                  // no word on the account, whose web searches are its own.
                  if !is_app_call(endpoint) {
                     self.tid.invalidate_session(session.id);
                     self.sessions.record_search_404(session.id).await;
                  }
                  self.sessions.refund_if_metered(session, endpoint).await;
                  return Err(Error::SearchRefused);
               } else {
                  tracing::trace!(
                     session_id = session.id,
                     session_user = %session.username,
                     endpoint,
                     "bodyless 404, retrying without a transaction id"
                  );
               }
               self.sessions.refund_if_metered(session, endpoint).await;
               return Err(Error::TransientUpstream);
            }
            if is_settings_not_found(endpoint, &body) {
               self.sessions.disarm_meter(session);
               return Err(Error::AccountSettingsNotFound);
            }
            let shown = log_upstream(&body);
            tracing::warn!(
               session_id = session.id,
               session_user = %session.username,
               endpoint,
               "API 404: {shown}"
            );
            self.sessions.disarm_meter(session);
            if let Err(err) = Self::check_api_errors(body.as_bytes()) {
               return Err(err);
            }
            return Err(Error::NotFound("Not found".into()));
         }

         let shown = match unclassified_http_detail(status, &body) {
            Ok(shown) => shown,
            Err(err) => {
               log_events::note(Event::UpstreamForbidden);
               self.sessions.refund_if_metered(session, endpoint).await;
               return Err(err);
            },
         };
         if matches!(status.as_u16(), 502 | 503 | 504) {
            tracing::warn!(
               session_id = session.id,
               session_user = %session.username,
               "API request failed: {status} - {shown}"
            );
            // The gateway reset this stream. Drop the HTTP/2 session so the
            // next call from this account does not wait on it again.
            let egress = if endpoint.ends_with("/SearchTimeline") {
               self.egress_for_search(session)
            } else {
               self.egress_for(session)
            };
            self.stack_for(endpoint).retire(Some(&egress));
         } else if status.is_server_error() {
            tracing::error!(
               session_id = session.id,
               session_user = %session.username,
               "API request failed: {status} - {shown}"
            );
         } else {
            // X refused the request itself, and says neither which call it
            // was nor what it asked. `400 invalid JSON body` came back for
            // POSTs alone, 282 times in a day, in bursts across several
            // queries, and this line named only the account that drew it.
            let asked = graphql_request.map_or("", |(_, variables)| variables);
            tracing::warn!(
               session_id = session.id,
               session_user = %session.username,
               endpoint,
               variables = %logged_variables(asked),
               "API request failed: {status} - {}",
               shown.trim_end()
            );
         }

         self.sessions.refund_if_metered(session, endpoint).await;
         return Err(Error::TwitterApi(format!("Status {status}: {shown}")));
      }

      self.sessions.disarm_meter(session);
      Ok((response.bytes().await?, response_limits))
   }

   /// The connections a call made under the key `endpoint` goes out on: the
   /// account's browser, or X's Android app.
   fn stack_for(&self, endpoint: &str) -> &HttpClient {
      if is_app_call(endpoint) {
         &self.app
      } else {
         &self.client
      }
   }

   /// X will not take the credentials of `session` for the call made under
   /// `endpoint`: what the caller is told, once the account has been put
   /// where that leaves it.
   ///
   /// Said to the web client it is the end of the account. Said to X's
   /// Android app it is not ([`Self::app_call_refused`]).
   async fn credentials_refused(
      &self,
      session: &SessionLease,
      endpoint: &str,
      said: String,
   ) -> Error {
      if is_app_call(endpoint)
         && session.kind == SessionKind::Cookie
         && session.signup.is_none()
      {
         self.app_call_refused(session, endpoint, &said);
         return Error::AccountRefused;
      }
      self.sessions.mark_rejected(session.id).await;
      Error::SessionRejected(said)
   }

   /// X refused an account a call made as its Android app. The account sits
   /// that query out as the app, and nothing else is held against it.
   fn app_call_refused(&self, session: &SessionLease, endpoint: &str, said: &str) {
      log_events::note(Event::AppRefused);
      tracing::debug!(
         session_id = session.id,
         session_user = %session.username,
         endpoint,
         "X refused this account a call as its Android app: {said}"
      );
      self.sessions.record_event(crate::stats::AccountEvent::new(
         session.id,
         crate::stats::Restriction::OperationRefused,
         endpoint,
         "X refused this call as its Android app; other calls are not affected",
      ));
      self
         .sessions
         .sit_out(session.id, endpoint, android::REFUSED_REST);
   }

   /// The shared keybox pool, also read and mutated by `/admin/stats/keyboxes`.
   #[must_use]
   pub fn keyboxes(&self) -> &Arc<crate::keyboxes::KeyboxPool> {
      &self.keyboxes
   }

   /// The liveness setting and schedule, read by its worker and the admin panel.
   #[must_use]
   pub fn liveness(&self) -> &Arc<super::liveness::Liveness> {
      &self.liveness
   }

   /// Live pacing settings for NSFW / search-safety filter clearing.
   #[must_use]
   pub fn filter_sync(&self) -> &Arc<super::filters::FilterSync> {
      &self.filter_sync
   }

   /// Wake the background NSFW / search-safety filter sync immediately.
   pub fn wake_filter_sync(&self) {
      self.filter_wakeup.notify_one();
   }

   /// Live pacing settings for `search_check` (`SearchTimeline` verification).
   #[must_use]
   pub fn search_check(&self) -> &Arc<super::search_check::SearchCheck> {
      &self.search_check
   }

   /// Number of search accounts currently waiting for `search_check`.
   pub async fn pending_search_check(&self) -> usize {
      self
         .sessions
         .search_audit_ids(endpoints::GRAPH_SEARCH_TIMELINE)
         .await
         .len()
   }

   fn attest_state(&self) -> std::sync::MutexGuard<'_, AttestState> {
      self
         .attest
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
   }

   /// The token an account holds for `device`, with more than `left` seconds of
   /// it to go.
   fn held_attest_token(
      &self,
      id: i64,
      device: &super::attestation::Device,
      left: i64,
   ) -> Option<Arc<str>> {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self
         .attest_state()
         .tokens
         .get(&id)
         .filter(|held| held.device == *device && held.expires_at > now + left)
         .map(|held| Arc::clone(&held.token))
   }

   /// The `x-attest-token` an account's app calls carry while it presents
   /// `device`. `None` without a device, which is without a usable keybox: the
   /// one time the header is left out.
   ///
   /// With one it is required. A call whose account holds no token waits for
   /// it to be minted, and is told [`Error::NotAttested`] when it was not, so
   /// that another account makes it. A token near its end is still sent while
   /// the next is minted. One past it never is: X refuses a token it does not
   /// take, where it would have answered without.
   async fn attest_token(
      &self,
      id: i64,
      device: Option<&super::attestation::Device>,
   ) -> Result<Option<Arc<str>>> {
      let Some(device) = device else {
         return Ok(None);
      };
      if let Some(token) = self.held_attest_token(id, device, ATTEST_RENEW_SECS) {
         return Ok(Some(token));
      }
      let minting = self.spawn_attest_mint(id);
      if let Some(token) = self.held_attest_token(id, device, ATTEST_MARGIN_SECS) {
         return Ok(Some(token));
      }
      let _ = timeout(ATTEST_PATIENCE, minting).await;
      if let Some(token) = self.held_attest_token(id, device, ATTEST_MARGIN_SECS) {
         return Ok(Some(token));
      }
      // The last usable keybox may have gone while this waited.
      if self.keyboxes.any_usable() {
         Err(Error::NotAttested)
      } else {
         Ok(None)
      }
   }

   /// Mint an account's token on a task of its own, so that a caller that gives
   /// up does not waste it.
   fn spawn_attest_mint(&self, id: i64) -> tokio::task::JoinHandle<()> {
      let api = self.clone();
      tokio::spawn(async move {
         let turn = Arc::clone(api.attest_state().minting.entry(id).or_default());
         let _turn = turn.lock().await;
         // Whoever had the turn before this one may have minted it.
         let Some(credentials) = api.sessions.credentials(id) else {
            return;
         };
         let Some(device) = api.phone_of(&credentials) else {
            return;
         };
         if api
            .held_attest_token(id, &device, ATTEST_RENEW_SECS)
            .is_some()
         {
            return;
         }
         if let Some(minted) = api.mint_attest_token(id).await {
            let kept = credentials.signup.is_some().then(|| minted.kept()).flatten();
            api.attest_state().tokens.insert(id, minted);
            if kept.is_some() {
               api.keep_attestation(id, kept).await;
            }
         } else {
            tracing::debug!(session_id = id, "could not mint an x-attest-token");
         }
      })
   }

   /// The phone an account's token is for. One created on a phone stays that
   /// phone whatever keyboxes there are, or whether there is any.
   pub(super) fn phone_of(
      &self,
      credentials: &crate::types::SessionCredentials,
   ) -> Option<super::attestation::Device> {
      credentials
         .signup
         .as_deref()
         .and_then(|s| s.device.rest.get("brand").and_then(serde_json::Value::as_str))
         .and_then(super::attestation::Brand::parse_family)
         .or_else(|| made_with(credentials))
         .map(|brand| super::attestation::Device::of(brand, credentials.id))
         .or_else(|| self.keyboxes.device_for(credentials.id, None))
         .or_else(|| {
            credentials
               .signup
               .is_some()
               .then(|| super::attestation::Device::of(super::attestation::Brand::Google, credentials.id))
         })
   }

   /// Keep the key and token an account's phone has now for the next start.
   async fn keep_attestation(&self, id: i64, held: Option<crate::types::Attestation>) {
      if let Err(err) = self.accounts.save_attestation(id, held.as_ref()).await {
         tracing::warn!(session_id = id, "could not keep an account's attestation key: {err}");
      }
   }

   /// X does not take the token an account sent.
   ///
   /// A phone keeps its key, and has the next token minted by it. Where that
   /// one is refused as soon as it is minted, the key goes as well.
   fn refuse_attest_token(&self, credentials: &crate::types::SessionCredentials) {
      let id = credentials.id;
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let kept = {
         let mut state = self.attest_state();
         match state.tokens.get_mut(&id) {
            Some(held) if credentials.signup.is_some() && held.expires_at == 0 => return,
            Some(held)
               if credentials.signup.is_some() && now - held.minted_at > ATTEST_TRIED_SECS =>
            {
               held.expires_at = 0;
               held.kept()
            },
            _ => {
               state.tokens.remove(&id);
               None
            },
         }
      };
      if credentials.signup.is_some() {
         let api = self.clone();
         tokio::spawn(async move { api.keep_attestation(id, kept).await });
      }
   }

   /// The key an account's phone enrolled and the last token it was given: the
   /// ones it holds, or else the ones it was imported or last ran with.
   async fn enrolled_before(
      &self,
      id: i64,
      device: &super::attestation::Device,
      client_uuid: &str,
      account: &str,
   ) -> Result<Option<AttestCached>> {
      let held = self.attest_state().tokens.get(&id).cloned();
      if let Some(held) = held {
         return Ok(Some(AttestCached {
            device: device.clone(),
            ..held
         }));
      }
      let Some(kept) = self.accounts.attestation(id).await? else {
         return Ok(None);
      };
      let key_id = super::attestation::Forged::key_id(client_uuid, account);
      Ok(
         super::attestation::Forged::hold(&kept.private_key, key_id).map(|key| {
            AttestCached {
               token:      kept.token.into(),
               expires_at: kept.expires_at,
               minted_at:  0,
               device:     device.clone(),
               key:        Arc::new(key),
            }
         }),
      )
   }

   /// Find out the numeric id of an account that is not known by one, for its
   /// next mint.
   fn look_up_user_id(&self, id: i64) {
      let api = self.clone();
      tokio::spawn(async move {
         if let Some(user_id) = api.session_user_id(id, true).await
            && let Some(credentials) = api.sessions.credentials(id)
         {
            crate::cache::ids::remember(&credentials.username, &user_id);
         }
      });
   }

   /// Have X mint an account's `x-attest-token` through its keybox: fetch a
   /// guest token, enrol a forged leaf that attests X's nonce, then exchange
   /// signed client data for the token ([`docs/ANDROID_ATTESTATION.md`]).
   ///
   /// The account signs in for it as it does on its other app calls, with its
   /// `OAuth` token or its cookies, and leaves through the exit those do: a
   /// phone has one address.
   async fn mint_attest_token(&self, id: i64) -> Option<AttestCached> {
      let credentials = self.sessions.credentials(id)?;
      let device = self.phone_of(&credentials)?;
      let Some(account) = self.known_user_id(id).await else {
         self.look_up_user_id(id);
         return None;
      };
      let credential = app_credential(&credentials);
      // The phone the token is for: the one the account was created on, where
      // that is known, as its headers present it ([`app_headers`]).
      let signup = credentials.signup.as_deref();
      let client_uuid = signup.map_or_else(
         || android::install_uuid("client uuid", credential),
         |signup| signup.device.client_uuid.clone(),
      );
      let presented = signup.map_or_else(
         || device.presented(),
         |signup| {
            super::attestation::Presented {
               model:        signup.device.model.clone(),
               os_version:   signup.device.os_version_number.clone(),
               version_code: signup.device.app.version_code.clone(),
            }
         },
      );
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let before = if signup.is_some() {
         // Not knowing whether there is a key is no reason to enrol another.
         let before = self.enrolled_before(id, &device, &client_uuid, &account).await;
         before
            .inspect_err(|err| {
               tracing::warn!(session_id = id, "could not read an account's attestation key: {err}");
            })
            .ok()?
      } else {
         None
      };
      if before
         .as_ref()
         .is_some_and(|before| before.expires_at > now + ATTEST_RENEW_SECS)
      {
         return before;
      }
      if before.is_none() && !self.keyboxes.any_usable_for(made_with(&credentials), signup.is_some()) {
         return None;
      }
      let via = self.app_exit(id);
      let guest: Arc<str> = if signup.is_some() {
         self.signup_guest(&credentials, Some(&device)).await?
      } else {
         self
            .ask_guest_token(&credentials, &via, Some(&device))
            .await?
            .into()
      };
      let mut caller = AttestCaller {
         credentials: &credentials,
         device:      &device,
         guest:       &guest,
         via:         &via,
         held:        None,
      };

      // A phone enrols its key once. From then on it has each token minted by
      // the key it has, and signs for it with the last one while that lasts.
      if let Some(before) = before {
         let last = (before.expires_at > now + ATTEST_MARGIN_SECS)
            .then(|| Some((Arc::clone(&before.token), Arc::clone(&before.key))));
         for held in last.into_iter().chain([None]) {
            caller.held = held;
            match self
               .attest_exchange(&caller, &before.key, &account, &client_uuid, &presented)
               .await
            {
               Ok((token, expires_at)) => {
                  return Some(AttestCached {
                     token,
                     expires_at,
                     minted_at: now,
                     device: device.clone(),
                     key: before.key,
                  });
               },
               // The key may be as good as ever. It is asked by again later.
               Err(Unminted::Unanswered) => return None,
               Err(Unminted::Refused) => {},
            }
         }
         tracing::warn!(session_id = id, "X no longer takes this account's key; it enrols another");
      }

      let signup_kb_id = signup.and_then(|s| s.keybox_id);
      let signup_kb_kind = signup.and_then(|s| super::attestation::KeyboxKind::parse(&s.keybox_kind));
      let (keybox_id, keybox, _) = self.keyboxes.pick_for_account(
         id,
         made_with(&credentials),
         signup_kb_id,
         signup_kb_kind,
      )?;
      let challenge = self.attest_nonce(&caller).await?;
      let forged = keybox
         .forge_for(&account, &challenge, &client_uuid, signup.map(|s| &s.device))
         .ok()?;
      let (enrol_status, enrolled_opt) = self
         .attest_call_status(&caller, ATTEST_ENROL, &forged.variables)
         .await?;
      let enrolled = enrolled_opt.unwrap_or(serde_json::Value::Null);
      let explicit_accept = enrolled
         .pointer("/data/verify_android_key_attestation")
         .and_then(serde_json::Value::as_bool);
      let err_code = enrolled
         .pointer("/errors/0/code")
         .and_then(serde_json::Value::as_i64);
      let rate_or_transient = enrol_status == 429
         || enrol_status >= 500
         || err_code.is_some_and(|code| NOT_THE_KEY.contains(&code));
      let outcome = if explicit_accept == Some(true) {
         super::attestation::EnrolOutcome::Accepted
      } else if explicit_accept == Some(false) && !rate_or_transient {
         super::attestation::EnrolOutcome::Refused
      } else if rate_or_transient || explicit_accept.is_none() {
         super::attestation::EnrolOutcome::RateLimited
      } else {
         super::attestation::EnrolOutcome::Refused
      };
      self.keyboxes.note_enrolment_outcome(keybox_id, outcome);
      if outcome != super::attestation::EnrolOutcome::Accepted {
         tracing::warn!(
            session_id = id,
            status = enrol_status,
            keybox_id,
            "X did not enrol this account's attestation key: {}",
            log_upstream(&enrolled.to_string())
         );
         return None;
      }

      let (token, expires_at) = self
         .attest_exchange(&caller, &forged, &account, &client_uuid, &presented)
         .await
         .ok()?;
      Some(AttestCached {
         token,
         expires_at,
         minted_at: now,
         device: device.clone(),
         key: Arc::new(forged),
      })
   }

   /// Have X mint a token for client data signed with the enrolled `key`, and
   /// say when it runs out.
   async fn attest_exchange(
      &self,
      caller: &AttestCaller<'_>,
      key: &super::attestation::Forged,
      account: &str,
      client_uuid: &str,
      presented: &super::attestation::Presented,
   ) -> std::result::Result<(Arc<str>, i64), Unminted> {
      let asked = |answer: Option<serde_json::Value>| answer.ok_or(Unminted::Unanswered);
      let given = asked(self.attest_call(caller, ATTEST_NONCE, "{}").await)?;
      let nonce = given
         .pointer("/data/generate_attestation_nonce/nonce")
         .and_then(serde_json::Value::as_str)
         .ok_or_else(|| unminted(&given))?;
      let signed = key.exchange_variables(account, nonce, client_uuid, presented);
      let exchanged = asked(self.attest_call(caller, ATTEST_EXCHANGE, &signed).await)?;
      let data = exchanged.pointer("/data/exchange_android_attestation_for_token");
      let token: Arc<str> = data
         .and_then(|data| data.get("token")?.as_str())
         .ok_or_else(|| unminted(&exchanged))?
         .into();
      let lasts_ms = data
         .unwrap_or_default()
         .get("expires_in")
         .and_then(serde_json::Value::as_f64)
         .unwrap_or(3_600_000.0);
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let ttl_exp = now + (lasts_ms as i64) / 1000;
      let jwt_exp = crate::attest_key::TokenFacts::read(&token)
         .map(|f| f.expires_at)
         .unwrap_or(0)
         .min(now + 86_400);
      Ok((token, ttl_exp.max(jwt_exp)))
   }

   /// A fresh nonce of X's, for a key to attest or client data to carry.
   async fn attest_nonce(&self, caller: &AttestCaller<'_>) -> Option<String> {
      let answer = self.attest_call(caller, ATTEST_NONCE, "{}").await?;
      let nonce = answer.pointer("/data/generate_attestation_nonce/nonce")?;
      Some(nonce.as_str()?.to_owned())
   }

   /// Make one attestation call, and read X's answer to it.
   ///
   /// X answers an account whose `ct0` is missing or old with the one to use.
   /// It is kept and the call made again: without a token the account makes no
   /// other call that could learn it.
   async fn attest_call(
      &self,
      caller: &AttestCaller<'_>,
      path: &str,
      variables: &str,
   ) -> Option<serde_json::Value> {
      self.attest_call_status(caller, path, variables).await?.1
   }

   async fn attest_call_status(
      &self,
      caller: &AttestCaller<'_>,
      path: &str,
      variables: &str,
   ) -> Option<(u16, Option<serde_json::Value>)> {
      let id = caller.credentials.id;
      let url = format!("{}/{path}", endpoints::API_URL);
      let mut renewed = false;
      loop {
         let (headers, body) = self.attest_request(caller, &url, variables)?;
         let answer = self
            .app
            .post_on(&url, &headers, body, Some(caller.via))
            .await
            .ok()?;
         let status = answer.status().as_u16();
         let fresh_ct0 = answer
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .find_map(ct0_cookie);
         if !renewed
            && status == 403
            && !has_app_token(caller.credentials)
            && !self.sessions.is_ct0_dead(id)
            && let Some(ct0) = fresh_ct0
         {
            self.sessions.hold_ct0(id, ct0);
            renewed = true;
            continue;
         }
         let raw = answer.bytes().await.ok()?;
         let said = serde_json::from_slice::<serde_json::Value>(&raw).ok();
         if said
            .as_ref()
            .and_then(|v| v.pointer("/errors/0/code"))
            .and_then(serde_json::Value::as_i64)
            == Some(BAD_GUEST_TOKEN)
         {
            self.drop_signup_guest(caller.credentials);
         }
         return Some((status, said));
      }
   }

   /// The headers and the body of an attestation call to `url`.
   ///
   /// A phone compresses what is long alone, and one that still holds a token
   /// sends it and signs the call with its key.
   fn attest_request(
      &self,
      caller: &AttestCaller<'_>,
      url: &str,
      variables: &str,
   ) -> Option<(header::HeaderMap, Bytes)> {
      let form = android::Form::Post;
      let plain = serde_json::json!({ "variables": variables }).to_string();
      let short = caller.credentials.signup.is_some() && plain.len() <= android::PLAIN_MAX;
      let mut headers = app_headers(
         caller.credentials,
         form,
         false,
         Some(caller.guest),
         Some(caller.device),
         caller.held.as_ref().map(|(token, _)| &**token),
      )
      .ok()?;
      self
         .sign_in_as_app(&mut headers, caller.credentials, "POST", url, "")
         .ok()?;
      if short {
         android::finish_plain_headers(&mut headers);
      } else {
         android::finish_headers(&mut headers, form);
      }
      if let Some((_, key)) = &caller.held {
         let signature = key.signature_of(plain.as_bytes()).parse().ok()?;
         headers = android::attested(&headers, signature);
      }
      let body = if short {
         Bytes::from(plain)
      } else {
         Bytes::from(android::gzip(plain.as_bytes()).ok()?)
      };
      Some((headers, body))
   }

   /// The exit an account's app calls leave through: a phone has one address.
   fn app_exit(&self, id: i64) -> Egress {
      self.app_exit_with_kind(id).0
   }

   pub(crate) fn app_exit_with_kind(&self, id: i64) -> (Egress, bool) {
      self
         .sessions
         .is_search_session(id)
         .then(|| self.search_proxy_for_with_kind(id))
         .flatten()
         .map_or_else(
            || (self.egress_for_id(id), false),
            |(proxy, is_residential)| {
               (
                  Egress {
                     session: id,
                     proxy:   Some(proxy),
                  },
                  is_residential,
               )
            },
         )
   }

   /// The guest token the app calls of an account imported with its signup
   /// carry: the one it signed up under for as long as the app keeps one, and
   /// from then on one its phone asks X for. `None` for any other account, and
   /// while X gives none.
   async fn signup_guest(
      &self,
      credentials: &crate::types::SessionCredentials,
      device: Option<&super::attestation::Device>,
   ) -> Option<Arc<str>> {
      let own = credentials.signup.as_deref()?.guest_token.as_str();
      let id = credentials.id;
      let next = || Guest::next(own, self.attest_state().guests.get(&id), now_ms());
      match next() {
         Guest::Carry(token) => return Some(token),
         Guest::Without => return None,
         Guest::Ask => {},
      }
      let turn = Arc::clone(self.attest_state().asking.entry(id).or_default());
      let _turn = turn.lock().await;
      // Whoever had the turn before this one may have been given it.
      match next() {
         Guest::Carry(token) => return Some(token),
         Guest::Without => return None,
         Guest::Ask => {},
      }
      let token: Option<Arc<str>> = self
         .ask_guest_token(credentials, &self.app_exit(id), device)
         .await
         .map(Into::into);
      if token.is_none() {
         tracing::debug!(session_id = id, "X gave this account's phone no guest token");
      }
      self.attest_state().guests.insert(id, HeldGuest {
         token:       token.clone(),
         retry_at_ms: now_ms() + GUEST_RETRY_MS,
      });
      token
   }

   /// X does not take the guest token an account carries: its next call asks
   /// for another.
   fn drop_signup_guest(&self, credentials: &crate::types::SessionCredentials) {
      if credentials.signup.is_some() {
         self.attest_state().guests.insert(credentials.id, HeldGuest {
            token:       None,
            retry_at_ms: 0,
         });
      }
   }

   /// Ask X for a guest token as the app does, with nothing of the account's
   /// but its phone.
   async fn ask_guest_token(
      &self,
      credentials: &crate::types::SessionCredentials,
      via: &Egress,
      device: Option<&super::attestation::Device>,
   ) -> Option<String> {
      let form = android::Form::Rest;
      let mut headers = app_headers(credentials, form, false, None, device, None).ok()?;
      headers.insert(
         header::AUTHORIZATION,
         header::HeaderValue::from_static(endpoints::BEARER_TOKEN_NO_TID),
      );
      android::finish_headers(&mut headers, form);
      let answer = self
         .app
         .post_once_on(android::GUEST_URL, &headers, Bytes::new(), Some(via))
         .await
         .ok()?;
      if !answer.status().is_success() {
         return None;
      }
      android::guest_token(&answer.bytes().await.ok()?)
   }

   /// The headers of X's Android app on a call to `url`, signed in as
   /// `session`.
   ///
   /// The app signs with the `OAuth` 1.0a token it was given at login, the
   /// `fields` of a form included. An account held as cookies has none, and
   /// they let it in as well, beside the app's bearer token, which asks for no
   /// transaction id. Signed-in calls carry no `x-guest-token`, but for those
   /// of an account imported with its signup's ([`Self::signup_guest`]).
   async fn android_headers(
      &self,
      session: &SessionLease,
      method: &str,
      url: &str,
      fields: &str,
      form: android::Form,
      polling: bool,
   ) -> Result<header::HeaderMap> {
      // The phone is of the account's keybox's brand, and the token is for
      // that phone.
      let device = self.phone_of(session);
      let guest = self.signup_guest(session, device.as_ref()).await;
      let token = self.attest_token(session.id, device.as_ref()).await?;
      let mut headers = app_headers(
         session,
         form,
         polling,
         guest.as_deref(),
         device.as_ref(),
         token.as_deref(),
      )?;
      self.sign_in_as_app(&mut headers, session, method, url, fields)?;
      android::finish_headers(&mut headers, form);
      Ok(headers)
   }

   /// `headers` with the signature the app puts on a `POST` of `plain`, for an
   /// account created on a phone. It is by the key of the token they carry.
   fn attest_body(
      &self,
      credentials: &crate::types::SessionCredentials,
      headers: header::HeaderMap,
      plain: &[u8],
   ) -> header::HeaderMap {
      let Some(token) = headers.get("x-attest-token") else {
         return headers;
      };
      if credentials.signup.is_none() {
         return headers;
      }
      let key = self
         .attest_state()
         .tokens
         .get(&credentials.id)
         .filter(|held| held.token.as_bytes() == token.as_bytes())
         .map(|held| Arc::clone(&held.key));
      match key.and_then(|key| key.signature_of(plain).parse().ok()) {
         Some(signature) => android::attested(&headers, signature),
         None => headers,
      }
   }

   /// Refresh an account's home timeline as the app does: the `POST` of a query
   /// of its own, with `body` compressed.
   pub(super) async fn refresh_home(&self, session: &SessionLease, url: &str, body: &str) {
      let form = android::Form::Post;
      let Ok(headers) = self
         .android_headers(session, "POST", url, "", form, false)
         .await
      else {
         return;
      };
      let headers = self.attest_body(session, headers, body.as_bytes());
      if let Ok(packed) = android::gzip(body.as_bytes()) {
         let via = self.app_exit(session.id);
         let _ = self
            .app
            .post_on(url, &headers, Bytes::from(packed), Some(&via))
            .await;
      }
   }

   /// Ask how many notifications an account has, as the app's badge does. That
   /// is by another client within the app, which names itself first and takes
   /// no `br`.
   pub(super) async fn poll_badge(&self, session: &SessionLease, url: &str) {
      let form = android::Form::Rest;
      let Ok(mut headers) = self
         .android_headers(session, "GET", url, "", form, false)
         .await
      else {
         return;
      };
      headers.insert(header::ACCEPT_ENCODING, header::HeaderValue::from_static("gzip"));
      headers.insert(super::http::LEAD, header::HeaderValue::from_static("badge"));
      let via = self.app_exit(session.id);
      let _ = self.app.get_on(url, &headers, Some(&via)).await;
   }

   /// Sign an account in on a call of the app's: its `authorization`, after the
   /// headers the app sets before it (including `x-attest-token`, placed in
   /// [`android::headers`]).
   ///
   /// An account the app's own way of signing in is known for, its `OAuth`
   /// 1.0a token, signs with that as the app does. One held as cookies alone
   /// sends the app's bearer token and its cookies, which X takes too.
   fn sign_in_as_app(
      &self,
      headers: &mut header::HeaderMap,
      credentials: &crate::types::SessionCredentials,
      method: &str,
      url: &str,
      fields: &str,
   ) -> Result<()> {
      let by_token = has_app_token(credentials);
      let authorization = if by_token {
         android::sign(
            method,
            url,
            fields,
            &credentials.oauth_token,
            &credentials.oauth_secret,
         )
         .parse()
         .map_err(|_| Error::Internal("invalid OAuth header value".into()))?
      } else {
         header::HeaderValue::from_static(endpoints::BEARER_TOKEN_NO_TID)
      };
      headers.insert(header::AUTHORIZATION, authorization);
      if by_token {
         return Ok(());
      }
      let ct0 = self
         .sessions
         .ct0(credentials.id)
         .unwrap_or_else(|| credentials.ct0.clone());
      install_csrf(headers, &credentials.auth_token, &ct0)
   }

   /// Make a call an account makes about itself as X's Android app: one that is
   /// no query of the app's. It is a `POST` of `body`, or a `GET` without one.
   ///
   /// A phone has one address, so a search account's leaves through the exit
   /// its searches leave through.
   pub(super) async fn send_own_as_app(
      &self,
      session: &SessionLease,
      url: &str,
      body: Option<android::Body>,
   ) -> Result<super::http::Response> {
      let via = if self.sessions.is_search_session(session.id) {
         self.egress_for_search(session)
      } else {
         self.egress_for(session)
      };
      let form = android::Form::Rest;
      let Some(body) = body else {
         let headers = self
            .android_headers(session, "GET", url, "", form, false)
            .await?;
         return self.app.get_on(url, &headers, Some(&via)).await;
      };
      let mut headers = self
         .android_headers(session, "POST", url, body.signed(), form, false)
         .await?;
      headers.insert(
         header::CONTENT_TYPE,
         header::HeaderValue::from_static(body.content_type()),
      );
      let headers = self.attest_body(session, headers, body.text().as_bytes());
      let text = bytes::Bytes::from_static(body.text().as_bytes());
      self.app.post_on(url, &headers, text, Some(&via)).await
   }

   /// Send one authenticated Android `GET` over the account's app exit for
   /// liveness/cover traffic (typeahead, searchSafetyReadonly, avatars, post).
   pub(super) async fn app_get_on_exit(
      &self,
      session: &SessionLease,
      url: &str,
      form: android::Form,
      polling: bool,
   ) {
      let Ok(headers) = self
         .android_headers(session, "GET", url, "", form, polling)
         .await
      else {
         return;
      };
      let via = self.app_exit(session.id);
      let _ = self.app.get_on(url, &headers, Some(&via)).await;
   }

   /// Run one Play Integrity background attempt (`GenerateAttestationNonce` ->
   /// `GenerateAttestationTokenV2`) carrying the account's OAuth, guest
   /// token, and `x-attest-token` + `x-attest-signature`. Returns `Some(true)`
   /// if X issued a PI token, `Some(false)` if X rejected it (e.g. code 214),
   /// or `None` if the request could not be sent.
   pub(super) async fn attempt_play_integrity(
      &self,
      session: &SessionLease,
      pi_token: &str,
   ) -> Option<bool> {
      let device = self.phone_of(session)?;
      let account = self.known_user_id(session.id).await?;
      let guest = self.signup_guest(session, Some(&device)).await?;
      let _ = self.attest_token(session.id, Some(&device)).await;
      let held = self
         .attest_state()
         .tokens
         .get(&session.id)
         .map(|entry| (Arc::clone(&entry.token), Arc::clone(&entry.key)));
      let via = self.app_exit(session.id);
      let caller = AttestCaller {
         credentials: session,
         device: &device,
         guest: &guest,
         via: &via,
         held,
      };
      let nonce = self.attest_nonce(&caller).await?;
      let signup = session.signup.as_deref();
      let client_uuid = signup.map_or_else(
         || android::install_uuid("client uuid", app_credential(session)),
         |s| s.device.client_uuid.clone(),
      );
      let presented = signup.map_or_else(
         || device.presented(),
         |s| super::attestation::Presented {
            model:        s.device.model.clone(),
            os_version:   s.device.os_version_number.clone(),
            version_code: s.device.app.version_code.clone(),
         },
      );
      let user_agent = signup.map_or_else(
         || device.user_agent(),
         |s| s.device.user_agent.clone(),
      );
      let attestation_object =
         super::attestation::client_data(&account, &nonce, &client_uuid, &presented);
      let variables = serde_json::json!({
         "account_id": account,
         "attestation_object": attestation_object,
         "signed_attestation_object": pi_token,
         "device_id": client_uuid,
         "user_agent": user_agent,
      })
      .to_string();
      let answer = self.attest_call(&caller, ATTEST_PI_V2, &variables).await?;
      Some(
         answer
            .pointer("/data/verify_play_integrity_attestation_v2/token")
            .and_then(serde_json::Value::as_str)
            .is_some(),
      )
   }

   /// Make an app telemetry `POST` (the `/1.1/jot` client-event log) the way the
   /// app does: the app's **bearer** token rather than the account's own auth —
   /// the endpoint answers an authenticated session (`auth_token`/`ct0`/csrf)
   /// `404` — a gzipped form body, and the account's device and search exit so
   /// the telemetry shares its searches' address. No csrf is installed, so the
   /// jar attaches only the replayable cookies (`twid`, `guest_id`, `lang`).
   pub(super) async fn send_app_telemetry(
      &self,
      session: &SessionLease,
      url: &str,
      body: &str,
   ) -> Result<super::http::Response> {
      let via = if self.sessions.is_search_session(session.id) {
         self.egress_for_search(session)
      } else {
         self.egress_for(session)
      };
      let device = self.phone_of(session);
      let guest = self.signup_guest(session, device.as_ref()).await;
      // A phone signs its log in with the account's own token, the form's
      // fields included, and with its key.
      let phone = session.signup.is_some();
      let token = if phone {
         self.attest_token(session.id, device.as_ref()).await?
      } else {
         None
      };
      let mut headers = app_headers(
         session,
         android::Form::Rest,
         false,
         guest.as_deref(),
         device.as_ref(),
         token.as_deref(),
      )?;
      if phone {
         self.sign_in_as_app(&mut headers, session, "POST", url, body)?;
         headers = self.attest_body(session, headers, body.as_bytes());
      } else {
         headers.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static(endpoints::BEARER_TOKEN_NO_TID),
         );
      }
      headers.insert(header::CONTENT_ENCODING, header::HeaderValue::from_static("gzip"));
      headers.insert(header::ACCEPT_ENCODING, header::HeaderValue::from_static("br, gzip"));
      headers.insert(
         header::CONTENT_TYPE,
         header::HeaderValue::from_static("application/x-www-form-urlencoded"),
      );
      headers.insert(super::http::LEAD, header::HeaderValue::from_static("log"));
      let gzipped = android::gzip(body.as_bytes())?;
      self.app.post_on(url, &headers, Bytes::from(gzipped), Some(&via)).await
   }


   async fn graphql_headers(
      &self,
      session: &SessionLease,
      method: &str,
      base_url: &str,
      endpoint: &str,
      variables: &str,
      features: &str,
      field_toggles: Option<&str>,
      with_tid: bool,
   ) -> Result<header::HeaderMap> {
      browser_account(session)?;
      let mut headers = header::HeaderMap::new();

      let transaction_id = match session.kind {
         SessionKind::OAuth => {
            let auth_url = format!("{base_url}/{endpoint}");
            let mut oauth_params = vec![("variables", variables), ("features", features)];
            if let Some(toggles) = field_toggles {
               oauth_params.push(("fieldToggles", toggles));
            }
            let auth = super::oauth1_sign(
               method,
               &auth_url,
               &oauth_params,
               &session.oauth_token,
               &session.oauth_secret,
            );
            headers.insert(
               header::AUTHORIZATION,
               auth
                  .parse()
                  .map_err(|_| Error::Internal("invalid OAuth header value".into()))?,
            );
            None
         },
         SessionKind::Cookie => {
            let api_path = format!("/i/api/graphql/{endpoint}");
            let strict_tid =
               endpoint.ends_with("/SearchTimeline") || self.sessions.is_search_session(session.id);
            let (bearer, tid) = if with_tid {
               self
                  .bearer_and_tid_for(session.id, strict_tid, method, &api_path)
                  .await
            } else {
               (endpoints::BEARER_TOKEN_NO_TID, None)
            };
            // Never send an unsigned SearchTimeline request when TID is
            // enabled: X answers TID-less searches with empty pages or 404s.
            // Signal the caller so it refunds/rests under the canonical
            // endpoint key and rotates to another search account.
            if self.tid_enabled
               && with_tid
               && endpoint.ends_with("/SearchTimeline")
               && tid.is_none()
            {
               return Err(Error::NoTransactionId);
            }

            headers.insert(
               header::AUTHORIZATION,
               header::HeaderValue::from_str(bearer)
                  .map_err(|_| Error::Internal("invalid bearer token value".into()))?,
            );
            headers.insert(
               "x-twitter-auth-type",
               header::HeaderValue::from_static("OAuth2Session"),
            );
            let ct0 = self
               .sessions
               .ct0(session.id)
               .unwrap_or_else(|| session.ct0.clone());
            install_csrf(&mut headers, &session.auth_token, &ct0)?;
            // A same-origin GraphQL GET does not send Origin; POST requests do.
            if method == "POST" {
               headers.insert(
                  header::ORIGIN,
                  header::HeaderValue::from_static("https://x.com"),
               );
            }
            headers.insert(
               header::CONTENT_TYPE,
               header::HeaderValue::from_static("application/json"),
            );
            // Client hints, fetch metadata and the user agent come from the
            // session's browser profile; setting them here would contradict it.

            if let Some(referer) = endpoints::search_referer(endpoint, variables)
               .or_else(|| endpoints::explore_referer(endpoint, variables))
               .or_else(|| endpoints::trend_referer(endpoint, variables))
               .or_else(|| endpoints::game_referer(endpoint, variables))
               && let Ok(val) = header::HeaderValue::from_str(&referer)
            {
               headers.insert(header::REFERER, val);
            }
            tid
         },
      };

      // Common headers, in the order X's web client sets them: language,
      // active user, then the transaction id. Chromium sends its own order
      // whatever this one is, but Firefox sends a page's headers as the page
      // set them.
      headers.insert(
         "x-twitter-client-language",
         header::HeaderValue::from_static("en"),
      );
      headers.insert(
         "x-twitter-active-user",
         header::HeaderValue::from_static("yes"),
      );
      if let Some(tid) = transaction_id
         && let Ok(val) = tid.parse()
      {
         headers.insert("x-client-transaction-id", val);
      }
      // The web client's own, set after the transaction id. An OAuth
      // session is no browser and says no time zone.
      if session.kind == SessionKind::Cookie
         && let Some(zone) = self.timezone_header(session.id).await
      {
         headers.insert("timezone", zone);
      }

      Ok(headers)
   }

   async fn cookie_json_request<T>(&self, session_key: &str, api_path: &str, url: &str) -> Result<T>
   where
      T: DeserializeOwned,
   {
      let session = self
         .charged_session(session_key, Some(SessionKind::Cookie))
         .await?;
      browser_account(&session)?;

      let (bearer, tid) = self.bearer_and_tid(session.id, false, api_path).await;
      let mut headers = header::HeaderMap::new();
      headers.insert(
         header::AUTHORIZATION,
         header::HeaderValue::from_str(bearer)
            .map_err(|_| Error::Internal("invalid bearer token value".into()))?,
      );
      headers.insert(
         "x-twitter-auth-type",
         header::HeaderValue::from_static("OAuth2Session"),
      );
      let ct0 = self
         .sessions
         .ct0(session.id)
         .unwrap_or_else(|| session.ct0.clone());
      install_csrf(&mut headers, &session.auth_token, &ct0)?;
      // No Origin: every URL this is called with is a GET on x.com itself,
      // and a browser sends none with a same-origin GET.
      headers.insert(
         "x-twitter-client-language",
         header::HeaderValue::from_static("en"),
      );
      headers.insert(
         "x-twitter-active-user",
         header::HeaderValue::from_static("yes"),
      );
      if let Some(tid) = tid
         && let Ok(value) = tid.parse()
      {
         headers.insert("x-client-transaction-id", value);
      }
      if let Some(zone) = self.timezone_header(session.id).await {
         headers.insert("timezone", zone);
      }

      let response = self
         .client
         .get_on(url, &headers, Some(&self.egress_for(&session)))
         .await?;
      let (bytes, _) = self
         .account_response(&session, session_key, response)
         .await?;
      drop(session);
      serde_json::from_slice(&bytes)
         .map_err(|err| Error::Internal(format!("Response parse error: {err}")))
   }
}

#[path = "client_endpoints.rs"] mod endpoint_methods;
pub use endpoint_methods::{
   OpenProfile,
   SpaceSpeaker,
   WatchedBroadcast,
   WatchedSpace,
   from_user_tweets,
   recheck_empty,
};
#[cfg(test)]
mod tests {
   use super::*;

   #[tokio::test]
   async fn only_paid_global_community_search_is_free_of_the_client_budget() {
      for endpoint in [
         endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH,
         endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH_LATEST,
      ] {
         assert!(ApiClient::cost_of(endpoint) > 0.0);
         budget::SEARCH_PASS
            .scope(true, async {
               assert_eq!(ApiClient::cost_of(endpoint), 0.0);
               assert!(ApiClient::cost_of(endpoints::GRAPH_SEARCH_TIMELINE) > 0.0);
               assert!(ApiClient::cost_of(endpoints::GRAPH_COMMUNITY_TWEETS) > 0.0);
            })
            .await;
      }
   }

   #[test]
   fn graphql_post_body_encodes_objects_and_omits_unused_toggles() {
      let variables = r##"{"rawQuery":"#かんぱに","count":20}"##;
      let features = r#"{"enabled":true}"#;
      let id = Some("abc-DEF_123");
      let body = graphql_post_body(id, variables, Some(features), None).unwrap();
      let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
      assert_eq!(
         payload,
         serde_json::json!({
            "variables": {"rawQuery": "#かんぱに", "count": 20},
            "features": {"enabled": true},
            "queryId": "abc-DEF_123",
         })
      );

      let body =
         graphql_post_body(id, variables, Some(features), Some(r#"{"extra":false}"#)).unwrap();
      let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
      assert_eq!(payload["fieldToggles"], serde_json::json!({"extra": false}));
      assert!(graphql_post_body(id, variables, Some("[]"), None).is_err());
      assert!(graphql_post_body(id, variables, Some(features), Some("null")).is_err());
      assert!(graphql_post_body(id, "{}{}", Some(features), None).is_err());
      assert!(graphql_post_body(id, "{bad}", Some(features), None).is_err());
   }

   #[test]
   fn only_a_400_invalid_json_body_is_retried_as_a_get() {
      // The refusal X returns in bursts for a read sent as a POST, worded
      // exactly as it logs it, triggers the GET retry.
      assert!(is_invalid_json_body("Status 400 Bad Request: invalid JSON body\n"));
      // A different 400, a gateway blip, or an empty 404 does not.
      assert!(!is_invalid_json_body("Status 400 Bad Request: something else"));
      assert!(!is_invalid_json_body("Status 503 Service Unavailable"));
      assert!(!is_invalid_json_body("Status 404 Not Found: invalid JSON body"));
      assert!(!is_gateway_blip("Status 400 Bad Request: invalid JSON body\n"));
   }

   #[test]
   fn a_post_names_its_query_id_last_as_the_web_client_does() {
      // Chrome's `HomeLatestTimeline` of 2026-12-16, its variables and
      // features cut short: these four keys, in this order, and the id the
      // path has.
      let path = "OU8f68yfaJlbpTNIeZc33Q/HomeLatestTimeline";
      let body = graphql_post_body(
         query_id_of(path),
         r#"{"count":20,"enableRanking":false}"#,
         Some(r#"{"rweb_video_screen_enabled":false}"#),
         Some(r#"{"withPayments":false}"#),
      )
      .unwrap();
      assert_eq!(
         str::from_utf8(&body).unwrap(),
         r#"{"variables":{"count":20,"enableRanking":false},"features":{"rweb_video_screen_enabled":false},"fieldToggles":{"withPayments":false},"queryId":"OU8f68yfaJlbpTNIeZc33Q"}"#
      );

      // A search has no field toggles: the id follows its features.
      let search = graphql_post_body(
         query_id_of(endpoints::GRAPH_SEARCH_TIMELINE),
         &endpoints::search_vars("lol", None, "Latest"),
         Some(endpoints::SEARCH_FEATURES),
         None,
      )
      .unwrap();
      let search = str::from_utf8(&search).unwrap();
      assert!(
         search.starts_with(r#"{"variables":{"rawQuery":"lol","count":20,"#),
         "{search}"
      );
      let id = endpoints::GRAPH_SEARCH_TIMELINE
         .strip_suffix("/SearchTimeline")
         .unwrap();
      assert!(
         search.ends_with(&format!(r#"false}},"queryId":"{id}"}}"#)),
         "{search}"
      );
      assert_eq!(search.matches("queryId").count(), 1);

      // The id is the path's first part, and a path without one names none.
      assert_eq!(query_id_of(path), Some("OU8f68yfaJlbpTNIeZc33Q"));
      assert_eq!(query_id_of("SearchTimeline"), None);
      assert_eq!(query_id_of("/SearchTimeline"), None);
      let bare = graphql_post_body(None, "{}", Some("{}"), None).unwrap();
      assert_eq!(
         str::from_utf8(&bare).unwrap(),
         r#"{"variables":{},"features":{}}"#
      );

      // A query with no features names none: Chrome's
      // `usePremiumPaywallOnLoadMutation` of 2026-12-16, the whole body.
      let featureless =
         graphql_post_body(Some("F6gikc1Bwzry7oHMrdrYzg"), "{}", None, None).unwrap();
      assert_eq!(
         str::from_utf8(&featureless).unwrap(),
         r#"{"variables":{},"queryId":"F6gikc1Bwzry7oHMrdrYzg"}"#
      );
   }

   #[test]
   fn the_variables_a_refused_call_is_logged_with_show_what_does_not_print() {
      // As they are, where everything prints.
      let plain = r##"{"rawQuery":"#かんぱに lol","count":20}"##;
      assert_eq!(logged_variables(plain), plain);
      // What a terminal would not show is written out.
      assert_eq!(
         logged_variables("{\"screen_name\":\"a\u{200b}b\u{feff}\tc\u{a0}d\"}"),
         r#"{"screen_name":"a\u{200b}b\u{feff}\u{9}c\u{a0}d"}"#
      );
      // A JSON escape is already text, and stays what it is.
      assert_eq!(logged_variables(r#"{"q":"\u0000"}"#), r#"{"q":"\u0000"}"#);
      // No more than the first of them.
      let long = "x".repeat(LOGGED_VARIABLES_CHARS + 50);
      let shown = logged_variables(&long);
      assert_eq!(shown.chars().count(), LOGGED_VARIABLES_CHARS + 1);
      assert!(shown.ends_with('…'));
      assert_eq!(
         logged_variables(&"x".repeat(LOGGED_VARIABLES_CHARS)).len(),
         LOGGED_VARIABLES_CHARS
      );
      assert_eq!(logged_variables(""), "");
   }

   #[test]
   fn a_search_url_is_the_one_chrome_sends() {
      let url = graphql_get_url(
         endpoints::GRAPHQL_URL,
         "vLHjqbDv7TPFMBkIIO1nOA/SearchTimeline",
         &endpoints::search_vars("lol memes", None, "Top"),
         Some("FEATURES"),
         None,
      );
      // A Chrome search for `lol memes`, as recorded, up to its features: the
      // keys in the web client's order and the space as `%20`.
      assert_eq!(
         url,
         "https://x.com/i/api/graphql/vLHjqbDv7TPFMBkIIO1nOA/SearchTimeline?variables=%7B%22rawQuery%22%3A%22lol%20memes%22%2C%22count%22%3A20%2C%22querySource%22%3A%22typed_query%22%2C%22product%22%3A%22Top%22%2C%22withGrokTranslatedBio%22%3Atrue%2C%22withQuickPromoteEligibilityTweetFields%22%3Afalse%7D&features=FEATURES"
      );
   }

   #[test]
   fn a_search_is_a_get_unless_the_mode_is_post() {
      use crate::types::SearchRequestMode;
      let get = endpoints::GRAPH_SEARCH_TIMELINE;
      let post = endpoints::GRAPH_SEARCH_TIMELINE_POST;
      assert_eq!(search_order(SearchRequestMode::Get), (get, None));
      assert_eq!(search_order(SearchRequestMode::Post), (post, None));
      // With both to hand it is the browser's verb, every time, and the
      // other is what a search goes on to.
      for _ in 0..4 {
         assert_eq!(search_order(SearchRequestMode::Both), (get, Some(post)));
      }
      assert!(!sends_post(SessionKind::Cookie, get));
      assert!(sends_post(SessionKind::Cookie, post));
   }

   /// X's answer to the app from an account it had suspended, as recorded on
   /// 2026-12-22. Read in the app's shape it named no field of the web
   /// client's search, and the account went on being asked.
   #[test]
   fn an_account_suspended_from_search_is_known_by_the_apps_answer() {
      let app = android::query(android::SEARCH_KEY).unwrap();
      for tab in ["Latest", "Top"] {
         let body = format!(
            r#"{{"data":{{"search":{{"rest_id":"lol","timeline_response":{{"id":"VGltZWxpbmU6"}}}}}},"errors":[{{"extensions":{{"kind":"Validation","name":"InvalidArgument","source":"Client"}},"kind":"Validation","locations":[{{"column":3,"line":2632}}],"message":"InvalidArgument: ProductDisabled: Closed gate stopped execution of the pipeline ({tab}TabSrpDenySuspendedUsers)","name":"InvalidArgument","path":["search","timeline_response","timeline"],"source":"Client"}}]}}"#
         );
         let web = android::web_answer(app, body.as_bytes())
            .unwrap()
            .to_string();
         let web = web.as_bytes();
         let envelope: GqlResponse<SearchTimelineData> = serde_json::from_slice(web).unwrap();
         let message = search_timeline_failure(web, &envelope.errors).unwrap();
         assert!(is_suspended_search_gate(message), "{message}");
         assert_eq!(search_request_refusal(message), None);
         assert!(search_answer_is_empty(web));
      }
      let found = android::web_answer(
         app,
         br#"{"data":{"search":{"timeline_response":{"timeline":{"instructions":[{"__typename":"TimelineAddEntries","entries":[{"entry_id":"tweet-1","content":{"content":{"tweet_results":{"result":{"rest_id":"1"}}}}}]}]}}}}}"#,
      )
      .unwrap();
      assert!(!search_answer_is_empty(found.to_string().as_bytes()));
   }

   #[test]
   fn a_query_with_no_features_names_none() {
      // Chrome's `NFLSchedule` of 2026-12-16, the whole request URL: its
      // operation declares no feature switches, and no `features` is sent.
      assert_eq!(
         graphql_get_url(
            endpoints::GRAPHQL_URL,
            endpoints::GRAPH_NFL_SCHEDULE,
            r#"{"end_time":"1797854400000","start_time":"1797249600000"}"#,
            None,
            None,
         ),
         "https://x.com/i/api/graphql/I0s-QbdS2Bq_PRCSTCoz8g/NFLSchedule?variables=%7B%22end_time%22%3A%221797854400000%22%2C%22start_time%22%3A%221797249600000%22%7D"
      );
      // Its field toggles, where it has any, follow the variables.
      assert_eq!(
         graphql_get_url(
            endpoints::GRAPHQL_URL,
            "x/Query",
            "{}",
            None,
            Some(r#"{"a":true}"#)
         ),
         "https://x.com/i/api/graphql/x/Query?variables=%7B%7D&fieldToggles=%7B%22a%22%3Atrue%7D"
      );
      assert!(has_no_features("{}"));
      assert!(has_no_features(" {} "));
      assert!(!has_no_features(endpoints::SEARCH_FEATURES));
      assert!(!has_no_features(r#"{"a":false}"#));
   }

   /// The first page of the Top tab for `lolol`, as Chrome 159 sent it on
   /// 2026-12-18 (HTTP/3, decrypted): the whole request URL.
   const CHROME_SEARCH_URL: &str = "https://x.com/i/api/graphql/sWZ1gDRWJeyq091NSuyu8A/SearchTimeline?variables=%7B%22rawQuery%22%3A%22lolol%22%2C%22count%22%3A20%2C%22querySource%22%3A%22typed_query%22%2C%22product%22%3A%22Top%22%2C%22withGrokTranslatedBio%22%3Atrue%2C%22withQuickPromoteEligibilityTweetFields%22%3Afalse%7D&features=%7B%22rweb_video_screen_enabled%22%3Afalse%2C%22rweb_cashtags_enabled%22%3Atrue%2C%22responsive_web_jetfuel_supplementary_frame_enabled%22%3Afalse%2C%22profile_label_improvements_pcf_label_in_post_enabled%22%3Atrue%2C%22responsive_web_profile_redirect_enabled%22%3Atrue%2C%22rweb_tipjar_consumption_enabled%22%3Afalse%2C%22verified_phone_label_enabled%22%3Afalse%2C%22creator_subscriptions_tweet_preview_api_enabled%22%3Atrue%2C%22responsive_web_graphql_timeline_navigation_enabled%22%3Atrue%2C%22premium_content_api_read_enabled%22%3Afalse%2C%22communities_web_enable_tweet_community_results_fetch%22%3Atrue%2C%22c9s_tweet_anatomy_moderator_badge_enabled%22%3Atrue%2C%22responsive_web_grok_analyze_button_fetch_trends_enabled%22%3Afalse%2C%22responsive_web_grok_analyze_post_followups_enabled%22%3Atrue%2C%22rweb_cashtags_composer_attachment_enabled%22%3Atrue%2C%22responsive_web_jetfuel_frame%22%3Atrue%2C%22rweb_sports_post_context_enabled%22%3Atrue%2C%22x_elections_post_context_enabled%22%3Atrue%2C%22responsive_web_grok_share_attachment_enabled%22%3Atrue%2C%22responsive_web_grok_annotations_enabled%22%3Atrue%2C%22articles_preview_enabled%22%3Atrue%2C%22responsive_web_edit_tweet_api_enabled%22%3Atrue%2C%22rweb_conversational_replies_downvote_enabled%22%3Afalse%2C%22graphql_is_translatable_rweb_tweet_is_translatable_enabled%22%3Atrue%2C%22view_counts_everywhere_api_enabled%22%3Atrue%2C%22longform_notetweets_consumption_enabled%22%3Atrue%2C%22responsive_web_twitter_article_tweet_consumption_enabled%22%3Atrue%2C%22content_disclosure_indicator_enabled%22%3Atrue%2C%22content_disclosure_ai_generated_indicator_enabled%22%3Atrue%2C%22responsive_web_grok_show_grok_translated_post%22%3Atrue%2C%22responsive_web_grok_analysis_button_from_backend%22%3Atrue%2C%22post_ctas_fetch_enabled%22%3Atrue%2C%22freedom_of_speech_not_reach_fetch_enabled%22%3Atrue%2C%22standardized_nudges_misinfo%22%3Atrue%2C%22tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled%22%3Atrue%2C%22longform_notetweets_rich_text_read_enabled%22%3Atrue%2C%22longform_notetweets_inline_media_enabled%22%3Afalse%2C%22responsive_web_nested_quote_preview_enabled%22%3Atrue%2C%22responsive_web_grok_image_annotation_enabled%22%3Atrue%2C%22responsive_web_grok_imagine_annotation_enabled%22%3Atrue%2C%22responsive_web_made_on_x_label_enabled%22%3Afalse%2C%22responsive_web_grok_community_note_auto_translation_is_enabled%22%3Atrue%2C%22responsive_web_enhance_cards_enabled%22%3Afalse%7D";

   /// The cursor of a later page of that session's Latest tab.
   const CHROME_SEARCH_CURSOR: &str = "DAADDAABCgABHZz_5KXbwS4KAAIdnPr56xsh0AAIAAIAAAACCAADAAAAAAgABAAAAAAKAAUdnQAGtkAnEAoABh2dAAa2P9jwCwAHAAAA8EVtUEM2d0FBQWZRL2dHSk4wdkdwL0FBQUFCUWRuUDc1RHh1dzhoMmMrdm5yR3lIUUhaeit2aythME5RZG5Qd3MyRlpoU0IyYyt5QXRHb0VYSFp6K08zRVdzSU1kblArYWRwZEFYaDJjLzAzUzIyQlFIWno5T010V1VRMGRuUCtKVXhxQWRoMmMrMTZ0MjVGRUhaejdZeE9hc0hzZG5QeTRRSnZSQkIyYy9SMUwyc0MvSFp6L1AvamFnWk1kblArYVBGb3dOQjJjLzBaU0czQXlIWno5TEhwWG9NVWRuUDFyelpvaFN4MmMvK1NsMjhFdQAA";

   /// The compiled query id and features are that session's, so with them a
   /// search goes out as Chrome's did, to the byte. All 44 searches of the
   /// two recordings of that build were rebuilt this way when it was
   /// written; these are two of them. Whoever refreshes
   /// [`endpoints::GRAPH_SEARCH_TIMELINE`] or [`endpoints::SEARCH_FEATURES`]
   /// takes both, and the URL here, from one recording: an id is paired
   /// with its build's features.
   #[test]
   fn the_compiled_search_request_is_the_one_chrome_sent() {
      let features = endpoints::encoded_features(endpoints::SEARCH_FEATURES);
      let first_vars = endpoints::search_vars("lolol", None, "Top");
      let first = graphql_get_url(
         endpoints::GRAPHQL_URL,
         endpoints::GRAPH_SEARCH_TIMELINE,
         &first_vars,
         Some(&features),
         None,
      );
      assert_eq!(first, CHROME_SEARCH_URL);
      assert_eq!(
         endpoints::search_referer(endpoints::GRAPH_SEARCH_TIMELINE, &first_vars).as_deref(),
         Some("https://x.com/search?q=lolol&src=typed_query")
      );

      // A later page of the Latest tab: the cursor after the count, no
      // translated bios, and the same features.
      let page_vars = endpoints::search_vars("lolol", Some(CHROME_SEARCH_CURSOR), "Latest");
      let page = graphql_get_url(
         endpoints::GRAPHQL_URL,
         endpoints::GRAPH_SEARCH_TIMELINE,
         &page_vars,
         Some(&features),
         None,
      );
      let (_, chrome_features) = CHROME_SEARCH_URL.split_once("&features=").unwrap();
      assert_eq!(
         page,
         format!(
            "https://x.com/i/api/graphql/sWZ1gDRWJeyq091NSuyu8A/SearchTimeline?variables=%7B%22rawQuery%22%3A%22lolol%22%2C%22count%22%3A20%2C%22cursor%22%3A%22{CHROME_SEARCH_CURSOR}%22%2C%22querySource%22%3A%22typed_query%22%2C%22product%22%3A%22Latest%22%2C%22withGrokTranslatedBio%22%3Afalse%2C%22withQuickPromoteEligibilityTweetFields%22%3Afalse%7D&features={chrome_features}"
         )
      );
      assert_eq!(
         endpoints::search_referer(endpoints::GRAPH_SEARCH_TIMELINE, &page_vars).as_deref(),
         Some("https://x.com/search?q=lolol&src=typed_query&f=live")
      );
   }

   #[test]
   fn graphql_get_url_is_form_encoded_but_for_what_the_web_client_leaves_alone() {
      // What `encodeURIComponent` leaves as it is, a browser's URL sends as
      // it is, but for the apostrophe.
      let brackets = graphql_get_url(
         endpoints::GRAPHQL_URL,
         endpoints::GRAPH_SEARCH_TIMELINE,
         r#"{"rawQuery":"(from:nasa) it's a launch! ~now *-_. 100% a+b"}"#,
         Some("%7B%7D"),
         None,
      );
      assert_eq!(
         brackets
            .split_once("?variables=")
            .unwrap()
            .1
            .strip_suffix("&features=%7B%7D")
            .unwrap(),
         "%7B%22rawQuery%22%3A%22(from%3Anasa)%20it%27s%20a%20launch!%20~now%20*-_.%20100%25%20a%\
          2Bb%22%7D"
      );

      let variables = r#"{"rawQuery":"cats & dogs #かんぱに c++","count":20}"#;
      let features = endpoints::GQL_FEATURES;
      let encoded_features = endpoints::encoded_features(features);
      for toggles in [
         None,
         Some(endpoints::TWEET_DETAIL_FIELD_TOGGLES),
         Some(r#"{"custom":true}"#),
      ] {
         let built = graphql_get_url(
            endpoints::GRAPHQL_URL,
            endpoints::GRAPH_TWEET_DETAIL,
            variables,
            Some(&encoded_features),
            toggles,
         );
         let mut qs = form_urlencoded::Serializer::new(String::new());
         qs.append_pair("variables", variables);
         qs.append_pair("features", features);
         if let Some(raw_toggles) = toggles {
            qs.append_pair("fieldToggles", raw_toggles);
         }
         // What a form serializes, with the space as the web client writes
         // it. Every `+` in a form's output is a space: a plus sign in the
         // text comes out as `%2B`.
         let expected = format!(
            "{}/{}?{}",
            endpoints::GRAPHQL_URL,
            endpoints::GRAPH_TWEET_DETAIL,
            qs.finish().replace('+', "%20")
         );
         assert_eq!(built, expected);
         assert!(built.contains("cats%20%26%20dogs"), "{built}");
         assert!(built.contains("c%2B%2B"), "{built}");
      }
   }

   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn postgres_runtime_import_and_restart() {
      let url = std::env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      let socket = url
         .strip_prefix("host=")
         .and_then(|url| url.strip_suffix(" user=postgres dbname=postgres"))
         .unwrap();
      let suffix = socket.strip_prefix("/tmp/teapot-runtime-test-").unwrap();
      assert!(!suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric()));
      let store = AccountStore::connect().await.unwrap();
      assert!(matches!(SessionPool::from_store(store.clone(), 1).await,
         Err(Error::Internal(message)) if message.contains("migration is not complete")));
      let file = format!("{socket}/fixture.jsonl");
      tokio::fs::write(
         &file,
         r#"{"id":1,"username":"view","kind":"cookie","auth_token":"fixture","ct0":"old"}"#,
      )
      .await
      .unwrap();
      store.migrate_legacy(&file, "").await.unwrap();
      let pool = SessionPool::from_store(store.clone(), 1).await.unwrap();
      let jar = Jar::from_store(&store).await.unwrap();
      jar.spawn_flusher(store.clone());
      let lease = pool.acquire("TweetDetail", None).await.unwrap();
      let export = concat!(
         "# Netscape HTTP Cookie File\n",
         ".x.com\tTRUE\t/\tTRUE\t0\tauth_token\timported-token\n",
         ".x.com\tTRUE\t/\tTRUE\t0\tct0\timported-ct0\n",
         ".x.com\tTRUE\t/\tTRUE\t0\tguest_id\timported-guest\n",
      );
      assert_eq!(
         store
            .import_text(export, crate::types::AccountPool::Search)
            .await
            .unwrap()
            .imported,
         1
      );
      assert_eq!(
         store
            .import_text(export, crate::types::AccountPool::View)
            .await
            .unwrap()
            .duplicates,
         1
      );
      let residential = crate::residential_proxies::ResidentialProxies::for_tests();
      assert_eq!(
         ApiClient::reconcile_accounts(&store, &pool, &jar, &residential, None, None)
            .await
            .unwrap(),
         1
      );
      assert_eq!(
         ApiClient::reconcile_accounts(&store, &pool, &jar, &residential, None, None)
            .await
            .unwrap(),
         0
      );
      assert!(
         pool
            .acquire_free("TweetDetail", None)
            .await
            .unwrap()
            .is_none()
      );
      let search = pool.acquire("SearchTimeline", None).await.unwrap();
      let id = search.id;
      let mut headers = axum::http::HeaderMap::new();
      headers.insert(header::COOKIE, "ct0=imported-ct0".parse().unwrap());
      jar.merge_into(id, "https://x.com/i/api/graphql/abc/SearchTimeline", &mut headers)
         .await;
      assert_eq!(
         headers[header::COOKIE],
         "guest_id=imported-guest; ct0=imported-ct0"
      );

      pool.hold_ct0(id, "fresh".to_owned());
      pool
         .demote_to_view(
            id,
            Some(crate::stats::Restriction::SearchBanned),
            "search refused",
         )
         .await;
      let mut answer = axum::http::HeaderMap::new();
      answer.append(
         header::SET_COOKIE,
         "guest_id=deleted; Max-Age=0".parse().unwrap(),
      );
      jar.absorb(id, &answer).await;
      drop((search, lease));
      timeout(Duration::from_secs(25), async {
         loop {
            let sessions = store.load().await.unwrap();
            let saved = sessions.iter().find(|session| session.id == id).unwrap();
            if saved.ct0 == "fresh"
               && saved.pool.is_empty()
               && !store.load_cookies().await.unwrap().contains_key(&id)
            {
               break;
            }
            sleep(Duration::from_millis(100)).await;
         }
      })
      .await
      .unwrap();
      let restart = SessionPool::from_store(store, 1).await.unwrap();
      assert_eq!(restart.ct0(id).as_deref(), Some("fresh"));
      assert_eq!(restart.available_for("SearchTimeline").await, 0);
      assert_eq!(restart.available_for("TweetDetail").await, 2);
   }

   /// What X says to a call made as its Android app is held against that call
   /// alone. The same words to the web client are the end of the account.
   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn what_x_says_to_the_android_app_ends_no_account() {
      use tokio::{
         io::{
            AsyncReadExt as _,
            AsyncWriteExt as _,
         },
         net::TcpListener,
      };

      use crate::api::methods::SendAs;

      /// One answer of X's, as the HTTP client hands it on.
      async fn answer(head: &str, body: &str) -> super::super::http::Response {
         let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
         let uri = format!("http://{}/", listener.local_addr().unwrap());
         let sent = format!(
            "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
         );
         tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 4096];
            let _ = socket.read(&mut buf).await.unwrap();
            socket.write_all(sent.as_bytes()).await.unwrap();
         });
         HttpClient::new("", "", Purpose::Api)
            .get_once_on_with_deadline(&uri, &header::HeaderMap::new(), None, None)
            .await
            .unwrap()
      }

      let store = AccountStore::connect().await.unwrap();
      let fixture =
         r#"{"id":1,"username":"view","kind":"cookie","auth_token":"fixture","ct0":"old"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let account = |id: i64, pool: &str| {
         crate::types::Session {
            id,
            username: format!("account_{id}"),
            kind: SessionKind::Cookie,
            auth_token: format!("auth{id}"),
            ct0: format!("csrf{id}"),
            pool: pool.to_owned(),
            ..crate::types::Session::default()
         }
      };
      let accounts = (1..=40).map(|id| account(id, if id > 30 { "search" } else { "" }));
      assert_eq!(pool.append_sessions(accounts.collect()).await, 40);
      let api = ApiClient::new(
         &Config::for_tests(),
         pool.clone(),
         None,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();

      let web = endpoints::GRAPH_TWEET_DETAIL;
      let app = android::key_for(SendAs::Android, web).unwrap();
      let hear = async |id: i64, endpoint: &str, head: &str, body: &str| {
         let lease = pool.probe_lease(id).await.unwrap();
         let response = answer(head, body).await;
         let heard = api
            .account_response_inner(&lease, endpoint, Some(("id/Name", "{}")), false, response)
            .await
            .map(|_| ())
            .unwrap_err();
         (heard, pool.account_state(id).await.unwrap())
      };
      let error = |code: i64| format!(r#"{{"errors":[{{"code":{code},"message":"no"}}]}}"#);
      let mut ids = 1..=30;
      for (head, body) in [
         ("401 Unauthorized", error(32)),
         ("401 Unauthorized", String::new()),
         ("403 Forbidden", error(64)),
         ("403 Forbidden", error(326)),
         ("403 Forbidden", error(353)),
         ("403 Forbidden", error(37)),
      ] {
         let id = ids.next().unwrap();
         let (heard, state) = hear(id, app, head, &body).await;
         assert!(
            matches!(heard, Error::AccountRefused),
            "{head} {body}: {heard:?}"
         );
         assert!(
            !state.credentials_rejected
               && !state.suspended
               && !state.retired
               && !state.ct0_dead
               && state.refused_operations.is_empty()
               && state.available,
            "{head} {body}: {state:?}"
         );
         // It sits out the one query, as the app, and answers the web client.
         let lease = pool.acquire_id(id, app).await;
         assert!(lease.is_err(), "{head} {body}");
         assert!(pool.acquire_id(id, web).await.is_ok(), "{head} {body}");
         let other = android::key_for(SendAs::Android, endpoints::GRAPH_USER_ORIGINALS).unwrap();
         assert!(pool.acquire_id(id, other).await.is_ok(), "{head} {body}");
      }
      // The same words to the web client.
      let (heard, state) = hear(20, web, "401 Unauthorized", &error(32)).await;
      assert!(matches!(heard, Error::SessionRejected(_)), "{heard:?}");
      assert!(state.credentials_rejected);
      let (_, state) = hear(21, web, "403 Forbidden", &error(353)).await;
      assert!(state.ct0_dead);

      // X's replacement for a token is taken, whichever client is sent it.
      let head = "403 Forbidden\r\nSet-Cookie: ct0=replacement; Path=/";
      let (heard, state) = hear(22, app, head, &error(353)).await;
      assert!(matches!(heard, Error::TransientUpstream), "{heard:?}");
      assert!(!state.ct0_dead);
      assert_eq!(pool.ct0(22).as_deref(), Some("replacement"));

      // A page of the edge's own names no account.
      let (heard, state) = hear(23, app, "403 Forbidden", "<html>denied</html>").await;
      assert!(!matches!(heard, Error::AccountRefused), "{heard:?}");
      assert!(state.available && !state.suspended);

      // A phone-signup OAuth account has no web fallback: 401 and 403 code 326
      // reject it outright (out of search-pass), and 403 code 64 moves it to
      // the public suspended view pool instead of resting the app call.
      let phone = |id: i64| crate::types::Session {
         id,
         username: format!("phone_{id}"),
         kind: SessionKind::OAuth,
         oauth_token: "1234567890123456789-tok".to_owned(),
         oauth_secret: "secret".to_owned(),
         pool: "search-pass".to_owned(),
         signup: Some(Box::new(crate::types::Signup::default())),
         ..crate::types::Session::default()
      };
      assert_eq!(pool.append_sessions(vec![phone(41), phone(42), phone(43)]).await, 3);
      let (heard, state) = hear(41, android::SETTINGS_KEY, "403 Forbidden", &error(326)).await;
      assert!(matches!(heard, Error::SessionRejected(_)), "{heard:?}");
      assert!(state.credentials_rejected && state.pool == "rejected");
      let (heard, state) = hear(42, android::SEARCH_KEY, "401 Unauthorized", &error(89)).await;
      assert!(matches!(heard, Error::SessionRejected(_)), "{heard:?}");
      assert!(state.credentials_rejected && state.pool == "rejected");
      let (heard, state) = hear(43, android::SEARCH_KEY, "403 Forbidden", &error(64)).await;
      assert!(matches!(heard, Error::AccountRefused), "{heard:?}");
      assert!(state.suspended && state.pool == "view" && state.filters_failed);

      // An empty 404 says that the app's search is gone, and not the account's
      // use for searches: that is said of the web client's.
      let search = endpoints::GRAPH_SEARCH_TIMELINE;
      for (id, key, cools) in [(31, android::SEARCH_KEY, false), (32, search, true)] {
         pool.mark_verified(id, search).await;
         assert!(pool.acquire_id(id, search).await.is_ok(), "{key}");
         let (heard, _) = hear(id, key, "404 Not Found", "").await;
         assert!(matches!(heard, Error::SearchRefused), "{key}: {heard:?}");
         assert_eq!(pool.acquire_id(id, search).await.is_err(), cools, "{key}");
      }
   }

   /// The guest token an account signed up under is carried for two hours, and
   /// then the one its phone was given in its place.
   #[test]
   fn a_signup_s_guest_token_is_renewed_when_it_runs_out() {
      let hour = 3_600_000;
      let issued = |at_ms: i64| ((at_ms - 1_288_834_974_657) << 22).to_string();
      let now = 1_798_200_000_000;
      let (own, renewed) = (issued(now), issued(now + 3 * hour));
      let carry = |token: &str| Guest::Carry(token.into());

      assert_eq!(Guest::next(&own, None, now + hour), carry(&own));
      assert_eq!(Guest::next(&own, None, now + 3 * hour), Guest::Ask);

      let held = HeldGuest {
         token:       Some(renewed.as_str().into()),
         retry_at_ms: 0,
      };
      assert_eq!(Guest::next(&own, Some(&held), now + 4 * hour), carry(&renewed));
      assert_eq!(Guest::next(&own, Some(&held), now + 6 * hour), Guest::Ask);

      // X gave none: the account goes without, and asks again in a while. One
      // X refused is not gone back to, however new it is.
      let none = |retry_at_ms: i64| {
         HeldGuest {
            token: None,
            retry_at_ms,
         }
      };
      assert_eq!(Guest::next(&own, Some(&none(now + 60_000)), now), Guest::Without);
      assert_eq!(Guest::next(&own, Some(&none(now + 60_000)), now + 60_000), Guest::Ask);
      assert_eq!(Guest::next(&own, Some(&none(0)), now), Guest::Ask);
   }

   /// An account imported with the phone it was created on presents that phone
   /// and its guest token, in the places the app has them, whatever its keybox
   /// would have presented.
   #[test]
   fn an_account_presents_the_phone_it_was_created_on() {
      use crate::api::attestation::{
         Brand,
         Device,
      };

      let agent = "TwitterAndroid/12.54.2-prod.01 (312542001-r-01) Pixel+10+Pro+XL/16 \
                   (Google;Pixel 10 Pro XL;google;mustang;0;;1;2015)";
      let signup: crate::types::Signup = serde_json::from_value(serde_json::json!({
         "device": {
            "userAgent": agent,
            "clientUuid": "11111111-2222-4333-8444-555555555555",
            "trustedDeviceId": "66666666-7777-4888-8999-aaaaaaaaaaaa",
            "deviceId": "0123456789abcdef",
            "model": "Pixel 10 Pro XL",
            "osVersionNumber": "Pixel+10+Pro+XL/16.",
            "app": {
               "version": "12.50.0-prod.07",
               "versionCode": "312500007",
               "flavor": "beta",
               "apiVersion": "5"
            }
         },
         "guest_token": "2136446000000000000",
         "keybox_brand": "oneplus"
      }))
      .unwrap();
      let account = |signup: Option<crate::types::Signup>| {
         crate::types::Session {
            id: 7,
            kind: SessionKind::OAuth,
            oauth_token: "1234567890123456789-abcDEF0123456789abcDEF01234567".to_owned(),
            oauth_secret: "z9Y8x7W6v5U4t3S2r1Q0p9O8n7M6l5K4j3I2h1G0ABCDE".to_owned(),
            signup: signup.map(Box::new),
            ..crate::types::Session::default()
         }
         .into_credentials_and_limits()
         .0
      };
      let created = account(Some(signup));
      let other = account(None);
      assert_eq!(made_with(&created), Some(Brand::OnePlus));
      assert_eq!(made_with(&other), None);
      assert!(created.search_checked() && !other.search_checked());

      let xiaomi = Device::of(Brand::Xiaomi, 7);
      for form in [android::Form::Get, android::Form::Post, android::Form::Rest] {
         for device in [None, Some(&xiaomi)] {
            let sent =
               app_headers(&created, form, true, Some("998"), device, Some("attested")).unwrap();
            for (name, value) in [
               ("user-agent", agent),
               ("x-client-uuid", "11111111-2222-4333-8444-555555555555"),
               ("trusted-device-id", "66666666-7777-4888-8999-aaaaaaaaaaaa"),
               ("x-twitter-client-deviceid", "0123456789abcdef"),
               ("x-twitter-client-version", "12.50.0-prod.07"),
               ("x-guest-token", "998"),
               ("x-attest-token", "attested"),
            ] {
               assert_eq!(sent[name], value, "{name} {form:?}");
            }
            // The same headers in the same order as any other account's.
            let plain =
               app_headers(&other, form, true, Some("999"), device, Some("attested")).unwrap();
            assert!(sent.keys().eq(plain.keys()), "{form:?}");
            assert_eq!(plain["x-guest-token"], "999");
            assert_ne!(plain["user-agent"], agent);
         }
      }
      let plain = app_headers(&other, android::Form::Get, true, None, None, None).unwrap();
      assert!(!plain.contains_key("x-guest-token"));
   }

   /// An account the app's way of signing in is known for signs its app calls
   /// with its `OAuth` token, as the app does, and carries no web cookie or csrf
   /// header. One held as cookies alone sends the app's bearer and its cookies.
   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn an_account_with_a_token_signs_the_apps_calls() {
      let store = AccountStore::connect().await.unwrap();
      let fixture = r#"{"id":1,"username":"seed","kind":"cookie","auth_token":"x","ct0":"y"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let token = "1234567890123456789-abcDEF0123456789abcDEF0123456789abcdef01";
      let account = |id: i64, oauth: bool| {
         crate::types::Session {
            id,
            username: format!("a{id}"),
            kind: SessionKind::Cookie,
            auth_token: format!("auth{id}"),
            ct0: format!("csrf{id}"),
            oauth_token: if oauth { token.to_owned() } else { String::new() },
            oauth_secret: if oauth { "secretsecretsecret".to_owned() } else { String::new() },
            ..crate::types::Session::default()
         }
      };
      assert_eq!(pool.append_sessions(vec![account(1, true), account(2, false)]).await, 2);
      let api = ApiClient::new(
         &Config::for_tests(),
         pool.clone(),
         None,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();
      let url = "https://api.x.com/graphql/x/SearchTimelineQuery?variables=%7B%7D";
      let head = async |id: i64, polling: bool| {
         let lease = pool.probe_lease(id).await.unwrap();
         api.android_headers(&lease, "GET", url, "", android::Form::Get, polling)
            .await
            .unwrap()
      };
      let signed = head(1, true).await;
      let signed_names: Vec<&str> = signed
         .keys()
         .map(axum::http::HeaderName::as_str)
         .collect();
      assert_eq!(signed_names, [
         "apollo-require-preflight",
         "accept",
         "trusted-device-id",
         "user-agent",
         "x-client-uuid",
         "x-twitter-api-version",
         "x-twitter-client",
         "x-twitter-client-deviceid",
         "x-twitter-client-flavor",
         "x-twitter-client-version",
         "x-twitter-client-adid",
         "accept-language",
         "x-twitter-client-language",
         "x-twitter-client-limit-ad-tracking",
         "x-twitter-client-device-ad-id",
         "x-twitter-active-user",
         "x-twitter-polling",
         "authorization",
         "accept-encoding",
      ]);
      assert_eq!(signed["x-twitter-polling"], "true");
      assert!(
         signed[header::AUTHORIZATION]
            .to_str()
            .unwrap()
            .starts_with(r#"OAuth realm="https://api.twitter.com/", oauth_version="1.0""#)
      );
      assert!(!signed.contains_key("x-csrf-token"));
      assert!(!signed.contains_key("x-guest-token"));

      let paged = head(1, false).await;
      assert!(!paged.contains_key("x-twitter-polling"));

      let held = head(2, true).await;
      assert!(held[header::AUTHORIZATION].to_str().unwrap().starts_with("Bearer "));
      assert!(held.contains_key("x-csrf-token"));
      assert_eq!(held["x-twitter-polling"], "true");
      assert!(!held.contains_key("x-guest-token"));
   }

   /// Every kind of call an account created on a phone makes, against the
   /// headers the phone sent with it in the recordings of 12.54.2: the same
   /// ones, in the same order, as they are on the wire.
   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn every_call_of_a_phone_s_account_is_the_app_s() {
      use tokio::{
         io::{
            AsyncReadExt as _,
            AsyncWriteExt as _,
         },
         net::TcpListener,
      };

      use crate::api::attestation::{
         Brand,
         Keybox,
         sample_keybox_xml,
      };

      const PHONE: &str = "trusted-device-id user-agent x-client-uuid x-twitter-api-version \
                           x-twitter-client x-twitter-client-deviceid x-twitter-client-flavor \
                           x-twitter-client-version x-twitter-client-adid accept-language \
                           x-twitter-client-language x-twitter-client-limit-ad-tracking \
                           x-twitter-client-device-ad-id";
      const AGENT: &str = "TwitterAndroid/12.54.2-prod.01 (312542001-r-01) 2611FPNFAG/17 \
                           (Xiaomi;2611FPNFAG;Xiaomi;madrid_eea;0;;1;2015)";
      const UUID: &str = "12121212-3434-4565-8787-909090909090";
      let recorded = |order: &str| -> Vec<String> {
         order
            .replace("<PHONE>", PHONE)
            .split_whitespace()
            .map(str::to_owned)
            .collect()
      };
      let names = |headers: &header::HeaderMap| -> Vec<String> {
         headers.keys().map(|name| name.as_str().to_owned()).collect()
      };

      let url = std::env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      assert!(url.starts_with("host=/tmp/teapot-runtime-test-"));
      let store = AccountStore::connect().await.unwrap();
      let none = std::env::temp_dir().join(format!("teapot-parity-{}.jsonl", std::process::id()));
      std::fs::write(&none, "").unwrap();
      store.migrate_legacy(none.to_str().unwrap(), "").await.unwrap();
      std::fs::remove_file(&none).unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let guest = ((now * 1_000 - 1_288_834_974_657) << 22).to_string();
      let signup: crate::types::Signup = serde_json::from_value(serde_json::json!({
         "device": {
            "userAgent": AGENT,
            "clientUuid": UUID,
            "trustedDeviceId": "abababab-cdcd-4efe-8f0f-121212121212",
            "deviceId": "fedcba9876543210",
            "model": "2611FPNFAG",
            "osVersionNumber": "2611FPNFAG/17.",
            "width": 1080, "height": 2400, "density": 3,
            "app": {
               "version": "12.54.2-prod.01", "versionCode": "312542001",
               "flavor": "beta", "apiVersion": "5"
            }
         },
         "guest_token": guest,
         "keybox_brand": "oneplus"
      }))
      .unwrap();
      let account = crate::types::Session {
         id: 7,
         username: "made".to_owned(),
         kind: SessionKind::OAuth,
         oauth_token: "1234567890123456789-abcDEF0123456789abcDEF01234567".to_owned(),
         oauth_secret: "z9Y8x7W6v5U4t3S2r1Q0p9O8n7M6l5K4j3I2h1G0ABCDE".to_owned(),
         pool: "search".to_owned(),
         signup: Some(Box::new(signup)),
         ..crate::types::Session::default()
      };
      assert_eq!(pool.append_sessions(vec![account]).await, 1);
      let api = ApiClient::new(
         &Config::for_tests(),
         pool.clone(),
         None,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();
      let xml = sample_keybox_xml();
      api.keyboxes().import(&xml, Brand::OnePlus).await.unwrap();
      let device = api.keyboxes().device_for(7, Some(Brand::OnePlus)).unwrap();
      let key = Arc::new(
         Keybox::parse(&xml)
            .unwrap()
            .forge("1234567890123456789", UUID, UUID)
            .unwrap(),
      );
      let token: Arc<str> = "held.attest.token".into();
      api.attest_state().tokens.insert(7, AttestCached {
         token: Arc::clone(&token),
         expires_at: now + 40_000,
         minted_at: now,
         device: device.clone(),
         key: Arc::clone(&key),
      });
      let lease = pool.probe_lease(7).await.unwrap();

      // What it asks X for, by a query of the app's.
      let search = api
         .android_headers(&lease, "GET", "https://api.x.com/x?a=b", "", android::Form::Get, true)
         .await
         .unwrap();
      assert_eq!(names(&search), recorded(
         "apollo-require-preflight accept <PHONE> x-attest-token x-twitter-active-user \
          x-twitter-polling x-guest-token authorization accept-encoding"
      ));
      let post = api
         .android_headers(&lease, "POST", "https://api.x.com/x", "", android::Form::Post, true)
         .await
         .unwrap();
      let post = api.attest_body(&lease, post, b"{}");
      assert_eq!(names(&post), recorded(
         "accept <PHONE> x-attest-token x-twitter-active-user x-twitter-polling \
          x-attest-signature x-guest-token authorization content-encoding accept-encoding \
          content-type"
      ));

      // What it asks to be attested: with the token it holds, and with none.
      let via = api.app_exit(7);
      let mut caller = AttestCaller {
         credentials: &lease,
         device:      &device,
         guest:       &guest,
         via:         &via,
         held:        Some((Arc::clone(&token), Arc::clone(&key))),
      };
      let (renewing, body) = api.attest_request(&caller, "https://api.x.com/x", "{}").unwrap();
      assert_eq!(&body[..], br#"{"variables":"{}"}"#);
      assert_eq!(names(&renewing), recorded(
         "accept <PHONE> x-attest-token x-twitter-active-user x-attest-signature x-guest-token \
          authorization accept-encoding content-type"
      ));
      caller.held = None;
      let (first, _) = api.attest_request(&caller, "https://api.x.com/x", "{}").unwrap();
      assert_eq!(names(&first), recorded(
         "accept <PHONE> x-twitter-active-user x-guest-token authorization accept-encoding \
          content-type"
      ));
      let (enrol, _) = api
         .attest_request(&caller, "https://api.x.com/x", &key.variables)
         .unwrap();
      assert_eq!(names(&enrol), recorded(
         "accept <PHONE> x-twitter-active-user x-guest-token authorization content-encoding \
          accept-encoding content-type"
      ));

      // What it does on its own, as a server sees it.
      for (call, order) in [
         (
            "badge",
            "x-twitter-polling accept user-agent <PHONE> x-attest-token x-twitter-active-user \
             x-guest-token authorization accept-encoding",
         ),
         (
            "home",
            "accept <PHONE> x-attest-token x-twitter-active-user x-attest-signature \
             x-guest-token authorization content-encoding accept-encoding content-type",
         ),
         (
            "log",
            "accept-language cache-control x-twitter-polling <PHONE> x-attest-token \
             x-twitter-active-user x-attest-signature x-guest-token authorization \
             content-encoding accept-encoding content-type",
         ),
         (
            "settings",
            "<PHONE> x-attest-token x-twitter-active-user x-attest-signature x-guest-token \
             authorization accept-encoding content-type",
         ),
      ] {
         let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
         let url = format!("http://{}/x", listener.local_addr().unwrap());
         let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
               let len = socket.read(&mut buf).await.unwrap();
               assert_ne!(len, 0);
               request.extend_from_slice(&buf[..len]);
            }
            socket
               .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
               .await
               .unwrap();
            String::from_utf8_lossy(&request).into_owned()
         });
         match call {
            "badge" => api.poll_badge(&lease, &url).await,
            "home" => api.refresh_home(&lease, &url, "{}").await,
            "log" => drop(api.send_app_telemetry(&lease, &url, "log=x").await.unwrap()),
            _ => {
               let body = android::Body::Fields("display_sensitive_media=true");
               drop(api.send_own_as_app(&lease, &url, Some(body)).await.unwrap());
            },
         }
         let request = server.await.unwrap();
         let (head, _) = request.split_once("\r\n\r\n").unwrap();
         let sent: Vec<(String, &str)> = head
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(": "))
            .map(|(name, value)| (name.to_ascii_lowercase(), value))
            // The connection's own, and what goes with a body.
            .filter(|(name, _)| !matches!(name.as_str(), "host" | "connection" | "content-length"))
            .collect();
         let order_sent: Vec<String> = sent.iter().map(|(name, _)| name.clone()).collect();
         assert_eq!(order_sent, recorded(order), "{call}");
         let all = |name: &str| -> Vec<&str> {
            sent
               .iter()
               .filter(|(held, _)| held == name)
               .map(|(_, value)| *value)
               .collect()
         };
         assert!(all("authorization")[0].starts_with("OAuth realm="), "{call}");
         assert_eq!(all("x-guest-token"), [guest.as_str()], "{call}");
         assert_eq!(all("x-attest-token"), [&*token], "{call}");
         assert_eq!(all("x-client-uuid"), [UUID], "{call}");
         if call == "badge" {
            assert_eq!(all("user-agent"), ["ktor-client", AGENT]);
            assert_eq!(all("accept-encoding"), ["gzip"]);
         } else {
            assert_eq!(all("user-agent"), [AGENT], "{call}");
            assert_eq!(all("accept-encoding"), ["br, gzip"], "{call}");
         }
      }
   }

   /// An account imported with the key its phone enrolled goes on with it, and
   /// so it does after a restart, with no word to X and no keybox.
   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn an_imported_phone_keeps_its_key() {
      const ACCOUNT: &str = "1234567890123456789";
      const UUID: &str = "11111111-2222-4333-8444-555555555555";
      let url = std::env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      assert!(url.starts_with("host=/tmp/teapot-runtime-test-"));
      let store = AccountStore::connect().await.unwrap();
      let none = std::env::temp_dir().join(format!("teapot-key-{}.jsonl", std::process::id()));
      std::fs::write(&none, "").unwrap();
      store.migrate_legacy(none.to_str().unwrap(), "").await.unwrap();
      std::fs::remove_file(&none).unwrap();

      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let key = p256::SecretKey::random(&mut rand_core::OsRng);
      let token = crate::attest_key::token_for(&key, ACCOUNT, UUID, now + 40_000);
      let line = serde_json::json!({
         "username": "made",
         "oauth_token": format!("{ACCOUNT}-abcDEF0123456789abcDEF01234567"),
         "oauth_secret": "z9Y8x7W6v5U4t3S2r1Q0p9O8n7M6l5K4j3I2h1G0ABCDE",
         "device": {
            "userAgent": "TwitterAndroid/12.54.2-prod.01 (312542001-r-01) Pixel+10/16 (Google;Pixel 10;google;frankel;0;;1;2015)",
            "clientUuid": UUID,
            "trustedDeviceId": "66666666-7777-4888-8999-aaaaaaaaaaaa",
            "deviceId": "0123456789abcdef",
            "model": "Pixel 10",
            "osVersionNumber": "Pixel+10/16.",
            "app": {
               "version": "12.54.2-prod.01", "versionCode": "312542001",
               "flavor": "beta", "apiVersion": "5"
            }
         },
         "guest_token": ((now * 1_000 - 1_288_834_974_657) << 22).to_string(),
         "keybox_brand": "oneplus",
         "attestation": {
            "token": token,
            "private_key": crate::attest_key::write(&key).unwrap()
         }
      });
      let summary = store
         .import_text(&line.to_string(), crate::types::AccountPool::from_stored("search"))
         .await
         .unwrap();
      assert_eq!((summary.imported, summary.invalid), (1, 0));

      let start = async || {
         let pool = SessionPool::from_store(store.clone(), 1).await.unwrap();
         let api = ApiClient::new(
            &Config::for_tests(),
            pool.clone(),
            None,
            Vec::new(),
            store.clone(),
            crate::residential_proxies::ResidentialProxies::for_tests(),
         )
         .await
         .unwrap();
         let id = pool.session_ids()[0];
         (api, pool, id)
      };
      for round in 0..2 {
         let (api, pool, id) = start().await;
         let lease = pool.probe_lease(id).await.unwrap();
         let headers = api
            .android_headers(&lease, "POST", "https://api.x.com/x", "", android::Form::Post, false)
            .await
            .unwrap();
         assert_eq!(headers["x-attest-token"], *token, "start {round}");
         let headers = api.attest_body(&lease, headers, b"{}");
         let signature = headers["x-attest-signature"].to_str().unwrap();
         let (name, signature) = signature.split_once('.').unwrap();
         let name = data_encoding::BASE64.decode(name.as_bytes()).unwrap();
         assert_eq!(name, format!("{UUID}-{ACCOUNT}").as_bytes());
         let signature = data_encoding::BASE64.decode(signature.as_bytes()).unwrap();
         let digest = ring::digest::digest(&ring::digest::SHA256, b"{}");
         p256::ecdsa::signature::Verifier::verify(
            &p256::ecdsa::VerifyingKey::from(key.public_key()),
            digest.as_ref(),
            &p256::ecdsa::Signature::from_der(&signature).unwrap(),
         )
         .unwrap();
         // It is a phone's: nothing makes a browser's headers of it.
         let browser = api
            .settings_headers(&lease, "POST", "/1.1/account/settings.json", "text/plain")
            .await;
         assert!(matches!(browser, Err(Error::NotAttested)));
         let browser = api
            .graphql_headers(&lease, "GET", "https://x.com", "id/Name", "{}", "{}", None, false)
            .await;
         assert!(matches!(browser, Err(Error::NotAttested)));
      }

      // A token X refuses is given up, and the key that has the next one minted
      // is not. Refused again at once, the key goes too.
      let (api, pool, id) = start().await;
      let lease = pool.probe_lease(id).await.unwrap();
      let device = api.phone_of(&lease);
      assert!(api.attest_token(id, device.as_ref()).await.unwrap().is_some());
      let settled = async |expected: Option<i64>| {
         for _ in 0..100 {
            let held = store.attestation(id).await.unwrap();
            if held.map(|held| held.expires_at) == expected {
               return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
         }
         panic!("the store never held {expected:?}");
      };
      api.refuse_attest_token(&lease);
      settled(Some(0)).await;
      let kept = store.attestation(id).await.unwrap().unwrap();
      assert!(crate::attest_key::read(&kept.private_key).unwrap() == key);
      api.attest_state().tokens.get_mut(&id).unwrap().expires_at = now + 40_000;
      api.attest_state().tokens.get_mut(&id).unwrap().minted_at = now;
      api.refuse_attest_token(&lease);
      settled(None).await;
      assert!(!api.attest_state().tokens.contains_key(&id));

      // The same line again brings the key back, and an older token does not
      // take the place of a newer one.
      store
         .import_text(&line.to_string(), crate::types::AccountPool::from_stored("search"))
         .await
         .unwrap();
      settled(Some(now + 40_000)).await;
      let mut older = line.clone();
      older["attestation"]["token"] =
         crate::attest_key::token_for(&key, ACCOUNT, UUID, now + 10).into();
      store
         .import_text(&older.to_string(), crate::types::AccountPool::from_stored("search"))
         .await
         .unwrap();
      settled(Some(now + 40_000)).await;

      // What X says of the account or the call is no word on its key.
      for (said, refused) in [
         (serde_json::json!({ "errors": [{ "code": 64 }] }), false),
         (serde_json::json!({ "errors": [{ "code": 239 }] }), false),
         (serde_json::json!({ "errors": [{ "code": 214 }] }), true),
         (serde_json::json!({ "data": {} }), true),
      ] {
         assert_eq!(matches!(unminted(&said), Unminted::Refused), refused, "{said}");
      }
   }

   /// An account imported with its access token, asked everything the app has a
   /// query for through the whole of teapot: it signs with the token, and reads
   /// back real answers.
   ///
   /// `TEAPOT_OAUTH_LINE` is one export line
   /// (`...:oauthToken:oauthSecret:authToken:ct0`). It is run in a directory with
   /// a `proxies.txt`, and nothing leaves by this host's own address.
   #[tokio::test]
   #[ignore = "asks X as TEAPOT_OAUTH_LINE; requires a fresh isolated PostgreSQL cluster on a /tmp \
               Unix socket"]
   async fn an_imported_token_account_is_served_as_the_app() {
      use crate::api::methods::SendAs;
      let line = std::env::var("TEAPOT_OAUTH_LINE").unwrap();
      let parsed = crate::accounts::parse_import_for_tests(line.trim());
      assert!(!parsed.oauth_token.is_empty(), "no access token on the line");
      let store = AccountStore::connect().await.unwrap();
      let fixture = r#"{"id":1,"username":"seed","kind":"cookie","auth_token":"x","ct0":"y"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let with = |id: i64, home: &str| crate::types::Session {
         id,
         pool: home.to_owned(),
         ..parsed.clone()
      };
      assert_eq!(pool.append_sessions(vec![with(900_101, ""), with(900_102, "search")]).await, 2);
      pool.mark_verified(900_102, endpoints::GRAPH_SEARCH_TIMELINE).await;
      let mut config = Config::for_tests();
      config.config.socks_proxies_file = "proxies.txt".to_owned();
      config.config.session_proxies_file = "session-proxies.json".to_owned();
      let exits = ProxyPool::load(&config).await.unwrap();
      assert!(exits.is_some(), "no exits to send through");
      let api = ApiClient::new(
         &config, pool.clone(), exits, Vec::new(), store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      ).await.unwrap();
      api.methods.set_send_as(SendAs::Android);

      let user = api.get_user("nasa").await.unwrap();
      assert_eq!(user.id, "11348282");
      let post = api.get_tweet("20").await.unwrap();
      assert_eq!(post.id, 20);
      let media = api.get_user_media(&user.id, None).await.unwrap();
      assert!(!media.content.is_empty());
      let talk = api.get_conversation("20", None, "Relevance").await.unwrap();
      assert_eq!(talk.tweet.id, 20);
      let found = api.search("nasa", None, "Latest").await.unwrap();
      assert!(!found.content.is_empty());

      // Every one of those was the app's own query, signed with the token.
      for (id, query) in [
         (900_101, "UserResultByIdQuery"),
         (900_101, "TweetDetail"),
         (900_102, "SearchTimeline"),
      ] {
         let window = pool.account_state(id).await.unwrap().rate_limits;
         let app = window.keys().any(|key| key.starts_with("android:") && key.ends_with(query));
         assert!(app, "{id} spent the app's {query}: {:?}", window.keys().collect::<Vec<_>>());
      }
      println!(
         "OK as the app: @{} user/post/media/conversation/search all answered",
         parsed.username
      );
   }

   /// An account proves the phone of its keybox through the whole of teapot: X
   /// mints its `x-attest-token`, takes a call that carries it, and refuses one
   /// that carries it altered. Once signed in with the access token, and once
   /// with the cookies alone, as nearly every account here is.
   ///
   /// `TEAPOT_OAUTH_LINE` is one export line and `TEAPOT_KEYBOX` the path of a
   /// keybox. It is run in a directory with a `proxies.txt`, and nothing leaves
   /// by this host's own address.
   #[tokio::test]
   #[ignore = "asks X as TEAPOT_OAUTH_LINE; requires a fresh isolated PostgreSQL cluster on a /tmp \
               Unix socket"]
   async fn an_account_proves_the_phone_of_its_keybox() {
      use crate::api::{
         attestation::Brand,
         methods::SendAs,
      };
      let url = std::env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      assert!(url.contains("host=/tmp/"), "not an isolated cluster");
      let line = std::env::var("TEAPOT_OAUTH_LINE").unwrap();
      let parsed = crate::accounts::parse_import_for_tests(line.trim());
      assert!(
         !parsed.oauth_token.is_empty(),
         "no access token on the line"
      );
      let xml = std::fs::read_to_string(std::env::var("TEAPOT_KEYBOX").unwrap()).unwrap();
      let user_id = parsed.oauth_token.split('-').next().unwrap().to_owned();
      let fixture = r#"{"id":1,"username":"seed","kind":"cookie","auth_token":"x","ct0":"y"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      let mut config = Config::for_tests();
      config.config.socks_proxies_file = "proxies.txt".to_owned();
      config.config.session_proxies_file = "session-proxies.json".to_owned();

      for (id, by_token, asked, answer, altered) in [
         (900_201, true, "nasa", "11348282", "github"),
         (900_202, false, "jack", "12", "google"),
      ] {
         let store = AccountStore::connect().await.unwrap();
         store.migrate_legacy("fixture.jsonl", "").await.unwrap();
         let pool = SessionPool::empty_for_pacing_tests();
         let mut account = crate::types::Session {
            id,
            // As the importer names an account that came with a `twid`.
            username: format!("x-{user_id}"),
            pool: String::new(),
            ..parsed.clone()
         };
         if !by_token {
            account.oauth_token.clear();
            account.oauth_secret.clear();
         }
         assert_eq!(pool.append_sessions(vec![account]).await, 1);
         let exits = ProxyPool::load(&config).await.unwrap();
         assert!(exits.is_some(), "no exits to send through");
         let api = ApiClient::new(
            &config,
            pool.clone(),
            exits,
            Vec::new(),
            store,
            crate::residential_proxies::ResidentialProxies::for_tests(),
         )
         .await
         .unwrap();
         api.methods.set_send_as(SendAs::Android);

         let head = async || {
            let lease = pool.probe_lease(id).await.unwrap();
            api.android_headers(
               &lease,
               "GET",
               "https://api.x.com/x",
               "",
               android::Form::Get,
               false,
            )
            .await
            .unwrap()
         };
         // Without a keybox the header is left out. The keybox outlives the
         // first round in the database, so only that one starts without.
         if by_token {
            assert!(!head().await.contains_key("x-attest-token"));
            api.keyboxes().import(&xml, Brand::OnePlus).await.unwrap();
         }

         let started = Instant::now();
         let first = head().await;
         let took = started.elapsed();
         let token = first["x-attest-token"].to_str().unwrap().to_owned();
         let claims = data_encoding::BASE64URL_NOPAD
            .decode(token.split('.').nth(1).unwrap().as_bytes())
            .unwrap();
         let claims: serde_json::Value = serde_json::from_slice(&claims).unwrap();
         let device = api.keyboxes().device_for(id, None).unwrap();
         assert_eq!(claims["accountId"], user_id.as_str());
         assert_eq!(claims["deviceModel"], device.model);
         assert_eq!(
            claims["clientIdentifier"],
            first["x-client-uuid"].to_str().unwrap()
         );
         assert_eq!(first["user-agent"].to_str().unwrap(), device.user_agent());
         let names: Vec<&str> = first.keys().map(header::HeaderName::as_str).collect();
         // 12.54.1 puts the token right after the ad id, before the active-user
         // flag, with authorization appended after.
         let at = names
            .iter()
            .position(|name| *name == "x-twitter-client-device-ad-id")
            .unwrap();
         assert_eq!(names[at + 1], "x-attest-token");
         assert_eq!(names[at + 2], "x-twitter-active-user");
         assert_eq!(
            head().await["x-attest-token"].to_str().unwrap(),
            token,
            "minted twice"
         );

         assert_eq!(api.get_user(asked).await.unwrap().id, answer);

         // One X does not take is dropped, and is no word on the account.
         {
            let mut state = api.attest_state();
            let held = state.tokens.get_mut(&id).unwrap();
            held.token = format!("{}AAAA", &held.token[..held.token.len() - 4]).into();
         }
         let heard = api.get_user(altered).await;
         assert!(heard.is_err(), "X took an altered token");
         assert!(!api.attest_state().tokens.contains_key(&id));
         let state = pool.account_state(id).await.unwrap();
         assert!(!state.credentials_rejected && !state.suspended, "{state:?}");
         eprintln!(
            "by_token={by_token}: minted in {took:?} for {}, @{asked} answered, altered token: {}",
            device.model,
            heard.unwrap_err()
         );
      }
   }

   /// Feed a forged hardware-attestation chain (built from a keybox by
   /// `/tmp/forge.py`) to X's real attestation mutations, as the app, and
   /// print what X says. If X enrolls the key, exchange the signed client data
   /// for an `x-attest-token` and print it.
   ///
   /// `TEAPOT_OAUTH_LINE` is one export line, `TEAPOT_LIVE_ID` the account id.
   /// The payloads are read from `/tmp/kb/verify_payload.json` and
   /// `/tmp/kb/step2_payload.json`. Run in a dir with `proxies.txt`.
   #[tokio::test]
   #[ignore = "sends a forged attestation chain to X as TEAPOT_OAUTH_LINE; requires a fresh \
               isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn scratch_keybox_attestation() {
      use crate::api::{
         android,
         android::Form,
         methods::SendAs,
      };

      let line = std::env::var("TEAPOT_OAUTH_LINE").unwrap();
      let id: i64 = std::env::var("TEAPOT_LIVE_ID").unwrap().parse().unwrap();
      let parsed = crate::accounts::parse_import_for_tests(line.trim());
      assert!(
         !parsed.oauth_token.is_empty(),
         "no access token on the line"
      );
      let (token, secret) = (parsed.oauth_token.clone(), parsed.oauth_secret.clone());
      let store = AccountStore::connect().await.unwrap();
      let fixture = r#"{"id":1,"username":"seed","kind":"cookie","auth_token":"x","ct0":"y"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let account = crate::types::Session {
         id,
         pool: "search".to_owned(),
         ..parsed
      };
      assert_eq!(pool.append_sessions(vec![account]).await, 1);
      let mut config = Config::for_tests();
      config.config.socks_proxies_file = "proxies.txt".to_owned();
      config.config.session_proxies_file = "session-proxies.json".to_owned();
      let exits = ProxyPool::load(&config).await.unwrap();
      assert!(exits.is_some(), "no exits to send through");
      let api = ApiClient::new(
         &config,
         pool.clone(),
         exits,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();
      api.methods.set_send_as(SendAs::Android);

      let guest = {
         let lease = pool.probe_lease(id).await.unwrap();
         let via = api.egress_for_search(&lease);
         api.ask_guest_token(&lease, &via, None).await
      };

      let post = async |graph_id: &str, name: &str, body: String| -> (u16, String) {
         let url = format!("https://api.x.com/graphql/{graph_id}/{name}");
         let lease = pool.probe_lease(id).await.unwrap();
         let via = api.egress_for_search(&lease);
         let mut headers =
            android::headers(id, &token, Form::Post, false, guest.as_deref(), None, None).unwrap();
         headers.insert(
            header::AUTHORIZATION,
            android::sign("POST", &url, "", &token, &secret)
               .parse()
               .unwrap(),
         );
         headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
         );
         headers.insert(
            header::ACCEPT_ENCODING,
            header::HeaderValue::from_static("br, gzip"),
         );
         let response = api
            .app
            .post_on(&url, &headers, bytes::Bytes::from(body), Some(&via))
            .await
            .unwrap();
         let status = response.status().as_u16();
         let text = String::from_utf8_lossy(&response.bytes().await.unwrap()).into_owned();
         (status, text)
      };

      // The first hex run shaped like a UUID in a response body. X's
      // GenerateAttestationNonce answers `{"data":{"...":"<uuid>"}}`, so this
      // lifts the nonce out without pinning the field name.
      fn first_uuid(text: &str) -> Option<String> {
         let bytes = text.as_bytes();
         let hex = |at: usize, len: usize| {
            at + len <= bytes.len() && bytes[at..at + len].iter().all(u8::is_ascii_hexdigit)
         };
         let dash = |at: usize| bytes.get(at) == Some(&b'-');
         (0..bytes.len())
            .find(|&at| {
               hex(at, 8)
                  && dash(at + 8)
                  && hex(at + 9, 4)
                  && dash(at + 13)
                  && hex(at + 14, 4)
                  && dash(at + 18)
                  && hex(at + 19, 4)
                  && dash(at + 23)
                  && hex(at + 24, 12)
                  && !bytes.get(at + 36).is_some_and(u8::is_ascii_hexdigit)
            })
            .map(|at| text[at..at + 36].to_owned())
      }

      // A fresh server nonce. The app fetches one before enrolling the key (it
      // becomes the certificate's attestation challenge) and a second,
      // different one before the exchange (it becomes `client_data.nonce`).
      // Reusing a self-made UUID is what X rejected with "Stale public key".
      let nonce = async || -> String {
         let (ns, nt) = post(
            "zzQeVYqY0YBwSsAob6OW0A",
            "GenerateAttestationNonce",
            r#"{"variables":"{}"}"#.to_owned(),
         )
         .await;
         let found = first_uuid(&nt);
         eprintln!("\n== GenerateAttestationNonce -> {ns} {found:?}");
         found.unwrap_or_else(|| panic!("no nonce in GenerateAttestationNonce reply: {nt}"))
      };

      // Rebuild the forged chain / signed client data for the live nonces.
      let run_py = |script: &str, args: &[&str]| {
         let out = std::process::Command::new("python3")
            .arg(script)
            .args(args)
            .output()
            .unwrap();
         eprint!(
            "   {script}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
         );
         assert!(out.status.success(), "{script} failed");
      };

      let x_user_id = token.split('-').next().unwrap().to_owned();
      // The clientIdentifier X binds the key to is exactly the x-client-uuid
      // header this account sends, so the forge must stamp the same one.
      let client_uuid = android::install_uuid("client uuid", &token);

      // Enrol: nonce -> forge a chain that attests it -> verify the chain.
      let challenge = nonce().await;
      run_py("/tmp/forge.py", &[
         x_user_id.as_str(),
         challenge.as_str(),
         client_uuid.as_str(),
      ]);
      let verify = std::fs::read_to_string("/tmp/kb/verify_payload.json").unwrap();
      let (vs, vt) = post(
         "v6CsrFXQ7FPp4sYx_HoHoQ",
         "VerifyAndroidAttestationKeysMutation",
         verify,
      )
      .await;
      eprintln!("\n== VerifyAndroidAttestationKeysMutation -> {vs}\n{vt}");

      if !vt.contains("\"verify_android_key_attestation\":true") {
         eprintln!("\nX did not enrol the forged key; stopping before the exchange.");
         return;
      }
      eprintln!("\nX ENROLLED THE FORGED KEY. Exchanging client data for a token...");

      // Let the just-enrolled key propagate before the exchange reads it back.
      // "Stale public key" is the classic write-then-read-too-soon failure:
      // the real app's key was enrolled in an earlier session, so its read is
      // already settled; we enrol a fresh key, so we may need to wait.
      let settle: u64 = std::env::var("TEAPOT_KB_DELAY_SECS")
         .ok()
         .and_then(|value| value.parse().ok())
         .unwrap_or(0);
      if settle > 0 {
         eprintln!("waiting {settle}s for the enrolled key to settle...");
         sleep(Duration::from_secs(settle)).await;
      }

      // Exchange: a *second*, fresh nonce -> sign client_data -> get the token.
      let exchange_nonce = nonce().await;
      run_py("/tmp/step2.py", &[exchange_nonce.as_str()]);
      let step2 = std::fs::read_to_string("/tmp/kb/step2_payload.json").unwrap();
      let (es, et) = post(
         "dEq8__uuPra7tYj1S8TVZQ",
         "ExchangeClientDataForAttestationTokenMutation",
         step2,
      )
      .await;
      eprintln!("\n== ExchangeClientDataForAttestationTokenMutation -> {es}\n{et}");
   }

   /// Does X check `x-attest-signature` on a search, or only `x-attest-token`?
   ///
   /// Replays the app's exact `SearchTimelineQuery` (saved in
   /// `/tmp/kb/search_path.txt`) as the account in `TEAPOT_OAUTH_LINE`, under
   /// several attestation-header combinations, and prints each status:
   ///   - no token (control; earlier tests saw 200),
   ///   - a bad token (control; earlier tests saw 403),
   ///   - the supplied `TEAPOT_ATTEST_TOKEN` with a dummy signature,
   ///   - the supplied token with no signature.
   /// If a valid token with a *dummy* signature is accepted but a bad token is
   /// refused, then only the token is checked on search, and a genuine device
   /// can mint tokens teapot replays for ~12h without per-request signing.
   ///
   /// `TEAPOT_LIVE_ID` is the account id. Run in a dir with `proxies.txt`.
   #[tokio::test]
   #[ignore = "searches X as TEAPOT_OAUTH_LINE with a supplied x-attest-token; requires a fresh \
               isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn scratch_attest_search() {
      use crate::api::{
         android,
         android::Form,
         methods::SendAs,
      };

      let line = std::env::var("TEAPOT_OAUTH_LINE").unwrap();
      let id: i64 = std::env::var("TEAPOT_LIVE_ID").unwrap().parse().unwrap();
      let attest = std::env::var("TEAPOT_ATTEST_TOKEN").unwrap_or_default();
      let parsed = crate::accounts::parse_import_for_tests(line.trim());
      assert!(
         !parsed.oauth_token.is_empty(),
         "no access token on the line"
      );
      let (token, secret) = (parsed.oauth_token.clone(), parsed.oauth_secret.clone());
      let store = AccountStore::connect().await.unwrap();
      let fixture = r#"{"id":1,"username":"seed","kind":"cookie","auth_token":"x","ct0":"y"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let account = crate::types::Session {
         id,
         pool: "search".to_owned(),
         ..parsed
      };
      assert_eq!(pool.append_sessions(vec![account]).await, 1);
      let mut config = Config::for_tests();
      config.config.socks_proxies_file = "proxies.txt".to_owned();
      config.config.session_proxies_file = "session-proxies.json".to_owned();
      let exits = ProxyPool::load(&config).await.unwrap();
      assert!(exits.is_some(), "no exits to send through");
      let api = ApiClient::new(
         &config,
         pool.clone(),
         exits,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();
      api.methods.set_send_as(SendAs::Android);

      let guest = {
         let lease = pool.probe_lease(id).await.unwrap();
         let via = api.egress_for_search(&lease);
         api.ask_guest_token(&lease, &via, None).await
      };

      let url = format!(
         "https://api.x.com{}",
         std::fs::read_to_string("/tmp/kb/search_path.txt")
            .unwrap()
            .trim()
      );

      // A real, well-formed `x-attest-signature` captured from another request
      // (valid base64 / DER ECDSA) so a refusal can't be blamed on parsing: it
      // is simply a signature X cannot verify for *this* request.
      let dummy_sig =
         "YzgwY2UyNGYtNmJiMC00ZWQyLTk0MzEtMDlkNGE3N2ZkZjMyLTIxMzUyODMxNDg5MzgxOTQ5NDQ=.\
          MEUCIHnr20q7YWBeteENVYThv7GieJiQTWktBvTCLAj0ipDAAiEAyEvGoG/PLbaJqdmCnrENkKG/\
          UZOvujdRgoAf24NqP+I=";

      let search = async |label: &str, attest_token: Option<&str>, attest_sig: Option<&str>| {
         let lease = pool.probe_lease(id).await.unwrap();
         let via = api.egress_for_search(&lease);
         let mut headers =
            android::headers(id, &token, Form::Get, true, guest.as_deref(), None, None).unwrap();
         headers.insert(
            header::AUTHORIZATION,
            android::sign("GET", &url, "", &token, &secret)
               .parse()
               .unwrap(),
         );
         // Present the device the token was minted on, so an x-client-uuid
         // cross-check can't 403 us for the wrong reason.
         if let Ok(client_uuid) = std::env::var("TEAPOT_ATTEST_CLIENT_UUID") {
            if !client_uuid.is_empty() {
               headers.insert(
                  header::HeaderName::from_static("x-client-uuid"),
                  client_uuid.parse().unwrap(),
               );
            }
         }
         if let Some(value) = attest_token {
            headers.insert(
               header::HeaderName::from_static("x-attest-token"),
               value.parse().unwrap(),
            );
         }
         if let Some(value) = attest_sig {
            headers.insert(
               header::HeaderName::from_static("x-attest-signature"),
               value.parse().unwrap(),
            );
         }
         android::finish_headers(&mut headers, Form::Get);
         let response = api.app.get_on(&url, &headers, Some(&via)).await.unwrap();
         let status = response.status().as_u16();
         let text = String::from_utf8_lossy(&response.bytes().await.unwrap()).into_owned();
         let brief: String = text.chars().take(200).collect();
         eprintln!("\n== {label} -> {status}\n{brief}");
      };

      // Controls (no valid token needed): a valid search shape answers 200
      // without a token, and a bad token is refused.
      search("no x-attest-token (control, expect 200)", None, None).await;
      search(
         "bad x-attest-token (control, expect 403)",
         Some("no_token"),
         Some(dummy_sig),
      )
      .await;

      if attest.is_empty() {
         eprintln!("\nTEAPOT_ATTEST_TOKEN unset; ran controls only.");
         return;
      }
      // The question: a *valid* token paired with a signature X cannot verify.
      search(
         "valid token + dummy signature",
         Some(attest.as_str()),
         Some(dummy_sig),
      )
      .await;
      search("valid token + no signature", Some(attest.as_str()), None).await;
   }

   /// Can a bought Play Integrity token (safetytoken.pro, `application=tw`)
   /// stand in for a real device at X's Play-Integrity attestation path?
   ///
   /// Gets a fresh `GenerateAttestationNonce`, buys an integrity token bound to
   /// it (`/tmp/fetch_pi.sh`, needs `TEAPOT_PI_KEY`), and submits it through
   /// `GenerateAttestationTokenV2` as `TEAPOT_OAUTH_LINE`, printing what X
   /// says. If X mints an `x-attest-token`, teapot can buy the header per
   /// account.
   ///
   /// `TEAPOT_LIVE_ID` is the account id. Run in a dir with `proxies.txt`.
   #[tokio::test]
   #[ignore = "buys a Play Integrity token and submits it to X as TEAPOT_OAUTH_LINE; requires a \
               fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn scratch_play_integrity() {
      use serde_json::json;

      use crate::api::{
         android,
         android::Form,
         methods::SendAs,
      };

      fn first_uuid(text: &str) -> Option<String> {
         let bytes = text.as_bytes();
         let hex = |at: usize, len: usize| {
            at + len <= bytes.len() && bytes[at..at + len].iter().all(u8::is_ascii_hexdigit)
         };
         let dash = |at: usize| bytes.get(at) == Some(&b'-');
         (0..bytes.len())
            .find(|&at| {
               hex(at, 8)
                  && dash(at + 8)
                  && hex(at + 9, 4)
                  && dash(at + 13)
                  && hex(at + 14, 4)
                  && dash(at + 18)
                  && hex(at + 19, 4)
                  && dash(at + 23)
                  && hex(at + 24, 12)
                  && !bytes.get(at + 36).is_some_and(u8::is_ascii_hexdigit)
            })
            .map(|at| text[at..at + 36].to_owned())
      }

      let line = std::env::var("TEAPOT_OAUTH_LINE").unwrap();
      let id: i64 = std::env::var("TEAPOT_LIVE_ID").unwrap().parse().unwrap();
      let parsed = crate::accounts::parse_import_for_tests(line.trim());
      assert!(
         !parsed.oauth_token.is_empty(),
         "no access token on the line"
      );
      let (token, secret) = (parsed.oauth_token.clone(), parsed.oauth_secret.clone());
      let store = AccountStore::connect().await.unwrap();
      let fixture = r#"{"id":1,"username":"seed","kind":"cookie","auth_token":"x","ct0":"y"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let account = crate::types::Session {
         id,
         pool: "search".to_owned(),
         ..parsed
      };
      assert_eq!(pool.append_sessions(vec![account]).await, 1);
      let mut config = Config::for_tests();
      config.config.socks_proxies_file = "proxies.txt".to_owned();
      config.config.session_proxies_file = "session-proxies.json".to_owned();
      let exits = ProxyPool::load(&config).await.unwrap();
      assert!(exits.is_some(), "no exits to send through");
      let api = ApiClient::new(
         &config,
         pool.clone(),
         exits,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();
      api.methods.set_send_as(SendAs::Android);

      let guest = {
         let lease = pool.probe_lease(id).await.unwrap();
         let via = api.egress_for_search(&lease);
         api.ask_guest_token(&lease, &via, None).await
      };

      let post = async |graph_id: &str, name: &str, body: String| -> (u16, String) {
         let url = format!("https://api.x.com/graphql/{graph_id}/{name}");
         let lease = pool.probe_lease(id).await.unwrap();
         let via = api.egress_for_search(&lease);
         let mut headers =
            android::headers(id, &token, Form::Post, false, guest.as_deref(), None, None).unwrap();
         headers.insert(
            header::AUTHORIZATION,
            android::sign("POST", &url, "", &token, &secret)
               .parse()
               .unwrap(),
         );
         headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
         );
         headers.insert(
            header::ACCEPT_ENCODING,
            header::HeaderValue::from_static("br, gzip"),
         );
         let response = api
            .app
            .post_on(&url, &headers, bytes::Bytes::from(body), Some(&via))
            .await
            .unwrap();
         let status = response.status().as_u16();
         let text = String::from_utf8_lossy(&response.bytes().await.unwrap()).into_owned();
         (status, text)
      };

      let nonce = async || -> String {
         let (ns, nt) = post(
            "zzQeVYqY0YBwSsAob6OW0A",
            "GenerateAttestationNonce",
            r#"{"variables":"{}"}"#.to_owned(),
         )
         .await;
         let found = first_uuid(&nt);
         eprintln!("\n== GenerateAttestationNonce -> {ns} {found:?}");
         found.unwrap_or_else(|| panic!("no nonce in reply: {nt}"))
      };

      let x_user_id = token.split('-').next().unwrap().to_owned();
      let client_uuid = android::install_uuid("client uuid", &token);
      let ua = android::user_agent(id);
      let model = ua
         .split(") ")
         .nth(1)
         .and_then(|rest| rest.split('/').next())
         .unwrap_or("Pixel 8")
         .replace('+', " ");

      // X's Play-Integrity path: the server UUID goes inside the attestation
      // object, and the Play Integrity token is bound to Base64(SHA256(that
      // object)). The bytes here must be identical to what the fetcher hashes
      // and to what X receives, so this is the app's exact serialisation:
      // compact, with no space after ':' or ',' (the same client_data form the
      // production keybox path signs in `attestation::object`, confirmed
      // against decrypted ExchangeClientData captures).
      let challenge = nonce().await;
      let attestation_object = format!(
         "{{\"userId\":\"{x_user_id}\",\"nonce\":\"{challenge}\",\
          \"versionNumber\":\"312541001\",\"osVersionNumber\":\"{model}/17.\",\
          \"osPlatform\":\"TwitterAndroid\",\"deviceModel\":\"{model}\",\
          \"clientIdentifier\":\"{client_uuid}\"}}"
      );

      let out = std::process::Command::new("bash")
         .arg("/tmp/fetch_pi.sh")
         .arg(&attestation_object)
         .output()
         .unwrap();
      eprint!("{}", String::from_utf8_lossy(&out.stderr));
      let pi = String::from_utf8_lossy(&out.stdout).trim().to_owned();
      eprintln!("Play Integrity token length: {}", pi.len());
      assert!(!pi.is_empty(), "safetytoken.pro returned no token");

      let variables = json!({
         "account_id": x_user_id,
         "attestation_object": attestation_object,
         "signed_attestation_object": pi,
         "device_id": client_uuid,
         "user_agent": ua,
      })
      .to_string();
      let body = json!({ "variables": variables }).to_string();
      let (status, text) = post("kIZuMiSO-bVnDaehC_cN7w", "GenerateAttestationTokenV2", body).await;
      eprintln!("\n== GenerateAttestationTokenV2 -> {status}\n{text}");
   }

   /// Everything teapot asks that X's Android app has a query for, asked as
   /// the web client and then as the app, on a real account. What was read
   /// from the two is compared, and what differs is printed.
   ///
   /// `TEAPOT_ANDROID_ACCOUNT` is `ct0:auth_token`. Exits are read from the
   /// directory it is run in, which holds a `proxies.txt`; nothing is sent
   /// from this host's own address. It makes some sixty calls, two seconds
   /// apart.
   #[tokio::test]
   #[ignore = "asks X as TEAPOT_ANDROID_ACCOUNT; requires a fresh isolated PostgreSQL cluster on a \
               /tmp Unix socket"]
   async fn a_real_account_is_told_the_same_as_the_android_app() {
      use serde_json::{
         Value,
         json,
      };

      use crate::api::methods::SendAs;

      /// Where two answers differ, by path, but for what the app is not told.
      fn differ(at: &str, web: &Value, app: &Value, out: &mut Vec<String>) {
         match (web, app) {
            (Value::Object(web), Value::Object(app)) => {
               for (name, web) in web {
                  differ(&format!("{at}.{name}"), web, &app[name], out);
               }
            },
            (Value::Array(web), Value::Array(app)) if web.len() == app.len() => {
               for (place, (web, app)) in web.iter().zip(app).enumerate() {
                  differ(&format!("{at}[{place}]"), web, app, out);
               }
            },
            _ if web != app => {
               let show = |value: &Value| value.to_string().chars().take(160).collect::<String>();
               out.push(format!("{at}: web {} app {}", show(web), show(app)));
            },
            _ => {},
         }
      }

      async fn compare(api: &ApiClient, name: &str, ask: impl AsyncFn() -> Result<Value>) -> Value {
         let mut read = Vec::new();
         for send_as in [SendAs::Web, SendAs::Android] {
            api.methods.set_send_as(send_as);
            sleep(Duration::from_secs(2)).await;
            match ask().await {
               Ok(answer) => read.push(answer),
               Err(err) => {
                  eprintln!("== {name} as {}: {err:?}", send_as.as_str());
                  read.push(Value::Null);
               },
            }
         }
         let app = read.pop().unwrap();
         let web = read.pop().unwrap();
         // Lists are matched by what is in them: the two are asked seconds
         // apart, and X orders replies as it likes.
         let ids = |read: &Value| -> std::collections::BTreeMap<String, Value> {
            read["items"]
               .as_array()
               .into_iter()
               .flatten()
               .map(|item| (item["id"].to_string(), item.clone()))
               .collect()
         };
         let (held, seen) = (ids(&web), ids(&app));
         let shared = held.keys().filter(|id| seen.contains_key(*id)).count();
         let mut out = Vec::new();
         for (id, item) in &held {
            if let Some(other) = seen.get(id) {
               differ("", item, other, &mut out);
            }
         }
         let (mut web_rest, mut app_rest) = (web.clone(), app.clone());
         for rest in [&mut web_rest, &mut app_rest] {
            if let Some(rest) = rest.as_object_mut() {
               rest.remove("items");
            }
         }
         differ("", &web_rest, &app_rest, &mut out);
         eprintln!(
            "== {name}: web {} app {} shared {shared}",
            held.len(),
            seen.len()
         );
         let mut told = std::collections::BTreeMap::<String, (usize, String)>::new();
         for line in out {
            let path = line.split(": ").next().unwrap_or_default();
            let path: String = path.chars().filter(|sign| !sign.is_ascii_digit()).collect();
            told.entry(path).or_insert((0, line)).0 += 1;
         }
         for (count, line) in told.values() {
            eprintln!("   {count}x {line}");
         }
         app
      }

      let line = std::env::var("TEAPOT_ANDROID_ACCOUNT").unwrap();
      let (ct0, auth_token) = line.trim().split_once(':').unwrap();
      let store = AccountStore::connect().await.unwrap();
      let fixture =
         r#"{"id":1,"username":"view","kind":"cookie","auth_token":"fixture","ct0":"old"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let held = |id: i64, pool: &str| {
         crate::types::Session {
            id,
            username: format!("live_{id}"),
            kind: SessionKind::Cookie,
            auth_token: auth_token.to_owned(),
            ct0: ct0.to_owned(),
            pool: pool.to_owned(),
            ..crate::types::Session::default()
         }
      };
      let accounts = vec![held(900_001, ""), held(900_002, "search")];
      assert_eq!(pool.append_sessions(accounts).await, 2);
      pool
         .mark_verified(900_002, endpoints::GRAPH_SEARCH_TIMELINE)
         .await;
      let mut config = Config::for_tests();
      config.config.socks_proxies_file = "proxies.txt".to_owned();
      config.config.session_proxies_file = "session-proxies.json".to_owned();
      let exits = ProxyPool::load(&config).await.unwrap();
      assert!(exits.is_some(), "no exits to send through");
      let api = ApiClient::new(
         &config,
         pool.clone(),
         exits,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();

      let posts = |page: &Timeline| -> Value {
         let all: Vec<_> = page.content.iter().flatten().collect();
         json!({"items": all, "more": page.bottom.is_some()})
      };
      let handle = std::env::var("TEAPOT_LIVE_HANDLE").unwrap_or_else(|_| "nasa".to_owned());
      let user = compare(&api, "get_user", async || {
         Ok(json!(api.get_user(&handle).await?))
      })
      .await;
      let id = user["id"].as_str().unwrap().to_owned();
      compare(&api, "get_user_by_id", async || {
         Ok(json!(api.get_user_by_id(&id).await?))
      })
      .await;
      compare(&api, "id of a handle", async || {
         let found = api
            .graphql_request::<ProfileSpotlightsData>(
               endpoints::GRAPH_PROFILE_SPOTLIGHTS,
               &endpoints::profile_spotlights_vars(&handle),
               "{}",
               None,
            )
            .await?;
         Ok(json!({"id": found.rest_id()}))
      })
      .await;
      let mut cursors = Vec::new();
      for (filter, popular) in [
         ("posts", false),
         ("posts", true),
         ("highlights", false),
         ("", false),
      ] {
         let name = format!("posts {filter:?} popular {popular}");
         compare(&api, &name, async || {
            Ok(posts(
               &api.get_filtered_posts(&id, None, filter, popular).await?,
            ))
         })
         .await;
         let first = api
            .get_filtered_posts(&id, None, filter, popular)
            .await
            .unwrap();
         cursors.push((filter, popular, first.bottom));
      }
      for (filter, popular, cursor) in cursors {
         let name = format!("posts {filter:?} popular {popular}, page 2, the app's cursor");
         compare(&api, &name, async || {
            Ok(posts(
               &api
                  .get_filtered_posts(&id, cursor.as_deref(), filter, popular)
                  .await?,
            ))
         })
         .await;
      }
      compare(&api, "replies", async || {
         Ok(posts(&api.get_user_tweets_and_replies(&id, None).await?))
      })
      .await;
      compare(&api, "reposts", async || {
         let (page, empty) = api.get_user_reposts(&id, None).await?;
         let mut read = posts(&page);
         read["empty"] = empty.into();
         Ok(read)
      })
      .await;
      compare(&api, "media", async || {
         Ok(posts(&api.get_user_media(&id, None).await?))
      })
      .await;
      compare(&api, "articles", async || {
         Ok(posts(&api.get_user_articles(&id, None).await?))
      })
      .await;
      compare(&api, "livestreams", async || {
         Ok(posts(&api.get_user_livestreams(&id, None).await?))
      })
      .await;

      let page = |read: &Conversation| -> Value {
         let chain =
            |chain: &crate::types::Chain| json!({"posts": chain.content, "more": chain.has_more});
         let replies: Vec<Value> = read
            .replies
            .content
            .iter()
            .filter_map(|chain| {
               let first = chain.content.first()?;
               Some(json!({"id": first.id, "posts": chain.content, "more": chain.has_more}))
            })
            .collect();
         json!({
            "tweet": read.tweet, "before": chain(&read.before), "after": chain(&read.after),
            "items": replies, "next": read.replies.bottom.is_some()
         })
      };
      let threads = std::env::var("TEAPOT_LIVE_POSTS").unwrap_or_else(|_| "20".to_owned());
      for post in threads.split(',') {
         for mode in ["Relevance", "Recency", "Likes"] {
            compare(&api, &format!("post {post} by {mode}"), async || {
               Ok(page(&api.get_conversation(post, None, mode).await?))
            })
            .await;
            if post != "20" {
               break;
            }
         }
         let first = api.get_conversation(post, None, "Relevance").await;
         if let Some(cursor) = first.ok().and_then(|first| first.replies.bottom) {
            compare(
               &api,
               &format!("post {post}, page 2, the app's cursor"),
               async || {
                  Ok(page(
                     &api
                        .get_conversation(post, Some(&cursor), "Relevance")
                        .await?,
                  ))
               },
            )
            .await;
         }
         compare(&api, &format!("post {post} alone"), async || {
            Ok(json!(api.get_tweet(post).await?))
         })
         .await;
      }
      compare(&api, "reposters", async || {
         let read = api.get_retweeters("20", None).await?;
         Ok(json!({"items": read.content, "more": read.bottom.is_some()}))
      })
      .await;
      if let Ok(edited) = std::env::var("TEAPOT_LIVE_EDITED") {
         compare(&api, "edit history", async || {
            let read = api.get_edit_history(&edited).await?;
            Ok(json!({"latest": read.latest, "items": read.history}))
         })
         .await;
      }
      for tab in ["Latest", "Top", "Media"] {
         compare(&api, &format!("search {tab}"), async || {
            Ok(posts(&api.search("weather", None, tab).await?))
         })
         .await;
      }
      compare(&api, "search People", async || {
         let read = api.search_users("weather", None).await?;
         Ok(json!({"items": read.content, "more": read.bottom.is_some()}))
      })
      .await;
      compare(&api, "search Lists", async || {
         let read = api.search_lists("weather", None).await?;
         Ok(json!({"items": read.content, "more": read.bottom.is_some()}))
      })
      .await;
      for id in [900_001, 900_002] {
         let mut windows: Vec<_> = pool
            .account_state(id)
            .await
            .unwrap()
            .rate_limits
            .into_iter()
            .map(|(key, window)| format!("{key} {}/{}", window.remaining, window.limit))
            .collect();
         windows.sort();
         eprintln!("{id}: {windows:#?}");
      }
   }

   #[test]
   fn a_cloudflare_block_page_is_one_log_line() {
      let page = "<html><title>Attention Required! | Cloudflare</title><h1>Sorry, you have been \
                  blocked</h1>Cloudflare Ray ID: <strong>a5267bf16cead69c</strong></html>";
      assert!(cloudflare_ip_ban(axum::http::StatusCode::FORBIDDEN, page));
      assert!(!cloudflare_ip_ban(
         axum::http::StatusCode::FORBIDDEN,
         r#"{"errors":[{"code":326}]}"#
      ));
      let note = log_upstream(page);
      assert!(note.contains("a5267bf16cead69c"));
      assert!(!note.contains("<html"));
      assert!(note.len() < 80);
   }

   #[test]
   fn only_an_unclassified_403_suppresses_the_http_diagnostic() {
      use axum::http::StatusCode;

      // The diagnostic's byte cutoff would split this character.
      let long = format!("{}é", "x".repeat(239));
      for body in [
         "",
         "<html>private detail</html>",
         r#"{"errors":[{"code":999,"message":"private detail"}]}"#,
         long.as_str(),
      ] {
         let err = unclassified_http_detail(StatusCode::FORBIDDEN, body).unwrap_err();
         assert!(matches!(err, Error::UpstreamForbidden));
         assert_eq!(err.to_string(), "Upstream denied access");
         assert_eq!(format!("{err:?}"), "UpstreamForbidden");
      }
      assert_eq!(
         unclassified_http_detail(StatusCode::BAD_GATEWAY, "gateway").unwrap(),
         "gateway"
      );
   }

   #[test]
   fn upstream_denial_settles_the_call_and_is_not_retryable_on_search() {
      assert!(settles_the_call(&Error::UpstreamForbidden));
      assert!(!is_search_account_retryable_error(&Error::UpstreamForbidden));
   }

   #[test]
   fn api_error_envelopes_still_name_protected_and_suspended_users() {
      assert!(matches!(
         ApiClient::check_api_errors(br#"{"errors":[{"code":22}]}"#),
         Err(Error::ProtectedUser(_))
      ));
      assert!(matches!(
         ApiClient::check_api_errors(br#"{"errors":[{"code":63}]}"#),
         Err(Error::UserSuspended(_))
      ));
   }

   #[test]
   fn formats_scheduled_audio_space_status() {
      let metadata = AudioSpaceMetadata {
         state: Some("NotStarted".to_owned()),
         scheduled_start: Some(1_784_203_200_000),
         ..AudioSpaceMetadata::default()
      };

      assert_eq!(
         audio_space_status(&metadata),
         "Scheduled · Jul 16, 2026 · 12:00 PM UTC"
      );
   }

   #[test]
   fn parses_recorded_audio_space_metadata() {
      let data: AudioSpaceData = serde_json::from_str(
         r#"{
            "audioSpace": {
               "metadata": {
                  "ended_at": "1784107519245",
                  "is_space_available_for_replay": true,
                  "state": "TimedOut",
                  "title": "Interlink enters a new phase",
                  "total_replay_watched": 4
               }
            }
         }"#,
      )
      .unwrap();
      let metadata = data.audio_space.unwrap().metadata.unwrap();

      assert_eq!(audio_space_status(&metadata), "Replay available · 4 plays");
   }

   #[test]
   fn a_search_x_failed_needs_both_the_missing_timeline_and_its_error() {
      let failed = br#"{"data":{"search_by_raw_query":{"search_timeline":{}}},"errors":[{"locations":[{"column":7,"line":4}],"message":"Internal server error","path":["search_by_raw_query","search_timeline","timeline"]}]}"#;
      let empty = br#"{"data":{"search_by_raw_query":{"search_timeline":{"timeline":{"instructions":[{"type":"TimelineAddEntries","entries":[{"content":{"__typename":"TimelineTimelineCursor","cursorType":"Bottom","value":"0"}}]},{"type":"TimelineTerminateTimeline","direction":"Bottom"}]}}}}}"#;
      let partial = br#"{"data":{"search_by_raw_query":{"search_timeline":{"timeline":{"instructions":[{"entries":[{"content":{"tweet_results":{"result":{"rest_id":"42"}}}}]}]}}}},"errors":[{"message":"Internal server error","path":["another_field","timeline"]}]}"#;
      let classify = |body: &[u8]| {
         let envelope: GqlResponse<SearchTimelineData> = serde_json::from_slice(body).unwrap();
         (
            search_timeline_failure(body, &envelope.errors).map(str::to_owned),
            search_answer_is_empty(body),
         )
      };
      assert_eq!(
         classify(failed),
         (Some("Internal server error".to_owned()), true)
      );
      assert_eq!(classify(empty), (None, true));
      assert_eq!(classify(partial), (None, false));
      assert_eq!(
         classify(br#"{"data":{"search_by_raw_query":{"search_timeline":{}}}}"#),
         (None, true)
      );

      let unrelated = [ApiError {
         code:    0,
         message: "Internal server error".into(),
         path:    vec![
            serde_json::json!("another_field"),
            serde_json::json!("timeline"),
         ],
      }];
      assert_eq!(search_timeline_failure(failed, &unrelated), None);
      let envelope: GqlResponse<SearchTimelineData> = serde_json::from_slice(failed).unwrap();
      assert_eq!(search_timeline_failure(empty, &envelope.errors), None);
      assert_eq!(search_timeline_failure(partial, &envelope.errors), None);
      assert_eq!(search_timeline_failure(b"", &envelope.errors), None);
   }

   #[test]
   fn a_search_page_without_posts_is_empty_and_one_with_posts_is_not() {
      assert!(search_answer_is_empty(
         br#"{"data":{"search_by_raw_query":{}}}"#
      ));
      assert!(search_answer_is_empty(br#"{"data":null}"#));
      assert!(!search_answer_is_empty(
         br#"{"data":{"search_by_raw_query":{"tweet_results":{}}}}"#
      ));
      assert!(!search_answer_is_empty(
         br#"{"data":{"search_by_raw_query":{"search_timeline":{"timeline":{"instructions":[{"entries":[{"content":{"itemContent":{"user_results":{"result":{"rest_id":"42"}}}}}]}}]}}}}}"#
      ));
      assert!(!search_answer_is_empty(
         br#"{"data":{"search_by_raw_query":{"search_timeline":{"timeline":{"instructions":[{"entries":[{"content":{"items":[{"item":{"itemContent":{"list":{"id_str":"7","name":"News"}}}}]}}]}}]}}}}}"#
      ));
      assert!(search_answer_is_empty(br#"{"data":{"list":null}}"#));
      assert!(search_answer_is_empty(br#"{"data":{"list":"x"}}"#));
      assert!(!search_answer_is_empty(
         br#"{"data":{"list":[{"tweet_results":{}}]}}"#
      ));
      assert!(search_answer_is_empty(
         br#"{"errors":[{"tweet_results":{}}],"data":null}"#
      ));
      assert!(!search_answer_is_empty(b"not json"));
      assert!(!search_answer_is_empty(b"[]"));
   }

   #[test]
   fn search_rate_limit_and_lock_errors_are_never_swallowed_as_empty_or_backend_failure() {
      let rate_limited_body = br#"{"data":{"search_by_raw_query":{"search_timeline":{}}},"errors":[{"code":88,"message":"Rate limit exceeded","path":["search_by_raw_query","search_timeline","timeline"]}]}"#;
      let env: GqlResponse<SearchTimelineData> = serde_json::from_slice(rate_limited_body).unwrap();
      assert_eq!(
         search_timeline_failure(rate_limited_body, &env.errors),
         None
      );
      let serious = request_errors(&env.errors, env.data.is_some());
      assert_eq!(serious.len(), 1);
      assert!(matches!(
         ApiClient::map_api_errors(&serious),
         Err(Error::RateLimited)
      ));

      let rate_msg_only: Vec<ApiError> = serde_json::from_str(
         r#"[{"code": 0, "message": "Rate limit exceeded for SearchTimeline", "path": ["search_by_raw_query", "search_timeline", "timeline"]}]"#,
      )
      .unwrap();
      assert_eq!(
         search_timeline_failure(rate_limited_body, &rate_msg_only),
         None
      );
      let serious_msg = request_errors(&rate_msg_only, true);
      assert_eq!(serious_msg.len(), 1);
      assert!(matches!(
         ApiClient::map_api_errors(&serious_msg),
         Err(Error::RateLimited)
      ));

      let locked: Vec<ApiError> = serde_json::from_str(
         r#"[{"code": 326, "message": "account is temporarily locked", "path": ["search_by_raw_query", "search_timeline", "timeline"]}]"#,
      )
      .unwrap();
      assert_eq!(search_timeline_failure(rate_limited_body, &locked), None);
      let serious_locked = request_errors(&locked, true);
      assert_eq!(serious_locked.len(), 1);
      assert!(matches!(
         ApiClient::map_api_errors(&serious_locked),
         Err(Error::SessionRejected(_))
      ));

      let denylisted: Vec<ApiError> = serde_json::from_str(
         r#"[{"code": 0, "message": "QueryDenylistedFailure", "path": ["search_by_raw_query", "search_timeline", "timeline"]}]"#,
      )
      .unwrap();
      assert_eq!(
         search_timeline_failure(rate_limited_body, &denylisted),
         None
      );
      let serious_deny = request_errors(&denylisted, true);
      assert_eq!(serious_deny.len(), 1);
      assert!(matches!(
         ApiClient::map_api_errors(&serious_deny),
         Err(Error::SearchDenylisted)
      ));
   }

   #[test]
   fn a_search_x_refused_as_a_bad_request_is_not_an_account_failing() {
      // X reports it on the field its backend failures use, so it reaches
      // that check first.
      let refused = br#"{"data":{"search_by_raw_query":{"search_timeline":{}}},"errors":[{"message":"InvalidArgument: MalformedCursor: Unknown request cursor: not-a-cursor-from-this-search","path":["search_by_raw_query","search_timeline","timeline"]}]}"#;
      let envelope: GqlResponse<SearchTimelineData> = serde_json::from_slice(refused).unwrap();
      let reported = search_timeline_failure(refused, &envelope.errors).unwrap();
      assert_eq!(
         search_request_refusal(reported).as_deref(),
         Some(SEARCH_CURSOR_REFUSED)
      );

      // X's wording, as it was logged.
      for (message, told) in [
         (
            "InvalidArgument: BadRequest: Raw query length 622 exceeds max allowed 512",
            "X refused that search: Raw query length 622 exceeds max allowed 512",
         ),
         (
            "InvalidArgument: BadRequest: empty raw query",
            "X refused that search: empty raw query",
         ),
         (
            "BadRequest: SearchQueryParsingException(ERROR_NONCLOSE_FORM)",
            "X refused that search: SearchQueryParsingException(ERROR_NONCLOSE_FORM)",
         ),
         (
            "InvalidArgument: BadRequest",
            "X refused that search as a bad request.",
         ),
      ] {
         assert_eq!(
            search_request_refusal(message).as_deref(),
            Some(told),
            "{message}"
         );
      }

      // The account's, or X's own. These still rest the account and go to
      // another one.
      for message in [
         "InvalidArgument: ProductDisabled: Closed gate stopped execution of the pipeline \
          (LatestTabSrpDenySuspendedUsers)",
         "Internal server error",
         "DeadlineExceeded: Unspecified",
      ] {
         assert_eq!(search_request_refusal(message), None, "{message}");
      }

      assert!(is_suspended_search_gate(
         "InvalidArgument: ProductDisabled: Closed gate stopped execution of the pipeline \
          (LatestTabSrpDenySuspendedUsers)"
      ));
      for other in [
         "InvalidArgument: ProductDisabled: Closed gate stopped execution of the pipeline \
          (LatestTabSrpOff)",
         "Internal server error",
         "InvalidArgument: BadRequest: empty raw query",
      ] {
         assert!(!is_suspended_search_gate(other), "{other}");
      }

      // X's wording can carry the caller's own text, so it is cut to length
      // and loses its control characters.
      let wordy = format!(
         "InvalidArgument: BadRequest: un\u{7}closed {}",
         "(".repeat(400)
      );
      let told = search_request_refusal(&wordy).unwrap();
      assert!(told.starts_with("X refused that search: unclosed (("));
      assert_eq!(
         told.chars().count(),
         "X refused that search: ".len() + SEARCH_REFUSAL_DETAIL_CHARS
      );
   }

   #[test]
   fn parses_live_broadcast_metadata() {
      let data: BroadcastsData = serde_json::from_str(
         r#"{
            "broadcasts": {
               "1XxyggAaLzvGM": {
                  "available_for_replay": true,
                  "image_url": "https://video.pscp.tv/latest.jpg",
                  "state": "RUNNING",
                  "status": "Stripe x PayPal",
                  "total_watched": "26",
                  "total_watching": "26",
                  "twitter_username": "tbpn",
                  "user_display_name": "TBPN"
               }
            }
         }"#,
      )
      .unwrap();
      let metadata = &data.broadcasts["1XxyggAaLzvGM"];

      assert_eq!(broadcast_status(metadata), "Live now · 26 watching");
      assert_eq!(
         hosted_by(&metadata.user_display_name, &metadata.twitter_username),
         Some("Hosted by TBPN (@tbpn)".to_owned())
      );
   }

   #[test]
   fn extracts_audio_space_id_from_canonical_url() {
      assert_eq!(
         space_id_from_url("https://x.com/i/spaces/1AxRnnrNvyDxl/peek?foo=bar"),
         Some("1AxRnnrNvyDxl")
      );
   }

   #[test]
   fn an_error_in_one_field_leaves_the_page() {
      let errors: Vec<ApiError> = serde_json::from_str(
         r#"[
            {"code": 214, "message": "BadRequest: BadRequest", "path": ["user", "result", "timeline", "timeline", "instructions", 1, "entries", 10, "content", "itemContent", "tweet_results", "result", "note_tweet", "note_tweet_results", "result", "text"]},
            {"code": 214, "message": "BadRequest: com.twitter.strato.serialization.DecodeException"}
         ]"#,
      )
      .unwrap();
      assert!(request_errors(&errors, true).is_empty());
      assert_eq!(request_errors(&errors, false).len(), 2);

      let whole: Vec<ApiError> =
         serde_json::from_str(r#"[{"code": 88, "message": "Rate limit exceeded"}]"#).unwrap();
      assert_eq!(request_errors(&whole, true).len(), 1);

      let denylisted: Vec<ApiError> = serde_json::from_str(
         r#"[{"code": 0, "message": "QueryDenylistedFailure", "path": ["search_by_raw_query"]}]"#,
      )
      .unwrap();
      assert_eq!(request_errors(&denylisted, true).len(), 1);
   }

   #[test]
   fn empty_429_with_an_account_window_is_not_an_ip_block() {
      use axum::http::{
         HeaderMap,
         HeaderValue,
      };

      let mut window = HeaderMap::new();
      window.insert("x-rate-limit-remaining", HeaderValue::from_static("0"));
      window.insert("x-rate-limit-limit", HeaderValue::from_static("50"));
      assert!(account_rate_window(&window));
      assert!(!ip_throttle("", true));
      assert!(!ip_throttle("<html>blocked</html>", true));

      let mut html = HeaderMap::new();
      html.insert(
         header::CONTENT_TYPE,
         HeaderValue::from_static("text/html; charset=utf-8"),
      );
      assert!(!account_rate_window(&html));
      assert!(ip_throttle("<!DOCTYPE html><title>1015</title>", false));
      assert!(ip_throttle("   ", false));
      assert!(!ip_throttle("Rate limit exceeded", false));
   }

   /// Cloudflare's "Error 1015" page is the edge banning the address from the
   /// query for the seconds it says. It is the exit's, and read as that.
   /// The first two exits of `proxies.txt` are asked where they are, through
   /// themselves, the way `timezoneFromExit` has it done, and each says a
   /// zone. Nothing of any account goes with the question.
   #[tokio::test]
   #[ignore = "asks the default lookup where two exits of proxies.txt are"]
   async fn an_exit_says_where_it_is_when_asked_through_itself() {
      use super::super::{
         http::ProxyKind,
         timezone,
      };
      let listed = std::fs::read_to_string("proxies.txt").expect("proxies.txt");
      let exits: Vec<ProxyConfig> = listed
         .lines()
         .map(str::trim)
         .filter(|line| !line.is_empty() && !line.starts_with('#'))
         .take(2)
         .map(|line| {
            let mut parts = line.splitn(4, ':');
            ProxyConfig {
               host:     parts.next().unwrap().to_owned(),
               port:     parts.next().unwrap().parse().unwrap(),
               kind:     ProxyKind::Socks5,
               username: parts.next().map(str::to_owned),
               password: parts.next().map(str::to_owned),
            }
         })
         .collect();
      assert!(!exits.is_empty(), "no exit in proxies.txt");
      let zones = timezone::Timezones::new("UTC", true, "").unwrap();
      let lookups = HttpClient::new("", "", Purpose::Api);
      for proxy in exits {
         let port = proxy.port;
         let egress = Egress {
            session: 0,
            proxy:   Some(proxy),
         };
         let exit = exit_name(&egress);
         assert!(zones.should_ask(&exit));
         let answer = what_exit_says(&lookups, zones.lookup(), &egress).await;
         let zone = zones
            .answered(&exit, answer.as_deref())
            .unwrap_or_else(|| panic!("the exit on port {port} said no zone: {answer:?}"));
         println!("the exit on port {port} is in {zone}");
         assert!(timezone::is_zone(&zone));
         // From then on its accounts say that zone, not the configured one.
         assert_eq!(zones.settled(&exit).unwrap(), zone.as_str());
      }
   }

   #[test]
   fn the_edges_rate_limit_page_is_told_from_an_accounts_own_429() {
      use axum::http::{
         HeaderMap,
         HeaderValue,
      };

      // As X's edge sent it on 2026-12-16, cut to its start.
      let page = "<!doctype html>\n<!--[if lt IE 7]> <html class=\"no-js ie6 oldie\" \
                  lang=\"en-US\"> <![endif]--><title>Access denied | x.com used Cloudflare to \
                  restrict access</title><h1>Error 1015</h1><h2>You are being rate limited</h2>";
      let mut headers = HeaderMap::new();
      headers.insert(
         header::CONTENT_TYPE,
         HeaderValue::from_static("text/html; charset=UTF-8"),
      );
      assert_eq!(retry_after(&headers), None);
      headers.insert(header::RETRY_AFTER, HeaderValue::from_static("50"));
      assert_eq!(retry_after(&headers), Some(Duration::from_secs(50)));
      // It carries no account window, so it is not the account's quota.
      assert!(!account_rate_window(&headers));
      assert!(ip_throttle(page, false));
      assert!(edge_ban(page, retry_after(&headers)));
      // The page alone says it, and so does the wait alone.
      assert!(edge_ban(page, None));
      assert!(edge_ban("", Some(Duration::from_secs(3))));
      assert!(edge_ban("  \n<html>", None));
      // An empty 429 that says nothing is left to be read as it was.
      assert!(!edge_ban("", None));
      assert!(!edge_ban("   ", None));

      // A wait that is not whole seconds is no wait: X's edge writes seconds.
      for odd in ["soon", "", "-3", "1.5", "Wed, 16 Dec 2026 15:14:22 GMT"] {
         let mut headers = HeaderMap::new();
         headers.insert(header::RETRY_AFTER, HeaderValue::from_str(odd).unwrap());
         assert_eq!(retry_after(&headers), None, "{odd:?}");
      }
      let mut spaced = HeaderMap::new();
      spaced.insert(header::RETRY_AFTER, HeaderValue::from_static(" 60 "));
      assert_eq!(retry_after(&spaced), Some(Duration::from_secs(60)));
   }

   #[test]
   fn extracts_broadcast_id_from_canonical_url() {
      assert_eq!(
         broadcast_id_from_url("https://x.com/i/broadcasts/1XxyggAaLzvGM?foo=bar"),
         Some("1XxyggAaLzvGM")
      );
   }

   #[tokio::test]
   async fn inflight_coalescing_shares_payload_and_leaves_nothing_stored() {
      let coalescer = Arc::new(InflightCoalescer::new());
      let key = ApiClient::inflight_key("x/TweetDetail", r#"{"focalTweetId":"1"}"#, None);
      let leader = coalescer.join_or_lead(key.clone());
      let follower = coalescer.join_or_lead(key);
      assert_eq!(coalescer.len(), 1);

      let payload = Bytes::from_static(br#"{"data":{"ok":true}}"#);
      leader
         .resolve(async { Ok(((), AnswerBody::Text(payload.clone()))) })
         .await
         .unwrap();
      assert!(
         coalescer.is_empty(),
         "completed request must not stay stored in memory"
      );

      let (parsed, body) = follower
         .resolve::<serde_json::Value>(async { panic!("replayed a successful request") })
         .await
         .unwrap();
      assert_eq!(body.text(), payload);
      assert_eq!(parsed["ok"], true);
   }

   #[tokio::test]
   async fn a_tree_is_shared_as_it_is_and_reads_as_its_text_does() {
      let coalescer = Arc::new(InflightCoalescer::new());
      let key = ApiClient::inflight_key("x/TweetDetail", "{}", None);
      let leader = coalescer.join_or_lead(key.clone());
      let follower = coalescer.join_or_lead(key);
      let tree = Arc::new(serde_json::json!({"data": {"ok": true}, "errors": []}));
      let shared = AnswerBody::Tree(Arc::clone(&tree));
      leader.resolve(async { Ok(((), shared)) }).await.unwrap();

      let (parsed, body) = follower
         .resolve::<serde_json::Value>(async { panic!("replayed a successful request") })
         .await
         .unwrap();
      assert_eq!(parsed["ok"], true);
      assert!(matches!(&body, AnswerBody::Tree(held) if Arc::ptr_eq(held, &tree)));
      let text = AnswerBody::Text(body.text());
      assert_eq!(
         ApiClient::parse_coalesced::<serde_json::Value>(&text).unwrap(),
         parsed
      );

      // Neither is an answer without its `data`.
      let empty = AnswerBody::Tree(Arc::new(serde_json::json!({"data": null})));
      assert!(ApiClient::parse_coalesced::<serde::de::IgnoredAny>(&empty).is_err());
   }

   #[tokio::test]
   async fn inflight_denial_reaches_all_followers_without_replay_or_caching() {
      let coalescer = Arc::new(InflightCoalescer::new());
      let key = ApiClient::inflight_key("x/SearchTimeline", "{}", None);
      let leader = coalescer.join_or_lead(key.clone());
      let waiting = coalescer.join_or_lead(key.clone());
      let late = coalescer.join_or_lead(key.clone());

      let (follower, result) = tokio::join!(
         waiting.resolve::<serde_json::Value>(async { panic!("follower replayed a denial") }),
         leader.resolve::<()>(async { Err(Error::UpstreamForbidden) }),
      );
      assert!(matches!(result, Err(Error::UpstreamForbidden)));
      assert!(matches!(follower, Err(Error::UpstreamForbidden)));
      assert!(coalescer.is_empty());

      // Subscribed before the refusal but not polled until the sender closed.
      let raw = late
         .resolve::<serde::de::IgnoredAny>(async { panic!("raw reader replayed a denial") })
         .await;
      assert!(matches!(raw, Err(Error::UpstreamForbidden)));
      assert!(matches!(
         coalescer.join_or_lead(key),
         InflightTicket::Leader(_)
      ));
   }

   #[test]
   fn a_body_read_past_still_needs_its_data_and_keeps_its_errors() {
      let text = |body: &'static [u8]| AnswerBody::Text(Bytes::from_static(body));
      // A raw search reads the envelope and nothing under `data`, whatever
      // shape X gave it.
      let page = br#"{"data":{"search_by_raw_query":{"new_field":[1,{"x":null}]}},"errors":[{"message":"m","path":["a"]}]}"#;
      let envelope: GqlResponse<serde::de::IgnoredAny> = serde_json::from_slice(page).unwrap();
      assert!(envelope.data.is_some());
      assert_eq!(envelope.errors.len(), 1);
      assert!(ApiClient::parse_coalesced::<serde::de::IgnoredAny>(&text(page)).is_ok());

      // A body with no `data` is not an answer, read or not.
      for missing in [&br#"{"data":null}"#[..], &br#"{"errors":[]}"#[..]] {
         let envelope: GqlResponse<serde::de::IgnoredAny> =
            serde_json::from_slice(missing).unwrap();
         assert!(envelope.data.is_none());
         assert!(ApiClient::parse_coalesced::<serde::de::IgnoredAny>(&text(missing)).is_err());
      }
      assert!(serde_json::from_slice::<GqlResponse<serde::de::IgnoredAny>>(b"not json").is_err());
   }

   #[test]
   fn a_raw_page_carries_the_cursor_its_parsed_page_reports() {
      // Where the API documentation sends a raw client for the next cursor:
      // the cursor entry whose `cursorType` is `Bottom`, among the entries of
      // a first page and in a `TimelineReplaceEntry` on a later one. The
      // compact format reports that same value as `meta.cursor`.
      let first = br#"{"data":{"search_by_raw_query":{"search_timeline":{"timeline":{"instructions":[{"type":"TimelineAddEntries","entries":[{"entryId":"cursor-top-9","content":{"cursorType":"Top","value":"TOP"}},{"entryId":"cursor-bottom-0","content":{"cursorType":"Bottom","value":"NEXT"}}]}]}}}}}"#;
      let later = br#"{"data":{"search_by_raw_query":{"search_timeline":{"timeline":{"instructions":[{"type":"TimelineAddEntries","entries":[]},{"type":"TimelineReplaceEntry","entry_id_to_replace":"cursor-top-9","entry":{"entryId":"cursor-top-9","content":{"cursorType":"Top","value":"TOP"}}},{"type":"TimelineReplaceEntry","entry_id_to_replace":"cursor-bottom-0","entry":{"entryId":"cursor-bottom-0","content":{"cursorType":"Bottom","value":"AFTER"}}}]}}}}}"#;
      for (body, cursor) in [(&first[..], "NEXT"), (&later[..], "AFTER")] {
         let page: SearchTimelineData =
            ApiClient::parse_coalesced(&AnswerBody::Text(Bytes::copy_from_slice(body))).unwrap();
         assert_eq!(
            parser::parse_search_timeline(&page).bottom.as_deref(),
            Some(cursor)
         );
      }
   }

   #[test]
   fn tweet_search_detection_excludes_people_and_lists() {
      assert!(is_tweet_search_variables(&endpoints::search_vars(
         "news", None, "Latest"
      )));
      assert!(is_tweet_search_variables(&endpoints::search_vars(
         "news", None, "Top"
      )));
      assert!(is_tweet_search_variables(&endpoints::search_vars(
         "news", None, "Media"
      )));
      assert!(!is_tweet_search_variables(&endpoints::search_vars(
         "news", None, "People"
      )));
      assert!(!is_tweet_search_variables(&endpoints::search_list_vars(
         "news", None
      )));
   }

   #[test]
   fn search_query_hash_normalizes_case_whitespace_tab_and_cursor() {
      let latest = endpoints::search_vars("News", None, "Latest");
      let top_paged = endpoints::search_vars("  news  ", Some("CURSOR"), "Top");
      let other = endpoints::search_vars("cats", None, "Latest");
      let h1 = search_query_hash(&latest);
      let h2 = search_query_hash(&top_paged);
      let h3 = search_query_hash(&other);
      assert_ne!(h1, 0);
      assert_eq!(h1, h2);
      assert_ne!(h1, h3);
   }

   #[test]
   fn search_network_and_transport_errors_rotate_to_fresh_account() {
      assert!(is_search_account_retryable_error(&Error::Http(
         "connection reset".into()
      )));
      assert!(is_search_account_retryable_error(&Error::Internal(
         "HTTP request timed out".into()
      )));
      assert!(is_search_account_retryable_error(&Error::Internal(
         "API headers stalled".into()
      )));
      assert!(is_search_account_retryable_error(&Error::Internal(
         "Response parse error: unexpected EOF".into()
      )));
      assert!(!is_search_account_retryable_error(&Error::Internal(
         "invalid bearer token value".into()
      )));
      assert!(!is_search_account_retryable_error(&Error::Internal(
         "graphql variables: bad JSON".into()
      )));
      assert!(!is_search_account_retryable_error(&Error::InvalidUrl(
         "empty query".into()
      )));
      assert!(!is_search_account_retryable_error(
         &Error::SearchDenylisted
      ));
   }

   #[tokio::test]
   async fn residential_taper_off_routes_to_socks5_and_releases_assignments() {
      let pool = SessionPool::empty_for_pacing_tests();
      assert_eq!(
         pool.append_sessions(vec![
            crate::types::Session {
               id: 1,
               username: "u1".to_owned(),
               pool: "search".to_owned(),
               kind: SessionKind::Cookie,
               auth_token: "tok1".to_owned(),
               ct0: "ct01".to_owned(),
               ..Default::default()
            },
            crate::types::Session {
               id: 2,
               username: "u2".to_owned(),
               pool: "search".to_owned(),
               kind: SessionKind::Cookie,
               auth_token: "tok2".to_owned(),
               ct0: "ct02".to_owned(),
               ..Default::default()
            },
         ])
         .await,
         2
      );
      let pacing = crate::config::SearchPacingConfig::default();
      for _ in 0..100 {
         pool.note_search_for_tests(2, &pacing);
      }
      assert_eq!(pool.search_total_count(1), 0);
      assert_eq!(pool.search_total_count(2), 100);
      assert_eq!(pool.count_tapered_search_accounts(100), 1);
      assert_eq!(pool.count_tapered_search_accounts(0), 0);

      let (res, _store) = crate::residential_proxies::tests::rig(
         crate::residential_proxies::tests::MemStore::default(),
      );

      // Reconcile assigns fresh account #1 and skips/releases tapered account #2.
      reconcile_residential_for_pool(&pool, &res, None);
      assert!(res.provider_for_account(1).is_some());
      assert_eq!(res.provider_for_account(2), None);

      // Count boundary checks: 99 -> residential, 100 -> SOCKS5 (None).
      assert!(matches!(
         resolve_search_proxy(&pool, &res, None, 1, 99),
         Some((_, true))
      ));
      assert!(resolve_search_proxy(&pool, &res, None, 1, 100).is_none());
      assert!(resolve_search_proxy(&pool, &res, None, 1, pool.search_total_count(1)).is_some());
      assert!(resolve_search_proxy(&pool, &res, None, 2, pool.search_total_count(2)).is_none());

      // Disabling taper_after_searches (0) restores residential routing for #2.
      let mut off = res.settings();
      off.taper_after_searches = 0;
      res.save(off).await.unwrap();
      reconcile_residential_for_pool(&pool, &res, None);
      assert!(res.provider_for_account(2).is_some());
      assert!(matches!(
         resolve_search_proxy(&pool, &res, None, 2, 100),
         Some((_, true))
      ));
   }
}
