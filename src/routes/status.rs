use axum::{
   Router,
   extract::{
      Path,
      Query,
      State,
   },
   http::{
      HeaderMap,
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse as _,
      Redirect,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use maud::html;
use serde::Deserialize;
use tweet_view::{
   TweetRenderer,
   render_reply_chains,
   thread_context,
};

use super::{
   admin_stats,
   helpers,
   helpers::{
      get_cached_strato_translation,
      get_cached_translation,
      get_cached_tweet,
   },
};
use crate::{
   AppState,
   cache::{
      keys as cache_keys,
      ttl,
   },
   config::Config,
   error::{
      Error,
      Result,
   },
   types::{
      Conversation,
      Prefs,
   },
   views::{
      embed,
      layout,
      timeline::{
         render_timeline_with_prefs,
         render_to_top_with_focus,
      },
      tweet as tweet_view,
      user_list,
   },
};

const PREVIEW_AGENTS: [&str; 6] = [
   "Discordbot/",
   "Slackbot",
   "TelegramBot",
   "WhatsApp",
   "facebookexternalhit/",
   "Twitterbot/",
];

#[derive(Debug, Deserialize)]
struct StatusParams {
   username: String,
   id:       String,
}

#[derive(Debug, Deserialize)]
struct PhotoParams {
   username: String,
   id:       String,
   idx:      usize,
}

#[derive(Debug, Deserialize)]
pub struct StatusQuery {
   pub cursor:    Option<String>,
   pub scroll:    Option<String>,
   pub sort:      Option<String>,
   #[serde(rename = "cf-turnstile-response")]
   pub turnstile: Option<String>,
}

/// Path for this post, keeping a non-default reply order in the query.
fn status_path(username: &str, id: &str, sort_key: &str, default_key: &str) -> String {
   let base = format!("/{username}/status/{id}");
   if sort_key == default_key {
      base
   } else {
      format!("{base}?sort={sort_key}")
   }
}

pub fn router() -> Router<AppState> {
   let mut router = Router::new();

   for prefix in ["status", "statuses"] {
      router = router
         .route(&format!("/{{username}}/{prefix}/{{id}}"), get(status))
         .route(
            &format!("/{{username}}/{prefix}/{{id}}/photo"),
            get(status_media_redirect),
         )
         .route(
            &format!("/{{username}}/{prefix}/{{id}}/photo/{{idx}}"),
            get(status_photo),
         )
         .route(
            &format!("/{{username}}/{prefix}/{{id}}/video"),
            get(status_media_redirect),
         )
         .route(
            &format!("/{{username}}/{prefix}/{{id}}/video/{{idx}}"),
            get(status_media_redirect),
         )
         .route(
            &format!("/{{username}}/{prefix}/{{id}}/history"),
            get(edit_history),
         )
         .route(
            &format!("/{{username}}/{prefix}/{{id}}/retweets"),
            get(retweets),
         )
         .route(
            &format!("/{{username}}/{prefix}/{{id}}/quotes"),
            get(quotes).post(quotes_submit),
         );
   }

   router
      .route("/{username}/thread/{id}", get(thread_redirect))
      .route("/i/status/{id}", get(status_by_id))
      .route("/i/web/status/{id}", get(status_by_id))
      .route("/i/user/{id}", get(user_by_id))
      .route("/translate/{id}", get(translate))
}

async fn thread_redirect(Path((username, id)): Path<(String, String)>) -> Response {
   Redirect::to(&format!("/{username}/status/{id}")).into_response()
}

/// Redirect legacy media URLs (photo/video) to the main status page.
/// Named fields so `/video/1` still redirects; the extra index is ignored.
async fn status_media_redirect(Path(params): Path<StatusParams>) -> Response {
   Redirect::to(&format!("/{}/status/{}", params.username, params.id)).into_response()
}

/// Link unfurlers get the status page narrowed to the one photo, so the
/// preview shows that image instead of the whole post's media.
async fn status_photo(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Path(params): Path<PhotoParams>,
   Query(query): Query<StatusQuery>,
) -> Result<Response> {
   let user_agent = headers
      .get(header::USER_AGENT)
      .and_then(|value| value.to_str().ok())
      .unwrap_or_default();

   if !PREVIEW_AGENTS
      .iter()
      .any(|agent| user_agent.contains(agent))
   {
      return Ok(
         Redirect::to(&format!("/{}/status/{}", params.username, params.id)).into_response(),
      );
   }

   render_status(
      state,
      &jar,
      &headers,
      params.username,
      params.id,
      query,
      params.idx.checked_sub(1),
   )
   .await
}

async fn status(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Path((username, id)): Path<(String, String)>,
   Query(query): Query<StatusQuery>,
) -> Result<Response> {
   render_status(state, &jar, &headers, username, id, query, None).await
}

#[expect(
   clippy::cognitive_complexity,
   reason = "status handler has many conditional branches for caching, scrolling, pagination, and \
             translation"
)]
async fn render_status(
   state: AppState,
   jar: &CookieJar,
   headers: &HeaderMap,
   username: String,
   id: String,
   query: StatusQuery,
   photo: Option<usize>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(jar, &state.config);
   let user_agent = headers
      .get(header::USER_AGENT)
      .and_then(|value| value.to_str().ok())
      .unwrap_or_default();
   let is_discord = user_agent.contains("Discordbot");
   let is_preview = PREVIEW_AGENTS
      .iter()
      .any(|agent| user_agent.contains(agent));

   let sort_key = prefs.resolved_reply_sort(query.sort.as_deref());
   let sort = Prefs::reply_ranking_mode(sort_key);
   let is_sorted = sort != "Relevance";
   let is_scroll = query.scroll.as_ref().is_some_and(|val| val == "true");
   let has_cursor = query.cursor.is_some();

   // Fetch conversation (with cache for first page, default sort only).
   // Non-scroll cursor pages omit the focal tweet in X's response, so fetch the
   // first page in the same wave when it is not cached.
   let (conv_result, mut prefetched_first) = if !has_cursor && !is_sorted {
      let cache_key = cache_keys::conversation(&id);
      if let Some(cached) = state.cache.get(&cache_key) {
         tracing::debug!("Cache hit for conversation: {id}");
         (Ok(cached), None)
      } else {
         let result = state.api.get_conversation(&id, None, sort).await;
         if let Ok(ref conv) = result {
            state.cache.set(&cache_key, conv, ttl::DEFAULT);
         }
         (result, None)
      }
   } else if has_cursor && !is_scroll {
      let cache_key = cache_keys::conversation(&id);
      let cached_first = (!is_sorted)
         .then(|| state.cache.get::<Conversation>(&cache_key))
         .flatten();
      if let Some(first) = cached_first {
         let result = state
            .api
            .get_conversation(&id, query.cursor.as_deref(), sort)
            .await;
         (result, Some(Ok(first)))
      } else {
         let (cursor_res, first_res) = tokio::join!(
            state
               .api
               .get_conversation(&id, query.cursor.as_deref(), sort),
            state.api.get_conversation(&id, None, sort),
         );
         if !is_sorted && let Ok(ref first) = first_res {
            state.cache.set(&cache_key, first, ttl::DEFAULT);
         }
         (cursor_res, Some(first_res))
      }
   } else {
      let result = state
         .api
         .get_conversation(&id, query.cursor.as_deref(), sort)
         .await;
      (result, None)
   };

   match conv_result {
      Ok(mut conversation) => {
         helpers::enrich_conversation(&state, &mut conversation).await;

         let focused_photo = photo.filter(|&idx| conversation.tweet.keep_only_photo(idx));
         let unfurl = embed::Unfurl {
            photo:   focused_photo,
            discord: is_discord,
         };

         // Auto-translate for link-preview unfurlers (OG tags show translated text).
         // Human visitors use the interactive "Translate post" button instead of
         // blocking the page load on an upstream translation call.
         if is_preview
            && !is_discord
            && !is_scroll
            && !has_cursor
            && conversation.tweet.is_translatable
         {
            let kagi = &state.config.config.kagi_token;
            let token = (!kagi.is_empty()).then_some(kagi.as_str());
            if let Ok(tl) = get_cached_translation(&state, &conversation.tweet, token, false).await
               && !tl.text.is_empty()
            {
               conversation.tweet.translation = Some(tl);
            }
         }

         // For AJAX scroll requests, return only the replies HTML fragment.
         // Check this first because paginated responses omit the main tweet.
         if is_scroll {
            if conversation.replies.content.is_empty() {
               return Ok(StatusCode::NO_CONTENT.into_response());
            }
            // infiniteScroll.js picks replies out of the fragment with
            // `.replies > div`, so the fragment needs the same wrapper the page
            // has or nothing it loads is ever shown.
            let content = html! {
                div class="replies" {
                    (render_reply_chains(
                        &conversation.replies.content,
                        conversation.replies.bottom.as_deref().unwrap_or_default(),
                        &username,
                        &id,
                        &state.config,
                        &prefs,
                        sort_key,
                    ))
                }
            };
            return Ok(Html(content.into_string()).into_response());
         }

         // Paginated requests with no replies indicate that the cursor reached a
         // dead end. Render the first page without the bottom cursor so "Load more
         // replies" disappears.
         if has_cursor && conversation.replies.content.is_empty() {
            let mut first_page = match prefetched_first.take() {
               Some(res) => res?,
               None => state.api.get_conversation(&id, None, sort).await?,
            };
            helpers::enrich_conversation(&state, &mut first_page).await;
            first_page.replies.bottom = None;
            if let Some(idx) = focused_photo {
               first_page.tweet.keep_only_photo(idx);
            }
            return Ok(render_conversation(
               &first_page,
               false,
               &username,
               &id,
               &prefs,
               &state.config,
               sort_key,
               unfurl,
            ));
         }

         // Paginated responses (with cursor) don't include the main tweet.
         // Recover it from the parallel first-page fetch or cache.
         #[expect(clippy::shadow_same, reason = "rebinding as mutable")]
         let mut conversation = conversation;
         if conversation.tweet.id == 0 && has_cursor {
            if let Some(Ok(mut fresh)) = prefetched_first.take() {
               helpers::enrich_conversation(&state, &mut fresh).await;
               conversation.tweet = fresh.tweet;
            } else if let Ok(mut fresh) = state.api.get_conversation(&id, None, sort).await {
               helpers::enrich_conversation(&state, &mut fresh).await;
               conversation.tweet = fresh.tweet;
            }
            if let Some(idx) = focused_photo {
               conversation.tweet.keep_only_photo(idx);
            }
         }

         Ok(render_conversation(
            &conversation,
            has_cursor,
            &username,
            &id,
            &prefs,
            &state.config,
            sort_key,
            unfurl,
         ))
      },
      Err(Error::TweetNotFound(msg)) => {
         let markup = layout::render_error(&state.config, "Tweet not found", &msg);
         Ok((StatusCode::NOT_FOUND, Html(markup.into_string())).into_response())
      },
      Err(err) => Ok(helpers::api_error(&state.config, &err)),
   }
}

