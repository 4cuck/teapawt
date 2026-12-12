use maud::{
   Markup,
   html,
};

use super::timeline::{
   render_media_view_tabs,
   render_timeline_with_view,
};
use crate::{
   config::Config,
   types::{
      List,
      Prefs,
      Tweets,
      User,
   },
   utils::formatters,
   views::{
      renderutils::icon,
      user_list::render_user,
   },
};

/// Visible page heading. Bing flags a crawled URL that has no `<h1>`.
fn search_heading(query: &str) -> String {
   let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
   if query.is_empty() {
      return "Search".to_owned();
   }
   let heading = format!("Search: {query}");
   if heading.chars().count() <= 140 {
      heading
   } else {
      format!("{}…", heading.chars().take(139).collect::<String>())
   }
}

/// Search pagination URL. The Twitter cursor is opaque and must be encoded —
/// raw `+` / `=` in the query string get treated as form syntax and break
/// paging.
fn search_page_url(query: &str, tab: &str, cursor: Option<&str>, view: &str) -> String {
   let mut url = format!("/search?q={}&f={tab}", formatters::url_encode(query));
   if tab == "media" && !view.is_empty() && view != "timeline" {
      url.push_str("&view=");
      url.push_str(view);
   }
   if let Some(cursor) = cursor {
      url.push_str("&cursor=");
      url.push_str(&formatters::url_encode(cursor));
   }
   url
}

fn search_tab_url(query: &str, tab: &str, view: &str) -> String {
   search_page_url(query, tab, None, view)
}

/// Render the landing page. Always renders the same markup regardless of
/// whether the visitor is signed in, so CDN/Cloudflare caching never serves a
/// logged-in or logged-out variant to the wrong visitor.
pub fn render_search_page(
   notice: Option<Markup>,
   extra: Option<Markup>,
   paid_search_only: bool,
) -> Markup {
   html! {
       section class="landing-page" aria-labelledby="landing-title" {
           @if let Some(notice) = notice {
               (notice)
           }
           div class="landing-copy" {
               span class="landing-kicker" { "Private by default" }
               h1 id="landing-title" { "Find what people are talking about." }
               @if paid_search_only {
                   p { "Browse public profiles and posts without ads, tracking, or an account. Search requires a Search Pass." }
               } @else {
                   p { "Search public posts without ads, tracking, or an account." }
               }
           }
           div class="landing-search" {
               form method="get" action="/search" autocomplete="off" role="search" {
                   input type="hidden" name="f" value="tweets";
                   label for="home-search" class="sr-only" { "Search public posts" }
                   span class="icon-search landing-search-icon" aria-hidden="true" {}
                   input id="home-search" type="text" name="q" autofocus=""
                       placeholder=(if paid_search_only { "Search posts (Search Pass required)" } else { "Search posts, people, or topics" })
                       dir="auto";
                   button type="submit" { "Search" }
               }
               @if paid_search_only {
                   p class="landing-hint" {
                       "Search requires a "
                       a href="/search-pass" { "Search Pass" }
                       " · "
                       a href="/search-pass/login" { "Log in" }
                   }
               } @else {
                   p class="landing-hint" { "Try a phrase, @username, or #topic" }
               }
           }
           @if let Some(extra) = extra {
               (extra)
           }
       }
   }
}

