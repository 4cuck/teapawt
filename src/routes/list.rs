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
   error::Result,
   store::{
      FIRST_PAGE_FOR,
      GoodFor,
      LATER_PAGE_FOR,
      keys as store_keys,
   },
   types::{
      Prefs,
      Tweet,
   },
   views::{
      layout,
      timeline as timeline_view,
      user_list,
   },
};

#[derive(Debug, Deserialize)]
pub struct ListQuery {
   pub cursor:      Option<String>,
   /// Exclude retweets from list timeline (`?no_retweets=true`).
   pub no_retweets: Option<String>,
   pub scroll:      Option<String>,
}

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/{username}/lists", get(user_lists_unsupported))
      .route("/{username}/lists/", get(user_lists_unsupported))
      .route("/{username}/lists/{slug}", get(list_by_slug))
      .route("/i/lists/{id}", get(list_by_id))
      .route("/i/lists/{id}/members", get(list_members))
}

/// User lists browsing is not supported.
async fn user_lists_unsupported(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
) -> Response {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let content = html! {
       div class="overlay-panel" {
           h1 { "User Lists" }
           p {
               "Browsing user lists is not currently supported. "
               "You can access a specific list directly if you have its URL or slug."
           }
           p {
               a href=(format!("/{username}")) { "Go to @" (username) "'s profile" }
           }
       }
   };

   let title = format!("@{username}'s Lists");
   let markup = layout::PageLayout::new(&state.config, &title, content)
      .prefs(&prefs)
      .render();
   Html(markup.into_string()).into_response()
}

/// Filter retweets from timeline groups if requested.
fn maybe_filter_retweets(content: Vec<Vec<Tweet>>, exclude: bool) -> Vec<Vec<Tweet>> {
   if exclude {
      content
         .into_iter()
         .filter(|group| group.first().is_none_or(|tweet| tweet.retweet.is_none()))
         .collect()
   } else {
      content
   }
}

async fn list_by_slug(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((username, slug)): Path<(String, String)>,
   Query(query): Query<ListQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let cursor = query.cursor.as_deref();

   // Look up list by owner username and slug
   let slug_key = format!("list_slug|{}|{slug}", username.to_lowercase());
   let list_ttl = i64::try_from(state.config.cache.list_minutes * 60).unwrap_or(LATER_PAGE_FOR);
   let list = state
      .store
      .fetch_answer(&slug_key, None, GoodFor::Seconds(list_ttl), || {
         state.api.get_list_by_slug(&username, &slug)
      })
      .await?;

   // Fetch list tweets with cursor support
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
   let exclude_rts = query.no_retweets.as_deref() == Some("true");
   let groups = maybe_filter_retweets(timeline.content, exclude_rts);
   for group in &groups {
      helpers::remember_tweets(&state, group);
   }
   let next_cursor = timeline.bottom.as_deref();
   let base_url = format!("/{username}/lists/{slug}");
   if query.scroll.as_deref() == Some("true") {
      let fragment =
         timeline_view::render_timeline(&groups, &state.config, next_cursor, Some(&base_url));
      let mut response = Html(fragment.into_string()).into_response();
      if cursor.is_some() {
         helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
      }
      return Ok(response);
   }

   let content = html! {
       div class="timeline-container" {
           (timeline_view::render_list_header(&list, "tweets", &state.config, prefs.proxy_media))
           (timeline_view::render_timeline(&groups, &state.config, next_cursor, Some(&base_url)))
       }
   };

   let title = format!("{} - List by @{}", list.name, username);
   let markup = layout::PageLayout::new(&state.config, &title, content)
      .description(&list.description)
      .prefs(&prefs)
      .render();
   let mut response = Html(markup.into_string()).into_response();
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}

