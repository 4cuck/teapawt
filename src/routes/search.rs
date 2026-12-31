use std::slice;

use axum::{
   Form,
   Router,
   extract::{
      Path,
      Query as AxumQuery,
      RawQuery,
      State,
   },
   http::header::CONTENT_TYPE,
   response::{
      Html,
      IntoResponse as _,
      Redirect,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;

use super::{
   admin_stats,
   helpers,
};
use crate::{
   AppState,
   config::Config,
   error::Result,
   passes::limits::Endpoint,
   types::{
      Prefs,
      Query,
      QueryKind,
      Tweet,
   },
   views::{
      layout,
      search as search_view,
   },
};

fn search_host(config: &Config) -> String {
   crate::utils::host::request_origin().map_or_else(
      || crate::utils::host::host_label(config.url_prefix()).to_owned(),
      |value| crate::utils::host::host_label(&value).to_owned(),
   )
}

/// Bing treats a search URL with no `meta name="description"` as an error.
fn search_description(query: &str, host: &str, kind: &str) -> String {
   let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
   let what = match kind {
      "users" => "people",
      "lists" => "lists",
      _ => "posts",
   };
   if query.is_empty() {
      return format!(
         "Search public {what} on {host}. Find posts, people, and media without an X account."
      );
   }
   let suffix = format!(" on {host}. Read matching public {what} without an X account.");
   let prefix = "Search results for ";
   let budget = 160usize.saturating_sub(prefix.chars().count() + suffix.chars().count());
   let mut quoted = format!("\"{query}\"");
   if quoted.chars().count() > budget.max(8) {
      let keep = budget.max(8).saturating_sub(1);
      quoted = format!("{}…", quoted.chars().take(keep).collect::<String>());
   }
   format!("{prefix}{quoted}{suffix}")
}

/// One card per original tweet. Latest search otherwise lists every retweet
/// of a viral post as its own row.
pub(crate) fn dedup_search_tweets(tweets: Vec<Tweet>) -> Vec<Tweet> {
   let mut order = Vec::new();
   let mut best = std::collections::HashMap::new();
   for tweet in tweets {
      let id = tweet.original_id();
      match best.get(&id) {
         None => {
            order.push(id);
            best.insert(id, tweet);
         },
         Some(existing) if existing.retweet.is_some() && tweet.retweet.is_none() => {
            best.insert(id, tweet);
         },
         _ => {},
      }
   }
   order
      .into_iter()
      .filter_map(|id| best.remove(&id))
      .collect()
}

#[derive(Debug, Default, Deserialize)]
pub struct SearchQuery {
   #[serde(rename = "q")]
   pub query:            Option<String>,
   #[serde(rename = "f")]
   pub filter:           Option<String>,
   pub cursor:           Option<String>,
   pub view:             Option<String>,
   // Filter parameters
   pub from:             Option<String>,
   pub since:            Option<String>,
   pub until:            Option<String>,
   pub min_faves:        Option<String>,
   // Filter toggles (f-media=on, e-replies=on, etc.)
   #[serde(rename = "f-media")]
   pub f_media:          Option<String>,
   #[serde(rename = "f-images")]
   pub f_images:         Option<String>,
   #[serde(rename = "f-videos")]
   pub f_videos:         Option<String>,
   #[serde(rename = "f-links")]
   pub f_links:          Option<String>,
   #[serde(rename = "f-news")]
   pub f_news:           Option<String>,
   #[serde(rename = "f-quote")]
   pub f_quote:          Option<String>,
   #[serde(rename = "f-verified")]
   pub f_verified:       Option<String>,
   #[serde(rename = "e-replies")]
   pub e_replies:        Option<String>,
   /// Hide retweets. The form posts `e-nativeretweets`; `e-retweets` is the
   /// older name and still accepted.
   #[serde(rename = "e-nativeretweets", alias = "e-retweets")]
   pub e_nativeretweets: Option<String>,
   #[serde(rename = "f-replies")]
   pub f_replies:        Option<String>,
   #[serde(rename = "f-spaces")]
   pub f_spaces:         Option<String>,
   #[serde(rename = "f-native_video")]
   pub f_native_video:   Option<String>,
   #[serde(rename = "f-nativeretweets")]
   pub f_nativeretweets: Option<String>,
   #[serde(rename = "e-media")]
   pub e_media:          Option<String>,
   #[serde(rename = "e-images")]
   pub e_images:         Option<String>,
   #[serde(rename = "e-videos")]
   pub e_videos:         Option<String>,
   #[serde(rename = "e-links")]
   pub e_links:          Option<String>,
   #[serde(rename = "e-news")]
   pub e_news:           Option<String>,
   #[serde(rename = "e-quote")]
   pub e_quote:          Option<String>,
   #[serde(rename = "e-spaces")]
   pub e_spaces:         Option<String>,
   #[serde(rename = "e-native_video")]
   pub e_native_video:   Option<String>,
   /// Comma-separated include filters for the API, such as `images,links`.
   pub filters:          Option<String>,
   /// Comma-separated exclude filters for the API, such as `replies`.
   pub exclude:          Option<String>,
   /// AJAX infinite-scroll request — return a timeline fragment, not a page.
   pub scroll:           Option<String>,
   /// Checkbox token. Stripped before the search runs.
   #[serde(rename = "cf-turnstile-response")]
   pub turnstile:        Option<String>,
}

impl SearchQuery {
   /// Convert URL parameters to `SearchFilters` for form rendering.
   pub fn to_filters(&self) -> search_view::SearchFilters {
      search_view::SearchFilters {
         media:                selected(&self.f_media),
         images:               selected(&self.f_images),
         videos:               selected(&self.f_videos),
         links:                selected(&self.f_links),
         news:                 selected(&self.f_news),
         quote:                selected(&self.f_quote),
         verified:             selected(&self.f_verified),
         retweets:             selected(&self.f_nativeretweets),
         replies:              selected(&self.f_replies),
         spaces:               selected(&self.f_spaces),
         native_video:         selected(&self.f_native_video),
         exclude_replies:      selected(&self.e_replies),
         exclude_retweets:     selected(&self.e_nativeretweets),
         exclude_media:        selected(&self.e_media),
         exclude_images:       selected(&self.e_images),
         exclude_videos:       selected(&self.e_videos),
         exclude_links:        selected(&self.e_links),
         exclude_news:         selected(&self.e_news),
         exclude_quote:        selected(&self.e_quote),
         exclude_spaces:       selected(&self.e_spaces),
         exclude_native_video: selected(&self.e_native_video),
         since:                self.since.clone().unwrap_or_default(),
         until:                self.until.clone().unwrap_or_default(),
         min_faves:            self.min_faves.clone().unwrap_or_default(),
      }
   }

   fn apply_filter_params(&self, filters: &mut Vec<String>, excludes: &mut Vec<String>) {
      // The panel's toggles, then the comma lists the API takes.
      let filter_toggles: &[(&Option<String>, &Option<String>, &str)] = &[
         (&self.f_media, &self.e_media, "media"),
         (&self.f_images, &self.e_images, "images"),
         (&self.f_videos, &self.e_videos, "videos"),
         (&self.f_links, &self.e_links, "links"),
         (&self.f_news, &self.e_news, "news"),
         (&self.f_quote, &self.e_quote, "quote"),
         (&self.f_replies, &self.e_replies, "replies"),
         (&self.f_spaces, &self.e_spaces, "spaces"),
         (&self.f_native_video, &self.e_native_video, "native_video"),
         (
            &self.f_nativeretweets,
            &self.e_nativeretweets,
            "nativeretweets",
         ),
      ];
      for &(include, exclude, name) in filter_toggles {
         if selected(include) {
            push_unique(filters, name);
         }
         if selected(exclude) {
            push_unique(excludes, name);
         }
      }
      if selected(&self.f_verified) {
         push_unique(filters, "verified");
      }
      push_filter_list(&self.filters, filters);
      push_filter_list(&self.exclude, excludes);
      // A name both included and excluded keeps only the exclude, whichever
      // of the toggles, the lists and the typed query each one came from. X
      // answers `filter:images -filter:images` with nothing.
      filters.retain(|name| !excludes.contains(name));
   }

   /// Convert URL parameters to `Query` struct.
   pub(crate) fn to_query(&self) -> Query {
      let raw_query = self.query.as_deref().unwrap_or("");

      // Determine query kind from 'f' parameter
      let kind = match self.filter.as_deref() {
         Some("replies") => QueryKind::Replies,
         Some("media") => QueryKind::Media,
         Some("users") => QueryKind::Users,
         Some("lists") => QueryKind::Lists,
         Some("top") => QueryKind::Top,
         _ => QueryKind::Posts,
      };

      // Parse the raw query text for inline filters
      let mut query = Query::parse(raw_query, kind);

      // Add from user if specified as parameter
      if let Some(ref from) = self.from {
         for user in from.split(',') {
            let user = user.trim();
            if !user.is_empty() && !query.from_user.contains(&user.to_owned()) {
               query.from_user.push(user.to_owned());
            }
         }
      }

      // Add date filters from parameters
      if let Some(ref since) = self.since
         && query.since.is_empty()
      {
         query.since.clone_from(since);
      }
      if let Some(ref until) = self.until
         && query.until.is_empty()
      {
         query.until.clone_from(until);
      }
      if let Some(ref min) = self.min_faves
         && query.min_likes.is_empty()
      {
         query.min_likes.clone_from(min);
      }

      self.apply_filter_params(&mut query.filters, &mut query.excludes);

      query
   }

   /// Build the post-search query string for the JSON and WebSocket APIs.
   ///
   /// `q` is passed through unchanged so X search operators (quoted phrases,
   /// `OR`, `-filter:retweets`, `min_replies:`, `since_id:`, `lang:`,
   /// `url:"..."`, etc.) are never parsed, reordered, or dropped. Any explicit
   /// filter query parameters are appended alongside it.
   pub(crate) fn api_query(&self) -> String {
      let mut parts = Vec::new();
      let raw = self.query.as_deref().unwrap_or("").trim();
      if !raw.is_empty() {
         parts.push(raw.to_owned());
      }

      if let Some(ref from) = self.from {
         let mut users = Vec::new();
         for user in from.split(',') {
            let user = user.trim();
            if !user.is_empty() && !users.iter().any(|existing: &String| existing == user) {
               users.push(user.to_owned());
            }
         }
         match users.as_slice() {
            [] => {},
            [one] => parts.push(format!("from:{one}")),
            many => {
               let clause = many
                  .iter()
                  .map(|user| format!("from:{user}"))
                  .collect::<Vec<_>>()
                  .join(" OR ");
               parts.push(format!("({clause})"));
            },
         }
      }

      let mut includes = Vec::new();
      let mut excludes = Vec::new();
      self.apply_filter_params(&mut includes, &mut excludes);
      for filter in &includes {
         parts.push(format!("filter:{filter}"));
      }
      for exclude in &excludes {
         parts.push(format!("-filter:{exclude}"));
      }
      if let Some(since) = self.since.as_deref().filter(|value| !value.is_empty()) {
         parts.push(format!("since:{since}"));
      }
      if let Some(until) = self.until.as_deref().filter(|value| !value.is_empty()) {
         parts.push(format!("until:{until}"));
      }
      if let Some(min) = self.min_faves.as_deref().filter(|value| !value.is_empty()) {
         parts.push(format!("min_faves:{min}"));
      }

      parts.join(" ")
   }

   /// Search string for `/{username}/search`.
   ///
   /// An empty box still shows that account's posts and retweets. Checking
   /// "exclude retweets" drops the forced `include:nativeretweets`. Other
   /// filter fields are applied on top of the same query.
   pub fn profile_api_query(&self, username: &str) -> String {
      let mut query = self.to_query();
      let exclude_retweets = query
         .excludes
         .iter()
         .any(|name| name == "nativeretweets" || name == "retweets");
      // `from:` typed in the box stays. The `from` parameter is a global-search
      // field; profile search is already scoped to the path username.
      let typed_from = Query::parse(self.query.as_deref().unwrap_or(""), query.kind).from_user;
      query.from_user.clear();
      query.excludes.retain(|name| name != "nativeretweets");

      let mut api = format!("from:{username}");
      if self.query.as_deref().unwrap_or("").is_empty() && !exclude_retweets {
         api.push_str(" include:nativeretweets");
      }
      for user in &typed_from {
         api.push_str(" from:");
         api.push_str(user);
      }
      let built = query.build();
      if !built.is_empty() {
         api.push(' ');
         api.push_str(&built);
      }
      api
   }
}

fn selected(value: &Option<String>) -> bool {
   value.as_deref().is_some_and(|value| {
      matches!(
         value.trim().to_ascii_lowercase().as_str(),
         "on" | "true" | "1" | "yes"
      )
   })
}

fn push_unique(list: &mut Vec<String>, name: &str) {
   if !list.iter().any(|item| item == name) {
      list.push(name.to_owned());
   }
}

/// Names from `filters=` / `exclude=`. Unknown names are left out; the API
/// rejects those before this runs.
fn push_filter_list(raw: &Option<String>, into: &mut Vec<String>) {
   let Some(raw) = raw else {
      return;
   };
   for name in raw.split(|ch: char| ch == ',' || ch.is_whitespace()) {
      let name = name.trim();
      if crate::types::VALID_FILTERS.contains(&name) {
         push_unique(into, name);
      }
   }
}

fn is_scroll_request(params: &SearchQuery) -> bool {
   params.scroll.as_deref() == Some("true")
}

fn push_field<'a>(
   fields: &mut Vec<(&'static str, &'a str)>,
   name: &'static str,
   value: Option<&'a String>,
) {
   if let Some(value) = value.map(String::as_str).filter(|value| !value.is_empty()) {
      fields.push((name, value));
   }
}

pub fn search_fields(params: &SearchQuery) -> Vec<(&'static str, &str)> {
   let mut fields = Vec::new();
   push_field(&mut fields, "q", params.query.as_ref());
   push_field(&mut fields, "f", params.filter.as_ref());
   push_field(&mut fields, "cursor", params.cursor.as_ref());
   push_field(&mut fields, "view", params.view.as_ref());
   push_field(&mut fields, "from", params.from.as_ref());
   push_field(&mut fields, "since", params.since.as_ref());
   push_field(&mut fields, "until", params.until.as_ref());
   push_field(&mut fields, "min_faves", params.min_faves.as_ref());
   push_field(&mut fields, "f-media", params.f_media.as_ref());
   push_field(&mut fields, "f-images", params.f_images.as_ref());
   push_field(&mut fields, "f-videos", params.f_videos.as_ref());
   push_field(&mut fields, "f-links", params.f_links.as_ref());
   push_field(&mut fields, "f-news", params.f_news.as_ref());
   push_field(&mut fields, "f-quote", params.f_quote.as_ref());
   push_field(&mut fields, "f-verified", params.f_verified.as_ref());
   push_field(&mut fields, "f-replies", params.f_replies.as_ref());
   push_field(&mut fields, "f-spaces", params.f_spaces.as_ref());
   push_field(
      &mut fields,
      "f-native_video",
      params.f_native_video.as_ref(),
   );
   push_field(
      &mut fields,
      "f-nativeretweets",
      params.f_nativeretweets.as_ref(),
   );
   push_field(&mut fields, "e-replies", params.e_replies.as_ref());
   push_field(&mut fields, "e-media", params.e_media.as_ref());
   push_field(&mut fields, "e-images", params.e_images.as_ref());
   push_field(&mut fields, "e-videos", params.e_videos.as_ref());
   push_field(&mut fields, "e-links", params.e_links.as_ref());
   push_field(&mut fields, "e-news", params.e_news.as_ref());
   push_field(&mut fields, "e-quote", params.e_quote.as_ref());
   push_field(&mut fields, "e-spaces", params.e_spaces.as_ref());
   push_field(
      &mut fields,
      "e-native_video",
      params.e_native_video.as_ref(),
   );
   push_field(
      &mut fields,
      "e-nativeretweets",
      params.e_nativeretweets.as_ref(),
   );
   push_field(&mut fields, "filters", params.filters.as_ref());
   push_field(&mut fields, "exclude", params.exclude.as_ref());
   fields
}

pub fn path_with(action: &str, fields: &[(&str, &str)]) -> String {
   if fields.is_empty() {
      return action.to_owned();
   }
   let query = fields
      .iter()
      .map(|(name, value)| {
         format!(
            "{name}={}",
            percent_encoding::utf8_percent_encode(value, percent_encoding::NON_ALPHANUMERIC)
         )
      })
      .collect::<Vec<_>>()
      .join("&");
   format!("{action}?{query}")
}

fn search_resume(fields: &[(&str, &str)]) -> String {
   path_with("/search", fields)
}

fn search_tab(params: &SearchQuery) -> &'static str {
   match params.filter.as_deref() {
      Some("users") => "users",
      Some("lists") => "lists",
      Some("top") => "top",
      Some("media") => "media",
      _ => "tweets",
   }
}