/// Render a conversation page (first page or paginated replies).
#[expect(
   clippy::too_many_arguments,
   reason = "rendering needs route identity, preferences, sorting, and scraper mode"
)]
fn render_conversation(
   conversation: &Conversation,
   has_cursor: bool,
   username: &str,
   id: &str,
   prefs: &Prefs,
   config: &Config,
   sort_key: &str,
   unfurl: embed::Unfurl,
) -> Response {
   let tweet = &conversation.tweet;

   // If the main tweet is unavailable (tombstone/withheld), show error
   if !tweet.available && tweet.id == 0 {
      let msg = if tweet.tombstone.is_empty() {
         "Tweet is unavailable"
      } else {
         &tweet.tombstone
      };
      let markup = layout::render_error(config, "Tweet not found", msg);
      return (StatusCode::NOT_FOUND, Html(markup.into_string())).into_response();
   }

   // The three orders sit in the stats row. The saved default is the link
   // without `?sort=`, so changing order is one click and a post opens on it.
   let has_replies = !prefs.hide_replies && !conversation.replies.content.is_empty();
   let default_sort = prefs.resolved_reply_sort(None);
   let sort_toggle = (has_replies && !has_cursor).then(|| {
      html! {
          div class="reply-sort" {
              @for (label, value) in [("Relevant", "relevance"), ("Recent", "recency"), ("Likes", "likes")] {
                  @let href = format!("{}#r", status_path(username, id, value, default_sort));
                  @if value == sort_key {
                      strong class="reply-sort-option active" { (label) }
                  } @else {
                      a class="reply-sort-option" href=(href) { (label) }
                  }
              }
          }
      }
   });

   let content = html! {
       div class="conversation" {
           @if has_cursor {
               // Render paginated replies with a compact tweet header
               div class="main-thread" {
                   div class="main-tweet" id="m" {
                       (TweetRenderer::new(tweet, config, false).prefs(prefs).render())
                   }
               }
               div class="timeline-item show-more" {
                   a href=(format!("{}#r", status_path(username, id, sort_key, default_sort))) { "Back to tweet" }
               }
               (tweet_view::render_thread_context(tweet, config, prefs))
               div class="replies" id="r" {
                   (render_reply_chains(
                       &conversation.replies.content,
                       conversation.replies.bottom.as_deref().unwrap_or_default(),
                       username,
                       id,
                       config,
                       prefs,
                       sort_key,
                   ))
               }
           } @else {
               div class="main-thread" {
                   // Before context (parent tweets) with thread line
                   @if !conversation.before.content.is_empty() {
                       div class="before-tweet thread-line" {
                           // "Earlier replies" link when thread doesn't start at root
                           @let first = &conversation.before.content[0];
                           @if tweet.thread_id != first.id && (first.reply_id > 0 || !first.available) {
                               div class="timeline-item more-replies earlier-replies" {
                                   a class="more-replies-text" href=(format!("/{}/status/{}#m", first.user.username, first.id)) {
                                       "earlier replies"
                                   }
                               }
                           }
                           @let before_len = conversation.before.content.len();
                           @for (idx, tw) in conversation.before.content.iter().enumerate() {
                               @let ctx = thread_context(idx, before_len, false);
                               (TweetRenderer::new(tw, config, false).prefs(prefs).thread_ctx(ctx).render())
                           }
                       }
                   }

                   // Highlight the larger main tweet and inject sorting into its stats row
                   @let has_after = !conversation.after.content.is_empty();
                   @let after_class = if has_after { "thread thread-line" } else { "" };
                   div class="main-tweet" id="m" {
                       (TweetRenderer::new(tweet, config, true)
                           .prefs(prefs)
                           .extra_class(after_class)
                           .sort_toggle(sort_toggle.as_ref())
                           .render())
                   }

                   // After context (thread continuation) with thread line
                   @if has_after {
                       div class="after-tweet thread-line" {
                           @let after_len = conversation.after.content.len();
                           @let has_more = conversation.after.has_more;
                           @for (idx, tw) in conversation.after.content.iter().enumerate() {
                               @let is_last = idx == after_len - 1 && !has_more;
                               @let ctx = thread_context(idx, after_len, is_last);
                               (TweetRenderer::new(tw, config, false).prefs(prefs).thread_ctx(ctx).render())
                           }
                           @if has_more {
                               @if let Some(last_after) = conversation.after.content.last() {
                                   div class="timeline-item more-replies" {
                                       @if last_after.available {
                                           a class="more-replies-text" href=(format!("/{}/status/{}#m", last_after.user.username, last_after.id)) {
                                               "more replies"
                                           }
                                       } @else {
                                           a class="more-replies-text" { "more replies" }
                                       }
                                   }
                               }
                           }
                       }
                   }
               }

               // Replies section
               @if has_replies {
                   (tweet_view::render_thread_context(tweet, config, prefs))
                   div class="replies" id="r" {
                       (render_reply_chains(
                           &conversation.replies.content,
                           conversation.replies.bottom.as_deref().unwrap_or_default(),
                           username,
                           id,
                           config,
                           prefs,
                           sort_key,
                       ))
                   }
               }
           }

           // Scroll to top button
           (render_to_top_with_focus("#m"))

       }
   };

   let markup = embed::render_status_page(tweet, &content, prefs, config, username, id, unfurl);
   let mut response = Html(markup.into_string()).into_response();
   if unfurl.discord {
      // Discord gets a stripped `<head>` without `og:type` or `og:image`
      // (it reads media from `/api/v1/statuses/{id}`). Keep that copy out of
      // shared caches so another reader — notably Apple Messages — is never
      // served it in place of the full metadata.
      super::import::no_store(response.headers_mut());
   }
   response
}

