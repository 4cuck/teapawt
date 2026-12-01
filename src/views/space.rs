//! A Space: who is talking, how many came, and the audio when X has it.

use maud::{
   Markup,
   html,
};

use crate::{
   api::{
      SpaceSpeaker,
      WatchedSpace,
   },
   config::Config,
   types::{
      Prefs,
      User,
      VerifiedType,
   },
   utils::formatters,
   views::renderutils::{
      proxy_media,
      verified_icon,
   },
};

/// Render a Space's page.
#[expect(
   clippy::module_name_repetitions,
   reason = "public API name is clear and conventional"
)]
pub fn render_space(space: &WatchedSpace, config: &Config, prefs: &Prefs) -> Markup {
   // The audio is always relayed: X's stream CDN turns away a player on any
   // page that is not X's own.
   let stream = if space.m3u8.is_empty() {
      String::new()
   } else {
      formatters::get_hls_url(
         &space.m3u8,
         &config.config.hmac_key,
         config.config.base64_media,
      )
   };
   let live = space.is_live();
   let badge = html! {
       @if live {
           div class="space-live" { "LIVE" }
       } @else if let Some(length) = length_label(space) {
           div class="overlay-duration" { (length) }
       }
   };
   let proxy = proxy_media(Some(prefs));

   html! {
       div class="timeline-container space-page" {
           div class="space-panel" {
               div class="space-player" {
                   @if !stream.is_empty() && prefs.hls_playback {
                       audio class="hls" data-url=(stream) data-autoload="false" preload="none" {}
                       div class="video-overlay hls-overlay" {
                           div class="overlay-circle" { span class="overlay-triangle" {} }
                           (badge)
                       }
                   } @else if !stream.is_empty() {
                       div class="video-overlay" {
                           form method="post" action="/enablehls" {
                               input type="hidden" name="referer" value=(format!("/i/spaces/{}", space.id));
                               button type="submit" { "Enable hls playback" }
                           }
                           (badge)
                       }
                   } @else {
                       div class="video-overlay" { p { (silence(space)) } }
                   }
               }
               div class="space-info" {
                   div class="space-header" {
                       h2 class="space-title" { (space.title) }
                       div class="space-meta" {
                           @if !space.status_line.is_empty() {
                               span class=(if live { "space-state space-on-air" } else { "space-state" }) {
                                   (space.status_line)
                               }
                           }
                           // A live room's count is already in its status.
                           @if !live && space.listeners > 0 {
                               span class="listener-count" {
                                   (formatters::format_with_commas(space.listeners)) " tuned in"
                               }
                           }
                           @if let Some(ended) = space.ended.filter(|_| space.has_ended()) {
                               span class="space-ended" { "Ended " (formatters::format_tweet_time(ended)) }
                           }
                       }
                   }
                   @if !space.host.is_empty() {
                       p class="space-host" { (space.host) }
                   }
                   @if !space.speakers.is_empty() {
                       div class="space-participants" {
                           @for speaker in &space.speakers {
                               (render_speaker(speaker, config, proxy))
                           }
                       }
                   }
               }
           }
       }
   }
}

/// One line for search results and link previews.
#[must_use]
pub fn describe(space: &WatchedSpace) -> String {
   [space.host.as_str(), space.status_line.as_str()]
      .into_iter()
      .filter(|part| !part.is_empty())
      .collect::<Vec<_>>()
      .join(" · ")
}

fn render_speaker(speaker: &SpaceSpeaker, config: &Config, proxy: bool) -> Markup {
   let avatar = formatters::get_pic_url(&speaker.avatar, config.config.base64_media, proxy);
   // Only the badge is drawn from this.
   let badge = User {
      verified_type: if speaker.verified {
         VerifiedType::Blue
      } else {
         VerifiedType::None
      },
      ..User::default()
   };
   html! {
       div class="space-participant" {
           a href=(format!("/{}", speaker.username)) {
               @if !avatar.is_empty() {
                   img src=(avatar) alt=(format!("{}'s profile picture", speaker.name)) loading="lazy";
               }
               div class="participant-info" {
                   div class="participant-name" {
                       strong { (speaker.name) }
                       (verified_icon(&badge))
                       @if !speaker.role.is_empty() {
                           span class="host-badge" { (speaker.role) }
                       }
                   }
                   span class="participant-username" { "@" (speaker.username) }
               }
           }
       }
   }
}

/// How long a finished Space ran, as `1:23:45`.
fn length_label(space: &WatchedSpace) -> Option<String> {
   let millis = space.length()?.whole_milliseconds();
   i32::try_from(millis).ok().map(formatters::format_duration)
}

/// Why there is nothing to play.
fn silence(space: &WatchedSpace) -> &'static str {
   match space.state.as_str() {
      "NotStarted" => "This Space has not started yet.",
      "Canceled" => "This Space was canceled.",
      "Running" => "The audio is not available right now.",
      _ if space.has_ended() && space.replay => "The recording is not available right now.",
      _ if space.has_ended() => "This Space has ended and was not recorded.",
      _ => "There is no audio for this Space.",
   }
}

#[cfg(test)]
mod tests {
   use time::macros::datetime;

   use super::*;

