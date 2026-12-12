use std::{
   cmp,
   time::Duration,
};

use axum::{
   Extension,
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
use maud::{
   Markup,
   PreEscaped,
   html,
};
use serde::Deserialize;
use tokio::time::{
   Instant,
   timeout_at,
};

use super::{
   admin_stats,
   agents::WantsMarkdown,
   helpers,
   helpers::extract_timeline,
   search::{
      self,
      SearchQuery,
   },
};
use crate::{
   AppState,
   api::{
      budget,
      recheck_empty,
   },
   error::{
      Error,
      Result,
   },
   store::{
      FIRST_PAGE_FOR,
      FirstPage,
      GoodFor,
      KeptAnswer,
      LATER_PAGE_FOR,
      LIVE_EVENT_FOR,
      Page,
      StoredPage,
      keys as store_keys,
   },
   types::{
      PaginatedResult,
      PhotoRail,
      Prefs,
      Profile,
      Timeline,
      TimelineKind,
      User,
   },
   utils::formatters,
   views::{
      layout,
      profile::{
         self,
         FollowList,
      },
      search::render_search_panel_with_action,
      timeline,
      user_list,
   },
};

fn profile_description(user: &crate::types::User, host: &str) -> String {
   let who = if user.fullname.trim().is_empty() {
      format!("@{}", user.username)
   } else {
      format!("{} (@{})", user.fullname.trim(), user.username)
   };
   let bio = layout::strip_html(&user.bio);
   let bio = bio.split_whitespace().collect::<Vec<_>>().join(" ");
   let lead = format!("{who} on {host}.");
   if bio.is_empty() {
      return format!("{lead} Read their latest posts without an X account.");
   }
   let desc = format!("{lead} {bio}");
   if desc.chars().count() > 160 {
      format!("{}…", desc.chars().take(159).collect::<String>())
   } else {
      desc
   }
}

fn profile_json_ld(user: &crate::types::User, page_url: &str, image: &str) -> maud::Markup {
   let name = if user.fullname.trim().is_empty() {
      format!("@{}", user.username)
   } else {
      user.fullname.trim().to_owned()
   };
   let bio = layout::strip_html(&user.bio);
   let mut entity = serde_json::json!({
      "@type": "Person",
      "name": name,
      "alternateName": format!("@{}", user.username),
      "identifier": user.username,
      "url": page_url,
      "description": bio,
      "sameAs": format!("https://x.com/{}", user.username),
      "interactionStatistic": [
         {
            "@type": "InteractionCounter",
            "interactionType": "https://schema.org/FollowAction",
            "userInteractionCount": user.followers.max(0)
         },
         {
            "@type": "InteractionCounter",
            "interactionType": "https://schema.org/WriteAction",
            "userInteractionCount": user.tweets.max(0)
         }
      ]
   });
   if !image.is_empty() {
      entity["image"] = serde_json::Value::String(image.to_owned());
   }
   let value = serde_json::json!({
      "@context": "https://schema.org",
      "@type": "ProfilePage",
      "url": page_url,
      "mainEntity": entity
   });
   let json = value.to_string().replace('<', "\\u003c");
   html! {
       script type="application/ld+json" { (PreEscaped(json)) }
   }
}

/// An already usable profile only waits briefly for optional local metadata.
/// Both lookups share the same window; a slow one does not discard a fast one.
const PROFILE_EXTRAS_WAIT: Duration = Duration::from_millis(20);

async fn profile_extras(
   context: impl Future<Output = ()>,
   rail: impl Future<Output = Option<PhotoRail>>,
) -> Option<PhotoRail> {
   let until = Instant::now() + PROFILE_EXTRAS_WAIT;
   let (_, ready) = tokio::join!(timeout_at(until, context), timeout_at(until, rail),);
   ready.ok().flatten()
}

/// First page of a profile, returning `(profile, quiet)` where `quiet` is true
/// when served unasked from the page store for an account silent for a week or
/// more.
async fn fetch_profile(
   state: &AppState,
   username: &str,
   skip_rail: bool,
) -> Result<(Profile, bool)> {
   match helpers::first_page_from_store(state, username).await? {
      FirstPage::Stored(stored) => {
         let StoredPage {
            mut user,
            mut page,
            read,
            quiet,
            audit,
         } = *stored;
         if let Some(chosen) = audit {
            helpers::audit_first_page(state, chosen, &user, &page);
         }
         // We already have first_pages. Never read it again or wait on an
         // upstream media request just to fill a missing strip of thumbnails.
         let missing = !skip_rail && page.rail.is_none() && user.media > 0;
         let media_id = missing.then(|| user.id.clone());
         let cached_rail = async {
            let id = media_id.as_deref()?;
            let key = store_keys::tab(id, "media", None);
            let cached = state
               .store
               .answer::<Timeline>(
                  &key,
                  helpers::numeric_owner(id),
                  GoodFor::Seconds(FIRST_PAGE_FOR),
               )
               .await?;
            let KeptAnswer::Good(media) = cached else {
               return None;
            };
            let rail = media.photo_rail();
            (!rail.is_empty()).then_some(rail)
         };
         if let Some(rail) = profile_extras(
            helpers::apply_cached_account_context(state, &mut user),
            cached_rail,
         )
         .await
         {
            page.rail = Some(rail);
            state.store.keep_with_rail(read, &page);
         }
         let mut profile = page.into_profile(user, !skip_rail);
         if missing && profile.photo_rail.is_empty() {
            // Never persist a partial rail in place of the actual media tab.
            profile.photo_rail = profile.tweets.profile_rail(&profile.user.id);
         }
         return Ok((profile, quiet));
      },
      FirstPage::Stale { user, rail, last } => {
         let known_rail = if skip_rail { Some(Vec::new()) } else { rail };
         let read = Box::pin(state.api.get_first_page((*user).clone(), known_rail)).await;
         return match read {
            Ok(mut open) => {
               helpers::apply_cached_account_context(state, &mut open.profile.user).await;
               Ok((helpers::publish_profile(state, open), false))
            },
            // X has a newer page and did not send it. The stored one is a
            // post or two behind, and is a page.
            Err(err) => {
               let Some(page) = state.store.instead(last, &err) else {
                  return Err(err);
               };
               let mut header = *user;
               helpers::apply_cached_account_context(state, &mut header).await;
               Ok((page.into_profile(header, !skip_rail), false))
            },
         };
      },
      FirstPage::Unknown => {},
   }

   let neg_key = store_keys::neg_user(username);
   if let Some(err) = state.store.negative_get(&neg_key) {
      return Err(err);
   }
   let flight_key = store_keys::flight_profile(username, skip_rail);
   let page = match state
      .store
      .coalesce(&flight_key, || {
         async {
            let hint = helpers::user_hint_resolved(username).await;
            let rail = skip_rail.then(Vec::new);
            let open = Box::pin(
               state
                  .api
                  .get_profile_hinted(username, None, hint.as_ref(), rail),
            )
            .await?;
            let profile = helpers::publish_profile(state, open);
            Ok(Page {
               user:   profile.user,
               groups: profile.tweets.content,
               bottom: profile.tweets.bottom,
               rail:   (!profile.photo_rail.is_empty()).then_some(profile.photo_rail),
            })
         }
      })
      .await
   {
      Ok(page) => {
         state.store.negative_clear(&neg_key);
         page
      },
      Err(err) => {
         state.store.negative_put(&neg_key, &err);
         return Err(err);
      },
   };
   let mut user = page.user.clone();
   helpers::apply_cached_account_context(state, &mut user).await;
   Ok((page.into_profile(user, !skip_rail), false))
}

/// Fetch a paginated cursor page of a profile timeline through Postgres
/// `answers` (good for up to `answerHours`, since cursor positions do not
/// move).
async fn fetch_profile_cursor_timeline(
   state: &AppState,
   user_id: &str,
   cursor: &str,
) -> Result<Timeline> {
   let key = store_keys::profile_cursor(user_id, cursor);
   let owner = helpers::numeric_owner(user_id);
   state
      .store
      .fetch_answer(&key, owner, GoodFor::Seconds(LATER_PAGE_FOR), || {
         state.api.get_user_tweets(user_id, Some(cursor))
      })
      .await
}

/// A cursor page of a profile: header from `first_pages` when fresh/quiet or X,
/// and posts from Postgres `answers` (good for up to a day).
async fn load_profile_cursor(state: &AppState, username: &str, cursor: &str) -> Result<Profile> {
   let (mut user, tweets_res) = helpers::with_user(state, username, |user_id| {
      async move { fetch_profile_cursor_timeline(state, &user_id, cursor).await }
   })
   .await?;
   if user.protected || user.suspended {
      return Ok(Profile {
         user,
         ..Profile::default()
      });
   }
   let tweets = tweets_res?;
   helpers::apply_cached_account_context(state, &mut user).await;
   Ok(Profile {
      user,
      photo_rail: Vec::new(),
      pinned: None,
      tweets,
      media: None,
   })
}

/// Reserved path names that cannot be usernames.
const RESERVED_PATHS: &[&str] = &[
   "pic",
   "gif",
   "video",
   "search",
   "settings",
   "login",
   "intent",
   "i",
   "about",
   "api",
   "explore",
   "help",
   "oauth",
   "oauth2",
   "saveprefs",
   "resetprefs",
   "enablemp4",
   "enablehls",
   "public",
   "css",
   "js",
   "fonts",
   "embed",
];

/// Validate username contains only valid characters.
fn is_valid_username(name: &str) -> bool {
   !name.is_empty()
      && name
         .chars()
         .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == ',')
      && !name.contains('.')
}

