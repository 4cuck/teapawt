use maud::{
   Markup,
   html,
};

use super::tweet::TweetRenderer;
use crate::{
   config::Config,
   types::{
      List,
      Prefs,
      TimelineKind,
      Tweet,
      Tweets,
      valid_timeline_cursor,
   },
   utils::formatters,
   views::renderutils::{
      gen_img,
      header_alt,
      icon,
   },
};

/// Render a timeline of tweets with optional "Load more" link.
#[expect(
   clippy::module_name_repetitions,
   reason = "render_timeline is the canonical name"
)]
pub fn render_timeline(
   groups: &[Tweets],
   config: &Config,
   cursor: Option<&str>,
   base_url: Option<&str>,
) -> Markup {
   render_timeline_full(
      groups,
      config,
      cursor,
      base_url,
      None,
      None,
      None,
      "",
      "No items found",
   )
}

/// Render a timeline with prefs support (for bidi).
pub fn render_timeline_with_prefs(
   groups: &[Tweets],
   config: &Config,
   cursor: Option<&str>,
   base_url: Option<&str>,
   prefs: &Prefs,
   newer_url: Option<&str>,
) -> Markup {
   render_timeline_full(
      groups,
      config,
      cursor,
      base_url,
      None,
      Some(prefs),
      newer_url,
      "",
      "No items found",
   )
}

/// Render a timeline with a media view (`timeline` / `grid` / `gallery`).
pub fn render_timeline_with_view(
   groups: &[Tweets],
   config: &Config,
   cursor: Option<&str>,
   base_url: Option<&str>,
   prefs: &Prefs,
   newer_url: Option<&str>,
   view: &str,
   empty: &'static str,
) -> Markup {
   render_timeline_full(
      groups,
      config,
      cursor,
      base_url,
      None,
      Some(prefs),
      newer_url,
      view,
      empty,
   )
}

/// Render a timeline with pinned tweet and optional prefs support.
pub fn render_timeline_with_pinned_and_prefs(
   groups: &[Tweets],
   config: &Config,
   cursor: Option<&str>,
   base_url: Option<&str>,
   pinned: Option<&Tweet>,
   prefs: Option<&Prefs>,
   newer_url: Option<&str>,
) -> Markup {
   render_timeline_full(
      groups,
      config,
      cursor,
      base_url,
      pinned,
      prefs,
      newer_url,
      "",
      "No items found",
   )
}

/// Render "scroll to top" button.
pub fn render_to_top_with_focus(focus: &str) -> Markup {
   html! {
       div class="top-ref" {
           (icon("down", "", "", "", focus))
       }
   }
}

fn render_to_top() -> Markup {
   render_to_top_with_focus("#")
}

/// Render "No more items" footer.
fn render_no_more() -> Markup {
   html! {
       div class="timeline-footer" {
           h2 class="timeline-end" { "No more items" }
       }
   }
}

use super::renderutils::tweet_link;

/// Render a thread group wrapped in thread-line.
fn render_thread(
   thread: &[&Tweet],
   config: &Config,
   prefs: Option<&Prefs>,
   big_thumb: bool,
) -> Markup {
   // Sort by ID for correct order
   let mut sorted: Vec<&Tweet> = thread.to_vec();
   sorted.sort_by_key(|tweet| tweet.id);

   html! {
       div class="thread-line" {
           @for (idx, tweet) in sorted.iter().enumerate() {
               // Detect a gap when reply_id does not match the previous tweet's ID
               @if idx > 0 && tweet.reply_id != sorted[idx - 1].id {
                   div class="timeline-item thread more-replies-thread" {
                       div class="more-replies" {
                           a class="more-replies-text" href=(tweet_link(tweet)) {
                               "more replies"
                           }
                       }
                   }
               }
               // Render the tweet with thread class ("thread" + optional "with-header" for pinned/retweet)
               @let is_last = idx == sorted.len() - 1;
               @let show_thread = is_last && sorted[0].id != tweet.thread_id;
               @let has_header = tweet.pinned || tweet.retweet.is_some();
               @let thread_class = match (has_header, is_last) {
                   (true, true) => "with-header thread thread-last",
                   (true, false) if idx == 0 => "with-header thread thread-first",
                   (true, false) => "with-header thread thread-middle",
                   (false, true) => "thread thread-last",
                   (false, false) if idx == 0 => "thread thread-first",
                   (false, false) => "thread thread-middle",
               };
               (TweetRenderer::new(tweet, config, false).maybe_prefs(prefs).extra_class(thread_class).index(idx).big_thumb(big_thumb).render())
               @if show_thread && tweet.has_thread {
                   div class="show-thread" {
                       a href=(tweet_link(tweet)) { "Show this thread" }
                   }
               }
           }
       }
   }
}

