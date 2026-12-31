use std::{
   collections::BTreeMap,
   pin::Pin,
   task::{
      Context,
      Poll,
      Waker,
   },
   time::Duration,
};

use super::{
   super::{
      android,
      budget,
      log_events::{
         self,
         Event,
      },
      search_denylist::bypass_denylist,
      timeline_route::Route,
   },
   AboutAccountData,
   AccountContext,
   ApiClient,
   Article,
   AudioSpace,
   AudioSpaceData,
   AudioSpaceMetadata,
   AudioSpaceParticipant,
   BroadcastQueryData,
   BroadcastsData,
   CardKind,
   Conversation,
   ConversationData,
   Deserialize,
   EditHistory,
   EditHistoryData,
   Error,
   List,
   ListByIdData,
   ListBySlugData,
   ListMembersData,
   ListTimelineData,
   UserListsData,
   LiveStreamStatus,
   PaginatedResult,
   PhotoRail,
   Profile,
   ProfileSpotlightsData,
   Result,
   RetweetersData,
   SearchTimelineData,
   SessionKind,
   SessionLease,
   SidebarUserRecommendationsData,
   Timeline,
   Translation,
   Tweet,
   TweetResultsByRestIdsData,
   User,
   UserResultData,
   UserTimelineData,
   article_tweet_data,
   audio_space_host,
   audio_space_status,
   broadcast_id_from_url,
   broadcast_status,
   clamp_community_value,
   endpoints,
   header,
   hosted_by,
   millis_to_time,
   parser,
   search_answer_is_empty,
   settles_the_call,
   space_id_from_url,
   timeout,
};
use crate::{
   stats::{
      DegradedEvent,
      DegradedOutcome,
   },
   types::{
      ExploreFeed,
      operation_name,
   },
   utils::media::{
      MediaKind,
      is_playlist_url,
      validate_media_url,
   },
};

/// A failure another timeline could get past: quota, a busy pool, X's edge.
/// Not one about the account itself, nor the caller's own budget.
const fn another_route_may_answer(err: &Error) -> bool {
   !settles_the_call(err) && !matches!(err, Error::ClientBudgetExhausted)
}

/// The timeline a profile's "load more" cursor belongs to.
///
/// A first page served off `UserTweets` hands out its own timeline's cursor
/// with that timeline's tag, so the next page is asked of the same one: a
/// cursor sent to another timeline is refused, and dropping it ended a
/// profile with half a million posts after twenty. An untagged cursor is
/// `UserTweets`'.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PostsCursor<'a> {
   Tweets(&'a str),
   Originals(&'a str),
   Replies(&'a str),
}

impl<'a> PostsCursor<'a> {
   const ORIGINALS: &'static str = "originals:";
   const REPLIES: &'static str = "replies:";

   fn parse(raw: &'a str) -> Self {
      raw.strip_prefix(Self::ORIGINALS)
         .map(Self::Originals)
         .or_else(|| raw.strip_prefix(Self::REPLIES).map(Self::Replies))
         .unwrap_or(Self::Tweets(raw))
   }
}

/// Tag on the next cursor of a Tweets & Replies page that came from
/// `UserWithProfileTweetsAndRepliesQueryV2`. An untagged cursor of that tab is
/// `UserRepliesTimeline`'s.
const V2_CURSOR: &str = "v2:";

/// A cursor page must stay below the post already shown. X repeats the pin
/// and sometimes answers with the first page, or with a cursor back to it.
fn without_repeated_pin(mut timeline: Timeline, cursor: Option<&str>) -> Timeline {
   if let Some(cursor) = cursor {
      timeline.confine_to_cursor(cursor);
   }
   timeline
}

/// The page below `cursor` of the timeline `ask` reads.
///
/// A blank answer, or the first page under this cursor, is asked for once
/// more. X does both for a cursor that does have a later page.
async fn page_below<F, Fut>(cursor: &str, ask: F) -> Result<Timeline>
where
   F: Fn() -> Fut + Send + Sync,
   Fut: Future<Output = Result<Timeline>> + Send,
{
   let kept = without_repeated_pin(ask().await?, Some(cursor));
   if kept.has_posts() || kept.bottom.is_some() {
      return Ok(kept);
   }
   if let Ok(again) = ask().await {
      let retried = without_repeated_pin(again, Some(cursor));
      if retried.has_posts() || retried.bottom.is_some() {
         return Ok(retried);
      }
   }
   Ok(kept)
}

/// A page of a profile's Tweets & Replies tab.
///
/// `all` is the timeline with an account's posts and its replies. `replies`
/// is the one with its replies alone, which leaves out every other post. It
/// stands in for a first page X did not answer with `all`, and it answers the
/// cursors it gave out.
async fn posts_and_replies<'a, A, All, R, Replies>(
   cursor: Option<&'a str>,
   all: A,
   replies: R,
) -> Result<Timeline>
where
   A: Fn(Option<&'a str>) -> All + Send + Sync,
   All: Future<Output = Result<Timeline>> + Send,
   R: FnOnce(Option<&'a str>) -> Replies + Send,
   Replies: Future<Output = Result<Timeline>> + Send,
{
   // `?cursor=` is the first page, and is stored as it.
   if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
      let Some(below) = cursor.strip_prefix(V2_CURSOR) else {
         return replies(Some(cursor)).await;
      };
      return page_below(below, || all(Some(below)))
         .await
         .map(|page| tag_cursor(page, V2_CURSOR));
   }

   match recheck_empty(all(None).await, || all(None)).await {
      Err(err) if another_route_may_answer(&err) => {
         let mut page = FirstPage::default();
         let _ = page.hear(Err(err));
         // An account with no replies can still have posts, so an empty page
         // here is not the tab's answer.
         page
            .hear(replies(None).await)
            .unwrap_or_else(|| Err(page.unsettled()))
      },
      first => first.map(|page| tag_cursor(page, V2_CURSOR)),
   }
}

/// Prefix the next-page cursor and keep the top cursor, so the page store
/// still treats this as the profile's own first page.
fn tag_bottom(mut timeline: Timeline, tag: &str) -> Timeline {
   timeline.bottom = timeline
      .bottom
      .take()
      .map(|cursor| format!("{tag}{cursor}"));
   timeline
}

/// Tag a fallback page's next cursor with its timeline. The top cursor is
/// dropped: nothing asks for newer posts through it.
fn tag_cursor(mut timeline: Timeline, tag: &str) -> Timeline {
   timeline.top = None;
   timeline.bottom = timeline
      .bottom
      .take()
      .map(|cursor| format!("{tag}{cursor}"));
   timeline
}

/// Whether a first page of posts is `UserTweets`' own answer, and not that of
/// a timeline standing in for it.
///
/// A stand-in page has no reposts, so it is not the page to keep or to
/// compare a kept page with. Its next cursor carries its timeline's tag, and
/// [`tag_cursor`] drops its top cursor. The missing top cursor is what tells
/// a stand-in page with no page after it from a `UserTweets` page.
#[must_use]
pub fn from_user_tweets(timeline: &Timeline) -> bool {
   timeline.top.is_some()
      && timeline.bottom.as_deref().is_none_or(|cursor| {
         matches!(
            PostsCursor::parse(cursor),
            PostsCursor::Tweets(_) | PostsCursor::Originals(_)
         )
      })
}

const fn secondary_route(primary_answered_empty: bool, fallback: Route) -> Route {
   if primary_answered_empty {
      Route::EmptyVerified
   } else {
      fallback
   }
}

/// The answers a profile's first page has had so far, across routes.
///
/// X answers some accounts with an empty timeline, or only the pin, while it
/// serves the same page to the rest. One empty answer is therefore a miss to
/// route around, not an empty profile: it is believed once a second route
/// also comes back empty.
#[derive(Default)]
struct FirstPage {
   empty:            Option<Timeline>,
   /// A route answered with nothing usable rather than with no quota, so
   /// running out of calls is not what stopped this page.
   answered_nothing: bool,
}

impl FirstPage {
   /// The page, once this answer settles it.
   fn hear(&mut self, answer: Result<Timeline>) -> Option<Result<Timeline>> {
      match answer {
         Ok(timeline) if timeline.has_posts() || self.empty.is_some() => Some(Ok(timeline)),
         Ok(timeline) => {
            self.empty = Some(timeline);
            None
         },
         Err(err) if another_route_may_answer(&err) => {
            if matches!(err, Error::TransientUpstream) {
               self.answered_nothing = true;
            }
            None
         },
         Err(err) => Some(Err(err)),
      }
   }

   /// No route settled it.
   ///
   /// A route that answered with nothing, or a call shed while its accounts
   /// were at their concurrency cap, is not a quota problem: telling the
   /// visitor the instance has reached its upstream rate limit is wrong and
   /// hides the real ones. Only a page every route refused for want of calls
   /// is a rate limit.
   const fn unsettled(&self) -> Error {
      if self.empty.is_some() || self.answered_nothing {
         Error::TransientUpstream
      } else {
         Error::RateLimited
      }
   }
}

/// A profile tab's first page, which the profile's counts say holds posts.
///
/// An empty one, or the pin alone, is asked for once more by `again`, and
/// believed if that comes back empty too (see [`FirstPage`]). Errors pass
/// through: the request layer has already retried those.
pub async fn recheck_empty<F, Fut>(first: Result<Timeline>, again: F) -> Result<Timeline>
where
   F: FnOnce() -> Fut,
   Fut: Future<Output = Result<Timeline>>,
{
   match first {
      Ok(timeline) if !timeline.has_posts() => {
         let mut page = FirstPage::default();
         let _ = page.hear(Ok(timeline));
         page
            .hear(again().await)
            .unwrap_or_else(|| Err(page.unsettled()))
      },
      other => other,
   }
}

/// Entry ids only, so an empty Explore tab can be diagnosed without logging
/// posts.
fn explore_shape(value: &serde_json::Value) -> String {
   let mut ids = Vec::new();
   collect_entry_ids(value, &mut ids);
   if !ids.is_empty() {
      return ids.join(",");
   }
   let mut out = String::new();
   skim_shape(value, 0, &mut out);
   out
}

fn skim_shape(value: &serde_json::Value, depth: usize, out: &mut String) {
   if depth > 3 || out.len() > 500 {
      return;
   }
   match value {
      serde_json::Value::Object(map) => {
         out.push('{');
         for (index, (key, child)) in map.iter().enumerate() {
            if index > 6 {
               out.push('…');
               break;
            }
            if index > 0 {
               out.push(',');
            }
            out.push_str(key);
            out.push(':');
            skim_shape(child, depth + 1, out);
         }
         out.push('}');
      },
      serde_json::Value::Array(items) => {
         out.push('[');
         out.push_str(&items.len().to_string());
         if let Some(first) = items.first() {
            skim_shape(first, depth + 1, out);
         }
         out.push(']');
      },
      serde_json::Value::Null => out.push_str("null"),
      serde_json::Value::String(text) => {
         out.push_str("s");
         out.push_str(&text.len().to_string());
      },
      serde_json::Value::Bool(_) => out.push('b'),
      serde_json::Value::Number(_) => out.push('n'),
   }
}

fn collect_entry_ids(value: &serde_json::Value, ids: &mut Vec<String>) {
   match value {
      serde_json::Value::Array(items) => {
         for item in items {
            collect_entry_ids(item, ids);
         }
      },
      serde_json::Value::Object(object) => {
         if ids.len() >= 12 {
            return;
         }
         if let Some(id) = object.get("entryId").and_then(serde_json::Value::as_str) {
            ids.push(id.to_owned());
         }
         for child in object.values() {
            collect_entry_ids(child, ids);
         }
      },
      serde_json::Value::Null
      | serde_json::Value::Bool(_)
      | serde_json::Value::Number(_)
      | serde_json::Value::String(_) => {},
   }
}

/// Where a profile's photo rail comes from.
enum Rail {
   /// Cut from a media page the caller already had, so nothing is fetched.
   Given(PhotoRail),
   /// Fetched here; the page comes back on the profile for the caller to keep.
   Fetched(Result<Timeline>),
   None,
}

/// A profile whose photo rail may still be in flight.
///
/// `UserMedia` is started beside the tweets. If it has already landed, it is
/// on [`Self::profile`]. If not, [`Self::into_parts`] hands back the task so
/// the page can be sent without it and the rail can be stored when it arrives.
/// Dropping this aborts a rail nobody asked to keep.
pub struct OpenProfile {
   pub profile: Profile,
   media:       Option<tokio::task::JoinHandle<Result<Timeline>>>,
}

impl Drop for OpenProfile {
   fn drop(&mut self) {
      if let Some(handle) = self.media.take() {
         handle.abort();
      }
   }
}

impl OpenProfile {
   fn ready(profile: Profile) -> Self {
      Self {
         profile,
         media: None,
      }
   }

   /// Profile only. An unfinished rail is cancelled.
   pub fn into_profile(mut self) -> Profile {
      std::mem::take(&mut self.profile)
   }

   /// Profile, plus a rail task when `UserMedia` had not finished yet.
   pub fn into_parts(mut self) -> (Profile, Option<tokio::task::JoinHandle<Result<Timeline>>>) {
      (std::mem::take(&mut self.profile), self.media.take())
   }
}

/// One page of a search as X answered it.
pub struct RawSearch {
   /// The response body, unparsed: what X sent, byte for byte. The Android
   /// app's is in the web client's shape instead.
   pub body:  bytes::Bytes,
   /// Whether the page holds no post, account, or list.
   pub empty: bool,
}

/// The call a search tab makes: its endpoint, variables, and features.
///
/// `product` is X's name for the tab. These are the values
/// [`ApiClient::search`], [`ApiClient::search_users`], and
/// [`ApiClient::search_lists`] send, so a raw page is the answer to the
/// request its parsed page is read from.
fn search_call(
   query: &str,
   cursor: Option<&str>,
   product: &str,
) -> (&'static str, String, &'static str) {
   if product == "Lists" {
      (
         endpoints::GRAPH_SEARCH_LISTS,
         endpoints::search_list_vars(query, cursor),
         endpoints::LIST_SEARCH_FEATURES,
      )
   } else {
      (
         endpoints::GRAPH_SEARCH_TIMELINE,
         endpoints::search_vars(query, cursor, product),
         endpoints::SEARCH_FEATURES,
      )
   }
}

/// `UserMedia` running beside the tweets, or a rail the caller already had.
struct MediaFetch {
   inner: Option<MediaInner>,
}

enum MediaInner {
   Given(PhotoRail),
   Flying(tokio::task::JoinHandle<Result<Timeline>>),
}

impl Drop for MediaFetch {
   fn drop(&mut self) {
      self.cancel();
   }
}

impl MediaFetch {
   fn cancel(&mut self) {
      if let Some(MediaInner::Flying(handle)) = self.inner.take() {
         handle.abort();
      }
   }

   fn start(api: &ApiClient, user_id: &str, given: Option<PhotoRail>) -> Self {
      let inner = match given {
         Some(rail) => Some(MediaInner::Given(rail)),
         None if user_id.is_empty() => None,
         None => {
            let api = api.clone();
            let user_id = user_id.to_owned();
            let fetch = budget::scoped(async move { api.get_user_media(&user_id, None).await });
            Some(MediaInner::Flying(tokio::spawn(fetch)))
         },
      };
      Self { inner }
   }

   /// A finished rail is kept. One that is still running is returned so the
   /// caller can store it later instead of holding the page for it.
   fn take_ready(mut self) -> (Rail, Option<tokio::task::JoinHandle<Result<Timeline>>>) {
      match self.inner.take() {
         Some(MediaInner::Given(rail)) => (Rail::Given(rail), None),
         None => (Rail::None, None),
         Some(MediaInner::Flying(mut handle)) => {
            match poll_join(&mut handle) {
               Poll::Ready(Ok(media)) => (Rail::Fetched(media), None),
               Poll::Ready(Err(_)) => (Rail::None, None),
               Poll::Pending => (Rail::None, Some(handle)),
            }
         },
      }
   }
}

fn poll_join<T>(
   handle: &mut tokio::task::JoinHandle<T>,
) -> Poll<std::result::Result<T, tokio::task::JoinError>> {
   let waker = Waker::noop();
   let mut cx = Context::from_waker(waker);
   Pin::new(handle).poll(&mut cx)
}

#[must_use]
const fn user_has_no_timeline_posts(user: &User) -> bool {
   // Highlights are a separate feed. They neither populate this page nor
   // require us to load an otherwise empty timeline to reach the menu.
   user.tweets == 0 && user.media == 0 && user.pinned_tweet == 0
}

enum HintedOutcome<T> {
   /// Profile needs no timeline fetch (protected, suspended, or empty first
   /// page).
   UserOnly(Box<User>),
   /// User resolved with the hinted numeric id and the timeline completed.
   Matched {
      user:   Box<User>,
      tweets: Box<Result<T>>,
   },
   /// Handle now resolves to a different numeric id than hinted.
   Reassigned(Box<User>),
}

fn resolve_hinted_user(user_res: Result<User>, known_full: Option<&User>) -> Result<User> {
   match user_res {
      Ok(user) => Ok(user),
      Err(err @ Error::UpstreamForbidden) => Err(err),
      Err(err) => known_full.cloned().ok_or(err),
   }
}

async fn race_hinted_user<T, U, F, M>(
   hinted_id: &str,
   known_full: Option<&User>,
   skip_empty_timeline: bool,
   user_fut: U,
   tweets_fut: F,
   on_no_media: M,
) -> Result<HintedOutcome<T>>
where
   T: Send,
   U: Future<Output = Result<User>> + Send,
   F: Future<Output = Result<T>> + Send,
   M: FnOnce() + Send,
{
   let mut user_fut = Box::pin(user_fut);
   let mut tweets_fut = Box::pin(tweets_fut);
   let (user_res, landed_tweets) = tokio::select! {
      user_res = &mut user_fut => (user_res, None),
      tweets_res = &mut tweets_fut => {
         if matches!(tweets_res, Err(Error::UpstreamForbidden)) {
            return Err(Error::UpstreamForbidden);
         }
         (user_fut.await, Some(tweets_res))
      },
   };

   let user = resolve_hinted_user(user_res, known_full)?;
   if user.protected || user.suspended || (skip_empty_timeline && user_has_no_timeline_posts(&user))
   {
      return Ok(HintedOutcome::UserOnly(Box::new(user)));
   }
   if user.id != hinted_id {
      return Ok(HintedOutcome::Reassigned(Box::new(user)));
   }
   if skip_empty_timeline && user.media == 0 {
      on_no_media();
   }
   let tweets = match landed_tweets {
      Some(tweets_res) => tweets_res,
      None => tweets_fut.await,
   };
   Ok(HintedOutcome::Matched {
      user:   Box::new(user),
      tweets: Box::new(tweets),
   })
}

fn profile_from_parts(user: User, tweets: Timeline, rail: Rail) -> Profile {
   let pinned = tweets
      .content
      .iter()
      .flatten()
      .find(|tweet| user.pinned_tweet > 0 && tweet.id == user.pinned_tweet)
      .cloned();
   let (photo_rail, media) = match rail {
      Rail::Given(photo_rail) => (photo_rail, None),
      Rail::Fetched(Ok(media)) => (media.photo_rail(), Some(media)),
      Rail::Fetched(Err(_)) | Rail::None => (Vec::new(), None),
   };

   Profile {
      user,
      photo_rail,
      pinned,
      tweets,
      media,
   }
}

/// Refuse an id that cannot be a snowflake before it spends a session.
fn snowflake(id: &str) -> Result<()> {
   if id.is_empty() || id.len() > 19 || !id.bytes().all(|byte| byte.is_ascii_digit()) {
      return Err(Error::InvalidUrl("Invalid id".into()));
   }
   Ok(())
}

#[expect(
   clippy::multiple_inherent_impl,
   reason = "endpoint methods are split from transport/authentication internals"
)]
impl ApiClient {
   /// Get user by screen name.
   ///
   /// Resolves exclusively through `UserResultByIdQuery` and
   /// `ProfileSpotlightsQuery` (both 500/15m across all active view accounts,
   /// including read-only suspended accounts). Never depends on
   /// `UserByScreenName`, which X blocks for suspended accounts.
   pub async fn get_user(&self, screen_name: &str) -> Result<User> {
      if let Some(known_id) = crate::cache::ids::find(screen_name).await {
         match self.get_user_by_id(&known_id).await {
            Ok(user) if user.username.eq_ignore_ascii_case(screen_name) => return Ok(user),
            Err(err @ (Error::UserSuspended(_) | Error::UpstreamForbidden)) => return Err(err),
            _ => {},
         }
      }
      let spotlight = self
         .graphql_request::<ProfileSpotlightsData>(
            endpoints::GRAPH_PROFILE_SPOTLIGHTS,
            &endpoints::profile_spotlights_vars(screen_name),
            "{}",
            None,
         )
         .await?;
      let Some(rest_id) = spotlight.rest_id() else {
         return Err(Error::UserNotFound(format!(
            "User @{screen_name} not found"
         )));
      };
      let user = self.get_user_by_id(&rest_id).await?;
      crate::cache::ids::remember(&user.username, &user.id);
      Ok(user)
   }