/// Render search results page with prefs support.
#[expect(
   clippy::too_many_arguments,
   reason = "search page has many orthogonal display options"
)]
pub fn render_search_results_with_prefs(
   query: &str,
   tweets: &Tweets,
   config: &Config,
   cursor: Option<&str>,
   prefs: Option<&Prefs>,
   filters: Option<&SearchFilters>,
   newer_url: Option<&str>,
   active_tab: &str,
   view: &str,
) -> Markup {
   let groups: Vec<Tweets> = tweets.iter().cloned().map(|tweet| vec![tweet]).collect();
   let base_url = search_tab_url(query, active_tab, view);
   let container_class = if active_tab == "media" && view == "gallery" {
      "timeline-container search-results media-only"
   } else {
      "timeline-container search-results"
   };
   let defaults = Prefs::default();
   let prefs = prefs.unwrap_or(&defaults);
   let media_view = if active_tab == "media" { view } else { "" };

   html! {
       div class=(container_class) {
           div class="timeline-header" {
               h1 class="search-heading" { (search_heading(query)) }
               (render_search_panel_with_action(query, filters, "/search", active_tab, view))
           }

           (render_search_tabs(query, active_tab, view))

           @if active_tab == "media" {
               (render_media_view_tabs(&search_tab_url(query, "media", ""), view))
           }

           (render_timeline_with_view(
               &groups,
               config,
               cursor,
               Some(&base_url),
               prefs,
               newer_url,
               media_view,
               "X returned no posts for this search.",
           ))
       }
   }
}

/// Render user search results page.
pub fn render_user_search_results(
   query: &str,
   users: &[User],
   config: &Config,
   cursor: Option<&str>,
   newer_url: Option<&str>,
   prefs: Option<&Prefs>,
) -> Markup {
   html! {
       div class="timeline-container search-results" {
           div class="timeline-header" {
               h1 class="search-heading" { (search_heading(query)) }
               form method="get" action="/search" class="search-field user-search-field" autocomplete="off" {
                   input type="hidden" name="f" value="users";
                   div class="pref-group pref-input pref-inline" {
                       input type="text" name="q" value=(query) placeholder="Enter username...";
                   }
                   button type="submit" { span class="icon-search" {} }
               }
           }

           (render_search_tabs(query, "users", ""))

           div class="timeline" {
               @if let Some(url) = newer_url {
                   div class="timeline-item show-more" {
                       a href=(url) { "Load newest" }
                   }
               }

               @if users.is_empty() {
                   div class="timeline-header" {
                       h2 class="timeline-none" { "No items found" }
                   }
               } @else {
                   @for user in users {
                       (render_user(user, config, prefs))
                   }

                   @if let Some(cur) = cursor {
                       div class="show-more" {
                           a href=(search_page_url(query, "users", Some(cur), "")) {
                               "Load more"
                           }
                       }
                   } @else {
                       div class="timeline-footer" {
                           h2 class="timeline-end" { "No more items" }
                       }
                   }
               }
           }
       }
   }
}

/// Render list search results.
pub fn render_list_search_results(
   query: &str,
   lists: &[List],
   config: &Config,
   cursor: Option<&str>,
   newer_url: Option<&str>,
   proxy: bool,
) -> Markup {
   html! {
       div class="timeline-container search-results" {
           div class="timeline-header" {
               h1 class="search-heading" { (search_heading(query)) }
               form method="get" action="/search" class="search-field user-search-field" autocomplete="off" {
                   input type="hidden" name="f" value="lists";
                   div class="pref-group pref-input pref-inline" {
                       input type="text" name="q" value=(query) placeholder="Search lists...";
                   }
                   button type="submit" { span class="icon-search" {} }
               }
           }

           (render_search_tabs(query, "lists", ""))

           div class="timeline" {
               @if let Some(url) = newer_url {
                   div class="timeline-item show-more" {
                       a href=(url) { "Load newest" }
                   }
               }

               @if lists.is_empty() {
                   div class="timeline-header" {
                       h2 class="timeline-none" { "No items found" }
                   }
               } @else {
                   @for list in lists {
                       (render_list_hit(list, config, proxy))
                   }

                   @if let Some(cur) = cursor {
                       div class="show-more" {
                           a href=(search_page_url(query, "lists", Some(cur), "")) {
                               "Load more"
                           }
                       }
                   } @else {
                       div class="timeline-footer" {
                           h2 class="timeline-end" { "No more items" }
                       }
                   }
               }
           }
       }
   }
}

