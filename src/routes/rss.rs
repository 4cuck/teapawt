use axum::{
   Router,
   extract::{
      Path,
      Query,
      State,
   },
   http::StatusCode,
   response::{
      IntoResponse,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::{
   admin_stats,
   helpers::{
      self,
      audit_first_page,
      first_page_from_store,
      remember_tweets,
      remember_user_id,
      rss_response,
      rss_response_with_min_id,
      with_user,
   },
};
use crate::{
   AppState,
   config::SearchGateMode,
   error::{
      Error,
      Result,
   },
   passes::limits::Endpoint,
   store::{
      FIRST_PAGE_FOR,
      FirstPage,
      GoodFor,
      LATER_PAGE_FOR,
      keys as store_keys,
   },
   types::{
      Conversation,
      Prefs,
      Query as SearchQuery,
      QueryKind,
      Tweet,
   },
   views::{
      rss as rss_view,
      search::SearchNotice,
   },
};

#[derive(Debug, Deserialize)]
pub struct RssQuery {
   pub cursor: Option<String>,
}

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/{username}/rss", get(user_rss))
      .route("/{username}/with_replies/rss", get(user_replies_rss))
      .route("/{username}/reposts/rss", get(user_reposts_rss))
      .route("/{username}/articles/rss", get(user_articles_rss))
      .route("/{username}/media/rss", get(user_media_rss))
      .route("/{username}/search/rss", get(user_search_rss))
      .route("/{username}/status/{id}/rss", get(thread_rss))
      .route("/{username}/lists/{slug}/rss", get(list_by_slug_rss))
      .route("/search/rss", get(search_rss))
      .route("/i/lists/{id}/rss", get(list_rss))
}

/// A search feed with no pass. Not 403: Cloudflare keeps a 403 on search paths
/// for five minutes, which would hold a reader on a newly whitelisted address
/// at this refusal.
fn search_feed_blocked(state: &AppState, mode: SearchGateMode) -> Response {
   let response = match mode {
      SearchGateMode::AdminOnly => {
         (
            StatusCode::SERVICE_UNAVAILABLE,
            "Search and search RSS feeds are temporarily in maintenance mode (administrators \
             only).",
         )
            .into_response()
      },
      SearchGateMode::BrowserMaintenance => {
         (
            StatusCode::SERVICE_UNAVAILABLE,
            super::search_gate::BROWSER_ONLY_MESSAGE,
         )
            .into_response()
      },
      SearchGateMode::Off | SearchGateMode::PassOnly | SearchGateMode::Turnstile => {
         let origin = crate::utils::host::current_origin(state.config.url_prefix());
         (
            StatusCode::PAYMENT_REQUIRED,
            format!(
               "Search and search RSS feeds require a paid Search Pass ({origin}/search-pass). \
                Sign in, add &key= and your API key to the end of this feed's address, or \
                whitelist this reader's IP address on the pass page."
            ),
         )
            .into_response()
      },
   };
   super::search_gate::denied(response)
}

/// Return a 404 error when RSS is disabled.
fn check_rss_enabled(state: &AppState) -> Result<()> {
   if !state.config.config.enable_rss {
      return Err(Error::NotFound("RSS feeds are disabled".to_owned()));
   }
   Ok(())
}

/// Which user timeline variant to fetch for RSS.
#[derive(Clone, Copy)]
enum UserRssKind {
   Tweets,
   Replies,
   Reposts,
   Articles,
   Media,
}

/// Unified user RSS handler -- handles tweets, replies, reposts, articles, and
/// media variants.
async fn user_rss_handler(
   state: &AppState,
   username: &str,
   cursor: Option<&str>,
   kind: UserRssKind,
   proxy: bool,
) -> Result<Response> {
   let feed_kind = match kind {
      UserRssKind::Tweets => "tweets",
      UserRssKind::Replies => "replies",
      UserRssKind::Reposts => "reposts",
      UserRssKind::Articles => "articles",
      UserRssKind::Media => "media",
   };

   // A feed's first page of posts is the profile's first page, read without
   // its photo rail, and the page store answers it the same way.
   let first_page = matches!(kind, UserRssKind::Tweets) && cursor.is_none();
   let stored = if first_page {
      first_page_from_store(state, username).await?
   } else {
      FirstPage::Unknown
   };
   let mut quiet = false;
   let (user, timeline) = match stored {
      FirstPage::Stored(stored) => {
         quiet = stored.quiet;
         if let Some(chosen) = stored.audit {
            audit_first_page(state, chosen, &stored.user, &stored.page);
         }
         (stored.user, stored.page.into_timeline())
      },
      FirstPage::Stale { user, rail, last } if !user.protected && !user.suspended => {
         match state.api.get_user_tweets(&user.id, None).await {
            Ok(timeline) => {
               state.store.keep_first_page(&user, &timeline, rail.as_ref());
               (*user, timeline)
            },
            // X has newer posts and did not send them: the stored ones.
            Err(err) => {
               let Some(page) = state.store.instead(last, &err) else {
                  return Err(err);
               };
               (*user, page.into_timeline())
            },
         }
      },
      // A closed account, another tab, a later cursor page, or nothing stored.
      _ => {
         let (user, timeline) = with_user(state, username, |user_id| {
            async move {
               let owner = helpers::numeric_owner(&user_id);
               let good = GoodFor::Seconds(if cursor.is_some() {
                  LATER_PAGE_FOR
               } else {
                  FIRST_PAGE_FOR
               });
               match kind {
                  UserRssKind::Tweets => {
                     if let Some(cur) = cursor {
                        let key = store_keys::profile_cursor(&user_id, cur);
                        state
                           .store
                           .fetch_answer(&key, owner, good, || {
                              state.api.get_user_tweets(&user_id, Some(cur))
                           })
                           .await
                     } else {
                        state.api.get_user_tweets(&user_id, None).await
                     }
                  },
                  UserRssKind::Replies => {
                     let key = store_keys::tab(&user_id, "replies", cursor);
                     state
                        .store
                        .fetch_answer(&key, owner, good, || {
                           state.api.get_user_tweets_and_replies(&user_id, cursor)
                        })
                        .await
                  },
                  UserRssKind::Reposts => {
                     helpers::cached_reposts(state, username, &user_id, cursor).await
                  },
                  UserRssKind::Articles => {
                     let key = store_keys::tab(&user_id, "articles", cursor);
                     state
                        .store
                        .fetch_answer(&key, owner, good, || {
                           state.api.get_user_articles(&user_id, cursor)
                        })
                        .await
                  },
                  UserRssKind::Media => {
                     let key = store_keys::tab(&user_id, "media", cursor);
                     state
                        .store
                        .fetch_answer(&key, owner, good, || {
                           state.api.get_user_media(&user_id, cursor)
                        })
                        .await
                  },
               }
            }
         })
         .await?;
         let mut timeline = timeline?;
         if let Some(cursor) = cursor {
            timeline.confine_to_cursor(cursor);
         }
         if first_page {
            state.store.keep_first_page(&user, &timeline, None);
         }
         (user, timeline)
      },
   };
   let tweets = timeline.content.into_iter().flatten().collect::<Vec<_>>();
   remember_tweets(state, &tweets);
   let rss = rss_view::render_user_rss(&user, &tweets, &state.config, feed_kind, proxy);

   let mut response = rss_response(rss, &tweets);
   let edge_ttl = if cursor.is_some() {
      Some(helpers::CURSOR_EDGE_TTL)
   } else {
      quiet.then_some(helpers::QUIET_PROFILE_EDGE_TTL)
   };
   helpers::set_tab_cache(&mut response, feed_kind, tweets.is_empty(), edge_ttl);
   Ok(response)
}

async fn user_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<RssQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   user_rss_handler(
      &state,
      &username,
      query.cursor.as_deref(),
      UserRssKind::Tweets,
      proxy,
   )
   .await
}

