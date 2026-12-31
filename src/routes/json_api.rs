//! JSON for search-pass holders.
//!
//! Bodies take the useful parts of X's recent search and of FxTwitter: a
//! `data` / `meta` envelope, string ids, and field selection so a client can
//! skip bios, cards, and video variants. Authors are embedded, because a
//! second lookup costs more than a short name. Empty fields are left out.
//!
//! A search can ask for X's own answer instead, with `format=raw`: the
//! `SearchTimeline` response as it arrived, for a client that already reads
//! X's JSON. It has to be asked for by name. A call that does not name it
//! gets the body it always got.
//!
//! HTTP calls require a paid pass cookie, a whitelisted address, or an API
//! key. WebSockets accept only keys and whitelisted addresses. Configurable
//! search maintenance requires an approved key on both transports.
//!
//! A script reads the body, not the page, so every refusal is JSON in one
//! shape, [`Refusal`], including the ones raised before a handler runs. The
//! pass, the query string and the path are read by extractors that refuse
//! that way, and the id guard and the Anti-DDoS check ask [`owns`] before
//! they answer one of these paths with HTML.

mod topics;
mod ws;

use std::{
   borrow::Cow,
   slice,
};

use axum::{
   Router,
   extract::{
      FromRequestParts,
      Path,
      Query,
      State,
   },
   http::{
      HeaderMap,
      HeaderValue,
      StatusCode,
      header,
      request::Parts,
   },
   response::{
      Html,
      IntoResponse,
      Response,
   },
   routing::{
      MethodRouter,
      get,
   },
};
use axum_extra::extract::CookieJar;
use serde::{
   Deserialize,
   Serialize,
   de::DeserializeOwned,
};

use super::{
   admin_stats,
   helpers,
   search::SearchQuery,
};
use crate::{
   AppState,
   api::methods::RawSearches,
   config::SearchGateMode,
   error::{
      Error,
      RETRY_AFTER_SECS,
      Throttle,
   },
   passes::limits::Endpoint,
   search_gate::SearchSource,
   store::{
      FIRST_PAGE_FOR,
      FirstPage,
      GoodFor,
      LATER_PAGE_FOR,
      keys as store_keys,
   },
   types::{
      self,
      Card,
      CardKind,
      Chain,
      EntityKind,
      List,
      PaginatedResult,
      Poll,
      Timeline,
      Tweet,
      UNKNOWN_COUNT,
      User,
      VerifiedType,
      Video,
      VideoType,
   },
   utils::formatters::direct_media_url,
   views::{
      self,
      layout::PageLayout,
      search::SearchNotice,
   },
};

const MAX_QUERY: usize = 512;
const MAX_CURSOR: usize = 4096;
const MAX_LIST: usize = 200;
/// Posts one `/api/tweets?ids=` call may name.
const MAX_BATCH: usize = 100;

/// One allowlist for the HTTP router, socket operation names and both sets
/// of client documentation. Only paid reads belong here, never the upgrade
/// or the public documentation routes.
type ReadRoute = (&'static str, &'static str, fn() -> MethodRouter<AppState>);

const READS: &[ReadRoute] = &[
   ("search", "/api/search", || get(search)),
   ("tweet", "/api/tweets/{id}", || get(tweet)),
   ("tweets", "/api/tweets", || get(tweets)),
   ("replies", "/api/tweets/{id}/replies", || get(tweet_replies)),
   ("retweeters", "/api/tweets/{id}/retweeters", || {
      get(retweeters)
   }),
   ("user", "/api/users/{username}", || get(user)),
   ("user_by_id", "/api/users/id/{id}", || get(user_by_id)),
   ("user_tweets", "/api/users/{username}/tweets", || {
      get(user_tweets)
   }),
   (
      "user_with_replies",
      "/api/users/{username}/with_replies",
      || get(user_replies),
   ),
   ("user_reposts", "/api/users/{username}/reposts", || {
      get(user_reposts)
   }),
   ("about", "/api/users/{username}/about", || get(about)),
   (
      "recommendations",
      "/api/users/{username}/recommendations",
      || get(recommendations),
   ),
   ("following", "/api/users/{username}/following", || {
      get(following)
   }),
   (
      "following_ids",
      "/api/users/{username}/following/ids",
      || get(following_ids),
   ),
   ("followers", "/api/users/{username}/followers", || {
      get(followers)
   }),
   ("friends", "/api/users/{username}/friends", || get(friends)),
   ("user_lists", "/api/users/{username}/lists", || {
      get(user_lists)
   }),
   ("user_lists_by_id", "/api/users/id/{id}/lists", || {
      get(user_lists_by_id)
   }),
   (
      "list_memberships",
      "/api/users/{username}/list_memberships",
      || get(list_memberships),
   ),
   (
      "list_memberships_by_id",
      "/api/users/id/{id}/list_memberships",
      || get(list_memberships_by_id),
   ),
   ("list_search", "/api/lists/search", || get(list_search)),
   ("list_by_id", "/api/lists/id/{id}", || get(list_by_id)),
   (
      "list_by_slug",
      "/api/lists/by_slug/{username}/{slug}",
      || get(list_by_slug),
   ),
   ("list_members", "/api/lists/{id}/members", || {
      get(list_members)
   }),
   ("list_tweets", "/api/lists/{id}/tweets", || get(list_tweets)),
   ("community_tweets", "/api/communities/{id}/tweets", || {
      get(community_tweets)
   }),
   ("community_search", "/api/communities/search", || {
      get(community_search)
   }),
   ("explore_tabs", "/api/explore", || get(topics::explore_tabs)),
   ("explore", "/api/explore/{tab}", || get(topics::explore)),
   ("trending", "/api/trending/{id}", || get(topics::trending)),
   ("timeline_sections", "/api/timeline", || {
      get(topics::timeline_sections)
   }),
   ("timeline", "/api/timeline/{section}", || {
      get(topics::timeline)
   }),
];

pub(crate) fn api_read_paths() -> impl Iterator<Item = (&'static str, &'static str)> {
   READS.iter().map(|&(op, path, _)| (op, path))
}

fn reads() -> Router<AppState> {
   READS
      .iter()
      .fold(Router::new(), |router, &(_, path, route)| {
         router.route(path, route())
      })
}

pub fn router() -> Router<AppState> {
   reads()
      .route("/api", get(docs))
      .route("/api/openapi.json", get(openapi_doc))
      .route("/api/ws", get(ws::upgrade))
}

/// Whether `path` is one of the routes above. A route added to [`router`] is
/// added here.
///
/// Exact shapes, not the `/api` prefix: `/api/v1/statuses/{id}` is the embed
/// endpoint, and `/api/lists/{slug}` and `/api/search/rss` are the pages of
/// an account named `api`. Those call X without asking for a pass.
pub(super) fn owns(path: &str) -> bool {
   let Some(rest) = path.strip_prefix("/api") else {
      return false;
   };
   if rest.is_empty() {
      return true;
   }
   let Some(rest) = rest.strip_prefix('/') else {
      return false;
   };
   let segments: Vec<&str> = rest.split('/').collect();
   matches!(
      segments.as_slice(),
      ["openapi.json" | "search" | "tweets" | "explore" | "timeline" | "ws"]
         | ["lists", "search"]
         | ["lists", "id", _]
         | ["lists", "by_slug", _, _]
         | ["lists", _, "tweets" | "members"]
         | ["communities", _, "tweets"]
         | ["communities", "search"]
         | ["explore" | "timeline" | "trending" | "users", _]
         | ["users", "id", _]
         | ["users", "id", _, "lists" | "list_memberships"]
         | [
            "users",
            _,
            "tweets"
               | "with_replies"
               | "reposts"
               | "about"
               | "recommendations"
               | "following"
               | "followers"
               | "friends"
               | "lists"
               | "list_memberships"
         ]
         | ["users", _, "following", "ids"]
         | ["tweets", _]
         | ["tweets", _, "retweeters" | "replies"]
   )
}

/// Map a concrete `/api/...` request path to its canonical operation name from
/// [`READS`], or `None` for non-read paths (`/api`, `/api/ws`, `/api/openapi.json`,
/// or non-API routes).
#[must_use]
pub(super) fn read_op_for_path(path: &str) -> Option<&'static str> {
   let rest = path.strip_prefix("/api/")?;
   let segments: Vec<&str> = rest.split('/').collect();
   match segments.as_slice() {
      ["search"] => Some("search"),
      ["tweets"] => Some("tweets"),
      ["tweets", _] => Some("tweet"),
      ["tweets", _, "replies"] => Some("replies"),
      ["tweets", _, "retweeters"] => Some("retweeters"),
      ["users", _] => Some("user"),
      ["users", "id", _] => Some("user_by_id"),
      ["users", "id", _, "lists"] => Some("user_lists_by_id"),
      ["users", "id", _, "list_memberships"] => Some("list_memberships_by_id"),
      ["users", _, "tweets"] => Some("user_tweets"),
      ["users", _, "with_replies"] => Some("user_with_replies"),
      ["users", _, "reposts"] => Some("user_reposts"),
      ["users", _, "about"] => Some("about"),
      ["users", _, "recommendations"] => Some("recommendations"),
      ["users", _, "following"] => Some("following"),
      ["users", _, "following", "ids"] => Some("following_ids"),
      ["users", _, "followers"] => Some("followers"),
      ["users", _, "friends"] => Some("friends"),
      ["users", _, "lists"] => Some("user_lists"),
      ["users", _, "list_memberships"] => Some("list_memberships"),
      ["lists", "search"] => Some("list_search"),
      ["lists", "id", _] => Some("list_by_id"),
      ["lists", "by_slug", _, _] => Some("list_by_slug"),
      ["lists", _, "members"] => Some("list_members"),
      ["lists", _, "tweets"] => Some("list_tweets"),
      ["communities", _, "tweets"] => Some("community_tweets"),
      ["communities", "search"] => Some("community_search"),
      ["explore"] => Some("explore_tabs"),
      ["explore", _] => Some("explore"),
      ["trending", _] => Some("trending"),
      ["timeline"] => Some("timeline_sections"),
      ["timeline", _] => Some("timeline"),
      _ => None,
   }
}

/// The id guard's refusal for one of these paths, in this API's shape.
pub(super) fn invalid_id() -> Response {
   Refusal::invalid("id is not a numeric id.").into_response()
}

/// Admission can time out before an API handler has run.
pub(super) fn request_timeout() -> Response {
   Refusal {
      status:      StatusCode::REQUEST_TIMEOUT,
      code:        "timeout",
      message:     Cow::Borrowed("The request timed out."),
      retry_after: None,
   }
   .into_response()
}

/// A value, or the refusal that explains why there is none.
type Checked<T> = std::result::Result<T, Refusal>;

/// What a handler answers.
type Reply = Checked<Response>;

/// A call that returned no results, in the one shape every failure has.
#[derive(Debug)]
struct Refusal {
   status:      StatusCode,
   code:        &'static str,
   message:     Cow<'static, str>,
   /// Seconds to wait and the internal source of a non-quota 429.
   retry_after: Option<(u64, Throttle)>,
}

impl Refusal {
   fn invalid(message: impl Into<Cow<'static, str>>) -> Self {
      Self {
         status:      StatusCode::BAD_REQUEST,
         code:        "invalid",
         message:     message.into(),
         retry_after: None,
      }
   }

   /// No paid pass on this request. A key that was sent and not accepted is
   /// named, so its owner does not go looking for a header that is there.
   fn pass_required(sent_key: bool) -> Self {
      let message = if sent_key {
         "That API key was not accepted. It is mistyped or revoked, or its search pass has run \
          out. Keys are made on /search-pass."
      } else {
         "A search pass is required. Create an API key at /search-pass, sign in, or whitelist this \
          address."
      };
      Self {
         status:      StatusCode::UNAUTHORIZED,
         code:        "pass_required",
         message:     Cow::Borrowed(message),
         retry_after: None,
      }
   }

   fn api_maintenance() -> Self {
      Self {
         status:      StatusCode::SERVICE_UNAVAILABLE,
         code:        "maintenance",
         message:     Cow::Borrowed(
            "All JSON API endpoints are temporarily in maintenance mode while fresh X accounts \
             are being provisioned. Please try again later.",
         ),
         retry_after: None,
      }
   }

   fn search_maintenance(mode: SearchGateMode) -> Self {
      Self {
         status:      StatusCode::SERVICE_UNAVAILABLE,
         code:        "maintenance",
         message:     Cow::Borrowed(if mode == SearchGateMode::BrowserMaintenance {
            "During maintenance, /api/search and WebSocket search require an API key from an \
             approved, active Search Pass account. Other /api endpoints, including \
             /api/communities/search, are unaffected."
         } else {
            "/api/search is temporarily in maintenance mode (administrators only). WebSocket \
             search is paused for everyone. Other /api endpoints, including \
             /api/communities/search, are unaffected."
         }),
         retry_after: None,
      }
   }
}

impl From<Error> for Refusal {
   fn from(err: Error) -> Self {
      let (status, _, message) = err.presentation();
      let code = match &err {
         Error::NotFound(_) | Error::UserNotFound(_) | Error::TweetNotFound(_) => "not_found",
         Error::UserSuspended(_) => "suspended",
         Error::ProtectedUser(_) => "protected",
         Error::UpstreamForbidden => "upstream_forbidden",
         Error::SearchDenylisted => "blocked",
         Error::InvalidUrl(_) => "invalid",
         Error::RateLimited | Error::IpThrottled | Error::ClientBudgetExhausted => "rate_limited",
         Error::TransientUpstream
         | Error::SearchCacheMiss
         | Error::SearchRefused
         | Error::SearchTimelineFailed
         | Error::NoSessions
         | Error::SessionRejected(_)
         | Error::AccountRefused
         | Error::NotAttested => "unavailable",
         _ => "error",
      };
      // The same lines the HTML error page writes, so a failing API call is
      // as visible in the log as a failing page.
      if matches!(
         err,
         Error::TransientUpstream | Error::SearchRefused | Error::SearchTimelineFailed
            | Error::SearchCacheMiss
      ) {
         tracing::trace!(error = ?err, "upstream empty");
      } else if status.is_server_error() {
         tracing::error!(error = ?err, "api request failed");
      } else if status == StatusCode::TOO_MANY_REQUESTS {
         tracing::debug!(error = ?err, "api request refused");
      }
      Self {
         status,
         code,
         message: Cow::Owned(message.to_owned()),
         retry_after: err.throttle().map(|cause| (RETRY_AFTER_SECS, cause)),
      }
   }
}

impl IntoResponse for Refusal {
   fn into_response(self) -> Response {
      let mut response = json_body(self.status, &Failure {
         errors: [FailureItem {
            code:    self.code,
            message: &self.message,
            quota:   None,
         }],
      });
      let headers = response.headers_mut();
      if self.status == StatusCode::UNAUTHORIZED {
         // A 401 names the scheme that would have been accepted.
         headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
      }
      if let Some((seconds, cause)) = self.retry_after {
         headers.insert(header::RETRY_AFTER, HeaderValue::from(seconds));
         response.extensions_mut().insert(cause);
      }
      if self.code == "maintenance" {
         super::search_gate::denied(response)
      } else {
         response
      }
   }
}

#[derive(Serialize)]
struct Failure<'a> {
   errors: [FailureItem<'a>; 1],
}

#[derive(Serialize)]
struct FailureItem<'a> {
   code:    &'static str,
   message: &'a str,
   #[serde(skip_serializing_if = "Option::is_none")]
   quota:   Option<serde_json::Value>,
}

/// The search pass, checked before anything else is read from the request.
///
/// First in every handler that returns data, so a call without a pass is
/// told that and nothing about its parameters. Non-search API endpoints only
/// check this extractor and are never gated by search maintenance modes.
struct Pass;

fn check_pass(headers: &HeaderMap, passes: &crate::passes::PassStore) -> Checked<()> {
   if passes.admits(&CookieJar::from_headers(headers)) {
      return Ok(());
   }
   let sent_key = headers.contains_key(header::AUTHORIZATION) || headers.contains_key("x-api-key");
   Err(Refusal::pass_required(sent_key))
}