fn search_error(config: &Config, err: &crate::error::Error) -> Response {
   // One upstream call already ran. A refresh page would send that same
   // search to X again.
   helpers::api_error_titled(config, err, "Search Error")
}

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/search", get(search).post(search_submit))
      .route("/hashtag/{tag}", get(hashtag))
      .route("/opensearch", get(opensearch))
}

async fn search_submit(
   State(state): State<AppState>,
   jar: CookieJar,
   Form(params): Form<SearchQuery>,
) -> Result<Response> {
   search(State(state), jar, RawQuery(None), AxumQuery(params)).await
}

async fn search(
   State(state): State<AppState>,
   jar: CookieJar,
   RawQuery(raw_qs): RawQuery,
   AxumQuery(params): AxumQuery<SearchQuery>,
) -> Result<Response> {
   search_page(state, jar, raw_qs, params, Endpoint::Search).await
}

async fn search_page(
   state: AppState,
   jar: CookieJar,
   raw_qs: Option<String>,
   params: SearchQuery,
   endpoint: Endpoint,
) -> Result<Response> {
   // Strip empty query parameters (e.g. since=&until=&min_faves=) for clean URLs
   if let Some(ref qs) = raw_qs {
      let clean: Vec<&str> = qs
         .split('&')
         .filter(|pair| pair.split_once('=').is_none_or(|(_, val)| !val.is_empty()))
         .collect();
      if clean.len() < qs.split('&').count() {
         let url = if clean.is_empty() {
            "/search".to_owned()
         } else {
            format!("/search?{}", clean.join("&"))
         };
         return Ok(Redirect::to(&url).into_response());
      }
   }

   // Extract prefs from cookies
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let is_scroll = is_scroll_request(&params);

   let raw_q = params.query.clone().unwrap_or_default();

   // Redirect comma-separated usernames to multi-user timeline
   if raw_q.contains(',')
      && raw_q.split(',').all(|segment| {
         let trimmed = segment.trim();
         !trimmed.is_empty()
            && trimmed
               .chars()
               .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '@')
      })
   {
      let cleaned = raw_q
         .split(',')
         .map(|segment| segment.trim().trim_start_matches('@'))
         .collect::<Vec<_>>()
         .join(",");
      return Ok(Redirect::to(&format!("/{cleaned}")).into_response());
   }

   let active_tab = search_tab(&params);
   let free_suspended_tab = matches!(active_tab, "users" | "lists")
      && matches!(
         state.api.request_methods().send_as(),
         crate::api::methods::SendAs::Android | crate::api::methods::SendAs::AndroidSearch
      );
   let media_view = if active_tab == "media" {
      prefs.resolved_media_view(params.view.as_deref())
   } else {
      ""
   };

   // Handle empty query - show search UI without calling API
   if raw_q.is_empty() && params.from.is_none() {
      let access = state.search_gate.access(None);
      match access.mode {
         crate::config::SearchGateMode::AdminOnly if !state.passes.is_admin_request(&jar) => {
            return Ok(super::search_gate::maintenance(&state, &prefs, "/search"));
         },
         crate::config::SearchGateMode::PassOnly
            if !free_suspended_tab && !state.passes.admits(&jar) =>
         {
            return Ok(super::search_gate::pass_required(&state, &prefs, "/search"));
         },
         crate::config::SearchGateMode::BrowserMaintenance
            if !free_suspended_tab
               && !access.maintenance_public_search
               && !crate::api::budget::has_search_pass() =>
         {
            return Ok(super::search_gate::paid_maintenance(
               &state, &prefs, "/search",
            ));
         },
         _ => {},
      }
      let filters = params.to_filters();
      let content = match active_tab {
         "users" => {
            search_view::render_user_search_results(
               &raw_q,
               &[],
               &state.config,
               None,
               None,
               Some(&prefs),
            )
         },
         "lists" => {
            search_view::render_list_search_results(
               &raw_q,
               &[],
               &state.config,
               None,
               None,
               prefs.proxy_media,
            )
         },
         _ => {
            let empty_tweets = Vec::new();
            search_view::render_search_results_with_prefs(
               &raw_q,
               &empty_tweets,
               &state.config,
               None,
               Some(&prefs),
               Some(&filters),
               None,
               active_tab,
               media_view,
            )
         },
      };
      // Nothing has been searched for yet, so say what a search will show.
      // A Search Pass holder searches live and is not told otherwise.
      // Users and lists tabs run live on suspended Android accounts.
      let content = search_view::with_notice(
         content,
         (!free_suspended_tab
            && access.degraded_for(crate::api::budget::has_search_pass()))
         .then_some(search_view::SearchNotice::FreeSearch),
      );
      let description = search_description("", &search_host(&state.config), active_tab);
      let markup = layout::PageLayout::new(&state.config, "Search", content)
         .description(&description)
         .prefs(&prefs)
         .render();
      return Ok(Html(markup.into_string()).into_response());
   }

   let fields = search_fields(&params);
   let resume = search_resume(&fields);
   let source = if free_suspended_tab {
      // Users and Lists search run exclusively on suspended view accounts via
      // Android SearchTimelineQuery, so free visitors stay open except during
      // explicit AdminOnly maintenance.
      let access = state.search_gate.access(None);
      if access.mode == crate::config::SearchGateMode::AdminOnly
         && !state.passes.is_admin_request(&jar)
      {
         return Ok(super::search_gate::maintenance(&state, &prefs, &resume));
      }
      crate::search_gate::SearchSource::Live
   } else {
      match super::search_gate::admit(
         &state,
         &jar,
         &prefs,
         params.turnstile.as_deref(),
         super::search_gate::Prompt {
            endpoint,
            resume: &resume,
            action: "/search",
            fields: &fields,
         },
      )
      .await
      {
         Ok(source) => source,
         Err(response) => return Ok(response),
      }
   };

   if active_tab == "lists" {
      let search_result =
         helpers::get_cached_search_lists(&state, source, &raw_q, params.cursor.as_deref()).await;

      match search_result {
         Ok(helpers::SearchPage {
            page: result,
            notice,
         }) => {
            let empty = result.content.is_empty();
            let cursor = result.bottom.as_deref();
            let newer_url = params.cursor.is_some().then(|| {
               format!(
                  "/search?q={}&f=lists",
                  percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
               )
            });
            let content = search_view::render_list_search_results(
               &raw_q,
               &result.content,
               &state.config,
               cursor,
               newer_url.as_deref(),
               prefs.proxy_media,
            );
            let notice = notice.map(|n| n.for_browser(crate::api::budget::has_search_pass()));
            let content = search_view::with_notice(content, notice);
            let title = format!("Search ({raw_q}) | Lists");
            let canonical = format!(
               "https://x.com/search?q={}&src=typed_query&f=lists",
               percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
            );
            let referer = format!(
               "/search?q={}&f=lists",
               percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
            );
            if is_scroll {
               return Ok(admin_stats::search_result(
                  Html(content.into_string()).into_response(),
                  empty,
               ));
            }
            let description = search_description(&raw_q, &search_host(&state.config), "lists");
            let markup = layout::PageLayout::new(&state.config, &title, content)
               .description(&description)
               .prefs(&prefs)
               .canonical(&canonical)
               .referer(&referer)
               .render();
            Ok(admin_stats::search_result(
               Html(markup.into_string()).into_response(),
               empty,
            ))
         },
         Err(err) => Ok(search_error(&state.config, &err)),
      }
   } else if active_tab == "users" {
      let search_result =
         helpers::get_cached_search_users(&state, source, &raw_q, params.cursor.as_deref()).await;

      match search_result {
         Ok(helpers::SearchPage {
            page: result,
            notice,
         }) => {
            let empty = result.content.is_empty();
            for user in &result.content {
               helpers::remember_user_id(&state, user);
            }
            let cursor = result.bottom.as_deref();

            let newer_url = params.cursor.is_some().then(|| {
               format!(
                  "/search?q={}&f=users",
                  percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
               )
            });
            let content = search_view::render_user_search_results(
               &raw_q,
               &result.content,
               &state.config,
               cursor,
               newer_url.as_deref(),
               Some(&prefs),
            );
            let notice = notice.map(|n| n.for_browser(crate::api::budget::has_search_pass()));
            let content = search_view::with_notice(content, notice);
            let title = format!("Search ({raw_q}) | Users");
            let canonical = format!(
               "https://x.com/search?q={}&src=typed_query",
               percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
            );
            let referer = format!(
               "/search?q={}&f=users",
               percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
            );
            if is_scroll {
               return Ok(admin_stats::search_result(
                  Html(content.into_string()).into_response(),
                  empty,
               ));
            }
            let description = search_description(&raw_q, &search_host(&state.config), "users");
            let markup = layout::PageLayout::new(&state.config, &title, content)
               .description(&description)
               .prefs(&prefs)
               .canonical(&canonical)
               .referer(&referer)
               .render();
            Ok(admin_stats::search_result(
               Html(markup.into_string()).into_response(),
               empty,
            ))
         },
         Err(err) => Ok(search_error(&state.config, &err)),
      }
   } else {
      // Tweet search
      let query = params.to_query();
      let api_query = query.build();
      let product = match query.kind {
         QueryKind::Top => "Top",
         QueryKind::Media => "Media",
         _ => "Latest",
      };

      let search_result = helpers::get_cached_search(
         &state,
         source,
         &api_query,
         params.cursor.as_deref(),
         product,
      )
      .await;

      match search_result {
         Ok(helpers::SearchPage {
            page: timeline,
            notice,
         }) => {
            let mut tweets = dedup_search_tweets(timeline.content.into_iter().flatten().collect());
            // X's Media product occasionally mixes in plain-text posts. They
            // are useful in timeline mode, but become blank masonry cells in
            // grid/gallery (especially with compactGallery enabled).
            if active_tab == "media" && matches!(media_view, "grid" | "gallery") {
               tweets.retain(Tweet::has_gallery_media);
            }
            let empty = tweets.is_empty();
            if notice.is_none() {
               helpers::enrich_tweet_groups(&state, slice::from_mut(&mut tweets)).await;
            }
            helpers::remember_tweets(&state, &tweets);
            let cursor = timeline.bottom.as_deref();

            // Display the original user query, not the API query
            let display_query = if query.has_filters() {
               &api_query
            } else {
               &raw_q
            };

            let filters = params.to_filters();
            let newer_url = params.cursor.is_some().then(|| {
               let mut url = format!(
                  "/search?q={}&f={active_tab}",
                  percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
               );
               if active_tab == "media" && !media_view.is_empty() && media_view != "timeline" {
                  url.push_str("&view=");
                  url.push_str(media_view);
               }
               url
            });
            let content = search_view::render_search_results_with_prefs(
               display_query,
               &tweets,
               &state.config,
               cursor,
               Some(&prefs),
               Some(&filters),
               newer_url.as_deref(),
               active_tab,
               media_view,
            );
            let notice = notice.map(|n| n.for_browser(crate::api::budget::has_search_pass()));
            let content = search_view::with_notice(content, notice);
            let title = format!("Search ({raw_q})");
            let canonical = format!(
               "https://x.com/search?f=live&q={}&src=typed_query",
               percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
            );
            let rss_url = format!(
               "/search/rss?f=tweets&q={}",
               percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
            );
            let referer = format!(
               "/search?q={}",
               percent_encoding::utf8_percent_encode(&raw_q, percent_encoding::NON_ALPHANUMERIC)
            );
            if is_scroll {
               return Ok(admin_stats::search_result(
                  Html(content.into_string()).into_response(),
                  empty,
               ));
            }
            let description = search_description(&raw_q, &search_host(&state.config), "posts");
            let markup = layout::PageLayout::new(&state.config, &title, content)
               .description(&description)
               .prefs(&prefs)
               .rss(&rss_url)
               .canonical(&canonical)
               .referer(&referer)
               .render();
            Ok(admin_stats::search_result(
               Html(markup.into_string()).into_response(),
               empty,
            ))
         },
         Err(err) => Ok(search_error(&state.config, &err)),
      }
   }
}

