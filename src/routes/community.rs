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
use maud::{
   Markup,
   html,
};
use serde::Deserialize;
use time::{
   OffsetDateTime,
   macros::format_description,
};

use super::helpers;
use crate::{
   AppState,
   api::CommunityInfo,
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
      PaginatedResult,
      Prefs,
      User,
   },
   utils::formatters,
   views::{
      layout,
      renderutils::{
         header_alt,
         proxy_media,
      },
      timeline as timeline_view,
      user_list,
   },
};

/// Longest hashtag asked of X. Nothing X accepts as one comes close.
const MAX_HASHTAG_CHARS: usize = 100;

#[derive(Debug, Deserialize)]
struct CommunityQuery {
   cursor: Option<String>,
   scroll: Option<String>,
}

impl CommunityQuery {
   fn is_scroll(&self) -> bool {
      self.scroll.as_deref() == Some("true")
   }
}

/// What sits between a community's header and the page under it.
#[derive(Clone, Copy)]
enum Nav<'a> {
   /// Top, Latest, Media or About, with that tab open.
   Tab(&'a str),
   /// Everyone in the community, or only its moderators.
   Members { moderators: bool },
   /// Posts under one of the community's hashtags, named without its `#`.
   Hashtag(&'a str),
}

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/i/communities/{id}", get(community_top))
      .route("/i/communities/{id}/latest", get(community_latest))
      .route("/i/communities/{id}/media", get(community_media))
      .route("/i/communities/{id}/about", get(community_about))
      .route("/i/communities/{id}/members", get(community_members))
      .route("/i/communities/{id}/moderators", get(community_moderators))
      .route("/i/communities/{id}/hashtag/{tag}", get(community_hashtag))
}

async fn community_top(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<CommunityQuery>,
) -> Result<Response> {
   render_posts(
      &state,
      &jar,
      &id,
      query.cursor.as_deref(),
      query.is_scroll(),
      "Relevance",
      "top",
   )
   .await
}

async fn community_latest(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<CommunityQuery>,
) -> Result<Response> {
   render_posts(
      &state,
      &jar,
      &id,
      query.cursor.as_deref(),
      query.is_scroll(),
      "Recency",
      "latest",
   )
   .await
}

async fn fetch_community_meta(state: &AppState, id: &str) -> Result<CommunityInfo> {
   let key = store_keys::community_meta(id);
   let ttl = i64::try_from(state.config.cache.list_minutes * 60).unwrap_or(LATER_PAGE_FOR);
   state
      .store
      .fetch_answer(&key, None, GoodFor::Seconds(ttl), || {
         state.api.get_community(id)
      })
      .await
}

async fn community_media(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<CommunityQuery>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let view = prefs.resolved_media_view(None);
   let base = format!("/i/communities/{id}/media");
   let cursor = query.cursor.as_deref();
   let key = store_keys::community_media(&id, cursor);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   if query.is_scroll() {
      let timeline = state
         .store
         .fetch_answer(&key, None, good, || {
            state.api.get_community_media(&id, cursor)
         })
         .await?;
      for group in &timeline.content {
         helpers::remember_tweets(&state, group);
      }
      let fragment = timeline_view::render_timeline_with_view(
         &timeline.content,
         &state.config,
         timeline.bottom.as_deref(),
         Some(&base),
         &prefs,
         None,
         view,
         "No items found",
      );
      let mut response = Html(fragment.into_string()).into_response();
      if cursor.is_some() {
         helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
      }
      return Ok(response);
   }
   let (info, timeline) = tokio::try_join!(
      fetch_community_meta(&state, &id),
      state.store.fetch_answer(&key, None, good, || {
         state.api.get_community_media(&id, cursor)
      }),
   )?;
   for group in &timeline.content {
      helpers::remember_tweets(&state, group);
   }
   let mut response = render_community(
      &state,
      &prefs,
      &info,
      Nav::Tab("media"),
      Some(timeline_view::render_timeline_with_view(
         &timeline.content,
         &state.config,
         timeline.bottom.as_deref(),
         Some(&base),
         &prefs,
         None,
         view,
         "No items found",
      )),
   );
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}