   /// Read X's About Account record.
   pub async fn get_account_context(&self, screen_name: &str) -> Result<AccountContext> {
      let about = self
         .graphql_request::<AboutAccountData>(
            endpoints::GRAPH_ABOUT_ACCOUNT,
            &endpoints::about_account_vars(screen_name),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;

      let Some(raw) = about
         .user_result_by_screen_name
         .and_then(|nested| nested.result)
      else {
         return Ok(AccountContext::default());
      };

      let returned = raw
         .core
         .as_ref()
         .and_then(|core| core.screen_name.as_deref());
      if returned.is_some_and(|name| !name.eq_ignore_ascii_case(screen_name)) {
         return Ok(AccountContext::default());
      }

      Ok(raw
         .about_profile
         .map_or_else(AccountContext::default, |profile| {
            AccountContext {
               account_based_in:  profile.account_based_in.unwrap_or_default(),
               connection_source: profile.source.unwrap_or_default(),
               location_accurate: profile.location_accurate,
            }
         }))
   }

   /// Batch-read the same data from X-Posed's public cache, which costs no X
   /// quota.
   pub async fn get_community_account_contexts(
      &self,
      screen_names: &[String],
   ) -> Result<BTreeMap<String, AccountContext>> {
      #[derive(Deserialize, Default)]
      #[serde(default)]
      struct CachedAccount {
         #[serde(rename = "l")]
         location: Option<String>,
         #[serde(rename = "d")]
         device:   Option<String>,
         #[serde(rename = "a")]
         accurate: Option<bool>,
      }

      #[derive(Deserialize, Default)]
      #[serde(default)]
      struct Lookup {
         results: BTreeMap<String, CachedAccount>,
      }

      let mut contexts = BTreeMap::new();
      for batch in screen_names.chunks(100) {
         let uri = format!(
            "{}?users={}",
            endpoints::X_POSED_LOOKUP_URL,
            batch.join(",")
         );
         let response = timeout(Duration::from_secs(5), self.client.get(&uri))
            .await
            .map_err(|_| Error::Internal("X-Posed community cache timed out".to_owned()))??;
         if !response.status().is_success() {
            return Err(Error::Internal(format!(
               "X-Posed community cache returned {}",
               response.status()
            )));
         }

         let bytes = response.bytes_limited(1024 * 1024).await?;
         let lookup: Lookup = serde_json::from_slice(&bytes)
            .map_err(|err| Error::Internal(format!("X-Posed community cache: {err}")))?;
         for (username, info) in lookup.results {
            let username = username.to_lowercase();
            if !batch.contains(&username) {
               continue;
            }
            let context = AccountContext {
               account_based_in:  clamp_community_value(info.location),
               connection_source: clamp_community_value(info.device),
               location_accurate: info.accurate,
            };
            if !context.is_empty() {
               contexts.insert(username, context);
            }
         }
      }
      Ok(contexts)
   }

   /// Get user by REST ID (numeric user ID).
   pub async fn get_user_by_id(&self, user_id: &str) -> Result<User> {
      snowflake(user_id)?;
      let data = self
         .graphql_request::<UserResultData>(
            endpoints::GRAPH_USER_BY_ID,
            &endpoints::user_by_id_vars(user_id),
            &endpoints::USER_PROFILE_FEATURES,
            Some(endpoints::USER_FIELD_TOGGLES),
         )
         .await?;
      let user = parser::parse_user(&data)?;
      crate::cache::ids::remember(&user.username, &user.id);
      Ok(user)
   }

   /// Fetch related/recommended users for `profile_user_id` via
   /// `SidebarUserRecommendations` (works on suspended view accounts too) and
   /// passively populate the username->id directory for every returned user.
   pub async fn get_sidebar_recommendations(&self, profile_user_id: &str) -> Result<Vec<User>> {
      snowflake(profile_user_id)?;
      let data = self
         .graphql_request::<SidebarUserRecommendationsData>(
            endpoints::GRAPH_SIDEBAR_USER_RECOMMENDATIONS,
            &endpoints::sidebar_user_recommendations_vars(profile_user_id),
            endpoints::SIDEBAR_USER_RECOMMENDATIONS_FEATURES,
            None,
         )
         .await?;
      let mut users = Vec::with_capacity(data.sidebar_user_recommendations.len());
      for entry in data.sidebar_user_recommendations {
         if let Some(raw) = entry.user_results.and_then(|res| res.result)
            && let Ok(user) = User::try_from(&*raw)
         {
            crate::cache::ids::remember(&user.username, &user.id);
            users.push(user);
         }
      }
      Ok(users)
   }

   /// Get edit history for a tweet.
   pub async fn get_edit_history(&self, tweet_id: &str) -> Result<EditHistory> {
      let data = self
         .graphql_request::<EditHistoryData>(
            endpoints::GRAPH_TWEET_EDIT_HISTORY,
            &endpoints::tweet_edit_history_vars(tweet_id),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      parser::edit_history::parse_edit_history(&data)
   }

   /// Lightweight single-tweet lookup via `TweetResultsByRestIds`.
   ///
   /// An access denial must reach the caller. Other misses still let
   /// [`Self::get_tweet`] ask `TweetDetail` for authoritative status.
   async fn fetch_tweet_by_rest_id(&self, tweet_id: &str) -> Result<Option<Tweet>> {
      let ids = [tweet_id.to_owned()];
      match self
         .graphql_request::<TweetResultsByRestIdsData>(
            endpoints::GRAPH_TWEETS_BY_IDS,
            &endpoints::tweets_by_ids_vars(&ids),
            endpoints::TWEET_RESULTS_FEATURES,
            Some(endpoints::TWEET_RESULTS_TOGGLES),
         )
         .await
      {
         Ok(data) => Ok(Self::single_tweet(&data)),
         Err(err @ Error::UpstreamForbidden) => Err(err),
         Err(_) => Ok(None),
      }
   }

   fn single_tweet(data: &TweetResultsByRestIdsData) -> Option<Tweet> {
      let raw = data
         .tweet_result
         .iter()
         .find_map(|nested| nested.result.as_deref())?;
      let tweet_data = raw.tweet.as_deref().unwrap_or(raw);
      let mut parsed = parser::parse_tweet_object(tweet_data).ok()?;
      if !parsed.available || parsed.id <= 0 {
         return None;
      }
      if let Ok(article) = parser::parse_article(tweet_data) {
         parser::attach_article_preview(&mut parsed, &article);
      }
      Some(parsed)
   }

   /// Unauthenticated embed fallback (`cdn.syndication.twimg.com/tweet-result`)
   /// used only when clean view accounts are exhausted/shed on `TweetDetail`.
   pub(crate) async fn fetch_syndication_conversation(
      &self,
      tweet_id: &str,
   ) -> Result<Conversation> {
      let url = parser::syndication::syndication_url(tweet_id)
         .ok_or_else(|| Error::InvalidUrl("Invalid tweet id".into()))?;
      let response = timeout(Duration::from_secs(5), self.client.get(&url))
         .await
         .map_err(|_| Error::TransientUpstream)??;
      let status = response.status();
      if status.as_u16() == 404 {
         return Err(Error::TweetNotFound("Tweet not found".into()));
      }
      if !status.is_success() {
         return Err(Error::TransientUpstream);
      }
      let bytes = response.bytes_limited(2 * 1024 * 1024).await?;
      parser::syndication::parse_syndication_conversation(&bytes)
   }

   /// Whether an upstream error means the clean view pool had no capacity (so
   /// an unauthenticated syndication fallback is worth trying).
   pub(crate) const fn pool_unavailable(err: &Error) -> bool {
      matches!(
         err,
         Error::RateLimited
            | Error::TransientUpstream
            | Error::NoSessions
            | Error::AccountRefused
            | Error::NotAttested
            | Error::IpThrottled
      )
   }

   /// Get a cacheable tweet by ID. Try `TweetResultsByRestIds` before
   /// `TweetDetail` to avoid hydrating the reply tree.
   pub async fn get_tweet(&self, tweet_id: &str) -> Result<Tweet> {
      snowflake(tweet_id)?;
      if let Some(mut tweet) = self.fetch_tweet_by_rest_id(tweet_id).await? {
         self.enrich_audio_space_card(&mut tweet).await;
         self.enrich_broadcast_card(&mut tweet).await;
         return Ok(tweet);
      }
      let data = self
         .graphql_request::<ConversationData>(
            endpoints::GRAPH_TWEET_DETAIL,
            &endpoints::tweet_detail_vars(tweet_id, None, "Relevance"),
            endpoints::GQL_FEATURES,
            Some(endpoints::TWEET_DETAIL_FIELD_TOGGLES),
         )
         .await?;
      let mut tweet = if let Some(tweet_data) = article_tweet_data(&data, tweet_id)
         && let Ok(mut parsed) = parser::parse_tweet_object(tweet_data)
      {
         if let Ok(article) = parser::parse_article(tweet_data) {
            parser::attach_article_preview(&mut parsed, &article);
         }
         parsed
      } else {
         let mut conversation = parser::parse_conversation(&data, tweet_id, false)?;
         if let Some(tweet_data) = article_tweet_data(&data, tweet_id)
            && let Ok(article) = parser::parse_article(tweet_data)
         {
            parser::attach_article_preview(&mut conversation.tweet, &article);
         }
         conversation.tweet
      };
      self.enrich_audio_space_card(&mut tweet).await;
      self.enrich_broadcast_card(&mut tweet).await;
      Ok(tweet)
   }

   /// Quote resolution has no stored copy of its own to fall back to.
   async fn get_quote(&self, id: &str) -> Result<Tweet> {
      match self.get_tweet(id).await {
         Err(err) if Self::pool_unavailable(&err) => {
            self
               .fetch_syndication_conversation(id)
               .await
               .map(|preview| preview.tweet)
               .map_err(|_| err)
         },
         result => result,
      }
   }

   /// Re-fetch unavailable quote tweets (e.g. blocked-quoter tombstones).
   /// The tweet still exists but is hidden from the quoter's context.
   pub async fn resolve_unavailable_quote(&self, tweet: &mut Tweet) {
      let should_resolve = tweet
         .quote
         .as_ref()
         .is_some_and(|qt| !qt.available && qt.id != 0);
      if !should_resolve {
         return;
      }
      let quote_id = tweet.quote.as_ref().unwrap().id.to_string();
      if let Ok(resolved) = self.get_quote(&quote_id).await {
         tweet.quote = Some(Box::new(resolved));
      }
   }

   async fn enrich_audio_space_card(&self, tweet: &mut Tweet) {
      let Some(space_id) = tweet
         .card
         .as_ref()
         .filter(|card| card.kind == CardKind::Audiospace)
         .and_then(|card| space_id_from_url(&card.url))
         .map(str::to_owned)
      else {
         return;
      };

      let Ok(data) = self
         .graphql_request::<AudioSpaceData>(
            endpoints::GRAPH_AUDIO_SPACE,
            &endpoints::audio_space_vars(&space_id),
            endpoints::GQL_FEATURES,
            None,
         )
         .await
      else {
         return;
      };
      let Some(metadata) = data.audio_space.and_then(|space| space.metadata) else {
         return;
      };
      let Some(card) = tweet
         .card
         .as_mut()
         .filter(|card| card.kind == CardKind::Audiospace)
      else {
         return;
      };

      if let Some(title) = metadata.title.as_deref().filter(|title| !title.is_empty()) {
         title.clone_into(&mut card.title);
      }
      card.text = audio_space_status(&metadata);
      card.dest = audio_space_host(&metadata);
   }

   async fn enrich_broadcast_card(&self, tweet: &mut Tweet) {
      let Some(broadcast_id) = tweet
         .card
         .as_ref()
         .filter(|card| matches!(card.kind, CardKind::Broadcast | CardKind::Periscope))
         .and_then(|card| broadcast_id_from_url(&card.url))
         .map(str::to_owned)
      else {
         return;
      };
      let url = endpoints::broadcast_show_url(&broadcast_id);
      let Ok(data) = self
         .cookie_json_request::<BroadcastsData>(
            endpoints::BROADCAST_SHOW_PATH,
            endpoints::BROADCAST_SHOW_PATH,
            &url,
         )
         .await
      else {
         return;
      };
      let Some(metadata) = data.broadcasts.get(&broadcast_id) else {
         return;
      };
      let Some(card) = tweet
         .card
         .as_mut()
         .filter(|card| matches!(card.kind, CardKind::Broadcast | CardKind::Periscope))
      else {
         return;
      };

      if let Some(title) = metadata.status.as_deref().filter(|s| !s.is_empty()) {
         title.clone_into(&mut card.title);
      } else if !card.text.is_empty() {
         card.text.clone_into(&mut card.title);
      }
      card.text = broadcast_status(metadata);
      card.dest = hosted_by(&metadata.user_display_name, &metadata.twitter_username)
         .unwrap_or_else(|| "Live broadcast".to_owned());
      if let Some(image) = metadata.image_url.as_deref().filter(|s| !s.is_empty()) {
         image.clone_into(&mut card.image);
         if let Some(video) = card.video.as_mut() {
            image.clone_into(&mut video.thumb);
         }
      }
   }

   /// Get conversation/thread for a tweet.
   pub async fn get_conversation(
      &self,
      tweet_id: &str,
      cursor: Option<&str>,
      ranking_mode: &str,
   ) -> Result<Conversation> {
      snowflake(tweet_id)?;
      let data = self
         .graphql_request::<ConversationData>(
            endpoints::GRAPH_TWEET_DETAIL,
            &endpoints::tweet_detail_vars(tweet_id, cursor, ranking_mode),
            endpoints::GQL_FEATURES,
            Some(endpoints::TWEET_DETAIL_FIELD_TOGGLES),
         )
         .await?;
      let mut conversation = parser::parse_conversation(&data, tweet_id, cursor.is_some())?;
      if cursor.is_none()
         && let Some(tweet_data) = article_tweet_data(&data, tweet_id)
         && let Ok(article) = parser::parse_article(tweet_data)
      {
         parser::attach_article_preview(&mut conversation.tweet, &article);
      }
      if cursor.is_none() {
         // Only Relevance sends the thread around a post as a thread. The
         // same answer in another order is put in that shape here, from the
         // posts it already holds.
         if ranking_mode != endpoints::RANK_RELEVANCE {
            parser::settle_thread(&mut conversation);
         }
         let quote_id = conversation
            .tweet
            .quote
            .as_ref()
            .filter(|qt| !qt.available && qt.id != 0)
            .map(|qt| qt.id.to_string());
         let ((), resolved_quote) = tokio::join!(
            async {
               self.enrich_audio_space_card(&mut conversation.tweet).await;
               self.enrich_broadcast_card(&mut conversation.tweet).await;
            },
            async {
               match quote_id {
                  Some(ref qid) => self.get_quote(qid).await.ok(),
                  None => None,
               }
            },
         );
         if let Some(resolved) = resolved_quote {
            conversation.tweet.quote = Some(Box::new(resolved));
         }
      }
      Ok(conversation)
   }

   /// Get user's tweets timeline.
   ///
   /// Chrome loads a profile, and every page after it, with
   /// `UserOriginalsTimeline`. A cursor from that timeline is tagged
   /// `originals:` so the next page is asked of the same one. An untagged
   /// cursor is from the older replies query and stays on that query.
   /// `UserWithProfileTweetsAndRepliesQueryV2` is only the fallback when
   /// originals does not answer the first page.
   pub async fn get_user_tweets(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      if let Some(cursor) = cursor {
         return match PostsCursor::parse(cursor) {
            PostsCursor::Originals(cursor) => self.originals_page(user_id, Some(cursor)).await,
            PostsCursor::Replies(cursor) => self.posts_from_replies(user_id, Some(cursor)).await,
            PostsCursor::Tweets(cursor) => self.fetch_user_tweets_v2(user_id, Some(cursor)).await,
         };
      }

      let mut page = FirstPage::default();
      match self.originals_page(user_id, None).await {
         Ok(timeline) if timeline.has_posts() => {
            self.timeline_routes.count(Route::Primary);
            Ok(timeline)
         },
         Ok(sparse) => {
            let _ = page.hear(Ok(sparse));
            let v2 = self.fetch_user_tweets_v2(user_id, None).await;
            if let Some(settled) = self.settle(&mut page, Route::EmptyVerified, v2) {
               settled
            } else {
               Err(page.unsettled())
            }
         },
         Err(err) => {
            if let Some(settled) = self.settle(&mut page, Route::Primary, Err(err)) {
               return settled;
            }
            let v2 = self.fetch_user_tweets_v2(user_id, None).await;
            if let Some(settled) = self.settle(&mut page, Route::Originals, v2) {
               settled
            } else {
               Err(page.unsettled())
            }
         },
      }
   }

   /// Hand one route's answer to `page`, counting the route that served it.
   fn settle(
      &self,
      page: &mut FirstPage,
      route: Route,
      answer: Result<Timeline>,
   ) -> Option<Result<Timeline>> {
      let settled = page.hear(answer)?;
      if settled.is_ok() {
         self.timeline_routes.count(route);
      }
      Some(settled)
   }

   /// One answer of `UserWithProfileTweetsAndRepliesQueryV2`: an account's
   /// posts, reposts and replies in one timeline, newest first. A reply comes
   /// with the post it answers, and the pinned post is on top of every page.
   async fn posts_and_replies_v2(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let data = self
         .graphql_request::<UserTimelineData>(
            endpoints::GRAPH_USER_TWEETS_AND_REPLIES_V2,
            &endpoints::user_tweets_and_replies_v2_vars(user_id, cursor),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      parser::parse_timeline(&data)
   }

   /// Fetch a profile timeline page via `UserWithProfileTweetsAndRepliesQueryV2`
   /// and strip replies to other accounts. The pinned post stays on the first
   /// page and is left off a continuation, along with original posts,
   /// self-threads, retweets, and both cursors.
   async fn profile_posts_v2(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let mut timeline = self.posts_and_replies_v2(user_id, cursor).await?;
      timeline.keep_posts();
      Ok(timeline)
   }

   async fn fetch_user_tweets_v2(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      match cursor {
         Some(below) => page_below(below, || self.profile_posts_v2(user_id, cursor)).await,
         None => self.profile_posts_v2(user_id, None).await,
      }
   }

   async fn originals_once(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let data = self
         .graphql_request::<UserTimelineData>(
            endpoints::GRAPH_USER_ORIGINALS,
            &endpoints::user_originals_vars(user_id, cursor, false),
            endpoints::USER_ORIGINALS_FEATURES,
            Some(endpoints::USER_REPOSTS_FIELD_TOGGLES),
         )
         .await?;
      parser::parse_timeline(&data)
   }

   fn finish_originals(timeline: Timeline, cursor: Option<&str>) -> Timeline {
      let timeline = without_repeated_pin(timeline, cursor);
      if cursor.is_some() {
         tag_cursor(timeline, PostsCursor::ORIGINALS)
      } else {
         tag_bottom(timeline, PostsCursor::ORIGINALS)
      }
   }

   /// Chrome's profile timeline: original posts, no replies to other accounts.
   /// The first page keeps its top cursor so it can be stored. A later page
   /// drops that cursor and tags the bottom one for the same query.
   ///
   /// One answer with nothing below the cursor is not the end of the
   /// timeline. X does that for a cursor that still has older posts, and
   /// infinite scroll would stop on "No more items".
   async fn originals_page(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let timeline = self.originals_once(user_id, cursor).await?;
      let Some(cursor) = cursor else {
         return Ok(Self::finish_originals(timeline, None));
      };
      let kept = Self::finish_originals(timeline, Some(cursor));
      if kept.has_posts() || kept.bottom.is_some() {
         return Ok(kept);
      }
      if let Ok(again) = self.originals_once(user_id, Some(cursor)).await {
         let retried = Self::finish_originals(again, Some(cursor));
         if retried.has_posts() || retried.bottom.is_some() {
            return Ok(retried);
         }
      }
      Ok(kept)
   }

   async fn fetch_user_tweets(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      self.fetch_user_tweets_v2(user_id, cursor).await
   }

   /// Posts menu: All (optionally Popular), original Posts, or Highlights.
   pub async fn get_filtered_posts(
      &self,
      user_id: &str,
      cursor: Option<&str>,
      filter: &str,
      popular: bool,
   ) -> Result<Timeline> {
      if filter == "highlights" {
         return self
            .profile_feed(
               endpoints::GRAPH_USER_HIGHLIGHTS,
               &endpoints::user_highlights_vars(user_id, cursor, popular),
               cursor,
            )
            .await;
      }
      if filter != "posts" && !popular {
         return self.get_user_tweets(user_id, cursor).await;
      }
      let data = self
         .graphql_request::<UserTimelineData>(
            endpoints::GRAPH_USER_ORIGINALS,
            &endpoints::user_originals_vars(user_id, cursor, popular),
            endpoints::USER_ORIGINALS_FEATURES,
            Some(endpoints::USER_REPOSTS_FIELD_TOGGLES),
         )
         .await?;
      parser::parse_timeline(&data)
         .map(|timeline| without_repeated_pin(timeline, cursor))
   }

   /// A profile's Livestreams filter, including past broadcasts.
   pub async fn get_user_livestreams(
      &self,
      user_id: &str,
      cursor: Option<&str>,
   ) -> Result<Timeline> {
      self
         .profile_feed(
            endpoints::GRAPH_USER_LIVE,
            &endpoints::user_media_vars(user_id, cursor),
            cursor,
         )
         .await
   }

   async fn profile_feed(
      &self,
      endpoint: &str,
      variables: &str,
      cursor: Option<&str>,
   ) -> Result<Timeline> {
      let data = self
         .graphql_request::<UserTimelineData>(
            endpoint,
            variables,
            &endpoints::PROFILE_FEED_FEATURES,
            Some(endpoints::USER_REPOSTS_FIELD_TOGGLES),
         )
         .await?;
      parser::parse_profile_feed(&data, cursor)
   }

   /// Profile Articles tab (`UserArticlesTweets`).
   pub async fn get_user_articles(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let data = self
         .graphql_request::<UserTimelineData>(
            endpoints::GRAPH_USER_ARTICLES,
            &endpoints::user_articles_vars(user_id, cursor),
            endpoints::USER_REPOSTS_FEATURES,
            Some(endpoints::USER_ARTICLES_FIELD_TOGGLES),
         )
         .await?;
      parser::parse_timeline(&data)
   }

   /// The Reposts tab, plus explicit proof of a completed empty first page.
   pub async fn get_user_reposts(
      &self,
      user_id: &str,
      cursor: Option<&str>,
   ) -> Result<(Timeline, bool)> {
      let (data, body) = self
         .graphql_answer::<UserTimelineData>(
            endpoints::GRAPH_USER_REPOSTS,
            &endpoints::user_reposts_vars(user_id, cursor),
            endpoints::USER_REPOSTS_FEATURES,
            Some(endpoints::USER_REPOSTS_FIELD_TOGGLES),
         )
         .await?;
      let timeline = parser::parse_timeline(&data)?;
      let empty = cursor.is_none()
         && timeline.content.is_empty()
         && parser::confirmed_empty_reposts(&body.text(), user_id);
      Ok((timeline, empty))
   }

   /// The replies timeline with replies removed. A page may come back empty
   /// with a cursor when every post on it was a reply.
   async fn posts_from_replies(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let mut timeline = self.get_user_tweets_and_replies(user_id, cursor).await?;
      timeline.keep_posts();
      Ok(tag_cursor(
         without_repeated_pin(timeline, cursor),
         PostsCursor::REPLIES,
      ))
   }

   /// Get user's media timeline.
   ///
   /// Uses `MediaTimelineV2` (500/15m across all active view accounts,
   /// including read-only suspended accounts that X blocks from `UserMedia`).
   pub async fn get_user_media(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let data = self
         .graphql_request::<UserTimelineData>(
            endpoints::GRAPH_USER_MEDIA_V2,
            &endpoints::user_media_v2_vars(user_id, cursor),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      parser::parse_timeline(&data)
   }

   /// Get user's profile with tweets.
   ///
   /// Waits for the photo rail, unlike the page path, which sends the
   /// timeline as soon as the tweets are in hand.
   pub async fn get_profile(&self, screen_name: &str, cursor: Option<&str>) -> Result<Profile> {
      let mut open = self
         .get_profile_hinted(screen_name, cursor, None, None)
         .await?;
      if let Some(handle) = open.media.take()
         && let Ok(Ok(media)) = handle.await
      {
         open.profile.photo_rail = media.photo_rail();
         open.profile.media = Some(media);
      }
      Ok(open.into_profile())
   }

   /// Same as [`get_profile`], but a known user (or id stub) lets tweets and
   /// the photo rail start in the same wave as `UserByScreenName`.
   ///
   /// A `rail` the caller already has (cut from a cached media page) saves the
   /// `UserMedia` call a first page otherwise spends on ten thumbnails. When
   /// that call finishes before the tweets, the page comes back in
   /// [`Profile::media`]. When it does not, it is left running on
   /// [`OpenProfile`] so the timeline is not held for a slow or stalled rail.
   pub async fn get_profile_hinted(
      &self,
      screen_name: &str,
      cursor: Option<&str>,
      known: Option<&User>,
      rail: Option<PhotoRail>,
   ) -> Result<OpenProfile> {
      let known_id = known
         .map(|user| user.id.as_str())
         .filter(|id| !id.is_empty());

      if let Some(id) = known_id {
         return self
            .get_profile_with_hint(screen_name, cursor, id, known, rail)
            .await;
      }

      let user = self.get_user(screen_name).await?;
      let Some(cursor) = cursor else {
         return Box::pin(self.get_first_page(user, rail)).await;
      };
      if user.protected || user.suspended {
         return Ok(OpenProfile::ready(Profile {
            user,
            ..Profile::default()
         }));
      }
      let tweets = self.get_user_tweets(&user.id, Some(cursor)).await?;
      Ok(OpenProfile::ready(profile_from_parts(
         user,
         tweets,
         Rail::None,
      )))
   }

   /// The first page of a profile whose account record is already in hand:
   /// its posts, and its photo rail unless `rail` gives one.
   ///
   /// `UserByScreenName` is not asked. The page store comes here once X's
   /// account record has shown that the page it holds is out of date.
   pub async fn get_first_page(&self, user: User, rail: Option<PhotoRail>) -> Result<OpenProfile> {
      if user.protected || user.suspended {
         return Ok(OpenProfile::ready(Profile {
            user,
            ..Profile::default()
         }));
      }
      if user_has_no_timeline_posts(&user) {
         return Ok(OpenProfile::ready(profile_from_parts(
            user,
            Timeline::default(),
            Rail::Given(Vec::new()),
         )));
      }
      let rail = if rail.is_none() && user.media == 0 {
         Some(Vec::new())
      } else {
         rail
      };
      let media = MediaFetch::start(self, &user.id, rail);
      let tweets = self.get_user_tweets(&user.id, None).await?;
      let (resolved_rail, pending_media) = media.take_ready();
      Ok(OpenProfile {
         profile: profile_from_parts(user, tweets, resolved_rail),
         media:   pending_media,
      })
   }

   async fn get_profile_with_hint(
      &self,
      screen_name: &str,
      cursor: Option<&str>,
      id: &str,
      known: Option<&User>,
      rail: Option<PhotoRail>,
   ) -> Result<OpenProfile> {
      let known_full = known.filter(|user| !user.fullname.is_empty());

      if cursor.is_none() {
         if let Some(known_user) = known_full
            .filter(|user| !user.protected && !user.suspended && user_has_no_timeline_posts(user))
         {
            return Ok(OpenProfile::ready(profile_from_parts(
               known_user.clone(),
               Timeline::default(),
               Rail::Given(Vec::new()),
            )));
         }
         let want_media = rail.is_none();
         let mut media = MediaFetch::start(self, id, rail);
         let outcome = race_hinted_user(
            id,
            known_full,
            true,
            self.get_user(screen_name),
            self.get_user_tweets(id, None),
            || media.cancel(),
         )
         .await?;
         return match outcome {
            HintedOutcome::UserOnly(user) => {
               media.cancel();
               Ok(OpenProfile::ready(profile_from_parts(
                  *user,
                  Timeline::default(),
                  Rail::Given(Vec::new()),
               )))
            },
            HintedOutcome::Matched { user, tweets } => {
               let tweets = (*tweets)?;
               let (resolved_rail, pending_media) = media.take_ready();
               Ok(OpenProfile {
                  profile: profile_from_parts(*user, tweets, resolved_rail),
                  media:   pending_media,
               })
            },
            HintedOutcome::Reassigned(user) => {
               media.cancel();
               let fresh_rail = if want_media && user.media != 0 {
                  None
               } else {
                  Some(Vec::new())
               };
               let fresh_media = MediaFetch::start(self, &user.id, fresh_rail);
               let tweets = self.get_user_tweets(&user.id, None).await?;
               let (resolved_rail, pending_media) = fresh_media.take_ready();
               Ok(OpenProfile {
                  profile: profile_from_parts(*user, tweets, resolved_rail),
                  media:   pending_media,
               })
            },
         };
      }

      if let Some(known_user) = known_full {
         if known_user.protected || known_user.suspended {
            return Ok(OpenProfile::ready(Profile {
               user: known_user.clone(),
               ..Profile::default()
            }));
         }
         let tweets = self.get_user_tweets(id, cursor).await?;
         return Ok(OpenProfile::ready(profile_from_parts(
            known_user.clone(),
            tweets,
            Rail::None,
         )));
      }

      match race_hinted_user(
         id,
         None,
         false,
         self.get_user(screen_name),
         self.get_user_tweets(id, cursor),
         || {},
      )
      .await?
      {
         HintedOutcome::UserOnly(user) => {
            Ok(OpenProfile::ready(Profile {
               user: *user,
               ..Profile::default()
            }))
         },
         HintedOutcome::Matched { user, tweets } => {
            Ok(OpenProfile::ready(profile_from_parts(
               *user,
               (*tweets)?,
               Rail::None,
            )))
         },
         HintedOutcome::Reassigned(user) => {
            let tweets = self.get_user_tweets(&user.id, cursor).await?;
            Ok(OpenProfile::ready(profile_from_parts(
               *user,
               tweets,
               Rail::None,
            )))
         },
      }
   }

   /// Search tweets.
   ///
   /// A query X has already rejected is rewritten before the request. A new
   /// rejection is saved and retried once with that rewrite. Upstream failures
   /// (bodyless 404s, search backend `"Internal server error"` responses, pool
   /// shedding) stay errors instead of turning into false empty pages that
   /// would also poison the search cache.
   pub async fn search(
      &self,
      query: &str,
      cursor: Option<&str>,
      product: &str,
   ) -> Result<Timeline> {
      let sent = self.denylist.prepare(query);
      match self.fetch_search(&sent, cursor, product).await {
         Err(Error::SearchDenylisted) => {
            tracing::info!(query = sent, "X denylisted this search, remembering it");
            self.denylist.remember(&sent);
            let retry = bypass_denylist(&sent);
            if retry == sent {
               return Err(Error::SearchDenylisted);
            }
            match self.fetch_search(&retry, cursor, product).await {
               Err(Error::SearchDenylisted) => {
                  self.denylist.remember(&retry);
                  Err(Error::SearchDenylisted)
               },
               other => other,
            }
         },
         other => other,
      }
   }

   async fn fetch_search(
      &self,
      query: &str,
      cursor: Option<&str>,
      product: &str,
   ) -> Result<Timeline> {
      let vars = endpoints::search_vars(query, cursor, product);
      let data = self
         .graphql_request::<SearchTimelineData>(
            endpoints::GRAPH_SEARCH_TIMELINE,
            &vars,
            endpoints::SEARCH_FEATURES,
            None,
         )
         .await?;
      let mut timeline = parser::parse_search_timeline(&data);
      // The same cursor cannot advance. Do not stop merely because a page
      // is duplicates of one viral post: X still supplies a new cursor
      // after those pages, and its own client skips the duplicates and
      // continues.
      if let Some(after) = cursor
         && timeline.bottom.as_deref() == Some(after)
      {
         timeline.content.clear();
         timeline.bottom = None;
      }
      Ok(timeline)
   }

   /// Degraded search fallback used during maintenance: the global community
   /// post search, which X still serves to suspended accounts.
   ///
   /// Routed only to the view suspended pool, so non-suspended accounts are
   /// never spent on it and never risk a suspension. `NoSessions` when the
   /// pool holds no suspended account, which the caller turns into the
   /// maintenance notice.
   pub async fn global_communities_search(
      &self,
      query: &str,
      cursor: Option<&str>,
      latest: bool,
   ) -> Result<Timeline> {
      let endpoint = if latest {
         endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH_LATEST
      } else {
         endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH
      };
      let suspended = self.sessions.suspended_session_ids();
      if suspended.is_empty() {
         self.note_degraded_search(DegradedEvent::NoAccount);
         return Err(Error::NoSessions);
      }
      let vars = endpoints::global_communities_search_vars(query, cursor);
      let session = match self
         .charged_session_where(endpoint, None, move |id| suspended.contains(&id))
         .await
      {
         Ok(session) => session,
         Err(err) => {
            // The caller's own budget running out says nothing of the pool.
            if !matches!(err, Error::ClientBudgetExhausted) {
               self.note_degraded_search(DegradedEvent::NoAccount);
            }
            return Err(err);
         },
      };
      // The pool leases this call to suspended accounts only. An operator can
      // restore an account in the moment between the lease and the send, so
      // the mark is read again on the account in hand. Nothing is sent on one
      // that is not suspended, and the dashboard counts every such lease.
      if self.sessions.is_suspended(session.id) != Some(true) {
         tracing::warn!(
            session_id = session.id,
            operation = operation_name(endpoint),
            "degraded search was leased an account that is not suspended; nothing was sent on it"
         );
         self.note_degraded_search(DegradedEvent::Refused {
            session_id: session.id,
         });
         self.refund(endpoint).await;
         return Err(Error::NoSessions);
      }
      let answer = self
         .graphql_request_inner::<serde_json::Value>(
            &session,
            endpoint,
            &vars,
            endpoints::SEARCH_FEATURES,
            None,
         )
         .await
         .map(|(value, _)| parser::parse_global_communities_search(&value));
      let outcome = match &answer {
         Ok(page) if page.content.iter().any(|group| !group.is_empty()) => {
            DegradedOutcome::Results
         },
         Ok(_) => DegradedOutcome::Empty,
         Err(_) => DegradedOutcome::Failed,
      };
      self.note_degraded_search(DegradedEvent::Call {
         session_id: session.id,
         latest,
         outcome,
      });
      answer
   }

   fn note_degraded_search(&self, event: DegradedEvent) {
      if let Some(stats) = &self.telemetry {
         stats.degraded_search(event);
      }
   }

   /// Search users. A denylisted string is remembered and rewritten the same
   /// way a post search is.
   pub async fn search_users(
      &self,
      query: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      let sent = self.denylist.prepare(query);
      match self.fetch_user_search(&sent, cursor).await {
         Err(Error::SearchDenylisted) => {
            tracing::info!(query = sent, "X denylisted this search, remembering it");
            self.denylist.remember(&sent);
            let retry = bypass_denylist(&sent);
            if retry == sent {
               return Err(Error::SearchDenylisted);
            }
            match self.fetch_user_search(&retry, cursor).await {
               Err(Error::SearchDenylisted) => {
                  self.denylist.remember(&retry);
                  Err(Error::SearchDenylisted)
               },
               other => other,
            }
         },
         other => other,
      }
   }

   async fn fetch_user_search(
      &self,
      query: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      let endpoint = if matches!(
         self.methods.send_as(),
         crate::api::methods::SendAs::Android | crate::api::methods::SendAs::AndroidSearch
      ) {
         endpoints::GRAPH_PEOPLE_SEARCH
      } else {
         endpoints::GRAPH_SEARCH_TIMELINE
      };
      let data = self
         .graphql_request::<SearchTimelineData>(
            endpoint,
            &endpoints::search_vars(query, cursor, "People"),
            endpoints::SEARCH_FEATURES,
            None,
         )
         .await?;
      Ok(parser::parse_user_search(&data))
   }

   /// Search lists. Routes through Android's `SearchTimelineQuery`
   /// (`timeline_type: "Lists"`) across suspended view accounts when Android
   /// mode is active, or falls back to web `SearchTimeline` when `SendAs::Web`.
   /// A denylisted string is remembered and rewritten the same way a post
   /// search is.
   pub async fn search_lists(
      &self,
      query: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<List>> {
      self.search_lists_count(query, cursor, 20).await
   }

   /// Search lists with an explicit page size hint (`count` 1..=100; X returns
   /// up to ~99 lists per page).
   pub async fn search_lists_count(
      &self,
      query: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<PaginatedResult<List>> {
      let sent = self.denylist.prepare(query);
      match self.fetch_list_search(&sent, cursor, count).await {
         Err(Error::SearchDenylisted) => {
            tracing::info!(query = sent, "X denylisted this search, remembering it");
            self.denylist.remember(&sent);
            let retry = bypass_denylist(&sent);
            if retry == sent {
               return Err(Error::SearchDenylisted);
            }
            match self.fetch_list_search(&retry, cursor, count).await {
               Err(Error::SearchDenylisted) => {
                  self.denylist.remember(&retry);
                  Err(Error::SearchDenylisted)
               },
               other => other,
            }
         },
         other => other,
      }
   }

   async fn fetch_list_search(
      &self,
      query: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<PaginatedResult<List>> {
      let endpoint = if matches!(
         self.methods.send_as(),
         crate::api::methods::SendAs::Android | crate::api::methods::SendAs::AndroidSearch
      ) {
         endpoints::GRAPH_LIST_SEARCH
      } else {
         endpoints::GRAPH_SEARCH_LISTS
      };
      let data = self
         .graphql_request::<SearchTimelineData>(
            endpoint,
            &endpoints::search_list_vars_count(query, cursor, count),
            endpoints::LIST_SEARCH_FEATURES,
            None,
         )
         .await?;
      Ok(parser::parse_list_search(&data))
   }

   /// Search, answered with the body X sent instead of a page parsed from it.
   ///
   /// `product` is X's name for the tab: `Latest`, `Top`, `Media`, `People`,
   /// or `Lists`. The request is the one [`search`](Self::search),
   /// [`search_users`](Self::search_users), and
   /// [`search_lists`](Self::search_lists) send for that tab. It runs on the
   /// same accounts, passes the same checks, and a denylisted string is
   /// remembered and rewritten the same way. Only the reading differs, and
   /// which client it is made as ([`android::as_raw`]). Where raw searches are
   /// turned off, the API refuses one before it gets here.
   pub async fn search_raw(
      &self,
      query: &str,
      cursor: Option<&str>,
      product: &str,
   ) -> Result<RawSearch> {
      let raw = self.methods.raw_searches();
      let sent = self.denylist.prepare(query);
      match android::as_raw(raw, Box::pin(self.fetch_search_raw(&sent, cursor, product))).await {
         Err(Error::SearchDenylisted) => {
            tracing::info!(query = sent, "X denylisted this search, remembering it");
            self.denylist.remember(&sent);
            let retry = bypass_denylist(&sent);
            if retry == sent {
               return Err(Error::SearchDenylisted);
            }
            let again = Box::pin(self.fetch_search_raw(&retry, cursor, product));
            match android::as_raw(raw, again).await {
               Err(Error::SearchDenylisted) => {
                  self.denylist.remember(&retry);
                  Err(Error::SearchDenylisted)
               },
               other => other,
            }
         },
         other => other,
      }
   }

   async fn fetch_search_raw(
      &self,
      query: &str,
      cursor: Option<&str>,
      product: &str,
   ) -> Result<RawSearch> {
      let (endpoint, vars, features) = search_call(query, cursor, product);
      // `IgnoredAny` checks that `data` is there and reads past it. The body
      // never goes through this build's types, so it cannot fail on a field
      // X added or changed, and nothing in it is left out.
      let (_, body) = self
         .graphql_answer::<serde::de::IgnoredAny>(endpoint, &vars, features, None)
         .await?;
      let body = body.text();
      Ok(RawSearch {
         empty: search_answer_is_empty(&body),
         body,
      })
   }

   /// The Explore home. Chrome loads this on `/explore`.
   pub async fn explore_page(&self, cursor: Option<&str>) -> Result<ExploreFeed> {
      let data = self
         .graphql_request::<serde_json::Value>(
            endpoints::GRAPH_EXPLORE_PAGE,
            &endpoints::explore_page_vars(cursor),
            endpoints::EXPLORE_FEATURES,
            None,
         )
         .await?;
      Ok(parser::parse_explore(&data))
   }

   /// One Explore tab (`trending`, `news`, `highlights`, …).
   pub async fn explore_timeline(&self, name: &str, cursor: Option<&str>) -> Result<ExploreFeed> {
      let timeline_id = endpoints::explore_timeline_id(name)
         .ok_or_else(|| Error::InvalidUrl("Invalid explore tab".into()))?;
      let data = self
         .graphql_request::<serde_json::Value>(
            endpoints::GRAPH_GENERIC_TIMELINE,
            &endpoints::generic_timeline_vars(&timeline_id, cursor),
            endpoints::EXPLORE_FEATURES,
            None,
         )
         .await?;
      let feed = parser::parse_explore(&data);
      if feed.items.is_empty() {
         tracing::debug!(name, shape = %explore_shape(&data), "explore timeline had no rows");
      }
      Ok(feed)
   }

   pub async fn nfl_game(&self, game_id: &str) -> Result<serde_json::Value> {
      self
         .graphql_request(
            endpoints::GRAPH_NFL_GAME,
            &endpoints::nfl_game_vars(game_id),
            "{}",
            None,
         )
         .await
   }

   pub async fn sports_game_top(&self, game_id: &str) -> Result<serde_json::Value> {
      self
         .graphql_request(
            endpoints::GRAPH_SPORTS_GAME_TOP,
            &endpoints::sports_game_top_vars(game_id),
            endpoints::EXPLORE_FEATURES,
            None,
         )
         .await
   }

   pub async fn tweets_by_ids(&self, ids: &[String]) -> Result<serde_json::Value> {
      self
         .graphql_request(
            endpoints::GRAPH_TWEETS_BY_IDS,
            &endpoints::tweets_by_ids_vars(ids),
            endpoints::TWEET_RESULTS_FEATURES,
            Some(endpoints::TWEET_RESULTS_TOGGLES),
         )
         .await
   }

   /// One timeline by the id X already returned, such as a story's Top posts.
   pub async fn timeline_by_id(&self, timeline_id: &str) -> Result<serde_json::Value> {
      self.timeline_by_id_at(timeline_id, None).await
   }

   /// A later page of [`timeline_by_id`](Self::timeline_by_id).
   pub async fn timeline_by_id_at(
      &self,
      timeline_id: &str,
      cursor: Option<&str>,
   ) -> Result<serde_json::Value> {
      self
         .graphql_request(
            endpoints::GRAPH_GENERIC_TIMELINE,
            &endpoints::generic_timeline_vars(timeline_id, cursor),
            endpoints::EXPLORE_FEATURES,
            None,
         )
         .await
   }

   /// One page of a topic's timeline, by the tag X's Android app has for it
   /// ([`crate::types::SECTIONS`]). The web client has no such query, so this
   /// goes out as the app whatever is chosen for the rest.
   ///
   /// A home timeline is made for the account that asks. Posts of a protected
   /// account it may see are not everyone's to read, and are left out.
   pub async fn section_timeline(&self, tag: &str, cursor: Option<&str>) -> Result<Timeline> {
      let data = self
         .graphql_request::<serde_json::Value>(
            android::HOME_KEY,
            &endpoints::section_vars(tag, cursor),
            "",
            None,
         )
         .await?;
      let page = parser::timeline_posts(&data);
      Ok(Timeline {
         content: page
            .tweets
            .into_iter()
            .filter(|tweet| !tweet.user.protected)
            .map(|tweet| vec![tweet])
            .collect(),
         bottom: page.bottom.filter(|bottom| Some(bottom.as_str()) != cursor),
         ..Timeline::default()
      })
   }

   /// The writeup and posts for one trending story.
   pub async fn ai_trend(&self, trend_id: &str) -> Result<serde_json::Value> {
      self
         .graphql_request(
            endpoints::GRAPH_AI_TREND,
            &endpoints::ai_trend_vars(trend_id),
            endpoints::EXPLORE_FEATURES,
            None,
         )
         .await
   }

   pub async fn nfl_schedule(&self) -> Result<serde_json::Value> {
      self
         .graphql_request(
            endpoints::GRAPH_NFL_SCHEDULE,
            &endpoints::nfl_schedule_vars(),
            "{}",
            None,
         )
         .await
   }

   /// Get list by ID.
   pub async fn get_list(&self, list_id: &str) -> Result<List> {
      let data = self
         .graphql_request::<ListByIdData>(
            endpoints::GRAPH_LIST_BY_ID,
            &endpoints::list_by_id_vars(list_id),
            endpoints::LIST_BY_ID_FEATURES,
            None,
         )
         .await?;
      let wrapper = data
         .list
         .as_ref()
         .ok_or_else(|| Error::NotFound("List not found".into()))?;
      Ok(parser::parse_list(wrapper.list_data()))
   }

   /// Get list by owner username and slug.
   pub async fn get_list_by_slug(&self, screen_name: &str, slug: &str) -> Result<List> {
      let data = self
         .graphql_request::<ListBySlugData>(
            endpoints::GRAPH_LIST_BY_SLUG,
            &endpoints::list_by_slug_vars(screen_name, slug),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      data
         .user_by_screen_name
         .as_ref()
         .and_then(|nested| nested.list.as_ref())
         .map(|ld| Ok(parser::parse_list(ld)))
         .ok_or_else(|| Error::NotFound("List not found".into()))?
   }

   /// Get list tweets.
   pub async fn get_list_tweets(&self, list_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let data = self
         .graphql_request::<ListTimelineData>(
            endpoints::GRAPH_LIST_TWEETS,
            &endpoints::list_timeline_vars(list_id, cursor),
            endpoints::LIST_SEARCH_FEATURES,
            None,
         )
         .await?;
      parser::parse_list_timeline(&data)
   }

   /// Get list members.
   pub async fn get_list_members(
      &self,
      list_id: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      self.get_list_members_count(list_id, cursor, 20).await
   }

   /// Get list members with an explicit page size (`count` 1..=100).
   pub async fn get_list_members_count(
      &self,
      list_id: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<PaginatedResult<User>> {
      let data = self
         .graphql_request::<ListMembersData>(
            endpoints::GRAPH_LIST_MEMBERS,
            &endpoints::list_members_vars_count(list_id, cursor, count),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      Ok(parser::parse_list_members(&data))
   }

   /// Lists created/owned by `user_id` (`ListOwnerships`, 500/15m, works on
   /// suspended accounts).
   pub async fn get_user_lists(
      &self,
      user_id: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<PaginatedResult<List>> {
      let data = self
         .graphql_request::<UserListsData>(
            endpoints::GRAPH_LIST_OWNERSHIPS,
            &endpoints::list_ownerships_vars(user_id, cursor, count),
            endpoints::LIST_BY_ID_FEATURES,
            None,
         )
         .await?;
      Ok(parser::parse_user_lists(&data))
   }

   /// Lists `user_id` is a member of (`ListMemberships`, 500/15m, works on
   /// suspended accounts). Note: X does not expose another user's private
   /// followed/subscribed list feed publicly.
   pub async fn get_user_list_memberships(
      &self,
      user_id: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<PaginatedResult<List>> {
      let data = self
         .graphql_request::<UserListsData>(
            endpoints::GRAPH_LIST_MEMBERSHIPS,
            &endpoints::list_memberships_vars(user_id, cursor, count),
            endpoints::LIST_BY_ID_FEATURES,
            None,
         )
         .await?;
      Ok(parser::parse_user_lists(&data))
   }

   /// Get users who retweeted a tweet.
   pub async fn get_retweeters(
      &self,
      tweet_id: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      let data = self
         .graphql_request::<RetweetersData>(
            endpoints::GRAPH_RETWEETERS,
            &endpoints::retweeters_vars(tweet_id, cursor),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      Ok(parser::parse_retweeters(&data))
   }

   /// Get user's tweets and replies timeline: everything the account posted,
   /// newest first, with each reply under the post it answers.
   ///
   /// This is `UserWithProfileTweetsAndRepliesQueryV2`. The Replies tab of X's
   /// web client is another timeline, `UserRepliesTimeline`, that has none of
   /// the account's other posts. It is only the fallback when X does not answer
   /// the first page of V2.
   pub async fn get_user_tweets_and_replies(
      &self,
      user_id: &str,
      cursor: Option<&str>,
   ) -> Result<Timeline> {
      posts_and_replies(
         cursor,
         |cursor| self.posts_and_replies_v2(user_id, cursor),
         |cursor| self.replies_alone(user_id, cursor),
      )
      .await
   }

   /// One answer of `UserRepliesTimeline`: an account's replies and threads,
   /// without its other posts.
   async fn replies_alone(&self, user_id: &str, cursor: Option<&str>) -> Result<Timeline> {
      let data = self
         .graphql_request::<UserTimelineData>(
            endpoints::GRAPH_USER_REPLIES,
            &endpoints::user_replies_vars(user_id, cursor),
            endpoints::USER_REPOSTS_FEATURES,
            Some(endpoints::USER_REPOSTS_FIELD_TOGGLES),
         )
         .await?;
      parser::parse_timeline(&data)
   }

   /// Get a tweet with its inline article data.
   ///
   /// Uses `TweetDetail` (not `TweetResultByIdQuery`) because only the detail
   /// endpoint supports `withArticleRichContentState`. It is asked as the web
   /// client whichever client calls go out as: X's Android app is not given
   /// the text of an article.
   pub async fn get_article_tweet(&self, tweet_id: &str) -> Result<(Tweet, Article)> {
      let variables = endpoints::tweet_detail_vars(tweet_id, None, "Relevance");
      let data = android::as_web(Box::pin(self.graphql_request::<ConversationData>(
         endpoints::GRAPH_TWEET_DETAIL,
         &variables,
         endpoints::GQL_FEATURES,
         Some(endpoints::TWEET_DETAIL_FIELD_TOGGLES),
      )))
      .await?;

      // Parse the conversation to get the Tweet (reuses proven logic).
      let conversation = parser::parse_conversation(&data, tweet_id, false)?;
      let mut tweet = conversation.tweet;

      let tweet_data = article_tweet_data(&data, tweet_id)
         .ok_or_else(|| Error::TweetNotFound("Tweet data not found in response".into()))?;

      let article = parser::parse_article(tweet_data)?;
      parser::attach_article_preview(&mut tweet, &article);
      Ok((tweet, article))
   }

   /// Translate a tweet using the Strato translation API.
   ///
   /// One account's window is about 187 calls. When that account is out or its
   /// exit stalls, try another instead of failing the click.
   pub async fn translate_tweet(&self, tweet_id: &str) -> Result<Translation> {
      let mut tried_ids = Vec::new();
      let mut bad_ports = Vec::new();
      let mut last = Err(Error::NoSessions);
      for attempt in 0..=super::RATE_LIMIT_REPLACEMENTS {
         let session = if attempt == 0 {
            self
               .charged_session(endpoints::STRATO_TRANSLATE, Some(SessionKind::Cookie))
               .await?
         } else {
            let previous = tried_ids.last().copied().unwrap_or(0);
            if !self
               .sessions
               .has_unlimited(
                  endpoints::STRATO_TRANSLATE,
                  Some(SessionKind::Cookie),
                  previous,
               )
               .await
            {
               break;
            }
            self.charge(endpoints::STRATO_TRANSLATE).await?;
            let next_session = if bad_ports.is_empty() {
               self
                  .sessions
                  .acquire_where(
                     endpoints::STRATO_TRANSLATE,
                     Some(SessionKind::Cookie),
                     |id| !tried_ids.contains(&id),
                  )
                  .await
            } else {
               match self
                  .sessions
                  .acquire_where(
                     endpoints::STRATO_TRANSLATE,
                     Some(SessionKind::Cookie),
                     |id| {
                        !tried_ids.contains(&id)
                           && self
                              .pinned_port(id)
                              .is_none_or(|port| !bad_ports.contains(&port))
                     },
                  )
                  .await
               {
                  Ok(next) => Ok(next),
                  Err(Error::NoSessions) => {
                     self
                        .sessions
                        .acquire_where(
                           endpoints::STRATO_TRANSLATE,
                           Some(SessionKind::Cookie),
                           |id| !tried_ids.contains(&id),
                        )
                        .await
                  },
                  Err(err) => Err(err),
               }
            };
            match next_session {
               Ok(session) => session,
               Err(err) => {
                  self.refund(endpoints::STRATO_TRANSLATE).await;
                  return last.and(Err(err));
               },
            }
         };
         let session_id = session.id;
         tried_ids.push(session_id);
         last = self.translate_with_session(&session, tweet_id).await;
         let exit_fault = matches!(&last, Err(Error::IpThrottled))
            || matches!(&last, Err(Error::TwitterApi(msg)) if super::is_gateway_blip(msg))
            || matches!(&last, Err(Error::Internal(msg)) if msg == "API headers stalled");
         if exit_fault
            && let Some(port) = self.pinned_port(session_id)
            && !bad_ports.contains(&port)
         {
            bad_ports.push(port);
         }
         let retry = matches!(&last, Err(Error::RateLimited | Error::IpThrottled))
            || (matches!(&last, Err(Error::SessionRejected(_)))
               && attempt < super::GRAPHQL_REPLACEMENTS)
            || (exit_fault && attempt == 0);
         if !retry {
            return last;
         }
      }
      last
   }

   async fn translate_with_session(
      &self,
      session: &SessionLease,
      tweet_id: &str,
   ) -> Result<Translation> {
      super::browser_account(session)?;
      let url = endpoints::translate_url(tweet_id);
      let api_path = format!(
         "/i/api/1.1/strato/column/None/tweetId={tweet_id},destinationLanguage=None,\
          translationSource=Some(Google),feature=None,timeout=None,onlyCached=None/translation/\
          service/translateTweet"
      );
      let (bearer, tid) = self.bearer_and_tid(session.id, false, &api_path).await;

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
      super::install_csrf(&mut headers, &session.auth_token, &ct0)?;
      // No Origin: a browser sends none with a same-origin GET.
      headers.insert(header::ACCEPT, header::HeaderValue::from_static("*/*"));
      headers.insert(
         "x-twitter-client-language",
         header::HeaderValue::from_static("en"),
      );
      headers.insert(
         "x-twitter-active-user",
         header::HeaderValue::from_static("yes"),
      );

      if let Some(tid) = tid
         && let Ok(val) = tid.parse()
      {
         headers.insert("x-client-transaction-id", val);
      }
      if let Some(zone) = self.timezone_header(session.id).await {
         headers.insert("timezone", zone);
      }

      let response = self
         .client
         .get_on(&url, &headers, Some(&self.egress_for(&session)))
         .await?;
      let (bytes, _) = self
         .account_response(&session, endpoints::STRATO_TRANSLATE, response)
         .await?;

      #[expect(
         clippy::items_after_statements,
         reason = "local response type near its use"
      )]
      #[derive(Deserialize)]
      struct TranslationResponse {
         translation:               Option<String>,
         #[serde(rename = "sourceLanguage")]
         source_language:           Option<String>,
         #[serde(rename = "destinationLanguage")]
         dest_language:             Option<String>,
         #[serde(rename = "localizedSourceLanguage")]
         localized_source_language: Option<String>,
      }

      let resp: TranslationResponse = serde_json::from_slice(&bytes)
         .map_err(|err| Error::Internal(format!("Translation parse error: {err}")))?;

      Ok(Translation {
         text:                resp.translation.unwrap_or_default(),
         source_lang:         resp.source_language.unwrap_or_default(),
         dest_lang:           resp.dest_language.unwrap_or_default(),
         source_lang_display: resp.localized_source_language.unwrap_or_default(),
      })
   }

   /// Translate a tweet using Kagi Translate API.
   pub async fn kagi_translate(&self, tweet: &Tweet, kagi_token: &str) -> Result<Translation> {
      use percent_encoding::{
         NON_ALPHANUMERIC,
         utf8_percent_encode,
      };

      #[derive(Deserialize)]
      struct KagiResponse {
         translation:       Option<String>,
         detected_language: Option<KagiDetectedLang>,
      }

      #[derive(Deserialize)]
      struct KagiDetectedLang {
         label: Option<String>,
      }

      if tweet.text.is_empty() {
         return Err(Error::Internal("Tweet has no text to translate".into()));
      }

      let payload = serde_json::json!({
         "text": tweet.text,
         "source_lang": tweet.lang,
         "target_lang": "en",
         "skip_definition": true,
         "model": "standard"
      });

      let url = format!(
         "https://translate.kagi.com/api/translate?token={}",
         utf8_percent_encode(kagi_token, NON_ALPHANUMERIC)
      );

      let mut headers = header::HeaderMap::new();
      headers.insert(
         header::CONTENT_TYPE,
         header::HeaderValue::from_static("application/json"),
      );
      let resp = self
         .client
         .post_with_headers(&url, &headers, bytes::Bytes::from(payload.to_string()))
         .await
         .map_err(|err| Error::Internal(format!("Kagi request failed: {err}")))?;

      let status = resp.status();
      let body_bytes = resp
         .bytes_limited(1024 * 1024)
         .await
         .map_err(|err| Error::Internal(format!("Kagi body read error: {err}")))?;

      if !status.is_success() {
         let body_text = String::from_utf8_lossy(&body_bytes);
         return Err(Error::Internal(format!(
            "Kagi API error {status}: {body_text}"
         )));
      }

      let kagi: KagiResponse = serde_json::from_slice(&body_bytes)
         .map_err(|err| Error::Internal(format!("Kagi parse error: {err}")))?;

      let source_display = kagi
         .detected_language
         .and_then(|dl| dl.label)
         .unwrap_or_else(|| tweet.lang.clone());

      Ok(Translation {
         text:                kagi.translation.unwrap_or_default(),
         source_lang:         tweet.lang.clone(),
         dest_lang:           "en".to_owned(),
         source_lang_display: source_display,
      })
   }

   /// Translate a tweet using the best available backend.
   /// Uses Kagi when a token is provided, otherwise falls back to Strato.
   pub async fn translate_auto(
      &self,
      tweet: &Tweet,
      kagi_token: Option<&str>,
   ) -> Result<Translation> {
      if let Some(token) = kagi_token {
         self.kagi_translate(tweet, token).await
      } else {
         self.translate_tweet(&tweet.id.to_string()).await
      }
   }

   /// Get session pool health statistics.
   pub async fn get_session_health(&self) -> super::super::HealthResponse {
      self.sessions.get_health().await
   }

   /// Get detailed session debug info.
   pub async fn get_session_debug(&self) -> super::super::DebugResponse {
      self.sessions.get_debug().await
   }

   /// The watch page needs `BroadcastQuery`'s media key. A REST card
   /// preview can have a title and thumbnail without identifying a stream.
   pub async fn get_broadcast(&self, id: &str) -> Result<WatchedBroadcast> {
      if id.is_empty() || id.len() > 32 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
         return Err(Error::InvalidUrl("Invalid broadcast id".into()));
      }
      let data = self
         .graphql_request::<BroadcastQueryData>(
            endpoints::GRAPH_BROADCAST,
            &endpoints::broadcast_vars(id),
            &endpoints::BROADCAST_FEATURES,
            None,
         )
         .await?;
      watched_broadcast(id, data, async |key| {
         self
            .stream_status(key, endpoints::StreamKind::Broadcast)
            .await
      })
      .await
   }

   async fn stream_status(
      &self,
      media_key: &str,
      kind: endpoints::StreamKind,
   ) -> Result<LiveStreamStatus> {
      let stream_url = endpoints::live_stream_url(media_key, kind);
      let path = format!("{}{media_key}", endpoints::LIVE_VIDEO_STREAM_PATH);
      // Budgeted per endpoint, as X limits it. Keyed by the full path,
      // every stream got its own fresh, unknown budget and its own entry
      // in the saved limits.
      self
         .cookie_json_request::<LiveStreamStatus>(
            endpoints::LIVE_VIDEO_STREAM_PATH,
            &path,
            &stream_url,
         )
         .await
   }

   /// A Space: its title, state and speakers, and its audio playlist when X
   /// has one. That is the live stream while the room is open, and the
   /// recording once it has ended with a replay.
   pub async fn get_space(&self, id: &str) -> Result<WatchedSpace> {
      if id.is_empty() || id.len() > 32 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()) {
         return Err(Error::InvalidUrl("Invalid Space id".into()));
      }
      let data = self
         .graphql_request::<AudioSpaceData>(
            endpoints::GRAPH_AUDIO_SPACE,
            &endpoints::audio_space_vars(id),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      // X answers an id it does not know with an empty object.
      let Some(space) = data.audio_space.filter(|space| space.metadata.is_some()) else {
         return Err(Error::NotFound("Space not found".into()));
      };
      let mut watched = watched_space(id, &space);
      if watched.has_audio()
         && let Some(key) = space
            .metadata
            .as_ref()
            .and_then(|m| stream_key(m.media_key.as_deref()))
         && let Ok(status) = self.stream_status(key, endpoints::StreamKind::Space).await
      {
         watched.m3u8 = stream_playlist(status).unwrap_or_default();
      }
      Ok(watched)
   }

   /// Accounts this user follows, from the web `Following` query.
   pub async fn get_following(
      &self,
      user_id: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      self
         .follow_timeline(endpoints::GRAPH_FOLLOWING, user_id, cursor)
         .await
   }

   /// Accounts that follow this user, from the web `Followers` query.
   pub async fn get_followers(
      &self,
      user_id: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      self
         .follow_timeline(endpoints::GRAPH_FOLLOWERS, user_id, cursor)
         .await
   }

   /// `Following` and `Followers` take the same variables and answer with the
   /// same timeline of accounts.
   async fn follow_timeline(
      &self,
      endpoint: &str,
      user_id: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      snowflake(user_id)?;
      let data = self
         .graphql_request::<UserTimelineData>(
            endpoint,
            &endpoints::following_vars(user_id, cursor),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      let instructions = data
         .user
         .as_ref()
         .or(data.user_result.as_ref())
         .and_then(|nested| nested.result.as_ref())
         .map(|result| result.instructions())
         .unwrap_or(&[]);
      Ok(parser::users_in(instructions))
   }

   /// `1.1/friends/ids`: numeric ids of accounts this user follows.
   pub async fn friend_ids(
      &self,
      user_id: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<(Vec<String>, Option<String>)> {
      let body = self
         .rest_graph::<IdBody>(endpoints::FRIENDS_IDS_PATH, user_id, cursor, count)
         .await?;
      let ids = body
         .ids
         .iter()
         .filter_map(|id| {
            match id {
               serde_json::Value::String(text) if !text.is_empty() => Some(text.clone()),
               serde_json::Value::Number(number) => Some(number.to_string()),
               _ => None,
            }
         })
         .collect();
      Ok((ids, open_cursor(body.next_cursor_str, body.next_cursor)))
   }

   /// `1.1/friends/list`: the same accounts, as user objects.
   pub async fn friends_list(
      &self,
      user_id: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<PaginatedResult<User>> {
      self
         .rest_users(endpoints::FRIENDS_LIST_PATH, user_id, cursor, count)
         .await
   }

   /// `1.1/followers/list`.
   pub async fn followers_list(
      &self,
      user_id: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<PaginatedResult<User>> {
      self
         .rest_users(endpoints::FOLLOWERS_LIST_PATH, user_id, cursor, count)
         .await
   }

   async fn rest_users(
      &self,
      path: &str,
      user_id: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<PaginatedResult<User>> {
      let body = self
         .rest_graph::<UserBody>(path, user_id, cursor, count)
         .await?;
      Ok(PaginatedResult {
         content: body.users.into_iter().filter_map(v1_user).collect(),
         bottom: open_cursor(body.next_cursor_str, body.next_cursor),
         ..PaginatedResult::default()
      })
   }

   async fn rest_graph<T: serde::de::DeserializeOwned>(
      &self,
      path: &str,
      user_id: &str,
      cursor: Option<&str>,
      count: u32,
   ) -> Result<T> {
      snowflake(user_id)?;
      let url = endpoints::rest_graph_url(path, user_id, cursor, count);
      self.cookie_json_request(path, path, &url).await
   }

   pub async fn get_community(&self, id: &str) -> Result<parser::CommunityInfo> {
      snowflake(id)?;
      let data = self
         .graphql_request::<parser::CommunityQueryData>(
            endpoints::GRAPH_COMMUNITY,
            &endpoints::community_vars(id),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      let info = parser::parse_community(&data);
      if info.id.is_empty() || info.name.is_empty() {
         return Err(Error::NotFound("Community not found".into()));
      }
      Ok(info)
   }

   pub async fn get_community_tweets(
      &self,
      id: &str,
      cursor: Option<&str>,
      ranking_mode: &str,
   ) -> Result<Timeline> {
      snowflake(id)?;
      let data = self
         .graphql_request::<parser::CommunityQueryData>(
            endpoints::GRAPH_COMMUNITY_TWEETS,
            &endpoints::community_tweets_vars(id, cursor, ranking_mode),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      parser::parse_community_timeline(&data)
   }

   pub async fn get_community_media(&self, id: &str, cursor: Option<&str>) -> Result<Timeline> {
      snowflake(id)?;
      let data = self
         .graphql_request::<parser::CommunityQueryData>(
            endpoints::GRAPH_COMMUNITY_MEDIA,
            &endpoints::community_media_vars(id, cursor),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      parser::parse_community_timeline(&data)
   }

   /// Posts in a community under one of its hashtags. `hashtag` has no `#`.
   pub async fn get_community_hashtag(
      &self,
      id: &str,
      hashtag: &str,
      cursor: Option<&str>,
   ) -> Result<Timeline> {
      snowflake(id)?;
      let data = self
         .graphql_request::<parser::CommunityQueryData>(
            endpoints::GRAPH_COMMUNITY_HASHTAGS,
            &endpoints::community_hashtag_vars(id, hashtag, cursor),
            endpoints::GQL_FEATURES,
            None,
         )
         .await?;
      parser::parse_community_timeline(&data)
   }

   /// A page of a community's members.
   pub async fn get_community_members(
      &self,
      id: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      self
         .community_users(endpoints::GRAPH_COMMUNITY_MEMBERS, id, cursor)
         .await
   }

   /// A page of a community's moderators.
   pub async fn get_community_moderators(
      &self,
      id: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      self
         .community_users(endpoints::GRAPH_COMMUNITY_MODERATORS, id, cursor)
         .await
   }

   /// The two slice queries carry no feature switches, so none are sent.
   async fn community_users(
      &self,
      endpoint: &str,
      id: &str,
      cursor: Option<&str>,
   ) -> Result<PaginatedResult<User>> {
      snowflake(id)?;
      let data = self
         .graphql_request::<parser::CommunityQueryData>(
            endpoint,
            &endpoints::community_slice_vars(id, cursor),
            "{}",
            None,
         )
         .await?;
      Ok(parser::parse_community_users(&data))
   }
}

#[derive(Deserialize, Default)]
struct IdBody {
   ids:             Vec<serde_json::Value>,
   next_cursor_str: Option<String>,
   next_cursor:     Option<i64>,
}

#[derive(Deserialize, Default)]
struct UserBody {
   users:           Vec<V1User>,
   next_cursor_str: Option<String>,
   next_cursor:     Option<i64>,
}

#[derive(Deserialize, Default)]
struct V1User {
   id_str:                  Option<String>,
   id:                      Option<i64>,
   screen_name:             Option<String>,
   name:                    Option<String>,
   description:             Option<String>,
   location:                Option<String>,
   url:                     Option<String>,
   followers_count:         Option<i64>,
   friends_count:           Option<i64>,
   statuses_count:          Option<i64>,
   favourites_count:        Option<i64>,
   protected:               Option<bool>,
   verified:                Option<bool>,
   profile_image_url_https: Option<String>,
   profile_banner_url:      Option<String>,
}

fn open_cursor(raw: Option<String>, numeric: Option<i64>) -> Option<String> {
   let text = raw.or_else(|| {
      numeric
         .filter(|cursor| *cursor != 0)
         .map(|cursor| cursor.to_string())
   });
   text.filter(|cursor| !cursor.is_empty() && cursor != "0")
}

fn v1_user(raw: V1User) -> Option<User> {
   let id = raw
      .id_str
      .filter(|id| !id.is_empty())
      .or_else(|| raw.id.and_then(|id| (id != 0).then(|| id.to_string())))?;
   let username = raw.screen_name.filter(|name| !name.is_empty())?;
   Some(User {
      id,
      username,
      fullname: raw.name.unwrap_or_default(),
      bio: raw.description.unwrap_or_default(),
      location: raw.location.unwrap_or_default(),
      website: raw.url.unwrap_or_default(),
      user_pic: raw.profile_image_url_https.unwrap_or_default(),
      banner: raw.profile_banner_url.unwrap_or_default(),
      followers: raw.followers_count.unwrap_or(0),
      following: raw.friends_count.unwrap_or(0),
      tweets: raw.statuses_count.unwrap_or(0),
      likes: raw.favourites_count.unwrap_or(0),
      protected: raw.protected.unwrap_or(false),
      verified_type: if raw.verified.unwrap_or(false) {
         crate::types::VerifiedType::Blue
      } else {
         crate::types::VerifiedType::None
      },
      ..User::default()
   })
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct WatchedBroadcast {
   pub id:           String,
   pub title:        String,
   pub state:        String,
   pub thumb:        String,
   pub username:     String,
   pub display_name: String,
   pub watched:      i64,
   pub watching:     i64,
   pub replay:       bool,
   pub status_line:  String,
   pub m3u8:         String,
}

impl WatchedBroadcast {
   pub fn is_live(&self) -> bool {
      self.state.eq_ignore_ascii_case("running")
   }

   pub fn is_scheduled(&self) -> bool {
      self.state.eq_ignore_ascii_case("NotStarted") || self.state.eq_ignore_ascii_case("Scheduled")
   }

   /// A real broadcast whose video hasn't resolved, not an unrecorded event.
   pub fn needs_playlist(&self) -> bool {
      self.m3u8.is_empty() && !self.is_scheduled() && (self.is_live() || self.replay)
   }
}

/// A media key is one path component, never a URL or a query string.
fn stream_key(key: Option<&str>) -> Option<&str> {
   key.filter(|key| !key.is_empty() && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

fn stream_playlist(status: LiveStreamStatus) -> Option<String> {
   let source = status.source?;
   [source.no_redirect_playback_url, source.location]
      .into_iter()
      .flatten()
      .find(|url| is_playlist_url(url) && validate_media_url(url, MediaKind::Video).is_ok())
}

/// Keep a valid title, host and preview when the playlist is temporarily
/// missing. Such a page can be displayed but must not be cached.
async fn watched_broadcast(
   id: &str,
   data: BroadcastQueryData,
   status: impl AsyncFnOnce(&str) -> Result<LiveStreamStatus>,
) -> Result<WatchedBroadcast> {
   let metadata = data
      .broadcast
      .ok_or_else(|| Error::NotFound("Broadcast not found".into()))?;
   if metadata.broadcast_id != id || metadata.state.is_empty() {
      log_events::note(Event::BroadcastInvalidMetadata);
      return Err(Error::TransientUpstream);
   }
   let status_line = broadcast_status(&metadata);
   let key = stream_key(metadata.media_key.as_deref())
      .or_else(|| stream_key(metadata.card_media_key()))
      .map(str::to_owned);
   let host = metadata
      .user_results
      .and_then(|user| user.result)
      .and_then(|user| user.core)
      .unwrap_or_default();
   let mut watched = WatchedBroadcast {
      id: metadata.broadcast_id,
      title: metadata
         .status
         .filter(|s| !s.trim().is_empty())
         .unwrap_or_else(|| "Broadcast".to_owned()),
      state: metadata.state,
      thumb: metadata.image_url.unwrap_or_default(),
      username: host.screen_name.unwrap_or(metadata.twitter_username),
      display_name: host.name.unwrap_or(metadata.user_display_name),
      watched: metadata.total_watched.unwrap_or(0),
      watching: metadata.total_watching.unwrap_or(0),
      replay: metadata.available_for_replay,
      status_line,
      m3u8: String::new(),
   };
   if !watched.needs_playlist() {
      return Ok(watched);
   }
   let Some(key) = key else {
      log_events::note(Event::BroadcastMissingKey);
      return Ok(watched);
   };
   let source = match status(&key).await {
      Ok(source) => source,
      Err(err) => {
         log_events::note(Event::BroadcastStatusFailed);
         // Only the stream lookup failed. Propagate denials and limits.
         return match err {
            Error::NotFound(_) | Error::TransientUpstream => Ok(watched),
            _ => Err(err),
         };
      },
   };
   if let Some(playlist) = stream_playlist(source) {
      log_events::note(Event::BroadcastReady);
      watched.m3u8 = playlist;
   } else {
      log_events::note(Event::BroadcastMissingPlaylist);
   }
   Ok(watched)
}

/// Someone holding the microphone in a Space.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpaceSpeaker {
   pub username: String,
   pub name:     String,
   pub avatar:   String,
   pub verified: bool,
   /// `Host`, `Co-host`, or empty for a speaker.
   pub role:     &'static str,
}

/// A Space as its page shows it.
#[derive(Debug, Clone, Default)]
pub struct WatchedSpace {
   pub id:          String,
   pub title:       String,
   /// X's word for where the room is: `NotStarted`, `Running`, `Ended`,
   /// `TimedOut` or `Canceled`.
   pub state:       String,
   /// "Live now · 1.2K listening", "Replay available · 16.9K plays", …
   pub status_line: String,
   /// "Hosted by Name (@handle)".
   pub host:        String,
   pub listeners:   i64,
   pub replays:     i64,
   /// The host kept a recording.
   pub replay:      bool,
   pub started:     Option<time::OffsetDateTime>,
   pub ended:       Option<time::OffsetDateTime>,
   /// The host and co-hosts, then the speakers.
   pub speakers:    Vec<SpaceSpeaker>,
   /// HLS playlist of the audio. Empty when there is nothing to play.
   pub m3u8:        String,
}

impl WatchedSpace {
   #[must_use]
   pub fn is_live(&self) -> bool {
      self.state == "Running"
   }

   #[must_use]
   pub fn has_ended(&self) -> bool {
      matches!(self.state.as_str(), "Ended" | "TimedOut")
   }

   /// Whether X can have audio for this Space: it is on air, or it ended and
   /// was recorded.
   #[must_use]
   pub fn has_audio(&self) -> bool {
      self.is_live() || (self.has_ended() && self.replay)
   }

   /// How long a finished Space ran.
   #[must_use]
   pub fn length(&self) -> Option<time::Duration> {
      let length = self.ended? - self.started?;
      length.is_positive().then_some(length)
   }
}

/// A Space's page data from `AudioSpaceById`, without its playlist.
fn watched_space(id: &str, space: &AudioSpace) -> WatchedSpace {
   let default_metadata = AudioSpaceMetadata::default();
   let metadata = space.metadata.as_ref().unwrap_or(&default_metadata);
   let host_handle = metadata
      .creator_results
      .as_ref()
      .and_then(|results| results.result.as_deref())
      .and_then(|user| {
         user
            .core
            .as_ref()
            .and_then(|core| core.screen_name.as_deref())
            .or_else(|| user.legacy.as_ref()?.screen_name.as_deref())
      })
      .unwrap_or_default();
   let host = audio_space_host(metadata);

   let participants = space.participants.as_ref();
   let admins = participants.map_or(&[][..], |people| people.admins.as_slice());
   let speakers = participants.map_or(&[][..], |people| people.speakers.as_slice());
   let speaker = |person: &AudioSpaceParticipant, role: &'static str| {
      let username = person.twitter_screen_name.clone().unwrap_or_default();
      (!username.is_empty()).then(|| {
         SpaceSpeaker {
            name: person
               .display_name
               .clone()
               .filter(|name| !name.is_empty())
               .unwrap_or_else(|| username.clone()),
            avatar: person
               .avatar_url
               .as_deref()
               .unwrap_or_default()
               .replace("_normal", "_bigger"),
            verified: person.is_verified.unwrap_or(false),
            role,
            username,
         }
      })
   };
   let on_stage = admins
      .iter()
      .filter_map(|admin| {
         let hosting = admin
            .twitter_screen_name
            .as_deref()
            .is_some_and(|name| !host_handle.is_empty() && name.eq_ignore_ascii_case(host_handle));
         speaker(admin, if hosting { "Host" } else { "Co-host" })
      })
      .chain(speakers.iter().filter_map(|person| speaker(person, "")))
      .collect();

   let title = metadata
      .title
      .clone()
      .filter(|title| !title.trim().is_empty())
      .unwrap_or_else(|| {
         if host_handle.is_empty() {
            "Space".to_owned()
         } else {
            format!("@{host_handle}'s Space")
         }
      });

   WatchedSpace {
      id: metadata
         .rest_id
         .clone()
         .filter(|rest_id| !rest_id.is_empty())
         .unwrap_or_else(|| id.to_owned()),
      title,
      state: metadata.state.clone().unwrap_or_default(),
      status_line: audio_space_status(metadata),
      host: if host == "X Space" {
         String::new()
      } else {
         host
      },
      listeners: metadata.total_live_listeners.unwrap_or(0),
      replays: metadata.total_replay_watched.unwrap_or(0),
      replay: metadata.is_space_available_for_replay.unwrap_or(false),
      started: metadata.started_at.and_then(millis_to_time),
      ended: metadata.ended_at.and_then(millis_to_time),
      speakers: on_stage,
      m3u8: String::new(),
   }
}

#[cfg(test)]
mod first_page_tests {
   use super::{
      Error,
      FirstPage,
      PostsCursor,
      Route,
      Timeline,
      Tweet,
      User,
      recheck_empty,
      secondary_route,
      tag_cursor,
      user_has_no_timeline_posts,
   };

   #[test]
   fn a_fallback_cursor_comes_back_to_its_own_timeline() {
      let originals = tag_cursor(
         Timeline {
            top: Some("top".into()),
            bottom: Some("DAABCgAB".into()),
            ..Timeline::default()
         },
         PostsCursor::ORIGINALS,
      );
      assert_eq!(originals.top, None);
      let next = originals.bottom.as_deref().unwrap();
      assert_eq!(PostsCursor::parse(next), PostsCursor::Originals("DAABCgAB"));

      let replies = tag_cursor(
         Timeline {
            bottom: Some("HBaAgL".into()),
            ..Timeline::default()
         },
         PostsCursor::REPLIES,
      );
      assert_eq!(
         PostsCursor::parse(replies.bottom.as_deref().unwrap()),
         PostsCursor::Replies("HBaAgL")
      );
   }

   #[test]
   fn an_untagged_cursor_is_user_tweets() {
      assert_eq!(
         PostsCursor::parse("DAABCgAB"),
         PostsCursor::Tweets("DAABCgAB")
      );
   }

   #[test]
   fn the_last_page_of_a_fallback_stays_the_last() {
      let last = tag_cursor(Timeline::default(), PostsCursor::ORIGINALS);
      assert_eq!(last.bottom, None);
   }

   fn page(pinned: &[bool]) -> Timeline {
      Timeline {
         content: pinned
            .iter()
            .map(|&pinned| {
               vec![Tweet {
                  pinned,
                  ..Tweet::default()
               }]
            })
            .collect(),
         ..Timeline::default()
      }
   }

   #[test]
   fn a_page_with_posts_settles_at_once() {
      let mut first = FirstPage::default();
      assert!(matches!(first.hear(Ok(page(&[true, false]))), Some(Ok(_))));
   }

   #[test]
   fn one_empty_answer_asks_the_next_route() {
      let mut first = FirstPage::default();
      assert!(first.hear(Ok(page(&[]))).is_none());
      assert!(matches!(first.hear(Ok(page(&[false]))), Some(Ok(tl)) if tl.has_posts()));
   }

   #[test]
   fn a_pin_alone_is_an_empty_answer() {
      let mut first = FirstPage::default();
      assert!(first.hear(Ok(page(&[true]))).is_none());
   }

   #[test]
   fn two_empty_answers_are_believed() {
      let mut first = FirstPage::default();
      assert!(first.hear(Ok(page(&[true]))).is_none());
      assert!(matches!(first.hear(Ok(page(&[]))), Some(Ok(tl)) if !tl.has_posts()));
   }

   #[test]
   fn an_unconfirmed_empty_answer_is_not_shown() {
      let mut first = FirstPage::default();
      assert!(first.hear(Ok(page(&[]))).is_none());
      assert!(first.hear(Err(Error::RateLimited)).is_none());
      assert!(matches!(first.unsettled(), Error::TransientUpstream));
   }

   #[test]
   fn quota_everywhere_is_still_a_rate_limit() {
      let mut first = FirstPage::default();
      assert!(first.hear(Err(Error::RateLimited)).is_none());
      assert!(matches!(first.unsettled(), Error::RateLimited));
   }

   #[test]
   fn a_shed_call_is_not_reported_as_a_rate_limit() {
      let mut first = FirstPage::default();
      assert!(first.hear(Err(Error::TransientUpstream)).is_none());
      assert!(matches!(first.unsettled(), Error::TransientUpstream));
   }

   #[test]
   fn an_answer_about_the_account_ends_the_ladder() {
      let mut first = FirstPage::default();
      assert!(first.hear(Ok(page(&[]))).is_none());
      let settled = first.hear(Err(Error::UserSuspended("x".into())));
      assert!(matches!(settled, Some(Err(Error::UserSuspended(_)))));
   }

   #[tokio::test]
   async fn a_denial_stops_alternate_routes_even_when_confirming_an_empty_page() {
      assert!(!super::ApiClient::pool_unavailable(&Error::UpstreamForbidden));
      let mut first = FirstPage::default();
      assert!(matches!(
         first.hear(Err(Error::UpstreamForbidden)),
         Some(Err(Error::UpstreamForbidden))
      ));
      let checked = recheck_empty(Ok(page(&[])), || async { Err(Error::UpstreamForbidden) }).await;
      assert!(matches!(checked, Err(Error::UpstreamForbidden)));
   }

   #[tokio::test]
   async fn a_tab_with_posts_is_not_asked_again() {
      let shown = recheck_empty(Ok(page(&[false])), || {
         async { panic!("asked X again for a page that had posts") }
      })
      .await;
      assert!(matches!(shown, Ok(tl) if tl.has_posts()));
   }

   #[tokio::test]
   async fn an_error_is_not_asked_again() {
      let shown = recheck_empty(Err(Error::RateLimited), || {
         async { panic!("asked X again after the request layer gave up") }
      })
      .await;
      assert!(matches!(shown, Err(Error::RateLimited)));
   }

   #[tokio::test]
   async fn a_pin_only_tab_is_asked_again() {
      let shown = recheck_empty(Ok(page(&[true])), || async { Ok(page(&[true, false])) }).await;
      assert!(matches!(shown, Ok(tl) if tl.has_posts()));
   }

   #[tokio::test]
   async fn a_tab_empty_twice_is_believed() {
      let shown = recheck_empty(Ok(page(&[])), || async { Ok(page(&[])) }).await;
      assert!(matches!(shown, Ok(tl) if !tl.has_posts()));
   }

   #[tokio::test]
   async fn an_empty_tab_whose_recheck_fails_asks_for_a_refresh() {
      let shown = recheck_empty(Ok(page(&[])), || async { Err(Error::RateLimited) }).await;
      assert!(matches!(shown, Err(Error::TransientUpstream)));
   }

   #[test]
   fn empty_primary_answer_routes_verification_without_fallback_credit() {
      assert_eq!(
         secondary_route(true, Route::Originals),
         Route::EmptyVerified
      );
      assert_eq!(secondary_route(true, Route::Replies), Route::EmptyVerified);
      assert_eq!(secondary_route(false, Route::Originals), Route::Originals);
      assert_eq!(secondary_route(false, Route::Replies), Route::Replies);
   }

   #[test]
   fn highlights_do_not_change_whether_the_regular_timeline_is_empty() {
      let empty_user = User {
         followers: 120,
         following: 45,
         likes: 300,
         ..User::default()
      };
      assert!(user_has_no_timeline_posts(&empty_user));

      assert!(!user_has_no_timeline_posts(&User {
         tweets: 1,
         ..User::default()
      }));
      assert!(!user_has_no_timeline_posts(&User {
         media: 1,
         ..User::default()
      }));
      assert!(!user_has_no_timeline_posts(&User {
         pinned_tweet: 12_345,
         ..User::default()
      }));
      assert!(user_has_no_timeline_posts(&User {
         has_highlights: true,
         ..User::default()
      }));
   }
}

/// The pages and their quirks are X's of 2026-12-22.
#[cfg(test)]
mod replies_tab_tests {
   use std::{
      future::{
         Ready,
         ready,
      },
      sync::atomic::{
         AtomicUsize,
         Ordering,
      },
   };

   use super::{
      Error,
      Result,
      Timeline,
      Tweet,
      posts_and_replies,
   };

   // From @tim_cook, newest first. The reply is under the post it answers.
   const DEC_15: i64 = 2_132_811_255_551_262_838;
   const DEC_14: i64 = 2_132_442_497_850_679_596;
   const DEC_5: i64 = 2_129_263_701_010_317_638;
   const REPLY: [i64; 2] = [2_119_837_937_466_786_073, 2_119_960_316_960_534_878];
   const NOV_9: i64 = 2_119_787_912_824_770_607;

   /// A cursor as X writes one, with the post it stands on in it as text.
   fn standing_on(post: i64) -> String {
      data_encoding::BASE64URL_NOPAD.encode(format!("\u{c}{post}\u{8}").as_bytes())
   }

   fn page(groups: &[&[i64]], next: Option<i64>) -> Timeline {
      let post = |&id: &i64| {
         Tweet {
            id,
            ..Tweet::default()
         }
      };
      Timeline {
         content: groups
            .iter()
            .map(|ids| ids.iter().map(post).collect())
            .collect(),
         bottom: next.map(standing_on),
         ..Timeline::default()
      }
   }

   fn ids(page: &Timeline) -> Vec<Vec<i64>> {
      page
         .content
         .iter()
         .map(|group| group.iter().map(|tweet| tweet.id).collect())
         .collect()
   }

   fn unasked(_: Option<&str>) -> Ready<Result<Timeline>> {
      unreachable!("asked the wrong timeline")
   }

   #[tokio::test]
   async fn the_tab_shows_an_accounts_posts_among_its_replies() {
      let groups: [&[i64]; 5] = [&[DEC_15], &[DEC_14], &[DEC_5], &REPLY, &[NOV_9]];
      let all = |cursor: Option<&str>| {
         assert_eq!(cursor, None);
         ready(Ok(page(&groups, Some(NOV_9))))
      };
      // `?cursor=` is stored as the first page, so it has to be the same page.
      for first in [None, Some("")] {
         let shown = posts_and_replies(first, all, unasked).await.unwrap();
         assert_eq!(ids(&shown), groups);
         assert_eq!(shown.bottom, Some(format!("v2:{}", standing_on(NOV_9))));
      }
   }

   #[tokio::test]
   async fn a_cursor_goes_back_to_the_timeline_it_came_from() {
      let next = standing_on(DEC_14);
      let answer = |cursor: Option<&str>| {
         assert_eq!(cursor, Some(next.as_str()));
         ready(Ok(page(&[&[DEC_5]], Some(DEC_5))))
      };
      let tagged = format!("v2:{next}");
      let below = posts_and_replies(Some(&tagged), answer, unasked)
         .await
         .unwrap();
      assert_eq!(below.bottom, Some(format!("v2:{}", standing_on(DEC_5))));
      // Links from before V2 was asked first carry the other timeline's.
      let old = posts_and_replies(Some(&next), unasked, answer)
         .await
         .unwrap();
      assert_eq!(old.bottom, Some(standing_on(DEC_5)));
   }

   #[tokio::test]
   async fn a_later_page_drops_the_pin_and_keeps_a_threads_first_post() {
      // The first page ended inside a thread of @OpenAI's. The next one has
      // the rest of it, under the post that began it.
      let below = format!("v2:{}", standing_on(2_133_960_982_728_946_135));
      let thread = [2_133_960_979_360_985_268, 2_133_960_980_988_342_624];
      // Old enough that the cursor alone would let it through.
      let pin = 1_002_103_360_646_823_936;
      let all = |_: Option<&str>| {
         let mut answer = page(&[&[pin], &thread, &[DEC_15]], Some(DEC_15));
         answer.content[0][0].pinned = true;
         ready(Ok(answer))
      };
      let shown = posts_and_replies(Some(&below), all, unasked).await.unwrap();
      assert_eq!(ids(&shown), [&thread[..], &[DEC_15]]);
   }

   #[tokio::test]
   async fn a_blank_later_page_is_asked_for_once_more() {
      // X sent no posts and the cursor it was given, then the page itself.
      let below = format!("v2:{}", standing_on(DEC_14));
      let blank = || page(&[], Some(DEC_14));
      for (second, found) in [
         (page(&[&[DEC_5]], Some(DEC_5)), true),
         // Blank both times is the end, and offers no cursor to go round on.
         (blank(), false),
      ] {
         let asked = AtomicUsize::new(0);
         let all = |_: Option<&str>| {
            let first = asked.fetch_add(1, Ordering::Relaxed) == 0;
            ready(Ok(if first { blank() } else { second.clone() }))
         };
         let shown = posts_and_replies(Some(&below), all, unasked).await.unwrap();
         assert_eq!(asked.load(Ordering::Relaxed), 2);
         assert_eq!(shown.has_posts(), found);
         assert_eq!(shown.bottom.is_some(), found);
      }
   }

   #[tokio::test]
   async fn the_replies_alone_only_stand_in_for_an_answer_x_did_not_give() {
      let found = |_: Option<&str>| ready(Ok(page(&[&REPLY], Some(REPLY[1]))));
      let nothing = |_: Option<&str>| ready(Ok(page(&[], None)));
      let limited = |_: Option<&str>| ready(Err(Error::RateLimited));
      let suspended = |_: Option<&str>| ready(Err(Error::UserSuspended("x".into())));

      // Their cursor is untagged, so the next page is asked of them again.
      let stand_in = posts_and_replies(None, limited, found).await.unwrap();
      assert_eq!(stand_in.bottom, Some(standing_on(REPLY[1])));

      // An account with nothing in both has no replies either.
      let empty = posts_and_replies(None, nothing, unasked).await.unwrap();
      assert!(!empty.has_posts());
      let gone = posts_and_replies(None, suspended, unasked).await;
      assert!(matches!(gone, Err(Error::UserSuspended(_))));

      // No replies says nothing of the posts X did not send.
      let unknown = posts_and_replies(None, limited, nothing).await;
      assert!(matches!(unknown, Err(Error::TransientUpstream)));
      let spent = posts_and_replies(None, limited, limited).await;
      assert!(matches!(spent, Err(Error::RateLimited)));
   }
}

#[cfg(test)]
mod raw_search_tests {
   use super::{
      endpoints,
      search_call,
   };

   #[test]
   fn a_raw_search_makes_the_call_its_tab_makes() {
      // What `search` sends for the post tabs and `search_users` for People.
      for product in ["Latest", "Top", "Media", "People"] {
         let (endpoint, vars, features) = search_call("rust", Some("next"), product);
         assert_eq!(endpoint, endpoints::GRAPH_SEARCH_TIMELINE, "{product}");
         assert_eq!(
            vars,
            endpoints::search_vars("rust", Some("next"), product),
            "{product}"
         );
         assert_eq!(features, endpoints::SEARCH_FEATURES, "{product}");
      }
      // What `search_lists` sends.
      let (endpoint, vars, features) = search_call("rust", None, "Lists");
      assert_eq!(endpoint, endpoints::GRAPH_SEARCH_LISTS);
      assert_eq!(vars, endpoints::search_list_vars("rust", None));
      assert_eq!(features, endpoints::LIST_SEARCH_FEATURES);
   }
}

#[cfg(test)]
mod hinted_profile_tests {
   use std::{
      sync::atomic::{
         AtomicBool,
         Ordering,
      },
      time::{
         Duration,
         Instant,
      },
   };

   use tokio::time::sleep;

   use super::{
      Error,
      HintedOutcome,
      Result,
      User,
      race_hinted_user,
   };

   fn sample_user(id: &str, tweets: i64, media: i64) -> User {
      User {
         id: id.to_owned(),
         username: "alice".to_owned(),
         fullname: "Alice".to_owned(),
         tweets,
         media,
         ..User::default()
      }
   }

   async fn slow_tweets() -> Result<&'static str> {
      sleep(Duration::from_secs(5)).await;
      Ok("late")
   }

   #[tokio::test]
   async fn user_error_short_circuits_without_waiting_for_tweets() {
      let started = Instant::now();
      let result = race_hinted_user(
         "100",
         None,
         true,
         async { Err(Error::UserNotFound("gone".into())) },
         slow_tweets(),
         || {},
      )
      .await;
      assert!(matches!(result, Err(Error::UserNotFound(_))));
      assert!(started.elapsed() < Duration::from_secs(1));
   }

   #[tokio::test]
   async fn neither_a_known_profile_nor_a_reassigned_handle_can_replace_a_denial() {
      let known = sample_user("100", 5, 2);
      let refused_user = race_hinted_user(
         "100",
         Some(&known),
         true,
         async { Err(Error::UpstreamForbidden) },
         async { Ok(()) },
         || {},
      )
      .await;
      assert!(matches!(refused_user, Err(Error::UpstreamForbidden)));

      let refused_posts = race_hinted_user(
         "100",
         None,
         true,
         async {
            tokio::task::yield_now().await;
            Ok(sample_user("200", 5, 2))
         },
         async { Err::<(), _>(Error::UpstreamForbidden) },
         || {},
      )
      .await;
      assert!(matches!(refused_posts, Err(Error::UpstreamForbidden)));
   }

   #[tokio::test]
   async fn protected_and_empty_users_short_circuit_tweets() {
      let mut protected = sample_user("100", 50, 10);
      protected.protected = true;
      let protected_started = Instant::now();
      let protected_outcome = race_hinted_user(
         "100",
         None,
         true,
         async move { Ok(protected) },
         slow_tweets(),
         || {},
      )
      .await
      .unwrap();
      assert!(matches!(protected_outcome, HintedOutcome::UserOnly(user) if user.protected));
      assert!(protected_started.elapsed() < Duration::from_secs(1));

      let empty = sample_user("100", 0, 0);
      let empty_started = Instant::now();
      let empty_outcome = race_hinted_user(
         "100",
         None,
         true,
         async move { Ok(empty) },
         slow_tweets(),
         || {},
      )
      .await
      .unwrap();
      assert!(matches!(empty_outcome, HintedOutcome::UserOnly(user) if user.tweets == 0));
      assert!(empty_started.elapsed() < Duration::from_secs(1));
   }

   #[tokio::test]
   async fn reassigned_user_id_short_circuits_wrong_tweets() {
      let started = Instant::now();
      let outcome = race_hinted_user(
         "100",
         None,
         true,
         async { Ok(sample_user("200", 12, 3)) },
         slow_tweets(),
         || {},
      )
      .await
      .unwrap();
      assert!(matches!(outcome, HintedOutcome::Reassigned(user) if user.id == "200"));
      assert!(started.elapsed() < Duration::from_secs(1));
   }

   #[tokio::test]
   async fn zero_media_user_cancels_media_before_tweets_complete() {
      let cancelled = AtomicBool::new(false);
      let outcome = race_hinted_user(
         "100",
         None,
         true,
         async { Ok(sample_user("100", 12, 0)) },
         async {
            sleep(Duration::from_millis(20)).await;
            Ok("posts")
         },
         || cancelled.store(true, Ordering::Relaxed),
      )
      .await
      .unwrap();
      assert!(cancelled.load(Ordering::Relaxed));
      match outcome {
         HintedOutcome::Matched { tweets, .. } => assert_eq!((*tweets).unwrap(), "posts"),
         HintedOutcome::UserOnly(_) | HintedOutcome::Reassigned(_) => {
            unreachable!("expected matched outcome");
         },
      }
   }

   #[tokio::test]
   async fn tweets_finishing_first_still_applies_user_checks() {
      let reassigned_outcome = race_hinted_user(
         "100",
         None,
         true,
         async {
            sleep(Duration::from_millis(15)).await;
            Ok(sample_user("200", 5, 1))
         },
         async { Ok("stale") },
         || {},
      )
      .await
      .unwrap();
      assert!(matches!(reassigned_outcome, HintedOutcome::Reassigned(user) if user.id == "200"));

      let fallback = sample_user("100", 5, 2);
      let fallback_outcome = race_hinted_user(
         "100",
         Some(&fallback),
         true,
         async {
            sleep(Duration::from_millis(15)).await;
            Err(Error::TransientUpstream)
         },
         async { Ok("ok") },
         || {},
      )
      .await
      .unwrap();
      match fallback_outcome {
         HintedOutcome::Matched { tweets, .. } => assert_eq!((*tweets).unwrap(), "ok"),
         HintedOutcome::UserOnly(_) | HintedOutcome::Reassigned(_) => {
            unreachable!("expected matched outcome");
         },
      }
   }
}

#[cfg(test)]
mod broadcast_tests {
   use serde_json::json;

   use super::{
      BroadcastQueryData,
      Error,
      LiveStreamStatus,
      stream_playlist,
      watched_broadcast,
   };
   use crate::api::schema::GqlResponse;

   const ID: &str = "2rJRYjqaenZgAn";
   const MASTER: &str =
      "https://prod-fastly-p.video.pscp.tv/Transcoding/v1/hls/test/master.m3u8?type=replay";

   fn metadata(state: &str, replay: bool, key: Option<&str>) -> BroadcastQueryData {
      let envelope: GqlResponse<BroadcastQueryData> = serde_json::from_value(json!({
         "data":{"broadcast":{
            "id":"opaque", "broadcast_id":ID, "state":state, "status":"NROL-53 Mission",
            "available_for_replay":replay, "media_key":key, "image_url":"https://video.pscp.tv/poster.jpg",
            "total_watching":"26", "total_watched":276417,
            "user_results":{"result":{"core":{"screen_name":"host","name":"Example Host"}}}
         }}
      }))
      .unwrap();
      envelope.data.unwrap()
   }

   fn source(direct: &str, location: &str) -> LiveStreamStatus {
      serde_json::from_value(json!({"source":{
         "noRedirectPlaybackUrl":direct, "location":location, "streamType":"HLS"
      }}))
      .unwrap()
   }

   fn with_card(mut data: BroadcastQueryData, id: &str, key: &str) -> BroadcastQueryData {
      data.broadcast.as_mut().unwrap().tweet_results = Some(
         serde_json::from_value(json!({
            "result":{"card":{"legacy":{"binding_values":[
               {"key":"broadcast_id","value":{"string_value":id}},
               {"key":"broadcast_media_key","value":{"string_value":key}}
            ]}}}
         }))
         .unwrap(),
      );
      data
   }

   #[tokio::test]
   async fn broadcast_query_supplies_the_replay_key_and_host() {
      let data = with_card(metadata("Ended", true, Some("13_42")), ID, "13_99");
      let replay = watched_broadcast(ID, data, async |key| {
         assert_eq!(key, "13_42");
         Ok(source(MASTER, "https://video.pscp.tv/other.m3u8"))
      })
      .await
      .unwrap();
      assert_eq!(replay.id, ID);
      assert_eq!(replay.title, "NROL-53 Mission");
      assert_eq!(replay.username, "host");
      assert_eq!(replay.display_name, "Example Host");
      assert_eq!(replay.watched, 276_417);
      assert!(replay.status_line.starts_with("Replay available"));
      assert_eq!(replay.m3u8, MASTER);
      assert!(!replay.is_live());
      assert!(!replay.needs_playlist());
   }

   #[tokio::test]
   async fn a_matching_broadcast_card_can_restore_playback() {
      for missing in [None, Some(""), Some("invalid/key")] {
         let data = with_card(metadata("Ended", true, missing), ID, "13_42");
         let replay = watched_broadcast(ID, data, async |key| {
            assert_eq!(key, "13_42");
            Ok(source("", MASTER))
         })
         .await
         .unwrap();
         assert_eq!(replay.m3u8, MASTER);
      }
   }

   #[tokio::test]
   async fn a_live_broadcast_does_not_require_a_replay() {
      let data = metadata("Running", false, Some("13_1"));
      let live = watched_broadcast(ID, data, async |_| {
         Ok(source("", "https://video.pscp.tv/live.m3u8"))
      })
      .await
      .unwrap();
      assert!(live.is_live());
      assert_eq!(live.status_line, "Live now · 26 watching");
      assert_eq!(live.m3u8, "https://video.pscp.tv/live.m3u8");
   }

   #[tokio::test]
   async fn inactive_broadcasts_do_not_request_a_stream() {
      for data in [
         metadata("ENDED", false, None),
         metadata("Scheduled", true, None),
      ] {
         let page = watched_broadcast(ID, data, async |_| unreachable!())
            .await
            .unwrap();
         assert!(page.m3u8.is_empty());
         assert!(!page.needs_playlist());
      }
   }

   #[tokio::test]
   async fn missing_or_unrelated_keys_leave_a_retryable_preview() {
      for data in [
         metadata("Ended", true, None),
         metadata("Running", false, Some("")),
         metadata("Ended", true, Some("13_1?other")),
         with_card(metadata("Ended", true, None), "other", "13_42"),
         with_card(metadata("Ended", true, None), ID, "invalid/key"),
      ] {
         let page = watched_broadcast(ID, data, async |_| unreachable!())
            .await
            .unwrap();
         assert!(page.needs_playlist());
         assert_eq!(page.title, "NROL-53 Mission");
         assert_eq!(page.thumb, "https://video.pscp.tv/poster.jpg");
      }
   }

   #[tokio::test]
   async fn playlist_failure_keeps_metadata_but_denials_and_limits_propagate() {
      let replay = || metadata("Ended", true, Some("13_42"));
      for failure in [
         Ok(LiveStreamStatus::default()),
         Ok(source("https://example.org/not-allowed.m3u8", "")),
         Err(Error::NotFound("stream".into())),
         Err(Error::TransientUpstream),
      ] {
         let page = watched_broadcast(ID, replay(), async |_| failure)
            .await
            .unwrap();
         assert!(page.needs_playlist());
         assert_eq!(page.username, "host");
         assert_eq!(page.watched, 276_417);
      }
      let denied = watched_broadcast(ID, replay(), async |_| Err(Error::UpstreamForbidden)).await;
      assert!(matches!(denied, Err(Error::UpstreamForbidden)));
      let limited = watched_broadcast(ID, replay(), async |_| Err(Error::RateLimited)).await;
      assert!(matches!(limited, Err(Error::RateLimited)));
      let other = watched_broadcast("other", replay(), async |_| unreachable!()).await;
      assert!(matches!(other, Err(Error::TransientUpstream)));
      let absent =
         watched_broadcast(ID, BroadcastQueryData::default(), async |_| unreachable!()).await;
      assert!(matches!(absent, Err(Error::NotFound(_))));
   }

   #[test]
   fn only_a_playlist_the_relay_accepts_can_be_selected() {
      for bad in [
         "https://example.org/a.m3u8",
         "http://video.pscp.tv/a.m3u8",
         "https://video.pscp.tv/a.ts",
      ] {
         assert_eq!(
            stream_playlist(source(bad, MASTER)).as_deref(),
            Some(MASTER)
         );
         assert!(stream_playlist(source(bad, "")).is_none());
      }
   }
}

#[cfg(test)]
mod space_tests {
   use time::macros::datetime;

   use super::{
      AudioSpaceData,
      SpaceSpeaker,
      WatchedSpace,
      watched_space,
   };

   /// `AudioSpaceById` for a recorded Space, cut down to the fields read.
   const RECORDED: &str = r#"{"audioSpace":{
      "metadata":{
         "rest_id":"1zqKVYAQOrmxB",
         "state":"Ended",
         "title":"A long conversation",
         "media_key":"28_1849970271714934785",
         "created_at":1729902258207,
         "started_at":1729902261166,
         "ended_at":"1729912093104",
         "is_space_available_for_replay":true,
         "total_live_listeners":65092,
         "total_replay_watched":16892,
         "creator_results":{"result":{"__typename":"User","rest_id":"1",
            "core":{"screen_name":"TheHost","name":"The Host"}}}},
      "participants":{"total":0,
         "admins":[
            {"avatar_url":"https://pbs.twimg.com/profile_images/1/a_normal.jpg",
             "display_name":"The Host","is_verified":true,"periscope_user_id":"x",
             "twitter_screen_name":"thehost","user_results":{"rest_id":"1"}},
            {"avatar_url":"https://pbs.twimg.com/profile_images/2/b_normal.jpg",
             "display_name":"","is_verified":false,"twitter_screen_name":"cohost"}],
         "speakers":[
            {"avatar_url":"https://pbs.twimg.com/profile_images/3/c_normal.jpg",
             "display_name":"A Speaker","is_verified":true,"start":1729902512815,
             "twitter_screen_name":"speaker"},
            {"display_name":"No handle"}],
         "listeners":[]}}}"#;

   fn space(body: &str) -> WatchedSpace {
      let data: AudioSpaceData = serde_json::from_str(body).expect("an AudioSpaceById answer");
      watched_space("fallback", &data.audio_space.expect("a space"))
   }

   #[test]
   fn a_recorded_space_keeps_its_times_counts_and_stage() {
      let space = space(RECORDED);
      assert_eq!(space.id, "1zqKVYAQOrmxB");
      assert_eq!(space.title, "A long conversation");
      assert_eq!(space.state, "Ended");
      assert!(space.has_ended() && space.replay && space.has_audio() && !space.is_live());
      assert_eq!(space.listeners, 65_092);
      assert_eq!(space.replays, 16_892);
      assert_eq!(space.status_line, "Replay available · 16.9K plays");
      assert_eq!(space.host, "Hosted by The Host (@TheHost)");
      // `started_at` is a number and `ended_at` a string; both are read.
      assert_eq!(space.started, Some(datetime!(2024-10-26 0:24:21 UTC)));
      assert_eq!(space.ended, Some(datetime!(2024-10-26 3:08:13 UTC)));
      assert_eq!(
         space.length().map(time::Duration::whole_seconds),
         Some(9832)
      );
      // The playlist is a second call, made only by `get_space`.
      assert_eq!(space.m3u8, "");

      assert_eq!(space.speakers, [
         SpaceSpeaker {
            username: "thehost".to_owned(),
            name:     "The Host".to_owned(),
            avatar:   "https://pbs.twimg.com/profile_images/1/a_bigger.jpg".to_owned(),
            verified: true,
            role:     "Host",
         },
         // A name left empty falls back to the handle.
         SpaceSpeaker {
            username: "cohost".to_owned(),
            name:     "cohost".to_owned(),
            avatar:   "https://pbs.twimg.com/profile_images/2/b_bigger.jpg".to_owned(),
            verified: false,
            role:     "Co-host",
         },
         SpaceSpeaker {
            username: "speaker".to_owned(),
            name:     "A Speaker".to_owned(),
            avatar:   "https://pbs.twimg.com/profile_images/3/c_bigger.jpg".to_owned(),
            verified: true,
            role:     "",
         },
      ]);
   }

   #[test]
   fn only_a_space_on_air_or_recorded_has_audio() {
      let with = |state: &str, replay: bool| {
         space(&format!(
            r#"{{"audioSpace":{{"metadata":{{"rest_id":"1A","state":"{state}",
               "is_space_available_for_replay":{replay}}}}}}}"#
         ))
      };
      assert!(with("Running", false).has_audio());
      assert!(with("Ended", true).has_audio());
      assert!(with("TimedOut", true).has_audio());
      assert!(!with("Ended", false).has_audio());
      assert!(!with("NotStarted", true).has_audio());
      assert!(!with("Canceled", false).has_audio());
   }

   #[test]
   fn an_untitled_space_is_named_for_its_host() {
      let untitled = space(
         r#"{"audioSpace":{"metadata":{"state":"Running","title":" ",
            "creator_results":{"result":{"__typename":"User","rest_id":"1",
               "core":{"screen_name":"host","name":"Host"}}}}}}"#,
      );
      assert_eq!(untitled.title, "@host's Space");
      // Without an id of its own the one asked for is kept.
      assert_eq!(untitled.id, "fallback");
      assert_eq!(untitled.status_line, "Live now");
      assert_eq!(untitled.speakers, []);

      let anonymous = space(r#"{"audioSpace":{"metadata":{"state":"Ended"}}}"#);
      assert_eq!(anonymous.title, "Space");
      assert_eq!(anonymous.host, "");
      assert!(anonymous.length().is_none());
   }
}
