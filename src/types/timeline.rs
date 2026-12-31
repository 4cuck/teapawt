use super::{
   GalleryPhoto,
   PhotoRail,
   Query,
   Tweet,
   User,
};

/// Thumbnails shown in a profile header.
const PHOTO_RAIL_LEN: usize = 10;

pub type Tweets = Vec<Tweet>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TimelineKind {
   #[default]
   Tweets,
   Replies,
   Reposts,
   Articles,
   Media,
   Livestreams,
   Search,
}

impl TimelineKind {
   pub const fn is_media(self) -> bool {
      matches!(self, Self::Media | Self::Livestreams)
   }
}

/// Generic paginated result.
#[derive(Debug, Clone, Default)]
pub struct PaginatedResult<T> {
   pub content:   Vec<T>,
   pub top:       Option<String>,
   pub bottom:    Option<String>,
   pub beginning: bool,
   pub query:     Query,
}

/// A chain of tweets (for conversation threads).
#[derive(Debug, Clone, Default)]
pub struct Chain {
   pub content:  Tweets,
   pub has_more: bool,
   pub cursor:   Option<String>,
}

impl Chain {
   pub fn contains(&self, tweet: &Tweet) -> bool {
      self.content.iter().any(|entry| entry.id == tweet.id)
   }
}

/// A conversation view (tweet + context + replies).
#[derive(Debug, Clone, Default)]
pub struct Conversation {
   pub tweet:   Tweet,
   pub before:  Chain,
   pub after:   Chain,
   pub replies: PaginatedResult<Chain>,
}

/// User timeline.
pub type Timeline = PaginatedResult<Tweets>;

/// Empty and zero bottom cursors are end markers, not requests for page one.
/// Leave all other tokens opaque (including punctuation and case).
pub fn valid_timeline_cursor(value: &str) -> bool {
   !matches!(value.trim(), "" | "0")
}

/// The post a profile cursor stands on, when the cursor carries that id.
///
/// X packs the id into the cursor as decimal text. A later page stands on an
/// older post. The same id, or a newer one, is the page already shown or the
/// first page again.
pub fn cursor_anchor(cursor: &str) -> Option<i64> {
   let token = cursor_token(cursor);
   let bytes = decode_cursor(token)?;
   let mut best: Option<(usize, i64)> = None;
   let mut i = 0;
   while i < bytes.len() {
      if !bytes[i].is_ascii_digit() {
         i += 1;
         continue;
      }
      let start = i;
      while i < bytes.len() && bytes[i].is_ascii_digit() {
         i += 1;
      }
      let len = i - start;
      if (15..=20).contains(&len)
         && best.is_none_or(|(best_len, _)| len >= best_len)
         && let Ok(id) = std::str::from_utf8(&bytes[start..i]).unwrap_or("").parse()
      {
         best = Some((len, id));
      }
   }
   best.map(|(_, id)| id)
}

/// Whether `next` keeps the reader from walking back up to the first page.
///
/// The same cursor text does not move. A cursor that names a newer post does
/// not either: that is the first page again. A new token for the same post
/// is still a continuation, which is how X refreshes a cursor without moving.
pub fn cursor_moves_down(current: &str, next: &str) -> bool {
   let current = cursor_token(current);
   let next = cursor_token(next);
   if current == next {
      return false;
   }
   match (cursor_anchor(current), cursor_anchor(next)) {
      (Some(from), Some(to)) => to <= from,
      _ => true,
   }
}

/// Drop a `originals:` / `replies:` / `v2:` tag. The cursor X returns has no colon.
fn cursor_token(cursor: &str) -> &str {
   let cursor = cursor.trim();
   match cursor.split_once(':') {
      Some((prefix, rest)) if !prefix.is_empty() && prefix.len() < 12 && !rest.is_empty() => rest,
      _ => cursor,
   }
}

fn decode_cursor(token: &str) -> Option<Vec<u8>> {
   let token = token.trim_end_matches('=');
   if token.is_empty() {
      return None;
   }
   data_encoding::BASE64URL_NOPAD
      .decode(token.as_bytes())
      .or_else(|_| data_encoding::BASE64_NOPAD.decode(token.as_bytes()))
      .ok()
}

impl Timeline {
   /// Whether the page holds a post other than the pin.
   ///
   /// X answers some accounts a profile's first page with only the pin, or
   /// with nothing at all, for a profile with thousands of posts.
   pub fn has_posts(&self) -> bool {
      self.content.iter().flatten().any(|tweet| !tweet.pinned)
   }