async fn hashtag(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(tag): Path<String>,
   AxumQuery(query): AxumQuery<SearchQuery>,
) -> Result<Response> {
   // Search for the hashtag
   let hashtag_query = format!("#{tag}");

   search_page(
      state,
      jar,
      None,
      SearchQuery {
         query: Some(hashtag_query),
         filter: query.filter,
         cursor: query.cursor,
         view: query.view,
         scroll: query.scroll,
         ..Default::default()
      },
      Endpoint::Hashtag,
   )
   .await
}

async fn opensearch(State(state): State<AppState>) -> Response {
   let origin = crate::utils::host::current_origin(state.config.url_prefix());
   let host = crate::utils::host::request_origin().map_or_else(
      || state.config.server.hostname.clone(),
      |value| crate::utils::host::host_label(&value).to_owned(),
   );
   let xml = format!(
      r#"<?xml version="1.0" encoding="UTF-8"?>
<OpenSearchDescription xmlns="http://a9.com/-/spec/opensearch/1.1/">
  <ShortName>{}</ShortName>
  <Description>Twitter search via {}</Description>
  <InputEncoding>UTF-8</InputEncoding>
  <Url type="text/html" template="{origin}/search?q={{searchTerms}}"/>
</OpenSearchDescription>"#,
      state.config.server.title, host,
   );

   (
      [(CONTENT_TYPE, "application/opensearchdescription+xml")],
      xml,
   )
      .into_response()
}