fn render_list_hit(list: &List, config: &Config, proxy: bool) -> Markup {
   let href = format!("/i/lists/{}", list.id);
   let members = if list.members_text.is_empty() {
      match list.members {
         1 => "1 member".to_owned(),
         count => format!("{count} members"),
      }
   } else {
      list.members_text.clone()
   };
   let color = list_icon_color(&list.id);
   html! {
       div class="timeline-item list-hit" {
           a class="tweet-link" href=(&href) {}
           a class="list-thumb" href=(&href) {
               @if list.cover.is_empty() {
                   span class="list-thumb-icon" style=(format!("background:{color}")) {
                       svg viewBox="0 0 24 24" aria-hidden="true" {
                           path d="M4 6.5h16M4 12h16M4 17.5h10" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" {}
                       }
                   }
               } @else {
                   img src=(formatters::get_pic_url(&list.cover, config.config.base64_media, proxy)) alt=(crate::views::renderutils::alt_text(&list.name, "List cover")) loading="lazy";
               }
           }
           div class="list-hit-copy" {
               div class="list-hit-title" {
                   a href=(&href) { (list.name) }
                   span class="list-hit-members" { " · " (members) }
               }
               @if !list.followers.is_empty() || !list.pictures.is_empty() {
                   div class="list-hit-sub" {
                       @if !list.pictures.is_empty() {
                           span class="list-hit-faces" {
                               @for picture in &list.pictures {
                                   img src=(formatters::get_pic_url(picture, config.config.base64_media, proxy)) alt=(crate::views::renderutils::alt_text(&list.name, "List member")) loading="lazy";
                               }
                           }
                       }
                       span class="list-hit-followers" { (list.followers) }
                   }
               }
           }
       }
   }
}

/// Stable color for lists that have no image of their own.
fn list_icon_color(id: &str) -> &'static str {
   const COLORS: &[&str] = &[
      "#8e8e93", "#ff9f0a", "#ffd60a", "#bf5af2", "#64d2ff", "#ff375f", "#30d158", "#5e5ce6",
   ];
   let mut hash = 0_usize;
   for byte in id.bytes() {
      hash = hash.wrapping_mul(33).wrapping_add(byte as usize);
   }
   COLORS[hash % COLORS.len()]
}

/// Render search tabs (Top / Latest / Media / Users / Lists).
fn render_search_tabs(query: &str, active: &str, view: &str) -> Markup {
   let tabs: &[(&str, &str, String)] = &[
      ("top", "Top", search_tab_url(query, "top", "")),
      ("tweets", "Latest", search_tab_url(query, "tweets", "")),
      ("media", "Media", search_tab_url(query, "media", view)),
      ("users", "Users", search_tab_url(query, "users", "")),
      ("lists", "Lists", search_tab_url(query, "lists", "")),
   ];
   html! {
       ul class="tab" {
           @for &(id, label, ref href) in tabs {
               li class=(if active == id { "tab-item active" } else { "tab-item" }) {
                   a href=(href) { (label) }
               }
           }
       }
   }
}

/// Search filter state for form rendering.
#[derive(Default)]
#[expect(
   clippy::struct_excessive_bools,
   reason = "mirrors HTML form checkboxes"
)]
#[expect(
   clippy::module_name_repetitions,
   reason = "SearchFilters is the canonical name"
)]
pub struct SearchFilters {
   pub media:                bool,
   pub images:               bool,
   pub videos:               bool,
   pub links:                bool,
   pub news:                 bool,
   pub quote:                bool,
   pub verified:             bool,
   pub retweets:             bool,
   pub replies:              bool,
   pub spaces:               bool,
   pub native_video:         bool,
   pub exclude_replies:      bool,
   pub exclude_retweets:     bool,
   pub exclude_media:        bool,
   pub exclude_images:       bool,
   pub exclude_videos:       bool,
   pub exclude_links:        bool,
   pub exclude_news:         bool,
   pub exclude_quote:        bool,
   pub exclude_spaces:       bool,
   pub exclude_native_video: bool,
   pub since:                String,
   pub until:                String,
   pub min_faves:            String,
}

