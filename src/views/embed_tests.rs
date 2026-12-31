use super::*;
use crate::{
   api::schema::CommunityNote,
   config::{
      AppConfig,
      CacheConfig,
      GifTranscodingConfig,
      PreferencesConfig,
      ServerConfig,
   },
   types::{
      Card,
      Photo,
      Poll,
      User,
      VideoType,
      VideoVariant,
   },
};

fn test_config() -> Config {
   Config {
      server:              ServerConfig {
         hostname:             "teapot.test".to_owned(),
         title:                "teapot".to_owned(),
         address:              "127.0.0.1".to_owned(),
         port:                 443,
         public_port:          None,
         https:                true,
         http_max_connections: 100,
         static_dir:           "./public".to_owned(),
      },
      cache:               CacheConfig {
         list_minutes: 120,
         rss_minutes:  10,
         max_entries:  50_000,
      },
      config:              AppConfig {
         hmac_key:                "0123456789abcdef0123456789abcdef".to_owned(),
         indexnow_key:            String::new(),
         base64_media:            true,
         enable_rss:              true,
         client_budget:           false,
         trusted_proxies:         Vec::new(),
         client_budget_message:   Vec::new(),
         rate_limited_message:    Vec::new(),
         internal_error_message:  Vec::new(),
         enable_debug:            false,
         debug_token:             String::new(),
         proxy:                   String::new(),
         proxy_auth:              String::new(),
         api_proxy:               String::new(),
         socks_proxies_file:      String::new(),
         fallback_proxies_file:   String::new(),
         session_proxies_file:    String::new(),
         timezone:                "America/New_York".to_owned(),
         timezone_from_exit:      false,
         timezone_lookup:         String::new(),
         disable_tid:             false,
         search_use_post:         false,
         search_clearance:        false,
         x_posed_community_cache: false,
         max_concurrent_reqs:     2,
         paid_emoji:              ":paid:".to_owned(),
         ai_emoji:                ":ai:".to_owned(),
         kagi_token:              String::new(),
         kagi_token_file:         String::new(),
      },
      preferences:         PreferencesConfig::default(),
      gif_transcoding:     GifTranscodingConfig::default(),
      donations:           crate::config::DonationsConfig::default(),
      turnstile:           crate::config::TurnstileConfig::default(),
      search_gate:         crate::config::SearchGateConfig::default(),
      search_limits:       Default::default(),
      search_pacing:       crate::config::SearchPacingConfig::disabled(),
      residential_proxies: crate::config::ResidentialProxiesConfig::default(),
      grok_link:           crate::config::GrokLinkConfig::default(),
      pass:                crate::config::PassConfig::default(),
      ads:                 crate::config::AdsConfig::default(),
      page_store:          crate::config::PageStoreConfig::default(),
      anti_ddos:           crate::config::AntiDdosConfig::default(),
      cloudflare:          crate::config::CloudflareConfig::default(),
      contact:             crate::config::ContactConfig::default(),
      autobuy:             crate::config::AutobuyConfig::default(),
      view_pacing:         Default::default(),
      graphql_methods:     Default::default(),
      refused_accounts:    Default::default(),
      url_prefix:          "https://teapot.test".to_owned(),
   }
}

fn user(username: &str) -> User {
   User {
      id: username.to_owned(),
      username: username.to_owned(),
      fullname: username.to_owned(),
      user_pic: "https://pbs.twimg.com/profile_images/avatar.jpg".to_owned(),
      ..User::default()
   }
}

fn tweet(id: i64, username: &str, text: &str) -> Tweet {
   Tweet {
      id,
      user: user(username),
      text: text.to_owned(),
      available: true,
      ..Tweet::default()
   }
}

/// A status page as Discord is sent it.
const DISCORD: Unfurl = Unfurl {
   photo:   None,
   discord: true,
};

fn video() -> Video {
   Video {
      thumb: "https://pbs.twimg.com/ext_tw_video_thumb/thumb.jpg".to_owned(),
      variants: vec![VideoVariant {
         content_type: VideoType::Mp4,
         url:          "https://video.twimg.com/ext_tw_video/1/pu/vid/720x1280/video.mp4?tag=12"
            .to_owned(),
         bitrate:      2_176_000,
         resolution:   1280,
      }],
      ..Video::default()
   }
}

fn quoted_video_tweet() -> Tweet {
   let mut outer = tweet(100, "outer", "outer text");
   let mut quote = tweet(200, "quote", "quote text");
   quote.video = Some(video());
   outer.quote = Some(Box::new(quote));
   outer
}