async fn status_by_id(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Path(id): Path<String>,
   Query(query): Query<StatusQuery>,
) -> Result<Response> {
   // Validate tweet ID is numeric
   if id.parse::<u64>().is_err() {
      return Ok((
         StatusCode::NOT_FOUND,
         Html(layout::render_error(&state.config, "Not Found", "Invalid tweet ID").into_string()),
      )
         .into_response());
   }

   let prefs = Prefs::from_cookies(&jar, &state.config);
   let user_agent = headers
      .get(header::USER_AGENT)
      .and_then(|value| value.to_str().ok())
      .unwrap_or_default();
   let discord_activity = user_agent.contains("Discordbot");
   let is_preview = PREVIEW_AGENTS
      .iter()
      .any(|agent| user_agent.contains(agent));
   let sort_key = prefs.resolved_reply_sort(query.sort.as_deref());
   let sort = Prefs::reply_ranking_mode(sort_key);

   // Fetch the conversation directly and render the tweet page inline instead of
   // redirecting, matching X.com behaviour.
   let cache_key = cache_keys::conversation(&id);
   let conv_result = if query.cursor.is_none() && sort == "Relevance" {
      if let Some(cached) = state.cache.get(&cache_key) {
         Ok(cached)
      } else {
         let result = state.api.get_conversation(&id, None, sort).await;
         if let Ok(ref conv) = result {
            state.cache.set(&cache_key, conv, ttl::DEFAULT);
         }
         result
      }
   } else {
      state
         .api
         .get_conversation(&id, query.cursor.as_deref(), sort)
         .await
   };

   match conv_result {
      Ok(mut conversation) => {
         helpers::enrich_conversation(&state, &mut conversation).await;
         // Auto-translate for link-preview unfurlers (OG tags show translated text).
         if is_preview && !discord_activity && conversation.tweet.is_translatable {
            let kagi = &state.config.config.kagi_token;
            let token = (!kagi.is_empty()).then_some(kagi.as_str());
            if let Ok(tl) = get_cached_translation(&state, &conversation.tweet, token, false).await
               && !tl.text.is_empty()
            {
               conversation.tweet.translation = Some(tl);
            }
         }

         let username = conversation.tweet.user.username.clone();
         let unfurl = embed::Unfurl {
            photo:   None,
            discord: discord_activity,
         };
         Ok(render_conversation(
            &conversation,
            query.cursor.is_some(),
            &username,
            &id,
            &prefs,
            &state.config,
            sort_key,
            unfurl,
         ))
      },
      Err(Error::TweetNotFound(msg)) => {
         let markup = layout::render_error(&state.config, "Tweet not found", &msg);
         Ok((StatusCode::NOT_FOUND, Html(markup.into_string())).into_response())
      },
      Err(err) => Ok(helpers::api_error(&state.config, &err)),
   }
}

