use maud::{
   Markup,
   PreEscaped,
   html,
};

use super::timeline::{
   PostsMenu,
   livestreams_href,
   posts_href,
   render_timeline_tabs,
   render_timeline_with_pinned_and_prefs,
   tab_to_kind,
};
use crate::{
   config::Config,
   types::{
      GalleryPhoto,
      Prefs,
      Profile,
      TimelineKind,
      UNKNOWN_COUNT,
      User,
   },
   utils::{
      country::{
         display_name as country_display_name,
         flag as country_flag,
      },
      formatters,
   },
   views::renderutils::{
      gen_img,
      get_avatar_class,
      header_alt,
      icon,
      link_user,
      parse_location,
      person_label,
      profile_picture_alt,
      render_bio_html,
      short_link,
      verified_icon,
   },
};

/// Render a user profile page with prefs support (for bidi).
pub fn render_profile_with_prefs(
   profile: &Profile,
   config: &Config,
   tab: &str,
   prefs: Option<&Prefs>,
   newer_url: Option<&str>,
   menu: &PostsMenu<'_>,
) -> Markup {
   let groups = &profile.tweets.content;
   let cursor = profile.tweets.bottom.as_deref();
   let base_url = format!("/{}", profile.user.username);
   let timeline_kind = tab_to_kind(tab);

   // Only show pinned tweet on the main Tweets tab
   let pinned = if tab.is_empty() || tab == "tweets" {
      profile.pinned.as_ref()
   } else {
      None
   };

   let hide_banner = prefs.is_some_and(|pref| pref.hide_banner);
   let sticky = prefs.is_some_and(|pref| pref.sticky_profile);
   let profile_tab_class = if sticky {
      "profile-tab sticky"
   } else {
      "profile-tab"
   };

   html! {
       div class="profile-tabs" {
           // Left sidebar with profile card and photo rail
           div class=(profile_tab_class) {
               div class="profile-header" {
                   @if !hide_banner {
                       div class="profile-banner" {
                           (render_banner(&profile.user, config, prefs.is_some_and(|pref| pref.proxy_media)))
                       }
                   }
                   (render_user_card(&profile.user, config, prefs))
               }

               // Photo rail positioned on the left side
               @if !profile.photo_rail.is_empty() {
                   (render_photo_rail(&profile.photo_rail, &profile.user, config, prefs.is_some_and(|pref| pref.proxy_media)))
               }
           }

           // Check for suspended or protected account
           @if profile.user.suspended {
               div class="timeline-container" {
                   div class="timeline-header" {
                       h2 { "@" (profile.user.username) " is suspended" }
                       p { "X has suspended this account, so its posts are not available here." }
                   }
               }
           } @else if profile.user.protected {
               div class="timeline-container" {
                   div class="timeline-header timeline-protected" {
                       h2 { "@" (profile.user.username) " is protected" }
                       p { "Only followers this account has approved can see its posts." }
                   }
               }
           } @else {
               // Timeline container - main content area
               div class="timeline-container" {
                   (render_timeline_tabs(timeline_kind, &profile.user.username, menu))
                   (render_timeline_with_pinned_and_prefs(groups, config, cursor, Some(&base_url), pinned, prefs, newer_url))
               }
           }
       }
   }
}

/// Render the full profile wrapper (banner + sidebar + photo rail) with custom
/// timeline content. Used by sub-tab routes (`with_replies`, media, search)
/// that fetch their own timeline data but need the same profile chrome as the
/// main Tweets tab.
pub fn render_profile_page(
   user: &User,
   photo_rail: &[GalleryPhoto],
   config: &Config,
   prefs: &Prefs,
   tab: TimelineKind,
   timeline_content: &Markup,
   view: &str,
   menu: &PostsMenu<'_>,
) -> Markup {
   let hide_banner = prefs.hide_banner;
   let sticky = prefs.sticky_profile;
   let is_gallery = tab.is_media() && view == "gallery";
   let tabs_class = if is_gallery {
      "profile-tabs media-only"
   } else {
      "profile-tabs"
   };
   let container_class = if is_gallery {
      "timeline-container media-only"
   } else {
      "timeline-container"
   };
   let profile_tab_class = if sticky {
      "profile-tab sticky"
   } else {
      "profile-tab"
   };

   html! {
       div class=(tabs_class) {
           @if !is_gallery {
               div class=(profile_tab_class) {
                   div class="profile-header" {
                       @if !hide_banner {
                           div class="profile-banner" {
                               (render_banner(user, config, prefs.proxy_media))
                           }
                       }
                       (render_user_card(user, config, Some(prefs)))
                   }

                   @if !photo_rail.is_empty() {
                       (render_photo_rail(photo_rail, user, config, prefs.proxy_media))
                   }
               }
           }

           div class=(container_class) {
               @if !is_gallery {
                   (render_timeline_tabs(tab, &user.username, menu))
               }
               (timeline_content)
           }
       }
   }
}