/// Check if a username is actually a reserved path.
fn is_reserved_path(name: &str) -> bool {
   let lower = name.to_lowercase();
   RESERVED_PATHS.iter().any(|&reserved| reserved == lower)
}

/// Split comma-separated usernames and validate each.
fn parse_usernames(name: &str) -> Option<Vec<String>> {
   let names = name
      .split(',')
      .map(|part| part.trim().to_owned())
      .filter(|part| !part.is_empty())
      .collect::<Vec<_>>();

   if names.is_empty()
      || names
         .iter()
         .any(|n| !is_valid_username(n) || is_reserved_path(n))
   {
      return None;
   }

   Some(names)
}

#[derive(Debug, Deserialize)]
pub struct TimelineQuery {
   pub tab:    Option<String>,
   pub cursor: Option<String>,
   pub view:   Option<String>,
   /// For AJAX infinite scroll requests - returns only tweet HTML.
   pub scroll: Option<String>,
   /// Posts menu: `all`, `posts`, or `highlights`. On Media: `live`.
   pub filter: Option<String>,
   /// Posts menu sort: `recent` or `popular`.
   pub sort:   Option<String>,
}

fn posts_filter(raw: Option<&str>) -> &'static str {
   match raw.unwrap_or("").trim() {
      "posts" | "originals" => "posts",
      "highlights" | "highlight" => "highlights",
      _ => "all",
   }
}

fn posts_sort(raw: Option<&str>) -> &'static str {
   match raw.unwrap_or("").trim() {
      "popular" | "likes" => "popular",
      _ => "recent",
   }
}

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/{username}", get(user_timeline))
      .route("/{username}/", get(user_timeline))
      .route("/{username}/highlights", get(user_highlights))
      .route("/{username}/with_replies", get(user_replies))
      .route("/{username}/reposts", get(user_reposts))
      .route("/{username}/articles", get(user_articles))
      .route("/{username}/media", get(user_media))
      .route("/{username}/followers", get(user_followers))
      .route("/{username}/following", get(user_following))
      .route(
         "/{username}/search",
         get(user_search).post(user_search_submit),
      )
}

/// X links to this path. Older `?filter=highlights` links use the same feed,
/// including its sort, cursors and cache entries.
async fn user_highlights(
   State(state): State<AppState>,
   jar: CookieJar,
   wants_markdown: Option<Extension<WantsMarkdown>>,
   Path(username): Path<String>,
   Query(query): Query<TimelineQuery>,
) -> Result<Response> {
   if username.contains(',') || !is_valid_username(&username) || is_reserved_path(&username) {
      return Err(Error::InvalidUrl("Invalid username format".into()));
   }
   let prefs = Prefs::from_cookies(&jar, &state.config);
   filtered_posts(
      &state,
      &prefs,
      &username,
      &query,
      "highlights",
      posts_sort(query.sort.as_deref()),
      wants_markdown.is_none(),
   )
   .await
}