/// Translate a tweet and return an HTML fragment for an htmx swap.
/// Uses Kagi Translate if the user has a token set, otherwise Twitter's Strato
/// API.
async fn translate(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
) -> Result<Response> {
   if id.len() > 19 || !id.chars().all(|ch| ch.is_ascii_digit()) {
      return Ok(StatusCode::BAD_REQUEST.into_response());
   }

   // Prefer the user cookie, then server config, then Twitter Strato
   let kagi_token = jar
      .get("kagiToken")
      .map(|cookie| cookie.value().to_owned())
      .filter(|val| !val.is_empty())
      .or_else(|| {
         let server_token = &state.config.config.kagi_token;
         (!server_token.is_empty()).then(|| server_token.clone())
      });

   let result = if let Some(ref token) = kagi_token {
      match get_cached_tweet(&state, &id).await {
         Ok(tweet) => get_cached_translation(&state, &tweet, Some(token.as_str()), true).await,
         Err(err) => Err(err),
      }
   } else {
      get_cached_strato_translation(&state, &id, true).await
   };

   match result {
      Ok(tl) if !tl.text.is_empty() => {
         let markup = html! {
            div class="translation" dir="auto" {
               div class="translation-header" {
                  "Translated from " (tl.source_lang_display)
               }
               div class="translation-text" { (tl.text) }
            }
         };
         Ok(Html(markup.into_string()).into_response())
      },
      Ok(_) => Ok(StatusCode::NO_CONTENT.into_response()),
      Err(err) => {
         tracing::warn!("Translation failed for {id}: {err}");
         let message = if err.is_upstream_limit() {
            "Translation is busy right now. Try again in a moment."
         } else {
            "Couldn't translate this post."
         };
         let markup = html! {
            div class="translation-error" dir="auto" {
               (message)
               button class="translate-btn"
                  hx-get=(format!("/translate/{id}"))
                  hx-swap="outerHTML"
                  hx-indicator="closest .translate-btn" {
                  "Translate post"
               }
            }
         };
         Ok(Html(markup.into_string()).into_response())
      },
   }
}