fn check_api_pass(
   headers: &HeaderMap,
   passes: &crate::passes::PassStore,
   search_gate: &crate::search_gate::SearchGate,
) -> Checked<()> {
   if search_gate.api_maintenance()
      && !passes.is_admin_request(&CookieJar::from_headers(headers))
   {
      return Err(Refusal::api_maintenance());
   }
   check_pass(headers, passes)
}

impl FromRequestParts<AppState> for Pass {
   type Rejection = Refusal;

   async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Checked<Self> {
      check_api_pass(&parts.headers, &state.passes, &state.search_gate)?;
      Ok(Self)
   }
}

/// Check the search gate before parsing a query or consulting the cache.
/// Used exclusively by `/api/search`.
struct SearchPass {
   jar:      CookieJar,
   endpoint: Endpoint,
}

fn check_search_pass(
   headers: &HeaderMap,
   passes: &crate::passes::PassStore,
   search_gate: &crate::search_gate::SearchGate,
) -> Checked<()> {
   if search_gate.api_maintenance() && !passes.is_admin_request(&CookieJar::from_headers(headers)) {
      return Err(Refusal::api_maintenance());
   }
   let access = search_gate.access(crate::passes::presented_account_id());
   if access.mode == SearchGateMode::BrowserMaintenance {
      return if access.maintenance_api_allowed {
         Ok(())
      } else {
         Err(Refusal::search_maintenance(access.mode))
      };
   }
   check_pass(headers, passes)?;
   if access.mode == SearchGateMode::AdminOnly
      && !passes.is_admin_request(&CookieJar::from_headers(headers))
   {
      return Err(Refusal::search_maintenance(access.mode));
   }
   Ok(())
}

impl FromRequestParts<AppState> for SearchPass {
   type Rejection = Refusal;

   async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Checked<Self> {
      check_search_pass(&parts.headers, &state.passes, &state.search_gate)?;
      Ok(Self {
         jar:      CookieJar::from_headers(&parts.headers),
         endpoint: parts
            .extensions
            .get::<Endpoint>()
            .copied()
            .unwrap_or(Endpoint::Api),
      })
   }
}

/// HTTP and WebSocket use the same API budget, separate from browser usage.
fn search_limit(passes: &crate::passes::PassStore, pass: &SearchPass) -> Option<Response> {
   let limit = passes
      .take_search(Some(&pass.jar), pass.endpoint, SearchSource::Live)
      .err()?;
   let response = json_body(StatusCode::TOO_MANY_REQUESTS, &Failure {
      errors: [FailureItem {
         code:    "rate_limited",
         message: &format!("API search: {limit} See /search-pass for your allowance."),
         quota:   Some(super::search_gate::quota_details(limit)),
      }],
   });
   Some(super::search_gate::limited(limit, response))
}

/// Query parameters. A string that cannot be read, such as a repeated name
/// or a `count` that is not a number, is refused in this API's shape.
struct ApiQuery<T>(T);

impl<S, T> FromRequestParts<S> for ApiQuery<T>
where
   S: Send + Sync,
   T: DeserializeOwned,
{
   type Rejection = Refusal;

   async fn from_request_parts(parts: &mut Parts, _state: &S) -> Checked<Self> {
      Query::try_from_uri(&parts.uri)
         .map(|Query(value)| Self(value))
         .map_err(|err| Refusal::invalid(err.body_text()))
   }
}

/// The one `{id}`, `{username}` or `{tab}` segment of a path.
struct Segment(String);

impl<S> FromRequestParts<S> for Segment
where
   S: Send + Sync,
{
   type Rejection = Refusal;

   async fn from_request_parts(parts: &mut Parts, state: &S) -> Checked<Self> {
      Path::<String>::from_request_parts(parts, state)
         .await
         .map(|Path(value)| Self(value))
         .map_err(|_| Refusal::invalid("That path is not usable."))
   }
}

#[derive(Deserialize)]
struct SearchParams {
   #[serde(flatten)]
   search:       SearchQuery,
   #[serde(default, rename = "tweet.fields")]
   tweet_fields: Option<String>,
   #[serde(default, rename = "user.fields")]
   user_fields:  Option<String>,
   #[serde(default)]
   format:       Option<String>,
}

impl SearchParams {
   fn tab(&self) -> Checked<Tab> {
      if let Some(name) = unknown_named_filter(&self.search) {
         return Err(Refusal::invalid(format!("Unknown filter \"{name}\".")));
      }
      Tab::parse(self.search.filter.as_deref())
   }

   fn community_tab(&self) -> Checked<Tab> {
      let tab = self.tab()?;
      if matches!(tab, Tab::Users | Tab::Lists)
         || Format::parse(self.format.as_deref())? == Format::Raw
      {
         return Err(Refusal::invalid(
            "Community search supports compact posts only (f=latest, top or media).",
         ));
      }
      Ok(tab)
   }

   fn fields(&self, tab: Tab) -> Checked<(TweetFields, UserFields)> {
      let default = if tab == Tab::Users {
         UserFields::directory()
      } else {
         UserFields::stub()
      };
      Ok((
         TweetFields::parse(self.tweet_fields.as_deref())?,
         UserFields::parse(self.user_fields.as_deref(), default)?,
      ))
   }
}

#[derive(Debug, Default, Deserialize)]
struct PageParams {
   cursor:       Option<String>,
   #[serde(default, rename = "tweet.fields")]
   tweet_fields: Option<String>,
   #[serde(default, rename = "user.fields")]
   user_fields:  Option<String>,
   ranking:      Option<String>,
   count:        Option<u32>,
   ids:          Option<String>,
}

impl PageParams {
   fn cursor(&self) -> Checked<Option<&str>> {
      cursor(self.cursor.as_deref())
   }

   /// Fields for a list of posts. An author is its id and two names unless
   /// `user.fields` asks for more.
   fn post_fields(&self) -> Checked<(TweetFields, UserFields)> {
      Ok((
         TweetFields::parse(self.tweet_fields.as_deref())?,
         UserFields::parse(self.user_fields.as_deref(), UserFields::stub())?,
      ))
   }

   /// Fields for a list of accounts. The account is the result there, so it
   /// starts from the same set user search returns.
   fn account_fields(&self) -> Checked<UserFields> {
      UserFields::parse(self.user_fields.as_deref(), UserFields::directory())
   }
}

async fn openapi_doc(State(state): State<AppState>) -> Response {
   let origin = crate::utils::host::current_origin(state.config.url_prefix());
   let body = super::json_openapi::document(&origin);
   (
      [
         (
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
         ),
         (
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=300"),
         ),
      ],
      body.to_string(),
   )
      .into_response()
}

async fn docs(State(state): State<AppState>, jar: CookieJar) -> Response {
   let prefs = types::Prefs::from_cookies(&jar, &state.config);
   let origin = crate::utils::host::current_origin(state.config.url_prefix());
   let search_gate = state.search_gate.effective_mode();
   let api_maintenance = state.search_gate.api_maintenance();
   let content = views::json_api::render_with_api_maintenance(
      &origin,
      state.passes.admits(&jar),
      search_gate,
      api_maintenance,
      state.api.request_methods().raw_body(),
   );
   let markup = PageLayout::new(&state.config, "API", content)
      .description("JSON API for search, profiles, and posts. A search pass is required.")
      .prefs(&prefs)
      .referer("/api")
      .render();
   let mut response = Html(markup.into_string()).into_response();
   response.headers_mut().insert(
      header::CACHE_CONTROL,
      HeaderValue::from_static("private, no-store"),
   );
   response
}

/// The result tab `f` names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
   Latest,
   Top,
   Media,
   Users,
   Lists,
}

impl Tab {
   fn parse(filter: Option<&str>) -> Checked<Self> {
      match filter.map(str::trim) {
         None | Some("" | "latest" | "tweets" | "live") => Ok(Self::Latest),
         Some("top") => Ok(Self::Top),
         Some("media") => Ok(Self::Media),
         Some("users") => Ok(Self::Users),
         Some("lists") => Ok(Self::Lists),
         Some(_) => {
            Err(Refusal::invalid(
               "f must be latest, top, media, users, or lists.",
            ))
         },
      }
   }

   /// The `product` X's `SearchTimeline` is asked for.
   const fn product(self) -> &'static str {
      match self {
         Self::Latest => "Latest",
         Self::Top => "Top",
         Self::Media => "Media",
         Self::Users => "People",
         Self::Lists => "Lists",
      }
   }
}

/// The shape of a search answer, which `format` names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
   /// This API's own JSON, and what a call that sends no `format` gets.
   Compact,
   /// The body X sent, passed on without being read into this API's types.
   Raw,
}

impl Format {
   fn parse(format: Option<&str>) -> Checked<Self> {
      match format.map(str::trim) {
         None | Some("" | "compact") => Ok(Self::Compact),
         Some("raw") => Ok(Self::Raw),
         Some(_) => Err(Refusal::invalid("format must be compact or raw.")),
      }
   }
}

async fn search(
   pass: SearchPass,
   State(state): State<AppState>,
   ApiQuery(params): ApiQuery<SearchParams>,
) -> Reply {
   let tab = params.tab()?;
   if Format::parse(params.format.as_deref())? == Format::Raw {
      // Boxed, so the raw call does not widen the future every compact
      // search is served from.
      return Box::pin(raw_search(&state, &pass, &params, tab)).await;
   }
   let fields = params.fields(tab)?;
   let (text, after) = search_target(&params.search, tab)?;
   if let Some(response) = search_limit(&state.passes, &pass) {
      return Ok(response);
   }

   let response = match tab {
      Tab::Users => {
         let result =
            helpers::get_cached_search_users(&state, SearchSource::Live, &text, after).await?;
         accounts_page(&state, result.page, &fields.1, after)
            .with_notice(result.notice)
            .search_response()
      },
      Tab::Lists => {
         let result =
            helpers::get_cached_search_lists(&state, SearchSource::Live, &text, after).await?;
         let empty = result.page.content.is_empty();
         // As with accounts, a page of no lists is the end of them.
         let next = result.page.bottom.filter(|_| !empty);
         Page::new(
            result.page.content.iter().map(list_row).collect(),
            next,
            after,
         )
         .with_notice(result.notice)
         .search_response()
      },
      Tab::Latest | Tab::Top | Tab::Media => {
         let result =
            helpers::get_cached_search(&state, SearchSource::Live, &text, after, tab.product())
               .await?;
         post_search_page(&state, result.page, tab, text.into_owned(), after, fields)
            .with_notice(result.notice)
            .search_response()
      },
   };
   Ok(response)
}

/// Deliberately separate from `search`: this read never spends a search
/// allowance, stays open during search maintenance, and can only fetch the
/// community subset, even on cache misses.
async fn community_search(
   _: Pass,
   State(state): State<AppState>,
   ApiQuery(params): ApiQuery<SearchParams>,
) -> Reply {
   let tab = params.community_tab()?;
   let fields = params.fields(tab)?;
   let (text, after) = search_target(&params.search, tab)?;
   let page = helpers::get_cached_community_search(&state, &text, after, tab.product()).await?;
   let mut body = post_search_page(&state, page, tab, text.into_owned(), after, fields);
   body.meta.notice = Some("Community posts only. Results may be incomplete or cached.");
   Ok(body.search_response())
}

fn post_search_page(
   state: &AppState,
   page: Timeline,
   tab: Tab,
   query: String,
   after: Option<&str>,
   (tweets, users): (TweetFields, UserFields),
) -> Page<Post> {
   let mut posts = super::search::dedup_search_tweets(page.content.into_iter().flatten().collect());
   if tab == Tab::Media {
      posts.retain(Tweet::has_gallery_media);
   }
   helpers::remember_tweets(state, &posts);
   Page::new(
      posts
         .iter()
         .map(|tweet| post(tweet, &tweets, &users, false))
         .collect(),
      page.bottom,
      after,
   )
   .with_query(query)
}

/// A `format=raw` search: the page as X sent it, on any tab.
///
/// The body is not stored for the next call. It is the largest answer this
/// API gives, and the page store is capped by entries, not by bytes.
async fn raw_search(state: &AppState, pass: &SearchPass, params: &SearchParams, tab: Tab) -> Reply {
   // Before anything is counted: a search refused here costs its pass nothing.
   raw_answered(state.api.request_methods().raw_searches())?;
   let (text, after) = raw_request(params, tab)?;
   if let Some(response) = search_limit(&state.passes, pass) {
      return Ok(response);
   }
   let found = state.api.search_raw(&text, after, tab.product()).await?;
   Ok(admin_stats::search_result(
      json_bytes(StatusCode::OK, found.body),
      found.empty,
   ))
}

/// Whether raw searches are answered here at all. Asking again does not help
/// where they are not, so one is told what a `format` nobody knows is.
fn raw_answered(raw: RawSearches) -> Checked<()> {
   if raw == RawSearches::Off {
      return Err(Refusal::invalid(
         "format=raw is turned off on this site. Leave format out for the compact format.",
      ));
   }
   Ok(())
}

/// What a `format=raw` search sends X: the text and the cursor, each checked
/// the way the compact search checks it.
fn raw_request(params: &SearchParams, tab: Tab) -> Checked<(Cow<'_, str>, Option<&str>)> {
   // Both select from the compact shape. Ignored, they would answer a client
   // that asked for two fields with everything X sends.
   if field_names(params.tweet_fields.as_deref()).is_some()
      || field_names(params.user_fields.as_deref()).is_some()
   {
      return Err(Refusal::invalid(
         "tweet.fields and user.fields select from the compact format. Leave them out with \
          format=raw.",
      ));
   }
   search_target(&params.search, tab)
}

fn search_target(query: &SearchQuery, tab: Tab) -> Checked<(Cow<'_, str>, Option<&str>)> {
   check_query(query)?;
   let after = cursor(query.cursor.as_deref())?;
   let text = match tab {
      Tab::Users | Tab::Lists => Cow::Borrowed(search_text(query)?),
      Tab::Latest | Tab::Top | Tab::Media => Cow::Owned(post_search_text(query)?),
   };
   Ok((text, after))
}

async fn user(_: Pass, State(state): State<AppState>, Segment(username): Segment) -> Reply {
   let name = handle(&username)?;
   let user = helpers::get_cached_user(&state, name).await?;
   Ok(json_ok(&One {
      data: account(&user, &UserFields::full()),
   }))
}

async fn user_by_id(_: Pass, State(state): State<AppState>, Segment(id): Segment) -> Reply {
   let id = numeric_id(&id, "a user")?;
   let user = helpers::get_cached_user_by_id(&state, id).await?;
   Ok(json_ok(&One {
      data: account(&user, &UserFields::full()),
   }))
}

async fn user_tweets(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let (tweets, users) = params.post_fields()?;
   let after = params.cursor()?;
   if after.is_none() {
      let name = handle(&username)?;
      match helpers::first_page_from_store(&state, name).await? {
         FirstPage::Stored(stored) => {
            if let Some(chosen) = stored.audit {
               helpers::audit_first_page(&state, chosen, &stored.user, &stored.page);
            }
            return Ok(posts_body(
               &state,
               stored.page.into_timeline(),
               &tweets,
               &users,
               None,
            ));
         },
         FirstPage::Stale { user, rail, last } => {
            if user.suspended {
               return Err(Error::UserSuspended(user.username).into());
            }
            if user.protected {
               return Err(Error::ProtectedUser(user.username).into());
            }
            let timeline = match state.api.get_user_tweets(&user.id, None).await {
               Ok(timeline) => {
                  state.store.keep_first_page(&user, &timeline, rail.as_ref());
                  timeline
               },
               Err(err) => {
                  let Some(page) = state.store.instead(last, &err) else {
                     return Err(err.into());
                  };
                  page.into_timeline()
               },
            };
            return Ok(posts_body(&state, timeline, &tweets, &users, None));
         },
         FirstPage::Unknown => {},
      }
   }
   let (_, user_id) = timeline_owner(&state, &username, after.is_some()).await?;
   let timeline = if let Some(cur) = after {
      helpers::cached_profile_cursor(&state, &user_id, cur).await?
   } else {
      state.api.get_user_tweets(&user_id, None).await?
   };
   Ok(posts_body(&state, timeline, &tweets, &users, after))
}

