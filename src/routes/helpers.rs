use std::{
   collections::{
      BTreeMap,
      HashMap,
      HashSet,
   },
   future::Future,
   iter,
   sync::{
      LazyLock,
      RwLock,
   },
   time::{
      Duration,
      Instant,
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
      IntoResponse as _,
      Response,
   },
};
use tokio::{
   sync::Semaphore,
   time::timeout,
};

use crate::{
   AppState,
   api::{
      ApiClient,
      OpenProfile,
      parse_tweets_by_ids,
   },
   cache::ids,
   config::Config,
   error::{
      Error,
      Result,
   },
   search_gate::SearchSource,
   stats::DegradedEvent,
   store::{
      Answer,
      Audit,
      FIRST_PAGE_FOR,
      FirstPage,
      GoodFor,
      KeptAnswer,
      LATER_PAGE_FOR,
      Page,
      PageStore,
      SEARCH_FIRST_FOR,
      keys as store_keys,
      posted,
   },
   types::{
      AccountContext,
      Conversation,
      List,
      PaginatedResult,
      PhotoRail,
      Profile,
      Timeline,
      Translation,
      Tweet,
      Tweets,
      User,
      valid_timeline_cursor,
   },
   views::{
      layout,
      search::SearchNotice,
   },
};

/// Default Cloudflare edge TTL (seconds) for cacheable HTML/RSS pages.
pub const DEFAULT_EDGE_TTL: u64 = 120;
/// Cloudflare edge TTL (seconds) for paginated cursor pages whose entries
/// stay fixed at their cursor position.
pub const CURSOR_EDGE_TTL: u64 = 1800;
/// Cloudflare edge TTL (seconds) for quiet profiles served unasked from the
/// page store (silent for a week or more).
pub const QUIET_PROFILE_EDGE_TTL: u64 = 600;

/// Age-aware Cloudflare edge TTL (seconds) for a post or its retweeters page,
/// derived from the post's Snowflake id.
#[must_use]
pub fn post_edge_ttl(id: &str) -> u64 {
   let Ok(numeric) = id.parse::<i64>() else {
      return DEFAULT_EDGE_TTL;
   };
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   let age = (now - posted(numeric)).max(0);
   if age < 3600 {
      120
   } else if age < 24 * 3600 {
      300
   } else if age < 7 * 24 * 3600 {
      1800
   } else {
      3600
   }
}

/// Set `Cloudflare-CDN-Cache-Control: max-age={seconds}` on a cacheable 200
/// response so Cloudflare caches it at the edge without altering browser
/// `Cache-Control`. Does nothing on non-200 responses, responses with
/// `Set-Cookie`, or responses that already declare `no-store`/`private` or a
/// CDN cache header.
pub fn set_edge_ttl(response: &mut Response, seconds: u64) {
   if response.status() != StatusCode::OK {
      return;
   }
   let headers = response.headers();
   if headers.contains_key(header::SET_COOKIE)
      || headers.contains_key("cloudflare-cdn-cache-control")
      || headers.contains_key("cdn-cache-control")
   {
      return;
   }
   if let Some(cc) = headers
      .get(header::CACHE_CONTROL)
      .and_then(|value| value.to_str().ok())
   {
      let lower = cc.to_ascii_lowercase();
      if lower.contains("no-store") || lower.contains("private") || lower.contains("no-cache") {
         return;
      }
   }
   if let Ok(value) = HeaderValue::from_str(&format!("max-age={seconds}")) {
      response
         .headers_mut()
         .insert("cloudflare-cdn-cache-control", value);
   }
}

/// Neither an inconclusive empty page nor a short-lived memory marker may
/// become a longer-lived response in a browser or shared cache.
pub fn set_tab_cache(response: &mut Response, kind: &str, empty: bool, edge_ttl: Option<u64>) {
   if kind == "reposts" && empty {
      super::import::no_store(response.headers_mut());
   } else if let Some(seconds) = edge_ttl {
      set_edge_ttl(response, seconds);
   }
}

/// Parse a numeric X id into `i64` for store owner / post-age parameters.
pub fn numeric_owner(id: &str) -> Option<i64> {
   id.parse::<i64>().ok()
}

/// The account `username` names, as far as the id directory knows it.
pub async fn known_owner(username: &str) -> Option<i64> {
   ids::find(username).await.and_then(|id| numeric_owner(&id))
}

/// Stub carrying `id` from the Postgres `user_ids` directory so tweets can
/// start in the same wave as `UserByScreenName`.
pub async fn user_hint(username: &str) -> Option<User> {
   let id = ids::find(username).await?;
   Some(User {
      id,
      username: username.to_owned(),
      ..User::default()
   })
}

/// Persist the bidirectional id mapping in the Postgres `user_ids` directory.
pub fn remember_user_id(_state: &AppState, user: &User) {
   if user.id.is_empty() || user.username.is_empty() {
      return;
   }
   ids::remember(&user.username, &user.id);
}

/// User ids known to have published at least one article (in-memory index so
/// every profile view does not run a Postgres lookup for `articles`).
static KNOWN_ARTICLES: LazyLock<RwLock<HashSet<i64>>> =
   LazyLock::new(|| RwLock::new(HashSet::new()));
const MAX_KNOWN_ARTICLES: usize = 200_000;

/// Lowercase handles that have an `AccountContext` stored in Postgres `answers`
/// (avoids running a Postgres lookup on every profile view when almost no
/// account has `AboutAccount` stored).
static KNOWN_ABOUT: LazyLock<RwLock<HashSet<String>>> =
   LazyLock::new(|| RwLock::new(HashSet::new()));
const MAX_KNOWN_ABOUT: usize = 200_000;

/// Record whether `user_id` has published articles, learned when its Articles
/// tab was read.
pub fn note_has_articles(user_id: &str, has: bool) {
   let Some(id) = numeric_owner(user_id) else {
      return;
   };
   let Ok(mut set) = KNOWN_ARTICLES.write() else {
      return;
   };
   if has {
      if set.len() < MAX_KNOWN_ARTICLES {
         set.insert(id);
      }
   } else {
      set.remove(&id);
   }
}

/// Note that `username` now has an `AccountContext` stored in Postgres so
/// subsequent profile views will look it up.
pub fn note_known_about(username: &str) {
   if username.is_empty() {
      return;
   }
   let key = username.to_lowercase();
   if KNOWN_ABOUT
      .read()
      .ok()
      .is_some_and(|set| set.contains(&key))
   {
      return;
   }
   if let Ok(mut set) = KNOWN_ABOUT.write()
      && set.len() < MAX_KNOWN_ABOUT
   {
      set.insert(key);
   }
}

/// Whether this account is known to have published an article.
///
/// Checked in memory only: never queries Postgres or X on every profile view.
pub fn user_has_articles(user_id: &str) -> bool {
   let Some(id) = numeric_owner(user_id) else {
      return false;
   };
   KNOWN_ARTICLES
      .read()
      .ok()
      .is_some_and(|set| set.contains(&id))
}

