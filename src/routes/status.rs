use std::{
   future::Future,
   ops::ControlFlow,
};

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
   config::Config,
   error::{
      Error,
      Result,
   },
   store::{
      Audit,
      FIRST_PAGE_FOR,
      GoodFor,
      LATER_PAGE_FOR,
      keys as store_keys,
   },
   types::{
      Chain,
      Conversation,
      PaginatedResult,
      Prefs,
      Translation,
   },
   views::{
      embed,
      layout,
      search::with_notice,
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

/// Race only the local reads. A standalone post wins even if the thread
/// arrived first, and never waits for a slower thread lookup.
async fn prefer_post<P, T>(
   post: impl Future<Output = Option<P>>,
   thread: impl Future<Output = T>,
) -> ControlFlow<P, T> {
   tokio::pin!(post, thread);
   tokio::select! {
      biased;
      served = &mut post => match served {
         Some(standalone) => ControlFlow::Break(standalone),
         None => ControlFlow::Continue(thread.await),
      },
      cached = &mut thread => post.await.map_or(ControlFlow::Continue(cached), ControlFlow::Break),
   }
}

#[derive(Clone, Copy)]
enum ThreadView {
   /// A cursor may need the first page for its header or a dead end.
   Status,
   /// The requested page only, including feeds and embeds.
   Post,
   /// A preview cannot answer a request for replies (API and scroll).
   Replies,
}

pub(super) async fn reply_page(
   state: &AppState,
   id: &str,
   cursor: Option<&str>,
   sort: &'static str,
) -> Result<PaginatedResult<Chain>> {
   let (page, _) = fetch_conversation(state, id, cursor, sort, None, ThreadView::Replies).await?;
   Ok(page.replies)
}

pub(super) async fn first_page(
   state: &AppState,
   id: &str,
   sort: &'static str,
) -> Result<Conversation> {
   let (page, _) = fetch_conversation(state, id, None, sort, None, ThreadView::Post).await?;
   Ok(page)
}

/// Return the page to enrich and whether to render it as paginated replies.
/// Probe both cursor and first-page keys together. A cold cursor normally
/// omits the focal post, so keep the two existing fetches concurrent.
async fn fetch_conversation(
   state: &AppState,
   id: &str,
   cursor: Option<&str>,
   sort: &'static str,
   username: Option<&str>,
   view: ThreadView,
) -> Result<(Conversation, bool)> {
   let owner = match username {
      Some(name) => helpers::known_owner(name).await,
      None => None,
   };
   let mut requests = Vec::with_capacity(2);
   if cursor.is_some() {
      requests.push((
         store_keys::thread(id, sort, cursor),
         owner,
         GoodFor::Seconds(LATER_PAGE_FOR),
      ));
   }
   if cursor.is_none() || matches!(view, ThreadView::Status) {
      let good = helpers::numeric_owner(id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post);
      requests.push((store_keys::thread(id, sort, None), owner, good));
   }

   let lookup = state.store.answers_batch::<Conversation>(&requests);
   let mut answers = if let Some(handle) =
      username.filter(|_| cursor.is_none() && matches!(view, ThreadView::Status))
   {
      match prefer_post(state.store.post_alone(handle, id), lookup).await {
         ControlFlow::Break(served) => {
            if let Some(audit) = served.audit {
               audit_post(state, audit, id, sort);
            }
            let page = Conversation {
               tweet: served.value,
               ..Conversation::default()
            };
            return Ok((page, false));
         },
         ControlFlow::Continue(cached) => cached,
      }
   } else {
      lookup.await
   };

   // The large network future is only allocated when the lookup misses.
   let mut fetch = |key, after| {
      let detail = state.store.fetch_after_lookup(
         key,
         owner,
         answers.next().flatten(),
         |_| true,
         move || Box::pin(state.api.get_conversation(id, after, sort)),
      );
      async move {
         // Only after the store has tried a still-usable older TweetDetail.
         // A preview must never replace that row or look like zero replies.
         match detail.await {
            Err(err) if after.is_none() && !matches!(view, ThreadView::Replies) => {
               Box::pin(helpers::syndication_fallback(state, id, err)).await
            },
            result => result,
         }
      }
   };
   let page = fetch(&requests[0].0, cursor);
   if let Some(first) = requests.get(1) {
      return Box::pin(cursor_with_first(page, async {
         fetch(&first.0, None).await
      }))
      .await;
   }
   Ok((page.await?, cursor.is_some()))
}

async fn cursor_with_first(
   page: impl Future<Output = Result<Conversation>>,
   first: impl Future<Output = Result<Conversation>>,
) -> Result<(Conversation, bool)> {
   tokio::pin!(page, first);
   tokio::select! {
      // A complete cached page or a terminal error needs no other fetch.
      biased;
      result = &mut page => {
         let cursor = result?;
         if cursor.tweet.id != 0 && !cursor.replies.content.is_empty() {
            return Ok((cursor, true));
         }
         recover_cursor(cursor, first.await)
      },
      result = &mut first => {
         if matches!(result, Err(Error::UpstreamForbidden)) {
            return Err(Error::UpstreamForbidden);
         }
         recover_cursor(page.await?, result)
      },
   }
}

fn recover_cursor(
   mut page: Conversation,
   first: Result<Conversation>,
) -> Result<(Conversation, bool)> {
   if matches!(first, Err(Error::UpstreamForbidden)) {
      return Err(Error::UpstreamForbidden);
   }
   if page.replies.content.is_empty() {
      // Dead end: show the first page without another link to this cursor.
      let mut first_page = first?;
      first_page.replies.bottom = None;
      return Ok((first_page, false));
   }
   if page.tweet.id == 0
      && let Ok(first_page) = first
   {
      page.tweet = first_page.tweet;
   }
   Ok((page, true))
}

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
   let is_scroll = query.scroll.as_ref().is_some_and(|val| val == "true");
   // An empty cursor names the first-page key, not a second page to recover.
   let cursor = query.cursor.as_deref().filter(|value| !value.is_empty());
   let view = if is_scroll {
      ThreadView::Replies
   } else {
      ThreadView::Status
   };
   let conv_result = fetch_conversation(&state, &id, cursor, sort, Some(&username), view).await;

   match conv_result {
      Ok((mut conversation, render_cursor)) => {
         if is_scroll && conversation.replies.content.is_empty() {
            return Ok(StatusCode::NO_CONTENT.into_response());
         }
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
            && query.cursor.is_none()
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

         let edge_ttl = if render_cursor {
            helpers::CURSOR_EDGE_TTL
         } else {
            helpers::post_edge_ttl(&id)
         };

         // For AJAX scroll requests, return only the replies HTML fragment.
         // Check this first because paginated responses omit the main tweet.
         if is_scroll {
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
            let mut response = Html(content.into_string()).into_response();
            helpers::set_edge_ttl(&mut response, edge_ttl);
            return Ok(response);
         }

         let mut response = render_conversation(
            &conversation,
            render_cursor,
            &username,
            &id,
            &prefs,
            &state.config,
            sort_key,
            unfurl,
         );
         helpers::set_edge_ttl(&mut response, edge_ttl);
         Ok(response)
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
               } @else if tweet.syndicated && !prefs.hide_replies {
                   div class="timeline-none" role="status" id="r" {
                       "Replies and some counts are temporarily unavailable. Reload to try again."
                   }
               }
           }

           // Scroll to top button
           (render_to_top_with_focus("#m"))

       }
   };

   let markup = embed::render_status_page(tweet, &content, prefs, config, username, id, unfurl);
   let mut response = Html(markup.into_string()).into_response();
   if unfurl.discord || tweet.syndicated {
      // Discord gets a stripped `<head>` without `og:type` or `og:image`
      // (it reads media from `/api/v1/statuses/{id}`). Keep that copy out of
      // shared caches so another reader — notably Apple Messages — is never
      // served it in place of the full metadata. A syndication preview also
      // needs the next request to try for the complete post again.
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
   let cursor = query.cursor.as_deref().filter(|value| !value.is_empty());
   let conv_result = fetch_conversation(&state, &id, cursor, sort, None, ThreadView::Post).await;

   match conv_result {
      Ok((mut conversation, has_cursor)) => {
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
         let mut response = render_conversation(
            &conversation,
            has_cursor,
            &username,
            &id,
            &prefs,
            &state.config,
            sort_key,
            unfurl,
         );
         let edge_ttl = if has_cursor {
            helpers::CURSOR_EDGE_TTL
         } else {
            helpers::post_edge_ttl(&id)
         };
         helpers::set_edge_ttl(&mut response, edge_ttl);
         Ok(response)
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
   Ok(translation_response(&id, result))
}

fn translation_response(id: &str, result: Result<Translation>) -> Response {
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
         Html(markup.into_string()).into_response()
      },
      Ok(_) => StatusCode::NO_CONTENT.into_response(),
      // Already counted upstream. Do not log the post, suggest a retry, or
      // turn a terminal denial into a cacheable success.
      Err(err @ Error::UpstreamForbidden) => {
         let (status, _, message) = err.presentation();
         let markup = html! { div class="translation-error" dir="auto" { (message) } };
         let mut response = (status, Html(markup.into_string())).into_response();
         err.set_response_headers(&mut response);
         response
      },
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
         Html(markup.into_string()).into_response()
      },
   }
}