async fn user_replies(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let (tweets, users) = params.post_fields()?;
   let after = params.cursor()?;
   let (_, user_id) = timeline_owner(&state, &username, after.is_some()).await?;
   let key = store_keys::tab(&user_id, "replies", after);
   let owner = helpers::numeric_owner(&user_id);
   let good = GoodFor::Seconds(if after.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let timeline = state
      .store
      .fetch_answer(&key, owner, good, || {
         state.api.get_user_tweets_and_replies(&user_id, after)
      })
      .await?;
   Ok(posts_body(&state, timeline, &tweets, &users, after))
}

/// The Reposts tab. It reads through the cache that the web page and the RSS
/// feed use, so the three share one answer and one record of an empty tab.
async fn user_reposts(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let (tweets, users) = params.post_fields()?;
   let after = params.cursor()?;
   let (name, user_id) = timeline_owner(&state, &username, after.is_some()).await?;
   let timeline = helpers::cached_reposts(&state, name, &user_id, after).await?;
   Ok(posts_body(&state, timeline, &tweets, &users, after))
}

async fn about(_: Pass, State(state): State<AppState>, Segment(username): Segment) -> Reply {
   let name = handle(&username)?;
   let key = store_keys::about(name);
   let context = state
      .store
      .fetch_answer(&key, None, GoodFor::Seconds(LATER_PAGE_FOR), || {
         state.api.get_account_context(name)
      })
      .await?;
   if !context.is_empty() {
      helpers::note_known_about(name);
   }
   Ok(json_ok(&One {
      data: About {
         account_based_in:  &context.account_based_in,
         connection_source: &context.connection_source,
         location_accurate: context.location_accurate,
      },
   }))
}

async fn recommendations(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let users = params.account_fields()?;
   let (_, user_id) = timeline_owner(&state, &username, true).await?;
   let key = store_keys::recommendations(&user_id);
   let owner = helpers::numeric_owner(&user_id);
   let found = state
      .store
      .fetch_answer(&key, owner, GoodFor::Seconds(LATER_PAGE_FOR), || async {
         let list = state.api.get_sidebar_recommendations(&user_id).await?;
         // Passively cache every returned user record (followers, tweets, likes,
         // media, bio, pinned tweet) so future user lookups hit Postgres directly.
         for user in &list {
            state.store.keep_answer(
               &store_keys::user_by_id(&user.id),
               helpers::numeric_owner(&user.id),
               user,
            );
         }
         Ok(PaginatedResult {
            content: list,
            ..PaginatedResult::default()
         })
      })
      .await?;
   Ok(json_ok(&accounts_page(&state, found, &users, None)))
}

#[derive(Serialize)]
struct About<'a> {
   #[serde(skip_serializing_if = "empty_ref")]
   account_based_in:  &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   connection_source: &'a str,
   #[serde(skip_serializing_if = "Option::is_none")]
   location_accurate: Option<bool>,
}

async fn tweet(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let id = numeric_id(&id, "a post")?;
   let (tweets, users) = params.post_fields()?;
   let tweet = helpers::get_cached_tweet(&state, id).await?;
   helpers::remember_tweets(&state, slice::from_ref(&tweet));
   Ok(json_ok(&One {
      data: post(&tweet, &tweets, &users, false),
   }))
}

async fn tweet_replies(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let id = numeric_id(&id, "a post")?;
   let focal = helpers::numeric_owner(id)
      .filter(|id| *id > 0)
      .ok_or_else(|| Refusal::invalid("id is not a post id."))?;
   let (tweets, users) = params.post_fields()?;
   let after = params.cursor()?;
   let ranking = params.ranking.as_deref().unwrap_or("relevance");
   let ranking = types::Prefs::normalize_reply_sort(Some(ranking))
      .ok_or_else(|| Refusal::invalid("ranking must be relevance, recency or likes."))?;
   let sort = types::Prefs::reply_ranking_mode(ranking);
   let replies = super::status::reply_page(&state, id, after, sort).await?;
   Ok(posts_body(
      &state,
      reply_timeline(replies, focal, after),
      &tweets,
      &users,
      after,
   ))
}

/// Keep reply chains in display order, including nested replies. The page
/// cursor belongs to the list of chains, not to any "show more" within one.
fn reply_timeline(replies: PaginatedResult<Chain>, focal: i64, sent: Option<&str>) -> Timeline {
   // As on the status page, an empty continuation is terminal even if X
   // issued another bottom cursor. Page one can still have "show more".
   let exhausted = sent.is_some() && replies.content.is_empty();
   Timeline {
      bottom: replies.bottom.filter(|_| !exhausted),
      content: replies
         .content
         .into_iter()
         .map(|mut chain| {
            chain.content.retain(|post| post.id > 0 && post.id != focal);
            chain.content
         })
         .collect(),
      ..Timeline::default()
   }
}

async fn tweets(
   _: Pass,
   State(state): State<AppState>,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let (tweets, users) = params.post_fields()?;
   let ids = batch_ids(params.ids.as_deref())?;
   let posts = helpers::get_cached_tweets_batch(&state, &ids).await?;
   Ok(json_ok(&Page::new(
      posts
         .iter()
         .map(|tweet| post(tweet, &tweets, &users, false))
         .collect(),
      None,
      None,
   )))
}

async fn list_tweets(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let id = numeric_id(&id, "a list")?;
   let (tweets, users) = params.post_fields()?;
   let after = params.cursor()?;
   let key = store_keys::list_tweets(id, after);
   let good = GoodFor::Seconds(if after.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let timeline = state
      .store
      .fetch_answer(&key, None, good, || state.api.get_list_tweets(id, after))
      .await?;
   Ok(posts_body(&state, timeline, &tweets, &users, after))
}

#[derive(Debug, Default, Deserialize)]
struct ListSearchParams {
   q:      Option<String>,
   count:  Option<u32>,
   cursor: Option<String>,
}

/// Public list keyword search routed through Android's `SearchTimelineQuery`
/// (`timeline_type: "Lists"`) across suspended view accounts. Uses `Pass`
/// (no search-pass query quota consumed).
async fn list_search(
   _: Pass,
   State(state): State<AppState>,
   ApiQuery(params): ApiQuery<ListSearchParams>,
) -> Reply {
   let text = params.q.as_deref().unwrap_or("").trim();
   if text.is_empty() {
      return Err(Refusal::invalid("q is required."));
   }
   if text.chars().count() > MAX_QUERY {
      return Err(Refusal::invalid("q is longer than 512 characters."));
   }
   if text.bytes().any(|byte| byte.is_ascii_control()) {
      return Err(Refusal::invalid("q is not a usable query."));
   }
   let count = bounded_count(params.count, 20, 100)?;
   let after = cursor(params.cursor.as_deref())?;
   let result =
      helpers::get_cached_search_lists_count(&state, SearchSource::Live, text, after, count)
         .await?;
   let empty = result.page.content.is_empty();
   let next = result.page.bottom.filter(|_| !empty);
   Ok(json_ok(&Page::new(
      result.page.content.iter().map(list_row).collect(),
      next,
      after,
   )))
}

async fn list_by_id(_: Pass, State(state): State<AppState>, Segment(id): Segment) -> Reply {
   let id = numeric_id(&id, "a list")?;
   let key = store_keys::list_meta(id);
   let list = state
      .store
      .fetch_answer(&key, None, GoodFor::Seconds(FIRST_PAGE_FOR), || {
         state.api.get_list(id)
      })
      .await?;
   Ok(json_ok(&One {
      data: list_row(&list),
   }))
}

fn validate_slug(raw: &str) -> Checked<&str> {
   let slug = raw.trim();
   if (1..=100).contains(&slug.len())
      && slug
         .bytes()
         .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
   {
      Ok(slug)
   } else {
      Err(Refusal::invalid("slug is not a valid list slug."))
   }
}

async fn list_by_slug(
   _: Pass,
   State(state): State<AppState>,
   path: Result<Path<(String, String)>, axum::extract::rejection::PathRejection>,
) -> Reply {
   let Path((raw_user, raw_slug)) =
      path.map_err(|_| Refusal::invalid("That path is not usable."))?;
   let username = handle(&raw_user)?;
   let slug = validate_slug(&raw_slug)?;
   let key = store_keys::list_slug(username, slug);
   let list = state
      .store
      .fetch_answer(&key, None, GoodFor::Seconds(FIRST_PAGE_FOR), || {
         state.api.get_list_by_slug(username, slug)
      })
      .await?;
   Ok(json_ok(&One {
      data: list_row(&list),
   }))
}

async fn list_members(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let id = numeric_id(&id, "a list")?;
   let fields = params.account_fields()?;
   let after = params.cursor()?;
   let count = bounded_count(params.count, 20, 100)?;
   let key = store_keys::list_members_count(id, count, after);
   let good = GoodFor::Seconds(if after.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let found = state
      .store
      .fetch_answer(&key, None, good, || {
         state.api.get_list_members_count(id, after, count)
      })
      .await?;
   Ok(json_ok(&accounts_page(&state, found, &fields, after)))
}

async fn user_lists(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let name = handle(&username)?;
   let uid = helpers::user_id(&state, name).await?;
   serve_user_lists(&state, &uid, &params, false).await
}

async fn user_lists_by_id(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let uid = numeric_id(&id, "a user")?;
   serve_user_lists(&state, uid, &params, false).await
}

async fn list_memberships(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let name = handle(&username)?;
   let uid = helpers::user_id(&state, name).await?;
   serve_user_lists(&state, &uid, &params, true).await
}

async fn list_memberships_by_id(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let uid = numeric_id(&id, "a user")?;
   serve_user_lists(&state, uid, &params, true).await
}

async fn serve_user_lists(
   state: &AppState,
   user_id: &str,
   params: &PageParams,
   memberships: bool,
) -> Reply {
   let count = bounded_count(params.count, 20, 100)?;
   let after = params.cursor()?;
   let key = if memberships {
      store_keys::list_memberships(user_id, count, after)
   } else {
      store_keys::user_lists(user_id, count, after)
   };
   let good = GoodFor::Seconds(if after.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let found = state
      .store
      .fetch_answer(&key, helpers::numeric_owner(user_id), good, || async {
         if memberships {
            state
               .api
               .get_user_list_memberships(user_id, after, count)
               .await
         } else {
            state.api.get_user_lists(user_id, after, count).await
         }
      })
      .await?;
   let empty = found.content.is_empty();
   let next = accounts_cursor(found.bottom, usize::from(!empty));
   Ok(json_ok(&Page::new(
      found.content.iter().map(list_row).collect(),
      next,
      after,
   )))
}

async fn community_tweets(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let id = numeric_id(&id, "a community")?;
   let ranking = match params.ranking.as_deref().map(str::trim) {
      None | Some("" | "latest" | "recency") => "Recency",
      Some("top" | "relevance") => "Relevance",
      Some(_) => return Err(Refusal::invalid("ranking must be latest or top.")),
   };
   let (tweets, users) = params.post_fields()?;
   let after = params.cursor()?;
   let key = store_keys::community_tweets(id, ranking, after);
   let good = GoodFor::Seconds(if after.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let timeline = state
      .store
      .fetch_answer(&key, None, good, || {
         state.api.get_community_tweets(id, after, ranking)
      })
      .await?;
   Ok(posts_body(&state, timeline, &tweets, &users, after))
}

async fn retweeters(
   _: Pass,
   State(state): State<AppState>,
   Segment(id): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   let id = numeric_id(&id, "a post")?;
   let fields = params.account_fields()?;
   let after = params.cursor()?;
   let key = store_keys::reposters(id, after);
   let good = if after.is_some() {
      GoodFor::Seconds(LATER_PAGE_FOR)
   } else {
      helpers::numeric_owner(id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post)
   };
   let found = state
      .store
      .fetch_answer(&key, None, good, || state.api.get_retweeters(id, after))
      .await?;
   Ok(json_ok(&accounts_page(&state, found, &fields, after)))
}

async fn following(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   user_graph(&state, &username, &params, Graph::Following).await
}

async fn following_ids(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   user_graph(&state, &username, &params, Graph::Ids).await
}

async fn followers(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   user_graph(&state, &username, &params, Graph::Followers).await
}

async fn friends(
   _: Pass,
   State(state): State<AppState>,
   Segment(username): Segment,
   ApiQuery(params): ApiQuery<PageParams>,
) -> Reply {
   user_graph(&state, &username, &params, Graph::Friends).await
}

/// Which list of accounts around one account is wanted, and the X call
/// behind it.
#[derive(Clone, Copy)]
enum Graph {
   /// The web client's `Following` query.
   Following,
   /// `1.1/friends/ids`.
   Ids,
   /// `1.1/followers/list`.
   Followers,
   /// `1.1/friends/list`.
   Friends,
}

impl Graph {
   const fn label(self) -> &'static str {
      match self {
         Self::Following => "following",
         Self::Ids => "ids",
         Self::Followers => "followers",
         Self::Friends => "friends",
      }
   }

   /// The page size to ask X for. `Following` has no such parameter.
   fn count(self, raw: Option<u32>) -> Checked<u32> {
      match self {
         Self::Ids => bounded_count(raw, 5_000, 5_000),
         Self::Followers | Self::Friends => bounded_count(raw, 20, 200),
         Self::Following => Ok(20),
      }
   }

   /// Whether X answers 401 for this list when the account is protected.
   ///
   /// The 1.1 calls do, and a 401 is what takes one of this instance's
   /// accounts out of rotation for good. The client tells that refusal from a
   /// dead token by its body, but these calls do not lean on that alone: the
   /// profile is read before every page, so a protected account is refused
   /// here and X is never asked.
   const fn refuses_protected_with_401(self) -> bool {
      matches!(self, Self::Ids | Self::Followers | Self::Friends)
   }
}

async fn user_graph(state: &AppState, username: &str, params: &PageParams, kind: Graph) -> Reply {
   let fields = params.account_fields()?;
   let after = params.cursor()?;
   let count = kind.count(params.count)?;
   let later_page = after.is_some() && !kind.refuses_protected_with_401();
   let (_, user_id) = timeline_owner(state, username, later_page).await?;
   let key = store_keys::follow(kind.label(), &user_id, count, after);
   let owner = helpers::numeric_owner(&user_id);
   let good = GoodFor::Seconds(if after.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let found = match kind {
      Graph::Ids => {
         let (ids, next) = state
            .store
            .fetch_answer(&key, owner, good, || {
               state.api.friend_ids(&user_id, after, count)
            })
            .await?;
         return Ok(json_ok(&Page::new(ids, next, after)));
      },
      Graph::Following => {
         state
            .store
            .fetch_answer(&key, owner, good, || {
               state.api.get_following(&user_id, after)
            })
            .await?
      },
      Graph::Followers => {
         state
            .store
            .fetch_answer(&key, owner, good, || {
               state.api.followers_list(&user_id, after, count)
            })
            .await?
      },
      Graph::Friends => {
         state
            .store
            .fetch_answer(&key, owner, good, || {
               state.api.friends_list(&user_id, after, count)
            })
            .await?
      },
   };
   Ok(json_ok(&accounts_page(state, found, &fields, after)))
}

/// The handle in a `{username}` path and the numeric id X's calls are keyed
/// by.
///
/// A first page asks X for the profile, so a suspended or protected account
/// is refused by name instead of answering as an empty list. A later page
/// has passed that check already and only needs the id, which the directory
/// holds from that first call. Asking again spent a `UserByScreenName` on
/// every page of a walk through one account.
async fn timeline_owner<'a>(
   state: &AppState,
   raw: &'a str,
   later_page: bool,
) -> Checked<(&'a str, String)> {
   let name = handle(raw)?;
   if later_page {
      return Ok((name, helpers::user_id(state, name).await?));
   }
   let user = helpers::get_cached_user(state, name).await?;
   if user.id.is_empty() {
      return Err(Error::UserNotFound(name.to_owned()).into());
   }
   if user.suspended {
      return Err(Error::UserSuspended(user.username).into());
   }
   if user.protected {
      return Err(Error::ProtectedUser(user.username).into());
   }
   Ok((name, user.id))
}

/// A page of accounts.
fn accounts_page(
   state: &AppState,
   found: PaginatedResult<User>,
   fields: &UserFields,
   sent: Option<&str>,
) -> Page<Account> {
   for user in &found.content {
      helpers::remember_user_id(state, user);
   }
   let next = accounts_cursor(found.bottom, found.content.len());
   Page::new(
      found
         .content
         .iter()
         .map(|user| account(user, fields))
         .collect(),
      next,
      sent,
   )
}

/// The cursor after a page of `count` accounts, when it leads anywhere.
///
/// X ends these lists with a page of no accounts, or with a `0|…` cursor on
/// the last page that has some. Either one only leads to an empty page, so
/// it is left out and the client is not sent to fetch it.
fn accounts_cursor(next: Option<String>, count: usize) -> Option<String> {
   next.filter(|next| count > 0 && !next.starts_with("0|"))
}

/// A page of posts. An empty one keeps its cursor: X filters whole pages out
/// of a timeline that still has more behind them.
fn posts_body(
   state: &AppState,
   timeline: Timeline,
   tweets: &TweetFields,
   users: &UserFields,
   sent: Option<&str>,
) -> Response {
   let next = timeline.bottom.clone();
   let posts = flatten_posts(timeline);
   helpers::remember_tweets(state, &posts);
   json_ok(&Page::new(
      posts
         .iter()
         .map(|tweet| post(tweet, tweets, users, false))
         .collect(),
      next,
      sent,
   ))
}

fn bounded_count(raw: Option<u32>, default: u32, max: u32) -> Checked<u32> {
   let Some(count) = raw else {
      return Ok(default);
   };
   if (1..=max).contains(&count) {
      Ok(count)
   } else {
      Err(Refusal::invalid(format!("count must be from 1 to {max}.")))
   }
}

/// The `{id}` of a path, as the digits X's ids are. `what` names it in the
/// refusal, article included: "a list".
fn numeric_id<'a>(id: &'a str, what: &str) -> Checked<&'a str> {
   if (1..=19).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit()) {
      Ok(id)
   } else {
      Err(Refusal::invalid(format!("id is not {what} id.")))
   }
}