/// Full timeline rendering with all options.
/// `groups` preserves conversation structure from the API. Each inner
/// Vec<Tweet> is a conversation thread (parent -> reply chain).
fn timeline_view_class(view: &str) -> &'static str {
   match view {
      "grid" => "timeline media-grid-view",
      "gallery" => "timeline media-gallery-view",
      _ => "timeline",
   }
}

fn render_timeline_full(
   groups: &[Tweets],
   config: &Config,
   cursor: Option<&str>,
   base_url: Option<&str>,
   pinned: Option<&Tweet>,
   prefs: Option<&Prefs>,
   newer_url: Option<&str>,
   view: &str,
   empty: &'static str,
) -> Markup {
   let load_more_url = cursor
      .filter(|value| valid_timeline_cursor(value))
      .map(|cur| formatters::cursor_url(base_url.unwrap_or_default(), cur));

   // Get pinned tweet ID to avoid duplicates
   let pinned_id = pinned.map(|tweet| tweet.id);
   let has_tweets = groups.iter().any(|group| !group.is_empty()) || pinned.is_some();
   let is_gallery = view == "gallery";
   let big_thumb =
      is_gallery && prefs.is_some_and(|pref| pref.gallery_size.eq_ignore_ascii_case("Large"));
   let masonry_class = if prefs.is_some_and(|pref| pref.compact_gallery) {
      "gallery-masonry compact"
   } else {
      "gallery-masonry"
   };
   let col_size = prefs.map_or("medium", Prefs::gallery_col_size);

   html! {
       div class=(timeline_view_class(view)) {
           // "Load newest" link when viewing paginated results
           @if let Some(url) = newer_url {
               div class="timeline-item show-more" {
                   a href=(url) { "Load newest" }
               }
           }

           // Keep an empty masonry root and the next cursor when X returns a
           // page with no visual cards. Infinite scroll can then skip that
           // page instead of mistaking it for the end of the timeline.
           @if is_gallery {
               div class=(masonry_class) data-col-size=(col_size) {
                   @if has_tweets {
                       (render_timeline_items(groups, config, pinned, prefs, pinned_id, big_thumb, true))
                   }
               }
           } @else if has_tweets {
               (render_timeline_items(groups, config, pinned, prefs, pinned_id, big_thumb, view == "grid"))
           }

           @if !has_tweets && load_more_url.is_none() {
               div class="timeline-header" {
                   h2 class="timeline-none" { (empty) }
               }
           }

           // Pagination is independent of visible cards. A media page can be
           // all text/duplicates while still carrying a valid next cursor.
           @if let Some(ref url) = load_more_url {
               div class="show-more" {
                   a href=(url) { "Load more" }
               }
           } @else if has_tweets {
               (render_no_more())
           }

           // Scroll to top
           @if has_tweets {
               (render_to_top())
           }
       }
   }
}

fn render_timeline_items(
   groups: &[Tweets],
   config: &Config,
   pinned: Option<&Tweet>,
   prefs: Option<&Prefs>,
   pinned_id: Option<i64>,
   big_thumb: bool,
   flatten: bool,
) -> Markup {
   html! {
       @if let Some(pinned_tweet) = pinned {
           @if !prefs.is_some_and(|pref| pref.hide_pins) {
               (TweetRenderer::new(pinned_tweet, config, false).pinned(true).maybe_prefs(prefs).big_thumb(big_thumb).render())
           }
       }

       @for group in groups {
           @let filtered = group.iter().filter(|tweet| Some(tweet.id) != pinned_id).collect::<Vec<_>>();
           @if filtered.len() > 1 && !flatten {
               (render_thread(&filtered, config, prefs, big_thumb))
           } @else {
               @for tweet in filtered {
                   (TweetRenderer::new(tweet, config, false).maybe_prefs(prefs).big_thumb(big_thumb).render())
                   @if !flatten && tweet.has_thread && !big_thumb {
                       div class="show-thread" {
                           a href=(tweet_link(tweet)) { "Show this thread" }
                       }
                   }
               }
           }
       }
   }
}

/// Which posts slice and sort the profile menu is showing.
#[derive(Clone, Copy)]
pub struct PostsMenu<'a> {
   pub filter:        &'a str,
   pub sort:          &'a str,
   pub show_articles: bool,
}

/// Profile path for a posts filter. Defaults stay on `/{username}`.
pub fn posts_href(username: &str, filter: &str, sort: &str) -> String {
   let mut path = match filter {
      "highlights" => format!("/{username}/highlights"),
      "posts" => format!("/{username}?filter=posts"),
      _ => format!("/{username}"),
   };
   if sort == "popular" {
      path.push(if path.contains('?') { '&' } else { '?' });
      path.push_str("sort=popular");
   }
   path
}