async fn filtered_posts(
   state: &AppState,
   prefs: &Prefs,
   username: &str,
   query: &TimelineQuery,
   filter: &'static str,
   sort: &'static str,
   include_photo_rail: bool,
) -> Result<Response> {
   let cursor = query.cursor.as_deref().filter(|value| !value.is_empty());
   if query.scroll.as_deref() == Some("true") {
      let user_id = helpers::user_id(state, username).await?;
      return match filtered_timeline(state, username, &user_id, cursor, filter, sort).await {
         Ok(data) => {
            let (mut tweets, next_cursor) = extract_timeline(data);
            if cursor.is_some() && tweets.is_empty() && next_cursor.is_none() {
               return Ok(axum::http::StatusCode::NO_CONTENT.into_response());
            }
            helpers::enrich_tweet_groups(state, &mut tweets).await;
            for group in &tweets {
               helpers::remember_tweets(state, group);
            }
            let base_url = timeline::posts_href(username, filter, sort);
            let content = timeline::render_timeline_with_prefs(
               &tweets,
               &state.config,
               next_cursor.as_deref(),
               Some(&base_url),
               prefs,
               None,
            );
            Ok(Html(content.into_string()).into_response())
         },
         Err(err) => Ok(helpers::api_error(&state.config, &err)),
      };
   }

   let (user, (timeline_result, photo_rail)) = helpers::with_user(state, username, |user_id| {
      async move {
         let posts = filtered_timeline(state, username, &user_id, cursor, filter, sort);
         if include_photo_rail && cursor.is_none() {
            helpers::beside_rail(posts, helpers::photo_rail(state, username, &user_id)).await
         } else {
            (posts.await, Vec::new())
         }
      }
   })
   .await?;
   let promised = counts_promise_posts(&user, TimelineKind::Tweets, filter);
   let timeline_result = if cursor.is_none() && promised {
      recheck_empty(timeline_result, || {
         fetch_filtered(state, username, &user.id, None, filter, sort)
      })
      .await
   } else {
      timeline_result
   };

   match timeline_result {
      Ok(data) => {
         let (mut tweets, next_cursor) = extract_timeline(data);
         helpers::enrich_tweet_groups(state, &mut tweets).await;
         for group in &tweets {
            helpers::remember_tweets(state, group);
         }
         let base_url = timeline::posts_href(&user.username, filter, sort);
         let show_articles = helpers::user_has_articles(&user.id);
         let newer = cursor.is_some().then_some(base_url.as_str());
         let empty = match (cursor, filter) {
            (Some(_), _) => "No more items",
            (_, "highlights") => "No highlights found",
            _ => "No items found",
         };
         let timeline_content = timeline::render_timeline_with_view(
            &tweets,
            &state.config,
            next_cursor.as_deref(),
            Some(&base_url),
            prefs,
            newer,
            "",
            empty,
         );
         let menu = timeline::PostsMenu {
            filter,
            sort,
            show_articles,
         };
         let content = profile::render_profile_page(
            &user,
            &photo_rail,
            &state.config,
            prefs,
            TimelineKind::Tweets,
            &timeline_content,
            "",
            &menu,
         );
         let title = match filter {
            "highlights" => format!("Highlights from @{}", user.username),
            "posts" => format!("Posts from @{}", user.username),
            _ => format!("{} (@{})", user.fullname, user.username),
         };
         let markup = layout::PageLayout::new(&state.config, &title, content)
            .prefs(prefs)
            .canonical(&format!("https://x.com{base_url}"))
            .referer(&base_url)
            .render();
         let mut response = Html(markup.into_string()).into_response();
         if cursor.is_some() {
            helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
         }
         Ok(response)
      },
      Err(err) => Ok(helpers::api_error(&state.config, &err)),
   }
}

/// One page of the posts menu, from Postgres `answers` when available.
async fn filtered_timeline(
   state: &AppState,
   _username: &str,
   user_id: &str,
   cursor: Option<&str>,
   filter: &'static str,
   sort: &'static str,
) -> Result<Timeline> {
   let key = store_keys::filtered(user_id, filter, sort, cursor);
   let owner = helpers::numeric_owner(user_id);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   state
      .store
      .fetch_answer(&key, owner, good, || {
         state
            .api
            .get_filtered_posts(user_id, cursor, filter, sort == "popular")
      })
      .await
}

/// One page of the posts menu from X, stored for the next view.
async fn fetch_filtered(
   state: &AppState,
   _username: &str,
   user_id: &str,
   cursor: Option<&str>,
   filter: &'static str,
   sort: &'static str,
) -> Result<Timeline> {
   let result = state
      .api
      .get_filtered_posts(user_id, cursor, filter, sort == "popular")
      .await;
   if let Ok(ref data) = result {
      let key = store_keys::filtered(user_id, filter, sort, cursor);
      state
         .store
         .keep_answer(&key, helpers::numeric_owner(user_id), data);
   }
   result
}

/// Whether the profile's counts say this first page holds posts, so an
/// empty one is X's miss rather than the answer. The ordinary post count
/// says nothing about Highlights, nor the media count about Livestreams.
fn counts_promise_posts(user: &User, tab: TimelineKind, filter: &str) -> bool {
   if user.protected || user.suspended {
      return false;
   }
   match tab {
      TimelineKind::Tweets if filter == "highlights" => user.has_highlights,
      TimelineKind::Tweets | TimelineKind::Replies => user.tweets > 0,
      TimelineKind::Media => user.media > 0,
      TimelineKind::Reposts
      | TimelineKind::Articles
      | TimelineKind::Livestreams
      | TimelineKind::Search => false,
   }
}