/// The post ids in `ids=`, each once and in the order given, written the way
/// X writes them so the answer can be matched back to the request.
fn batch_ids(raw: Option<&str>) -> Checked<Vec<String>> {
   let raw = raw.map(str::trim).unwrap_or_default();
   if raw.is_empty() {
      return Err(Refusal::invalid("ids is required."));
   }
   let mut ids = Vec::new();
   for part in raw.split(|ch: char| ch == ',' || ch.is_whitespace()) {
      if part.is_empty() {
         continue;
      }
      let id = numeric_id(part, "a post")
         .ok()
         .and_then(|digits| digits.parse::<i64>().ok())
         .filter(|id| *id > 0)
         .ok_or_else(|| Refusal::invalid("ids must be post ids."))?
         .to_string();
      if !ids.contains(&id) {
         ids.push(id);
      }
   }
   if ids.is_empty() || ids.len() > MAX_BATCH {
      return Err(Refusal::invalid(format!(
         "ids needs between 1 and {MAX_BATCH} post ids."
      )));
   }
   Ok(ids)
}

fn check_query(params: &SearchQuery) -> Checked<()> {
   let query = params.query.as_deref().unwrap_or("").trim();
   if query.chars().count() > MAX_QUERY {
      return Err(Refusal::invalid("q is longer than 512 characters."));
   }
   if query.bytes().any(|byte| byte.is_ascii_control()) {
      return Err(Refusal::invalid("q is not a usable query."));
   }
   for (name, value, limit) in [
      ("from", params.from.as_deref(), 200),
      ("filters", params.filters.as_deref(), MAX_LIST),
      ("exclude", params.exclude.as_deref(), MAX_LIST),
   ] {
      if value.is_some_and(|value| {
         value.len() > limit || value.bytes().any(|byte| byte.is_ascii_control())
      }) {
         return Err(Refusal::invalid(format!("{name} is not a usable filter.")));
      }
   }
   // These three are appended to the search as written, so anything but the
   // documented form would reach X as part of the query text. Sent empty,
   // they are left out, as the search form sends them.
   for (name, value) in [("since", &params.since), ("until", &params.until)] {
      if value
         .as_deref()
         .is_some_and(|date| !date.is_empty() && !is_date(date))
      {
         return Err(Refusal::invalid(format!("{name} must be YYYY-MM-DD.")));
      }
   }
   if params
      .min_faves
      .as_deref()
      .is_some_and(|count| count.len() > 12 || !count.bytes().all(|byte| byte.is_ascii_digit()))
   {
      return Err(Refusal::invalid("min_faves must be a whole number."));
   }
   Ok(())
}

/// `YYYY-MM-DD`, the form `since:` and `until:` take inside a query.
fn is_date(value: &str) -> bool {
   let bytes = value.as_bytes();
   bytes.len() == 10
      && bytes.iter().enumerate().all(|(index, byte)| {
         if matches!(index, 4 | 7) {
            *byte == b'-'
         } else {
            byte.is_ascii_digit()
         }
      })
}

/// The text a people or list search runs on. Those two take no filters.
fn search_text(params: &SearchQuery) -> Checked<&str> {
   let text = params.query.as_deref().unwrap_or("").trim();
   if text.is_empty() {
      return Err(Refusal::invalid("q is required."));
   }
   Ok(text)
}

/// The text a post search runs on: `q` passed through unchanged, plus any
/// explicit filter parameters.
fn post_search_text(params: &SearchQuery) -> Checked<String> {
   let built = params.api_query();
   if built.trim().is_empty() {
      return Err(Refusal::invalid("q is required."));
   }
   if built.chars().count() > MAX_QUERY.saturating_mul(2) {
      return Err(Refusal::invalid("That search is too long."));
   }
   Ok(built)
}

fn unknown_named_filter(params: &SearchQuery) -> Option<String> {
   for raw in [params.filters.as_deref(), params.exclude.as_deref()]
      .into_iter()
      .flatten()
   {
      for name in raw.split(|ch: char| ch == ',' || ch.is_whitespace()) {
         let name = name.trim();
         if !name.is_empty() && !types::VALID_FILTERS.contains(&name) {
            return Some(name.to_owned());
         }
      }
   }
   None
}

fn cursor(value: Option<&str>) -> Checked<Option<&str>> {
   let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
      return Ok(None);
   };
   if value.len() > MAX_CURSOR || value.bytes().any(|byte| byte.is_ascii_control()) {
      return Err(Refusal::invalid(
         "cursor is not a page token from a previous response.",
      ));
   }
   Ok(Some(value))
}

fn handle(raw: &str) -> Checked<&str> {
   let name = raw.trim().trim_start_matches('@');
   if (1..=15).contains(&name.len())
      && name
         .chars()
         .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
   {
      Ok(name)
   } else {
      Err(Refusal::invalid("username is not a valid X handle."))
   }
}

fn json_ok(body: &impl Serialize) -> Response {
   json_body(StatusCode::OK, body)
}

/// A JSON answer no cache may keep. It was produced for one pass, and the
/// same URL without that pass is a refusal.
fn json_body(status: StatusCode, body: &impl Serialize) -> Response {
   let bytes = serde_json::to_vec(body).unwrap_or_else(|_| {
      br#"{"errors":[{"code":"error","message":"Could not encode the response."}]}"#.to_vec()
   });
   json_bytes(status, bytes)
}