async fn community_about(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let info = fetch_community_meta(&state, &id).await?;
   Ok(render_community(
      &state,
      &prefs,
      &info,
      Nav::Tab("about"),
      None,
   ))
}

async fn community_members(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<CommunityQuery>,
) -> Result<Response> {
   render_users(&state, &jar, &id, &query, false).await
}

async fn community_moderators(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<CommunityQuery>,
) -> Result<Response> {
   render_users(&state, &jar, &id, &query, true).await
}

/// Posts in a community under one hashtag.
async fn community_hashtag(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((id, raw_tag)): Path<(String, String)>,
   Query(query): Query<CommunityQuery>,
) -> Result<Response> {
   let Some(tag) = hashtag(&raw_tag) else {
      return Err(Error::InvalidUrl("Invalid hashtag".into()));
   };
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let cursor = query.cursor.as_deref();
   let base = hashtag_path(&id, tag);
   let key = store_keys::community_hashtag(&id, tag, cursor);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   if query.is_scroll() {
      let timeline = state
         .store
         .fetch_answer(&key, None, good, || {
            state.api.get_community_hashtag(&id, tag, cursor)
         })
         .await?;
      for group in &timeline.content {
         helpers::remember_tweets(&state, group);
      }
      let fragment = timeline_view::render_timeline_with_prefs(
         &timeline.content,
         &state.config,
         timeline.bottom.as_deref(),
         Some(&base),
         &prefs,
         None,
      );
      let mut response = Html(fragment.into_string()).into_response();
      if cursor.is_some() {
         helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
      }
      return Ok(response);
   }
   let (info, timeline) = tokio::try_join!(
      fetch_community_meta(&state, &id),
      state.store.fetch_answer(&key, None, good, || {
         state.api.get_community_hashtag(&id, tag, cursor)
      }),
   )?;
   for group in &timeline.content {
      helpers::remember_tweets(&state, group);
   }
   let mut response = render_community(
      &state,
      &prefs,
      &info,
      Nav::Hashtag(tag),
      Some(timeline_view::render_timeline_with_prefs(
         &timeline.content,
         &state.config,
         timeline.bottom.as_deref(),
         Some(&base),
         &prefs,
         None,
      )),
   );
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}

/// A hashtag from a path segment, without its `#`. `None` for anything X
/// would not take as one, so it is refused before a call is spent on it.
fn hashtag(raw: &str) -> Option<&str> {
   let tag = raw.trim().trim_start_matches('#');
   let plausible = !tag.is_empty()
      && tag.chars().count() <= MAX_HASHTAG_CHARS
      && !tag
         .chars()
         .any(|ch| ch.is_whitespace() || ch.is_control() || matches!(ch, '#' | '/'));
   plausible.then_some(tag)
}

fn hashtag_path(community_id: &str, tag: &str) -> String {
   format!(
      "/i/communities/{community_id}/hashtag/{}",
      formatters::url_encode(tag)
   )
}

async fn render_posts(
   state: &AppState,
   jar: &CookieJar,
   id: &str,
   cursor: Option<&str>,
   is_scroll: bool,
   ranking: &str,
   tab: &str,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(jar, &state.config);
   let base = if tab == "latest" {
      format!("/i/communities/{id}/latest")
   } else {
      format!("/i/communities/{id}")
   };
   let key = store_keys::community_tweets(id, ranking, cursor);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   if is_scroll {
      let timeline = state
         .store
         .fetch_answer(&key, None, good, || {
            state.api.get_community_tweets(id, cursor, ranking)
         })
         .await?;
      for group in &timeline.content {
         helpers::remember_tweets(state, group);
      }
      let fragment = timeline_view::render_timeline_with_prefs(
         &timeline.content,
         &state.config,
         timeline.bottom.as_deref(),
         Some(&base),
         &prefs,
         None,
      );
      let mut response = Html(fragment.into_string()).into_response();
      if cursor.is_some() {
         helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
      }
      return Ok(response);
   }
   let (info, timeline) = tokio::try_join!(
      fetch_community_meta(state, id),
      state.store.fetch_answer(&key, None, good, || {
         state.api.get_community_tweets(id, cursor, ranking)
      }),
   )?;
   for group in &timeline.content {
      helpers::remember_tweets(state, group);
   }
   let mut response = render_community(
      state,
      &prefs,
      &info,
      Nav::Tab(tab),
      Some(timeline_view::render_timeline_with_prefs(
         &timeline.content,
         &state.config,
         timeline.bottom.as_deref(),
         Some(&base),
         &prefs,
         None,
      )),
   );
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}