async fn user_timeline(
   State(state): State<AppState>,
   jar: CookieJar,
   wants_markdown: Option<Extension<WantsMarkdown>>,
   Path(username): Path<String>,
   Query(query): Query<TimelineQuery>,
) -> Result<Response> {
   // Validate username
   if is_reserved_path(&username) {
      return Err(Error::InvalidUrl(format!(
         "'{username}' is a reserved path",
      )));
   }

   // Check for multi-user search (comma-separated)
   if username.contains(',') {
      return multi_user_timeline(state, jar, username, query).await;
   }

   if !is_valid_username(&username) {
      return Err(Error::InvalidUrl("Invalid username format".into()));
   }

   // Get the tab type and validate
   let tab = query.tab.as_deref().unwrap_or("tweets");
   if !["tweets", "with_replies", "media", "search", ""].contains(&tab) {
      return Err(Error::InvalidUrl("Invalid tab parameter".into()));
   }

   // Check if this is an AJAX scroll request
   let is_scroll = query.scroll.as_ref().is_some_and(|val| val == "true");
   let filter = posts_filter(query.filter.as_deref());
   let sort = posts_sort(query.sort.as_deref());

   // Extract prefs from cookies
   let prefs = Prefs::from_cookies(&jar, &state.config);
   if filter != "all" || sort != "recent" {
      return filtered_posts(
         &state,
         &prefs,
         &username,
         &query,
         filter,
         sort,
         wants_markdown.is_none(),
      )
      .await;
   }

   if is_scroll && let Some(cursor) = query.cursor.as_deref() {
      let user_id = helpers::user_id(&state, &username).await?;
      return match fetch_profile_cursor_timeline(&state, &user_id, cursor).await {
         Ok(data) => {
            let (mut tweets, next_cursor) = extract_timeline(data);
            helpers::enrich_tweet_groups(&state, &mut tweets).await;
            for group in &tweets {
               helpers::remember_tweets(&state, group);
            }
            let base_url = format!("/{username}");
            let content = timeline::render_timeline_with_prefs(
               &tweets,
               &state.config,
               next_cursor.as_deref(),
               Some(&base_url),
               &prefs,
               None,
            );
            let mut response = Html(content.into_string()).into_response();
            helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
            Ok(response)
         },
         Err(err) => Ok(helpers::api_error_titled(&state.config, &err, "Error")),
      };
   }

   let skip_rail = is_scroll || wants_markdown.is_some();
   let profile_result = if let Some(cursor) = query.cursor.as_deref() {
      load_profile_cursor(&state, &username, cursor)
         .await
         .map(|profile| (profile, false))
   } else {
      fetch_profile(&state, &username, skip_rail).await
   };

   match profile_result {
      Ok((profile_data, quiet)) => {
         // For AJAX scroll requests, return only the tweets HTML
         if is_scroll {
            let (mut tweets, cursor) = extract_timeline(profile_data.tweets);
            helpers::enrich_tweet_groups(&state, &mut tweets).await;
            for group in &tweets {
               helpers::remember_tweets(&state, group);
            }
            let base_url = format!("/{}", profile_data.user.username);
            let content = timeline::render_timeline_with_prefs(
               &tweets,
               &state.config,
               cursor.as_deref(),
               Some(&base_url),
               &prefs,
               None,
            );
            return Ok(Html(content.into_string()).into_response());
         }

         let origin = crate::utils::host::current_origin(state.config.url_prefix());
         let host = crate::utils::host::request_origin().map_or_else(
            || crate::utils::host::host_label(state.config.url_prefix()).to_owned(),
            |value| crate::utils::host::host_label(&value).to_owned(),
         );
         let title = if profile_data.user.fullname.trim().is_empty() {
            format!("@{}", profile_data.user.username)
         } else {
            format!(
               "{} (@{})",
               profile_data.user.fullname.trim(),
               profile_data.user.username
            )
         };
         let desc = profile_description(&profile_data.user, &host);
         let canonical = format!("https://x.com/{}", profile_data.user.username);
         let rss_url = format!("/{}/rss", profile_data.user.username);
         let referer = format!("/{}", profile_data.user.username);
         let page_url = format!("{origin}/{}", profile_data.user.username);
         let og_image = formatters::join_base(
            &origin,
            &formatters::get_pic_url(
               &profile_data.user.user_pic.replace("_normal", "_400x400"),
               state.config.config.base64_media,
               prefs.proxy_media,
            ),
         );
         let head = profile_json_ld(&profile_data.user, &page_url, &og_image);
         let newer = query
            .cursor
            .is_some()
            .then(|| format!("/{}", profile_data.user.username));
         for group in &profile_data.tweets.content {
            helpers::remember_tweets(&state, group);
         }

         let show_articles = helpers::user_has_articles(&profile_data.user.id);
         let menu = timeline::PostsMenu {
            filter: "all",
            sort: "recent",
            show_articles,
         };
         let content = profile::render_profile_with_prefs(
            &profile_data,
            &state.config,
            tab,
            Some(&prefs),
            newer.as_deref(),
            &menu,
         );
         let markup = layout::PageLayout::new(&state.config, &title, content)
            .description(&desc)
            .prefs(&prefs)
            .rss(&rss_url)
            .canonical(&canonical)
            .referer(&referer)
            .og_image(&og_image)
            .og_type("object")
            .head_extra(&head)
            .render();

         let mut response = Html(markup.into_string()).into_response();
         if query.cursor.is_some() {
            helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
         } else if quiet {
            helpers::set_edge_ttl(&mut response, helpers::QUIET_PROFILE_EDGE_TTL);
         }
         Ok(response)
      },
      Err(err) => Ok(helpers::api_error_titled(&state.config, &err, "Error")),
   }
}