impl SearchFilters {
   const fn is_panel_open(&self) -> bool {
      self.media
         || self.images
         || self.videos
         || self.links
         || self.news
         || self.quote
         || self.verified
         || self.retweets
         || self.replies
         || self.spaces
         || self.native_video
         || self.exclude_replies
         || self.exclude_retweets
         || self.exclude_media
         || self.exclude_images
         || self.exclude_videos
         || self.exclude_links
         || self.exclude_news
         || self.exclude_quote
         || self.exclude_spaces
         || self.exclude_native_video
         || !self.since.is_empty()
         || !self.until.is_empty()
         || !self.min_faves.is_empty()
   }
}

/// Render search panel with advanced filters.
/// `action` controls the form action URL (default "/search", or
/// "/{user}/search" for profile search).
pub fn render_search_panel_with_action(
   query: &str,
   filters: Option<&SearchFilters>,
   action: &str,
   active_tab: &str,
   view: &str,
) -> Markup {
   let default_filters = SearchFilters::default();
   let filt = filters.unwrap_or(&default_filters);
   let is_open = filt.is_panel_open();
   let filter_kind = if active_tab.is_empty() {
      "tweets"
   } else {
      active_tab
   };

   html! {
       form method="get" action=(action) class="search-field" autocomplete="off" {
           input type="hidden" name="f" value=(filter_kind);
           @if filter_kind == "media" && !view.is_empty() && view != "timeline" {
               input type="hidden" name="view" value=(view);
           }
           div class="pref-group pref-input pref-inline" {
               label for="search-query" class="sr-only" { "Search" }
               input id="search-query" type="text" name="q" value=(query) placeholder="Enter search...";
           }
           button type="submit" aria-label="Search" { span class="icon-search" {} }

           input id="search-panel-toggle" type="checkbox" checked[is_open];
           label for="search-panel-toggle" {
               (icon("down", "", "", "", ""))
           }

           div class="search-panel" {
               div class="search-filter-groups" {
                   @for prefix in &["filter", "exclude"] {
                       fieldset class="search-filter-group" {
                           legend { (if *prefix == "filter" { "Include" } else { "Exclude" }) }
                           p { (if *prefix == "filter" { "Only show posts containing:" } else { "Hide posts containing:" }) }
                           div class="search-toggles" {
                               @let pfx = &prefix[..1];
                               @let include = *prefix == "filter";
                               (gen_search_checkbox(
                                  &format!("{pfx}-nativeretweets"),
                                  "Retweets",
                                  if include { filt.retweets } else { filt.exclude_retweets },
                               ))
                               (gen_search_checkbox(&format!("{pfx}-media"), "Media", if include { filt.media } else { filt.exclude_media }))
                               (gen_search_checkbox(&format!("{pfx}-videos"), "Videos", if include { filt.videos } else { filt.exclude_videos }))
                               (gen_search_checkbox(&format!("{pfx}-news"), "News", if include { filt.news } else { filt.exclude_news }))
                               (gen_search_checkbox(&format!("{pfx}-native_video"), "Native videos", if include { filt.native_video } else { filt.exclude_native_video }))
                               (gen_search_checkbox(&format!("{pfx}-replies"), "Replies", if include { filt.replies } else { filt.exclude_replies }))
                               (gen_search_checkbox(&format!("{pfx}-links"), "Links", if include { filt.links } else { filt.exclude_links }))
                               (gen_search_checkbox(&format!("{pfx}-images"), "Images", if include { filt.images } else { filt.exclude_images }))
                               (gen_search_checkbox(&format!("{pfx}-quote"), "Quotes", if include { filt.quote } else { filt.exclude_quote }))
                               (gen_search_checkbox(&format!("{pfx}-spaces"), "Spaces", if include { filt.spaces } else { filt.exclude_spaces }))
                               @if include {
                                   (gen_search_checkbox("f-verified", "Verified", filt.verified))
                               }
                           }
                       }
                   }
               }

               div class="search-row" {
                   div {
                       span class="search-title" { "Time range" }
                       div class="date-range" {
                           span class="date-input" {
                               label for="search-since" class="sr-only" { "Since date" }
                               input id="search-since" type="date" name="since" value=(filt.since);
                               span class="icon-container" { span class="icon-calendar" {} }
                           }
                           span class="search-title" { "-" }
                           span class="date-input" {
                               label for="search-until" class="sr-only" { "Until date" }
                               input id="search-until" type="date" name="until" value=(filt.until);
                               span class="icon-container" { span class="icon-calendar" {} }
                           }
                       }
                   }
                   div {
                       span class="search-title" { "Minimum likes" }
                       div class="pref-group pref-input" {
                           label for="search-min-faves" class="sr-only" { "Minimum likes" }
                           input id="search-min-faves" type="number" name="min_faves" value=(filt.min_faves) placeholder="Number...";
                       }
                   }
               }
           }
       }
   }
}