#[cfg(test)]
mod tests {
   use super::{
      SearchQuery,
      path_with,
      search_fields,
   };

   #[test]
   fn empty_profile_search_includes_retweets() {
      let query = SearchQuery::default();
      assert_eq!(
         query.profile_api_query("alice"),
         "from:alice include:nativeretweets"
      );
   }

   #[test]
   fn typed_profile_search_does_not_force_retweets() {
      let query = SearchQuery {
         query: Some("candy".to_owned()),
         ..SearchQuery::default()
      };
      assert_eq!(query.profile_api_query("alice"), "from:alice candy");
   }

   #[test]
   fn exclude_retweets_stays_on_for_a_profile_search() {
      let query = SearchQuery {
         e_nativeretweets: Some("on".to_owned()),
         filter: Some("tweets".to_owned()),
         query: Some("candy".to_owned()),
         ..SearchQuery::default()
      };
      let filters = query.to_filters();
      assert!(filters.exclude_retweets);
      let api = query.profile_api_query("alice");
      assert_eq!(api, "from:alice candy");
      assert!(!api.contains("include:nativeretweets"));

      let fields = search_fields(&query);
      let page = path_with("/alice/search", &fields);
      assert!(page.contains("e-nativeretweets=on"), "{page}");
      assert!(page.contains("q=candy"), "{page}");
      assert!(page.contains("f=tweets"), "{page}");
   }