/// Lookup user by ID and redirect to their profile.
async fn user_by_id(State(state): State<AppState>, Path(id): Path<String>) -> Result<Response> {
   if let Some(username) = crate::cache::ids::username_for(&id) {
      return Ok(Redirect::to(&format!("/{username}")).into_response());
   }

   match helpers::get_cached_user_by_id(&state, &id).await {
      Ok(user) => Ok(Redirect::to(&format!("/{}", user.username)).into_response()),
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

/// Put a post's page that was just served from the page store to X, beside
/// the request: was the post all X had to show as well?
fn audit_post(state: &AppState, audit: Audit, id: &str, sort: &'static str) {
   let state = state.clone();
   let id = id.to_owned();
   tokio::spawn(async move {
      let alone = match Box::pin(state.api.get_conversation(&id, None, sort)).await {
         Ok(live) => {
            Some(
               live.before.content.is_empty()
                  && live.after.content.is_empty()
                  && live.replies.content.is_empty(),
            )
         },
         // X no longer shows the post the store has just served: deleted, or
         // its author gone or protected. That is the store being wrong.
         Err(
            Error::TweetNotFound(_)
            | Error::NotFound(_)
            | Error::UserNotFound(_)
            | Error::UserSuspended(_)
            | Error::ProtectedUser(_),
         ) => Some(false),
         Err(_) => None,
      };
      state.store.audited_post(audit, alone);
   });
}

/// Put an empty list of reposters that was just served from the page store
/// to X, beside the request.
fn audit_reposters(state: &AppState, audit: Audit, id: &str) {
   let state = state.clone();
   let id = id.to_owned();
   tokio::spawn(async move {
      let empty = state
         .api
         .get_retweeters(&id, None)
         .await
         .ok()
         .map(|live| live.content.is_empty());
      state.store.audited_reposters(audit, empty);
   });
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

   // A post stored with no reposts has nobody on this list. The page store
   // says so, and X is not asked.
   let nobody = if query.cursor.is_none() {
      state.store.no_reposters(&username, &id).await
   } else {
      None
   };
   let owner = helpers::known_owner(&username).await;
   let result = if let Some(served) = nobody {
      if let Some(audit) = served.audit {
         audit_reposters(&state, audit, &id);
      }
      PaginatedResult::default()
   } else {
      let key = store_keys::reposters(&id, query.cursor.as_deref());
      let good = if query.cursor.is_some() {
         GoodFor::Seconds(LATER_PAGE_FOR)
      } else {
         helpers::numeric_owner(&id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post)
      };
      state
         .store
         .fetch_answer(&key, owner, good, || {
            state.api.get_retweeters(&id, query.cursor.as_deref())
         })
         .await?
   };
   for user in &result.content {
      helpers::remember_user_id(&state, user);
   }

   let cursor = result.bottom.as_deref();
   let base_url = format!("/{username}/status/{id}/retweets");
   let edge_ttl = if query.cursor.is_some() {
      helpers::CURSOR_EDGE_TTL
   } else {
      helpers::post_edge_ttl(&id)
   };

   // Return only the user list HTML fragment for a scroll request
   if is_scroll {
      let fragment = user_list::render_user_list(
         &result.content,
         &state.config,
         cursor,
         Some(&base_url),
         Some(&prefs),
      );
      let mut response = Html(fragment.into_string()).into_response();
      helpers::set_edge_ttl(&mut response, edge_ttl);
      return Ok(response);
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
   let mut response = Html(markup.into_string()).into_response();
   helpers::set_edge_ttl(&mut response, edge_ttl);
   Ok(response)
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
   let (source, charge) = match super::search_gate::authorize(
      &state,
      &jar,
      &prefs,
      query.turnstile.as_deref(),
      super::search_gate::Prompt {
         endpoint: crate::passes::limits::Endpoint::Quotes,
         resume:   &resume,
         action:   &action,
         fields:   &fields,
      },
   )
   .await
   {
      Ok(authorization) => authorization,
      Err(response) => return Ok(response),
   };

   let lookup = helpers::lookup_post_search(
      &state,
      source,
      &search_query,
      query.cursor.as_deref(),
      "Latest",
   )
   .await;
   let results = match lookup {
      helpers::PostSearch::Cached(page) => Ok(page),
      helpers::PostSearch::Miss(fetch) => {
         match charge() {
            Ok(crate::search_gate::SearchSource::Degraded)
               if source != crate::search_gate::SearchSource::Degraded =>
            {
               helpers::get_cached_search(
                  &state,
                  crate::search_gate::SearchSource::Degraded,
                  &search_query,
                  query.cursor.as_deref(),
                  "Latest",
               )
               .await
            },
            Ok(_) => fetch.await,
            Err(response) => return Ok(response),
         }
      },
   };
   let helpers::SearchPage {
      page: timeline,
      notice,
   } = match results {
      Ok(results) => results,
      Err(err) => {
         return Ok(helpers::api_error_titled(
            &state.config,
            &err,
            "Search Error",
         ));
      },
   };
   let notice = notice.map(|n| n.for_browser(crate::api::budget::has_search_pass()));

   let mut groups = timeline.content;
   let empty = groups.iter().all(Vec::is_empty);
   if notice.is_none() {
      helpers::enrich_tweet_groups(&state, &mut groups).await;
   }
   for group in &groups {
      helpers::remember_tweets(&state, group);
   }
   let cursor = timeline.bottom.as_deref();
   let base_url = format!("/{username}/status/{id}/quotes");

   let feed = render_timeline_with_prefs(
      &groups,
      &state.config,
      cursor,
      Some(&base_url),
      &prefs,
      None,
   );
   let feed = with_notice(feed, notice);
   if is_scroll {
      return Ok(admin_stats::search_result(
         Html(feed.into_string()).into_response(),
         empty,
      ));
   }

   let content = html! {
       div class="timeline-container" {
           (engagement_tabs(&username, &id, "quotes"))
           (feed)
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
   let edit_key = store_keys::edit_history(&id);
   let edit_good =
      helpers::numeric_owner(&id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post);
   let edit_owner = helpers::known_owner(&username).await;

   if let Ok(edits) = state
      .store
      .fetch_answer(&edit_key, edit_owner, edit_good, || {
         state.api.get_edit_history(&id)
      })
      .await
   {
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
   use std::{
      cell::Cell,
      future,
      time::Duration,
   };

   use tokio::{
      task::yield_now,
      time::{
         Instant,
         sleep,
         timeout,
      },
   };

   use super::*;
   use crate::types::{
      Chain,
      Tweet,
      User,
   };

   #[tokio::test]
   async fn a_denied_translation_is_not_a_success_or_a_retry_prompt() {
      let response = translation_response("123456", Err(Error::UpstreamForbidden));
      assert_eq!(response.status(), StatusCode::FORBIDDEN);
      assert_eq!(
         response.headers()[header::CACHE_CONTROL],
         "private, no-store"
      );
      assert!(!response.headers().contains_key(header::RETRY_AFTER));
      let body = axum::body::to_bytes(response.into_body(), 4096)
         .await
         .unwrap();
      let html = std::str::from_utf8(&body).unwrap();
      assert!(html.contains("X denied access"));
      assert!(!html.contains("hx-get") && !html.contains("123456"));
   }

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

   #[tokio::test]
   async fn local_thread_read_overlaps_but_never_beats_a_standalone_post() {
      let read = Cell::new(false);
      let post = async {
         yield_now().await;
         assert!(read.get());
         Some(1)
      };
      let thread = async {
         read.set(true);
         2
      };
      assert_eq!(prefer_post(post, thread).await, ControlFlow::Break(1));
      let stalled = prefer_post(future::ready(Some(1)), future::pending::<i32>());
      assert_eq!(
         timeout(Duration::from_secs(1), stalled).await.unwrap(),
         ControlFlow::Break(1)
      );
      assert_eq!(
         prefer_post(future::ready(None::<i32>), future::ready(2)).await,
         ControlFlow::Continue(2)
      );
   }

   #[test]
   fn cursor_recovery_keeps_only_the_focal_tweet_unless_the_cursor_is_empty() {
      let mut first = sample_conversation();
      first.before.content.push(Tweet::default());
      first.replies.bottom = Some("dead end".to_owned());
      let mut cursor = Conversation::default();
      cursor.replies.content.push(Chain::default());
      cursor.replies.bottom = Some("next".to_owned());
      let (page, paginated) = recover_cursor(cursor, Ok(first.clone())).unwrap();
      assert!(paginated);
      assert_eq!(page.tweet.id, 420);
      assert!(page.before.content.is_empty());
      assert_eq!(page.replies.content.len(), 1);
      assert_eq!(page.replies.bottom.as_deref(), Some("next"));

      let (fallback, has_more) = recover_cursor(Conversation::default(), Ok(first)).unwrap();
      assert!(!has_more);
      assert_eq!(fallback.before.content.len(), 1);
      assert!(fallback.replies.bottom.is_none());
      assert!(matches!(
         recover_cursor(Conversation::default(), Err(Error::RateLimited)),
         Err(Error::RateLimited)
      ));
   }

   #[tokio::test(start_paused = true)]
   async fn a_denied_focal_post_cannot_be_replaced_by_a_partial_reply_page() {
      let mut replies = Conversation::default();
      replies.replies.content.push(Chain::default());
      assert!(matches!(
         cursor_with_first(future::ready(Ok(replies)), future::ready(Err(Error::UpstreamForbidden))).await,
         Err(Error::UpstreamForbidden)
      ));
      assert!(matches!(
         cursor_with_first(future::pending(), future::ready(Err(Error::UpstreamForbidden))).await,
         Err(Error::UpstreamForbidden)
      ));
   }

   #[tokio::test(start_paused = true)]
   async fn cursor_recovery_overlaps_misses_and_does_not_wait_on_a_complete_page() {
      let mut cursor = Conversation::default();
      cursor.replies.content.push(Chain::default());
      let start = Instant::now();
      let (page, _) = cursor_with_first(
         async {
            sleep(Duration::from_millis(120)).await;
            Ok(cursor)
         },
         async {
            sleep(Duration::from_millis(80)).await;
            Ok(sample_conversation())
         },
      )
      .await
      .unwrap();
      assert_eq!(start.elapsed(), Duration::from_millis(120));
      assert_eq!(page.tweet.id, 420);
      let polled = Cell::new(false);
      let (kept, _) = cursor_with_first(future::ready(Ok(page)), async {
         polled.set(true);
         Err(Error::NoSessions)
      })
      .await
      .unwrap();
      assert!(!polled.get());
      assert_eq!(kept.tweet.id, 420);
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

   fn status_response(conv: &Conversation, prefs: &Prefs) -> Response {
      let mut response = render_conversation(
         conv,
         false,
         "author",
         "420",
         prefs,
         &Config::for_tests(),
         "likes",
         embed::Unfurl::default(),
      );
      helpers::set_edge_ttl(&mut response, 300);
      response
   }

   async fn html_body(response: Response) -> String {
      let body = axum::body::to_bytes(response.into_body(), 1 << 20)
         .await
         .unwrap();
      String::from_utf8(body.to_vec()).unwrap()
   }

   #[tokio::test]
   async fn a_preview_explains_missing_replies_and_cannot_be_cached_at_the_edge() {
      let mut page = sample_conversation();
      page.tweet.syndicated = true;
      page.tweet.stats.replies = 344;
      let response = status_response(&page, &Prefs::default());
      assert_eq!(
         response.headers()[header::CACHE_CONTROL],
         "private, no-store"
      );
      assert_eq!(response.headers()["cdn-cache-control"], "no-store");
      assert_eq!(
         response.headers()["cloudflare-cdn-cache-control"],
         "no-store"
      );
      let html = html_body(response).await;
      assert!(html.contains("Replies and some counts are temporarily unavailable"));
      assert!(!html.contains("icon-bookmark"));
      assert!(!html.contains("/420/retweets"));
   }

   #[tokio::test]
   async fn a_full_thread_shows_replies_and_counts_respecting_preferences() {
      let mut page = sample_conversation();
      page.tweet.stats.replies = 360;
      page.tweet.stats.retweets = 740;
      page.tweet.stats.views = 184_854;
      page.tweet.stats.bookmarks = 1_110;
      page.replies.content.push(Chain {
         content: vec![Tweet {
            id: 421,
            text: "A visible reply".into(),
            ..page.tweet.clone()
         }],
         ..Chain::default()
      });
      let mut prefs = Prefs::default();
      let response = status_response(&page, &prefs);
      assert_eq!(
         response.headers()["cloudflare-cdn-cache-control"],
         "max-age=300"
      );
      let html = html_body(response).await;
      assert!(html.contains("A visible reply"));
      assert!(html.contains("/author/status/420/retweets"));
      assert!(html.contains(" 740</div>") && html.contains(" 184,854</div>"));
      assert!(html.contains("icon-bookmark") && html.contains(" 1,110</div>"));
      assert!(!html.contains("temporarily unavailable"));

      prefs.hide_tweet_stats = true;
      let hidden = html_body(status_response(&page, &prefs)).await;
      assert!(hidden.contains("reply-sort"));
      assert!(!hidden.contains("icon-bookmark"));
      prefs.hide_replies = true;
      let hidden = html_body(status_response(&page, &prefs)).await;
      assert!(!hidden.contains("A visible reply"));
   }
}
