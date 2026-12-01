use std::{
   any::Any,
   collections::BTreeMap,
   future::Future,
   iter,
   slice,
   sync::LazyLock,
};

use axum::{
   http::{
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse as _,
      Response,
   },
};
use tokio::sync::Semaphore;

use crate::{
   AppState,
   api::OpenProfile,
   cache::{
      Hit,
      ids,
      keys as cache_keys,
      ttl,
   },
   config::Config,
   error::{
      Error,
      Result,
   },
   types::{
      AccountContext,
      Conversation,
      PhotoRail,
      Profile,
      Timeline,
      Translation,
      Tweet,
      Tweets,
      User,
   },
   views::layout,
};

/// Caps background profile prefetches so they cannot crowd out live pages.
static PROFILE_PREFETCH: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(3));
const PREFETCH_PROFILES: usize = 4;

#[derive(Clone)]
struct CachedRss {
   body:   String,
   min_id: Option<i64>,
}

/// Fresh cache hit, or a stale value plus a single background refresh.
pub fn swr_take<T, F, Fut>(state: &AppState, key: &str, refresh: F) -> Option<T>
where
   T: Any + Clone + Send + Sync,
   F: FnOnce(AppState) -> Fut + Send + 'static,
   Fut: Future<Output = ()> + Send + 'static,
{
   match state.cache.lookup(key) {
      Some(Hit::Fresh(value)) => Some(value),
      Some(Hit::Stale(value)) => {
         if let Some(guard) = state.cache.start_refresh(key) {
            let state = state.clone();
            tokio::spawn(async move {
               let _guard = guard;
               refresh(state).await;
            });
         }
         Some(value)
      },
      None => None,
   }
}

/// Cached user, or a stub that only has `id` so tweets can start immediately.
pub fn user_hint(state: &AppState, username: &str) -> Option<User> {
   if state.cache.enabled() {
      let key = cache_keys::user(username);
      if let Some(Hit::Fresh(user) | Hit::Stale(user)) = state.cache.lookup(&key) {
         return Some(user);
      }
      if let Some(id) = state
         .cache
         .get::<String>(&cache_keys::username_id(username))
      {
         return Some(User {
            id,
            username: username.to_owned(),
            ..User::default()
         });
      }
   }
   crate::cache::ids::get(username).map(|id| {
      User {
         id,
         username: username.to_owned(),
         ..User::default()
      }
   })
}

/// [`user_hint`], or the id from its own Postgres row while the id directory
/// is still loading after a restart. Without it every profile opened in
/// those 40 seconds waited for `UserByScreenName` before asking for posts.
pub async fn user_hint_resolved(state: &AppState, username: &str) -> Option<User> {
   if let Some(user) = user_hint(state, username) {
      return Some(user);
   }
   let id = ids::from_table(username).await?;
   Some(User {
      id,
      username: username.to_owned(),
      ..User::default()
   })
}

/// Persist the bidirectional id mapping. Does not overwrite a full user card.
pub fn remember_user_id(state: &AppState, user: &User) {
   if user.id.is_empty() || user.username.is_empty() {
      return;
   }
   crate::cache::ids::remember(&user.username, &user.id);
   if !state.cache.enabled() {
      return;
   }
   state.cache.set(
      &cache_keys::user_id(&user.id),
      &user.username,
      ttl::USER_ID_MAPPING,
   );
   state.cache.set(
      &cache_keys::username_id(&user.username),
      &user.id,
      ttl::USER_ID_MAPPING,
   );
}