/// What the page store makes of `username`'s first page of posts.
///
/// With a page stored for the account, X is asked for the account record
/// alone, and the stored page is the answer when the record's post count,
/// media count and pinned post are the ones stored with it. That is one call
/// of about a kilobyte in place of three, two of them timelines.
///
/// X is not asked even for the record while it is unlikely to have another
/// page: within a minute of vouching for this one, and for longer when the
/// account had been silent a long time.
///
/// A record X will not send, for want of quota or because it is failing,
/// does not cost the reader the page: the stored one is served as it is.
pub async fn first_page_from_store(state: &AppState, username: &str) -> Result<FirstPage> {
   let Some(found) = state.store.profile(username).await else {
      return Ok(FirstPage::Unknown);
   };
   // A page stored from the replies query hands its cursor to the wrong
   // timeline, and scrolling then repeats the first page. Chrome's profile
   // timeline tags the cursor `originals:`.
   if found
      .bottom_cursor()
      .is_some_and(|cursor| !cursor.starts_with("originals:"))
   {
      return Ok(FirstPage::Unknown);
   }
   let kept = match state.store.unasked(found) {
      Ok(served) => return Ok(served),
      Err(asked_about) => asked_about,
   };
   match user_from_x(state, username).await {
      Ok(user) => Ok(state.store.judge(kept, user)),
      Err(err) => state.store.without_record(kept, &err).ok_or(err),
   }
}

/// A repeated cursor can mean a replay of page one. Do not keep such a
/// response for a day, or reuse one already stored by a previous build.
/// The page may still contain new posts, so discard only the looping link.
pub(super) async fn cached_profile_cursor(
   state: &AppState,
   user_id: &str,
   cursor: &str,
) -> Result<Timeline> {
   if !valid_timeline_cursor(cursor) {
      return Ok(Timeline::default());
   }
   let key = store_keys::profile_cursor(user_id, cursor);
   let owner = numeric_owner(user_id);
   let repeats = |page: &Timeline| page.bottom.as_deref() == Some(cursor);
   let cached = state
      .store
      .answer::<Timeline>(&key, owner, GoodFor::Seconds(LATER_PAGE_FOR))
      .await
      .filter(|answer| !matches!(answer, KeptAnswer::Good(page) if repeats(page)));
   let mut page = state
      .store
      .fetch_after_lookup(
         &key,
         owner,
         cached,
         |page| !repeats(page),
         || state.api.get_user_tweets(user_id, Some(cursor)),
      )
      .await?;
   if repeats(&page) {
      page.bottom = None;
   }
   // A stored continuation can still be the first page, or point back at it.
   // Either one is served again for a day unless it is cut down here.
   page.confine_to_cursor(cursor);
   Ok(page)
}

/// Put a profile that was just served from the page store to X, beside the
/// request, so the store knows how often what it serves is still X's page.
///
/// A page served on the strength of X's account record is checked against
/// X's posts. One served without asking X anything is checked against the
/// account record that was not asked for.
pub fn audit_first_page(state: &AppState, audit: Audit, user: &User, page: &Page) {
   let state = state.clone();
   let user = user.clone();
   let page = page.clone();
   tokio::spawn(async move {
      if audit.unasked() {
         let record = state.api.get_user(&page.user.username).await;
         // A number on the record has moved. Whether the page was wrong is
         // in the posts: a reply moves the count and not the page.
         if state.store.audited_unasked(audit, &page, &record)
            && let Ok(now) = record
         {
            let live = state.api.get_user_tweets(&now.id, None).await.ok();
            state
               .store
               .audited_unasked_posts(audit, &page, &now, live.as_ref());
         }
         return;
      }
      let live = state.api.get_user_tweets(&user.id, None).await.ok();
      state
         .store
         .audited_profile(audit, &page, &user, live.as_ref());
   });
}

/// Keep the profile's first page (and any media page it fetched) in Postgres.
pub fn publish_profile(state: &AppState, open: OpenProfile) -> Profile {
   // The page store keeps every first page X answers. The rail is the one
   // that had landed with the posts; a page read without one says so.
   let rail = (!open.profile.photo_rail.is_empty()).then_some(&open.profile.photo_rail);
   state.store.remember_header(&open.profile.user);
   state
      .store
      .keep_first_page(&open.profile.user, &open.profile.tweets, rail);
   if let Some(ref media) = open.profile.media {
      let media_key = store_keys::tab(&open.profile.user.id, "media", None);
      state
         .store
         .keep_answer(&media_key, numeric_owner(&open.profile.user.id), media);
   }
   remember_user_id(state, &open.profile.user);
   if !state.config.page_store.enabled || state.config.page_store.answer_hours == 0 {
      return open.into_profile();
   }

   // The media request may already be in flight when the posts land. Give
   // it a short, bounded chance to populate the media tab for the next hit.
   // This neither starts a new request nor delays writing the profile.
   let (profile, pending) = open.into_parts();
   if let Some(mut task) = pending {
      static SLOTS: Semaphore = Semaphore::const_new(32);
      let Ok(slot) = SLOTS.try_acquire() else {
         task.abort();
         return profile;
      };
      let store = state.store.clone();
      let id = profile.user.id.clone();
      tokio::spawn(async move {
         match timeout(Duration::from_millis(250), &mut task).await {
            Ok(Ok(Ok(media))) => {
               store.keep_answer(
                  &store_keys::tab(&id, "media", None),
                  numeric_owner(&id),
                  &media,
               );
            },
            Err(_) => task.abort(),
            _ => {},
         }
         drop(slot);
      });
   }
   profile
}

/// Photo rail for a header outside the profile page (replies, reposts,
/// articles, user search). Checks the profile's stored first page and the
/// stored media tab in Postgres before calling `UserMedia`.
pub async fn photo_rail(state: &AppState, username: &str, user_id: &str) -> PhotoRail {
   if let Some(rail) = state.store.photo_rail(username).await {
      return rail;
   }
   let media_key = store_keys::tab(user_id, "media", None);
   let owner = numeric_owner(user_id);
   state
      .store
      .fetch_answer(&media_key, owner, GoodFor::Seconds(FIRST_PAGE_FOR), || {
         state.api.get_user_media(user_id, None)
      })
      .await
      .map(|media| media.photo_rail())
      .unwrap_or_default()
}

/// Share first-page emptiness across HTML, RSS, and the JSON API only when the
/// response explicitly ended the public user's timeline. Never persist empty
/// pages in the general answers table, keep a repeating cursor for a day, or
/// treat a cursor as the entire tab.
pub async fn cached_reposts(
   state: &AppState,
   handle: &str,
   id: &str,
   cursor: Option<&str>,
) -> Result<Timeline> {
   cached_reposts_with(&state.store, handle, id, cursor, || {
      Box::pin(state.api.get_user_reposts(id, cursor))
   })
   .await
}

async fn cached_reposts_with<F, Fut>(
   store: &PageStore,
   handle: &str,
   id: &str,
   cursor: Option<&str>,
   fetch: F,
) -> Result<Timeline>
where
   F: FnOnce() -> Fut,
   Fut: Future<Output = Result<(Timeline, bool)>>,
{
   if cursor.is_some_and(|value| value.trim() == "0") {
      return Ok(Timeline::default());
   }
   let owner = numeric_owner(id).filter(|&numeric| numeric > 0);
   if cursor.is_none() && owner.is_some_and(|numeric| store.empty_reposts(numeric, handle)) {
      return Ok(Timeline::default());
   }
   let key = store_keys::tab(id, "reposts", cursor);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let continuation = cursor.filter(|value| !value.trim().is_empty());
   let repeats = |page: &Timeline| {
      continuation.is_some() && page.bottom.as_deref() == continuation
   };
   let cached = store
      .answer::<Timeline>(&key, owner, good)
      .await
      .filter(|answer| !matches!(answer, KeptAnswer::Good(page) if repeats(page)));
   let mut page = store
      .fetch_after_lookup(
         &key,
         owner,
         cached,
         |page| !repeats(page),
         || {
            async {
               let started = Instant::now();
               let (page, confirmed) = fetch().await?;
               if let Some(numeric) = owner
                  && (cursor.is_none() || !page.content.is_empty())
               {
                  store.note_reposts(numeric, handle, confirmed, started);
               }
               Ok(page)
            }
         },
      )
      .await?;
   if repeats(&page) {
      page.bottom = None;
   }
   if let Some(cur) = continuation {
      page.confine_to_cursor(cur);
   }
   Ok(page)
}