async fn user_replies_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<RssQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   user_rss_handler(
      &state,
      &username,
      query.cursor.as_deref(),
      UserRssKind::Replies,
      proxy,
   )
   .await
}

async fn user_reposts_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<RssQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   user_rss_handler(
      &state,
      &username,
      query.cursor.as_deref(),
      UserRssKind::Reposts,
      proxy,
   )
   .await
}

/// The profile Articles tab as a feed. The tab's page has always named this
/// path as its feed.
async fn user_articles_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<RssQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   user_rss_handler(
      &state,
      &username,
      query.cursor.as_deref(),
      UserRssKind::Articles,
      proxy,
   )
   .await
}

async fn user_media_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<RssQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   user_rss_handler(
      &state,
      &username,
      query.cursor.as_deref(),
      UserRssKind::Media,
      proxy,
   )
   .await
}

async fn search_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<super::search::SearchQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let access = state.search_gate.access(None);
   if !super::search_gate::cleared(&state, &jar, access.mode) {
      return Ok(search_feed_blocked(&state, access.mode));
   }

   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   let search_query = query.query.as_deref().unwrap_or_default();
   if search_query.is_empty() {
      return Err(Error::InvalidUrl("Search query is required".into()));
   }
   let source = match state
      .passes
      .take_search(Some(&jar), Endpoint::Rss, access.public_source())
   {
      Ok(source) => source,
      Err(limit) => return Ok(super::search_gate::limited(limit, limit.to_string())),
   };

   let built = SearchQuery::parse(search_query, QueryKind::Posts).build();
   let result = helpers::get_cached_search(&state, source, &built, None, "Latest").await?;
   let tweets = result
      .page
      .content
      .into_iter()
      .flatten()
      .collect::<Vec<_>>();
   remember_tweets(&state, &tweets);
   let rss = rss_view::render_search_rss(
      search_query,
      &tweets,
      &state.config,
      proxy,
      result.notice.map(SearchNotice::text),
   );

   Ok(admin_stats::search_result(
      rss_response(rss, &tweets),
      tweets.is_empty(),
   ))
}

