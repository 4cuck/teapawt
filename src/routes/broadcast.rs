use axum::{
   Router,
   extract::{
      Path,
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

use crate::{
   AppState,
   api::WatchedBroadcast,
   config::Config,
   error::{
      Error,
      Result,
   },
   store::{
      GoodFor,
      KeptAnswer,
      LIVE_EVENT_FOR,
      keys as store_keys,
   },
   types::Prefs,
   utils::formatters,
   views::{
      layout,
      renderutils::proxy_media,
   },
};

pub fn router() -> Router<AppState> {
   Router::new().route("/i/broadcasts/{broadcast_id}", get(broadcast))
}

async fn broadcast(
   State(state): State<AppState>,
   jar: CookieJar,
   Path(broadcast_id): Path<String>,
) -> Result<Response> {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let broadcast = load_broadcast(&state, &broadcast_id).await?;
   let content = render_broadcast(&broadcast, &state.config, &prefs);
   let path = format!("/i/broadcasts/{broadcast_id}");
   let markup = layout::PageLayout::new(&state.config, &broadcast.title, content)
      .prefs(&prefs)
      .canonical(&format!("https://x.com{path}"))
      .referer(&path)
      .render();
   let mut response = Html(markup.into_string()).into_response();
   // Cache the upstream answer, not a visitor's player or enable-HLS form.
   // The redirect after enabling playback has to see the new preference.
   super::import::no_store(response.headers_mut());
   Ok(response)
}

async fn load_broadcast(state: &AppState, id: &str) -> Result<WatchedBroadcast> {
   let key = store_keys::broadcast(id);
   let good = GoodFor::Seconds(LIVE_EVENT_FOR);
   let old = match state
      .store
      .answer::<WatchedBroadcast>(&key, None, good)
      .await
   {
      Some(KeptAnswer::Good(page)) => return Ok(page),
      Some(KeptAnswer::Old(old)) => Some(old),
      None => None,
   };
   // Keep the stale copy for a partial refresh as well as a failed one.
   let result = state
      .store
      .fetch_after_lookup(&key, None, None, |_| true, || state.api.get_broadcast(id))
      .await;
   let page = match result {
      Ok(page) => page,
      Err(err) => return state.store.answer_instead(old, &err).ok_or(err),
   };
   Ok(restore_playlist(page, || {
      state.store.answer_instead(old, &Error::TransientUpstream)
   }))
}

/// Consult the previously saved page only when fresh metadata still says
/// there's a video. A live playlist is not a replay of the same event.
fn restore_playlist(
   mut page: WatchedBroadcast,
   previous: impl FnOnce() -> Option<WatchedBroadcast>,
) -> WatchedBroadcast {
   if page.needs_playlist()
      && let Some(previous) = previous()
      && previous.id == page.id
      && previous.state.eq_ignore_ascii_case(&page.state)
   {
      page.m3u8 = previous.m3u8;
   }
   page
}

fn render_broadcast(broadcast: &WatchedBroadcast, config: &Config, prefs: &Prefs) -> Markup {
   let thumb = if broadcast.thumb.is_empty() {
      String::new()
   } else {
      formatters::get_pic_url(
         &broadcast.thumb,
         config.config.base64_media,
         proxy_media(Some(prefs)),
      )
   };
   // Only the HLS relay rewrites the relative rendition and segment URLs.
   // The ordinary media proxy preference still applies to the thumbnail.
   let stream = if broadcast.m3u8.is_empty() {
      String::new()
   } else {
      formatters::get_hls_url(
         &broadcast.m3u8,
         &config.config.hmac_key,
         config.config.base64_media,
      )
   };
   let live = broadcast.is_live();
   let missing = broadcast.needs_playlist();
   html! {
       div class="timeline-container broadcast-page" {
           div class="broadcast-panel" {
               div class="broadcast-player" {
                   @if !stream.is_empty() && prefs.hls_playback {
                       video class="hls" poster=(thumb) data-url=(stream) data-autoload="false"
                             data-start=[live.then_some("-1")] playsinline preload="none" muted[prefs.mute_videos] {}
                       div class="video-overlay hls-overlay" {
                           div class="overlay-circle" { span class="overlay-triangle" {} }
                           @if live {
                               div class="broadcast-live" { "LIVE" }
                           }
                       }
                   } @else {
                       @if !thumb.is_empty() {
                           img src=(thumb) alt=(crate::views::renderutils::alt_text(&broadcast.title, "Broadcast"));
                       }
                       div class=(if thumb.is_empty() || missing { "timeline-header" } else { "video-overlay" }) {
                           @if !stream.is_empty() {
                               form method="post" action="/enablehls" {
                                   input type="hidden" name="referer" value=(format!("/i/broadcasts/{}", broadcast.id));
                                   button type="submit" { "Enable HLS playback" }
                               }
                               @if live {
                                   div class="broadcast-live" { "LIVE" }
                               }
                           } @else if missing {
                               @let path = format!("/i/broadcasts/{}", broadcast.id);
                               p { "The video couldn’t load." }
                               a href=(&path) rel="nofollow" { "Try again" }
                               " · "
                               a href=(format!("https://x.com{path}")) rel="noreferrer nofollow" { "Watch on X" }
                           } @else if broadcast.is_scheduled() {
                               p { "This broadcast has not started yet." }
                           } @else {
                               p { "Replay is not available" }
                           }
                       }
                   }
               }
               div class="broadcast-info" {
                   h2 class="broadcast-title" { (broadcast.title) }
                   div class="broadcast-user-row" {
                       @if !broadcast.username.is_empty() {
                           a class="broadcast-user" href=(format!("/{}", broadcast.username)) {
                               strong { (broadcast.display_name) }
                               span class="broadcast-username" { "@" (broadcast.username) }
                           }
                       }
                       div class="broadcast-meta" {
                           @if broadcast.watched > 0 {
                               span { (formatters::format_with_commas(broadcast.watched)) " views" }
                           }
                           @if live && broadcast.watching > 0 {
                               span class="broadcast-live" { (broadcast.watching) " watching" }
                           } @else if !missing && !broadcast.status_line.is_empty() {
                               span { (broadcast.status_line) }
                           }
                       }
                   }
               }
           }
       }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn replay() -> WatchedBroadcast {
      WatchedBroadcast {
         id: "2rJRYjqaenZgAn".into(),
         title: "NROL-53 Mission".into(),
         state: "Ended".into(),
         thumb: "https://video.pscp.tv/poster.jpg".into(),
         replay: true,
         m3u8:
            "https://prod-fastly-p.video.pscp.tv/Transcoding/v1/hls/test/master.m3u8?type=replay"
               .into(),
         ..WatchedBroadcast::default()
      }
   }

   #[test]
   fn only_the_same_broadcast_and_phase_can_restore_a_missing_playlist() {
      let partial = WatchedBroadcast {
         m3u8: String::new(),
         watched: 123,
         ..replay()
      };
      let restored = restore_playlist(partial.clone(), || Some(replay()));
      assert_eq!(restored.m3u8, replay().m3u8);
      assert_eq!(restored.watched, 123);
      assert!(!restored.needs_playlist());

      for previous in [
         None,
         Some(WatchedBroadcast {
            id: "other".into(),
            ..replay()
         }),
         Some(WatchedBroadcast {
            state: "Running".into(),
            ..replay()
         }),
      ] {
         assert!(restore_playlist(partial.clone(), || previous).needs_playlist());
      }
      let unrecorded = WatchedBroadcast {
         replay: false,
         ..partial
      };
      assert!(
         restore_playlist(unrecorded, || unreachable!())
            .m3u8
            .is_empty()
      );
      assert_eq!(
         restore_playlist(replay(), || unreachable!()).m3u8,
         replay().m3u8
      );
   }

   #[test]
   fn a_partial_broadcast_shows_a_retry_without_claiming_it_was_not_recorded() {
      let config = Config::for_tests();
      let mut prefs = Prefs::with_defaults(&config);
      let broadcast = WatchedBroadcast {
         m3u8: String::new(),
         status_line: "Replay available".into(),
         ..replay()
      };
      for hls in [false, true] {
         prefs.hls_playback = hls;
         let page = render_broadcast(&broadcast, &config, &prefs).into_string();
         assert!(page.contains("NROL-53 Mission"));
         assert!(page.contains("poster.jpg"));
         assert!(page.contains(r#"href="/i/broadcasts/2rJRYjqaenZgAn" rel="nofollow">Try again"#));
         assert!(page.contains(r#"href="https://x.com/i/broadcasts/2rJRYjqaenZgAn""#));
         assert!(!page.contains("<video"));
         assert!(!page.contains("/enablehls"));
         assert!(!page.contains("Replay available"));
         assert!(!page.contains("Replay is not available"));
      }
   }

   #[test]
   fn broadcasts_relay_the_playlist_regardless_of_the_thumbnail_preference() {
      let mut config = Config::for_tests();
      let mut prefs = Prefs::with_defaults(&config);
      prefs.hls_playback = true;
      let broadcast = replay();
      for encoded in [false, true] {
         config.config.base64_media = encoded;
         let playlist = formatters::get_hls_url(&broadcast.m3u8, &config.config.hmac_key, encoded);
         for proxy in [false, true] {
            prefs.proxy_media = proxy;
            let page = render_broadcast(&broadcast, &config, &prefs).into_string();
            assert!(page.contains(r#"<video class="hls""#));
            assert!(page.contains(&format!(r#"data-url="{playlist}""#)));
            assert!(page.contains("video-overlay hls-overlay"));
            assert_eq!(page.contains(r#"poster="/pic/"#), proxy);
            assert!(!page.contains("unavailable"));
            assert!(!page.contains("data-start="));
         }
      }
   }

   #[test]
   fn enabling_hls_returns_to_the_broadcast_and_live_playback_starts_at_the_edge() {
      let config = Config::for_tests();
      let mut prefs = Prefs::with_defaults(&config);
      let mut broadcast = replay();
      let page = render_broadcast(&broadcast, &config, &prefs).into_string();
      assert!(!page.contains("<video"));
      assert!(page.contains(r#"action="/enablehls""#));
      assert!(page.contains(r#"name="referer" value="/i/broadcasts/2rJRYjqaenZgAn""#));

      prefs.hls_playback = true;
      "Running".clone_into(&mut broadcast.state);
      let live = render_broadcast(&broadcast, &config, &prefs).into_string();
      assert!(live.contains(r#"data-start="-1""#));
      assert!(live.contains(">LIVE<"));
   }
}