/// A community's members, or its moderators, a page at a time.
async fn render_users(
   state: &AppState,
   jar: &CookieJar,
   id: &str,
   query: &CommunityQuery,
   moderators: bool,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(jar, &state.config);
   let cursor = query.cursor.as_deref();
   let base = if moderators {
      format!("/i/communities/{id}/moderators")
   } else {
      format!("/i/communities/{id}/members")
   };
   let key = store_keys::community_users(id, moderators, cursor);
   let good = GoodFor::Seconds(if cursor.is_some() {
      LATER_PAGE_FOR
   } else {
      FIRST_PAGE_FOR
   });
   let page = async {
      let old = match state
         .store
         .answer::<PaginatedResult<User>>(&key, None, good)
         .await
      {
         Some(KeptAnswer::Good(users)) => return Ok(users),
         Some(KeptAnswer::Old(users)) => Some(users),
         None => None,
      };
      let fetched = helpers::list_page(state, async {
         if moderators {
            state.api.get_community_moderators(id, cursor).await
         } else {
            state.api.get_community_members(id, cursor).await
         }
      })
      .await;
      match fetched {
         Ok(users) => {
            state.store.keep_answer(&key, None, &users);
            Ok(users)
         },
         Err(err) => state.store.answer_instead(old, &err).ok_or(err),
      }
   };
   if query.is_scroll() {
      let users = page.await?;
      let mut response =
         Html(users_markup(state, &prefs, &users, &base).into_string()).into_response();
      if cursor.is_some() {
         helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
      }
      return Ok(response);
   }
   let (info, users) = tokio::try_join!(fetch_community_meta(state, id), page)?;
   let mut response = render_community(
      state,
      &prefs,
      &info,
      Nav::Members { moderators },
      Some(users_markup(state, &prefs, &users, &base)),
   );
   if cursor.is_some() {
      helpers::set_edge_ttl(&mut response, helpers::CURSOR_EDGE_TTL);
   }
   Ok(response)
}

fn users_markup(
   state: &AppState,
   prefs: &Prefs,
   users: &PaginatedResult<User>,
   base: &str,
) -> Markup {
   for user in &users.content {
      helpers::remember_user_id(state, user);
   }
   user_list::render_user_list(
      &users.content,
      &state.config,
      users.bottom.as_deref(),
      Some(base),
      Some(prefs),
   )
}

fn render_community(
   state: &AppState,
   prefs: &Prefs,
   info: &CommunityInfo,
   nav: Nav<'_>,
   body: Option<Markup>,
) -> Response {
   let proxy = proxy_media(Some(prefs));
   let banner = if info.banner.is_empty() {
      String::new()
   } else {
      formatters::get_pic_url(&info.banner, state.config.config.base64_media, proxy)
   };
   let base = format!("/i/communities/{}", info.id);
   let about = matches!(nav, Nav::Tab("about"));
   let content = html! {
       div class="timeline-container community-page" {
           @if !banner.is_empty() {
               div class="timeline-banner" {
                   a href=(banner) target="_blank" {
                       img src=(banner) alt=(header_alt(&info.name));
                   }
               }
           }
           div class="community-header" {
               h1 class="community-name" {
                   a href=(&base) { (info.name) }
               }
               @if !info.category.is_empty() {
                   span class="community-category" { (info.category) }
               }
               @if !info.description.is_empty() {
                   div class="community-description" { (info.description) }
               }
               @if info.members > 0 {
                   // Every community page carries this link, so it is one a
                   // crawler is asked not to follow.
                   a class="community-members" rel="nofollow" href=(format!("{base}/members")) {
                       (formatters::format_with_commas(info.members)) " members"
                   }
               }
           }
           (render_nav(info, &base, nav))
           @if about {
               (render_about(info, &base))
           } @else if let Some(body) = body {
               (body)
           }
       }
   };
   let title = page_title(info, nav);
   let markup = layout::PageLayout::new(&state.config, &title, content)
      .prefs(prefs)
      .description(&info.description)
      .render();
   Html(markup.into_string()).into_response()
}