/// Shared handler for user sub-tab timelines (replies, media).
#[expect(
   clippy::too_many_arguments,
   reason = "tab handler coordinates route identity, cursor, scroll mode, and media view"
)]
async fn user_tab_handler(
   state: &AppState,
   prefs: &Prefs,
   username: &str,
   cursor: Option<&str>,
   tab: TimelineKind,
   include_photo_rail: bool,
   view: &str,
   is_scroll: bool,
) -> Result<Response> {
   let (cache_kind, tab_url, title_prefix) = match tab {
      TimelineKind::Replies => {
         (
            "replies",
            format!("/{username}/with_replies"),
            "Tweets & replies from",
         )
      },
      TimelineKind::Reposts => ("reposts", format!("/{username}/reposts"), "Reposts from"),
      TimelineKind::Articles => ("articles", format!("/{username}/articles"), "Articles from"),
      TimelineKind::Media => ("media", format!("/{username}/media"), "Media from"),
      TimelineKind::Livestreams => {
         (
            "live",
            timeline::livestreams_href(username),
            "Livestreams from",
         )
      },
      _ => unreachable!(),
   };
   let base_url = if tab.is_media() {
      timeline::media_view_href(&tab_url, view)
   } else {
      tab_url.clone()
   };
   let empty = match (tab, cursor) {
      (TimelineKind::Livestreams, None) => "No livestreams found",
      (TimelineKind::Livestreams, Some(_)) => "No more livestreams",
      _ => "No items found",
   };

   if is_scroll {
      let user_id = helpers::user_id(state, username).await?;
      return match tab_timeline(state, username, &user_id, cursor, tab, cache_kind).await {
         Ok(data) => {
            let (mut tweets, next_cursor) = extract_timeline(data);
            if tab == TimelineKind::Livestreams
               && cursor.is_some()
               && tweets.is_empty()
               && next_cursor.is_none()
            {
               return Ok(axum::http::StatusCode::NO_CONTENT.into_response());
            }
            helpers::enrich_tweet_groups(state, &mut tweets).await;
            for group in &tweets {
               helpers::remember_tweets(state, group);
            }
            let content = timeline::render_timeline_with_view(
               &tweets,
               &state.config,
               next_cursor.as_deref(),
               Some(&base_url),
               prefs,
               None,
               view,
               empty,
            );
            let mut response = Html(content.into_string()).into_response();
            helpers::set_tab_cache(
               &mut response,
               cache_kind,
               tweets.iter().all(Vec::is_empty),
               None,
            );
            Ok(response)
         },
         Err(err) => Ok(helpers::api_error(&state.config, &err)),
      };
   }

   let (user, (timeline_result, photo_rail)) = helpers::with_user(state, username, |user_id| {
      async move {
         let timeline = tab_timeline(state, username, &user_id, cursor, tab, cache_kind);
         if include_photo_rail && cursor.is_none() {
            helpers::beside_rail(timeline, helpers::photo_rail(state, username, &user_id)).await
         } else {
            (timeline.await, Vec::new())
         }
      }
   })
   .await?;
   let timeline_result = if cursor.is_none() && counts_promise_posts(&user, tab, "") {
      recheck_empty(timeline_result, || {
         refresh_tab(state, username, &user.id, tab, cache_kind)
      })
      .await
   } else {
      timeline_result
   };

   let has_request_cursor = cursor.is_some();

   match timeline_result {
      Ok(data) => {
         let (mut tweets, next_cursor) = extract_timeline(data);
         helpers::enrich_tweet_groups(state, &mut tweets).await;
         for group in &tweets {
            helpers::remember_tweets(state, group);
         }
         let newer = has_request_cursor.then_some(base_url.as_str());

         let timeline_content = html! {
             @if tab.is_media() {
                 (timeline::render_profile_media_tabs(username, tab, view))
             }
             (timeline::render_timeline_with_view(
                 &tweets,
                 &state.config,
                 next_cursor.as_deref(),
                 Some(&base_url),
                 prefs,
                 newer,
                 view,
                 empty,
             ))
         };
         let show_articles = if tab == TimelineKind::Articles {
            let has = tweets.iter().flatten().next().is_some();
            helpers::note_has_articles(&user.id, has);
            has
         } else {
            helpers::user_has_articles(&user.id)
         };
         let menu = timeline::PostsMenu {
            filter: "all",
            sort: "recent",
            show_articles,
         };
         let content = profile::render_profile_page(
            &user,
            &photo_rail,
            &state.config,
            prefs,
            tab,
            &timeline_content,
            view,
            &menu,
         );

         let title = format!("{title_prefix} @{}", user.username);
         let canonical = format!("https://x.com{tab_url}");
         let rss_url = if tab == TimelineKind::Livestreams {
            String::new()
         } else {
            format!("{tab_url}/rss")
         };
         let markup = layout::PageLayout::new(&state.config, &title, content)
            .prefs(prefs)
            .rss(&rss_url)
            .canonical(&canonical)
            .referer(&tab_url)
            .render();
         let mut response = Html(markup.into_string()).into_response();
         helpers::set_tab_cache(
            &mut response,
            cache_kind,
            tweets.iter().all(Vec::is_empty),
            has_request_cursor.then_some(helpers::CURSOR_EDGE_TTL),
         );
         Ok(response)
      },
      Err(err) => Ok(helpers::api_error(&state.config, &err)),
   }
}

/// A profile tab's timeline, backed by Postgres `answers`. The first page of
/// Livestreams has the same short lifetime as the broadcast player.
async fn tab_timeline(
   state: &AppState,
   username: &str,
   user_id: &str,
   cursor: Option<&str>,
   tab: TimelineKind,
   cache_kind: &str,
) -> Result<Timeline> {
   if tab == TimelineKind::Reposts {
      return helpers::cached_reposts(state, username, user_id, cursor).await;
   }
   let key = store_keys::tab(user_id, cache_kind, cursor);
   let owner = helpers::numeric_owner(user_id);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else if tab == TimelineKind::Livestreams {
      LIVE_EVENT_FOR
   } else {
      FIRST_PAGE_FOR
   });
   state
      .store
      .fetch_answer(&key, owner, good, || fetch_tab(state, user_id, cursor, tab))
      .await
}

/// A tab's first page from X, stored for the next view.
async fn refresh_tab(
   state: &AppState,
   _username: &str,
   user_id: &str,
   tab: TimelineKind,
   cache_kind: &str,
) -> Result<Timeline> {
   let result = fetch_tab(state, user_id, None, tab).await;
   if let Ok(ref data) = result {
      let key = store_keys::tab(user_id, cache_kind, None);
      state
         .store
         .keep_answer(&key, helpers::numeric_owner(user_id), data);
   }
   result
}

async fn fetch_tab(
   state: &AppState,
   user_id: &str,
   cursor: Option<&str>,
   tab: TimelineKind,
) -> Result<Timeline> {
   match tab {
      TimelineKind::Replies => state.api.get_user_tweets_and_replies(user_id, cursor).await,
      TimelineKind::Articles => state.api.get_user_articles(user_id, cursor).await,
      TimelineKind::Media => state.api.get_user_media(user_id, cursor).await,
      TimelineKind::Livestreams => state.api.get_user_livestreams(user_id, cursor).await,
      _ => Err(Error::InvalidUrl("Invalid tab parameter".into())),
   }
}

async fn user_replies(
   State(state): State<AppState>,
   jar: CookieJar,
   wants_markdown: Option<Extension<WantsMarkdown>>,
   Path(username): Path<String>,
   Query(query): Query<TimelineQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let is_scroll = query.scroll.as_deref() == Some("true");
   user_tab_handler(
      &state,
      &prefs,
      &username,
      query.cursor.as_deref(),
      TimelineKind::Replies,
      wants_markdown.is_none(),
      "",
      is_scroll,
   )
   .await
}