/// Notice for visitors who do not meet the active maintenance policy.
pub fn render_search_maintenance(paid_only: bool) -> Markup {
   html! {
       section class="turnstile-panel search-paywall" aria-labelledby="search-maint-title" {
           span class="search-paywall-eyebrow" { "Maintenance mode" }
           @if paid_only {
               h1 id="search-maint-title" { "Public search is paused during maintenance" }
               p {
                   "An active "
                   a href="/search-pass" { "Search Pass" }
                   " is required for browser search. Pass holders still complete Turnstile every 10 minutes."
               }
           } @else {
               h1 id="search-maint-title" { "Search is temporarily in maintenance mode" }
               p {
                   "Search (posts, users, lists, hashtags, profile search, quote search, search RSS, "
                   "and /api/search) is temporarily paused for everyone except administrators while "
                   "upstream issues are being investigated."
               }
           }
           p {
               "Browsing public profiles, timelines, lists, and individual posts — plus non-search "
               a href="/api" { "/api" }
               " endpoints for Search Pass holders — remains available."
           }
           div class="search-paywall-actions" {
               a class="search-paywall-btn is-primary" href="/" { "Back to home" }
               a class="search-paywall-btn" href="/search-pass/login" {
                   (if paid_only { "Log in with Search Pass" } else { "Admin log in" })
               }
           }
       }
   }
}

/// Notice shown on search routes when free search is disabled and the visitor
/// does not hold an active Search Pass.
pub fn render_search_pass_required(price: &str) -> Markup {
   html! {
       section class="turnstile-panel search-paywall" aria-labelledby="search-paywall-title" {
           span class="search-paywall-eyebrow" { "Search Pass required" }
           h1 id="search-paywall-title" { "Search is available to Search Pass subscribers only" }
           p {
               "Public free search has been discontinued. Browsing public profiles, timelines, "
               "and individual posts remains free, while search (posts, users, lists, hashtags, "
               "profile search, quote search, and search RSS) requires an active "
               a href="/search-pass" { "Search Pass" }
               " (" (price) " a month)."
           }
           p {
               "Unlike other Nitter instances—most of which do not offer working search at all—"
               "full search here calls X's authenticated search endpoint directly. Keeping that "
               "endpoint functional requires continuously purchasing and replacing X accounts, "
               "email addresses, and proxy infrastructure."
           }
           p {
               "X's increasingly aggressive anti-bot systems demand substantial ongoing "
               "engineering and operational work to keep accounts usable. Open public search also "
               "attracted abusive and illegal queries that repeatedly triggered waves of account "
               "suspensions. Absorbing both the financial cost and the maintenance labor for "
               "unpaid public traffic is no longer sustainable."
           }
           p {
               "All search accounts have been consolidated into the dedicated Search Pass pool "
               "so paying subscribers get reliable search, search RSS feeds, and full "
               a href="/api" { "JSON API" }
               " access."
           }
           div class="search-paywall-actions" {
               a class="search-paywall-btn is-primary" href="/search-pass" {
                   "Get a Search Pass (" (price) "/month)"
               }
               a class="search-paywall-btn" href="/search-pass/login" { "Log in" }
           }
           p class="turnstile-pass" {
               "Already donated before? "
               a href="/contact" { "Contact us" }
               " with your receipt to request a Search Pass."
           }
       }
   }
}