/// Which side of an account's follow graph a page lists.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FollowList {
   Followers,
   Following,
}

impl FollowList {
   /// The path segment under `/{username}/`, which is also X's.
   #[must_use]
   pub const fn path(self) -> &'static str {
      match self {
         Self::Followers => "followers",
         Self::Following => "following",
      }
   }

   #[must_use]
   pub fn title(self, username: &str) -> String {
      match self {
         Self::Followers => format!("People following @{username}"),
         Self::Following => format!("People followed by @{username}"),
      }
   }
}

/// The profile header beside a list of accounts: who follows this one, or who
/// it follows. `list` is the page of accounts, or the notice shown in place
/// of one.
pub fn render_follow_page(
   user: &User,
   config: &Config,
   prefs: &Prefs,
   open: FollowList,
   list: &Markup,
) -> Markup {
   let profile_tab_class = if prefs.sticky_profile {
      "profile-tab sticky"
   } else {
      "profile-tab"
   };
   let tab_class = |tab: FollowList| {
      if tab == open {
         "tab-item active"
      } else {
         "tab-item"
      }
   };

   html! {
       div class="profile-tabs" {
           div class=(profile_tab_class) {
               div class="profile-header" {
                   @if !prefs.hide_banner {
                       div class="profile-banner" {
                           (render_banner(user, config, prefs.proxy_media))
                       }
                   }
                   (render_user_card(user, config, Some(prefs)))
               }
           }

           div class="timeline-container" {
               ul class="tab" {
                   @for tab in [FollowList::Followers, FollowList::Following] {
                       li class=(tab_class(tab)) {
                           a rel="nofollow" href=(format!("/{}/{}", user.username, tab.path())) {
                               @if tab == FollowList::Followers { "Followers" } @else { "Following" }
                           }
                       }
                   }
               }
               (list)
           }
       }
   }
}

/// Render a single profile stat. With `href` the stat opens the page behind
/// the number, as Following and Followers do.
fn render_stat(num: i64, class: &str, text: &str, href: Option<&str>) -> Markup {
   let display_text = if text.is_empty() {
      // Capitalize class name
      let mut chars = class.chars();
      chars.next().map_or_else(String::new, |ch| {
         format!("{}{}", ch.to_uppercase(), chars.as_str())
      })
   } else {
      text.to_owned()
   };
   let stat = html! {
       span class="profile-stat-header" { (display_text) }
       span class="profile-stat-num" title=(formatters::format_with_commas(num)) {
           (compact_profile_stat(num))
       }
   };

   html! {
       li class=(class) {
           @if let Some(href) = href {
               // Every profile carries these two links, so a crawler is
               // asked not to walk them.
               a class="profile-stat-link" rel="nofollow" href=(href) { (stat) }
           } @else {
               (stat)
           }
       }
   }
}

/// Abbreviate a stat so the sidebar columns stay aligned. The exact figure
/// stays reachable through the element's title.
fn compact_profile_stat(num: i64) -> String {
   #[expect(
      clippy::cast_precision_loss,
      reason = "display only, and the abbreviation rounds anyway"
   )]
   let value = num.unsigned_abs() as f64;
   let (scaled, suffix) = if value >= 1_000_000_000.0 {
      (value / 1_000_000_000.0, "B")
   } else if value >= 1_000_000.0 {
      (value / 1_000_000.0, "M")
   } else if value >= 1_000.0 {
      (value / 1_000.0, "K")
   } else {
      return num.to_string();
   };
   let precision = usize::from(scaled < 100.0);
   let compact = format!("{scaled:.precision$}")
      .trim_end_matches('0')
      .trim_end_matches('.')
      .to_owned();
   format!("{}{compact}{suffix}", if num < 0 { "-" } else { "" })
}