/// A page's main fetch, and the photo rail if it has landed by then. The
/// page is not held for a slow or stalled rail.
pub fn beside_rail<T, M, R>(main: M, rail: R) -> impl Future<Output = (T, PhotoRail)>
where
   M: Future<Output = T>,
   R: Future<Output = PhotoRail>,
{
   // Boxed before the async block: two request futures held inline would
   // make every page handler future that awaits this one twice as large.
   let mut main = Box::pin(main);
   let mut rail = Box::pin(rail);
   async move {
      let mut landed = None;
      let value = loop {
         tokio::select! {
            value = &mut main => break value,
            strip = &mut rail, if landed.is_none() => landed = Some(strip),
         }
      };
      (value, landed.unwrap_or_default())
   }
}

/// Seed id mappings from tweets already on the page so a later profile click
/// can fetch tweets in the same wave as `UserByScreenName`.
pub fn remember_tweets(state: &AppState, tweets: &[Tweet]) {
   for tweet in tweets {
      for user in tweet_users(tweet) {
         remember_user_id(state, user);
      }
   }
}

/// Fetch a user, checking the Postgres page store before asking X.
///
/// An account whose first page the store holds has its record there, and
/// that record is good for the header over another tab on the terms the
/// page itself is served on without asking.
pub async fn get_cached_user(state: &AppState, username: &str) -> Result<User> {
   if let Some(stored) = state.store.account(username).await {
      return Ok(stored);
   }
   user_from_x(state, username).await
}

/// X's account record for `username`. The page store is not asked for a stored
/// page (this is what stored pages are checked against), but concurrent misses
/// are coalesced and deterministic terminal errors (not found, suspended,
/// protected) are served from the short-TTL negative cache.
async fn user_from_x(state: &AppState, username: &str) -> Result<User> {
   let neg_key = store_keys::neg_user(username);
   if let Some(err) = state.store.negative_get(&neg_key) {
      return Err(err);
   }
   let flight_key = format!("flight|user|{}", username.to_lowercase());
   match state
      .store
      .coalesce(&flight_key, || Box::pin(state.api.get_user(username)))
      .await
   {
      Ok(fetched) => {
         state.store.negative_clear(&neg_key);
         state.store.remember_header(&fetched);
         remember_user_id(state, &fetched);
         Ok(fetched)
      },
      Err(err) => {
         state.store.header_error(username, &err);
         state.store.negative_put(&neg_key, &err);
         Err(err)
      },
   }
}

/// Fetch a user by numeric ID, reusing `first_pages` when known and caching
/// the lookup in Postgres `answers` (with singleflight + negative caching).
pub async fn get_cached_user_by_id(state: &AppState, id: &str) -> Result<User> {
   if let Some(username) = ids::username_for(id)
      && let Some(stored) = state.store.account(&username).await
      && stored.id == id
   {
      return Ok(stored);
   }
   let key = store_keys::user_by_id(id);
   let user = state
      .store
      .fetch_answer(
         &key,
         numeric_owner(id),
         GoodFor::Seconds(FIRST_PAGE_FOR),
         || {
            async {
               let user = Box::pin(state.api.get_user_by_id(id)).await?;
               state.store.remember_header(&user);
               Ok(user)
            }
         },
      )
      .await?;
   remember_user_id(state, &user);
   Ok(user)
}

/// Numeric user id, from the id directory when known or `UserByScreenName` on a
/// first visit. Used by scroll fragments that do not render the profile header.
pub async fn user_id(state: &AppState, username: &str) -> Result<String> {
   if let Some(id) = user_hint(username)
      .await
      .map(|user| user.id)
      .filter(|id| !id.is_empty())
   {
      return Ok(id);
   }
   Ok(get_cached_user(state, username).await?.id)
}

/// The user and something that needs their numeric id, asked for in the same
/// wave when the id is already known. Without one, or when the name now
/// belongs to another account, `fetch` waits for `UserByScreenName`.
pub async fn with_user<T, F, Fut>(state: &AppState, username: &str, fetch: F) -> Result<(User, T)>
where
   F: Fn(String) -> Fut,
   Fut: Future<Output = T>,
{
   let known = user_hint(username)
      .await
      .map(|user| user.id)
      .filter(|id| !id.is_empty());
   let Some(id) = known else {
      let user = get_cached_user(state, username).await?;
      let fetched = fetch(user.id.clone()).await;
      return Ok((user, fetched));
   };
   let reassigned_user = {
      let mut user_fut = Box::pin(get_cached_user(state, username));
      let mut fetch_fut = Box::pin(fetch(id.clone()));
      tokio::select! {
         user_res = &mut user_fut => {
            let user = user_res?;
            if user.id == id {
               return Ok((user, fetch_fut.await));
            }
            user
         },
         fetched = &mut fetch_fut => {
            let user = user_fut.await?;
            if user.id == id {
               return Ok((user, fetched));
            }
            user
         },
      }
   };
   let refetched = fetch(reassigned_user.id.clone()).await;
   Ok((reassigned_user, refetched))
}

pub fn apply_context_to_user(user: &mut User, context: &AccountContext) {
   user.account_based_in.clone_from(&context.account_based_in);
   user
      .connection_source
      .clone_from(&context.connection_source);
   user.location_accurate = context.location_accurate;
}

/// Apply About Account from Postgres only when known to exist, without calling
/// X or querying Postgres on every profile load.
pub async fn apply_cached_account_context(state: &AppState, user: &mut User) {
   let username = user.username.to_lowercase();
   if username.is_empty()
      || !KNOWN_ABOUT
         .read()
         .ok()
         .is_some_and(|set| set.contains(&username))
   {
      return;
   }
   let key = store_keys::about(&username);
   if let Some(KeptAnswer::Good(context)) = state
      .store
      .answer::<AccountContext>(&key, numeric_owner(&user.id), GoodFor::Seconds(LATER_PAGE_FOR))
      .await
   {
      apply_context_to_user(user, &context);
   }
}

/// Resolve about-account data for many users at once without spending X
/// quota.
pub async fn account_contexts(
   state: &AppState,
   usernames: &[String],
) -> BTreeMap<String, AccountContext> {
   let mut resolved = BTreeMap::new();
   let mut missing = Vec::new();
   let requests = usernames
      .iter()
      .map(|name| (store_keys::about(name), None, GoodFor::Seconds(LATER_PAGE_FOR)))
      .collect::<Vec<_>>();
   let answers = state.store.answers_batch::<AccountContext>(&requests).await;
   for (username, answer) in usernames.iter().zip(answers) {
      let username = username.to_lowercase();
      match answer {
         Some(KeptAnswer::Good(context)) => {
            resolved.insert(username, context);
         },
         _ => missing.push(username),
      }
   }

   for (username, context) in community_contexts(state, &missing).await {
      note_known_about(&username);
      state
         .store
         .keep_answer(&store_keys::about(&username), None, &context);
      resolved.insert(username, context);
   }

   resolved.retain(|_, context| !context.is_empty());
   resolved
}