   fn recorded() -> WatchedSpace {
      WatchedSpace {
         id:          "1zqKVYAQOrmxB".to_owned(),
         title:       "Building in <public>".to_owned(),
         state:       "Ended".to_owned(),
         status_line: "Replay available · 16.9K plays".to_owned(),
         host:        "Hosted by Host (@host)".to_owned(),
         listeners:   65_092,
         replays:     16_892,
         replay:      true,
         started:     Some(datetime!(2024-10-26 0:24:21 UTC)),
         ended:       Some(datetime!(2024-10-26 3:08:13 UTC)),
         speakers:    vec![
            SpaceSpeaker {
               username: "host".to_owned(),
               name:     "Host".to_owned(),
               avatar:   "https://pbs.twimg.com/profile_images/1/a_bigger.jpg".to_owned(),
               verified: true,
               role:     "Host",
            },
            SpaceSpeaker {
               username: "guest".to_owned(),
               name: "Guest".to_owned(),
               ..SpaceSpeaker::default()
            },
         ],
         m3u8:
            "https://prod-fastly-a.video.pscp.tv/Transcoding/v1/hls/k/playlist_1.m3u8?type=replay"
               .to_owned(),
      }
   }

   fn prefs(config: &Config, hls: bool) -> Prefs {
      Prefs {
         hls_playback: hls,
         ..Prefs::with_defaults(config)
      }
   }

   #[test]
   fn a_recording_plays_through_this_instance() {
      let config = Config::for_tests();
      let space = recorded();
      let page = render_space(&space, &config, &prefs(&config, true)).into_string();

      let relayed = formatters::get_hls_url(&space.m3u8, &config.config.hmac_key, false);
      assert!(relayed.starts_with("/video/hls/"));
      assert!(
         page.contains(&format!(r#"<audio class="hls" data-url="{relayed}""#)),
         "{page}"
      );
      // Nothing on the page sends the player to X's CDN itself.
      assert!(!page.contains(r#"data-url="https://"#));
      assert!(page.contains(r#"<div class="video-overlay hls-overlay">"#));
      assert!(page.contains(r#"<div class="overlay-duration">2:43:52</div>"#));
      assert!(page.contains("Building in &lt;public&gt;"));
      assert!(page.contains("Replay available · 16.9K plays"));
      assert!(page.contains("65,092 tuned in"));
      assert!(page.contains("Ended Oct 26, 2024"));
      assert!(page.contains("Hosted by Host (@host)"));
   }

   #[test]
   fn the_people_on_stage_are_listed_with_their_part() {
      let config = Config::for_tests();
      let page = render_space(&recorded(), &config, &prefs(&config, true)).into_string();
      assert!(page.contains(r#"<a href="/host">"#));
      assert!(page.contains(r#"<span class="host-badge">Host</span>"#));
      assert!(page.contains("verified-icon blue"));
      assert!(page.contains(r#"<span class="participant-username">@guest</span>"#));
      // A speaker has no badge, and one without a picture gets no image.
      assert_eq!(page.matches("host-badge").count(), 1);
      assert_eq!(page.matches("<img ").count(), 1);
   }

   #[test]
   fn playback_waits_for_the_hls_preference() {
      let config = Config::for_tests();
      let page = render_space(&recorded(), &config, &prefs(&config, false)).into_string();
      assert!(!page.contains("<audio"));
      assert!(page.contains(r#"<form method="post" action="/enablehls">"#));
      assert!(page.contains(r#"name="referer" value="/i/spaces/1zqKVYAQOrmxB""#));
   }

   #[test]
   fn a_live_space_is_marked_and_not_counted_twice() {
      let config = Config::for_tests();
      let live = WatchedSpace {
         state: "Running".to_owned(),
         status_line: "Live now · 1.2K listening".to_owned(),
         ended: None,
         ..recorded()
      };
      let page = render_space(&live, &config, &prefs(&config, true)).into_string();
      assert!(page.contains(r#"<div class="space-live">LIVE</div>"#));
      assert!(page.contains("space-on-air"));
      assert!(!page.contains("tuned in"));
      assert!(!page.contains("overlay-duration"));
   }

   #[test]
   fn a_space_with_nothing_to_play_says_why() {
      let config = Config::for_tests();
      let shown =
         |space: &WatchedSpace| render_space(space, &config, &prefs(&config, true)).into_string();
      let silent = |state: &str, replay: bool| {
         WatchedSpace {
            state: state.to_owned(),
            replay,
            m3u8: String::new(),
            ..recorded()
         }
      };
      assert!(shown(&silent("NotStarted", false)).contains("has not started yet"));
      assert!(shown(&silent("Canceled", false)).contains("was canceled"));
      assert!(shown(&silent("Ended", false)).contains("was not recorded"));
      assert!(shown(&silent("TimedOut", true)).contains("recording is not available"));
      assert!(shown(&silent("Running", false)).contains("audio is not available"));
      assert!(!shown(&silent("Ended", false)).contains("<audio"));
   }

   #[test]
   fn the_description_joins_what_is_known() {
      let space = recorded();
      assert_eq!(
         describe(&space),
         "Hosted by Host (@host) · Replay available · 16.9K plays"
      );
      let bare = WatchedSpace {
         host: String::new(),
         status_line: String::new(),
         ..recorded()
      };
      assert_eq!(describe(&bare), "");
   }
}