/// X's "About this account" panel, collapsed behind the country it reports.
fn render_account_context(user: &User) -> Markup {
   if user.account_based_in.is_empty() && user.connection_source.is_empty() {
      return Markup::default();
   }

   let country = country_display_name(&user.account_based_in);

   html! {
       details class="account-context-trigger" {
           summary class="account-signal" title="Show X-reported account information" {
               @if let Some(flag) = country_flag(country) {
                   span class="account-signal-flag" role="img" aria-label=(country) { (flag) }
               } @else {
                   span class="icon-location" role="img"
                        aria-label=(if country.is_empty() { "Account information" } else { country }) {}
               }
               span class="sr-only" { "Account based in" }
               @if user.location_accurate == Some(false) {
                   span class="account-signal-warning"
                        title="X says this location may be affected by a proxy or VPN" { "!" }
               }
           }
           section class="account-context" aria-label="About this account" {
               div class="account-context-header" {
                   div { h3 { "About this account" } }
                   span class="account-context-mark" aria-hidden="true" { "i" }
               }
               dl {
                   @if !user.account_based_in.is_empty() {
                       div class="account-context-row" {
                           dt { "Account based in" }
                           dd { (country) }
                       }
                   }
                   @if !user.connection_source.is_empty() {
                       div class="account-context-row" {
                           dt { "Connected via" }
                           dd { (user.connection_source) }
                       }
                   }
               }
               @if user.location_accurate == Some(false) {
                   p class="account-context-warning" {
                       span aria-hidden="true" { "!" }
                       " X says this location may be affected by a proxy or VPN."
                   }
               }
               p class="account-context-note" {
                   "Account-level information from X, not a live location or the device used "
                   "for a specific post."
               }
           }
       }
   }
}