/// Decorate every author rendered by a conversation.
pub async fn enrich_conversation(state: &AppState, conversation: &mut Conversation) {
   let users: Vec<&User> = tweets(conversation).flat_map(tweet_users).collect();
   for user in &users {
      remember_user_id(state, user);
   }
   let Some(contexts) = resolve_for(state, users).await else {
      return;
   };
   for tweet in tweets_mut(conversation) {
      apply_to_tweet(tweet, &contexts);
   }
}

/// Decorate every author rendered by a timeline, search page or list.
pub async fn enrich_tweet_groups(state: &AppState, groups: &mut [Tweets]) {
   let names = groups
      .iter()
      .flatten()
      .flat_map(tweet_users)
      .collect::<Vec<_>>();
   let Some(contexts) = resolve_for(state, names).await else {
      return;
   };
   for tweet in groups.iter_mut().flatten() {
      apply_to_tweet(tweet, &contexts);
   }
}

async fn resolve_for(
   state: &AppState,
   users: Vec<&User>,
) -> Option<BTreeMap<String, AccountContext>> {
   if !state.config.config.x_posed_community_cache {
      return None;
   }
   let mut names = users
      .into_iter()
      .map(|user| user.username.to_lowercase())
      .filter(|name| !name.is_empty())
      .collect::<Vec<_>>();
   names.sort_unstable();
   names.dedup();
   if names.is_empty() {
      return None;
   }
   let contexts = account_contexts(state, &names).await;
   (!contexts.is_empty()).then_some(contexts)
}

fn apply_to_tweet(tweet: &mut Tweet, contexts: &BTreeMap<String, AccountContext>) {
   let apply = |user: &mut User| {
      if let Some(context) = contexts.get(&user.username.to_lowercase()) {
         user.account_based_in.clone_from(&context.account_based_in);
         user
            .connection_source
            .clone_from(&context.connection_source);
         user.location_accurate = context.location_accurate;
      }
   };
   apply(&mut tweet.user);
   if let Some(quote) = tweet.quote.as_deref_mut() {
      apply(&mut quote.user);
   }
   if let Some(retweet) = tweet.retweet.as_deref_mut() {
      apply(&mut retweet.user);
      if let Some(quote) = retweet.quote.as_deref_mut() {
         apply(&mut quote.user);
      }
   }
}

fn tweet_users(tweet: &Tweet) -> Vec<&User> {
   let mut users = vec![&tweet.user];
   if let Some(quote) = tweet.quote.as_deref() {
      users.push(&quote.user);
   }
   if let Some(retweet) = tweet.retweet.as_deref() {
      users.push(&retweet.user);
      if let Some(quote) = retweet.quote.as_deref() {
         users.push(&quote.user);
      }
   }
   users
}

fn tweets(conversation: &Conversation) -> impl Iterator<Item = &Tweet> {
   iter::once(&conversation.tweet)
      .chain(&conversation.before.content)
      .chain(&conversation.after.content)
      .chain(
         conversation
            .replies
            .content
            .iter()
            .flat_map(|chain| chain.content.iter()),
      )
}

fn tweets_mut(conversation: &mut Conversation) -> impl Iterator<Item = &mut Tweet> {
   iter::once(&mut conversation.tweet)
      .chain(&mut conversation.before.content)
      .chain(&mut conversation.after.content)
      .chain(
         conversation
            .replies
            .content
            .iter_mut()
            .flat_map(|chain| chain.content.iter_mut()),
      )
}

async fn community_contexts(
   state: &AppState,
   usernames: &[String],
) -> BTreeMap<String, AccountContext> {
   if !state.config.config.x_posed_community_cache || usernames.is_empty() {
      return BTreeMap::new();
   }
   // Third-party metadata is optional. Bound the whole lookup, including
   // every batch and its response body, and retain any local hits on timeout.
   match timeout(
      Duration::from_millis(250),
      state.api.get_community_account_contexts(usernames),
   )
   .await
   {
      Ok(Ok(contexts)) => contexts,
      Ok(Err(err)) => {
         tracing::debug!("X-Posed community cache unavailable: {err}");
         BTreeMap::new()
      },
      Err(_) => BTreeMap::new(),
   }
}

/// A last resort after the store has tried its full copies. Concurrent readers
/// can share this preview, but it must not become a cached tweet or thread.
pub(super) async fn syndication_fallback(
   state: &AppState,
   id: &str,
   error: Error,
) -> Result<Conversation> {
   if !ApiClient::pool_unavailable(&error) {
      return Err(error);
   }
   let key = format!("flight|preview|{id}");
   state
      .store
      .coalesce(&key, || {
         async { Ok(state.api.fetch_syndication_conversation(id).await?.row()) }
      })
      .await
      .map(Conversation::from_row)
      .map_err(|_| error)
}

/// Fetch one tweet, checking Postgres (`tweet` or kept `Conversation`) first,
/// with singleflight coalescing and short-TTL negative caching on misses.
pub async fn get_cached_tweet(state: &AppState, id: &str) -> Result<Tweet> {
   let good = numeric_owner(id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post);
   let key = store_keys::tweet(id);
   let answer = state.store.answer::<Tweet>(&key, None, good).await;
   if let Some(KeptAnswer::Good(tweet)) = answer {
      return Ok(tweet);
   }
   let threads =
      ["Likes", "Relevance"].map(|sort| (store_keys::thread(id, sort, None), None, good));
   let mut old_threads = Vec::new();
   for thread in state
      .store
      .answers_batch::<Conversation>(&threads)
      .await
      .flatten()
   {
      match thread {
         KeptAnswer::Good(conv) if conv.tweet.available && conv.tweet.id > 0 => {
            return Ok(conv.tweet);
         },
         KeptAnswer::Old(old) => old_threads.push(old),
         KeptAnswer::Good(_) => {},
      }
   }
   // A concurrent fetch may have handed off to the writer during the
   // thread read and already released its singleflight slot.
   let answer = state.store.pending_answer(&key, None, good).or(answer);
   let fetched = state
      .store
      .fetch_after_lookup(
         &key,
         None,
         answer,
         |_| true,
         || Box::pin(state.api.get_tweet(id)),
      )
      .await;
   match fetched {
      Ok(tweet) => Ok(tweet),
      Err(err) => {
         for old in old_threads {
            if let Some(conv) = state.store.answer_instead(Some(old), &err)
               && conv.tweet.available
               && conv.tweet.id > 0
            {
               return Ok(conv.tweet);
            }
         }
         Ok(Box::pin(syndication_fallback(state, id, err)).await?.tweet)
      },
   }
}

