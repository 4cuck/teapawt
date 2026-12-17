//! Parser for X's unauthenticated embed syndication endpoint
//! (`https://cdn.syndication.twimg.com/tweet-result`).
//!
//! Used strictly as a fallback when `TweetDetail` / `TweetResultsByRestIds`
//! have no clean non-suspended accounts available. Returns the focal post,
//! its immediate parent (if any), quoted post, entities, photos, videos/GIFs,
//! and basic engagement counts without spending any X session quota.

use std::f64::consts::PI;

use serde::Deserialize;
use time::{
   OffsetDateTime,
   format_description::well_known::Rfc3339,
};

use super::{
   entity::parse_entities_from,
   media::parse_media,
};
use crate::{
   api::schema::{
      Entities,
      ExtendedEntities,
      MediaItem,
      TweetLegacy,
   },
   error::{
      Error,
      Result,
   },
   types::{
      Chain,
      Conversation,
      Photo,
      Tweet,
      TweetStats,
      User,
      VerifiedType,
      Video,
      VideoType,
      VideoVariant,
   },
};

const SYNDICATION_BASE: &str = "https://cdn.syndication.twimg.com/tweet-result";

/// Compute X's `widgets.js` syndication token for `tweet_id`:
/// `((Number(id) / 1e15) * Math.PI).toString(36).replace(/(0+|\.)/g, "")`.
#[must_use]
pub fn syndication_token(tweet_id: &str) -> Option<String> {
   let numeric = tweet_id.parse::<u64>().ok()?;
   let val = (numeric as f64 / 1e15) * PI;
   if !val.is_finite() || val <= 0.0 {
      return None;
   }
   const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
   let mut int_part = val.trunc() as u64;
   let mut frac = val.fract();
   let mut int_chars = Vec::new();
   while int_part > 0 {
      int_chars.push(DIGITS[(int_part % 36) as usize] as char);
      int_part /= 36;
   }
   int_chars.reverse();

   let mut out = String::with_capacity(20);
   for ch in int_chars {
      if ch != '0' {
         out.push(ch);
      }
   }
   for _ in 0..12 {
      frac *= 36.0;
      let digit = (frac.trunc() as usize).min(35);
      let ch = DIGITS[digit] as char;
      if ch != '0' {
         out.push(ch);
      }
      frac -= digit as f64;
   }
   (!out.is_empty()).then_some(out)
}