/// Lookup user by ID and redirect to their profile.
async fn user_by_id(State(state): State<AppState>, Path(id): Path<String>) -> Result<Response> {
   if let Some(username) = crate::cache::ids::username_for(&id) {
      return Ok(Redirect::to(&format!("/{username}")).into_response());
   }

   match state.api.get_user_by_id(&id).await {
      Ok(user) => {
         helpers::remember_user_id(&state, &user);
         Ok(Redirect::to(&format!("/{}", user.username)).into_response())
      },
      Err(Error::UserNotFound(msg)) => {
         let content = html! {
             div class="error-page" {
                 h1 { "User Not Found" }
                 p { (msg) }
                 p class="user-id" { "User ID: " (id) }
             }
         };
         let markup = layout::PageLayout::new(&state.config, "User Not Found", content).render();
         Ok((StatusCode::NOT_FOUND, Html(markup.into_string())).into_response())
      },
      Err(err) => Ok(helpers::api_error(&state.config, &err)),
   }
}

/// Render the back-arrow + Retweets/Quotes tab bar.
fn engagement_tabs(username: &str, id: &str, active: &str) -> maud::Markup {
   let base = format!("/{username}/status/{id}");
   let rt_class = if active == "retweets" {
      "tab-item active"
   } else {
      "tab-item"
   };
   let qt_class = if active == "quotes" {
      "tab-item active"
   } else {
      "tab-item"
   };

   html! {
       div class="engagement-header" {
           a class="back-arrow" href=(format!("{base}#m")) { "\u{2190}" }
           ul class="tab" {
               li class=(rt_class) { a rel="nofollow" href=(format!("{base}/retweets")) { "Retweets" } }
               li class=(qt_class) { a rel="nofollow" href=(format!("{base}/quotes")) { "Quotes" } }
           }
       }
   }
}