   #[test]
   fn other_profile_filters_keep_the_default_retweets() {
      let query = SearchQuery {
         since: Some("2024-01-01".to_owned()),
         f_images: Some("on".to_owned()),
         ..SearchQuery::default()
      };
      let api = query.profile_api_query("alice");
      assert!(api.contains("include:nativeretweets"), "{api}");
      assert!(api.contains("filter:images"), "{api}");
      assert!(api.contains("since:2024-01-01"), "{api}");
      let filters = query.to_filters();
      assert!(filters.images);
      assert_eq!(filters.since, "2024-01-01");
      assert!(!filters.exclude_retweets);
   }

   #[test]
   fn exclude_retweets_drops_the_default_profile_include() {
      let query = SearchQuery {
         e_nativeretweets: Some("on".to_owned()),
         f_media: Some("on".to_owned()),
         e_replies: Some("on".to_owned()),
         since: Some("2024-01-01".to_owned()),
         ..SearchQuery::default()
      };
      let api = query.profile_api_query("alice");
      assert!(api.starts_with("from:alice "), "{api}");
      assert!(!api.contains("include:nativeretweets"), "{api}");
      assert!(api.contains("filter:media"), "{api}");
      assert!(api.contains("-filter:replies"), "{api}");
      assert!(api.contains("since:2024-01-01"), "{api}");
      let filters = query.to_filters();
      assert!(filters.exclude_retweets);
      assert!(filters.media);
      assert!(filters.exclude_replies);
      assert_eq!(filters.since, "2024-01-01");
   }