/// Checkbox Turnstile shown before a search is sent to X.
pub fn render_turnstile_prompt(
   site_key: &str,
   action: &str,
   fields: &[(&str, &str)],
   minutes: i64,
   turnstile_action: Option<&str>,
   failed: bool,
) -> Markup {
   html! {
       div class="turnstile-panel" {
           h1 { "Confirm this search" }
           @if failed {
               p class="turnstile-error" { "That check did not go through. Press the checkbox and try again." }
           } @else {
               p { "Press the checkbox, then continue. It lasts " (minutes) " minutes." }
           }
           form method="post" action=(action) autocomplete="off" {
               @for (name, value) in fields {
                   input type="hidden" name=(name) value=(value);
               }
               div class="cf-turnstile" data-sitekey=(site_key) data-action=[turnstile_action] data-appearance="always" data-theme="auto" {}
               button type="submit" { "Continue" }
           }
           noscript {
               p { "This search needs the checkbox. Turn JavaScript on for this page." }
           }
           p class="turnstile-pass" {
               @if turnstile_action.is_some() {
                   "A Search Pass does not skip this check during maintenance."
                   @if minutes == 5 {
                       " "
                       a href="/search-pass/login" { "Sign in with a Search Pass" }
                       " for a 10-minute check instead of 5 minutes."
                   }
               } @else {
                   "A " a href="/search-pass" { "search pass" } " skips this check, on search, search RSS, and the API. An API key from the pass page does too. "
                   a href="/search-pass/login" { "Log in" } " if you have one."
               }
           }
           script src="https://challenges.cloudflare.com/turnstile/v0/api.js" async defer {}
       }
   }
}

/// Generate a search checkbox.
fn gen_search_checkbox(name: &str, label: &str, checked: bool) -> Markup {
   let id = format!("search-{name}");
   html! {
       label class="pref-group checkbox-container" for=(id) {
           (label)
           input id=(id) type="checkbox" name=(name) value="on" checked[checked];
           span class="checkbox" {}
       }
   }
}

#[cfg(test)]
mod tests {
   use super::{
      SearchFilters,
      render_search_panel_with_action,
   };

   fn checkbox_is_checked(html: &str, name: &str) -> bool {
      let needle = format!("name=\"{name}\"");
      let Some(pos) = html.find(&needle) else {
         return false;
      };
      let tag_start = html[..pos].rfind("<input").unwrap_or(pos);
      let tag_end = html[pos..].find('>').map_or(html.len(), |end| pos + end);
      html[tag_start..=tag_end].contains("checked")
   }

   #[test]
   fn exclude_retweets_checkbox_stays_checked() {
      let filters = SearchFilters {
         exclude_retweets: true,
         ..SearchFilters::default()
      };
      let html =
         render_search_panel_with_action("candy", Some(&filters), "/alice/search", "tweets", "")
            .into_string();
      assert!(
         checkbox_is_checked(&html, "e-nativeretweets"),
         "exclude retweets was reset: {html}"
      );
      assert!(
         !checkbox_is_checked(&html, "f-nativeretweets"),
         "include retweets was turned on"
      );
      assert!(html.contains(r#"name="e-replies""#));
   }

   #[test]
   fn exclude_retweets_checkbox_starts_clear() {
      let html =
         render_search_panel_with_action("", None, "/alice/search", "tweets", "").into_string();
      assert!(!checkbox_is_checked(&html, "e-nativeretweets"));
   }
}