/// Whether this account has published an article.
///
/// X does not put that on the profile record. A stored answer is used as-is.
/// Anything else hides the tab and checks in the background. Showing the tab
/// before that check treated every account as a writer, including ones whose
/// tab on X is Subs.
pub async fn user_has_articles(state: &AppState, user_id: &str) -> bool {
   if user_id.is_empty() {
      return false;
   }
   let key = cache_keys::articles_flag(user_id);
   if let Some(Hit::Fresh(has) | Hit::Stale(has)) = state.cache.lookup(&key) {
      return has;
   }
   if let Some(guard) = state.cache.start_refresh(&key) {
      let state = state.clone();
      let user_id = user_id.to_owned();
      tokio::spawn(async move {
         let _guard = guard;
         let key = cache_keys::articles_flag(&user_id);
         match state.api.get_user_articles(&user_id, None).await {
            Ok(timeline) => {
               let has = timeline.content.iter().flatten().next().is_some();
               state
                  .cache
                  .set_swr(&key, &has, ttl::ARTICLES_FLAG, ttl::ARTICLES_FLAG_STALE);
            },
            Err(_) => {
               state.cache.set(&key, &false, ttl::ARTICLES_FLAG_RETRY);
            },
         }
      });
   }
   false
}

/// Store a full user record plus id mappings.
pub fn store_user(state: &AppState, user: &User) {
   remember_user_id(state, user);
   if user.id.is_empty() || user.username.is_empty() {
      return;
   }
   state.cache.set_swr(
      &cache_keys::user(&user.username),
      user,
      ttl::DEFAULT,
      ttl::DEFAULT_STALE,
   );
}

/// Store a first-page profile and its user.
///
/// A media page the profile fetched for its rail is filed under the media
/// tab's key instead of inside the profile, so the tab opens from cache and
/// the profile entry stays small.
pub fn store_profile(state: &AppState, profile: &Profile) {
   store_user(state, &profile.user);
   if let Some(ref media) = profile.media {
      state.cache.set_swr(
         &cache_keys::timeline(&profile.user.username, "media"),
         media,
         ttl::DEFAULT,
         ttl::DEFAULT_STALE,
      );
   }
   let slim = Profile {
      media: None,
      ..profile.clone()
   };
   state.cache.set_swr(
      &cache_keys::profile(&profile.user.username),
      &slim,
      ttl::DEFAULT,
      ttl::DEFAULT_STALE,
   );
}

/// Store the profile now, and file a photo rail that is still downloading
/// when it arrives. The page does not wait on that call.
pub fn publish_profile(state: &AppState, open: OpenProfile) -> Profile {
   if !state.cache.enabled() {
      remember_user_id(state, &open.profile.user);
      return open.into_profile();
   }
   let (profile, media) = open.into_parts();
   store_profile(state, &profile);
   if let Some(handle) = media {
      let state = state.clone();
      let username = profile.user.username.clone();
      tokio::spawn(async move {
         let Ok(Ok(media)) = handle.await else {
            return;
         };
         store_late_media(&state, &username, media);
      });
   }
   profile
}

fn store_late_media(state: &AppState, username: &str, media: Timeline) {
   let rail = media.photo_rail();
   state.cache.set_swr(
      &cache_keys::timeline(username, "media"),
      &media,
      ttl::DEFAULT,
      ttl::DEFAULT_STALE,
   );
   let key = cache_keys::profile(username);
   let Some(mut profile) = state.cache.recall::<Profile>(&key) else {
      return;
   };
   if profile.photo_rail.is_empty() && !rail.is_empty() {
      profile.photo_rail = rail;
      state
         .cache
         .set_swr(&key, &profile, ttl::DEFAULT, ttl::DEFAULT_STALE);
   }
}

/// The photo rail cut from a cached media page, so a profile view does not
/// spend a `UserMedia` call the media tab already paid for. A stale page is
/// fine for ten thumbnails.
pub fn cached_photo_rail(state: &AppState, username: &str) -> Option<PhotoRail> {
   match state
      .cache
      .lookup::<Timeline>(&cache_keys::timeline(username, "media"))?
   {
      Hit::Fresh(media) | Hit::Stale(media) => Some(media.photo_rail()),
   }
}