fn page_title(info: &CommunityInfo, nav: Nav<'_>) -> String {
   match nav {
      Nav::Members { moderators: false } => format!("{} - Members", info.name),
      Nav::Members { moderators: true } => format!("{} - Moderators", info.name),
      Nav::Hashtag(tag) => format!("{} - #{tag}", info.name),
      Nav::Tab(_) => info.name.clone(),
   }
}

/// The tabs for the page being shown. A member list has its own pair, All and
/// Moderators; everything else keeps the community's tabs and its hashtags.
fn render_nav(info: &CommunityInfo, base: &str, nav: Nav<'_>) -> Markup {
   if let Nav::Members { moderators } = nav {
      return html! {
          ul class="tab" {
              li class=(tab_class(!moderators)) {
                  a rel="nofollow" href=(format!("{base}/members")) { "All" }
              }
              li class=(tab_class(moderators)) {
                  a rel="nofollow" href=(format!("{base}/moderators")) { "Moderators" }
              }
          }
      };
   }
   let tab = match nav {
      Nav::Tab(tab) => tab,
      _ => "",
   };
   let open_tag = match nav {
      Nav::Hashtag(tag) => tag,
      _ => "",
   };
   html! {
       ul class="tab" {
           li class=(tab_class(tab == "top")) { a href=(base) { "Top" } }
           li class=(tab_class(tab == "latest")) { a href=(format!("{base}/latest")) { "Latest" } }
           li class=(tab_class(tab == "media")) { a href=(format!("{base}/media")) { "Media" } }
           li class=(tab_class(tab == "about")) { a href=(format!("{base}/about")) { "About" } }
       }
       @if !info.hashtags.is_empty() || !open_tag.is_empty() {
           div class="community-tags" {
               // A hashtag opened by its address may not be one X lists.
               @if !open_tag.is_empty() && !info.hashtags.iter().any(|tag| tag.eq_ignore_ascii_case(open_tag)) {
                   a class="community-tag active" href=(hashtag_path(&info.id, open_tag)) { "#" (open_tag) }
               }
               @for tag in &info.hashtags {
                   a class=(if tag.eq_ignore_ascii_case(open_tag) { "community-tag active" } else { "community-tag" })
                     href=(hashtag_path(&info.id, tag)) { "#" (tag) }
               }
           }
       }
   }
}

fn render_about(info: &CommunityInfo, base: &str) -> Markup {
   html! {
       div class="community-about" {
           p {
               @if info.join_policy.eq_ignore_ascii_case("open") {
                   "Anyone can join this Community."
               } @else if !info.join_policy.is_empty() {
                   "Membership is by approval only."
               } @else {
                   "All Communities are publicly visible."
               }
           }
           @if info.created.is_some() || !info.creator.is_empty() {
               p class="community-created" {
                   "Created"
                   @if let Some(created) = info.created {
                       " " (month_and_year(created))
                   }
                   @if !info.creator.is_empty() {
                       " by "
                       a href=(format!("/{}", info.creator)) { "@" (info.creator) }
                   }
               }
           }
           p {
               a rel="nofollow" href=(format!("{base}/moderators")) { "Moderators" }
               " · "
               a rel="nofollow" href=(format!("{base}/members")) { "Members" }
           }
           @if !info.rules.is_empty() {
               h2 { "Rules" }
               @for (index, (name, description)) in info.rules.iter().enumerate() {
                   div class="community-rule" {
                       strong { (index + 1) ". " (name) }
                       @if !description.is_empty() {
                           p { (description) }
                       }
                   }
               }
           }
       }
   }
}

/// "February 2022", the way a profile gives its join date.
fn month_and_year(time: OffsetDateTime) -> String {
   time
      .format(format_description!("[month repr:long] [year]"))
      .unwrap_or_default()
}

fn tab_class(active: bool) -> &'static str {
   if active {
      "tab-item active"
   } else {
      "tab-item"
   }
}