/// User search RSS - search tweets from a specific user.
#[derive(Debug, Deserialize)]
pub struct UserSearchRssQuery {
   #[serde(rename = "q")]
   pub query: Option<String>,
}

async fn user_search_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<UserSearchRssQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let access = state.search_gate.access(None);
   if !super::search_gate::cleared(&state, &jar, access.mode) {
      return Ok(search_feed_blocked(&state, access.mode));
   }

   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   let search_query = query.query.as_deref().unwrap_or_default();
   if search_query.is_empty() {
      return Err(Error::InvalidUrl("Search query is required".into()));
   }
   let source =
      match state
         .passes
         .take_search(Some(&jar), Endpoint::ProfileRss, access.public_source())
      {
         Ok(source) => source,
         Err(limit) => return Ok(super::search_gate::limited(limit, limit.to_string())),
      };

   let api_query = format!("from:{username} {search_query}");
   let result = helpers::get_cached_search(&state, source, &api_query, None, "Latest").await?;
   let tweets = result
      .page
      .content
      .into_iter()
      .flatten()
      .collect::<Vec<_>>();
   remember_tweets(&state, &tweets);
   let rss = rss_view::render_search_rss(
      &format!("from:{username} {search_query}"),
      &tweets,
      &state.config,
      proxy,
      result.notice.map(SearchNotice::text),
   );

   Ok(admin_stats::search_result(
      rss_response(rss, &tweets),
      tweets.is_empty(),
   ))
}