/// [`json_body`] for a body that is JSON already. It is sent as it is, under
/// the same headers.
fn json_bytes(status: StatusCode, body: impl IntoResponse) -> Response {
   let mut response = (status, body).into_response();
   let headers = response.headers_mut();
   headers.insert(
      header::CONTENT_TYPE,
      HeaderValue::from_static("application/json; charset=utf-8"),
   );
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

/// One result: `{ "data": … }`.
#[derive(Serialize)]
struct One<T> {
   data: T,
}

/// A page of results: `{ "data": [ … ], "meta": { … } }`.
#[derive(Serialize)]
struct Page<T> {
   data: Vec<T>,
   meta: Meta,
}

#[derive(Serialize)]
struct Meta {
   result_count: usize,
   #[serde(skip_serializing_if = "Option::is_none")]
   cursor:       Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   query:        Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   notice:       Option<&'static str>,
}

impl<T> Page<T> {
   fn search_response(&self) -> Response
   where
      T: Serialize,
   {
      admin_stats::search_result(json_ok(self), self.data.is_empty())
   }

   /// `next` is the cursor X returned and `sent` the one this request came
   /// with. A cursor that is empty, or that is the one just used, leads
   /// nowhere new, so the page is reported as the last.
   fn new(data: Vec<T>, next: Option<String>, sent: Option<&str>) -> Self {
      let cursor = next.filter(|next| !next.is_empty() && Some(next.as_str()) != sent);
      Self {
         meta: Meta {
            result_count: data.len(),
            cursor,
            query: None,
            notice: None,
         },
         data,
      }
   }

   /// Report the search text that was sent to X, filters applied.
   fn with_query(mut self, query: String) -> Self {
      self.meta.query = Some(query);
      self
   }

   /// Say why a search page is not a fresh, complete answer, when it is not.
   const fn with_notice(mut self, notice: Option<SearchNotice>) -> Self {
      self.meta.notice = match notice {
         Some(notice) => Some(notice.text()),
         None => None,
      };
      self
   }
}

fn flatten_posts(timeline: Timeline) -> Vec<Tweet> {
   let mut seen = std::collections::HashSet::new();
   let mut posts = Vec::new();
   for tweet in timeline.content.into_iter().flatten() {
      if tweet.id != 0 && !seen.insert(tweet.id) {
         continue;
      }
      posts.push(tweet);
   }
   posts
}

/// The names in a `tweet.fields` or `user.fields` parameter. `None` when it
/// was left out, which selects the endpoint's default.
fn field_names(raw: Option<&str>) -> Option<Vec<&str>> {
   let raw = raw.map(str::trim).filter(|value| !value.is_empty())?;
   Some(
      raw.split(',')
         .map(str::trim)
         .filter(|name| !name.is_empty())
         .collect(),
   )
}

#[derive(Clone, Copy)]
#[expect(clippy::struct_excessive_bools, reason = "one flag per response field")]
struct TweetFields {
   created_at: bool,
   lang:       bool,
   author:     bool,
   metrics:    bool,
   reply:      bool,
   media:      bool,
   quote:      bool,
   repost:     bool,
   sensitive:  bool,
   entities:   bool,
   card:       bool,
   poll:       bool,
   source:     bool,
   location:   bool,
   note:       bool,
   history:    bool,
   variants:   bool,
   labels:     bool,
}

impl TweetFields {
   const fn compact() -> Self {
      Self {
         created_at: true,
         lang:       true,
         author:     true,
         metrics:    true,
         reply:      true,
         media:      true,
         quote:      true,
         repost:     true,
         sensitive:  true,
         entities:   false,
         card:       false,
         poll:       false,
         source:     false,
         location:   false,
         note:       false,
         history:    false,
         variants:   false,
         labels:     false,
      }
   }

   const fn all() -> Self {
      Self {
         entities: true,
         card: true,
         poll: true,
         source: true,
         location: true,
         note: true,
         history: true,
         variants: true,
         labels: true,
         ..Self::compact()
      }
   }

   const fn none() -> Self {
      Self {
         created_at: false,
         lang:       false,
         author:     false,
         metrics:    false,
         reply:      false,
         media:      false,
         quote:      false,
         repost:     false,
         sensitive:  false,
         entities:   false,
         card:       false,
         poll:       false,
         source:     false,
         location:   false,
         note:       false,
         history:    false,
         variants:   false,
         labels:     false,
      }
   }

   fn parse(raw: Option<&str>) -> Checked<Self> {
      let Some(names) = field_names(raw) else {
         return Ok(Self::compact());
      };
      if names.contains(&"all") {
         if names.iter().any(|name| *name != "all") {
            return Err(Refusal::invalid(
               "tweet.fields all cannot be combined with other names.",
            ));
         }
         return Ok(Self::all());
      }
      let mut fields = Self::none();
      for name in names {
         if !fields.enable(name) && !matches!(name, "id" | "text") {
            return Err(Refusal::invalid(format!("Unknown tweet field \"{name}\".")));
         }
      }
      if fields.variants {
         fields.media = true;
      }
      Ok(fields)
   }

   fn enable(&mut self, token: &str) -> bool {
      let flag = match token {
         "created_at" => &mut self.created_at,
         "lang" => &mut self.lang,
         "author" => &mut self.author,
         "metrics" => &mut self.metrics,
         "reply" => &mut self.reply,
         "media" => &mut self.media,
         "quote" => &mut self.quote,
         "repost" => &mut self.repost,
         "sensitive" => &mut self.sensitive,
         "entities" => &mut self.entities,
         "card" => &mut self.card,
         "poll" => &mut self.poll,
         "source" => &mut self.source,
         "location" => &mut self.location,
         "note" => &mut self.note,
         "history" => &mut self.history,
         "variants" => &mut self.variants,
         "labels" => &mut self.labels,
         _ => return false,
      };
      *flag = true;
      true
   }

   fn nested(self) -> Self {
      Self {
         quote: false,
         entities: false,
         card: false,
         poll: false,
         source: false,
         location: false,
         note: false,
         history: false,
         variants: false,
         labels: false,
         ..self
      }
   }
}

#[derive(Clone, Copy)]
#[expect(clippy::struct_excessive_bools, reason = "one flag per profile field")]
struct UserFields {
   verified:  bool,
   avatar:    bool,
   banner:    bool,
   bio:       bool,
   location:  bool,
   website:   bool,
   followers: bool,
   following: bool,
   posts:     bool,
   likes:     bool,
   media:     bool,
   joined:    bool,
   pinned:    bool,
   protected: bool,
   suspended: bool,
}

impl UserFields {
   const fn stub() -> Self {
      Self {
         verified:  false,
         avatar:    false,
         banner:    false,
         bio:       false,
         location:  false,
         website:   false,
         followers: false,
         following: false,
         posts:     false,
         likes:     false,
         media:     false,
         joined:    false,
         pinned:    false,
         protected: false,
         suspended: false,
      }
   }

   const fn directory() -> Self {
      Self {
         verified: true,
         avatar: true,
         bio: true,
         location: true,
         website: true,
         followers: true,
         following: true,
         posts: true,
         protected: true,
         suspended: true,
         ..Self::stub()
      }
   }

   const fn full() -> Self {
      Self {
         verified:  true,
         avatar:    true,
         banner:    true,
         bio:       true,
         location:  true,
         website:   true,
         followers: true,
         following: true,
         posts:     true,
         likes:     true,
         media:     true,
         joined:    true,
         pinned:    true,
         protected: true,
         suspended: true,
      }
   }

   /// `default` is what the endpoint returns when `user.fields` is left out.
   /// Naming fields replaces it.
   fn parse(raw: Option<&str>, default: Self) -> Checked<Self> {
      let Some(names) = field_names(raw) else {
         return Ok(default);
      };
      if names.contains(&"all") {
         if names.iter().any(|name| *name != "all") {
            return Err(Refusal::invalid(
               "user.fields all cannot be combined with other names.",
            ));
         }
         return Ok(Self::full());
      }
      let mut fields = Self::stub();
      for name in names {
         if !fields.enable(name) && !matches!(name, "id" | "username" | "name") {
            return Err(Refusal::invalid(format!("Unknown user field \"{name}\".")));
         }
      }
      Ok(fields)
   }

   fn enable(&mut self, token: &str) -> bool {
      let flag = match token {
         "verified" => &mut self.verified,
         "avatar" => &mut self.avatar,
         "banner" => &mut self.banner,
         "bio" => &mut self.bio,
         "location" => &mut self.location,
         "website" => &mut self.website,
         "followers" => &mut self.followers,
         "following" => &mut self.following,
         "posts" => &mut self.posts,
         "likes" => &mut self.likes,
         "media" => &mut self.media,
         "joined" => &mut self.joined,
         "pinned" => &mut self.pinned,
         "protected" => &mut self.protected,
         "suspended" => &mut self.suspended,
         _ => return false,
      };
      *flag = true;
      true
   }
}

#[derive(Serialize)]
struct Account {
   id:              String,
   username:        String,
   #[serde(skip_serializing_if = "String::is_empty")]
   name:            String,
   #[serde(skip_serializing_if = "Option::is_none")]
   verified:        Option<&'static str>,
   #[serde(skip_serializing_if = "Option::is_none")]
   avatar_url:      Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   banner_url:      Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   bio:             Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   location:        Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   website:         Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   followers:       Option<i64>,
   #[serde(skip_serializing_if = "Option::is_none")]
   following:       Option<i64>,
   #[serde(skip_serializing_if = "Option::is_none")]
   posts:           Option<i64>,
   #[serde(skip_serializing_if = "Option::is_none")]
   likes:           Option<i64>,
   #[serde(skip_serializing_if = "Option::is_none")]
   media:           Option<i64>,
   #[serde(skip_serializing_if = "Option::is_none")]
   joined_at:       Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   pinned_tweet_id: Option<String>,
   #[serde(skip_serializing_if = "is_false")]
   protected:       bool,
   #[serde(skip_serializing_if = "is_false")]
   suspended:       bool,
}

/// A count, unless X's answer did not give it.
fn known(count: i64) -> Option<i64> {
   (count != UNKNOWN_COUNT).then_some(count)
}

fn account(user: &User, fields: &UserFields) -> Account {
   let verified = fields
      .verified
      .then(|| verified_label(user.verified_type))
      .flatten();
   Account {
      id: user.id.clone(),
      username: user.username.clone(),
      name: user.fullname.clone(),
      verified,
      avatar_url: fields.avatar.then(|| link(&user.user_pic)).flatten(),
      // An account with no banner image carries its profile colour there,
      // as `#1DA1F2`. That is not a URL.
      banner_url: fields
         .banner
         .then(|| link(&user.banner))
         .flatten()
         .filter(|url| !url.starts_with('#')),
      // As X sends it, like a post's text. It is not HTML, so nothing is
      // stripped from it: a bio may say `<3`.
      bio: fields.bio.then(|| nonempty(user.bio.trim())).flatten(),
      location: fields.location.then(|| nonempty(&user.location)).flatten(),
      website: fields.website.then(|| nonempty(&user.website)).flatten(),
      followers: fields.followers.then_some(user.followers),
      following: fields.following.then_some(user.following),
      // One X's answer left out is left out here too, and not called 0.
      posts: known(user.tweets).filter(|_| fields.posts),
      likes: known(user.likes).filter(|_| fields.likes),
      media: known(user.media).filter(|_| fields.media),
      joined_at: fields.joined.then(|| stamp(user.join_date)).flatten(),
      pinned_tweet_id: fields
         .pinned
         .then(|| snowflake(user.pinned_tweet))
         .flatten(),
      protected: fields.protected && user.protected,
      suspended: fields.suspended && user.suspended,
   }
}

#[derive(Serialize)]
struct Post {
   id:                    String,
   text:                  String,
   #[serde(skip_serializing_if = "Option::is_none")]
   created_at:            Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   lang:                  Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   author:                Option<Account>,
   #[serde(skip_serializing_if = "Option::is_none")]
   metrics:               Option<Metrics>,
   #[serde(skip_serializing_if = "Vec::is_empty")]
   reply_to:              Vec<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   in_reply_to_status_id: Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   conversation_id:       Option<String>,
   #[serde(skip_serializing_if = "is_false")]
   sensitive:             bool,
   #[serde(skip_serializing_if = "Option::is_none")]
   unavailable:           Option<String>,
   #[serde(skip_serializing_if = "is_false")]
   pinned:                bool,
   #[serde(skip_serializing_if = "Option::is_none")]
   reposted_by:           Option<Account>,
   #[serde(skip_serializing_if = "Option::is_none")]
   repost_id:             Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   reposted_at:           Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   quote:                 Option<Box<Post>>,
   #[serde(skip_serializing_if = "Vec::is_empty")]
   media:                 Vec<Media>,
   #[serde(skip_serializing_if = "Vec::is_empty")]
   entities:              Vec<Ent>,
   #[serde(skip_serializing_if = "Option::is_none")]
   card:                  Option<LinkCard>,
   #[serde(skip_serializing_if = "Option::is_none")]
   poll:                  Option<PollOut>,
   #[serde(skip_serializing_if = "Option::is_none")]
   source:                Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   location:              Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   note:                  Option<String>,
   #[serde(skip_serializing_if = "Vec::is_empty")]
   history:               Vec<String>,
   #[serde(skip_serializing_if = "is_false")]
   paid_promotion:        bool,
   #[serde(skip_serializing_if = "is_false")]
   ai_generated:          bool,
}

fn post(tweet: &Tweet, fields: &TweetFields, users: &UserFields, nested: bool) -> Post {
   let fields = if nested { fields.nested() } else { *fields };
   let (shown, wrapper) = tweet
      .retweet
      .as_deref()
      .filter(|inner| inner.id != 0 || !inner.text.is_empty())
      .map_or((tweet, None), |inner| (inner, Some(tweet)));
   let repost = fields.repost.then_some(wrapper).flatten();
   Post {
      id:                    snowflake(shown.id).unwrap_or_else(|| "0".to_owned()),
      text:                  shown.text.clone(),
      created_at:            fields.created_at.then(|| stamp(shown.time)).flatten(),
      lang:                  fields.lang.then(|| nonempty(&shown.lang)).flatten(),
      author:                fields.author.then(|| account(&shown.user, users)),
      metrics:               fields.metrics.then(|| metrics(shown)).flatten(),
      reply_to:              fields
         .reply
         .then(|| shown.reply.clone())
         .unwrap_or_default(),
      in_reply_to_status_id: fields.reply.then(|| snowflake(shown.reply_id)).flatten(),
      conversation_id:       fields.reply.then(|| conversation(shown)).flatten(),
      sensitive:             fields.sensitive && shown.sensitive,
      unavailable:           (!shown.available).then(|| {
         if shown.tombstone.is_empty() {
            "unavailable".to_owned()
         } else {
            shown.tombstone.clone()
         }
      }),
      pinned:                shown.pinned,
      reposted_by:           repost
         .filter(|wrapper| !wrapper.user.username.is_empty())
         .map(|wrapper| account(&wrapper.user, users)),
      repost_id:             repost
         .filter(|wrapper| wrapper.id != 0 && wrapper.id != shown.id)
         .and_then(|wrapper| snowflake(wrapper.id)),
      reposted_at:           repost.and_then(|wrapper| stamp(wrapper.time)),
      quote:                 fields
         .quote
         .then(|| {
            shown
               .quote
               .as_deref()
               .filter(|quote| quote.id != 0 || !quote.text.is_empty())
               .map(|quote| Box::new(post(quote, &fields, users, true)))
         })
         .flatten(),
      media:                 fields
         .media
         .then(|| media_of(shown, fields.variants))
         .unwrap_or_default(),
      entities:              fields
         .entities
         .then(|| shown.entities.iter().map(ent).collect())
         .unwrap_or_default(),
      card:                  fields
         .card
         .then(|| shown.card.as_ref().and_then(card_of))
         .flatten(),
      poll:                  fields
         .poll
         .then(|| shown.poll.as_ref().and_then(poll_of))
         .flatten(),
      source:                fields.source.then(|| nonempty(&shown.source)).flatten(),
      location:              fields.location.then(|| nonempty(&shown.location)).flatten(),
      note:                  fields
         .note
         .then(|| shown.note.as_ref().and_then(|note| nonempty(&note.text)))
         .flatten(),
      history:               fields
         .history
         .then(|| history_of(shown))
         .unwrap_or_default(),
      paid_promotion:        fields.labels && shown.paid_promotion,
      ai_generated:          fields.labels && shown.ai_generated,
   }
}

/// The post that started this one's conversation: its own id when it is not a
/// reply. A reply that names itself came from an embed preview, which does
/// not say where the conversation began.
fn conversation(tweet: &Tweet) -> Option<String> {
   let unknown = tweet.reply_id != 0 && tweet.thread_id == tweet.id;
   (!unknown).then(|| snowflake(tweet.thread_id)).flatten()
}

#[derive(Serialize)]
struct Metrics {
   /// Sent even at zero, unlike the counts below. A client that picks threads
   /// to watch has to tell a post with no replies from a missing count.
   #[serde(skip_serializing_if = "Option::is_none")]
   replies:   Option<i64>,
   #[serde(skip_serializing_if = "zero_i64")]
   reposts:   i64,
   #[serde(skip_serializing_if = "zero_i64")]
   likes:     i64,
   #[serde(skip_serializing_if = "zero_i64")]
   bookmarks: i64,
   #[serde(skip_serializing_if = "zero_i64")]
   quotes:    i64,
   #[serde(skip_serializing_if = "zero_i64")]
   views:     i64,
}

fn metrics(tweet: &Tweet) -> Option<Metrics> {
   let stats = &tweet.stats;
   // A placeholder for a post X did not return has no counts, and an embed
   // preview can lack them. Zero says nothing about either.
   let counted = tweet.available && !tweet.syndicated;
   let metrics = Metrics {
      replies:   (counted || stats.replies != 0).then_some(stats.replies),
      reposts:   stats.retweets,
      likes:     stats.likes,
      bookmarks: stats.bookmarks,
      quotes:    stats.quotes,
      views:     stats.views,
   };
   (metrics.replies.is_some()
      || metrics.reposts != 0
      || metrics.likes != 0
      || metrics.bookmarks != 0
      || metrics.quotes != 0
      || metrics.views != 0)
      .then_some(metrics)
}

#[derive(Serialize)]
struct Media {
   #[serde(rename = "type")]
   kind:        &'static str,
   url:         String,
   #[serde(skip_serializing_if = "Option::is_none")]
   preview_url: Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   width:       Option<i32>,
   #[serde(skip_serializing_if = "Option::is_none")]
   height:      Option<i32>,
   #[serde(skip_serializing_if = "String::is_empty")]
   alt:         String,
   #[serde(skip_serializing_if = "Option::is_none")]
   duration_ms: Option<i32>,
   #[serde(skip_serializing_if = "Vec::is_empty")]
   variants:    Vec<Stream>,
}

#[derive(Serialize)]
struct Stream {
   content_type: &'static str,
   url:          String,
   #[serde(skip_serializing_if = "zero_i32")]
   bitrate:      i32,
   #[serde(skip_serializing_if = "zero_i32")]
   height:       i32,
}

fn media_of(tweet: &Tweet, variants: bool) -> Vec<Media> {
   let mut media = Vec::new();
   for photo in &tweet.photos {
      let Some(url) = link(&photo.url) else {
         continue;
      };
      media.push(Media {
         kind: "photo",
         url,
         preview_url: None,
         width: positive(photo.width),
         height: positive(photo.height),
         alt: photo.alt_text.clone(),
         duration_ms: None,
         variants: Vec::new(),
      });
   }
   for gif in &tweet.gifs {
      let Some(url) = link(&gif.url) else {
         continue;
      };
      media.push(Media {
         kind: "gif",
         url,
         preview_url: link(&gif.thumb),
         width: positive(gif.width),
         height: positive(gif.height),
         alt: gif.alt_text.clone(),
         duration_ms: None,
         variants: Vec::new(),
      });
   }
   if let Some(video) = tweet.video.as_ref() {
      media.extend(video_media(video, variants));
   }
   for video in &tweet.additional_videos {
      media.extend(video_media(video, variants));
   }
   media
}

fn video_media(video: &Video, variants: bool) -> Option<Media> {
   let url = video
      .best_mp4_url()
      .and_then(link)
      .or_else(|| link(&video.url))?;
   let (width, height) = video_size(video);
   Some(Media {
      kind: "video",
      url,
      preview_url: link(&video.thumb),
      width,
      height,
      alt: String::new(),
      duration_ms: positive(video.duration_ms),
      variants: variants
         .then(|| {
            video
               .variants
               .iter()
               .filter_map(|variant| {
                  let url = link(&variant.url)?;
                  Some(Stream {
                     content_type: match variant.content_type {
                        VideoType::Mp4 => "video/mp4",
                        VideoType::M3u8 => "application/x-mpegURL",
                     },
                     url,
                     bitrate: variant.bitrate,
                     height: variant.resolution,
                  })
               })
               .collect()
         })
         .unwrap_or_default(),
   })
}

/// The size the video's own URL states, else the height of its best MP4.
/// Never a guess: a missing dimension is left out.
fn video_size(video: &Video) -> (Option<i32>, Option<i32>) {
   let url = video.best_mp4_url().unwrap_or(video.url.as_str());
   if let Some((width, height)) = Video::dimensions_from_url(url) {
      return (Some(width), Some(height));
   }
   video
      .variants
      .iter()
      .filter(|variant| matches!(variant.content_type, VideoType::Mp4))
      .max_by_key(|variant| variant.resolution)
      .and_then(|variant| positive(variant.resolution))
      .map_or((None, None), |height| (None, Some(height)))
}

#[derive(Serialize)]
struct Ent {
   #[serde(rename = "type")]
   kind:  &'static str,
   start: usize,
   end:   usize,
   #[serde(skip_serializing_if = "String::is_empty")]
   text:  String,
   #[serde(skip_serializing_if = "String::is_empty")]
   url:   String,
}

fn ent(entity: &crate::types::Entity) -> Ent {
   Ent {
      kind:  match entity.kind {
         EntityKind::Url => "url",
         EntityKind::Mention => "mention",
         EntityKind::Hashtag => "hashtag",
         EntityKind::Symbol => "symbol",
      },
      start: entity.indices.0,
      end:   entity.indices.1,
      text:  entity.display.clone(),
      url:   entity.url.clone(),
   }
}

#[derive(Serialize)]
struct LinkCard {
   #[serde(rename = "type")]
   kind:        &'static str,
   #[serde(skip_serializing_if = "String::is_empty")]
   url:         String,
   #[serde(skip_serializing_if = "String::is_empty")]
   title:       String,
   #[serde(skip_serializing_if = "String::is_empty")]
   description: String,
   #[serde(skip_serializing_if = "Option::is_none")]
   image:       Option<String>,
}

fn card_of(card: &Card) -> Option<LinkCard> {
   let url = if card.url.is_empty() {
      card.dest.clone()
   } else {
      card.url.clone()
   };
   let image = link(&card.image);
   if url.is_empty() && card.title.is_empty() && card.text.is_empty() && image.is_none() {
      return None;
   }
   Some(LinkCard {
      kind: card_kind(card.kind),
      url,
      title: card.title.clone(),
      description: card.text.clone(),
      image,
   })
}

fn card_kind(kind: CardKind) -> &'static str {
   match kind {
      CardKind::Summary => "summary",
      CardKind::SummaryLarge => "summary_large_image",
      CardKind::Player => "player",
      CardKind::Article => "article",
      CardKind::Amplify => "amplify",
      CardKind::Broadcast | CardKind::Periscope | CardKind::Audiospace => "broadcast",
      _ => "link",
   }
}

#[derive(Serialize)]
struct PollOut {
   options: Vec<Choice>,
   votes:   i64,
   #[serde(skip_serializing_if = "Option::is_none")]
   ends_at: Option<String>,
}

#[derive(Serialize)]
struct Choice {
   label: String,
   votes: i64,
}

fn poll_of(poll: &Poll) -> Option<PollOut> {
   if poll.options.is_empty() {
      return None;
   }
   Some(PollOut {
      options: poll
         .options
         .iter()
         .enumerate()
         .map(|(index, label)| {
            Choice {
               label: label.clone(),
               votes: poll.values.get(index).copied().unwrap_or(0),
            }
         })
         .collect(),
      votes:   poll.votes,
      ends_at: stamp(poll.end_time),
   })
}

#[derive(Serialize)]
struct ListOwnerRow<'a> {
   user_id:         &'a str,
   username:        &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   name:            &'a str,
   #[serde(skip_serializing_if = "Option::is_none")]
   verified:        Option<bool>,
   #[serde(skip_serializing_if = "Option::is_none")]
   verified_type:   Option<&'static str>,
   #[serde(skip_serializing_if = "Option::is_none")]
   followers_count: Option<i64>,
}

#[derive(Serialize)]
struct ListRow<'a> {
   id:               &'a str,
   list_id:          &'a str,
   name:             &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   description:      &'a str,
   #[serde(skip_serializing_if = "empty_ref")]
   username:         &'a str,
   #[serde(skip_serializing_if = "zero_i32")]
   members:          i32,
   #[serde(skip_serializing_if = "zero_i32")]
   subscribers:      i32,
   member_count:     i32,
   subscriber_count: i32,
   #[serde(skip_serializing_if = "Option::is_none")]
   created_at:       Option<String>,
   #[serde(skip_serializing_if = "Option::is_none")]
   is_private:       Option<bool>,
   #[serde(skip_serializing_if = "Option::is_none")]
   owner:            Option<ListOwnerRow<'a>>,
}

