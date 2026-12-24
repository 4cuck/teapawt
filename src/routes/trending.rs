//! Trending story page. Same path as X, on this host: `/i/trending/{id}`.

use axum::{
   Router,
   extract::{
      Path,
      Query,
      State,
   },
   response::{
      Html,
      IntoResponse as _,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use maud::html;
use serde::Deserialize;

use super::helpers;
use crate::{
   AppState,
   api,
   error::{
      Error,
      Result,
   },
   store::{
      FIRST_PAGE_FOR,
      GoodFor,
      KeptAnswer,
      LATER_PAGE_FOR,
      keys as store_keys,
   },
   types::{
      Prefs,
      Timeline,
      TrendStory,
      Tweet,
   },
   views::{
      explore as explore_view,
      layout,
   },
};

/// Age-aware freshness for a trending story: minimum `FIRST_PAGE_FOR` (15m)
/// scaling up to 10% of the Snowflake ID's age (capped at `answerHours` = 24h).
fn story_good_for(id: &str) -> GoodFor {
   helpers::numeric_owner(id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post)
}

/// Populate single-post rows only from newly fetched posts. Re-saving a
/// cached post would give it a new timestamp without actually refreshing it.
fn warm_story_tweets(state: &AppState, tweets: &[Tweet]) {
   helpers::remember_tweets(state, tweets);
   for tweet in tweets {
      if tweet.available && tweet.id > 0 {
         let tid = tweet.id.to_string();
         state.store.keep_answer(
            &store_keys::tweet(&tid),
            helpers::numeric_owner(&tweet.user.id),
            tweet,
         );
      }
   }
}

#[derive(Debug, Deserialize)]
struct StoryQuery {
   cursor:   Option<String>,
   timeline: Option<String>,
   scroll:   Option<String>,
}

pub fn router() -> Router<AppState> {
   Router::new().route("/i/trending/{id}", get(story))
}

async fn story(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<StoryQuery>,
) -> Result<Response> {
   if !is_story_id(&id) {
      return Err(Error::InvalidUrl("Invalid story".into()));
   }
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let cursor = query
      .cursor
      .as_deref()
      .filter(|cursor| acceptable_cursor(cursor));
   let timeline = query
      .timeline
      .as_deref()
      .filter(|timeline| acceptable_timeline(timeline));
   if let (Some(timeline), Some(cursor)) = (timeline, cursor) {
      if query.scroll.as_deref() == Some("true") {
         let page = load_timeline(&state, timeline, Some(cursor)).await?;
         let more = page
            .bottom
            .as_deref()
            .map(|next| more_url(&id, timeline, next));
         let search = format!(
            "/search?q={}&f=tweets",
            percent_encoding::utf8_percent_encode(&id, percent_encoding::NON_ALPHANUMERIC)
         );
         let fragment = explore_view::render_story_posts(
            &page.tweets,
            &state.config,
            &prefs,
            more.as_deref(),
            &search,
         );
         let mut response = Html(fragment.into_string()).into_response();
         helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
         return Ok(response);
      }
      let (page, mut story) = tokio::try_join!(
         load_timeline(&state, timeline, Some(cursor)),
         load_story_header(&state, &id),
      )?;
      story.tweets = page.tweets;
      story.timeline_id = timeline.to_owned();
      story.bottom = page.bottom;
      return Ok(story_page(&state, &prefs, &story, true));
   }
   let story = load_story(&state, &id).await?;
   Ok(story_page(&state, &prefs, &story, false))
}

fn story_page(state: &AppState, prefs: &Prefs, story: &TrendStory, has_cursor: bool) -> Response {
   let title = if story.title.is_empty() {
      "Trending story".to_owned()
   } else {
      story.title.clone()
   };
   let description = if story.summary.is_empty() {
      "A trending story, without an account or tracking."
   } else {
      story.summary.as_str()
   };
   let referer = format!("/i/trending/{}", story.id);
   let canonical = format!("https://x.com/i/trending/{}", story.id);
   let more = story
      .bottom
      .as_deref()
      .filter(|_| !story.timeline_id.is_empty())
      .map(|cursor| more_url(&story.id, &story.timeline_id, cursor));
   let content = explore_view::render_trend_story(story, &state.config, prefs, more.as_deref());
   let scroll = html! {
       script src=(layout::INFINITE_SCROLL_JS) defer {}
   };
   let mut markup = layout::PageLayout::new(&state.config, &title, content)
      .description(description)
      .prefs(prefs)
      .referer(&referer)
      .canonical(&canonical);
   if !prefs.infinite_scroll {
      markup = markup.head_extra(&scroll);
   }
   let mut response = Html(markup.render().into_string()).into_response();
   let edge_ttl = if has_cursor {
      helpers::CURSOR_EDGE_TTL
   } else {
      helpers::post_edge_ttl(&story.id)
   };
   helpers::set_edge_ttl(&mut response, edge_ttl);
   response
}

/// Fetch only the story writeup/header (reusing stored story if present),
/// without paying for page 1's timeline when rendering a paginated cursor page.
async fn load_story_header(state: &AppState, id: &str) -> Result<TrendStory> {
   let good = story_good_for(id);
   let story_key = store_keys::trend_story(id);
   if let Some(KeptAnswer::Good(story)) = state
      .store
      .answer::<TrendStory>(&story_key, None, good)
      .await
   {
      return Ok(story);
   }
   let header_key = store_keys::trend_header(id);
   state
      .store
      .fetch_answer(&header_key, None, good, || async {
         let data = state.api.ai_trend(id).await?;
         let mut story = api::parse_trend_story(id, &data);
         if let Some(timeline) = api::story_post_refs(&data).timeline_ids.into_iter().next() {
            story.timeline_id = timeline;
         }
         Ok(story)
      })
      .await
}

/// JSON clients send only the story id and cursor. Resolve the timeline
/// from that story, never from an arbitrary client-supplied timeline id.
pub(super) async fn load_story_page(
   state: &AppState,
   id: &str,
   cursor: Option<&str>,
) -> Result<TrendStory> {
   let Some(cursor) = cursor else {
      return load_story(state, id).await;
   };
   if !acceptable_cursor(cursor) {
      return Err(Error::InvalidUrl("Invalid story cursor".into()));
   }
   let mut story = load_story_header(state, id).await?;
   if !acceptable_timeline(&story.timeline_id) {
      return Err(Error::InvalidUrl("This story has no further pages".into()));
   }
   let page = load_timeline(state, &story.timeline_id, Some(cursor)).await?;
   story.tweets = page.tweets;
   story.bottom = page.bottom;
   Ok(story)
}

async fn load_story(state: &AppState, id: &str) -> Result<TrendStory> {
   let key = store_keys::trend_story(id);
   let good = story_good_for(id);
   state
      .store
      .fetch_answer(&key, None, good, || {
         async {
            let data = state.api.ai_trend(id).await?;
            let mut story = api::parse_trend_story(id, &data);
            let refs = api::story_post_refs(&data);
            if let Some(timeline_id) = refs.timeline_ids.first() {
               match load_timeline(state, timeline_id, None).await {
                  Ok(page) if !page.tweets.is_empty() => {
                     story.tweets = page.tweets;
                     story.timeline_id.clone_from(timeline_id);
                     story.bottom = page.bottom;
                     // load_timeline already stores the posts on a fresh read.
                     return Ok(story);
                  },
                  Ok(_) => {},
                  Err(err) => tracing::debug!(story = %id, "trend timeline failed: {err}"),
               }
            }
            if !story.tweets.is_empty() {
               warm_story_tweets(state, &story.tweets);
               return Ok(story);
            }
            if !refs.tweet_ids.is_empty() {
               // The batch helper writes only newly fetched posts, not hits.
               let ids: Vec<String> = refs.tweet_ids.iter().take(20).cloned().collect();
               match helpers::get_cached_tweets_batch(state, &ids).await {
                  Ok(hydrated) => story.tweets = hydrated,
                  Err(err) => tracing::debug!(story = %id, "trend posts failed: {err}"),
               }
            }
            if story.tweets.is_empty() {
               tracing::warn!(
                  story = %id,
                  timelines = refs.timeline_ids.len(),
                  tweet_ids = refs.tweet_ids.len(),
                  shape = %api::json_skeleton(&data),
                  clues = %api::story_clues(&data),
                  "trending story had no posts"
               );
            }
            Ok(story)
         }
      })
      .await
}

pub(super) fn is_story_id(id: &str) -> bool {
   (15..=22).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit())
}

#[derive(Clone)]
struct Page {
   tweets: Vec<Tweet>,
   bottom: Option<String>,
}

async fn load_timeline(state: &AppState, timeline_id: &str, cursor: Option<&str>) -> Result<Page> {
   let key = store_keys::trend_timeline(timeline_id, cursor);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let timeline = state
      .store
      .fetch_answer(&key, None, good, || async {
         let data = state.api.timeline_by_id_at(timeline_id, cursor).await?;
         let mut parsed = api::timeline_posts(&data);
         if parsed.bottom.as_deref() == cursor {
            parsed.bottom = None;
         }
         warm_story_tweets(state, &parsed.tweets);
         Ok(Timeline {
            content: parsed.tweets.into_iter().map(|tweet| vec![tweet]).collect(),
            bottom: parsed.bottom,
            ..Timeline::default()
         })
      })
      .await?;
   Ok(Page {
      tweets: timeline.content.into_iter().flatten().collect(),
      bottom: timeline.bottom,
   })
}

fn more_url(story: &str, timeline: &str, cursor: &str) -> String {
   format!(
      "/i/trending/{story}?timeline={}&cursor={}",
      percent_encoding::utf8_percent_encode(timeline, percent_encoding::NON_ALPHANUMERIC),
      percent_encoding::utf8_percent_encode(cursor, percent_encoding::NON_ALPHANUMERIC),
   )
}

fn acceptable_timeline(timeline: &str) -> bool {
   (16..=512).contains(&timeline.len())
      && timeline
         .chars()
         .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '=' | '+' | '/'))
      && timeline.chars().any(|ch| ch.is_ascii_alphabetic())
}

pub(super) fn acceptable_cursor(cursor: &str) -> bool {
   (1..=4096).contains(&cursor.len())
      && cursor
         .chars()
         .all(|ch| ch.is_ascii() && !ch.is_ascii_control() && ch != ' ')
}