/// Render users who retweeted with infinite scrolling support.
async fn retweets(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((username, id)): Path<(String, String)>,
   Query(query): Query<StatusQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let is_scroll = query.scroll.as_deref() == Some("true");

   let result = state
      .api
      .get_retweeters(&id, query.cursor.as_deref())
      .await?;
   for user in &result.content {
      helpers::remember_user_id(&state, user);
   }

   let cursor = result.bottom.as_deref();
   let base_url = format!("/{username}/status/{id}/retweets");

   // Return only the user list HTML fragment for a scroll request
   if is_scroll {
      let fragment = user_list::render_user_list(
         &result.content,
         &state.config,
         cursor,
         Some(&base_url),
         Some(&prefs),
      );
      return Ok(Html(fragment.into_string()).into_response());
   }

   let content = html! {
       div class="timeline-container" {
           (engagement_tabs(&username, &id, "retweets"))
           (user_list::render_user_list(&result.content, &state.config, cursor, Some(&base_url), Some(&prefs)))
       }
   };

   let title = format!("Retweets - @{username}/status/{id}");
   let markup = layout::PageLayout::new(&state.config, &title, content)
      .prefs(&prefs)
      .render();
   Ok(Html(markup.into_string()).into_response())
}

/// Render tweets that quote this tweet with infinite scrolling support.
async fn quotes_submit(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(params): Path<(String, String)>,
   axum::Form(query): axum::Form<StatusQuery>,
) -> Result<Response> {
   quotes(State(state), jar, Path(params), Query(query)).await
}