fn list_row(list: &List) -> ListRow<'_> {
   let created_at = list
      .created_at
      .and_then(|ms| time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok())
      .and_then(|dt| stamp(Some(dt)));
   let owner = (!list.user_id.is_empty() || !list.username.is_empty()).then(|| {
      let verified_type = list.owner_verified.and_then(verified_label);
      let verified = list.owner_verified.map(|v| v != VerifiedType::None);
      ListOwnerRow {
         user_id: &list.user_id,
         username: &list.username,
         name: &list.owner_name,
         verified,
         verified_type,
         followers_count: list.owner_followers,
      }
   });
   ListRow {
      id: &list.id,
      list_id: &list.id,
      name: &list.name,
      description: &list.description,
      username: &list.username,
      members: list.members,
      subscribers: list.subscribers,
      member_count: list.members,
      subscriber_count: list.subscribers,
      created_at,
      is_private: list.is_private,
      owner,
   }
}

fn history_of(tweet: &Tweet) -> Vec<String> {
   let ids = tweet
      .history
      .iter()
      .copied()
      .filter(|id| *id != 0)
      .map(|id| id.to_string())
      .collect::<Vec<_>>();
   if ids.len() <= 1 { Vec::new() } else { ids }
}

fn snowflake(id: i64) -> Option<String> {
   (id != 0).then(|| id.to_string())
}

fn stamp(time: Option<time::OffsetDateTime>) -> Option<String> {
   time.and_then(|time| {
      time
         .format(&time::format_description::well_known::Rfc3339)
         .ok()
   })
}

fn link(url: &str) -> Option<String> {
   let url = direct_media_url(url);
   (!url.is_empty()).then_some(url)
}

fn nonempty(value: &str) -> Option<String> {
   (!value.is_empty()).then(|| value.to_owned())
}

fn positive(value: i32) -> Option<i32> {
   (value > 0).then_some(value)
}

fn verified_label(kind: VerifiedType) -> Option<&'static str> {
   match kind {
      VerifiedType::None => None,
      VerifiedType::Blue => Some("blue"),
      VerifiedType::Business => Some("business"),
      VerifiedType::Government => Some("government"),
   }
}

fn empty_ref(value: &&str) -> bool {
   value.is_empty()
}

fn is_false(value: &bool) -> bool {
   !*value
}

fn zero_i64(value: &i64) -> bool {
   *value == 0
}

fn zero_i32(value: &i32) -> bool {
   *value == 0
}

#[cfg(test)]
mod tests {
   use axum::{
      body::Body,
      http::Request,
   };
   use http_body_util::BodyExt as _;
   use serde_json::json;
   use tower::ServiceExt as _;

   use super::*;
   use crate::{
      api::{
         methods::RawBody,
         timeline_posts,
      },
      types::{
         Photo,
         TweetStats,
         VideoVariant,
      },
   };

   fn user(username: &str) -> User {
      User {
         id: "7".into(),
         username: username.into(),
         fullname: "Full".into(),
         ..User::default()
      }
   }

   #[test]
   fn ids_stay_strings_and_empty_fields_are_left_out() {
      let tweet = Tweet {
         id: 9_007_199_254_740_993,
         text: "hello".into(),
         available: true,
         user: user("ada"),
         stats: TweetStats {
            likes: 3,
            ..TweetStats::default()
         },
         photos: vec![Photo {
            url: "/media/cat.jpg".into(),
            alt_text: "cat".into(),
            width: 10,
            height: 20,
            ..Photo::default()
         }],
         ..Tweet::default()
      };
      let value = serde_json::to_value(post(
         &tweet,
         &TweetFields::compact(),
         &UserFields::stub(),
         false,
      ))
      .unwrap();
      assert_eq!(value["id"], "9007199254740993");
      assert_eq!(value["author"]["username"], "ada");
      assert!(value.get("bio").is_none());
      assert!(value["author"].get("avatar_url").is_none());
      assert_eq!(value["metrics"]["likes"], 3);
      assert_eq!(value["metrics"]["replies"], 0);
      assert!(value["metrics"].get("bookmarks").is_none());
      assert_eq!(value["media"][0]["type"], "photo");
      assert_eq!(
         value["media"][0]["url"],
         "https://pbs.twimg.com/media/cat.jpg"
      );
      assert!(value.get("card").is_none());
      assert!(value.get("quote").is_none());
   }

   #[test]
   fn a_reply_count_is_sent_at_zero_and_never_guessed() {
      let counts = |available, syndicated, stats| {
         serde_json::to_value(metrics(&Tweet {
            available,
            stats,
            syndicated,
            ..Tweet::default()
         }))
         .unwrap()
      };
      let bookmarked = TweetStats {
         bookmarks: 110,
         ..TweetStats::default()
      };
      // A post X returned: its zero is a count.
      assert_eq!(
         counts(true, false, TweetStats::default()),
         json!({"replies": 0})
      );
      assert_eq!(
         counts(true, false, bookmarked.clone()),
         json!({"replies": 0, "bookmarks": 110})
      );
      // A placeholder or an embed preview: a zero there is a missing count.
      assert!(counts(false, false, TweetStats::default()).is_null());
      assert!(counts(true, true, TweetStats::default()).is_null());
      assert_eq!(counts(true, true, bookmarked), json!({"bookmarks": 110}));
      let answered = TweetStats {
         replies: 3,
         ..TweetStats::default()
      };
      assert_eq!(counts(true, true, answered), json!({"replies": 3}));
   }

   /// A search page as X sends it: a long post with no replies, then a reply
   /// that quotes a post and carries a photo and a link.
   #[test]
   fn search_posts_carry_every_field_a_reply_watcher_reads() {
      let author = |id: &str, name: &str| {
         json!({"user_results": {"result": {
            "__typename": "User", "rest_id": id, "core": {"screen_name": name, "name": name}
         }}})
      };
      let long = "football ".repeat(60).trim_end().to_owned();
      let opener = json!({
         "__typename": "Tweet",
         "rest_id": "9007199254740993",
         "core": author("12", "jack"),
         "note_tweet": {"note_tweet_results": {"result": {"text": long}}},
         "legacy": {
            "id_str": "9007199254740993",
            "conversation_id_str": "9007199254740993",
            "created_at": "Mon Dec 21 15:57:38 +0000 2026",
            "full_text": "football football…",
            "lang": "en",
            "reply_count": 0
         }
      });
      let quoted = json!({
         "__typename": "Tweet",
         "rest_id": "20",
         "core": author("12", "jack"),
         "legacy": {
            "id_str": "20",
            "conversation_id_str": "20",
            "full_text": "just setting up my twttr",
            "reply_count": 0
         }
      });
      let card = json!({"legacy": {
         "name": "summary",
         "url": "https://t.co/link",
         "binding_values": [{"key": "title", "value": {"string_value": "Scores"}}]
      }});
      let answer = json!({
         "__typename": "Tweet",
         "rest_id": "9007199254740995",
         "core": author("13", "ada"),
         "card": card,
         "quoted_status_result": {"result": quoted},
         "legacy": {
            "id_str": "9007199254740995",
            "conversation_id_str": "9007199254740990",
            "in_reply_to_status_id_str": "9007199254740993",
            "in_reply_to_screen_name": "jack",
            "created_at": "Mon Dec 21 15:58:00 +0000 2026",
            "full_text": "final score https://t.co/link https://t.co/photo",
            "lang": "en",
            "reply_count": 104,
            "entities": {"urls": [{
               "url": "https://t.co/link",
               "expanded_url": "https://example.com/scores",
               "indices": [12, 29]
            }]},
            "extended_entities": {"media": [{
               "type": "photo",
               "url": "https://t.co/photo",
               "media_url_https": "https://pbs.twimg.com/media/score.jpg",
               "original_info": {"width": 10, "height": 20}
            }]}
         }
      });
      let entry = |id: &str, result: &serde_json::Value| {
         json!({"entryId": format!("tweet-{id}"), "content": {"itemContent": {
            "itemType": "TimelineTweet", "tweet_results": {"result": result}
         }}})
      };
      let entries = [
         entry("9007199254740993", &opener),
         entry("9007199254740995", &answer),
         json!({"entryId": "cursor-bottom-0", "content": {
            "cursorType": "Bottom", "value": "NEXT"
         }}),
      ];
      let timeline = json!({"instructions": [{"type": "TimelineAddEntries", "entries": entries}]});
      let page = timeline_posts(&json!({
         "search_by_raw_query": {"search_timeline": {"timeline": timeline}}
      }));
      let read = |fields: Option<&str>| {
         let fields = TweetFields::parse(fields).unwrap();
         let posts = page
            .tweets
            .iter()
            .map(|tweet| post(tweet, &fields, &UserFields::stub(), false))
            .collect();
         serde_json::to_value(Page::new(posts, page.bottom.clone(), None)).unwrap()
      };

      let body = read(None);
      assert_eq!(body["meta"], json!({"result_count": 2, "cursor": "NEXT"}));
      assert_eq!(
         body["data"][0],
         json!({
            "id": "9007199254740993",
            "text": long,
            "created_at": "2026-12-21T15:57:38Z",
            "lang": "en",
            "author": {"id": "12", "username": "jack", "name": "jack"},
            "metrics": {"replies": 0},
            "conversation_id": "9007199254740993"
         })
      );
      let reply = &body["data"][1];
      assert_eq!(reply["metrics"]["replies"], 104);
      assert_eq!(reply["in_reply_to_status_id"], "9007199254740993");
      assert_eq!(reply["conversation_id"], "9007199254740990");
      assert_eq!(
         reply["media"][0]["url"],
         "https://pbs.twimg.com/media/score.jpg"
      );
      assert_eq!(reply["quote"]["id"], "20");
      assert_eq!(reply["quote"]["metrics"]["replies"], 0);
      assert!(reply.get("entities").is_none() && reply.get("card").is_none());

      // Naming fields replaces the default, so metrics is named again here.
      let asked = &read(Some("metrics,entities,card"))["data"][1];
      assert_eq!(asked["metrics"]["replies"], 104);
      assert_eq!(asked["entities"][0]["url"], "https://example.com/scores");
      assert_eq!(asked["card"]["title"], "Scores");
      assert_eq!(asked["card"]["url"], "https://example.com/scores");
   }

   #[test]
   fn a_conversation_is_named_unless_it_is_unknown() {
      let started_by = |id, thread_id, reply_id| {
         conversation(&Tweet {
            id,
            thread_id,
            reply_id,
            ..Tweet::default()
         })
      };
      assert_eq!(started_by(20, 20, 0).as_deref(), Some("20"));
      assert_eq!(started_by(22, 20, 21).as_deref(), Some("20"));
      // An embed preview names every reply as its own conversation.
      assert_eq!(started_by(22, 22, 21), None);
      // A placeholder for a post X did not return.
      assert_eq!(started_by(0, 0, 0), None);
   }

   #[test]
   fn a_repost_is_the_original_plus_who_reposted_it() {
      let mut bob = user("bob");
      bob.verified_type = VerifiedType::Blue;
      let mut ann = user("ann");
      ann.verified_type = VerifiedType::Business;
      let original = Tweet {
         id: 9,
         text: "hello".into(),
         time: Some(time::OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap()),
         user: bob,
         ..Tweet::default()
      };
      let wrapper = Tweet {
         id: 8,
         time: Some(time::OffsetDateTime::from_unix_timestamp(1_750_000_000).unwrap()),
         user: ann,
         retweet: Some(Box::new(original.clone())),
         ..Tweet::default()
      };
      let verified = UserFields::parse(Some("verified"), UserFields::stub()).unwrap();
      let value = serde_json::to_value(post(
         &wrapper,
         &TweetFields::compact(),
         &verified,
         false,
      ))
      .unwrap();
      assert_eq!(value["id"], "9");
      assert_eq!(value["text"], "hello");
      assert_eq!(value["created_at"], "2023-11-14T22:13:20Z");
      assert_eq!(value["author"]["username"], "bob");
      assert_eq!(value["author"]["verified"], "blue");
      assert_eq!(value["reposted_by"]["username"], "ann");
      assert_eq!(value["reposted_by"]["verified"], "business");
      assert_eq!(value["repost_id"], "8");
      assert_eq!(value["reposted_at"], "2025-06-15T15:06:40Z");

      // Selecting repost alone includes all three repost fields without created_at.
      let repost_only = serde_json::to_value(post(
         &wrapper,
         &TweetFields::parse(Some("repost")).unwrap(),
         &UserFields::stub(),
         false,
      ))
      .unwrap();
      assert!(repost_only.get("created_at").is_none());
      assert_eq!(repost_only["reposted_by"]["username"], "ann");
      assert_eq!(repost_only["repost_id"], "8");
      assert_eq!(repost_only["reposted_at"], "2025-06-15T15:06:40Z");

      // Omitting repost drops all three repost fields.
      let without_repost = serde_json::to_value(post(
         &wrapper,
         &TweetFields::parse(Some("created_at,author")).unwrap(),
         &UserFields::stub(),
         false,
      ))
      .unwrap();
      assert!(without_repost.get("reposted_by").is_none());
      assert!(without_repost.get("repost_id").is_none());
      assert!(without_repost.get("reposted_at").is_none());

      // A non-repost never emits repost fields.
      let plain = serde_json::to_value(post(
         &original,
         &TweetFields::compact(),
         &UserFields::stub(),
         false,
      ))
      .unwrap();
      assert!(plain.get("reposted_by").is_none());
      assert!(plain.get("repost_id").is_none());
      assert!(plain.get("reposted_at").is_none());
   }

   #[test]
   fn a_quote_does_not_include_its_own_quote() {
      let inner = Tweet {
         id: 3,
         text: "inner".into(),
         ..Tweet::default()
      };
      let mid = Tweet {
         id: 2,
         text: "mid".into(),
         quote: Some(Box::new(inner)),
         ..Tweet::default()
      };
      let outer = Tweet {
         id: 1,
         text: "outer".into(),
         quote: Some(Box::new(mid)),
         ..Tweet::default()
      };
      let value = serde_json::to_value(post(
         &outer,
         &TweetFields::compact(),
         &UserFields::stub(),
         false,
      ))
      .unwrap();
      assert_eq!(value["quote"]["text"], "mid");
      assert!(value["quote"].get("quote").is_none());
   }

   #[test]
   fn naming_fields_replaces_the_default() {
      assert!(TweetFields::parse(None).unwrap().created_at);
      assert!(!TweetFields::parse(Some("source")).unwrap().created_at);
      assert!(TweetFields::parse(Some("source")).unwrap().source);
      assert!(TweetFields::parse(Some("variants")).unwrap().media);
      assert!(TweetFields::parse(Some("all")).unwrap().card);
      assert!(TweetFields::parse(Some("nope")).is_err());
      assert!(
         UserFields::parse(Some("avatar"), UserFields::stub())
            .unwrap()
            .avatar
      );
      assert!(UserFields::parse(Some("nope"), UserFields::stub()).is_err());
   }

   #[test]
   fn video_variants_are_opt_in() {
      let tweet = Tweet {
         id: 1,
         text: "clip".into(),
         video: Some(Video {
            url: "https://video.twimg.com/video.mp4".into(),
            variants: vec![VideoVariant {
               content_type: VideoType::Mp4,
               url:          "https://video.twimg.com/vid/1280x720/clip.mp4".into(),
               bitrate:      1,
               resolution:   720,
            }],
            ..Video::default()
         }),
         ..Tweet::default()
      };
      let compact = serde_json::to_value(post(
         &tweet,
         &TweetFields::compact(),
         &UserFields::stub(),
         false,
      ))
      .unwrap();
      assert!(compact["media"][0].get("variants").is_none());
      assert_eq!(compact["media"][0]["width"], 1280);
      let full = serde_json::to_value(post(
         &tweet,
         &TweetFields::parse(Some("media,variants")).unwrap(),
         &UserFields::stub(),
         false,
      ))
      .unwrap();
      assert_eq!(full["media"][0]["variants"][0]["height"], 720);
   }