/// Render user card.
fn render_user_card(user: &User, config: &Config, prefs: Option<&Prefs>) -> Markup {
   let avatar_class = get_avatar_class(prefs);

   // Use _400x400 suffix for avatar, unless it's a gif and autoplay is on.
   // get_user_pic strips any existing size suffix (_normal, _400x400, etc.)
   // and inserts the new one.
   let autoplay_gifs = prefs.is_none_or(|pref| pref.autoplay_gifs);
   let avatar_pic = if user.user_pic.is_empty() {
      String::new()
   } else if autoplay_gifs && user.user_pic.ends_with("gif") {
      formatters::get_user_pic(&user.user_pic, "")
   } else {
      formatters::get_user_pic(&user.user_pic, "_400x400")
   };

   let proxy = prefs.is_some_and(|pref| pref.proxy_media);
   let orig_avatar_url = formatters::get_pic_url(&user.user_pic, config.config.base64_media, proxy);

   let bio_html = render_bio_html(&user.bio, config);

   html! {
       div class="profile-card" {
           a class="profile-card-avatar" href=(orig_avatar_url) target="_blank" {
               @let alt = profile_picture_alt(user);
               (gen_img(&avatar_pic, avatar_class, &alt, config, proxy))
           }

           div class="profile-card-identity" {
               h1 class="profile-card-heading" {
                   (link_user(user, "profile-card-fullname"))
                   " "
                   (verified_icon(user))
               }
               (link_user(user, "profile-card-username"))
               (render_account_context(user))
           }

           div class="profile-card-extra" {
               @if !user.bio.is_empty() {
                   div class="profile-bio" {
                       p dir="auto" { (PreEscaped(&bio_html)) }
                   }
               }

               @if !user.location.is_empty() {
                   div class="profile-location" {
                       span { (icon("location", "", "", "", "")) }
                       " "
                       @let (place, url) = parse_location(&user.location);
                       @let display_place = if place.chars().count() > 40 {
                           format!("{}…", place.chars().take(40).collect::<String>())
                       } else {
                           place.clone()
                       };
                       @if !url.is_empty() {
                           a href=(url) title=(place) { (display_place) }
                       } @else if place.contains("://") {
                           a href=(place) title=(place) { (display_place) }
                       } @else {
                           span title=(place) { (display_place) }
                       }
                   }
               }

               @if !user.website.is_empty() {
                   div class="profile-website" {
                       span {
                           @let url = formatters::replace_urls(&user.website, config);
                           (icon("link", "", "", "", ""))
                           " "
                           a rel="me" href=(url) { (short_link(&url)) }
                       }
                   }
               }

               @if let Some(join_date) = user.join_date {
                   @let full_date = {
                       let hour_24 = join_date.hour();
                       let (hour_12, period) = match hour_24 {
                           0 => (12_u8, "AM"),
                           1..=11 => (hour_24, "AM"),
                           12 => (12, "PM"),
                           _ => (hour_24 - 12, "PM"),
                       };
                       let date_part = join_date.format(time::macros::format_description!("[day padding:none] [month repr:short] [year]")).unwrap_or_default();
                       format!("{hour_12}:{:02} {period} - {date_part}", join_date.minute())
                   };
                   @let short_date = formatters::format_join_date(join_date);
                   div class="profile-joindate" {
                       span title=(full_date) {
                           (icon("calendar", &short_date, "", "", ""))
                       }
                   }
               }

               div class="profile-card-extra-links" {
                   ul class="profile-statlist" {
                       (render_stat(user.tweets, "posts", "Tweets", None))
                       (render_stat(user.following, "following", "", Some(&format!("/{}/following", user.username))))
                       (render_stat(user.followers, "followers", "", Some(&format!("/{}/followers", user.username))))
                       // Not on the record X gives its Android app.
                       @if user.likes != UNKNOWN_COUNT {
                           (render_stat(user.likes, "likes", "", None))
                       }
                   }
                   // Neither feed can be inferred from the regular post or media count.
                   @if !user.protected && !user.suspended {
                       nav class="profile-feeds" aria-label="Profile feeds" {
                           a rel="nofollow" href=(posts_href(&user.username, "highlights", "recent")) {
                               span class="icon-pin" aria-hidden="true" {} "Highlights"
                           }
                           a rel="nofollow" href=(livestreams_href(&user.username)) {
                               span class="icon-play" aria-hidden="true" {} "Livestreams"
                           }
                       }
                   }
               }
           }
       }
   }
}

/// Render banner.
fn render_banner(user: &User, config: &Config, proxy: bool) -> Markup {
   let banner = &user.banner;
   if banner.is_empty() {
      html! { a {} }
   } else if banner.starts_with('#') {
      html! { a style=(format!("background-color: {banner}")) {} }
   } else {
      let alt = header_alt(&person_label(user));
      html! {
          a href=(formatters::get_pic_url(banner, config.config.base64_media, proxy)) target="_blank" {
              (gen_img(banner, "", &alt, config, proxy))
          }
      }
   }
}