async fn quotes(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((username, id)): Path<(String, String)>,
   Query(query): Query<StatusQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let is_scroll = query.scroll.as_deref() == Some("true");
   let search_query = format!("quoted_tweet_id:{id}");
   let action = format!("/{username}/status/{id}/quotes");
   let mut fields = Vec::new();
   if let Some(cursor) = query.cursor.as_deref().filter(|cursor| !cursor.is_empty()) {
      fields.push(("cursor", cursor));
   }
   let resume = if fields.is_empty() {
      action.clone()
   } else {
      format!(
         "{action}?cursor={}",
         percent_encoding::utf8_percent_encode(fields[0].1, percent_encoding::NON_ALPHANUMERIC)
      )
   };
   if let Err(response) = super::search_gate::admit(
      &state,
      &jar,
      &prefs,
      query.turnstile.as_deref(),
      super::search_gate::Prompt {
         resume: &resume,
         action: &action,
         fields: &fields,
      },
   )
   .await
   {
      return Ok(response);
   }

   let timeline = state
      .api
      .search(&search_query, query.cursor.as_deref(), "Latest")
      .await?;

   let mut groups = timeline.content;
   let empty = groups.iter().all(Vec::is_empty);
   helpers::enrich_tweet_groups(&state, &mut groups).await;
   for group in &groups {
      helpers::remember_tweets(&state, group);
   }
   let cursor = timeline.bottom.as_deref();
   let base_url = format!("/{username}/status/{id}/quotes");

   // Return only the timeline HTML fragment for a scroll request
   if is_scroll {
      let fragment = render_timeline_with_prefs(
         &groups,
         &state.config,
         cursor,
         Some(&base_url),
         &prefs,
         None,
      );
      return Ok(admin_stats::search_result(
         Html(fragment.into_string()).into_response(),
         empty,
      ));
   }

   let content = html! {
       div class="timeline-container" {
           (engagement_tabs(&username, &id, "quotes"))
           (render_timeline_with_prefs(&groups, &state.config, cursor, Some(&base_url), &prefs, None))
       }
   };

   let title = format!("Quotes - @{username}/status/{id}");
   let markup = layout::PageLayout::new(&state.config, &title, content)
      .prefs(&prefs)
      .render();
   Ok(admin_stats::search_result(
      Html(markup.into_string()).into_response(),
      empty,
   ))
}

/// Edit history page handler.
async fn edit_history(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((username, id)): Path<(String, String)>,
) -> Result<Response> {
   // Validate tweet ID
   if id.len() > 19 || !id.chars().all(|ch| ch.is_ascii_digit()) {
      let markup = layout::render_error(&state.config, "Not Found", "Invalid tweet ID");
      return Ok((StatusCode::NOT_FOUND, Html(markup.into_string())).into_response());
   }

   let prefs = Prefs::from_cookies(&jar, &state.config);

   if let Ok(edits) = state.api.get_edit_history(&id).await {
      let title = format!(
         "Edit History: {} (@{})",
         edits.latest.text.chars().take(40).collect::<String>(),
         if edits.latest.user.username.is_empty() {
            &username
         } else {
            &edits.latest.user.username
         }
      );

      let content = html! {
          div class="edit-history" {
              div class="latest-edit" {
                  div class="edit-history-header" { "Latest post" }
                  (TweetRenderer::new(&edits.latest, &state.config, false)
                     .prefs(&prefs)
                     .render())
              }
              @if !edits.history.is_empty() {
                  div class="previous-edits" {
                      div class="edit-history-header" { "Version history" }
                      @for tweet in &edits.history {
                          div class="tweet-edit" {
                              (TweetRenderer::new(tweet, &state.config, false)
                                 .prefs(&prefs)
                                 .render())
                          }
                      }
                  }
              }
          }
      };

      let markup = layout::PageLayout::new(&state.config, &title, content)
         .prefs(&prefs)
         .render();
      Ok(Html(markup.into_string()).into_response())
   } else {
      let markup = layout::render_error(&state.config, "Not Found", "Tweet edit history not found");
      Ok((StatusCode::NOT_FOUND, Html(markup.into_string())).into_response())
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::types::{
      Tweet,
      User,
   };

   fn sample_conversation() -> Conversation {
      Conversation {
         tweet: Tweet {
            id: 420,
            text: "hello world".to_owned(),
            available: true,
            user: User {
               id: "1".to_owned(),
               username: "author".to_owned(),
               fullname: "Author".to_owned(),
               ..User::default()
            },
            ..Tweet::default()
         },
         ..Conversation::default()
      }
   }

   #[test]
   fn discord_status_responses_are_kept_out_of_shared_caches() {
      let conv = sample_conversation();
      let config = Config::for_tests();
      let prefs = Prefs::default();

      let discord = render_conversation(
         &conv,
         false,
         "author",
         "420",
         &prefs,
         &config,
         "relevance",
         embed::Unfurl {
            photo:   None,
            discord: true,
         },
      );
      let headers = discord.headers();
      assert_eq!(headers[header::CACHE_CONTROL], "private, no-store");
      assert_eq!(headers["cdn-cache-control"], "no-store");
      assert_eq!(headers["cloudflare-cdn-cache-control"], "no-store");

      let generic = render_conversation(
         &conv,
         false,
         "author",
         "420",
         &prefs,
         &config,
         "relevance",
         embed::Unfurl::default(),
      );
      assert!(generic.headers().get(header::CACHE_CONTROL).is_none());
      assert!(generic.headers().get("cdn-cache-control").is_none());
   }
}
