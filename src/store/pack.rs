//! What a stored row holds, and how it is packed.
//!
//! X's JSON for one post runs to about 6.5 KB. The fields this frontend
//! renders from are a few hundred bytes, and the posts on one account's page
//! repeat each other: the author on every post, the same hosts in every media
//! address. A row therefore holds the parsed page as one block, compressed
//! together, rather than one row per post.

use serde::{
   Deserialize,
   Serialize,
   de::DeserializeOwned,
};
use zstd::{
   bulk::{
      Compressor,
      decompress,
   },
   zstd_safe::get_frame_content_size,
};

use crate::types::{
   PhotoRail,
   Profile,
   Timeline,
   Tweet,
   Tweets,
   User,
};

/// First byte of a body: the parsed fields as JSON, compressed with zstd. A
/// body that starts with anything else was written by a build this one does
/// not know, and is read as no row.
const JSON_ZSTD: u8 = 1;

/// Slower than the default level by a fraction of a millisecond a page, for a
/// row that is written once and kept for weeks.
const LEVEL: i32 = 9;

/// Faster compression for rows kept at most a day (`answers`). Still achieves
/// ~6.5–7x compression on JSON at ~5–10x lower CPU cost than [`LEVEL`].
const LEVEL_FAST: i32 = 3;

/// Shared by the writer and reader: don't compress and store a body that
/// would be rejected on every read.
const LARGEST: usize = 8 << 20;

/// A first page of posts, as X answered it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Page {
   pub user:   User,
   /// Posts the way the timeline groups them: a thread's posts share a group.
   pub groups: Vec<Tweets>,
   /// The cursor for the page after this one.
   pub bottom: Option<String>,
   /// The photo rail, when the page was read with one.
   pub rail:   Option<PhotoRail>,
}

/// A packed [`Page`], and the size its JSON had before compression.
pub struct Packed {
   pub body: Vec<u8>,
   pub json: usize,
}

/// A different build may still be able to read an unfamiliar format or
/// schema. Only evidence of damage should cost the stored copy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnpackError {
   Unsupported,
   Corrupt,
}

impl Page {
   pub fn new(user: &User, timeline: &Timeline, rail: Option<&PhotoRail>) -> Self {
      Self {
         user:   user.clone(),
         groups: timeline.content.clone(),
         bottom: timeline.bottom.clone(),
         rail:   rail.cloned(),
      }
   }

   /// Every post on the page, in the order it is shown.
   pub fn posts(&self) -> impl Iterator<Item = &Tweet> {
      self.groups.iter().flatten()
   }

   /// The posts, as the timeline they were read from. Its top cursor is not
   /// kept: nothing asks for newer posts through it.
   pub fn into_timeline(self) -> Timeline {
      Timeline {
         content: self.groups,
         bottom: self.bottom,
         ..Timeline::default()
      }
   }

   /// The profile page this was stored from, under `user`: X's account
   /// record as it is now, which is what the header shows. `with_rail` is
   /// false for a reader that shows no photo rail.
   pub fn into_profile(mut self, user: User, with_rail: bool) -> Profile {
      let pinned = self
         .posts()
         .find(|post| user.pinned_tweet > 0 && post.id == user.pinned_tweet)
         .cloned();
      let photo_rail = self.rail.take().filter(|_| with_rail).unwrap_or_default();
      Profile {
         user,
         photo_rail,
         pinned,
         tweets: self.into_timeline(),
         media: None,
      }
   }

   /// `None` when the page cannot be written as JSON, which no page built
   /// from X's answer is.
   pub fn pack(&self) -> Option<Packed> {
      squeeze(self)
   }

   pub fn unpack(body: &[u8]) -> Result<Self, UnpackError> {
      unsqueeze(body)
   }
}

/// `value` as a row's body: JSON, compressed, behind the byte that says so.
/// `None` when it cannot be written as JSON.
pub fn squeeze<T: Serialize>(value: &T) -> Option<Packed> {
   squeeze_at(value, LEVEL)
}

/// Faster variant of [`squeeze`] for short-lived rows (`answers`).
pub fn squeeze_fast<T: Serialize>(value: &T) -> Option<Packed> {
   squeeze_at(value, LEVEL_FAST)
}

fn squeeze_at<T: Serialize>(value: &T, level: i32) -> Option<Packed> {
   let json = serde_json::to_vec(value).ok()?;
   if json.len() > LARGEST {
      return None;
   }
   let mut compressor = Compressor::new(level).ok()?;
   // Four bytes a row, checked when the row is unpacked. Memory here has
   // been caught with a bit wrong in a cached block twice in one hour; a
   // page with a bit wrong is one the store must not serve.
   compressor.include_checksum(true).ok()?;
   let frame = compressor.compress(&json).ok()?;
   let mut body = Vec::with_capacity(frame.len() + 1);
   body.push(JSON_ZSTD);
   body.extend_from_slice(&frame);
   Some(Packed {
      body,
      json: json.len(),
   })
}