/// Render photo rail showing recent media.
fn render_photo_rail(photos: &[GalleryPhoto], user: &User, config: &Config, proxy: bool) -> Markup {
   // Not on the record X gives its Android app.
   let badge = html! {
       @if user.media != UNKNOWN_COUNT {
           span class="photo-rail-media-badge" title=(formatters::format_with_commas(user.media)) {
               (compact_profile_stat(user.media))
           }
       }
   };

   html! {
       div class="photo-rail-card" {
           div class="photo-rail-header" {
               a href=(format!("/{}/media", user.username)) {
                   span class="photo-rail-icon-wrap" {
                       span class="icon-picture photo-rail-media-icon" aria-hidden="true" {}
                       (badge)
                   }
                   span class="photo-rail-media-label" { "Media" }
               }
           }

           // Mobile toggle
           input id="photo-rail-grid-toggle" type="checkbox";
           label for="photo-rail-grid-toggle" class="photo-rail-header-mobile" {
               div class="photo-rail-header-mobile-inner" {
                   span class="photo-rail-icon-wrap" {
                       span class="icon-picture photo-rail-media-icon" aria-hidden="true" {}
                       (badge)
                   }
                   span { "Media" }
               }
               (icon("down", "", "", "", ""))
           }

           div class="photo-rail-grid" {
               @for photo in photos.iter().take(15) {
                   @let photo_suffix = if photo.url.contains("format") || photo.url.contains("placeholder") { "" } else { ":thumb" };
                   a href=(format!("/{}/status/{}#m", user.username, photo.tweet_id)) {
                       @let alt = {
                           let who = person_label(user);
                           if who.is_empty() { "Photo".to_owned() } else { format!("Photo by {who}") }
                       };
                       (gen_img(&format!("{}{}", photo.url, photo_suffix), "", &alt, config, proxy))
                   }
               }
           }
       }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn sample_user() -> User {
      User {
         id: "11348282".to_owned(),
         username: "nasa".to_owned(),
         fullname: "NASA".to_owned(),
         followers: 90_000_000,
         following: 160,
         ..User::default()
      }
   }

   #[test]
   fn empty_profiles_link_to_highlights_and_livestreams_without_a_count() {
      let config = Config::for_tests();
      let mut profile = Profile {
         user: User {
            username: "Apple".to_owned(),
            ..User::default()
         },
         ..Profile::default()
      };
      let menu = PostsMenu {
         filter:        "all",
         sort:          "recent",
         show_articles: false,
      };
      let render = |profile: &Profile| {
         render_profile_with_prefs(profile, &config, "tweets", None, None, &menu).into_string()
      };
      for known in [false, true] {
         profile.user.has_highlights = known;
         let page = render(&profile);
         assert!(page.contains(r#"href="/Apple/highlights">Highlights</a>"#));
         assert!(page.contains(r#"href="/Apple/media?filter=live""#));
         assert!(page.contains("No items found"));
      }
      profile.user.protected = true;
      assert!(!render(&profile).contains("profile-feeds"));
      profile.user.protected = false;
      profile.user.suspended = true;
      assert!(!render(&profile).contains("profile-feeds"));
   }

   #[test]
   fn the_follow_counts_open_their_lists() {
      let config = Config::for_tests();
      let card = render_user_card(&sample_user(), &config, None).into_string();
      assert!(
         card.contains(
            r#"<li class="following"><a class="profile-stat-link" rel="nofollow" href="/nasa/following">"#
         ),
         "{card}"
      );
      assert!(card.contains(
         r#"<li class="followers"><a class="profile-stat-link" rel="nofollow" href="/nasa/followers">"#
      ));
      // Posts and likes have no page behind them.
      assert!(
         card.contains(r#"<li class="posts"><span class="profile-stat-header">Tweets</span>"#)
      );
      assert!(card.contains(r#"<li class="likes"><span class="profile-stat-header">Likes</span>"#));
   }

   #[test]
   fn a_follow_page_marks_the_list_it_shows() {
      let config = Config::for_tests();
      let prefs = Prefs::with_defaults(&config);
      let list = html! { div class="timeline" { "accounts" } };

      let followers = render_follow_page(
         &sample_user(),
         &config,
         &prefs,
         FollowList::Followers,
         &list,
      )
      .into_string();
      assert!(followers.contains(
         r#"<li class="tab-item active"><a rel="nofollow" href="/nasa/followers">Followers</a></li>"#
      ));
      assert!(followers.contains(
         r#"<li class="tab-item"><a rel="nofollow" href="/nasa/following">Following</a></li>"#
      ));
      assert!(followers.contains(r#"<div class="timeline">accounts</div>"#));
      assert!(followers.contains("profile-card"));

      let following = render_follow_page(
         &sample_user(),
         &config,
         &prefs,
         FollowList::Following,
         &list,
      )
      .into_string();
      assert!(following.contains(
         r#"<li class="tab-item active"><a rel="nofollow" href="/nasa/following">Following</a></li>"#
      ));
   }

   #[test]
   fn a_follow_list_is_named_for_its_account() {
      assert_eq!(FollowList::Followers.path(), "followers");
      assert_eq!(FollowList::Following.path(), "following");
      assert_eq!(
         FollowList::Followers.title("nasa"),
         "People following @nasa"
      );
      assert_eq!(
         FollowList::Following.title("nasa"),
         "People followed by @nasa"
      );
   }
}