async fn list_by_id(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<ListQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let exclude_rts = query.no_retweets.as_deref() == Some("true");
   let base_url = format!("/i/lists/{id}");
   let cursor = query.cursor.as_deref();
   let tweets_key = store_keys::list_tweets(&id, cursor);
   let tweets_good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });

   if query.scroll.as_deref() == Some("true") {
      let timeline = state
         .store
         .fetch_answer(&tweets_key, None, tweets_good, || {
            state.api.get_list_tweets(&id, cursor)
         })
         .await?;
      let groups = maybe_filter_retweets(timeline.content, exclude_rts);
      for group in &groups {
         helpers::remember_tweets(&state, group);
      }
      let next_cursor = timeline.bottom.as_deref();
      let fragment =
         timeline_view::render_timeline(&groups, &state.config, next_cursor, Some(&base_url));
      let mut response = Html(fragment.into_string()).into_response();
      if cursor.is_some() {
         helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
      }
      return Ok(response);
   }

   let list_key = store_keys::list_meta(&id);
   let list_ttl = i64::try_from(state.config.cache.list_minutes * 60).unwrap_or(LATER_PAGE_FOR);
   let (list, timeline) = tokio::join!(
      state
         .store
         .fetch_answer(&list_key, None, GoodFor::Seconds(list_ttl), || {
            state.api.get_list(&id)
         }),
      state
         .store
         .fetch_answer(&tweets_key, None, tweets_good, || {
            state.api.get_list_tweets(&id, cursor)
         }),
   );
   let list = list?;
   let timeline = timeline?;
   let groups = maybe_filter_retweets(timeline.content, exclude_rts);
   for group in &groups {
      helpers::remember_tweets(&state, group);
   }
   let next_cursor = timeline.bottom.as_deref();

   let content = html! {
       div class="timeline-container" {
           (timeline_view::render_list_header(&list, "tweets", &state.config, prefs.proxy_media))
           (timeline_view::render_timeline(&groups, &state.config, next_cursor, Some(&base_url)))
       }
   };

   let title = format!("{} - List", list.name);
   let markup = layout::PageLayout::new(&state.config, &title, content)
      .description(&list.description)
      .prefs(&prefs)
      .render();
   let mut response = Html(markup.into_string()).into_response();
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}

async fn list_members(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<ListQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let cursor = query.cursor.as_deref();
   let list_key = store_keys::list_meta(&id);
   let list_ttl = i64::try_from(state.config.cache.list_minutes * 60).unwrap_or(LATER_PAGE_FOR);
   let members_key = store_keys::list_members(&id, cursor);
   let members_good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      list_ttl
   });

   let (list, members_result) = tokio::join!(
      state
         .store
         .fetch_answer(&list_key, None, GoodFor::Seconds(list_ttl), || {
            state.api.get_list(&id)
         }),
      state
         .store
         .fetch_answer(&members_key, None, members_good, || {
            state.api.get_list_members(&id, cursor)
         }),
   );
   let list = list?;

   match members_result {
      Ok(members) => {
         for user in &members.content {
            helpers::remember_user_id(&state, user);
         }
         let next_cursor = members.bottom.as_deref();
         let base_url = format!("/i/lists/{id}/members");
         if query.scroll.as_deref() == Some("true") {
            let fragment = user_list::render_user_list(
               &members.content,
               &state.config,
               next_cursor,
               Some(&base_url),
               Some(&prefs),
            );
            let mut response = Html(fragment.into_string()).into_response();
            if cursor.is_some() {
               helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
            }
            return Ok(response);
         }

         let content = html! {
             div class="timeline-container" {
                 (timeline_view::render_list_header(&list, "members", &state.config, prefs.proxy_media))
                 (user_list::render_user_list(&members.content, &state.config, next_cursor, Some(&base_url), Some(&prefs)))
             }
         };

         let title = format!("{} - Members", list.name);
         let markup = layout::PageLayout::new(&state.config, &title, content)
            .prefs(&prefs)
            .render();
         let mut response = Html(markup.into_string()).into_response();
         if cursor.is_some() {
            helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
         }
         Ok(response)
      },
      Err(err) => {
         Ok(helpers::api_error_titled(
            &state.config,
            &err,
            "Error loading members",
         ))
      },
   }
}

// List header rendering lives in views::timeline::render_list_header