pub fn livestreams_href(username: &str) -> String {
   format!("/{username}/media?filter=live")
}

/// Render timeline with tabs (tweets, replies, media).
pub fn render_timeline_tabs(
   active_tab: TimelineKind,
   username: &str,
   menu: &PostsMenu<'_>,
) -> Markup {
   let on_posts = active_tab == TimelineKind::Tweets;
   let posts_label = match menu.filter {
      "posts" if on_posts => "Posts",
      "highlights" if on_posts => "Highlights",
      _ => "Tweets",
   };
   html! {
       ul class="tab" {
           li class=(if on_posts { "tab-item active" } else { "tab-item" }) {
               @if on_posts {
                   (render_posts_menu(username, posts_label, menu))
               } @else {
                   a href=(format!("/{username}")) { "Tweets" }
               }
           }
           li class=(if active_tab == TimelineKind::Replies { "tab-item active wide" } else { "tab-item wide" }) {
               a href=(format!("/{username}/with_replies")) { "Tweets & Replies" }
           }
           li class=(if active_tab == TimelineKind::Reposts { "tab-item active" } else { "tab-item" }) {
               a href=(format!("/{username}/reposts")) { "Reposts" }
           }
           @if menu.show_articles || active_tab == TimelineKind::Articles {
               li class=(if active_tab == TimelineKind::Articles { "tab-item active" } else { "tab-item" }) {
                   a href=(format!("/{username}/articles")) { "Articles" }
               }
           }
           li class=(if active_tab.is_media() { "tab-item active" } else { "tab-item" }) {
               a href=(format!("/{username}/media")) { "Media" }
           }
           li class=(if active_tab == TimelineKind::Search { "tab-item active" } else { "tab-item" }) {
               a href=(format!("/{username}/search")) { "Search" }
           }
       }
   }
}

fn render_posts_menu(username: &str, label: &str, menu: &PostsMenu<'_>) -> Markup {
   let recent = posts_href(username, menu.filter, "recent");
   let popular = posts_href(username, menu.filter, "popular");
   html! {
       details class="posts-filter" {
           summary {
               span { (label) }
               span class="posts-filter-chevron" aria-hidden="true" {}
           }
           div class="posts-filter-menu" {
               a class=(if menu.filter == "all" { "on" } else { "" }) href=(posts_href(username, "all", menu.sort)) { "All" }
               a class=(if menu.filter == "posts" { "on" } else { "" }) href=(posts_href(username, "posts", menu.sort)) { "Posts" }
               a class=(if menu.filter == "highlights" { "on" } else { "" }) href=(posts_href(username, "highlights", menu.sort)) { "Highlights" }
               div class="posts-filter-label" { "Sort by" }
               a class=(if menu.sort == "recent" { "on" } else { "" }) href=(recent) { "Most recent" }
               a class=(if menu.sort == "popular" { "on" } else { "" }) href=(popular) { "Popular" }
           }
       }
   }
}

/// Keep the media filter and the layout independent when changing either.
pub fn media_view_href(base: &str, view: &str) -> String {
   let sep = if base.contains('?') { '&' } else { '?' };
   format!("{base}{sep}view={view}")
}

pub fn render_profile_media_tabs(username: &str, active: TimelineKind, view: &str) -> Markup {
   let media = format!("/{username}/media");
   let live = livestreams_href(username);
   let streams = active == TimelineKind::Livestreams;
   html! {
       ul class="tab media-filter-tabs" aria-label="Media type" {
           li class=(if streams { "tab-item" } else { "tab-item active" }) {
               a href=(media_view_href(&media, view)) { "All media" }
           }
           li class=(if streams { "tab-item active" } else { "tab-item" }) {
               a href=(media_view_href(&live, view)) { "Livestreams" }
           }
       }
       (render_media_view_tabs(if streams { &live } else { &media }, view))
   }
}

/// Timeline / Grid / Gallery switcher for media tabs.
pub fn render_media_view_tabs(base: &str, current: &str) -> Markup {
   let tabs: &[(&str, &str)] = &[
      ("timeline", "Timeline"),
      ("grid", "Grid"),
      ("gallery", "Gallery"),
   ];
   html! {
       ul class="tab media-view-tabs" {
           @for &(id, label) in tabs {
               li class=(if current == id { "tab-item active" } else { "tab-item" }) {
                   a href=(media_view_href(base, id)) { (label) }
               }
           }
       }
   }
}

/// Convert tab string to `TimelineKind`.
pub fn tab_to_kind(tab: &str) -> TimelineKind {
   match tab {
      "replies" | "with_replies" => TimelineKind::Replies,
      "reposts" => TimelineKind::Reposts,
      "articles" => TimelineKind::Articles,
      "media" => TimelineKind::Media,
      "search" => TimelineKind::Search,
      _ => TimelineKind::Tweets,
   }
}