/// Fetch a batch of tweets by ID, serving cached tweets from Postgres `answers`
/// and calling `tweets_by_ids` only for missing/expired IDs (preserving input
/// order and falling back to expired copies if X refuses/fails).
pub async fn get_cached_tweets_batch(state: &AppState, ids: &[String]) -> Result<Vec<Tweet>> {
   let mut seen = HashSet::new();
   let unique = ids.iter().filter(|&id| seen.insert(id)).collect::<Vec<_>>();
   let requests = unique
      .iter()
      .map(|id| {
         let good = numeric_owner(id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post);
         (store_keys::tweet(id), None, good)
      })
      .collect::<Vec<_>>();
   let answers = state.store.answers_batch::<Tweet>(&requests).await;
   let mut found = HashMap::with_capacity(unique.len());
   let mut old_copies = HashMap::new();
   let mut missing = Vec::new();
   for (id, answer) in unique.into_iter().zip(answers) {
      match answer {
         Some(KeptAnswer::Good(tweet)) => {
            found.insert(id.clone(), tweet);
         },
         Some(KeptAnswer::Old(tweet)) => {
            old_copies.insert(id.clone(), tweet);
            missing.push(id.clone());
         },
         None => {
            missing.push(id.clone());
         },
      }
   }

   let mut first_err: Option<Error> = None;
   for chunk in missing.chunks(20) {
      match state.api.tweets_by_ids(chunk).await {
         Ok(body) => {
            let parsed = parse_tweets_by_ids(&body, chunk);
            remember_tweets(state, &parsed);
            for tweet in parsed {
               let tid = tweet.id.to_string();
               state.store.keep_answer(
                  &store_keys::tweet(&tid),
                  numeric_owner(&tweet.user.id),
                  &tweet,
               );
               found.insert(tid, tweet);
            }
         },
         Err(err) => {
            let mut recovered_any = false;
            for id in chunk {
               if let Some(old) = old_copies.remove(id)
                  && let Some(instead) = state.store.answer_instead(Some(old), &err)
               {
                  found.insert(id.clone(), instead);
                  recovered_any = true;
               }
            }
            if !recovered_any && first_err.is_none() {
               first_err = Some(err);
            }
         },
      }
   }

   if found.is_empty()
      && let Some(err) = first_err
   {
      return Err(err);
   }

   // The usual case needs no deep copies of posts and their nested media.
   if seen.len() == ids.len() {
      return Ok(ids.iter().filter_map(|id| found.remove(id)).collect());
   }
   Ok(ids.iter().filter_map(|id| found.get(id).cloned()).collect())
}

/// Paginated search cursor TTL (10 minutes; cursor positions barely move).
const SEARCH_CURSOR_TTL: i64 = 10 * 60;

/// The notice applies to this delivery only, never to the stored page.
pub(super) struct SearchPage<T> {
   pub page:   PaginatedResult<T>,
   pub notice: Option<SearchNotice>,
}

/// Count how one free search was answered, for the maintenance dashboard.
fn note_degraded_search(state: &AppState, event: DegradedEvent) {
   if let Some(stats) = &state.stats {
      stats.degraded_search(event);
   }
}

fn search_freshness(source: SearchSource, cursor: Option<&str>) -> GoodFor {
   GoodFor::Seconds(if source == SearchSource::Degraded {
      LATER_PAGE_FOR
   } else if cursor.is_some() {
      SEARCH_CURSOR_TTL
   } else {
      SEARCH_FIRST_FOR
   })
}

/// Called after admission. A degraded lookup still uses the exact tab,
/// query and cursor and is bounded by the store's rolling `answerHours`.
async fn search_page<T, Fut>(
   state: &AppState,
   source: SearchSource,
   key: &str,
   cursor: Option<&str>,
   fetch: impl FnOnce() -> Fut,
) -> Result<SearchPage<T>>
where
   PaginatedResult<T>: Answer,
   Fut: Future<Output = Result<PaginatedResult<T>>>,
{
   let cache_only = source == SearchSource::Degraded;
   let good = search_freshness(source, cursor);
   let answer = state.store.answer(key, None, good).await;
   let page = search_after_lookup(&state.store, key, cache_only, answer, fetch).await;
   // People and Lists have no community search to fall back on: a free
   // search for them is answered from a stored page or not at all.
   if cache_only {
      note_degraded_search(state, match page {
         Ok(_) => DegradedEvent::LiveCache,
         Err(_) => DegradedEvent::Unavailable,
      });
   }
   page
}

async fn search_after_lookup<T, Fut>(
   store: &PageStore,
   key: &str,
   cache_only: bool,
   answer: Option<KeptAnswer<PaginatedResult<T>>>,
   fetch: impl FnOnce() -> Fut,
) -> Result<SearchPage<T>>
where
   PaginatedResult<T>: Answer,
   Fut: Future<Output = Result<PaginatedResult<T>>>,
{
   let old = match answer {
      Some(KeptAnswer::Good(page)) => {
         return Ok(SearchPage {
            page,
            notice: cache_only.then_some(SearchNotice::Cached),
         });
      },
      _ if cache_only => return Err(Error::SearchCacheMiss),
      Some(KeptAnswer::Old(old)) => Some(old),
      None => None,
   };

   // Keep the stale handle here so the caller can distinguish a successful
   // refresh from a fallback. The store still decides which errors qualify.
   let fresh = store
      .fetch_after_lookup(
         key,
         None,
         None,
         |page: &PaginatedResult<T>| !page.content.is_empty() && page.is_answer(),
         fetch,
      )
      .await;
   match fresh {
      Ok(page) => Ok(SearchPage { page, notice: None }),
      Err(err) => {
         Ok(SearchPage {
            page:   store.answer_instead(old, &err).ok_or(err)?,
            notice: Some(SearchNotice::Stale),
         })
      },
   }
}

pub(super) async fn get_cached_search(
   state: &AppState,
   source: SearchSource,
   query: &str,
   cursor: Option<&str>,
   product: &str,
) -> Result<SearchPage<Tweets>> {
   match lookup_post_search(state, source, query, cursor, product).await {
      PostSearch::Cached(page) => Ok(page),
      PostSearch::Miss(fetch) => fetch.await,
   }
}

/// A miss carries the unstarted fetch, including any stale copy for fallback.
/// Quotes can charge before starting it without repeating the store lookup or
/// sharing one visitor's quota refusal with other readers of the same page.
pub(super) enum PostSearch<F> {
   Cached(SearchPage<Tweets>),
   Miss(F),
}

/// A pass holder can explicitly request just the community fallback. Never
/// consult a live search page or turn a miss into a SearchTimeline call.
pub(super) async fn get_cached_community_search(
   state: &AppState,
   query: &str,
   cursor: Option<&str>,
   product: &str,
) -> Result<Timeline> {
   let latest = product != "Top";
   let key = store_keys::community_search(query, latest, cursor);
   state
      .store
      .fetch_answer_if(
         &key,
         None,
         GoodFor::Seconds(SEARCH_CURSOR_TTL),
         Timeline::is_answer,
         || state.api.global_communities_search(query, cursor, latest),
      )
      .await
}