async fn user_reposts(
   State(state): State<AppState>,
   jar: CookieJar,
   wants_markdown: Option<Extension<WantsMarkdown>>,
   Path(username): Path<String>,
   Query(query): Query<TimelineQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let is_scroll = query.scroll.as_deref() == Some("true");
   user_tab_handler(
      &state,
      &prefs,
      &username,
      query.cursor.as_deref(),
      TimelineKind::Reposts,
      wants_markdown.is_none(),
      "",
      is_scroll,
   )
   .await
}

async fn user_articles(
   State(state): State<AppState>,
   jar: CookieJar,
   wants_markdown: Option<Extension<WantsMarkdown>>,
   Path(username): Path<String>,
   Query(query): Query<TimelineQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let is_scroll = query.scroll.as_deref() == Some("true");
   user_tab_handler(
      &state,
      &prefs,
      &username,
      query.cursor.as_deref(),
      TimelineKind::Articles,
      wants_markdown.is_none(),
      "",
      is_scroll,
   )
   .await
}

async fn user_media(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<TimelineQuery>,
) -> Result<Response> {
   if username.contains(',') || !is_valid_username(&username) || is_reserved_path(&username) {
      return Err(Error::InvalidUrl("Invalid username format".into()));
   }
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let view = prefs.resolved_media_view(query.view.as_deref());
   let is_scroll = query.scroll.as_deref() == Some("true");
   let tab = match query.filter.as_deref() {
      Some("live") => TimelineKind::Livestreams,
      _ => TimelineKind::Media,
   };
   user_tab_handler(
      &state,
      &prefs,
      &username,
      query.cursor.as_deref().filter(|value| !value.is_empty()),
      tab,
      false,
      view,
      is_scroll,
   )
   .await
}

async fn user_followers(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<TimelineQuery>,
) -> Result<Response> {
   follow_list(&state, &jar, &username, &query, FollowList::Followers).await
}

async fn user_following(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(username): Path<String>,
   Query(query): Query<TimelineQuery>,
) -> Result<Response> {
   follow_list(&state, &jar, &username, &query, FollowList::Following).await
}

/// A page of the accounts that follow a user, or that the user follows.
///
/// A whole page reads the profile before it asks for the list, so a protected
/// or suspended account is answered by name and X is not asked for a list it
/// would refuse. A scrolled-in page has passed that check and needs only the
/// id.
async fn follow_list(
   state: &AppState,
   jar: &CookieJar,
   username: &str,
   query: &TimelineQuery,
   kind: FollowList,
) -> Result<Response> {
   if username.contains(',') || !is_valid_username(username) || is_reserved_path(username) {
      return Err(Error::InvalidUrl("Invalid username format".into()));
   }
   let prefs = Prefs::from_cookies(jar, &state.config);
   let cursor = query.cursor.as_deref().filter(|cursor| !cursor.is_empty());
   let base_url = format!("/{username}/{}", kind.path());

   if query.scroll.as_deref() == Some("true") && cursor.is_some() {
      let user_id = helpers::user_id(state, username).await?;
      return Ok(match follow_page(state, &user_id, cursor, kind).await {
         Ok(page) => {
            Html(follow_markup(state, &prefs, page, &base_url).into_string()).into_response()
         },
         Err(err) => helpers::api_error(&state.config, &err),
      });
   }

   let mut user = match helpers::get_cached_user(state, username).await {
      Ok(user) => user,
      Err(err) => return Ok(helpers::api_error(&state.config, &err)),
   };
   helpers::apply_cached_account_context(state, &mut user).await;
   let list = if user.suspended {
      html! {
          div class="timeline-header" {
              h2 { "@" (user.username) " is suspended" }
              p { "X has suspended this account, so who follows it and who it follows are not available here." }
          }
      }
   } else if user.protected {
      html! {
          div class="timeline-header timeline-protected" {
              h2 { "@" (user.username) " is protected" }
              p { "Only followers this account has approved can see who follows it and who it follows." }
          }
      }
   } else {
      match follow_page(state, &user.id, cursor, kind).await {
         Ok(page) => follow_markup(state, &prefs, page, &base_url),
         Err(err) => return Ok(helpers::api_error(&state.config, &err)),
      }
   };

   let content = profile::render_follow_page(&user, &state.config, &prefs, kind, &list);
   let title = kind.title(&user.username);
   let canonical = format!("https://x.com/{}/{}", user.username, kind.path());
   let markup = layout::PageLayout::new(&state.config, &title, content)
      .prefs(&prefs)
      .canonical(&canonical)
      .referer(&base_url)
      .render();
   let mut response = Html(markup.into_string()).into_response();
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}

/// One page of the list, served from Postgres `answers` when fresh (without
/// charging list-page budget) or fetched from X.
async fn follow_page(
   state: &AppState,
   user_id: &str,
   cursor: Option<&str>,
   kind: FollowList,
) -> Result<PaginatedResult<User>> {
   let label = match kind {
      FollowList::Followers => "followers",
      FollowList::Following => "following",
   };
   let key = store_keys::follow(label, user_id, 20, cursor);
   let owner = helpers::numeric_owner(user_id);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let old = match state
      .store
      .answer::<PaginatedResult<User>>(&key, owner, good)
      .await
   {
      Some(KeptAnswer::Good(page)) => return Ok(page),
      Some(KeptAnswer::Old(page)) => Some(page),
      None => None,
   };
   let fetched = helpers::list_page(state, async {
      match kind {
         FollowList::Followers => state.api.get_followers(user_id, cursor).await,
         FollowList::Following => state.api.get_following(user_id, cursor).await,
      }
   })
   .await;
   match fetched {
      Ok(page) => {
         state.store.keep_answer(&key, owner, &page);
         Ok(page)
      },
      Err(err) => state.store.answer_instead(old, &err).ok_or(err),
   }
}

fn follow_markup(
   state: &AppState,
   prefs: &Prefs,
   page: PaginatedResult<User>,
   base_url: &str,
) -> Markup {
   for user in &page.content {
      helpers::remember_user_id(state, user);
   }
   let more = follow_cursor(page.bottom, page.content.len());
   user_list::render_user_list(
      &page.content,
      &state.config,
      more.as_deref(),
      Some(base_url),
      Some(prefs),
   )
}

/// The cursor after a page of `count` accounts, when it leads anywhere.
///
/// X ends these lists with a page of no accounts, or with a `0|…` cursor on
/// the last page that has some. Either one only leads to an empty page, so
/// "Load more" is left off.
fn follow_cursor(next: Option<String>, count: usize) -> Option<String> {
   next.filter(|next| count > 0 && !next.starts_with("0|"))
}