#[test]
fn quoted_video_player_uses_quote_tweet_id() {
   let html = render_tweet_embed(
      &quoted_video_tweet(),
      &test_config(),
      false,
      &Prefs::default(),
   )
   .into_string();

   assert!(
      html.contains(r#"name="twitter:player" content="https://teapot.test/i/videos/tweet/200""#)
   );
   assert!(
      !html.contains(r#"name="twitter:player" content="https://teapot.test/i/videos/tweet/100""#)
   );
   assert!(html.contains(
      r#"name="twitter:player:stream" content="https://video.twimg.com/ext_tw_video/1/pu/vid/720x1280/video.mp4?tag=12""#
   ));
   assert!(!html.contains("https://teapot.test/video/"));
}

#[test]
fn video_embed_uses_signed_proxy_for_quoted_video() {
   let tweet = quoted_video_tweet();
   let html = render_video_embed(&tweet, &test_config(), &Prefs::default()).into_string();

   assert!(has_playable_video(&tweet));
   assert!(html.contains(r#"poster="https://pbs.twimg.com/ext_tw_video_thumb/thumb.jpg""#));
   assert!(html.contains(
      r#"<source src="https://video.twimg.com/ext_tw_video/1/pu/vid/720x1280/video.mp4?tag=12""#
   ));
   assert!(html.contains(
      r#"name="twitter:player:stream" content="https://video.twimg.com/ext_tw_video/1/pu/vid/720x1280/video.mp4?tag=12""#
   ));
   assert!(!html.contains("https://teapot.test/video/"));
   assert!(!html.contains("https://teapot.test/pic/"));
}

#[test]
fn activity_pub_quote_fallback_uses_signed_media_urls() {
   let mut tweet = quoted_video_tweet();
   tweet.reply = vec!["parent".to_owned()];
   tweet.reply_mentions_stripped = true;

   let activity = build_activity_pub(&tweet, &test_config());
   let attachment = activity.media_attachments.first().unwrap();

   assert_eq!(activity.media_attachments.len(), 1);
   assert_eq!(attachment.type_, "video");
   assert_eq!(
      attachment.url,
      "https://video.twimg.com/ext_tw_video/1/pu/vid/720x1280/video.mp4?tag=12"
   );
   assert_eq!(
      attachment.preview_url.as_deref(),
      Some("https://pbs.twimg.com/ext_tw_video_thumb/thumb.jpg")
   );
   let dimensions = &attachment.meta.as_ref().unwrap().original;
   assert_eq!((dimensions.width, dimensions.height), (720, 1280));
   assert_eq!(dimensions.size, "720x1280");
   assert!(
      activity
         .content
         .contains(r#"<sub>↩ <a href="https://x.com/parent" class="u-url mention"> (@parent)</a>"#)
   );
   assert!(
      activity
         .content
         .contains(r#"</sub><br><a href="https://x.com/parent">@parent</a> outer text"#)
   );
}

#[test]
fn activity_reply_context_links_and_truncates_original_post() {
   let mut reply = tweet(402, "replier", "reply text");
   reply.reply_id = 401;
   reply.reply = vec!["parent".to_owned()];
   reply.reply_mentions_stripped = true;
   let original_text = format!("{} final marker", "original context ".repeat(20));
   let original = tweet(401, "parent", &original_text);

   let activity = build_activity_pub_with_reply(&reply, Some(&original), &test_config());

   let context_start = activity
         .content
         .find(r#"<blockquote><b>↩ <a href="https://x.com/parent/status/401">Original post</a> · <a href="https://x.com/parent">@parent</a></b><br>"#)
         .unwrap();
   assert!(activity.content.find("reply text").unwrap() < context_start);
   assert!(!activity.content.contains("<sub>↩"));
   assert!(!activity.content.contains(">@parent</a> reply text"));
   assert!(activity.content.contains("original context"));
   assert!(activity.content.contains('…'));
   assert!(!activity.content.contains("final marker"));
}

#[test]
fn activity_payload_preserves_intentional_space_runs() {
   let status = tweet(403, "spaced", "How it started     How it's going");

   let activity = build_activity_pub(&status, &test_config());

   assert!(
      activity
         .content
         .contains("How it started&nbsp; &nbsp; &nbsp;How it's going")
   );
}

#[test]
fn activity_payload_includes_community_note_with_sources() {
   let mut status = tweet(403, "noted", "A claim");
   let note_text = "Germany did so in 2002. Source";
   let source_start = note_text.find("Source").unwrap();
   status.note = Some(CommunityNote {
      text:  note_text.to_owned(),
      links: vec![(
         source_start,
         source_start + "Source".chars().count(),
         "https://example.com/source".to_owned(),
      )],
   });

   let activity = build_activity_pub(&status, &test_config());

   assert!(activity.content.contains(
         r#"<blockquote><b>📝 Community Note</b><br>Germany did so in 2002. <a href="https://example.com/source">Source</a></blockquote>"#,
      ));
}

#[test]
fn activity_payload_marks_sensitive_media() {
   let mut status = tweet(403, "sensitive", "content warning");
   status.sensitive = true;
   status.photos.push(Photo {
      url: "https://pbs.twimg.com/media/sensitive.jpg".to_owned(),
      width: 1200,
      height: 800,
      ..Photo::default()
   });

   let activity = build_activity_pub(&status, &test_config());

   assert!(activity.sensitive);
   assert_eq!(activity.spoiler_text.len(), 0);
   assert_eq!(activity.media_attachments.len(), 1);
}

#[test]
fn activity_payload_renders_article_title_and_excerpt() {
   let mut status = tweet(404, "writer", "");
   status.card = Some(Card {
      kind: CardKind::Article,
      url: "/writer/article/404".to_owned(),
      title: "Defining Taste".to_owned(),
      text: "Taste is the ability to make qualitative judgments.".to_owned(),
      dest: "Article · @writer".to_owned(),
      ..Card::default()
   });

   let activity = build_activity_pub(&status, &test_config());

   assert!(activity.content.contains(
         r#"<blockquote><b>📄 <a href="https://teapot.test/writer/article/404">Defining Taste</a></b><br>Taste is the ability to make qualitative judgments.</blockquote>"#,
      ));
   assert!(!activity.content.starts_with("<br>"));
}

#[test]
fn activity_payload_renders_audio_space_preview() {
   let mut status = tweet(405, "host", "Join our Space");
   status.card = Some(Card {
      kind: CardKind::Audiospace,
      url: "https://x.com/i/spaces/1AxRnnrNvyDxl".to_owned(),
      title: "Building in public".to_owned(),
      text: "Scheduled · Jul 16, 2026 · 8:00 AM UTC".to_owned(),
      dest: "Hosted by Example (@host)".to_owned(),
      ..Card::default()
   });

   let activity = build_activity_pub(&status, &test_config());

   assert!(activity.content.contains(
         r#"<blockquote><b>🎙️ <a href="https://x.com/i/spaces/1AxRnnrNvyDxl">Building in public</a></b><br>Scheduled · Jul 16, 2026 · 8:00 AM UTC<br>Hosted by Example (@host)</blockquote>"#,
      ));
}

#[test]
fn activity_payload_renders_live_broadcast_preview() {
   let mut status = tweet(406, "tbpn", "Going live");
   status.card = Some(Card {
      kind: CardKind::Broadcast,
      url: "https://x.com/i/broadcasts/1XxyggAaLzvGM".to_owned(),
      title: "Stripe x PayPal".to_owned(),
      text: "Live now · 26 watching".to_owned(),
      dest: "Hosted by TBPN (@tbpn)".to_owned(),
      image: "https://video.pscp.tv/latest.jpg".to_owned(),
      ..Card::default()
   });

   let activity = build_activity_pub(&status, &test_config());
   let html = render_status_page(
      &status,
      &html! {},
      &Prefs::default(),
      &test_config(),
      "tbpn",
      "406",
      DISCORD,
   )
   .into_string();
   let image_url = "https://video.pscp.tv/latest.jpg";

   assert!(activity.content.contains("📺"));
   assert!(activity.content.contains("Stripe x PayPal"));
   assert!(activity.content.contains("Live now · 26 watching"));
   assert!(activity.content.contains("Hosted by TBPN (@tbpn)"));
   assert_eq!(activity.media_attachments.len(), 1);
   assert_eq!(
      activity.media_attachments[0]
         .meta
         .as_ref()
         .unwrap()
         .original
         .size,
      "1920x1080"
   );
   assert!(html.contains(r#"property="og:site_name" content="teapot""#));
   assert!(html.contains(&format!(r#"property="og:image" content="{image_url}""#)));
   assert!(html.contains(r#"property="og:image:width" content="1920""#));
   assert!(html.contains(r#"property="twitter:card" content="summary_large_image""#));
   assert!(!build_oembed_url(&status, &test_config()).contains("&provider="));

   status.text = "Stripe x PayPal https://t.co/broadcast".to_owned();
   assert_eq!(
      build_discord_embed_description(&status),
      "Stripe x PayPal https://t.co/broadcast"
   );
   let duplicate_activity = build_activity_pub(&status, &test_config());
   assert_eq!(
      duplicate_activity
         .content
         .matches("Stripe x PayPal")
         .count(),
      1
   );
   assert!(
      duplicate_activity
         .content
         .contains("<blockquote>📺 Live now · 26 watching<br>Hosted by TBPN (@tbpn)</blockquote>")
   );

   status.text = "Stripe &amp; PayPal https://t.co/broadcast".to_owned();
   status.card.as_mut().unwrap().title = "Stripe & PayPal".to_owned();
   let entity_activity = build_activity_pub(&status, &test_config());
   assert_eq!(
      entity_activity
         .content
         .matches("Stripe &amp; PayPal")
         .count(),
      1
   );
}

#[test]
fn oembed_footer_renders_content_disclosures() {
   let mut status = tweet(405, "creator", "Generated campaign artwork");
   status.paid_promotion = true;
   status.ai_generated = true;

   let oembed_url = build_oembed_url(&status, &test_config());
   let html = render_tweet_embed(&status, &test_config(), true, &Prefs::default()).into_string();
   let activity = build_activity_pub(&status, &test_config());

   assert!(oembed_url.contains(&format!(
      "&provider={}",
      formatters::url_encode("teapot · :paid: Paid partnership · :ai: Made with AI")
   )));
   assert!(html.contains(
      r#"property="og:site_name" content="teapot · :paid: Paid partnership · :ai: Made with AI""#
   ));
   assert!(!activity.content.contains("Paid partnership"));
   assert!(!activity.content.contains("Made with AI"));
}

#[test]
fn activity_payload_includes_external_link_preview_card() {
   let mut status = tweet(403, "github", "Download the app");
   status.card = Some(Card {
      kind: CardKind::SummaryLarge,
      url: "https://github.com/mobile?utm_source=x".to_owned(),
      title: "GitHub Mobile".to_owned(),
      dest: "github.com".to_owned(),
      text: "The world's development platform, in your pocket".to_owned(),
      image: "https://pbs.twimg.com/card_img/2075083153316749312/qlKLI1ak?format=jpg&name=800x419"
         .to_owned(),
      ..Card::default()
   });

   let activity = build_activity_pub(&status, &test_config());
   let card = activity.card.unwrap();

   assert_eq!(card.url, "https://github.com/mobile?utm_source=x");
   assert_eq!(card.title, "GitHub Mobile");
   assert_eq!(
      card.description,
      "The world's development platform, in your pocket"
   );
   assert_eq!(card.type_, "link");
   assert_eq!((card.width, card.height), (800, 419));
   assert_eq!(card.provider_name, "github.com");
   assert_eq!(
      card.image.as_deref(),
      Some("https://pbs.twimg.com/card_img/2075083153316749312/qlKLI1ak?format=jpg&name=800x419")
   );
   assert_eq!(activity.media_attachments.len(), 1);
   let attachment = &activity.media_attachments[0];
   assert_eq!(attachment.type_, "image");
   assert_eq!(attachment.description.as_deref(), Some("GitHub Mobile"));
   assert_eq!(
      attachment
         .meta
         .as_ref()
         .map(|meta| (meta.original.width, meta.original.height,)),
      Some((800, 419))
   );
}

#[test]
fn activity_payload_renders_poll_and_quote_blocks() {
   let mut status = tweet(405, "poller", "pick one");
   status.poll = Some(Poll {
      options: vec!["first".to_owned(), "second".to_owned()],
      values: vec![3, 1],
      votes: 4,
      ..Poll::default()
   });
   let quote = tweet(406, "quoted", "quoted text");
   status.quote = Some(Box::new(quote));

   let activity = build_activity_pub(&status, &test_config());

   assert!(
      activity
         .content
         .contains("<blockquote>████████████████████████")
   );
   assert!(activity.content.contains("<b>first</b>&emsp;75%"));
   assert!(
      activity
         .content
         .contains("4 votes · Final results</blockquote>")
   );
   assert!(
      activity
         .content
         .contains(r#"<a href="https://x.com/quoted/status/406">Quoting</a> quoted"#)
   );
}

#[test]
fn activity_payload_uses_image_attachment_for_transcoded_gif() {
   let mut tweet = tweet(407, "gif", "animated");
   tweet.gifs.push(Gif {
      url:      "https://video.twimg.com/tweet_video/animation.mp4".to_owned(),
      thumb:    "https://pbs.twimg.com/tweet_video_thumb/animation.jpg".to_owned(),
      alt_text: "animation alt text".to_owned(),
      width:    400,
      height:   400,
   });
   let mut config = test_config();
   config.gif_transcoding.mode = GifTranscodingMode::Local;

   let activity = build_activity_pub(&tweet, &config);
   let attachment = activity.media_attachments.first().unwrap();

   assert_eq!(attachment.type_, "image");
   assert!(attachment.url.starts_with("https://teapot.test/gif/"));
   assert_eq!(attachment.preview_url, None);
   assert_eq!(
      attachment.description.as_deref(),
      Some("animation alt text")
   );
}

fn four_gif_tweet() -> Tweet {
   let media = (0..4)
      .map(|index| {
         serde_json::json!({
            "type": "animated_gif",
            "media_url_https": format!("https://pbs.twimg.com/tweet_video_thumb/{index}.jpg"),
            "ext_alt_text": format!("animation {index}"),
            "original_info": { "width": 400, "height": 300 },
            "video_info": {
               "variants": [{
                  "content_type": "video/mp4",
                  "url": format!("https://video.twimg.com/tweet_video/{index}.mp4")
               }]
            }
         })
      })
      .collect::<Vec<_>>();
   let raw = serde_json::from_value::<crate::api::schema::TweetData>(serde_json::json!({
      "rest_id": "2096201974953714040",
      "legacy": {
         "full_text": "four GIFs",
         "extended_entities": { "media": media }
      }
   }))
   .unwrap();
   Tweet::try_from(&raw).unwrap()
}

#[test]
fn multiple_gifs_survive_parsing_in_order() {
   let status = four_gif_tweet();

   assert!(status.has_media());
   assert_eq!(status.gifs.len(), 4);
   for (index, gif) in status.gifs.iter().enumerate() {
      assert_eq!(
         gif.url,
         format!("https://video.twimg.com/tweet_video/{index}.mp4")
      );
      assert_eq!(gif.alt_text, format!("animation {index}"));
   }
}

#[test]
fn posts_and_quotes_render_every_gif() {
   let status = four_gif_tweet();
   let mut outer = tweet(408, "outer", "quoted GIFs");
   outer.quote = Some(Box::new(status.clone()));
   let config = test_config();

   for post in [&status, &outer] {
      for is_main in [false, true] {
         let rendered = crate::views::tweet::TweetRenderer::new(post, &config, is_main)
            .render()
            .into_string();
         let mut remaining = rendered.as_str();
         for gif in &status.gifs {
            let source = formatters::get_vid_url(
               &gif.url,
               &config.config.hmac_key,
               config.config.base64_media,
               false,
            );
            remaining = remaining.split_once(&source).unwrap().1;
         }
      }
   }
}

#[test]
fn activity_payload_preserves_every_gif_in_all_transcoding_modes() {
   let status = four_gif_tweet();
   let mut config = test_config();
   config.gif_transcoding.external_domain = "gifs.teapot.test".to_owned();

   for mode in [
      GifTranscodingMode::Local,
      GifTranscodingMode::External,
      GifTranscodingMode::Off,
   ] {
      config.gif_transcoding.mode = mode;
      let activity = build_activity_pub(&status, &config);

      assert_eq!(activity.media_attachments.len(), 4);
      for (index, attachment) in activity.media_attachments.iter().enumerate() {
         assert_eq!(attachment.id, format!("{}-gif-{index}", status.id));
         assert_eq!(attachment.description, Some(format!("animation {index}")));
      }
   }
}

#[test]
fn player_oembed_duplicates_engagement_in_provider() {
   let mut tweet = quoted_video_tweet();
   tweet.stats.views = 1_200;
   tweet.stats.bookmarks = 110;
   let html = render_tweet_embed(&tweet, &test_config(), true, &Prefs::default()).into_string();

   assert!(html.contains("&amp;provider="));
   assert!(html.contains(&formatters::url_encode("🔖 110")));
   assert!(html.contains(r#"property="twitter:card" content="player""#));
   assert!(!html.contains(r#"property="og:video""#));
}

#[test]
fn activity_pub_photo_urls_are_encoded_and_keep_alt_text() {
   let mut tweet = tweet(300, "photos", "photo text");
   tweet.photos.push(Photo {
      url:      "https://pbs.twimg.com/media/photo.jpg?format=jpg&name=large".to_owned(),
      alt_text: "alt text".to_owned(),
      width:    2048,
      height:   1536,
   });

   let activity = build_activity_pub(&tweet, &test_config());
   let attachment = activity.media_attachments.first().unwrap();

   assert_eq!(attachment.type_, "image");
   assert_eq!(
      attachment.url,
      "https://pbs.twimg.com/media/photo.jpg?format=jpg&name=large&name=orig"
   );
   assert_eq!(attachment.preview_url, None);
   assert_eq!(attachment.description.as_deref(), Some("alt text"));
   let dimensions = &attachment.meta.as_ref().unwrap().original;
   assert_eq!((dimensions.width, dimensions.height), (2048, 1536));
   assert_eq!(dimensions.size, "2048x1536");
   assert!((dimensions.aspect - 4.0 / 3.0).abs() < f64::EPSILON);
}

#[test]
fn activity_mixed_media_prioritizes_video_with_photo_poster() {
   let mut status = tweet(301, "mixed", "mixed media");
   let photo_url = "https://pbs.twimg.com/media/photo.jpg";
   status.photos.push(Photo {
      url: photo_url.to_owned(),
      width: 1200,
      height: 1600,
      ..Photo::default()
   });
   status.video = Some(video());
   let config = test_config();

   let activity = build_activity_pub(&status, &config);
   let expected_poster = photo_url;

   assert_eq!(activity.media_attachments.len(), 2);
   assert_ne!(
      activity.media_attachments[0].id,
      activity.media_attachments[1].id
   );
   assert_eq!(activity.media_attachments[0].type_, "video");
   assert_eq!(activity.media_attachments[1].type_, "image");
   assert_eq!(
      activity.media_attachments[0].preview_url.as_deref(),
      Some(expected_poster),
   );
}

#[test]
fn activity_pub_links_to_additional_videos() {
   let mut status = tweet(302, "videos", "two videos");
   status.video = Some(video());
   let mut second = video();
   second.thumb = "https://pbs.twimg.com/ext_tw_video_thumb/second.jpg".to_owned();
   second.variants[0].url =
      "https://video.twimg.com/ext_tw_video/2/pu/vid/1280x720/video.mp4".to_owned();
   status.additional_videos.push(second);

   let activity = build_activity_pub(&status, &test_config());

   assert_eq!(activity.media_attachments.len(), 1);
   assert_eq!(activity.media_attachments[0].type_, "video");
   assert!(activity.content.contains(
      r#"<sub>🗂️ <a href="https://teapot.test/videos/status/302">View all 2 media</a></sub><br>"#
   ));
}

#[test]
fn status_page_uses_author_first_embed_metadata() {
   let tweet = tweet(400, "G2CSGO", "Trying hard to win/lose/something");
   let html = render_status_page(
      &tweet,
      &html! {},
      &Prefs::default(),
      &test_config(),
      "G2CSGO",
      "400",
      Unfurl::default(),
   )
   .into_string();

   assert!(!html.contains(
         r#"property="og:title" content="G2CSGO (@G2CSGO): &quot;Trying hard to win/lose/something&quot;""#
      ));
   assert!(html.contains(r#"property="twitter:title" content="G2CSGO (@G2CSGO)""#));
   assert!(html.contains(r#"property="og:title" content="G2CSGO (@G2CSGO)""#));
   assert!(
      html.contains(r#"property="og:description" content="Trying hard to win/lose/something""#)
   );
   assert!(html.contains(r#"property="twitter:site" content="@G2CSGO""#));
   assert!(html.contains(r#"property="og:url" content="https://teapot.test/G2CSGO/status/400""#));
   assert!(html.contains(r#"rel="canonical" href="https://teapot.test/G2CSGO/status/400""#));
   assert!(html.contains(r#"rel="alternate" href="https://x.com/G2CSGO/status/400""#));
   assert!(html.contains(
      r#"link rel="apple-touch-icon" href="https://pbs.twimg.com/profile_images/avatar.jpg""#
   ));
   assert!(
      !html.contains(r#"link rel="apple-touch-icon" sizes="180x180" href="/apple-touch-icon.png""#)
   );
}

#[test]
fn discord_activity_page_defers_photo_media_to_mastodon_api() {
   let mut tweet = tweet(401, "photos", "photo text");
   tweet.time = time::OffsetDateTime::from_unix_timestamp(1).ok();
   tweet.photos.push(Photo {
      url: "https://pbs.twimg.com/media/photo.jpg".to_owned(),
      width: 2048,
      height: 1536,
      ..Photo::default()
   });

   let html = render_status_page(
      &tweet,
      &html! {},
      &Prefs::default(),
      &test_config(),
      "photos",
      "401",
      DISCORD,
   )
   .into_string();

   assert!(html.contains(r##"property="theme-color" content="#005ace""##));
   assert!(html.contains(r##"rel="mask-icon" href="/safari-pinned-tab.svg" color="#005ace""##));
   assert!(html.contains(
      r#"href="https://teapot.test/users/photos/statuses/401" type="application/activity+json""#
   ));
   assert!(html.contains(r#"property="twitter:card" content="summary_large_image""#));
   assert!(!html.contains(r#"property="og:image" content="https://teapot.test/pic/"#));
   assert!(!html.contains("article:published_time"));
}

#[test]
fn discord_activity_page_uses_avatar_for_text_only_status() {
   let tweet = tweet(402, "plain", "plain text");
   let html = render_status_page(
      &tweet,
      &html! {},
      &Prefs::default(),
      &test_config(),
      "plain",
      "402",
      DISCORD,
   )
   .into_string();

   assert!(html.contains(
      r#"property="og:image" content="https://pbs.twimg.com/profile_images/avatar.jpg""#
   ));
   assert!(html.contains(r#"property="twitter:image" content="0""#));
   assert!(html.contains(r#"property="twitter:card" content="summary""#));
}

#[test]
fn generic_photo_metadata_includes_real_dimensions() {
   let mut tweet = tweet(403, "photos", "photo text");
   tweet.photos.push(Photo {
      url: "https://pbs.twimg.com/media/photo.jpg".to_owned(),
      width: 2048,
      height: 1536,
      ..Photo::default()
   });

   let html = render_status_page(
      &tweet,
      &html! {},
      &Prefs::default(),
      &test_config(),
      "photos",
      "403",
      Unfurl::default(),
   )
   .into_string();

   assert!(html.contains(r#"property="og:image:width" content="2048""#));
   assert!(html.contains(r#"property="og:image:height" content="1536""#));
   assert!(
      html.contains(r#"property="twitter:image" content="https://pbs.twimg.com/media/photo.jpg""#)
   );
   assert!(!html.contains("twitter:image:src"));
   // The photo is the post's picture. Its author's is not put beside it.
   assert_eq!(html.matches(r#"property="og:image" content="#).count(), 1);
   assert!(!html.contains(
      r#"property="og:image" content="https://pbs.twimg.com/profile_images/avatar.jpg""#
   ));
}

/// The status page of `tweet` as it is sent for `unfurl`.
fn status_page(tweet: &Tweet, unfurl: Unfurl) -> String {
   render_status_page(
      tweet,
      &html! {},
      &Prefs::default(),
      &test_config(),
      &tweet.user.username,
      &tweet.id.to_string(),
      unfurl,
   )
   .into_string()
}

#[test]
fn a_status_page_carries_the_activity_link_whoever_asks() {
   let post = tweet(410, "plain", "plain text");
   let link = r#"<link rel="alternate" href="https://teapot.test/users/plain/statuses/410" type="application/activity+json">"#;

   // A CDN keeps one copy of the page for every reader. The link Messages and
   // Discord look for has to be on the copy that was made for someone else.
   for unfurl in [Unfurl::default(), DISCORD] {
      let html = status_page(&post, unfurl);
      assert!(html.contains(link), "{unfurl:?}: {html}");
      assert_eq!(
         html.matches("application/activity+json").count(),
         1,
         "{unfurl:?}"
      );
   }
}

#[test]
fn a_photo_link_names_its_photo_in_the_activity_link_whoever_asks() {
   // The post as the `/photo/2` route hands it over: its second photo alone.
   let mut post = tweet(2_101_716_895_007_203_333, "photos", "two photos");
   post.photos.push(Photo {
      url: "https://pbs.twimg.com/media/second.jpg".to_owned(),
      ..Photo::default()
   });

   // Discord asks `/api/v1/statuses/{id}` for the id it reads here, and that
   // id is the only place the photo's number can reach it from.
   for discord in [false, true] {
      let html = status_page(&post, Unfurl {
         photo: Some(1),
         discord,
      });
      assert!(
         html.contains(
            r#"href="https://teapot.test/users/photos/statuses/22101716895007203333" type="application/activity+json""#
         ),
         "discord={discord}: {html}"
      );
   }
}

#[test]
fn a_status_page_has_what_messages_asks_of_a_post() {
   let html = status_page(&tweet(411, "plain", "plain text"), Unfurl::default());

   // Apple's TN3156: the post's text as the description, a `twitter:card` of
   // `summary` or `summary_large_image`, and a link of this type.
   assert!(html.contains(r#"property="og:description" content="plain text""#));
   assert!(html.contains(r#"name="twitter:card" content="summary""#));
   assert!(html.contains(r#"type="application/activity+json""#));
   // Not in the technote, and Messages asks for it all the same. Mastodon's
   // and X's own pages both call a post an article, and on iOS 27.2.1 a page
   // of another type kept the plain card (#9).
   assert!(html.contains(r#"property="og:type" content="article""#));
}

/// A post with one photo.
fn photo_post(id: i64) -> Tweet {
   let mut post = tweet(id, "photos", "photo text");
   post.photos.push(Photo {
      url: "https://pbs.twimg.com/media/photo.jpg".to_owned(),
      width: 2048,
      height: 1536,
      ..Photo::default()
   });
   post
}

#[test]
fn a_photo_post_has_what_messages_asks_of_a_post_too() {
   let html = status_page(&photo_post(414), Unfurl::default());

   // What a post without a photo has, with the large card in place of the
   // small one. The photo is the picture, and the text is still the post.
   assert!(html.contains(r#"property="og:description" content="photo text""#));
   assert!(html.contains(r#"name="twitter:card" content="summary_large_image""#));
   assert!(html.contains(r#"type="application/activity+json""#));
   assert!(html.contains(r#"property="og:type" content="article""#));
   assert!(html.contains(r#"property="og:image" content="https://pbs.twimg.com/media/photo.jpg""#));
   // Messages reads the first type a page gives, so there is only the one.
   assert_eq!(html.matches(r#"property="og:type""#).count(), 1, "{html}");
}

#[test]
fn a_post_is_an_article_whatever_picture_it_shows() {
   let mut gif_post = tweet(415, "gifs", "animated");
   gif_post.gifs.push(Gif {
      url:      "https://video.twimg.com/tweet_video/animation.mp4".to_owned(),
      thumb:    "https://pbs.twimg.com/tweet_video_thumb/animation.jpg".to_owned(),
      alt_text: String::new(),
      width:    400,
      height:   400,
   });

   let mut card_post = tweet(416, "links", "a link");
   card_post.card = Some(Card {
      kind: CardKind::SummaryLarge,
      url: "https://example.com/story".to_owned(),
      title: "A story".to_owned(),
      image: "https://pbs.twimg.com/card_img/1/story?format=jpg&name=800x419".to_owned(),
      ..Card::default()
   });

   // Its own text, and the photo of the post it quotes.
   let mut quoting = tweet(417, "outer", "look at this");
   quoting.quote = Some(Box::new(photo_post(418)));

   let mut video_post = tweet(420, "videos", "a video");
   video_post.video = Some(video());

   for post in [
      photo_post(419),
      gif_post,
      card_post,
      quoting,
      video_post,
      quoted_video_tweet(),
   ] {
      for html in [
         status_page(&post, Unfurl::default()),
         render_tweet_embed(&post, &test_config(), false, &Prefs::default()).into_string(),
      ] {
         let who = &post.user.username;
         assert!(
            html.contains(r#"property="og:type" content="article""#),
            "{who}: {html}"
         );
         assert!(
            html.contains(r#"name="twitter:card" content="summary_large_image""#),
            "{who}: {html}"
         );
         assert_eq!(html.matches(r#"property="og:type""#).count(), 1, "{who}");
         assert_eq!(html.matches(r#"twitter:card""#).count(), 1, "{who}");
      }
   }
}

#[test]
fn a_video_post_has_what_messages_asks_of_a_post_while_keeping_video_tags() {
   let mut post = tweet(420, "videos", "a video");
   post.video = Some(video());

   let html = status_page(&post, Unfurl::default());
   // Apple Messages needs `article`, `summary_large_image`, the activity link,
   // and the post text to render a video post with its text and author icon (#9).
   assert!(html.contains(r#"property="og:description" content="a video""#));
   assert!(html.contains(r#"property="og:type" content="article""#));
   assert!(html.contains(r#"name="twitter:card" content="summary_large_image""#));
   assert!(html.contains(r#"type="application/activity+json""#));
   assert_eq!(html.matches(r#"property="og:type""#).count(), 1, "{html}");
   assert_eq!(html.matches(r#"twitter:card""#).count(), 1, "{html}");

   // The poster frame is used for both OG and Twitter images (no bogus "0").
   assert!(html.contains(
      r#"property="og:image" content="https://pbs.twimg.com/ext_tw_video_thumb/thumb.jpg""#
   ));
   assert!(html.contains(
      r#"property="twitter:image" content="https://pbs.twimg.com/ext_tw_video_thumb/thumb.jpg""#
   ));
   assert!(!html.contains(r#"property="twitter:image" content="0""#));

   // Inline video playback tags stay in place for iMessage, Discord OG
   // fallback, and Mastodon (`twitter:player`).
   assert!(html.contains(r#"property="og:video:type" content="video/mp4""#));
   assert!(html.contains(
      r#"property="og:video" content="https://video.twimg.com/ext_tw_video/1/pu/vid/720x1280/video.mp4?tag=12""#
   ));
   assert!(
      html.contains(r#"name="twitter:player" content="https://teapot.test/i/videos/tweet/420""#)
   );
   assert!(html.contains(
      r#"name="twitter:player:stream" content="https://video.twimg.com/ext_tw_video/1/pu/vid/720x1280/video.mp4?tag=12""#
   ));
   assert!(html.contains(r#"name="twitter:player:stream:content_type" content="video/mp4""#));

   // Discord takes its own activity path (bypassing CDN cache), keeping its
   // `player` card and ActivityPub status link untouched.
   let discord = status_page(&post, DISCORD);
   assert!(discord.contains(r#"property="twitter:card" content="player""#));
   assert!(discord.contains(r#"type="application/activity+json""#));
   assert!(!discord.contains(r#"property="og:video""#));
}

#[test]
fn a_video_without_mp4_still_declares_a_card_and_article_type() {
   let mut hls_only = tweet(421, "hls", "stream only");
   hls_only.video = Some(Video {
      thumb: "https://pbs.twimg.com/ext_tw_video_thumb/hls.jpg".to_owned(),
      variants: vec![VideoVariant {
         content_type: VideoType::M3u8,
         url:          "https://video.twimg.com/ext_tw_video/1/pl/master.m3u8".to_owned(),
         bitrate:      0,
         resolution:   0,
      }],
      ..Video::default()
   });
   let html = status_page(&hls_only, Unfurl::default());
   assert!(html.contains(r#"property="og:type" content="article""#));
   assert!(html.contains(r#"name="twitter:card" content="summary_large_image""#));
   assert!(html.contains(
      r#"property="og:image" content="https://pbs.twimg.com/ext_tw_video_thumb/hls.jpg""#
   ));
   assert!(html.contains(
      r#"property="twitter:image" content="https://pbs.twimg.com/ext_tw_video_thumb/hls.jpg""#
   ));
   assert!(!html.contains(r#"property="og:video""#));

   // Neither MP4 nor poster thumbnail: falls back to author avatar + summary.
   let mut bare = tweet(422, "bare", "bare video");
   bare.video = Some(Video::default());
   let bare_html = status_page(&bare, Unfurl::default());
   assert!(bare_html.contains(r#"property="og:type" content="article""#));
   assert!(bare_html.contains(r#"name="twitter:card" content="summary""#));
   assert!(bare_html.contains(
      r#"property="og:image" content="https://pbs.twimg.com/profile_images/avatar.jpg""#
   ));
}

#[test]
fn a_mixed_photo_and_video_post_keeps_real_images_without_bogus_twitter_image() {
   let mut mixed = photo_post(423);
   mixed.video = Some(video());

   let html = status_page(&mixed, Unfurl::default());
   assert!(html.contains(r#"property="og:type" content="article""#));
   assert!(html.contains(r#"name="twitter:card" content="summary_large_image""#));
   assert!(html.contains(r#"property="og:image" content="https://pbs.twimg.com/media/photo.jpg""#));
   assert!(
      html.contains(r#"property="twitter:image" content="https://pbs.twimg.com/media/photo.jpg""#)
   );
   assert!(!html.contains(r#"property="twitter:image" content="0""#));
   assert!(html.contains(r#"property="og:video:type" content="video/mp4""#));
}

#[test]
fn a_post_without_media_is_pictured_by_its_author() {
   let post = tweet(412, "plain", "plain text");
   let avatar = "https://pbs.twimg.com/profile_images/avatar.jpg";

   let html = status_page(&post, Unfurl::default());
   assert!(html.contains(&format!(r#"property="og:image" content="{avatar}""#)));
   assert!(html.contains(&format!(r#"property="twitter:image" content="{avatar}""#)));
   // One picture, shown as a thumbnail beside the text.
   assert_eq!(html.matches(r#"property="og:image" content="#).count(), 1);
   assert!(html.contains(r#"name="twitter:card" content="summary""#));

   // The embed page describes the same post with the same tags.
   let embed = render_tweet_embed(&post, &test_config(), false, &Prefs::default()).into_string();
   assert!(embed.contains(&format!(r#"property="og:image" content="{avatar}""#)));

   // A reader who asked for media through this instance gets the picture
   // through it too.
   let proxying = Prefs {
      proxy_media: true,
      ..Prefs::default()
   };
   let proxied = render_status_page(
      &post,
      &html! {},
      &proxying,
      &test_config(),
      "plain",
      "412",
      Unfurl::default(),
   )
   .into_string();
   let through_instance = formatters::join_base(
      "https://teapot.test",
      &formatters::get_pic_url(avatar, true, true),
   );
   assert!(through_instance.starts_with("https://teapot.test/pic/"));
   assert!(proxied.contains(&format!(
      r#"property="og:image" content="{through_instance}""#
   )));
}

#[test]
fn an_author_without_a_picture_leaves_a_post_without_one() {
   let mut post = tweet(413, "plain", "plain text");
   post.user.user_pic.clear();

   let html = status_page(&post, Unfurl::default());
   assert!(!html.contains(r#"property="og:image""#), "{html}");
   assert!(!html.contains(r#"property="twitter:image""#), "{html}");
   assert!(html.contains(r#"name="twitter:card" content="summary""#));
}

#[test]
fn activity_payload_matches_discord_mastodon_shape() {
   let mut tweet = tweet(404, "photos", "hello\nworld");
   tweet.stats.replies = 2;
   tweet.stats.retweets = 3;
   tweet.stats.likes = 4;
   tweet.stats.views = 5;
   tweet.stats.bookmarks = 6;
   tweet.lang = "en".to_owned();
   tweet.photos.extend([
      Photo {
         url: "https://pbs.twimg.com/media/one.jpg".to_owned(),
         width: 2048,
         height: 1536,
         ..Photo::default()
      },
      Photo {
         url: "https://pbs.twimg.com/media/two.jpg".to_owned(),
         width: 1024,
         height: 2048,
         ..Photo::default()
      },
   ]);

   let activity = build_activity_pub(&tweet, &test_config());

   assert_eq!(activity.id, "404");
   assert_eq!(activity.url, "https://x.com/photos/status/404");
   assert_eq!(activity.language, "en");
   assert_eq!(activity.media_attachments.len(), 2);
   assert_eq!(activity.media_attachments[0].preview_url, None);
   assert_eq!(
      activity.media_attachments[1]
         .meta
         .as_ref()
         .map(|meta| (meta.original.width, meta.original.height)),
      Some((1024, 2048))
   );
   assert!(activity.content.contains("hello<br>︀︀world<br><br><b>"));
   assert!(activity.content.contains("in_reply_to=404"));
   assert!(activity.content.contains("tweet_id=404"));
   assert!(activity.content.contains("🔖 6"));
   assert_eq!(activity.account.avatar, activity.account.avatar_static);
   assert_eq!(activity.account.url, "https://x.com/photos");
   assert_eq!(activity.account.uri, "https://x.com/photos");
   assert!(activity.card.is_none());
   assert!(activity.poll.is_none());
}

#[test]
fn activity_media_with_missing_dimensions_uses_finite_fallback() {
   let mut tweet = tweet(405, "photos", "photo");
   tweet.photos.push(Photo {
      url: "https://pbs.twimg.com/media/no-size.jpg".to_owned(),
      ..Photo::default()
   });

   let activity = build_activity_pub(&tweet, &test_config());
   let dimensions = &activity.media_attachments[0]
      .meta
      .as_ref()
      .unwrap()
      .original;
   assert_eq!((dimensions.width, dimensions.height), (1200, 675));
   assert!(dimensions.aspect.is_finite());
}

#[test]
fn best_dimensions_parse_non_widescreen_video_url() {
   assert_eq!(video().best_dimensions(), (720, 1280));
}

#[test]
fn the_configured_reply_order_is_the_one_a_visitor_starts_on() {
   let mut config = test_config();
   assert_eq!(Prefs::with_defaults(&config).reply_sort, "relevance");

   config.preferences.reply_sort = "likes".to_owned();
   let prefs = Prefs::with_defaults(&config);
   assert_eq!(prefs.resolved_reply_sort(None), "likes");
   assert_eq!(
      Prefs::reply_ranking_mode(prefs.resolved_reply_sort(None)),
      "Likes"
   );
   // A link that names an order still wins over the site's.
   assert_eq!(prefs.resolved_reply_sort(Some("relevance")), "relevance");

   config.preferences.reply_sort = "newest".to_owned();
   assert_eq!(Prefs::with_defaults(&config).reply_sort, "relevance");
}

#[test]
fn a_thread_feed_is_asked_for_by_likes_only_where_the_pages_are() {
   let mut config = test_config();
   assert_eq!(Prefs::thread_ranking_mode(&config), "Relevance");

   config.preferences.reply_sort = "likes".to_owned();
   assert_eq!(Prefs::thread_ranking_mode(&config), "Likes");

   // By date the continuation of a busy thread is not on the first page.
   config.preferences.reply_sort = "recency".to_owned();
   assert_eq!(Prefs::thread_ranking_mode(&config), "Relevance");
}

#[test]
fn a_post_embed_is_a_card_whose_links_leave_the_frame() {
   let config = test_config();
   let html = render_tweet_embed(
      &tweet(100, "author", "a post"),
      &config,
      false,
      &Prefs::default(),
   )
   .into_string();

   // The card, and under it the way to the post on this instance.
   assert!(html.contains(r#"<div class="embed-wrapper"><div class="tweet-embed">"#));
   assert!(
      html.contains(
         r#"<a class="embed-footer" href="/author/status/100">Read more on teapot.test</a>"#
      ),
      "{html}"
   );
   assert!(html.contains(r#"<link rel="canonical" href="https://teapot.test/author/status/100">"#));
   // Followed inside the frame, a link would load the site in the frame.
   assert!(html.contains(r#"<base target="_blank">"#));
   // The script that reports the card's height to the page framing it.
   assert!(html.contains(r#"<script src="/js/embedResize.js?teapawt=1" defer=""></script>"#));
   assert!(html.contains(super::super::layout::CLEAN_CSS));
   // Nothing here is inline: the site's policy only runs its own scripts.
   assert!(!html.contains("<script>"));
}

#[test]
fn an_embed_is_drawn_in_the_theme_it_was_asked_for() {
   let config = test_config();
   let plain = render_tweet_embed(
      &tweet(100, "author", "a post"),
      &config,
      false,
      &Prefs::default(),
   )
   .into_string();
   assert!(!plain.contains("/css/themes/"));

   let themed = Prefs {
      theme: "Twitter Dark".to_owned(),
      ..Prefs::default()
   };
   let dark =
      render_tweet_embed(&tweet(100, "author", "a post"), &config, false, &themed).into_string();
   assert!(
      dark.contains(r#"href="/css/themes/twitter_dark.css?"#),
      "{dark}"
   );
}

#[test]
fn a_video_embed_links_back_to_its_post() {
   let post = quoted_video_tweet();
   let html = render_video_embed(&post, &test_config(), &Prefs::default()).into_string();
   assert!(html.contains(r#"<div class="embed-video"><video "#));
   assert!(html.contains(
      r#"<a class="video-overlay-link" href="/outer/status/100">Watch on teapot.test</a>"#
   ));
   assert!(html.contains(r#"<base target="_blank">"#));
   assert!(html.contains("/js/embedResize.js"));
}

#[test]
fn an_embed_that_cannot_show_its_post_says_so_in_the_frame() {
   let html = render_error_embed(
      &test_config(),
      &Prefs::default(),
      "That post has been <deleted>.",
      "/author/status/100",
   )
   .into_string();
   assert!(html.contains(r#"<div class="tweet-embed error-embed">"#));
   assert!(html.contains("That post has been &lt;deleted&gt;."));
   assert!(html.contains(
      r#"<a class="embed-footer" href="/author/status/100">Read more on teapot.test</a>"#
   ));
   assert!(html.contains(r#"<meta name="robots" content="noindex">"#));
   assert!(html.contains("/js/embedResize.js"));
}