pub(super) async fn lookup_post_search(
   state: &AppState,
   source: SearchSource,
   query: &str,
   cursor: Option<&str>,
   product: &str,
) -> PostSearch<impl Future<Output = Result<SearchPage<Tweets>>>> {
   let mut key = store_keys::search(query, product, cursor);
   let mut answer = state
      .store
      .answer::<Timeline>(&key, None, search_freshness(source, cursor))
      .await;
   if source == SearchSource::Degraded {
      if let Some(KeptAnswer::Good(page)) = answer {
         note_degraded_search(state, DegradedEvent::LiveCache);
         return PostSearch::Cached(SearchPage {
            page,
            notice: Some(SearchNotice::Cached),
         });
      }
      // The community fallback has its own key and freshness window. It can
      // also be a cache hit, but must never be served as a live result.
      key = store_keys::community_search(query, product != "Top", cursor);
      answer = state
         .store
         .answer(&key, None, GoodFor::Seconds(SEARCH_CURSOR_TTL))
         .await;
   }
   if let Some(KeptAnswer::Good(page)) = answer {
      let notice = (source == SearchSource::Degraded).then(|| {
         note_degraded_search(state, DegradedEvent::Fallback);
         SearchNotice::Degraded
      });
      return PostSearch::Cached(SearchPage { page, notice });
   }

   PostSearch::Miss(async move {
      if source == SearchSource::Live {
         return search_after_lookup(&state.store, &key, false, answer, || {
            state.api.search(query, cursor, product)
         })
         .await;
      }
      let page = state
         .store
         .fetch_after_lookup(&key, None, answer, Timeline::is_answer, || {
            state
               .api
               .global_communities_search(query, cursor, product != "Top")
         })
         .await;
      match page {
         Ok(page) if page.is_answer() => {
            note_degraded_search(state, DegradedEvent::Fallback);
            Ok(SearchPage {
               page,
               notice: Some(SearchNotice::Degraded),
            })
         },
         _ => {
            note_degraded_search(state, DegradedEvent::Unavailable);
            Err(Error::SearchCacheMiss)
         },
      }
   })
}

/// Search users (page 1 and cursor pages) through Postgres `answers`.
pub(super) async fn get_cached_search_users(
   state: &AppState,
   source: SearchSource,
   query: &str,
   cursor: Option<&str>,
) -> Result<SearchPage<User>> {
   let key = store_keys::search_users(query, cursor);
   search_page(state, source, &key, cursor, || {
      state.api.search_users(query, cursor)
   })
   .await
}

/// Search Twitter lists (page 1 and cursor pages) through Postgres `answers`.
pub(super) async fn get_cached_search_lists(
   state: &AppState,
   source: SearchSource,
   query: &str,
   cursor: Option<&str>,
) -> Result<SearchPage<List>> {
   get_cached_search_lists_count(state, source, query, cursor, 20).await
}

/// Search Twitter lists with an explicit page size (`count` 1..=100).
pub(super) async fn get_cached_search_lists_count(
   state: &AppState,
   source: SearchSource,
   query: &str,
   cursor: Option<&str>,
   count: u32,
) -> Result<SearchPage<List>> {
   let key = store_keys::search_lists_count(query, count, cursor);
   search_page(state, source, &key, cursor, || {
      state.api.search_lists_count(query, cursor, count)
   })
   .await
}

/// Translate a tweet once per backend and keep the result in Postgres.
pub async fn get_cached_translation(
   state: &AppState,
   tweet: &Tweet,
   kagi_token: Option<&str>,
   interactive: bool,
) -> Result<Translation> {
   let backend = if kagi_token.is_some() {
      "kagi"
   } else {
      "strato"
   };
   let key = store_keys::translation(tweet.id, backend);
   let old = match state
      .store
      .answer::<Translation>(&key, None, GoodFor::Seconds(LATER_PAGE_FOR))
      .await
   {
      Some(KeptAnswer::Good(translation)) => return Ok(translation),
      Some(KeptAnswer::Old(translation)) => Some(translation),
      None => None,
   };
   let _permit = if interactive {
      state.translation_limiter.acquire_interactive().await?
   } else {
      state.translation_limiter.acquire().await?
   };
   match state.api.translate_auto(tweet, kagi_token).await {
      Ok(translation) => {
         if !translation.text.is_empty() {
            state.store.keep_answer(&key, None, &translation);
         }
         Ok(translation)
      },
      Err(err) => state.store.answer_instead(old, &err).ok_or(err),
   }
}

/// Translate a tweet by ID via Strato without fetching the tweet first.
pub async fn get_cached_strato_translation(
   state: &AppState,
   id: &str,
   interactive: bool,
) -> Result<Translation> {
   let parsed_id = id.parse::<i64>().unwrap_or(0);
   let key = store_keys::translation(parsed_id, "strato");
   let old = match state
      .store
      .answer::<Translation>(&key, None, GoodFor::Seconds(LATER_PAGE_FOR))
      .await
   {
      Some(KeptAnswer::Good(translation)) => return Ok(translation),
      Some(KeptAnswer::Old(translation)) => Some(translation),
      None => None,
   };
   let _permit = if interactive {
      state.translation_limiter.acquire_interactive().await?
   } else {
      state.translation_limiter.acquire().await?
   };
   match state.api.translate_tweet(id).await {
      Ok(translation) => {
         if !translation.text.is_empty() {
            state.store.keep_answer(&key, None, &translation);
         }
         Ok(translation)
      },
      Err(err) => state.store.answer_instead(old, &err).ok_or(err),
   }
}

/// Build an RSS response with `Content-Type` and `Min-Id` headers.
pub fn rss_response(rss: String, tweets: &[Tweet]) -> Response {
   let min_id = tweets.iter().map(|tweet| tweet.id).min();
   rss_response_with_min_id(rss, min_id)
}

/// Build an RSS response when the caller already has the minimum ID.
pub fn rss_response_with_min_id(rss: String, min_id: Option<i64>) -> Response {
   let mut response = (
      [(header::CONTENT_TYPE, "application/rss+xml; charset=utf-8")],
      rss,
   )
      .into_response();
   if let Some(id) = min_id {
      response.headers_mut().insert(
         header::HeaderName::from_static("min-id"),
         header::HeaderValue::from(id),
      );
   }
   response
}

/// The Content-Security-Policy pages are sent with.
///
/// `frame_ancestors` says who may put the page in a frame: `'none'` for the
/// site itself, and `*` for the embed pages, which exist to be framed by
/// other sites. Nothing else differs between the two.
#[must_use]
pub fn content_security_policy(frame_ancestors: &str) -> String {
   let form_destinations = crate::utils::host::APEX_HOSTS
      .iter()
      .map(|host| format!("https://{host} https://www.{host}"))
      .collect::<Vec<_>>()
      .join(" ");
   format!(
      "default-src 'none'; script-src 'self' https://challenges.cloudflare.com; style-src 'self' \
       'unsafe-inline'; img-src 'self' data: https://*.twimg.com https://video.pscp.tv \
       https://*.video.pscp.tv; media-src 'self' blob: https://*.twimg.com; font-src 'self'; \
       connect-src 'self' https://challenges.cloudflare.com https://*.twimg.com \
       https://video.pscp.tv https://*.video.pscp.tv; frame-src https://challenges.cloudflare.com; \
       manifest-src 'self'; form-action 'self' {form_destinations}; base-uri 'self'; \
       frame-ancestors {frame_ancestors}"
   )
}