   /// Drop groups whose first post is a reply to someone else.
   ///
   /// Used when the profile timeline is served from `UserTweetsAndReplies`,
   /// which mixes those replies into the posts tab.
   pub fn keep_posts(&mut self) {
      self.content.retain(|group| {
         group
            .first()
            .is_none_or(|tweet| !tweet.replies_to_someone_else())
      });
   }

   /// Remove the account's pinned post from a later page.
   ///
   /// X sends that post again at the top of every cursor page. The first
   /// page is where it is shown; leaving it on a continuation repeats it
   /// each time the reader scrolls.
   pub fn drop_pins(&mut self) {
      for group in &mut self.content {
         group.retain(|tweet| !tweet.pinned);
      }
      self.content.retain(|group| !group.is_empty());
   }

   /// Keep a cursor page below the post `cursor` already reached.
   ///
   /// The pinned post is sent again on every page. Posts newer than the
   /// cursor are the first page, which X sometimes hands back for a later
   /// cursor, and a bottom cursor that does not name an older post walks
   /// back up the timeline into that page.
   pub fn confine_to_cursor(&mut self, cursor: &str) {
      self.drop_pins();
      if let Some(anchor) = cursor_anchor(cursor) {
         for group in &mut self.content {
            group.retain(|tweet| tweet.id == 0 || tweet.id <= anchor);
         }
         self.content.retain(|group| !group.is_empty());
      }
      if self
         .bottom
         .as_deref()
         .is_some_and(|next| !cursor_moves_down(cursor, next))
      {
         self.bottom = None;
      }
   }

   /// One thumbnail per post of a media timeline: first photo, else the video,
   /// GIF or card image.
   #[must_use]
   pub fn photo_rail(&self) -> PhotoRail {
      Self::rail_from(self.content.iter().flatten())
   }

   /// A partial rail for a profile kept without its media tab. A timeline
   /// can contain other people's posts, unlike the owner's media tab.
   #[must_use]
   pub fn profile_rail(&self, owner: &str) -> PhotoRail {
      if owner.is_empty() {
         return Vec::new();
      }
      Self::rail_from(self.content.iter().flatten().filter(|tweet| {
         tweet.available
            && tweet.user.id == owner
            && tweet.retweet.is_none()
            && (!tweet.photos.is_empty() || tweet.video.is_some() || !tweet.gifs.is_empty())
      }))
   }

   fn rail_from<'a>(posts: impl Iterator<Item = &'a Tweet>) -> PhotoRail {
      let mut photos = Vec::new();
      for tweet in posts {
         let url = tweet
            .photos
            .first()
            .map(|photo| photo.url.as_str())
            .or_else(|| tweet.video.as_ref().map(|video| video.thumb.as_str()))
            .or_else(|| tweet.gifs.first().map(|gif| gif.thumb.as_str()))
            .or_else(|| tweet.card.as_ref().map(|card| card.image.as_str()))
            .filter(|url| !url.is_empty());
         if let Some(url) = url {
            photos.push(GalleryPhoto {
               url:      url.to_owned(),
               tweet_id: tweet.id.to_string(),
               color:    String::new(),
            });
            if photos.len() >= PHOTO_RAIL_LEN {
               break;
            }
         }
      }
      photos
   }
}

/// User profile with tweets and photo rail.
#[derive(Debug, Clone, Default)]
pub struct Profile {
   pub user:       User,
   pub photo_rail: PhotoRail,
   pub pinned:     Option<Tweet>,
   pub tweets:     Timeline,
   /// The media page the rail was cut from, when this profile had to fetch
   /// one. Handed to the caller so the media tab can be served from it; not
   /// part of the cached profile.
   pub media:      Option<Timeline>,
}

/// Edit history for a tweet.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct EditHistory {
   pub latest:  Tweet,
   pub history: Tweets,
}

#[cfg(test)]
mod tests {
   use super::*;

   fn tweet(author: &str, reply_to: &str) -> Tweet {
      Tweet {
         user: User {
            username: author.to_owned(),
            ..User::default()
         },
         reply: (!reply_to.is_empty())
            .then(|| vec![reply_to.to_owned()])
            .unwrap_or_default(),
         text: "x".to_owned(),
         ..Tweet::default()
      }
   }

   #[test]
   fn keep_posts_drops_replies_to_other_people() {
      let mut timeline = Timeline {
         content: vec![
            vec![tweet("alice", "")],
            vec![tweet("alice", "alice")],
            vec![tweet("alice", "bob")],
         ],
         ..Timeline::default()
      };
      timeline.keep_posts();
      assert_eq!(timeline.content.len(), 2);
      assert!(timeline.content[0][0].reply.is_empty());
      assert_eq!(timeline.content[1][0].reply[0], "alice");
   }