   #[test]
   fn panel_and_api_filters_reach_the_query() {
      let query = SearchQuery {
         f_spaces: Some("true".to_owned()),
         e_media: Some("1".to_owned()),
         f_nativeretweets: Some("yes".to_owned()),
         e_nativeretweets: Some("on".to_owned()),
         filters: Some("images, links".to_owned()),
         exclude: Some("replies, not-a-filter".to_owned()),
         ..SearchQuery::default()
      };
      let parsed = query.to_query();
      assert!(parsed.filters.iter().any(|name| name == "spaces"));
      assert!(parsed.filters.iter().any(|name| name == "images"));
      assert!(parsed.filters.iter().any(|name| name == "links"));
      assert!(parsed.excludes.iter().any(|name| name == "media"));
      assert!(parsed.excludes.iter().any(|name| name == "replies"));
      assert!(parsed.excludes.iter().any(|name| name == "nativeretweets"));
      assert!(!parsed.filters.iter().any(|name| name == "nativeretweets"));
      let api = parsed.build();
      assert!(api.contains("filter:spaces"), "{api}");
      assert!(api.contains("-filter:media"), "{api}");
      assert!(api.contains("-filter:replies"), "{api}");
      assert!(!api.contains("not-a-filter"), "{api}");
      let filters = query.to_filters();
      assert!(filters.spaces);
      assert!(filters.exclude_media);
      assert!(filters.exclude_retweets);
      assert!(filters.retweets);
   }