/// Content-Security-Policy applied only to non-exempt public HTML pages while
/// external third-party ad tags are enabled. `/search-pass*`, `/donate*`,
/// `/admin*`, `/settings*`, `/embed/*`, and error pages always keep the strict
/// policy above.
///
/// The ad network's New-Tab / PopUnder and In-Page Push scripts open new tabs using
/// `<form target="_blank" action="https://...">` and use `data:` workers;
/// restricting `form-action` to our own domains blocks the new-tab form and
/// forces fallback popup windows.
#[must_use]
pub fn ad_content_security_policy() -> String {
   "default-src 'none'; script-src 'self' 'unsafe-inline' 'unsafe-eval' blob: data: https:; \
    style-src 'self' 'unsafe-inline' https:; img-src 'self' data: blob: https:; media-src 'self' \
    blob: https:; font-src 'self' data: https:; connect-src 'self' https: wss:; frame-src https: \
    data: blob:; child-src 'self' blob: data: https:; worker-src 'self' blob: data: https:; \
    object-src 'none'; manifest-src 'self'; form-action 'self' https:; base-uri 'self'; \
    frame-ancestors 'none'"
      .to_owned()
}

/// One page of an account list (followers, following, community members),
/// charged to the caller's list-page budget. A page X did not answer is not
/// charged, so a failure upstream does not also cost the reader a page.
pub async fn list_page<T, Fut>(state: &AppState, fetch: Fut) -> Result<T>
where
   Fut: Future<Output = Result<T>>,
{
   state.api.charge_list_page().await?;
   let page = fetch.await;
   if page.is_err() {
      state.api.refund_list_page().await;
   }
   page
}

/// Extract tweet groups and cursor from a Timeline.
/// Preserves conversation grouping. Each inner [`Vec<Tweet>`] is a conversation
/// thread (parent → reply chain) from a single `profile-conversation-*` entry.
pub fn extract_timeline(timeline: Timeline) -> (Vec<Tweets>, Option<String>) {
   (timeline.content, timeline.bottom)
}

/// Render a failed API request.
///
/// Running out of this caller's budget, running out of the instance's upstream
/// quota, and an actual fault are three different things to the reader, so they
/// get distinct statuses and messages rather than one generic error page.
pub fn api_error(config: &Config, err: &Error) -> Response {
   api_error_titled(config, err, "Error")
}

/// [`api_error`] with the title used when the failure has no better one.
pub fn api_error_titled(config: &Config, err: &Error, generic: &str) -> Response {
   let (status, title, message) = classify_error(err, generic);

   if matches!(
      err,
      Error::TransientUpstream | Error::SearchRefused | Error::SearchTimelineFailed
         | Error::SearchCacheMiss
   ) {
      tracing::trace!(error = ?err, "upstream empty");
   } else if status.is_server_error() {
      tracing::error!(error = ?err, "request failed");
   } else if status == StatusCode::TOO_MANY_REQUESTS {
      tracing::debug!(error = ?err, "request refused");
   }

   let markup = layout::render_error(config, title, message);
   // Cloudflare was storing this page for a minute and serving the 429 to
   // people who had not hit the limit.
   let mut response = (
      status,
      [(header::CACHE_CONTROL, "private, no-store")],
      Html(markup.into_string()),
   )
      .into_response();
   err.set_response_headers(&mut response);
   if matches!(err, Error::SearchCacheMiss) {
      super::search_gate::denied(response)
   } else {
      response
   }
}

fn classify_error<'a>(err: &'a Error, generic: &'a str) -> (StatusCode, &'a str, &'a str) {
   if matches!(err, Error::SearchCacheMiss) && crate::api::budget::has_search_pass() {
      return (
         StatusCode::SERVICE_UNAVAILABLE,
         "Degraded search results unavailable",
         "Your Search Pass live rate limit was reached and no cached or community results are \
          available for this page right now. Try again shortly.",
      );
   }
   let (status, title, message) = err.presentation();
   if status == StatusCode::INTERNAL_SERVER_ERROR {
      (status, generic, message)
   } else {
      (status, title, message)
   }
}

#[cfg(test)]
mod tests {
   use std::time::Duration;

   use axum::http::HeaderValue;
   use tokio::time::sleep;

   use super::{
      beside_rail,
      content_security_policy,
      search_after_lookup,
   };
   use crate::{
      config::{
         PageStoreConfig,
         SearchGateMode,
      },
      error::Error,
      search_gate::SearchGate,
      store::{
         KeptAnswer,
         PageStore,
      },
      types::{
         GalleryPhoto,
         PhotoRail,
         Timeline,
      },
      views::search::SearchNotice,
   };

   #[tokio::test]
   async fn turnstile_free_search_cannot_refresh_a_miss_but_paid_search_can() {
      let gate = SearchGate::for_tests(SearchGateMode::Turnstile);
      gate.set_maintenance_cache_only(true).await.unwrap();
      let store = PageStore::open(&PageStoreConfig::default());
      let lookup = |paid, answer| {
         let degraded = gate.access(None).degraded_for(paid);
         search_after_lookup(&store, "search", degraded, answer, move || {
            async move {
               assert!(paid, "a free lookup must not start a live search");
               Ok(Timeline::default())
            }
         })
      };
      let cached = lookup(false, Some(KeptAnswer::Good(Timeline::default())))
         .await
         .unwrap();
      assert_eq!(cached.notice, Some(SearchNotice::Cached));
      assert!(matches!(
         lookup(false, None).await,
         Err(Error::SearchCacheMiss)
      ));
      assert_eq!(lookup(true, None).await.unwrap().notice, None);
   }

   /// The site's policy, written out in full. A change to what every page is
   /// sent with has to be made here as well, on purpose.
   #[test]
   fn the_site_policy_is_the_one_written_here() {
      let form_destinations = crate::utils::host::APEX_HOSTS
         .iter()
         .map(|host| format!("https://{host} https://www.{host}"))
         .collect::<Vec<_>>()
         .join(" ");
      let written = format!(
         "default-src 'none'; \
          script-src 'self' https://challenges.cloudflare.com; \
          style-src 'self' 'unsafe-inline'; \
          img-src 'self' data: https://*.twimg.com https://video.pscp.tv https://*.video.pscp.tv; \
          media-src 'self' blob: https://*.twimg.com; \
          font-src 'self'; \
          connect-src 'self' https://challenges.cloudflare.com https://*.twimg.com https://video.pscp.tv https://*.video.pscp.tv; \
          frame-src https://challenges.cloudflare.com; \
          manifest-src 'self'; \
          form-action 'self' {form_destinations}; \
          base-uri 'self'; \
          frame-ancestors 'none'"
      );
      assert_eq!(content_security_policy("'none'"), written);
   }

   #[test]
   fn an_embed_policy_differs_only_in_who_may_frame_the_page() {
      let site = content_security_policy("'none'");
      let embed = content_security_policy("*");
      assert_eq!(
         embed.strip_suffix("frame-ancestors *"),
         site.strip_suffix("frame-ancestors 'none'")
      );
      assert!(embed.ends_with("; frame-ancestors *"));
      HeaderValue::from_str(&embed).expect("the policy is a valid header value");
   }

   #[test]
   fn ad_policy_is_a_valid_header_and_locks_down_forms_and_framing() {
      let policy = super::ad_content_security_policy();
      HeaderValue::from_str(&policy).expect("the ad policy is a valid header value");
      assert!(policy.contains("script-src 'self' 'unsafe-inline' 'unsafe-eval' blob: data: https:;"));
      assert!(policy.contains("worker-src 'self' blob: data: https:;"));
      assert!(policy.contains("form-action 'self' https:;"));
      assert!(policy.contains("object-src 'none';"));
      assert!(policy.contains("base-uri 'self';"));
      assert!(policy.ends_with("frame-ancestors 'none'"));
   }