/// What [`squeeze`] packed. Distinguish a broken frame or JSON document
/// from intact data that this version of `T` does not understand.
pub fn unsqueeze<T>(body: &[u8]) -> Result<T, UnpackError>
where
   T: DeserializeOwned,
{
   let (&format, frame) = body.split_first().ok_or(UnpackError::Corrupt)?;
   if format != JSON_ZSTD {
      return Err(UnpackError::Unsupported);
   }
   // The frame records the size it unpacks to, so the buffer is that size
   // and not the largest a page could be.
   let size = get_frame_content_size(frame)
      .ok()
      .flatten()
      .and_then(|size| usize::try_from(size).ok())
      .ok_or(UnpackError::Corrupt)?;
   if size > LARGEST {
      return Err(UnpackError::Unsupported);
   }
   let json = decompress(frame, size).map_err(|_| UnpackError::Corrupt)?;
   serde_json::from_slice(&json).map_err(|err| {
      if err.is_data() {
         UnpackError::Unsupported
      } else {
         UnpackError::Corrupt
      }
   })
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::types::{
      GalleryPhoto,
      TweetStats,
   };

   fn post(id: i64, text: &str) -> Tweet {
      Tweet {
         id,
         text: text.to_owned(),
         available: true,
         user: User {
            id: "44196397".to_owned(),
            username: "someone".to_owned(),
            ..User::default()
         },
         stats: TweetStats {
            replies: 3,
            retweets: 1,
            ..TweetStats::default()
         },
         ..Tweet::default()
      }
   }

   fn page() -> Page {
      Page {
         user:   User {
            id: "44196397".to_owned(),
            username: "someone".to_owned(),
            tweets: 1200,
            media: 40,
            pinned_tweet: 7,
            ..User::default()
         },
         groups: vec![vec![post(7, "pinned")], vec![
            post(30, "a thread"),
            post(31, "goes on"),
         ]],
         bottom: Some("DAABCgAB".to_owned()),
         rail:   Some(vec![GalleryPhoto {
            url:      "media/abc.jpg".to_owned(),
            tweet_id: "30".to_owned(),
            color:    String::new(),
         }]),
      }
   }

   #[test]
   fn a_page_comes_back_as_it_was_packed() {
      let packed = page().pack().unwrap();
      let read = Page::unpack(&packed.body).unwrap();
      assert_eq!(read.user.tweets, 1200);
      assert_eq!(read.user.pinned_tweet, 7);
      assert_eq!(read.posts().map(|post| post.id).collect::<Vec<_>>(), [
         7, 30, 31
      ]);
      assert_eq!(read.groups[1][1].text, "goes on");
      assert_eq!(read.groups[1][0].stats.replies, 3);
      assert_eq!(read.bottom.as_deref(), Some("DAABCgAB"));
      assert_eq!(read.rail.unwrap()[0].tweet_id, "30");
   }

   #[test]
   fn a_stored_page_is_the_profile_it_was_read_from_under_the_account_as_it_is_now() {
      let now = User {
         followers: 5000,
         ..page().user
      };
      let profile = page().into_profile(now, true);
      assert_eq!(profile.user.followers, 5000);
      assert_eq!(profile.pinned.map(|post| post.id), Some(7));
      assert_eq!(profile.photo_rail[0].tweet_id, "30");
      assert_eq!(profile.tweets.bottom.as_deref(), Some("DAABCgAB"));
      assert_eq!(
         profile
            .tweets
            .content
            .iter()
            .flatten()
            .map(|post| post.id)
            .collect::<Vec<_>>(),
         [7, 30, 31]
      );
      // A page that is not `UserTweets`' own answer is not kept again.
      assert!(profile.tweets.top.is_none());

      let unpinned = User {
         pinned_tweet: 0,
         ..page().user
      };
      let without = page().into_profile(unpinned, false);
      assert!(without.pinned.is_none());
      assert!(without.photo_rail.is_empty());
   }

   #[test]
   fn one_accounts_posts_pack_smaller_together_than_the_json_they_came_from() {
      let mut twenty = page();
      twenty.groups = (0..20)
         .map(|index| {
            vec![post(
               1000 + index,
               "the same account posting about the same things",
            )]
         })
         .collect();
      let packed = twenty.pack().unwrap();
      assert!(
         packed.body.len() * 10 < packed.json,
         "{} bytes packed from {} of JSON",
         packed.body.len(),
         packed.json
      );
   }

   #[test]
   fn an_oversized_answer_is_never_written_even_if_it_compresses_well() {
      // The JSON quotes make this one byte too large.
      assert!(squeeze_fast(&"x".repeat(LARGEST - 1)).is_none());
   }

   #[test]
   fn a_body_in_another_format_is_no_page() {
      let mut body = page().pack().unwrap().body;
      body[0] = 2;
      assert!(matches!(Page::unpack(&body), Err(UnpackError::Unsupported)));
      assert!(matches!(
         Page::unpack(&squeeze(&42).unwrap().body),
         Err(UnpackError::Unsupported)
      ));
      assert!(matches!(Page::unpack(&[]), Err(UnpackError::Corrupt)));
      assert!(matches!(
         Page::unpack(&[JSON_ZSTD, 1, 2, 3]),
         Err(UnpackError::Corrupt)
      ));
   }

   #[test]
   fn a_body_with_one_bit_wrong_is_no_page() {
      let body = page().pack().unwrap().body;
      // Every bit of a small page in turn: none may come back as a page
      // that differs from the one packed.
      let packed = serde_json::to_vec(&page()).unwrap();
      for at in 1..body.len() {
         for bit in 0..8 {
            let mut wrong = body.clone();
            wrong[at] ^= 1 << bit;
            if let Ok(read) = Page::unpack(&wrong) {
               assert_eq!(
                  serde_json::to_vec(&read).unwrap(),
                  packed,
                  "byte {at} bit {bit} changed the page and was not noticed"
               );
            }
         }
      }
   }

   #[test]
   fn a_body_cut_short_is_no_page() {
      let body = page().pack().unwrap().body;
      assert!(matches!(
         Page::unpack(&body[..body.len() / 2]),
         Err(UnpackError::Corrupt)
      ));
   }
}