#[cfg(test)]
mod tests {
   use time::macros::datetime;

   use super::*;

   fn community() -> CommunityInfo {
      CommunityInfo {
         id: "1493446837214187523".to_owned(),
         name: "Build in Public".to_owned(),
         members: 271_782,
         join_policy: "Open".to_owned(),
         hashtags: vec!["design".to_owned(), "code".to_owned()],
         created: Some(datetime!(2022-02-15 4:47:27 UTC)),
         creator: "founder".to_owned(),
         rules: vec![("Be kind".to_owned(), String::new())],
         ..CommunityInfo::default()
      }
   }

   #[test]
   fn a_hashtag_is_taken_without_its_mark_and_refused_when_it_is_not_one() {
      assert_eq!(hashtag("design"), Some("design"));
      assert_eq!(hashtag("#design"), Some("design"));
      assert_eq!(hashtag("日本語"), Some("日本語"));
      assert_eq!(hashtag(""), None);
      assert_eq!(hashtag("#"), None);
      assert_eq!(hashtag("two words"), None);
      assert_eq!(hashtag("a/b"), None);
      assert_eq!(hashtag("a#b"), None);
      assert_eq!(hashtag(&"x".repeat(MAX_HASHTAG_CHARS + 1)), None);
      assert_eq!(
         hashtag_path("1", "日本語"),
         "/i/communities/1/hashtag/%E6%97%A5%E6%9C%AC%E8%AA%9E"
      );
   }

   #[test]
   fn the_tabs_follow_the_page() {
      let info = community();
      let base = "/i/communities/1493446837214187523";

      let top = render_nav(&info, base, Nav::Tab("top")).into_string();
      assert!(top.contains(
         r#"<li class="tab-item active"><a href="/i/communities/1493446837214187523">Top</a>"#
      ));
      assert!(top.contains(
         r#"<a class="community-tag" href="/i/communities/1493446837214187523/hashtag/design">#design</a>"#
      ));

      let tagged = render_nav(&info, base, Nav::Hashtag("Design")).into_string();
      assert!(tagged.contains(
         r#"<a class="community-tag active" href="/i/communities/1493446837214187523/hashtag/design">#design</a>"#
      ));
      assert!(!tagged.contains("tab-item active"));

      // A hashtag X does not list is still shown as the one that is open.
      let unlisted = render_nav(&info, base, Nav::Hashtag("launch")).into_string();
      assert!(unlisted.contains(
         r#"<a class="community-tag active" href="/i/communities/1493446837214187523/hashtag/launch">#launch</a>"#
      ));

      let members = render_nav(&info, base, Nav::Members { moderators: false }).into_string();
      assert!(members.contains(
         r#"<li class="tab-item active"><a rel="nofollow" href="/i/communities/1493446837214187523/members">All</a>"#
      ));
      assert!(!members.contains("community-tag"));
      let moderators = render_nav(&info, base, Nav::Members { moderators: true }).into_string();
      assert!(moderators.contains(
         r#"<li class="tab-item active"><a rel="nofollow" href="/i/communities/1493446837214187523/moderators">Moderators</a>"#
      ));
   }

   #[test]
   fn about_names_the_creator_and_links_the_lists() {
      let about = render_about(&community(), "/i/communities/1").into_string();
      assert!(about.contains("Anyone can join this Community."));
      assert!(
         about.contains(r#"Created February 2022 by <a href="/founder">@founder</a>"#),
         "{about}"
      );
      assert!(
         about.contains(r#"<a rel="nofollow" href="/i/communities/1/moderators">Moderators</a>"#)
      );
      assert!(about.contains("1. Be kind"));
   }

   #[test]
   fn the_title_names_the_page() {
      let info = community();
      assert_eq!(page_title(&info, Nav::Tab("top")), "Build in Public");
      assert_eq!(
         page_title(&info, Nav::Members { moderators: false }),
         "Build in Public - Members"
      );
      assert_eq!(
         page_title(&info, Nav::Members { moderators: true }),
         "Build in Public - Moderators"
      );
      assert_eq!(
         page_title(&info, Nav::Hashtag("design")),
         "Build in Public - #design"
      );
   }
}