   async fn rail_after(millis: u64) -> PhotoRail {
      sleep(Duration::from_millis(millis)).await;
      vec![GalleryPhoto {
         url:      "pic".into(),
         tweet_id: "1".into(),
         color:    String::new(),
      }]
   }

   async fn page_after(millis: u64) -> &'static str {
      sleep(Duration::from_millis(millis)).await;
      "page"
   }

   #[tokio::test]
   async fn a_rail_that_lands_first_is_kept_and_pending_is_dropped() {
      let (fast_page, fast_rail) = beside_rail(page_after(40), rail_after(5)).await;
      assert_eq!((fast_page, fast_rail.len()), ("page", 1));

      let started = std::time::Instant::now();
      let (slow_page, slow_rail) = beside_rail(page_after(10), rail_after(500)).await;
      assert_eq!(slow_page, "page");
      assert!(slow_rail.is_empty());
      assert!(
         started.elapsed() < Duration::from_millis(250),
         "{:?}",
         started.elapsed()
      );
   }

   #[tokio::test]
   async fn the_page_does_not_wait_for_a_stalled_rail() {
      let started = std::time::Instant::now();
      let (page, rail) = beside_rail(page_after(10), rail_after(5_000)).await;
      assert_eq!(page, "page");
      assert!(rail.is_empty());
      assert!(
         started.elapsed() < Duration::from_secs(1),
         "{:?}",
         started.elapsed()
      );
   }

   #[test]
   fn edge_ttl_respects_status_cookies_and_no_store_headers() {
      use axum::{
         http::{
            HeaderValue,
            StatusCode,
            header,
         },
         response::IntoResponse as _,
      };

      // Cacheable 200 gets Cloudflare-CDN-Cache-Control without altering Cache-Control.
      let mut ok = (StatusCode::OK, "hi").into_response();
      super::set_edge_ttl(&mut ok, 300);
      assert_eq!(ok.headers()["cloudflare-cdn-cache-control"], "max-age=300");
      assert!(ok.headers().get(header::CACHE_CONTROL).is_none());

      // Does not overwrite an already-set edge TTL.
      super::set_edge_ttl(&mut ok, 120);
      assert_eq!(ok.headers()["cloudflare-cdn-cache-control"], "max-age=300");

      // Skips non-200, Set-Cookie, and private/no-store responses.
      let mut not_found = (StatusCode::NOT_FOUND, "missing").into_response();
      super::set_edge_ttl(&mut not_found, 120);
      assert!(!not_found.headers().contains_key("cloudflare-cdn-cache-control"));

      let mut with_cookie = (StatusCode::OK, "hi").into_response();
      with_cookie
         .headers_mut()
         .insert(header::SET_COOKIE, HeaderValue::from_static("a=1"));
      super::set_edge_ttl(&mut with_cookie, 120);
      assert!(!with_cookie.headers().contains_key("cloudflare-cdn-cache-control"));

      let mut private = (
         StatusCode::OK,
         [(header::CACHE_CONTROL, "private, no-store")],
         "secret",
      )
         .into_response();
      super::set_edge_ttl(&mut private, 120);
      assert!(!private.headers().contains_key("cloudflare-cdn-cache-control"));
   }

   #[test]
   fn empty_reposts_never_acquire_a_browser_or_edge_ttl() {
      use axum::{
         http::header,
         response::IntoResponse as _,
      };

      for ttl in [None, Some(super::CURSOR_EDGE_TTL)] {
         for mut response in [
            "no items".into_response(),
            super::rss_response(String::new(), &[]),
         ] {
            super::set_tab_cache(&mut response, "reposts", true, ttl);
            super::set_edge_ttl(&mut response, super::DEFAULT_EDGE_TTL);
            assert_eq!(
               response.headers()[header::CACHE_CONTROL],
               "private, no-store"
            );
            assert_eq!(response.headers()["cdn-cache-control"], "no-store");
            assert_eq!(
               response.headers()["cloudflare-cdn-cache-control"],
               "no-store"
            );
         }
      }
      for (kind, empty) in [("reposts", false), ("media", true)] {
         let mut response = "page".into_response();
         super::set_tab_cache(&mut response, kind, empty, Some(300));
         assert_eq!(
            response.headers()["cloudflare-cdn-cache-control"],
            "max-age=300"
         );
         assert!(!response.headers().contains_key(header::CACHE_CONTROL));
      }
   }

   #[tokio::test]
   async fn cached_reposts_stops_zero_and_looping_cursors_and_drops_continuation_pins() {
      use crate::types::Tweet;

      let store = PageStore::open(&PageStoreConfig::default());

      // A zero end-marker cursor must never start an upstream fetch.
      let zero = super::cached_reposts_with(&store, "nasa", "11348282", Some("0"), || {
         async {
            panic!("cursor=0 must not call upstream");
         }
      })
      .await
      .unwrap();
      assert!(zero.content.is_empty());
      assert!(zero.bottom.is_none());

      let p1 = "DAABCgABHaAdcyL__-oKAAIdhN7nuBYgGwgAAwAAAAIAAA";
      let p2 = "DAABCgABHaAdcyL__9QKAAIdcJmQeVqRAggAAwAAAAIAAA";

      // A repeating bottom cursor is cleared and pinned posts are removed on
      // continuation pages while repost items are preserved.
      let looping = super::cached_reposts_with(&store, "nasa", "11348282", Some(p1), || {
         async {
            Ok((
               Timeline {
                  content: vec![
                     vec![Tweet {
                        id: 100,
                        pinned: true,
                        ..Tweet::default()
                     }],
                     vec![Tweet {
                        id: 99,
                        ..Tweet::default()
                     }],
                  ],
                  bottom: Some(p1.to_owned()),
                  ..Timeline::default()
               },
               false,
            ))
         }
      })
      .await
      .unwrap();
      let ids: Vec<_> = looping
         .content
         .iter()
         .flatten()
         .map(|tweet| tweet.id)
         .collect();
      assert_eq!(ids, [99]);
      assert!(looping.bottom.is_none());

      // A forward binary cursor keeps both the reposts and the next cursor.
      let forward = super::cached_reposts_with(&store, "nasa", "11348282", Some(p1), || {
         async {
            Ok((
               Timeline {
                  content: vec![vec![Tweet {
                     id: 98,
                     ..Tweet::default()
                  }]],
                  bottom: Some(p2.to_owned()),
                  ..Timeline::default()
               },
               false,
            ))
         }
      })
      .await
      .unwrap();
      assert_eq!(forward.content.len(), 1);
      assert_eq!(forward.content[0][0].id, 98);
      assert_eq!(forward.bottom.as_deref(), Some(p2));
   }

   #[test]
   fn post_edge_ttl_scales_with_snowflake_age() {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let make_id = |age_secs: i64| -> String {
         let ms = (now - age_secs) * 1000 - 1_288_834_974_657;
         (ms << 22_u32).to_string()
      };
      assert_eq!(super::post_edge_ttl(&make_id(600)), 120);
      assert_eq!(super::post_edge_ttl(&make_id(3 * 3600)), 300);
      assert_eq!(super::post_edge_ttl(&make_id(3 * 86_400)), 1800);
      assert_eq!(super::post_edge_ttl(&make_id(30 * 86_400)), 3600);
      assert_eq!(super::post_edge_ttl("not-a-snowflake"), 120);
   }
}