/// Photo rail for a header outside the profile page (replies, user search).
/// Reads the cached media page and otherwise fetches and files one.
pub async fn photo_rail(state: &AppState, username: &str, user_id: &str) -> PhotoRail {
   if let Some(rail) = cached_photo_rail(state, username) {
      return rail;
   }
   match state.api.get_user_media(user_id, None).await {
      Ok(media) => {
         state.cache.set_swr(
            &cache_keys::timeline(username, "media"),
            &media,
            ttl::DEFAULT,
            ttl::DEFAULT_STALE,
         );
         media.photo_rail()
      },
      Err(_) => Vec::new(),
   }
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

/// Warm a few uncached profiles in the background after search/timeline HTML.
pub fn prefetch_profiles(state: &AppState, tweets: &[Tweet]) {
   // Origin does not keep profiles, so there is nothing to warm. Fetching
   // them anyway would add several X calls behind every page.
   if !state.cache.enabled() {
      return;
   }
   let mut names = Vec::new();
   for tweet in tweets {
      let name = tweet.user.username.to_lowercase();
      if name.is_empty() || names.iter().any(|seen: &String| seen == &name) {
         continue;
      }
      if state
         .cache
         .get::<Profile>(&cache_keys::profile(&name))
         .is_some()
      {
         continue;
      }
      names.push(name);
      if names.len() >= PREFETCH_PROFILES {
         break;
      }
   }
   if names.is_empty() {
      return;
   }

   let state = state.clone();
   tokio::spawn(async move {
      for name in names {
         let Ok(permit) = PROFILE_PREFETCH.try_acquire() else {
            break;
         };
         let hint = user_hint(&state, &name);
         let rail = cached_photo_rail(&state, &name);
         if let Ok(open) = state
            .api
            .get_profile_hinted(&name, None, hint.as_ref(), rail)
            .await
         {
            publish_profile(&state, open);
         }
         drop(permit);
      }
   });
}

/// Fetch a user, using cache when available.
pub async fn get_cached_user(state: &AppState, username: &str) -> Result<User> {
   let cache_key = cache_keys::user(username);
   if let Some(cached) = swr_take(state, &cache_key, {
      let username = username.to_owned();
      move |state| {
         async move {
            if let Ok(user) = state.api.get_user(&username).await {
               store_user(&state, &user);
            }
         }
      }
   }) {
      return Ok(cached);
   }
   let fetched = state.api.get_user(username).await?;
   store_user(state, &fetched);
   Ok(fetched)
}

/// Numeric user id, from the id directory when known or `UserByScreenName` on a
/// first visit. Used by scroll fragments that do not render the profile header.
pub async fn user_id(state: &AppState, username: &str) -> Result<String> {
   if let Some(id) = user_hint_resolved(state, username)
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
   let known = user_hint_resolved(state, username)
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

/// Apply About Account from cache only. A miss is filled in the background.
pub fn apply_cached_account_context(state: &AppState, user: &mut User) {
   let username = user.username.to_lowercase();
   if username.is_empty() {
      return;
   }
   let key = cache_keys::account_context(&username);
   if let Some(context) = state.cache.get::<AccountContext>(&key) {
      apply_context_to_user(user, &context);
      return;
   }
   let Some(guard) = state.cache.start_refresh(&key) else {
      return;
   };
   let state = state.clone();
   tokio::spawn(async move {
      let _guard = guard;
      let _ = load_account_context(&state, &username).await;
   });
}

/// Load About Account, overlapping community cache and X when needed.
pub async fn load_account_context(state: &AppState, username: &str) -> Option<AccountContext> {
   let username = username.to_lowercase();
   if username.is_empty() {
      return None;
   }
   let key = cache_keys::account_context(&username);
   if let Some(cached) = state.cache.get::<AccountContext>(&key) {
      return (!cached.is_empty()).then_some(cached);
   }

   let community = community_contexts(state, slice::from_ref(&username)).await;
   let resolved = match community.into_values().next() {
      Some(context) => context,
      None => {
         state
            .api
            .get_account_context(&username)
            .await
            .unwrap_or_else(|err| {
               tracing::debug!(username, "About Account unavailable: {err}");
               AccountContext::default()
            })
      },
   };
   state.cache.set(&key, &resolved, ttl::ACCOUNT_CONTEXT);
   (!resolved.is_empty()).then_some(resolved)
}

/// Resolve about-account data for many users at once without spending X
/// quota.
pub async fn account_contexts(
   state: &AppState,
   usernames: &[String],
) -> BTreeMap<String, AccountContext> {
   let mut resolved = BTreeMap::new();
   let mut missing = Vec::new();
   for username in usernames {
      let username = username.to_lowercase();
      match state
         .cache
         .get::<AccountContext>(&cache_keys::account_context(&username))
      {
         Some(context) => {
            resolved.insert(username, context);
         },
         None => missing.push(username),
      }
   }

   for (username, context) in community_contexts(state, &missing).await {
      state.cache.set(
         &cache_keys::account_context(&username),
         &context,
         ttl::ACCOUNT_CONTEXT,
      );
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
   if !state.cache.enabled() && !state.config.config.x_posed_community_cache {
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
   state
      .api
      .get_community_account_contexts(usernames)
      .await
      .unwrap_or_else(|err| {
         tracing::debug!("X-Posed community cache unavailable: {err}");
         BTreeMap::new()
      })
}

/// Fetch one tweet, reusing either the conversation or tweet cache.
pub async fn get_cached_tweet(state: &AppState, id: &str) -> Result<Tweet> {
   if let Some(conversation) = state
      .cache
      .get::<Conversation>(&cache_keys::conversation(id))
   {
      return Ok(conversation.tweet);
   }
   let key = cache_keys::tweet(id);
   if let Some(tweet) = state.cache.get::<Tweet>(&key) {
      return Ok(tweet);
   }
   let tweet = state.api.get_tweet(id).await?;
   state.cache.set(&key, &tweet, ttl::DEFAULT);
   Ok(tweet)
}

/// Translate a tweet once per backend and cache the result.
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
   let key = cache_keys::translation(tweet.id, backend);
   if let Some(translation) = state.cache.get::<Translation>(&key) {
      return Ok(translation);
   }
   let _permit = if interactive {
      state.translation_limiter.acquire_interactive().await?
   } else {
      state.translation_limiter.acquire().await?
   };
   let translation = state.api.translate_auto(tweet, kagi_token).await?;
   if !translation.text.is_empty() {
      state.cache.set(&key, &translation, ttl::TRANSLATION);
   }
   Ok(translation)
}

/// Translate a tweet by ID via Strato without fetching the tweet first.
pub async fn get_cached_strato_translation(
   state: &AppState,
   id: &str,
   interactive: bool,
) -> Result<Translation> {
   let parsed_id = id.parse::<i64>().unwrap_or(0);
   let key = cache_keys::translation(parsed_id, "strato");
   if let Some(translation) = state.cache.get::<Translation>(&key) {
      return Ok(translation);
   }
   let _permit = if interactive {
      state.translation_limiter.acquire_interactive().await?
   } else {
      state.translation_limiter.acquire().await?
   };
   let translation = state.api.translate_tweet(id).await?;
   if !translation.text.is_empty() {
      state.cache.set(&key, &translation, ttl::TRANSLATION);
   }
   Ok(translation)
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

/// Check RSS cache and return early if hit.
pub fn check_rss_cache(state: &AppState, key: &str) -> Option<Response> {
   let cached = state.cache.get::<CachedRss>(key)?;
   Some(rss_response_with_min_id(cached.body, cached.min_id))
}

/// Cache an RSS result.
pub fn cache_rss(state: &AppState, key: &str, rss: &str, min_id: Option<i64>) {
   let cached = CachedRss {
      body: rss.to_owned(),
      min_id,
   };
   state
      .cache
      .set(key, &cached, state.config.cache.rss_minutes * 60);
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
   if let Some(seconds) = err.retry_after() {
      response
         .headers_mut()
         .insert(header::RETRY_AFTER, header::HeaderValue::from(seconds));
   }
   response
}

fn classify_error<'a>(err: &'a Error, generic: &'a str) -> (StatusCode, &'a str, &'a str) {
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
   };
   use crate::types::{
      GalleryPhoto,
      PhotoRail,
   };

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
}