/// Build the `cdn.syndication.twimg.com/tweet-result` URL for `tweet_id`.
#[must_use]
pub fn syndication_url(tweet_id: &str) -> Option<String> {
   let token = syndication_token(tweet_id)?;
   Some(format!("{SYNDICATION_BASE}?id={tweet_id}&lang=en&token={token}"))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SynTweet {
   __typename:                Option<String>,
   id_str:                    Option<String>,
   text:                      Option<String>,
   created_at:                Option<String>,
   lang:                      Option<String>,
   favorite_count:            i64,
   conversation_count:        i64,
   possibly_sensitive:        bool,
   in_reply_to_status_id_str: Option<String>,
   in_reply_to_screen_name:   Option<String>,
   user:                      Option<SynUser>,
   entities:                  Option<Entities>,
   #[serde(rename = "mediaDetails")]
   media_details:             Option<Vec<MediaItem>>,
   photos:                    Option<Vec<SynPhoto>>,
   video:                     Option<SynVideo>,
   quoted_tweet:              Option<Box<Self>>,
   parent:                    Option<Box<Self>>,
   note_tweet:                Option<SynNoteTweet>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SynUser {
   id_str:                  Option<String>,
   screen_name:             Option<String>,
   name:                    Option<String>,
   profile_image_url_https: Option<String>,
   is_blue_verified:        bool,
   verified_type:           Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SynPhoto {
   url:    String,
   width:  i32,
   height: i32,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SynVideo {
   #[serde(rename = "durationMs")]
   duration_ms: i32,
   poster:      String,
   variants:    Vec<SynVideoVariant>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SynVideoVariant {
   #[serde(rename = "type")]
   content_type: String,
   src:          String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SynNoteTweet {
   text: Option<String>,
}

/// Parse a `cdn.syndication.twimg.com/tweet-result` JSON payload into a
/// [`Conversation`] (focal post + optional parent in `before`).
pub fn parse_syndication_conversation(bytes: &[u8]) -> Result<Conversation> {
   let raw: SynTweet = serde_json::from_slice(bytes)
      .map_err(|err| Error::Internal(format!("Syndication parse error: {err}")))?;

   if raw.__typename.as_deref() == Some("TweetTombstone") {
      return Err(Error::TweetNotFound("Tweet is unavailable".into()));
   }

   let tweet = parse_syn_tweet(&raw, 0)?;
   let before = raw
      .parent
      .as_deref()
      .and_then(|parent| parse_syn_tweet(parent, 1).ok())
      .map(|parent| {
         Chain {
            content: vec![parent],
            ..Chain::default()
         }
      })
      .unwrap_or_default();

   Ok(Conversation {
      tweet,
      before,
      ..Conversation::default()
   })
}

fn parse_syn_tweet(raw: &SynTweet, depth: u8) -> Result<Tweet> {
   let id = raw
      .id_str
      .as_deref()
      .and_then(|val| val.parse::<i64>().ok())
      .filter(|&val| val > 0)
      .ok_or_else(|| Error::TweetNotFound("Tweet not found in syndication response".into()))?;

   let user = raw.user.as_ref().map(parse_syn_user).unwrap_or_default();
   let time = raw
      .created_at
      .as_deref()
      .and_then(|ts| OffsetDateTime::parse(ts, &Rfc3339).ok());

   let mut text = raw
      .note_tweet
      .as_ref()
      .and_then(|note| note.text.as_deref())
      .filter(|note| !note.is_empty())
      .or(raw.text.as_deref())
      .unwrap_or_default()
      .to_owned();

   let entities = raw
      .entities
      .as_ref()
      .map(parse_entities_from)
      .unwrap_or_default();

   // Reuse the existing `parse_media` pipeline when `mediaDetails` is present.
   let legacy_for_media = TweetLegacy {
      extended_entities: raw.media_details.as_ref().map(|items| {
         ExtendedEntities {
            media: items.iter().map(clone_media_item).collect(),
         }
      }),
      ..TweetLegacy::default()
   };
   let parsed_media = parse_media(&legacy_for_media);
   for url in &parsed_media.strip_urls {
      if !url.is_empty() {
         text = text.replace(url, "");
      }
   }
   text = text.trim().to_owned();

   let mut photos = parsed_media.photos;
   if photos.is_empty()
      && let Some(ref syn_photos) = raw.photos
   {
      for photo in syn_photos {
         if !photo.url.is_empty() {
            photos.push(Photo {
               url:      photo.url.clone(),
               alt_text: String::new(),
               width:    photo.width,
               height:   photo.height,
            });
         }
      }
   }

   let mut video = parsed_media.video;
   if video.is_none()
      && parsed_media.gifs.is_empty()
      && let Some(ref syn_vid) = raw.video
      && !syn_vid.variants.is_empty()
   {
      let variants: Vec<VideoVariant> = syn_vid
         .variants
         .iter()
         .filter(|var| !var.src.is_empty())
         .map(|var| {
            let content_type = if var.content_type.contains("mpegURL") {
               VideoType::M3u8
            } else {
               VideoType::Mp4
            };
            let resolution = Video::dimensions_from_url(&var.src).map_or(0, |(_, h)| h);
            VideoVariant {
               content_type,
               url: var.src.clone(),
               bitrate: 0,
               resolution,
            }
         })
         .collect();
      if !variants.is_empty() {
         let best_url = variants
            .iter()
            .filter(|var| matches!(var.content_type, VideoType::Mp4))
            .max_by_key(|var| var.resolution)
            .or_else(|| variants.first())
            .map(|var| var.url.clone())
            .unwrap_or_default();
         let playback_type = if variants
            .iter()
            .any(|var| matches!(var.content_type, VideoType::Mp4))
         {
            VideoType::Mp4
         } else {
            VideoType::M3u8
         };
         video = Some(Video {
            duration_ms: syn_vid.duration_ms,
            url: best_url,
            thumb: syn_vid.poster.clone(),
            available: true,
            playback_type,
            variants,
            ..Video::default()
         });
      }
   }

   let reply_id = raw
      .in_reply_to_status_id_str
      .as_deref()
      .and_then(|val| val.parse::<i64>().ok())
      .unwrap_or(0);
   let reply = raw
      .in_reply_to_screen_name
      .as_deref()
      .filter(|name| !name.is_empty())
      .map(|name| vec![name.to_owned()])
      .unwrap_or_default();

   let quote = if depth < 2 {
      raw.quoted_tweet
         .as_deref()
         .and_then(|qt| parse_syn_tweet(qt, depth + 1).ok())
         .map(Box::new)
   } else {
      None
   };

   Ok(Tweet {
      id,
      thread_id: id,
      reply_id,
      user,
      text,
      time,
      reply,
      available: true,
      syndicated: true,
      stats: TweetStats {
         replies: raw.conversation_count,
         likes: raw.favorite_count,
         ..TweetStats::default()
      },
      quote,
      gifs: parsed_media.gifs,
      video,
      additional_videos: parsed_media.additional_videos,
      photos,
      attribution: parsed_media.attribution,
      sensitive: raw.possibly_sensitive,
      entities,
      lang: raw.lang.clone().unwrap_or_default(),
      ..Tweet::default()
   })
}

fn parse_syn_user(raw: &SynUser) -> User {
   let verified_type = match raw.verified_type.as_deref() {
      Some("Business") => VerifiedType::Business,
      Some("Government") => VerifiedType::Government,
      _ if raw.is_blue_verified => VerifiedType::Blue,
      _ => VerifiedType::None,
   };
   User {
      id: raw.id_str.clone().unwrap_or_default(),
      username: raw.screen_name.clone().unwrap_or_default(),
      fullname: raw.name.clone().unwrap_or_default(),
      user_pic: raw
         .profile_image_url_https
         .as_deref()
         .unwrap_or_default()
         .replace("_normal", "_400x400"),
      verified_type,
      ..User::default()
   }
}

fn clone_media_item(item: &MediaItem) -> MediaItem {
   MediaItem {
      media_type:             item.media_type,
      media_url_https:        item.media_url_https.clone(),
      original_info:          item.original_info.as_ref().map(|info| {
         crate::api::schema::MediaOriginalInfo {
            width:  info.width,
            height: info.height,
         }
      }),
      url:                    item.url.clone(),
      expanded_url:           item.expanded_url.clone(),
      video_info:             item.video_info.as_ref().map(|vi| {
         crate::api::schema::VideoInfo {
            duration_millis: vi.duration_millis,
            variants:        vi
               .variants
               .iter()
               .map(|v| {
                  crate::api::schema::VideoVariant {
                     content_type: v.content_type,
                     bitrate:      v.bitrate,
                     url:          v.url.clone(),
                  }
               })
               .collect(),
         }
      }),
      ext_media_availability: item.ext_media_availability.as_ref().map(|av| {
         crate::api::schema::MediaAvailability {
            status: av.status.clone(),
            reason: av.reason.clone(),
         }
      }),
      additional_media_info:  None,
      ext_alt_text:           item.ext_alt_text.clone(),
      grok_post_id:           item.grok_post_id.clone(),
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn syndication_token_produces_non_empty_base36_without_zeros() {
      let tok = syndication_token("2117276738183159915").unwrap();
      assert!(!tok.is_empty());
      assert!(!tok.contains('0'));
      assert!(!tok.contains('.'));
      assert!(syndication_token("not-a-number").is_none());
   }

   #[test]
   fn parses_syndication_reply_with_parent_and_quote() {
      let body = br#"{
         "__typename": "Tweet",
         "id_str": "2117276738183159915",
         "text": "Hello world https://t.co/abc",
         "created_at": "2026-11-02T15:24:46.000Z",
         "lang": "en",
         "favorite_count": 42,
         "conversation_count": 3,
         "in_reply_to_status_id_str": "2111153498851348807",
         "in_reply_to_screen_name": "Preda2005",
         "user": {
            "id_str": "19331948",
            "screen_name": "Preda2005",
            "name": "Marcio",
            "is_blue_verified": true,
            "profile_image_url_https": "https://pbs.twimg.com/profile_images/1/a_normal.jpg"
         },
         "parent": {
            "__typename": "Tweet",
            "id_str": "2111153498851348807",
            "text": "Parent post",
            "user": {"id_str": "19331948", "screen_name": "Preda2005", "name": "Marcio"}
         },
         "quoted_tweet": {
            "__typename": "Tweet",
            "id_str": "2117243037835509798",
            "text": "Quoted post",
            "user": {"id_str": "99", "screen_name": "dreamina_ai", "name": "Dreamina"}
         }
      }"#;

      let conv = parse_syndication_conversation(body).unwrap();
      assert_eq!(conv.tweet.id, 2_117_276_738_183_159_915);
      assert_eq!(conv.tweet.user.username, "Preda2005");
      assert!(conv.tweet.syndicated);
      assert_eq!(conv.tweet.stats.likes, 42);
      assert_eq!(conv.tweet.stats.replies, 3);
      assert_eq!(conv.tweet.reply_id, 2_111_153_498_851_348_807);
      assert_eq!(conv.before.content.len(), 1);
      assert_eq!(conv.before.content[0].text, "Parent post");
      assert_eq!(conv.tweet.quote.as_ref().unwrap().text, "Quoted post");
   }

   #[test]
   fn syndication_tombstone_returns_tweet_not_found() {
      let body = br#"{"__typename": "TweetTombstone"}"#;
      assert!(matches!(
         parse_syndication_conversation(body),
         Err(Error::TweetNotFound(_))
      ));
   }
}