   #[test]
   fn an_exclude_wins_wherever_the_include_came_from() {
      for query in [
         // Both comma lists.
         SearchQuery {
            filters: Some("images,links".to_owned()),
            exclude: Some("images".to_owned()),
            ..SearchQuery::default()
         },
         // A toggle against a list.
         SearchQuery {
            f_images: Some("on".to_owned()),
            f_links: Some("on".to_owned()),
            exclude: Some("images".to_owned()),
            ..SearchQuery::default()
         },
         // Typed into the box against a toggle.
         SearchQuery {
            query: Some("cats filter:images filter:links".to_owned()),
            e_images: Some("on".to_owned()),
            ..SearchQuery::default()
         },
      ] {
         let parsed = query.to_query();
         assert_eq!(parsed.filters, ["links"]);
         assert_eq!(parsed.excludes, ["images"]);
         let api = parsed.build();
         assert!(api.contains("filter:links"), "{api}");
         assert!(api.contains("-filter:images"), "{api}");
         assert_eq!(api.matches("filter:images").count(), 1, "{api}");
      }
   }

   #[test]
   fn legacy_retweet_param_is_the_same_switch() {
      let mut value = serde_json::Map::new();
      for key in [
         "q",
         "f",
         "cursor",
         "view",
         "from",
         "since",
         "until",
         "min_faves",
         "f-media",
         "f-images",
         "f-videos",
         "f-links",
         "f-news",
         "f-quote",
         "f-verified",
         "e-replies",
         "scroll",
         "cf-turnstile-response",
      ] {
         value.insert(key.to_owned(), serde_json::Value::Null);
      }
      value.insert("e-retweets".to_owned(), serde_json::json!("on"));
      let parsed: SearchQuery =
         serde_json::from_value(serde_json::Value::Object(value)).expect("alias");
      assert_eq!(parsed.e_nativeretweets.as_deref(), Some("on"));
      assert!(parsed.to_filters().exclude_retweets);
      assert_eq!(parsed.profile_api_query("alice"), "from:alice");
   }
}