   #[test]
   fn unknown_filter_names_are_reported() {
      let params = SearchQuery {
         filters: Some("images,not-real".into()),
         ..SearchQuery::default()
      };
      assert_eq!(unknown_named_filter(&params).as_deref(), Some("not-real"));
      let ok = SearchQuery {
         filters: Some("images,links".into()),
         exclude: Some("replies".into()),
         ..SearchQuery::default()
      };
      assert!(unknown_named_filter(&ok).is_none());
   }

   #[test]
   fn search_dates_and_counts_are_checked_before_they_reach_x() {
      let usable = SearchQuery {
         since: Some("2024-01-05".into()),
         until: Some(String::new()),
         min_faves: Some("10".into()),
         ..SearchQuery::default()
      };
      assert!(check_query(&usable).is_ok());
      for unusable in [
         SearchQuery {
            since: Some("2024-1-5".into()),
            ..SearchQuery::default()
         },
         SearchQuery {
            until: Some("2024-01-05 OR from:x".into()),
            ..SearchQuery::default()
         },
         SearchQuery {
            min_faves: Some("ten".into()),
            ..SearchQuery::default()
         },
      ] {
         assert!(check_query(&unusable).is_err());
      }
   }

   #[test]
   fn a_batch_names_each_post_once_the_way_x_writes_it() {
      assert_eq!(batch_ids(Some("20, 21,20\n0022")).unwrap(), [
         "20", "21", "22"
      ]);
      for unusable in [None, Some(" "), Some("20,abc"), Some("0")] {
         assert!(batch_ids(unusable).is_err(), "{unusable:?}");
      }
      let too_many = (1..=MAX_BATCH + 1)
         .map(|id| id.to_string())
         .collect::<Vec<_>>()
         .join(",");
      assert!(batch_ids(Some(&too_many)).is_err());
   }

   #[test]
   fn a_post_names_its_author_and_a_list_of_accounts_describes_them() {
      let params = PageParams::default();
      let (_, author) = params.post_fields().unwrap();
      assert!(!author.avatar && !author.bio && !author.followers);
      let listed = params.account_fields().unwrap();
      assert!(listed.avatar && listed.bio && listed.followers);

      let asked = PageParams {
         user_fields: Some("verified".into()),
         ..PageParams::default()
      };
      assert!(asked.post_fields().unwrap().1.verified);
      assert!(!asked.account_fields().unwrap().bio);
   }

   #[test]
   fn a_banner_colour_is_not_a_url_and_a_bio_is_left_as_written() {
      let mut ada = user("ada");
      ada.banner = "#1DA1F2".into();
      ada.bio = " I <3 rust > sleep ".into();
      let value = serde_json::to_value(account(&ada, &UserFields::full())).unwrap();
      assert!(value.get("banner_url").is_none());
      assert_eq!(value["bio"], "I <3 rust > sleep");

      ada.banner = "https://pbs.twimg.com/profile_banners/7/1/1500x500".into();
      let value = serde_json::to_value(account(&ada, &UserFields::full())).unwrap();
      assert_eq!(
         value["banner_url"],
         "https://pbs.twimg.com/profile_banners/7/1/1500x500"
      );
   }

   #[test]
   fn a_count_x_did_not_give_is_left_out_and_a_zero_is_not() {
      let mut ada = user("ada");
      (ada.tweets, ada.likes, ada.media) = (0, UNKNOWN_COUNT, UNKNOWN_COUNT);
      let value = serde_json::to_value(account(&ada, &UserFields::full())).unwrap();
      assert_eq!(value["posts"], 0);
      assert!(value.get("likes").is_none() && value.get("media").is_none());
   }

   #[test]
   fn a_cursor_that_leads_nowhere_ends_the_list() {
      let page = Page::new(vec![1], Some("next".into()), Some("sent"));
      assert_eq!(page.meta.cursor.as_deref(), Some("next"));
      assert_eq!(page.meta.result_count, 1);
      // The cursor this request came with, an empty one, and none at all.
      for (next, sent) in [
         (Some("sent".to_owned()), Some("sent")),
         (Some(String::new()), None),
         (None, None),
      ] {
         assert!(Page::new(vec![1], next, sent).meta.cursor.is_none());
      }

      assert_eq!(
         accounts_cursor(Some("123|456".into()), 20).as_deref(),
         Some("123|456")
      );
      assert!(accounts_cursor(Some("0|456".into()), 20).is_none());
      assert!(accounts_cursor(Some("123|456".into()), 0).is_none());
   }

   #[test]
   fn one_result_and_a_page_write_a_post_the_same_way() {
      let tweet = Tweet {
         id: 1,
         text: "hello".into(),
         available: true,
         ..Tweet::default()
      };
      let fields = TweetFields::parse(Some("id")).unwrap();
      let post = || post(&tweet, &fields, &UserFields::stub(), false);
      assert_eq!(
         serde_json::to_string(&One { data: post() }).unwrap(),
         r#"{"data":{"id":"1","text":"hello"}}"#
      );
      assert_eq!(
         serde_json::to_string(&Page::new(vec![post()], None, None)).unwrap(),
         r#"{"data":[{"id":"1","text":"hello"}],"meta":{"result_count":1}}"#
      );
   }

   #[test]
   fn a_list_row_leaves_out_what_is_empty() {
      let row = ListRow {
         id:               "1",
         list_id:          "1",
         name:             "name",
         description:      "",
         username:         "",
         members:          0,
         subscribers:      2,
         member_count:     0,
         subscriber_count: 2,
         created_at:       None,
         is_private:       None,
         owner:            None,
      };
      let value = serde_json::to_value(row).unwrap();
      assert!(value.get("description").is_none());
      assert!(value.get("created_at").is_none());
      assert!(value.get("owner").is_none());
      assert_eq!(value["list_id"], "1");
      assert_eq!(value["member_count"], 0);
      assert_eq!(value["subscriber_count"], 2);
      assert_eq!(value["subscribers"], 2);
   }

   #[test]
   fn reply_pages_preserve_parent_ids_and_use_only_the_page_cursor() {
      let reply = |id, reply_id| Tweet {
         id,
         reply_id,
         available: true,
         ..Tweet::default()
      };
      let page = reply_timeline(
         PaginatedResult {
            content: vec![
               Chain {
                  content: vec![reply(10, 9), reply(11, 10), reply(12, 11)],
                  cursor: Some("within-chain".into()),
                  has_more: true,
               },
               Chain {
                  content: vec![reply(0, 0), reply(11, 10), reply(13, 10)],
                  ..Chain::default()
               },
            ],
            bottom: Some("next".into()),
            ..PaginatedResult::default()
         },
         10,
         Some("sent"),
      );
      let next = page.bottom.clone();
      let posts = flatten_posts(page)
         .iter()
         .map(|tweet| post(tweet, &TweetFields::compact(), &UserFields::stub(), false))
         .collect();
      let value = serde_json::to_value(Page::new(posts, next, Some("sent"))).unwrap();
      assert_eq!(value["meta"]["result_count"], 3);
      assert_eq!(value["meta"]["cursor"], "next");
      assert_eq!(value["data"][0]["id"], "11");
      assert_eq!(value["data"][1]["in_reply_to_status_id"], "11");
      assert_eq!(value["data"][2]["id"], "13");
      let empty = PaginatedResult {
         bottom: Some("another".into()),
         ..PaginatedResult::default()
      };
      assert!(reply_timeline(empty.clone(), 10, None).bottom.is_some());
      let last = reply_timeline(empty, 10, Some("sent"));
      assert!(last.bottom.is_none());
      assert!(flatten_posts(last).is_empty());
   }

   #[test]
   fn only_the_routes_of_this_api_are_owned() {
      for path in [
         "/api",
         "/api/openapi.json",
         "/api/search",
         "/api/ws",
         "/api/lists/1/tweets",
         "/api/communities/1/tweets",
         "/api/communities/search",
         "/api/explore",
         "/api/explore/for-you",
         "/api/timeline",
         "/api/timeline/nfl",
         "/api/trending/1900000000000000011",
         "/api/users/id/12",
         "/api/users/jack",
         "/api/users/jack/tweets",
         "/api/users/jack/with_replies",
         "/api/users/jack/reposts",
         "/api/users/jack/about",
         "/api/users/jack/recommendations",
         "/api/users/jack/following",
         "/api/users/jack/following/ids",
         "/api/users/jack/followers",
         "/api/users/jack/friends",
         "/api/users/jack/lists",
         "/api/users/id/12/lists",
         "/api/users/jack/list_memberships",
         "/api/users/id/12/list_memberships",
         "/api/lists/search",
         "/api/lists/id/98584248",
         "/api/lists/by_slug/radikon/news",
         "/api/lists/98584248/members",
         "/api/lists/98584248/tweets",
         "/api/tweets",
         "/api/tweets/20",
         "/api/tweets/20/replies",
         "/api/tweets/20/retweeters",
      ] {
         assert!(owns(path), "{path}");
      }
      for path in [
         "/",
         "/search",
         "/apiary",
         "/jack/api",
         "/api/",
         "/api/ws/other",
         "/api/communities/1/search",
         "/api/explore/news/posts",
         "/api/trending",
         "/api/trending/1/rss",
         "/api/users",
         "/api/users/jack/media",
         "/api/users/jack/reposts/rss",
         "/api/tweets/20/replies/extra",
         "/api/tweets/20/quotes",
         // The embed endpoint, and pages of an account named `api`.
         "/api/v1/statuses/20",
         "/api/search/rss",
         "/api/lists/rust",
      ] {
         assert!(!owns(path), "{path}");
      }
   }

   #[test]
   fn an_error_keeps_its_documented_code_and_status() {
      for (err, status, code) in [
         (Error::UserNotFound("x".into()), 404, "not_found"),
         (Error::TweetNotFound("x".into()), 404, "not_found"),
         (Error::UserSuspended("x".into()), 403, "suspended"),
         (Error::ProtectedUser("x".into()), 403, "protected"),
         (Error::UpstreamForbidden, 403, "upstream_forbidden"),
         (Error::SearchDenylisted, 400, "blocked"),
         (Error::InvalidUrl("x".into()), 400, "invalid"),
         (Error::RateLimited, 429, "rate_limited"),
         (Error::ClientBudgetExhausted, 429, "rate_limited"),
         (Error::TransientUpstream, 503, "unavailable"),
         (Error::SearchCacheMiss, 503, "unavailable"),
         (Error::NoSessions, 503, "unavailable"),
         (Error::AccountRefused, 503, "unavailable"),
         (Error::Internal("x".into()), 500, "error"),
      ] {
         let refusal = Refusal::from(err);
         assert_eq!((refusal.status.as_u16(), refusal.code), (status, code));
      }
   }

   #[test]
   fn both_descriptions_name_every_code_a_refusal_can_carry() {
      let page =
         views::json_api::render("https://xitter.cf", false, SearchGateMode::Off).into_string();
      let spec = super::super::json_openapi::document("https://xitter.cf").to_string();
      for code in [
         "pass_required",
         "invalid",
         "blocked",
         "not_found",
         "suspended",
         "protected",
         "upstream_forbidden",
         "timeout",
         "rate_limited",
         "maintenance",
         "unavailable",
         "error",
      ] {
         assert!(
            page.contains(&format!("<code>{code}</code>")),
            "/api does not list {code}"
         );
         assert!(
            spec.contains(&format!("{code} (")),
            "the OpenAPI description does not list {code}"
         );
      }
      // The origin is the one the reader came through, scheme included.
      let local =
         views::json_api::render("http://localhost:8080", true, SearchGateMode::Off).into_string();
      assert!(local.contains("http://localhost:8080/api/search?q=rust"));
      assert!(local.contains("ws://localhost:8080/api/ws"));
      assert!(page.contains("wss://xitter.cf/api/ws"));
      assert!(page.contains("GET /api/tweets/{id}/replies"));
      assert!(page.contains("request_id") && page.contains("Pong"));
      for (op, path) in api_read_paths() {
         assert!(owns(path), "{path}");
         assert!(page.contains(&format!("<code>{op}</code>")), "{op}");
         assert!(page.contains(&format!("<code>GET {path}</code>")), "{path}");
      }
   }

   /// The query string of a search, read the way a request's is.
   fn search_params(query: &str) -> SearchParams {
      let uri: axum::http::Uri = format!("/api/search?{query}").parse().unwrap();
      let Query(params) = Query::<SearchParams>::try_from_uri(&uri).unwrap();
      params
   }

   #[test]
   fn community_search_only_accepts_compact_post_tabs() {
      for query in [
         "q=x&format=raw",
         "q=x&format=other",
         "q=x&f=users",
         "q=x&f=lists",
         "q=x&f=unknown",
         "q=x&filters=unknown",
      ] {
         assert!(search_params(query).community_tab().is_err(), "{query}");
      }
      for (name, expected) in [
         ("latest", Tab::Latest),
         ("top", Tab::Top),
         ("media", Tab::Media),
      ] {
         let params = search_params(&format!(
            "q=rust&f={name}&filters=images&cursor=a%2Bb%2F&\
             tweet.fields=author&user.fields=verified"
         ));
         let tab = params.community_tab().unwrap();
         assert!(tab == expected);
         let (tweets, users) = params.fields(tab).unwrap();
         assert!(tweets.author && users.verified);
         let (text, after) = search_target(&params.search, tab).unwrap();
         assert!(text.contains("filter:images"));
         assert_eq!(after, Some("a+b/"));
      }
   }

   #[test]
   fn a_search_is_compact_until_it_asks_for_raw() {
      for compact in [None, Some(""), Some("compact"), Some(" compact ")] {
         assert_eq!(
            Format::parse(compact).unwrap(),
            Format::Compact,
            "{compact:?}"
         );
      }
      assert_eq!(Format::parse(Some("raw")).unwrap(), Format::Raw);
      for unknown in ["RAW", "json", "x", "raw,compact"] {
         let refusal = Format::parse(Some(unknown)).unwrap_err();
         assert_eq!(
            (refusal.status, refusal.code),
            (StatusCode::BAD_REQUEST, "invalid"),
            "{unknown}"
         );
      }

      // A call as clients make it today names no format, and reads as before.
      let today = search_params(
         "q=rust&f=latest&tweet.fields=created_at%2Cauthor&user.fields=all&cursor=abc",
      );
      assert!(today.format.is_none());
      assert_eq!(
         Format::parse(today.format.as_deref()).unwrap(),
         Format::Compact
      );
      assert_eq!(today.search.query.as_deref(), Some("rust"));
      assert_eq!(today.tweet_fields.as_deref(), Some("created_at,author"));
      assert_eq!(today.user_fields.as_deref(), Some("all"));
      assert_eq!(today.search.cursor.as_deref(), Some("abc"));

      let asked = search_params("q=rust&format=raw");
      assert_eq!(Format::parse(asked.format.as_deref()).unwrap(), Format::Raw);
   }

   #[test]
   fn each_tab_asks_x_for_its_own_product() {
      for (tab, product) in [
         (Tab::Latest, "Latest"),
         (Tab::Top, "Top"),
         (Tab::Media, "Media"),
         (Tab::Users, "People"),
         (Tab::Lists, "Lists"),
      ] {
         assert_eq!(tab.product(), product);
      }
   }

   #[test]
   fn post_search_passes_x_operators_through_unchanged() {
      for raw in [
         r#"("football" OR "basketball") -filter:retweets min_replies:100 since_id:123456"#,
         r#"("artificial intelligence" OR "OpenAI") -filter:retweets min_replies:10"#,
         r#"("ai" OR "ml") -filter:nativeretweets lang:en url:"https://example.com/a?b=1&c=2" -"fake news""#,
         r#"(from:alice OR from:bob) filter:links OR filter:media min_faves:50"#,
      ] {
         let params = SearchQuery {
            query: Some(raw.to_owned()),
            ..SearchQuery::default()
         };
         assert_eq!(post_search_text(&params).unwrap(), raw);
      }

      // Separate filter parameters are appended without rewriting q.
      let combined = search_params(
         "q=%28%22football%22+OR+%22basketball%22%29+-filter%3Aretweets+min_replies%3A100&\
          f-images=on&exclude=replies&since=2026-12-01",
      );
      assert_eq!(
         post_search_text(&combined.search).unwrap(),
         r#"("football" OR "basketball") -filter:retweets min_replies:100 filter:images -filter:replies since:2026-12-01"#
      );
   }