/// RSS feed for a conversation thread (main tweet + self-thread).
async fn thread_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((username, id)): Path<(String, String)>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;

   let ranking = Prefs::thread_ranking_mode(&state.config);
   let conversation = if let Some(served) = state.store.post_alone(&username, &id).await {
      Conversation {
         tweet: served.value,
         ..Conversation::default()
      }
   } else {
      super::status::first_page(&state, &id, ranking).await?
   };

   // Collect thread tweet references: before → main → after
   let mut tweets: Vec<&Tweet> = Vec::new();
   for tweet in &conversation.before.content {
      if tweet.available {
         tweets.push(tweet);
      }
   }
   if conversation.tweet.available {
      tweets.push(&conversation.tweet);
   }
   for tweet in &conversation.after.content {
      if tweet.available {
         tweets.push(tweet);
      }
   }
   for tweet in &tweets {
      remember_user_id(&state, &tweet.user);
      if let Some(quote) = tweet.quote.as_deref() {
         remember_user_id(&state, &quote.user);
      }
      if let Some(retweet) = tweet.retweet.as_deref() {
         remember_user_id(&state, &retweet.user);
         if let Some(quote) = retweet.quote.as_deref() {
            remember_user_id(&state, &quote.user);
         }
      }
   }

   let rss = rss_view::render_thread_rss(&conversation.tweet, &tweets, &state.config, proxy);
   let min_id = tweets.iter().map(|tweet| tweet.id).min();
   let mut response = rss_response_with_min_id(rss, min_id);
   if conversation.tweet.syndicated {
      super::import::no_store(response.headers_mut());
   } else {
      helpers::set_edge_ttl(&mut response, helpers::post_edge_ttl(&id));
   }
   Ok(response)
}

async fn list_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<RssQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   let cursor = query.cursor.as_deref();
   let list_key = store_keys::list_meta(&id);
   let list_ttl = i64::try_from(state.config.cache.list_minutes * 60).unwrap_or(LATER_PAGE_FOR);
   let tweets_key = store_keys::list_tweets(&id, cursor);
   let tweets_good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });

   let (list, timeline) = tokio::join!(
      state
         .store
         .fetch_answer(&list_key, None, GoodFor::Seconds(list_ttl), || {
            state.api.get_list(&id)
         }),
      state.store.fetch_answer(&tweets_key, None, tweets_good, || {
         state.api.get_list_tweets(&id, cursor)
      }),
   );
   let list = list?;
   let timeline = timeline?;
   let tweets = timeline.content.into_iter().flatten().collect::<Vec<_>>();
   remember_tweets(&state, &tweets);
   let rss = rss_view::render_list_rss(&list, &tweets, &state.config, proxy);

   let mut response = rss_response(rss, &tweets);
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}

/// List RSS by owner username and slug.
async fn list_by_slug_rss(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((username, slug)): Path<(String, String)>,
   Query(query): Query<RssQuery>,
) -> Result<Response> {
   check_rss_enabled(&state)?;
   let proxy = Prefs::from_cookies(&jar, &state.config).proxy_media;
   let cursor = query.cursor.as_deref();

   let slug_key = format!("list_slug|{}|{slug}", username.to_lowercase());
   let list_ttl = i64::try_from(state.config.cache.list_minutes * 60).unwrap_or(LATER_PAGE_FOR);
   let list = state
      .store
      .fetch_answer(&slug_key, None, GoodFor::Seconds(list_ttl), || {
         state.api.get_list_by_slug(&username, &slug)
      })
      .await?;
   let tweets_key = store_keys::list_tweets(&list.id, cursor);
   let tweets_good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let timeline = state
      .store
      .fetch_answer(&tweets_key, None, tweets_good, || {
         state.api.get_list_tweets(&list.id, cursor)
      })
      .await?;
   let tweets = timeline.content.into_iter().flatten().collect::<Vec<_>>();
   remember_tweets(&state, &tweets);
   let rss = rss_view::render_list_rss(&list, &tweets, &state.config, proxy);

   let mut response = rss_response(rss, &tweets);
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}