async fn user_search_submit(
   State(state): State<AppState>,
   jar: CookieJar,
   wants_markdown: Option<Extension<WantsMarkdown>>,
   Path(username): Path<String>,
   axum::Form(query): axum::Form<SearchQuery>,
) -> Result<Response> {
   user_search(
      State(state),
      jar,
      wants_markdown,
      Path(username),
      Query(query),
   )
   .await
}

async fn user_search(
   State(state): State<AppState>,
   jar: CookieJar,
   wants_markdown: Option<Extension<WantsMarkdown>>,
   Path(username): Path<String>,
   Query(query): Query<SearchQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);

   let search_query = query.query.as_deref().unwrap_or("");
   let search_action = format!("/{username}/search");
   let fields = search::search_fields(&query);
   let resume = search::path_with(&search_action, &fields);
   if let Err(response) = super::search_gate::admit(
      &state,
      &jar,
      &prefs,
      query.turnstile.as_deref(),
      super::search_gate::Prompt {
         resume: &resume,
         action: &search_action,
         fields: &fields,
      },
   )
   .await
   {
      return Ok(response);
   }

   // Empty search shows this account's posts, including retweets, unless the
   // visitor asked to hide them. Filter fields stay in the page URL so the
   // next page and the form keep the same selection.
   let filters = query.to_filters();
   let api_query = query.profile_api_query(&username);
   let page_fields = fields
      .iter()
      .copied()
      .filter(|&(name, _)| name != "cursor")
      .collect::<Vec<_>>();
   let base_url = search::path_with(&search_action, &page_fields);

   if query.scroll.as_deref() == Some("true") {
      return match helpers::get_cached_search(&state, &api_query, query.cursor.as_deref(), "Latest")
         .await
      {
         Ok(results) => {
            let (mut tweets, cursor) = extract_timeline(results);
            helpers::enrich_tweet_groups(&state, &mut tweets).await;
            for group in &tweets {
               helpers::remember_tweets(&state, group);
            }
            let content = timeline::render_timeline_with_prefs(
               &tweets,
               &state.config,
               cursor.as_deref(),
               Some(&base_url),
               &prefs,
               None,
            );
            Ok(admin_stats::search_result(
               Html(content.into_string()).into_response(),
               tweets.iter().all(Vec::is_empty),
            ))
         },
         Err(err) => {
            Ok(helpers::api_error_titled(
               &state.config,
               &err,
               "Search Error",
            ))
         },
      };
   }

   // The search names the account, not its id, so it never waits on the user.
   // The photo rail runs beside the search so a slow `UserMedia` call never
   // holds up the search results.
   let (state_ref, name) = (&state, username.as_str());
   let ((user_res, search_result), photo_rail) = if query.cursor.is_some()
      || wants_markdown.is_some()
   {
      (
         tokio::join!(
            helpers::get_cached_user(state_ref, name),
            helpers::get_cached_search(state_ref, &api_query, query.cursor.as_deref(), "Latest"),
         ),
         Vec::new(),
      )
   } else {
      helpers::beside_rail(
         async {
            tokio::join!(
               helpers::get_cached_user(state_ref, name),
               helpers::get_cached_search(state_ref, &api_query, query.cursor.as_deref(), "Latest"),
            )
         },
         async {
            match helpers::user_id(state_ref, name).await {
               Ok(user_id) => helpers::photo_rail(state_ref, name, &user_id).await,
               Err(_) => Vec::new(),
            }
         },
      )
      .await
   };
   let user = user_res?;

   match search_result {
      Ok(results) => {
         let (mut tweets, cursor) = extract_timeline(results);
         helpers::enrich_tweet_groups(&state, &mut tweets).await;
         for group in &tweets {
            helpers::remember_tweets(&state, group);
         }

         let newer = query.cursor.is_some().then_some(base_url.as_str());
         let timeline_content = html! {
             div class="timeline-header" {
                 (render_search_panel_with_action(search_query, Some(&filters), &search_action, "tweets", ""))
             }
             (timeline::render_timeline_with_prefs(&tweets, &state.config, cursor.as_deref(), Some(&base_url), &prefs, newer))
         };
         let show_articles = helpers::user_has_articles(&user.id);
         let menu = timeline::PostsMenu {
            filter: "all",
            sort: "recent",
            show_articles,
         };
         let content = profile::render_profile_page(
            &user,
            &photo_rail,
            &state.config,
            &prefs,
            TimelineKind::Search,
            &timeline_content,
            "",
            &menu,
         );

         let title = if search_query.is_empty() {
            format!("Search @{username}")
         } else {
            format!("Search @{username}: {search_query}")
         };
         let canonical = format!("https://x.com/{username}");
         let rss_url = format!("/{username}/search/rss?f=tweets");
         let referer = format!("/{username}/search");
         let markup = layout::PageLayout::new(&state.config, &title, content)
            .prefs(&prefs)
            .rss(&rss_url)
            .canonical(&canonical)
            .referer(&referer)
            .render();
         Ok(admin_stats::search_result(
            Html(markup.into_string()).into_response(),
            tweets.iter().all(Vec::is_empty),
         ))
      },
      Err(err) => {
         Ok(helpers::api_error_titled(
            &state.config,
            &err,
            "Search Error",
         ))
      },
   }
}