   #[test]
   fn a_raw_search_sends_x_what_the_compact_search_would() {
      // Posts: `q` with the filters written into it.
      let params = search_params("q=cats&f-images=on&exclude=replies&cursor=next&format=raw");
      let (text, after) = raw_request(&params, Tab::Latest).unwrap();
      assert_eq!(text, post_search_text(&params.search).unwrap());
      assert!(text.contains("cats"), "{text}");
      assert!(text.contains("filter:images"), "{text}");
      assert!(text.contains("-filter:replies"), "{text}");
      assert_eq!(after, Some("next"));

      // People and lists: `q` alone.
      for tab in [Tab::Users, Tab::Lists] {
         let params = search_params("q=%20rust%20&f-images=on&format=raw");
         let (text, after) = raw_request(&params, tab).unwrap();
         assert_eq!(text, "rust");
         assert_eq!(after, None);
      }
   }

   #[test]
   fn a_raw_search_is_checked_like_a_compact_one_and_takes_no_field_lists() {
      for query in [
         "q=rust&format=raw&tweet.fields=created_at",
         "q=rust&format=raw&user.fields=all",
      ] {
         let refusal = raw_request(&search_params(query), Tab::Latest).unwrap_err();
         assert_eq!(
            (refusal.status, refusal.code),
            (StatusCode::BAD_REQUEST, "invalid"),
            "{query}"
         );
         assert!(refusal.message.contains("format=raw"), "{query}");
      }
      // Sent empty, a field list was left out, as it is for a compact search.
      let empty = search_params("q=rust&format=raw&tweet.fields=&user.fields=");
      assert!(raw_request(&empty, Tab::Latest).is_ok());

      for (query, tab) in [
         ("format=raw", Tab::Latest),
         ("f=users&format=raw", Tab::Users),
         ("f=lists&format=raw", Tab::Lists),
         ("q=rust&format=raw&since=yesterday", Tab::Latest),
         ("q=rust&format=raw&min_faves=ten", Tab::Latest),
         ("q=rust&format=raw&cursor=a%0Ab", Tab::Latest),
      ] {
         let refusal = raw_request(&search_params(query), tab).unwrap_err();
         assert_eq!(refusal.code, "invalid", "{query}");
      }
   }

   #[tokio::test]
   async fn a_raw_body_is_sent_as_it_arrived() {
      // Spacing, key order, escapes, and a last newline that writing the
      // JSON out again would not keep.
      let sent = "{ \"data\" : {\"b\":1, \"a\":\"caf\\u00e9 \\ud83d\\ude00\"} ,\"errors\":[] }\n";
      let response = json_bytes(StatusCode::OK, bytes::Bytes::from_static(sent.as_bytes()));
      assert_eq!(response.status(), StatusCode::OK);
      // Under the headers every answer of this API has.
      let headers = response.headers();
      assert_eq!(
         headers[header::CONTENT_TYPE],
         "application/json; charset=utf-8"
      );
      assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
      assert_eq!(headers["cdn-cache-control"], "no-store");
      assert_eq!(headers["cloudflare-cdn-cache-control"], "no-store");
      let received = response.into_body().collect().await.unwrap().to_bytes();
      assert_eq!(received, sent.as_bytes());
   }

   #[test]
   fn both_descriptions_say_how_to_ask_for_the_raw_answer() {
      let page =
         views::json_api::render("https://xitter.cf", false, SearchGateMode::Off).into_string();
      assert!(page.contains("<h2>Raw search</h2>"));
      assert!(page.contains("<code>format=raw</code>"));
      assert!(page.contains("<code>format=compact</code>"));
      assert!(page.contains("https://xitter.cf/api/search?q=rust&amp;f=latest&amp;format=raw"));
      // Where the results and the next cursor are in X's body.
      assert!(
         page.contains(
            "<code>data.search_by_raw_query.search_timeline.timeline.instructions</code>"
         )
      );
      assert!(page.contains("<code>Bottom</code>"));
      // How a walk ends. X keeps sending cursors, so its own end marker is
      // named, in both directions it uses for the end.
      assert!(page.contains("<code>TimelineTerminateTimeline</code>"));
      assert!(page.contains("<code>TopAndBottom</code>"));

      let spec = super::super::json_openapi::document("https://xitter.cf");
      let search = &spec["paths"]["/api/search"]["get"];
      assert!(
         search["description"]
            .as_str()
            .unwrap()
            .contains("format=raw")
      );
      assert!(
         spec["info"]["description"]
            .as_str()
            .unwrap()
            .contains("format=raw")
      );
   }

   #[test]
   fn a_raw_search_is_refused_only_where_they_are_turned_off() {
      for raw in [RawSearches::Web, RawSearches::Same] {
         assert!(raw_answered(raw).is_ok(), "{raw:?}");
      }
      let refusal = raw_answered(RawSearches::Off).unwrap_err();
      assert_eq!(
         (refusal.status, refusal.code),
         (StatusCode::BAD_REQUEST, "invalid")
      );
      assert!(refusal.retry_after.is_none());
      assert!(refusal.message.contains("format=raw is turned off"));
   }

   /// The page promises X's own bytes only while that is what is sent.
   #[test]
   fn the_page_says_what_a_raw_search_is_given_now() {
      let page = |raw| {
         views::json_api::render_with_api_maintenance(
            "https://xitter.cf",
            true,
            SearchGateMode::Off,
            false,
            raw,
         )
         .into_string()
      };
      let exact = page(RawBody::Exact);
      assert!(exact.contains("byte for byte"));
      assert!(!exact.contains("Android app"));
      assert!(exact.contains(", or use <code>format=raw</code>."));

      let reshaped = page(RawBody::Reshaped);
      assert!(!reshaped.contains("byte for byte"));
      assert!(reshaped.contains("as its Android app gets it"));
      assert!(reshaped.contains("/api/search?q=rust&amp;f=latest&amp;format=raw"));

      let off = page(RawBody::Refused);
      assert!(off.contains("<h2>Raw search</h2>"));
      assert!(off.contains("turned off on this site"));
      assert!(!off.contains("byte for byte"));
      assert!(!off.contains(", or use <code>format=raw</code>."));
      assert!(!off.contains("&amp;format=raw"));
   }

   async fn body_of(response: Response) -> serde_json::Value {
      let bytes = response.into_body().collect().await.unwrap().to_bytes();
      serde_json::from_slice(&bytes).unwrap()
   }

   #[tokio::test]
   async fn every_refusal_is_json_in_one_shape() {
      let no_pass = Refusal::pass_required(false).into_response();
      assert_eq!(no_pass.status(), StatusCode::UNAUTHORIZED);
      assert_eq!(no_pass.headers()[header::WWW_AUTHENTICATE], "Bearer");
      assert_eq!(
         no_pass.headers()[header::CONTENT_TYPE],
         "application/json; charset=utf-8"
      );
      assert_eq!(
         no_pass.headers()[header::CACHE_CONTROL],
         "private, no-store"
      );
      assert_eq!(no_pass.headers()["cdn-cache-control"], "no-store");
      let body = body_of(no_pass).await;
      assert_eq!(body["errors"].as_array().unwrap().len(), 1);
      assert_eq!(body["errors"][0]["code"], "pass_required");
      let message = body["errors"][0]["message"].as_str().unwrap();
      assert!(
         message.starts_with("A search pass is required."),
         "{message}"
      );

      // A key that was sent is named, so nobody hunts for a missing header.
      let refused_key = body_of(Refusal::pass_required(true).into_response()).await;
      let message = refused_key["errors"][0]["message"].as_str().unwrap();
      assert!(
         message.starts_with("That API key was not accepted."),
         "{message}"
      );

      let limited = Refusal::from(Error::RateLimited).into_response();
      assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
      assert_eq!(
         limited.extensions().get::<Throttle>(),
         Some(&Throttle::Upstream)
      );
      assert_eq!(limited.headers()[header::RETRY_AFTER], "60");
      assert!(limited.headers().get(header::WWW_AUTHENTICATE).is_none());
      let failure = body_of(limited).await;
      assert_eq!(failure["errors"][0]["code"], "rate_limited");
      assert!(failure["errors"][0].get("quota").is_none());

      let denied = Refusal::from(Error::UpstreamForbidden).into_response();
      assert_eq!(denied.status(), StatusCode::FORBIDDEN);
      assert_eq!(denied.headers()[header::CACHE_CONTROL], "private, no-store");
      assert!(!denied.headers().contains_key(header::RETRY_AFTER));
      assert_eq!(
         body_of(denied).await["errors"][0]["code"],
         "upstream_forbidden"
      );

      let bad_id = invalid_id();
      assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);
      assert_eq!(body_of(bad_id).await["errors"][0]["code"], "invalid");
   }

   #[tokio::test]
   async fn a_query_string_that_cannot_be_read_is_refused_in_json() {
      let app = Router::new().route(
         "/",
         get(|ApiQuery(params): ApiQuery<PageParams>| {
            async move { params.count.unwrap_or(0).to_string() }
         }),
      );
      let ask = |uri: &'static str| {
         app.clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
      };

      let read = ask("/?count=7&tweet.fields=id").await.unwrap();
      assert_eq!(read.status(), StatusCode::OK);
      for uri in ["/?count=many", "/?cursor=a&cursor=b"] {
         let refused = ask(uri).await.unwrap();
         assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{uri}");
         assert_eq!(
            body_of(refused).await["errors"][0]["code"],
            "invalid",
            "{uri}"
         );
      }
   }

   #[tokio::test]
   async fn maintenance_modes_restrict_only_search_and_keep_other_api_endpoints_open() {
      let admin_tok = crate::passes::PassStore::test_token();
      let user_tok = crate::passes::PassStore::test_token();
      let passes = crate::passes::PassStore::for_tests(
         Some(1),
         &[1, 2, 3],
         &[(&admin_tok, 1), (&user_tok, 2)],
         &[("203.0.113.9", 2)],
      );
      let empty = HeaderMap::new();
      let mut user_cookie = HeaderMap::new();
      user_cookie.insert(
         header::COOKIE,
         format!("{}={user_tok}", crate::passes::SESSION_COOKIE)
            .parse()
            .unwrap(),
      );
      let mut admin_cookie = HeaderMap::new();
      admin_cookie.insert(
         header::COOKIE,
         format!("{}={admin_tok}", crate::passes::SESSION_COOKIE)
            .parse()
            .unwrap(),
      );

      // BrowserMaintenance: unapproved active customer can call every non-search
      // /api endpoint via API key, session cookie, or whitelisted IP, while
      // /api/search returns 503 maintenance unless approved.
      let browser_gate = crate::search_gate::SearchGate::for_tests(SearchGateMode::BrowserMaintenance);
      browser_gate.set_maintenance_api_account(3, true).await.unwrap();

      crate::passes::scope_presented(2, async {
         assert!(check_api_pass(&empty, &passes, &browser_gate).is_ok());
         let err = check_search_pass(&empty, &passes, &browser_gate).unwrap_err();
         assert_eq!((err.status, err.code), (StatusCode::SERVICE_UNAVAILABLE, "maintenance"));
         assert!(err.message.contains("Other /api endpoints"));
         assert!(err.message.contains("/api/communities/search"));
      })
      .await;

      assert!(check_api_pass(&user_cookie, &passes, &browser_gate).is_ok());
      assert_eq!(
         check_search_pass(&user_cookie, &passes, &browser_gate)
            .unwrap_err()
            .code,
         "maintenance"
      );

      let whitelisted = crate::api::budget::ClientKey::from_ip("203.0.113.9".parse().unwrap());
      crate::api::budget::CLIENT
         .scope(whitelisted, async {
            assert!(check_api_pass(&empty, &passes, &browser_gate).is_ok());
            assert_eq!(
               check_search_pass(&empty, &passes, &browser_gate)
                  .unwrap_err()
                  .code,
               "maintenance"
            );
         })
         .await;

      // Approved account's API key can call both non-search endpoints and /api/search.
      crate::passes::scope_presented(3, async {
         assert!(check_api_pass(&empty, &passes, &browser_gate).is_ok());
         assert!(check_search_pass(&empty, &passes, &browser_gate).is_ok());
      })
      .await;

      // Global API maintenance blocks ALL /api/* endpoints (search and non-search)
      // for non-admin customers, while permitting authenticated administrators.
      browser_gate.set_api_maintenance(true).await.unwrap();
      crate::passes::scope_presented(3, async {
         let err = check_api_pass(&empty, &passes, &browser_gate).unwrap_err();
         assert_eq!((err.status, err.code), (StatusCode::SERVICE_UNAVAILABLE, "maintenance"));
         let search_err = check_search_pass(&empty, &passes, &browser_gate).unwrap_err();
         assert_eq!((search_err.status, search_err.code), (StatusCode::SERVICE_UNAVAILABLE, "maintenance"));
      })
      .await;
      assert_eq!(
         check_api_pass(&user_cookie, &passes, &browser_gate)
            .unwrap_err()
            .status,
         StatusCode::SERVICE_UNAVAILABLE
      );
      assert!(check_api_pass(&admin_cookie, &passes, &browser_gate).is_ok());
      browser_gate.set_api_maintenance(false).await.unwrap();

      // Unauthenticated request still gets 401 on non-search endpoints.
      let no_pass = check_pass(&empty, &passes).unwrap_err();
      assert_eq!((no_pass.status, no_pass.code), (StatusCode::UNAUTHORIZED, "pass_required"));

      // AdminOnly: non-admin active customer can still call every non-search
      // /api endpoint (including /api/communities/search), while only admin can call /api/search.
      let admin_gate = crate::search_gate::SearchGate::for_tests(SearchGateMode::AdminOnly);
      crate::passes::scope_presented(2, async {
         assert!(check_api_pass(&empty, &passes, &admin_gate).is_ok());
         let err = check_search_pass(&empty, &passes, &admin_gate).unwrap_err();
         assert_eq!((err.status, err.code), (StatusCode::SERVICE_UNAVAILABLE, "maintenance"));
         assert!(err.message.contains("Other /api endpoints"));
         assert!(err.message.contains("/api/communities/search"));
      })
      .await;
      assert!(check_api_pass(&user_cookie, &passes, &admin_gate).is_ok());
      assert_eq!(
         check_search_pass(&user_cookie, &passes, &admin_gate)
            .unwrap_err()
            .code,
         "maintenance"
      );
      assert!(check_search_pass(&admin_cookie, &passes, &admin_gate).is_ok());
      crate::passes::scope_presented(1, async {
         assert!(check_search_pass(&empty, &passes, &admin_gate).is_ok());
      })
      .await;

      // Docs page shows maintenance notice and non-search example in both modes.
      for mode in [
         SearchGateMode::BrowserMaintenance,
         SearchGateMode::AdminOnly,
      ] {
         let html = views::json_api::render("https://xitter.cf", true, mode).into_string();
         assert!(html.contains("/api/users/nasa"), "{mode:?}");
         assert!(html.contains("All other API endpoints"), "{mode:?}");
         assert!(html.contains("<code>/api/communities/search</code>"), "{mode:?}");
         if mode == SearchGateMode::BrowserMaintenance {
            assert!(html.contains("WebSocket search and <code>/api/search</code> require"));
            assert!(!html.contains("WebSocket search is paused for everyone"));
         } else {
            assert!(html.contains("WebSocket search is paused for everyone"));
         }
      }
   }

   #[test]
   fn every_read_route_maps_back_to_its_canonical_op() {
      for &(op, pattern, _) in READS {
         let concrete = pattern
            .replace("{id}", "12345")
            .replace("{username}", "jack")
            .replace("{slug}", "rust-devs")
            .replace("{tab}", "for-you")
            .replace("{section}", "tech");
         assert_eq!(
            read_op_for_path(&concrete),
            Some(op),
            "pattern={pattern} concrete={concrete}"
         );
      }
      assert_eq!(read_op_for_path("/api"), None);
      assert_eq!(read_op_for_path("/api/ws"), None);
      assert_eq!(read_op_for_path("/api/openapi.json"), None);
      assert_eq!(read_op_for_path("/api/v1/statuses/123"), None);
   }
}