/// Render list header (banner + name + tabs).
/// Moved here from routes/list.rs since it's presentation logic.
pub fn render_list_header(list: &List, active_tab: &str, config: &Config, proxy: bool) -> Markup {
   let path = format!("/i/lists/{}", list.id);
   let tweets_class = if active_tab == "tweets" {
      "tab-item active"
   } else {
      "tab-item"
   };
   let members_class = if active_tab == "members" {
      "tab-item active"
   } else {
      "tab-item"
   };

   html! {
       @if !list.banner.is_empty() {
           div class="timeline-banner" {
               a href=(formatters::get_pic_url(&list.banner, config.config.base64_media, proxy)) target="_blank" {
                   @let alt = header_alt(&list.name);
                   (gen_img(&list.banner, "", &alt, config, proxy))
               }
           }
       }

       div class="timeline-header" {
           "\"" (list.name) "\" by @" (list.username)

           div class="timeline-description" {
               (list.description)
           }
       }

       ul class="tab" {
           li class=(tweets_class) {
               a href=(&path) { "Tweets" }
           }
           li class=(members_class) {
               a href=(format!("{path}/members")) { "Members" }
           }
       }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::types::User;

   #[test]
   fn only_an_actual_continuation_gets_a_profile_pager() {
      let config = Config::for_tests();
      let fragment = |cursor| render_timeline(&[], &config, cursor, Some("/OpenAI")).into_string();
      for end in [None, Some(""), Some(" "), Some("0")] {
         assert!(!fragment(end).contains("show-more"));
      }
      // Filtering an entire page of replies must not discard its next cursor.
      let html = fragment(Some("A+/="));
      assert!(html.contains(r#"href="/OpenAI?cursor=A%2B%2F%3D""#));
   }

   #[test]
   fn a_pinned_post_is_marked_and_shown_once() {
      let post = |id, pinned| {
         Tweet {
            id,
            pinned,
            available: true,
            user: User {
               username: "owner".to_owned(),
               ..User::default()
            },
            ..Tweet::default()
         }
      };
      // X lists a pinned thread at its own date as well.
      let groups = [vec![post(7, true)], vec![post(9, false)], vec![
         post(7, false),
         post(8, false),
      ]];
      let pinned = groups.iter().flatten().find(|tweet| tweet.pinned);
      for (hide_pins, times) in [(false, 1), (true, 0)] {
         let prefs = Prefs {
            hide_pins,
            ..Prefs::default()
         };
         let html = render_timeline_with_pinned_and_prefs(
            &groups,
            &Config::for_tests(),
            None,
            Some("/owner/with_replies"),
            pinned,
            Some(&prefs),
            None,
         )
         .into_string();
         assert_eq!(html.matches("Pinned Tweet").count(), times);
         let card = |id| format!(r#"class="tweet-link" href="/owner/status/{id}"#);
         assert_eq!(html.matches(&card(7)).count(), times);
         assert!(html.contains(&card(8)) && html.contains(&card(9)));
      }
   }

   #[test]
   fn highlights_sort_and_pagination_stay_on_the_selected_feed() {
      let menu = PostsMenu {
         filter:        "highlights",
         sort:          "popular",
         show_articles: false,
      };
      let html = render_timeline_tabs(TimelineKind::Tweets, "Apple", &menu).into_string();
      assert!(html.contains("<summary><span>Highlights</span>"));
      assert!(html.contains(r#"href="/Apple/highlights">Most recent</a>"#));
      assert!(html.contains(r#"href="/Apple/highlights?sort=popular">Popular</a>"#));
      assert!(html.contains(r#"href="/Apple?sort=popular">All</a>"#));
      let base = posts_href("Apple", menu.filter, menu.sort);
      assert_eq!(
         formatters::cursor_url(&base, "more+"),
         "/Apple/highlights?sort=popular&cursor=more%2B"
      );
   }

   #[test]
   fn livestreams_keep_the_media_layout_and_their_own_pager() {
      let tabs =
         render_profile_media_tabs("owner", TimelineKind::Livestreams, "grid").into_string();
      assert!(tabs.contains(r#"href="/owner/media?view=grid">All media</a>"#));
      assert!(tabs.contains(r#"href="/owner/media?filter=live&amp;view=grid">Livestreams</a>"#));
      assert!(tabs.contains(r#"href="/owner/media?filter=live&amp;view=gallery">Gallery</a>"#));
      let base = media_view_href(&livestreams_href("owner"), "grid");
      assert_eq!(
         formatters::cursor_url(&base, "more+"),
         "/owner/media?filter=live&view=grid&cursor=more%2B"
      );
   }
}