   #[test]
   fn drop_pins_leaves_the_rest_of_a_cursor_page() {
      let mut timeline = Timeline {
         content: vec![
            vec![Tweet {
               id: 1,
               pinned: true,
               ..Tweet::default()
            }],
            vec![
               Tweet {
                  id: 2,
                  ..Tweet::default()
               },
               Tweet {
                  id: 3,
                  pinned: true,
                  ..Tweet::default()
               },
            ],
         ],
         bottom: Some("next".to_owned()),
         ..Timeline::default()
      };
      timeline.drop_pins();
      let ids: Vec<_> = timeline.content.iter().flatten().map(|tweet| tweet.id).collect();
      assert_eq!(ids, [2]);
      assert_eq!(timeline.bottom.as_deref(), Some("next"));
   }

   /// Bottom cursor of OpenAI's first page. Stands on post 2131129311134650805.
   const TOP: &str =
      "DAAHCgABHZnPQE4___QLAAIAAAATMjEzMTEyOTMxMTEzNDY1MDgwNQgAAwAAAAIAAA";
   /// A later page. Stands on post 2127923202923860274.
   const DOWN: &str =
      "DAAHCgABHZnPQE4__9cLAAIAAAATMjEyNzkyMzIwMjkyMzg2MDI3NAgAAwAAAAIAAA";
   /// Two cursors for one deep post, 2098153609234104818. The text differs.
   const SAME_A: &str =
      "DAAHCgABHZnPQE4__34LAAIAAAATMjA5ODE1MzYwOTIzNDEwNDgxOAgAAwAAAAIAAA";
   const SAME_B: &str =
      "DAAHCgABHZnPQE4__30LAAIAAAATMjA5ODE1MzYwOTIzNDEwNDgxOAgAAwAAAAIAAA";

   #[test]
   fn a_downward_cursor_names_an_older_post() {
      assert_eq!(cursor_anchor(TOP), Some(2_131_129_311_134_650_805));
      assert_eq!(cursor_anchor(DOWN), Some(2_127_923_202_923_860_274));
      assert!(cursor_moves_down(TOP, DOWN));
      assert!(!cursor_moves_down(DOWN, TOP));
      assert!(cursor_moves_down(SAME_A, SAME_B));
      assert!(!cursor_moves_down(SAME_A, SAME_A));
      assert!(cursor_moves_down("originals:plain", "originals:other"));
   }

   #[test]
   fn a_cursor_page_drops_the_pin_the_first_page_and_a_cursor_back_up() {
      let mut page = Timeline {
         content: vec![
            vec![Tweet {
               id: 2_132_557_293_476_823_050,
               pinned: true,
               ..Tweet::default()
            }],
            vec![Tweet {
               id: 2_131_102_053_875_544_569,
               ..Tweet::default()
            }],
            vec![Tweet {
               id: 2_090_000_000_000_000_000,
               ..Tweet::default()
            }],
         ],
         bottom: Some(TOP.to_owned()),
         ..Timeline::default()
      };
      page.confine_to_cursor(SAME_A);
      let ids: Vec<_> = page.content.iter().flatten().map(|tweet| tweet.id).collect();
      assert_eq!(ids, [2_090_000_000_000_000_000]);
      assert!(page.bottom.is_none());

      let mut forward = Timeline {
         content: vec![vec![Tweet {
            id: 2_131_102_053_875_544_569,
            ..Tweet::default()
         }]],
         bottom: Some(DOWN.to_owned()),
         ..Timeline::default()
      };
      forward.confine_to_cursor(TOP);
      assert_eq!(forward.content[0][0].id, 2_131_102_053_875_544_569);
      assert_eq!(forward.bottom.as_deref(), Some(DOWN));
   }
}

/// Twitter list.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct List {
   pub id:              String,
   pub name:            String,
   pub user_id:         String,
   pub username:        String,
   pub owner_name:      String,
   pub owner_verified:  Option<super::VerifiedType>,
   pub owner_followers: Option<i64>,
   pub created_at:      Option<i64>,
   pub is_private:      Option<bool>,
   pub description:     String,
   pub members:         i32,
   pub subscribers:     i32,
   pub banner:          String,
   /// Custom list image. Empty when X would show a colored list icon instead.
   pub cover:           String,
   /// Short line X already formatted, such as "73 members".
   pub members_text:    String,
   /// Short line X already formatted, such as "587 followers including @name".
   pub followers:       String,
   /// Member photos shown beside the follower line.
   pub pictures:        Vec<String>,
}
