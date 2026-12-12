use std::{
   str::FromStr,
   sync::LazyLock,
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
      HeaderValue,
      StatusCode,
      Uri,
      header,
   },
   response::{
      Html,
      IntoResponse as _,
      Json,
      Redirect,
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

use super::helpers::{
   self,
   get_cached_translation,
   get_cached_tweet,
};
use crate::{
   AppState,
   config::Config,
   error::{
      Error,
      Result,
   },
   store::{
      FIRST_PAGE_FOR,
      GoodFor,
      keys as store_keys,
   },
   types::{
      Conversation,
      Prefs,
      Tweet,
   },
   utils::formatters::format_relative_time,
   views::{
      embed as embed_view,
      embed::ActivityId,
      layout::{
         strip_html,
         theme_stylesheet,
      },
   },
};

#[derive(Debug, Deserialize)]
pub struct OEmbedQuery {
   pub text:     Option<String>,
   pub author:   Option<String>,
   pub status:   Option<String>,
   pub provider: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct StandardOEmbedQuery {
   pub url:      String,
   #[serde(default)]
   pub maxwidth: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct LegacyEmbedQuery {
   pub id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct EmbedQuery {
   /// The theme to draw the embed in, by the name it has in Preferences.
   pub theme: Option<String>,
}

pub fn router() -> Router<AppState> {
   Router::new()
        .route("/{username}/status/{id}/embed", get(tweet_embed))
        .route("/i/videos/tweet/{id}", get(video_embed))
        // Legacy embed URL support (Twitter's old embed format)
        .route("/embed/Tweet.html", get(legacy_embed_redirect))
        // ActivityPub endpoint for Discord multi-image support
        .route("/users/{username}/statuses/{status}", get(activity_pub_status))
        // Discord turns the Mastodon-looking discovery URL above into this
        // API request. The discovery URL itself is not the JSON endpoint.
        .route("/api/v1/statuses/{status}", get(mastodon_status))
        // oEmbed endpoints
        .route("/owoembed", get(oembed))
        .route("/oembed", get(oembed_standard))
}

/// Redirect legacy `/embed/Tweet.html?id=XXX` to `/i/status/XXX/embed`.
async fn legacy_embed_redirect(Query(query): Query<LegacyEmbedQuery>) -> Response {
   query.id.map_or_else(
      || Redirect::to("/").into_response(),
      |id| Redirect::to(&format!("/i/status/{id}/embed")).into_response(),
   )
}

/// The policy an embed page is sent with: the site's, except that any site
/// may frame it. Without it the browser refuses to show the page in the
/// frame `widgets.js` or an `<iframe>` puts it in.
static FRAMEABLE: LazyLock<Option<HeaderValue>> =
   LazyLock::new(|| HeaderValue::from_str(&helpers::content_security_policy("*")).ok());

/// A page made to be shown inside another site's frame.
fn framed(status: StatusCode, markup: Markup) -> Response {
   let mut response = (status, Html(markup.into_string())).into_response();
   if let Some(policy) = FRAMEABLE.as_ref() {
      response
         .headers_mut()
         .insert(header::CONTENT_SECURITY_POLICY, policy.clone());
   }
   response
}

/// The reader's preferences, with the theme the framing page asked for.
///
/// A frame on another site is sent without this site's cookies, so there the
/// address is the only place a theme can come from.
fn embed_prefs(jar: &CookieJar, config: &Config, theme: Option<&str>) -> Prefs {
   let mut prefs = Prefs::from_cookies(jar, config);
   if let Some(theme) = theme.map(str::trim).filter(|theme| known_theme(theme)) {
      theme.clone_into(&mut prefs.theme);
   }
   prefs
}

/// Whether `theme` can be a theme's name: the built-in one, or one a
/// stylesheet could exist for.
fn known_theme(theme: &str) -> bool {
   theme.eq_ignore_ascii_case("teapot") || theme_stylesheet(theme).is_some()
}

/// The frame's answer when the post cannot be shown. The site's own error
/// page forbids framing, so in a frame it would be an empty box.
fn embed_error(config: &Config, prefs: &Prefs, err: &Error, link: &str) -> Response {
   let (status, _, message) = err.presentation();
   if status.is_server_error() {
      tracing::error!(error = ?err, "embed failed");
   }
   let mut response = framed(
      status,
      embed_view::render_error_embed(config, prefs, message, link),
   );
   err.set_response_headers(&mut response);
   response
}

/// What a frame says while the anti-DDoS check is up for its visitor.
const CHECK_NOTICE: &str = "This site is asking its visitors to pass a quick check right now, and \
                            that cannot be done from inside another page. Open the post to pass \
                            the check and read it.";

/// The page on this site of the post an embed page shows. `None` when `path`
/// is not an embed page.
pub(super) fn embedded_post(path: &str) -> Option<String> {
   let is_post_id =
      |id: &str| (1..=19).contains(&id.len()) && id.bytes().all(|byte| byte.is_ascii_digit());
   if let Some(id) = path.strip_prefix("/i/videos/tweet/") {
      return is_post_id(id).then(|| format!("/i/status/{id}"));
   }
   let post = path.strip_suffix("/embed")?;
   let (username, id) = post.strip_prefix('/')?.split_once("/status/")?;
   (!username.is_empty() && !username.contains('/') && is_post_id(id)).then(|| post.to_owned())
}

/// What an embed answers while the anti-DDoS check is up for its visitor.
///
/// The check's own page refuses to be framed, and could not be passed from
/// inside another site's frame if it were shown: the pass is a cookie, which
/// a browser does not send from a frame there. So the frame says where the
/// post can be read, and the check is met on that page.
pub(super) fn held_for_check(config: &Config, jar: &CookieJar, uri: &Uri, post: &str) -> Response {
   let theme = Query::<EmbedQuery>::try_from_uri(uri)
      .ok()
      .and_then(|query| query.0.theme);
   let prefs = embed_prefs(jar, config, theme.as_deref());
   framed(
      StatusCode::TOO_MANY_REQUESTS,
      embed_view::render_error_embed(config, &prefs, CHECK_NOTICE, post),
   )
}

/// Tweet embed endpoint: the post as a card for another site's frame, with
/// the OG meta tags Discord and other link previews read.
async fn tweet_embed(
   State(state): State<AppState>,
   jar: CookieJar,
   Path((username, id)): Path<(String, String)>,
   Query(query): Query<EmbedQuery>,
   headers: HeaderMap,
) -> Response {
   let prefs = embed_prefs(&jar, &state.config, query.theme.as_deref());
   let tweet = match get_cached_tweet(&state, &id).await {
      Ok(tweet) => tweet,
      Err(err) => {
         return embed_error(
            &state.config,
            &prefs,
            &err,
            &format!("/{username}/status/{id}"),
         );
      },
   };

   let discord_activity = headers
      .get(header::USER_AGENT)
      .and_then(|value| value.to_str().ok())
      .is_some_and(|user_agent| user_agent.contains("Discordbot"));
   let mut response = framed(
      StatusCode::OK,
      embed_view::render_tweet_embed(&tweet, &state.config, discord_activity, &prefs),
   );
   if discord_activity {
      super::import::no_store(response.headers_mut());
   }
   response
}

/// Video embed endpoint: the post's video alone, for a frame.
async fn video_embed(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(id): Path<String>,
   Query(query): Query<EmbedQuery>,
) -> Response {
   let prefs = embed_prefs(&jar, &state.config, query.theme.as_deref());
   let link = format!("/i/status/{id}");
   let tweet = match get_cached_tweet(&state, &id).await {
      Ok(tweet) => tweet,
      Err(err) => return embed_error(&state.config, &prefs, &err, &link),
   };

   if !embed_view::has_playable_video(&tweet) {
      return embed_error(
         &state.config,
         &prefs,
         &Error::NotFound("This post has no video.".into()),
         &link,
      );
   }

   framed(
      StatusCode::OK,
      embed_view::render_video_embed(&tweet, &state.config, &prefs),
   )
}

/// `ActivityPub` JSON endpoint for Discord multi-image support.
/// Discord fetches this to get all media attachments for carousel display.
async fn activity_pub_status(
   State(state): State<AppState>,
   Path((username, status)): Path<(String, String)>,
   headers: HeaderMap,
) -> Result<Response> {
   let activity = ActivityId::from_str(&status)?;
   let accept = headers
      .get(header::ACCEPT)
      .and_then(|hv| hv.to_str().ok())
      .unwrap_or("");

   let user_agent = headers
      .get(header::USER_AGENT)
      .and_then(|hv| hv.to_str().ok())
      .unwrap_or("");

   // Serve Mastodon-format JSON for Discord (doesn't send Accept header)
   // and for explicit ActivityPub requests. Discord uses this for the
   // footer timestamp and rich content formatting.
   let is_discord = user_agent.contains("Discordbot");
   if is_discord
      || accept.contains("application/activity+json")
      || accept.contains("application/ld+json")
   {
      let mut response = activity_response(&state, activity).await?;
      super::import::no_store(response.headers_mut());
      return Ok(response);
   }

   // Otherwise redirect to normal status page
   Ok(Redirect::to(&format!("/{username}/status/{}", activity.tweet())).into_response())
}

/// Mastodon API v1 status endpoint used by Discord after discovery.
async fn mastodon_status(
   State(state): State<AppState>,
   Path(status): Path<String>,
) -> Result<Response> {
   activity_response(&state, status.parse()?).await
}

async fn activity_response(state: &AppState, activity: ActivityId) -> Result<Response> {
   let conversation = cached_conversation(state, &activity.tweet().to_string()).await?;
   let reply_id = conversation.tweet.reply_id;
   let mut replied_to = if reply_id > 0 {
      conversation
         .before
         .content
         .iter()
         .find(|candidate| candidate.id == reply_id)
         .cloned()
   } else {
      None
   };
   let mut tweet = conversation.tweet;
   if let Some(idx) = activity.photo_idx() {
      tweet.keep_only_photo(idx);
   }

   let fetch_reply = replied_to.is_none() && reply_id > 0 && reply_id != tweet.id;
   let kagi = &state.config.config.kagi_token;
   let token = (!kagi.is_empty()).then_some(kagi.as_str());
   let translate_tweet_ref = &tweet;
   let (fetched_reply, translation_res) = tokio::join!(
      async {
         if fetch_reply {
            get_cached_tweet(state, &reply_id.to_string()).await.ok()
         } else {
            None
         }
      },
      async {
         if translate_tweet_ref.is_translatable {
            get_cached_translation(state, translate_tweet_ref, token, false)
               .await
               .ok()
               .filter(|tl| !tl.text.is_empty())
         } else {
            None
         }
      },
   );
   if replied_to.is_none() {
      replied_to = fetched_reply;
   }
   if let Some(translation) = translation_res {
      tweet.translation = Some(translation);
   }

   let mut note = replied_to.as_ref().map_or_else(
      || embed_view::build_activity_pub(&tweet, &state.config),
      |original| embed_view::build_activity_pub_with_reply(&tweet, Some(original), &state.config),
   );
   note.id = activity.to_string();
   Ok((
      [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
      Json(note),
   )
      .into_response())
}

async fn cached_conversation(state: &AppState, id: &str) -> Result<Conversation> {
   let key = store_keys::thread(id, "Relevance", None);
   let good = helpers::numeric_owner(id).map_or(GoodFor::Seconds(FIRST_PAGE_FOR), GoodFor::Post);
   state
      .store
      .fetch_answer(&key, None, good, || {
         state.api.get_conversation(id, None, "Relevance")
      })
      .await
}

/// oEmbed JSON endpoint for engagement metrics in Discord embed footers.
async fn oembed(
   State(state): State<AppState>,
   Query(query): Query<OEmbedQuery>,
) -> Result<Response> {
   #[derive(serde::Serialize)]
   struct OEmbedData {
      author_name:   String,
      author_url:    String,
      provider_name: String,
      provider_url:  String,
      title:         &'static str,
      #[serde(rename = "type")]
      kind:          &'static str,
      version:       &'static str,
   }

   let text = query.text.unwrap_or_default();
   let author = query.author.unwrap_or_default();
   let status = query.status.unwrap_or_default();
   let provider = query.provider.filter(|value| !value.is_empty());

   let author_url = format!("https://x.com/{author}/status/{status}");

   let oembed = OEmbedData {
      author_name:   text,
      author_url:    author_url.clone(),
      provider_name: provider
         .clone()
         .unwrap_or_else(|| state.config.server.title.clone()),
      provider_url:  provider.map_or_else(
         || crate::utils::host::current_origin(state.config.url_prefix()),
         |_| author_url,
      ),
      title:         "Embed",
      kind:          "rich",
      version:       "1.0",
   };

   Ok((
      [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
      Json(oembed),
   )
      .into_response())
}

#[derive(serde::Serialize)]
struct StandardOEmbed {
   version:       &'static str,
   #[serde(rename = "type")]
   kind:          &'static str,
   author_name:   String,
   author_url:    String,
   provider_name: String,
   provider_url:  String,
   html:          String,
   width:         u32,
   #[serde(skip_serializing_if = "Option::is_none")]
   height:        Option<u32>,
   cache_age:     u32,
}

/// Standard oEmbed endpoint: `/oembed?url=https://teapawt.example.com/user/status/123`.
///
/// Parses the tweet ID from the URL, fetches the tweet, and returns a full
/// oEmbed response per <https://oembed.com>.
async fn oembed_standard(
   State(state): State<AppState>,
   Query(query): Query<StandardOEmbedQuery>,
) -> Result<Response> {
   // Parse the tweet ID from /{username}/status/{id}
   let tweet_id = extract_tweet_id(&query.url)
      .ok_or_else(|| Error::InvalidUrl("Could not parse tweet URL".into()))?;

   let tweet = helpers::get_cached_tweet(&state, tweet_id).await?;
   let url_prefix = crate::utils::host::current_origin(state.config.url_prefix());

   let author_name = format!("{} (@{})", tweet.user.fullname, tweet.user.username);
   let author_url = format!("{url_prefix}/{}", tweet.user.username);
   let html = oembed_html(&tweet, &url_prefix);

   let data = StandardOEmbed {
      version: "1.0",
      kind: "rich",
      author_name,
      author_url,
      provider_name: state.config.server.title.clone(),
      provider_url: url_prefix.to_owned(),
      html,
      width: query.maxwidth.unwrap_or(550),
      height: None,
      cache_age: 3600,
   };

   Ok((
      [(header::CONTENT_TYPE, "application/json; charset=utf-8")],
      Json(data),
   )
      .into_response())
}

/// The markup a site pastes in to show a post: the same pair X's own oEmbed
/// hands out, a quote of the post and the script that turns it into a card.
///
/// `widgets.js` swaps the quote for a frame of this instance's embed page.
/// Where scripts are stripped, the quote stands as it is.
fn oembed_html(tweet: &Tweet, url_prefix: &str) -> String {
   let author_name = format!("{} (@{})", tweet.user.fullname, tweet.user.username);
   let tweet_text = strip_html(&tweet.text);
   // Maud escapes all tweet-controlled text and attribute values.
   html! {
      blockquote class="twitter-tweet" {
         p { (tweet_text) }
         "— " (author_name) " "
         a href=(format!("{url_prefix}/{}/status/{}", tweet.user.username, tweet.id)) {
            (tweet.time.map(format_relative_time).unwrap_or_default())
         }
      }
      script async="" src=(format!("{url_prefix}/js/widgets.js")) charset="utf-8" {}
   }
   .into_string()
}

/// Extract tweet ID from a URL path like `/user/status/123` or full URL.
fn extract_tweet_id(url: &str) -> Option<&str> {
   // Find "status" or "statuses" followed by the ID in the path
   let path = url
      .strip_prefix("http://")
      .or_else(|| url.strip_prefix("https://"))
      .map_or(url, |stripped| {
         stripped.split_once('/').map_or("", |(_, rest)| rest)
      });

   let segments: Vec<&str> = path.split('/').collect();
   for window in segments.windows(2) {
      assert!(window.len() > 1, "windows(2) guarantees length 2");
      if (window[0] == "status" || window[0] == "statuses") && !window[1].is_empty() {
         let id = window[1].split('?').next().unwrap_or(window[1]);
         if id.chars().all(|ch| ch.is_ascii_digit()) {
            return Some(id);
         }
      }
   }
   None
}

#[cfg(test)]
mod tests {
   use axum::{
      body::to_bytes,
      http::header::COOKIE,
   };
   use time::macros::datetime;

   use super::*;
   use crate::types::User;

   #[test]
   fn an_embed_page_may_be_framed_and_other_pages_may_not() {
      let response = framed(StatusCode::OK, html! { p { "post" } });
      let policy = response
         .headers()
         .get(header::CONTENT_SECURITY_POLICY)
         .and_then(|value| value.to_str().ok())
         .expect("an embed carries its own policy");
      assert!(policy.ends_with("frame-ancestors *"), "{policy}");
      // Everything else in it is the site's policy.
      assert_eq!(
         policy.strip_suffix("frame-ancestors *"),
         helpers::content_security_policy("'none'").strip_suffix("frame-ancestors 'none'")
      );
      assert_eq!(response.status(), StatusCode::OK);
   }

   #[test]
   fn an_upstream_denial_is_not_cacheable_even_in_a_frame() {
      let config = Config::for_tests();
      let prefs = embed_prefs(&CookieJar::new(), &config, None);
      let response = embed_error(&config, &prefs, &Error::UpstreamForbidden, "/i/status/20");
      assert_eq!(response.status(), StatusCode::FORBIDDEN);
      assert_eq!(
         response.headers()[header::CACHE_CONTROL],
         "private, no-store"
      );
      assert!(!response.headers().contains_key(header::RETRY_AFTER));
      assert!(
         response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .ends_with("frame-ancestors *")
      );
   }

   #[test]
   fn an_embed_page_is_told_from_the_post_it_shows() {
      assert_eq!(
         embedded_post("/jack/status/20/embed").as_deref(),
         Some("/jack/status/20")
      );
      assert_eq!(
         embedded_post("/i/status/20/embed").as_deref(),
         Some("/i/status/20")
      );
      assert_eq!(
         embedded_post("/i/videos/tweet/20").as_deref(),
         Some("/i/status/20")
      );
      for other in [
         "/jack/status/20",
         "/jack/status/20/embed/",
         "/jack/status/nope/embed",
         "/jack/status/20/photo/1/embed",
         "/a/b/status/20/embed",
         "/status/20/embed",
         "/jack/embed",
         "/i/videos/tweet/",
         "/i/videos/tweet/20/x",
         "/embed",
      ] {
         assert_eq!(embedded_post(other), None, "{other}");
      }
   }

   #[tokio::test]
   async fn a_visitor_held_for_the_check_is_told_so_inside_the_frame() {
      let config = Config::for_tests();
      let uri: Uri = "/jack/status/20/embed?theme=twitter".parse().unwrap();
      let response = held_for_check(&config, &CookieJar::new(), &uri, "/jack/status/20");

      // The same status the check itself answers with, so no cache keeps it.
      assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
      let policy = response.headers()[header::CONTENT_SECURITY_POLICY]
         .to_str()
         .unwrap()
         .to_owned();
      assert!(policy.ends_with("frame-ancestors *"), "{policy}");
      let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
      let page = String::from_utf8(body.to_vec()).unwrap();
      assert!(page.contains("pass a quick check"), "{page}");
      // The way out opens the post, where the check can be passed.
      assert!(page.contains(r#"<a class="embed-footer" href="/jack/status/20">"#));
      // Drawn in the theme the framing page asked for.
      assert!(page.contains("/css/themes/twitter.css"), "{page}");
      // Nothing in it loads the check, which could not work in a frame.
      assert!(!page.contains("challenges.cloudflare.com"));
   }

   #[test]
   fn the_theme_in_the_address_wins_over_the_cookie_when_it_names_one() {
      let config = Config::for_tests();
      let mut headers = HeaderMap::new();
      headers.insert(COOKIE, HeaderValue::from_static("theme=Nord Dark"));
      let jar = CookieJar::from_headers(&headers);

      assert_eq!(embed_prefs(&jar, &config, None).theme, "Nord Dark");
      assert_eq!(
         embed_prefs(&jar, &config, Some("twitter_dark")).theme,
         "twitter_dark"
      );
      assert_eq!(embed_prefs(&jar, &config, Some(" teapot ")).theme, "teapot");
      // Not a theme's name: the reader's own choice stands.
      assert_eq!(
         embed_prefs(&jar, &config, Some("../../etc/passwd")).theme,
         "Nord Dark"
      );
      assert_eq!(embed_prefs(&jar, &config, Some("")).theme, "Nord Dark");

      assert!(known_theme("Twitter Dark"));
      assert!(known_theme("auto_(twitter)"));
      assert!(!known_theme("x\"><script>"));
   }

   #[test]
   fn oembed_hands_out_a_quote_and_the_script_that_frames_it() {
      let tweet = Tweet {
         id: 20,
         text: "just setting up my <b>twttr</b>".to_owned(),
         time: Some(datetime!(2006-03-21 20:50:14 UTC)),
         user: User {
            username: "jack".to_owned(),
            fullname: "jack <3".to_owned(),
            ..User::default()
         },
         ..Tweet::default()
      };
      let markup = oembed_html(&tweet, "https://teapot.test");
      assert!(
         markup.starts_with(r#"<blockquote class="twitter-tweet"><p>just setting up my twttr</p>"#)
      );
      assert!(markup.contains("jack &lt;3 (@jack)"));
      // The last link is the post, which is the one widgets.js reads.
      assert!(markup.contains(r#"<a href="https://teapot.test/jack/status/20">"#));
      assert!(markup.ends_with(
         r#"</blockquote><script async="" src="https://teapot.test/js/widgets.js" charset="utf-8"></script>"#
      ));
   }
}