/// Fetch photo rail for a user, returning empty vec on error.
/// Handle multi-user timeline (comma-separated usernames).
async fn multi_user_timeline(
   state: AppState,
   jar: CookieJar,
   usernames_str: String,
   query: TimelineQuery,
) -> Result<Response> {
   const PAGE_SIZE: usize = 20;

   let prefs = Prefs::from_cookies(&jar, &state.config);

   let Some(usernames) = parse_usernames(&usernames_str) else {
      return Err(Error::InvalidUrl(
         "Invalid username format in multi-user search".into(),
      ));
   };

   if usernames.len() > 10 {
      return Err(Error::InvalidUrl(
         "Maximum 10 users allowed in multi-user search".into(),
      ));
   }

   let cursor_id = query
      .cursor
      .as_ref()
      .and_then(|val| val.parse::<i64>().ok());

   let mut all_tweets = Vec::new();
   let handles: Vec<_> = usernames
      .iter()
      .map(|username| {
         let state = state.clone();
         let username = username.clone();
         // A spawned task starts with an empty task-local scope, so the caller
         // has to be carried over or these fan-out calls go unbilled.
         tokio::spawn(budget::scoped(async move {
            let api = &state.api;
            let (_, timeline) = helpers::with_user(&state, &username, |user_id| {
               async move { api.get_user_tweets(&user_id, None).await }
            })
            .await
            .ok()?;
            Some(
               timeline
                  .ok()?
                  .content
                  .into_iter()
                  .flatten()
                  .collect::<Vec<_>>(),
            )
         }))
      })
      .collect();

   for handle in handles {
      if let Ok(Some(tweets)) = handle.await {
         all_tweets.extend(tweets);
      }
   }

   all_tweets.sort_by_key(|tweet| cmp::Reverse(tweet.time));

   if let Some(cursor) = cursor_id {
      all_tweets.retain(|tweet| tweet.id < cursor);
   }

   let has_more = all_tweets.len() > PAGE_SIZE;
   all_tweets.truncate(PAGE_SIZE);

   let next_cursor = if has_more {
      all_tweets.last().map(|tweet| tweet.id.to_string())
   } else {
      None
   };

   let title = format!("Tweets from {}", usernames.join(", "));
   let base_url = format!("/{usernames_str}");

   let newer = query.cursor.is_some().then_some(base_url.as_str());
   let mut groups = all_tweets
      .into_iter()
      .map(|tweet| vec![tweet])
      .collect::<Vec<Vec<_>>>();
   helpers::enrich_tweet_groups(&state, &mut groups).await;
   let content = html! {
       div class="multi-user-timeline" {
           h2 { "Combined timeline: " (usernames.iter().map(|name| format!("@{name}")).collect::<Vec<_>>().join(", ")) }
           (timeline::render_timeline_with_prefs(&groups, &state.config, next_cursor.as_deref(), Some(&base_url), &prefs, newer))
       }
   };

   let markup = layout::PageLayout::new(&state.config, &title, content)
      .prefs(&prefs)
      .render();
   Ok(Html(markup.into_string()).into_response())
}

#[cfg(test)]
mod profile_tests {
   use std::future::{
      pending,
      ready,
   };

   use super::*;
   use crate::types::{
      GalleryPhoto,
      Photo,
      Tweet,
   };

   #[tokio::test(start_paused = true)]
   async fn a_cached_profile_gives_optional_data_one_shared_window() {
      let start = Instant::now();
      assert!(profile_extras(pending(), pending()).await.is_none());
      assert_eq!(start.elapsed(), PROFILE_EXTRAS_WAIT);

      let rail = vec![GalleryPhoto::default()];
      assert_eq!(
         profile_extras(pending(), ready(Some(rail)))
            .await
            .unwrap()
            .len(),
         1
      );
      assert!(profile_extras(ready(()), pending()).await.is_none());
   }

   #[test]
   fn a_partial_rail_shows_only_the_owners_visible_media() {
      let post = |id, author: &str| {
         Tweet {
            id,
            available: true,
            user: User {
               id: author.into(),
               ..User::default()
            },
            photos: vec![Photo {
               url: format!("photo-{id}"),
               ..Photo::default()
            }],
            ..Tweet::default()
         }
      };
      let timeline = Timeline {
         content: vec![vec![
            post(1, "other"),
            Tweet {
               available: false,
               ..post(2, "owner")
            },
            Tweet {
               retweet: Some(Box::new(post(1, "other"))),
               ..post(3, "owner")
            },
            post(4, "owner"),
         ]],
         ..Timeline::default()
      };
      let rail = timeline.profile_rail("owner");
      assert_eq!(rail.len(), 1);
      assert_eq!(rail[0].url, "photo-4");
      assert!(timeline.profile_rail("").is_empty());
   }
}

#[cfg(test)]
mod counts_tests {
   use super::{
      TimelineKind,
      User,
      counts_promise_posts,
      follow_cursor,
   };

   #[test]
   fn a_follow_list_stops_where_x_ends_it() {
      assert_eq!(
         follow_cursor(Some("1850|1800".to_owned()), 20).as_deref(),
         Some("1850|1800")
      );
      // The last page that holds accounts carries a `0|…` cursor.
      assert_eq!(follow_cursor(Some("0|1800".to_owned()), 7), None);
      // A page with nobody on it leads nowhere, whatever cursor it carries.
      assert_eq!(follow_cursor(Some("1850|1800".to_owned()), 0), None);
      assert_eq!(follow_cursor(None, 20), None);
   }

   fn user(tweets: i64, media: i64) -> User {
      User {
         tweets,
         media,
         ..User::default()
      }
   }

   #[test]
   fn tabs_with_a_count_expect_posts() {
      let busy = user(2_236, 765);
      assert!(counts_promise_posts(&busy, TimelineKind::Replies, ""));
      assert!(counts_promise_posts(&busy, TimelineKind::Media, ""));
      assert!(counts_promise_posts(&busy, TimelineKind::Tweets, "posts"));
      assert!(counts_promise_posts(&busy, TimelineKind::Tweets, "all"));
   }

   #[test]
   fn tabs_without_a_count_believe_x() {
      let busy = user(2_236, 765);
      assert!(!counts_promise_posts(
         &busy,
         TimelineKind::Tweets,
         "highlights"
      ));
      assert!(!counts_promise_posts(&busy, TimelineKind::Reposts, ""));
      assert!(!counts_promise_posts(&busy, TimelineKind::Articles, ""));
      assert!(!counts_promise_posts(&busy, TimelineKind::Livestreams, ""));
   }

   #[test]
   fn a_profile_can_have_only_highlights() {
      let apple = User {
         has_highlights: true,
         ..user(0, 0)
      };
      assert!(counts_promise_posts(
         &apple,
         TimelineKind::Tweets,
         "highlights"
      ));
      assert!(!counts_promise_posts(&apple, TimelineKind::Tweets, "all"));
      assert!(!counts_promise_posts(&apple, TimelineKind::Livestreams, ""));
   }

   #[test]
   fn a_zero_count_believes_x() {
      assert!(!counts_promise_posts(
         &user(0, 0),
         TimelineKind::Replies,
         ""
      ));
      assert!(!counts_promise_posts(&user(40, 0), TimelineKind::Media, ""));
   }

   #[test]
   fn a_closed_account_believes_x() {
      let mut closed = user(500, 50);
      closed.protected = true;
      assert!(!counts_promise_posts(&closed, TimelineKind::Replies, ""));
   }
}
