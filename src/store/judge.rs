//! Whether a stored page can stand in for X's answer.
//!
//! Three kinds of request are answered from an account's stored first page:
//!
//! - **The profile again.** X's account record carries the account's post
//!   count, its media count and its pinned post. When all three are what they
//!   were when the page was stored, the stored page is X's page: in the store's
//!   first minutes that held for 14,403 of 14,410 pages. The account record is
//!   still asked for. The posts and the photo rail are not.
//!
//!   For an account that has been silent for a week or more the account
//!   record is not asked for either. X vouched for the page at some moment,
//!   by sending it or by sending an account record that matched it, and from
//!   then the page is served unasked for a fiftieth of the time the account
//!   had been silent, up to `pageStore.quietHours`. An account that last
//!   posted a week before is asked about again after 3.4 hours.
//!
//!   The week is where the rule stops being wrong. Without it, one page in
//!   fifty-five served unasked was out of date by X's own numbers, and nearly
//!   all of those were of accounts that had posted within the week: 3% of the
//!   pages of accounts silent for under a day, 1.4% for one to seven days,
//!   and none in six hundred for longer.
//! - **The page of a post on it.** A post that had no replies when the page was
//!   stored, and answers no other post, has a page that is the post alone. X is
//!   not asked at all. One page in five that X answers is such a page.
//! - **That post's retweeters**, when it was stored with no reposts.
//!
//! The last two go by a count that can move without the store hearing of it,
//! so a copy is trusted for a tenth of the post's own age and no longer: a
//! post that drew no reply in a month is unlikely to draw one in the next
//! three days, and one posted an hour ago may well in the next.
//!
//! Neither is answered once X has shown the account closed or empty, or has
//! shown nothing of it for a day. An account that goes protected is not to be
//! read here for longer than that.
//!
//! When `pageStore.audit` is enabled, one eligible answer in fifty is
//! compared with X afterwards and the result counted in `store_minutes`.

use std::{
   collections::BTreeMap,
   fmt::Write as _,
   mem,
   sync::{
      Mutex,
      PoisonError,
   },
};

use time::OffsetDateTime;

use super::{
   name,
   pack::Page,
};
use crate::types::{
   CardKind,
   EntityKind,
   Tweet,
   UNKNOWN_COUNT,
   User,
};

const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;

/// A profile's stored page is served while it is no older than this, however
/// well its numbers match: the like and view counts on it are as old as it
/// is.
pub const PROFILE_SERVED_FOR: i64 = 7 * DAY;
/// A post stored without replies is taken to have none for this long, even
/// if it was posted a minute before.
const ALONE_AT_LEAST: i64 = 10 * 60;
/// ...and beyond that for this share of the age it had when it was stored.
const ALONE_SHARE_OF_AGE: i64 = 10;
/// A page X has just vouched for is served this long without asking X
/// anything, sharing freshness across all hostnames and conserving X quota.
pub const FRESH_FOR: i64 = 180;
/// ...and beyond that for this share of the time the account had been silent
/// when X vouched for it, as far as `pageStore.quietHours` allows...
const QUIET_SHARE: i64 = 50;
/// ...once it has been silent for this long. An account that posted more
/// lately than that is asked about every time.
const QUIET_AFTER: i64 = 7 * DAY;
/// A post's page and its retweeters are answered from the store while X has
/// shown the account open within this, by an account record or by a first
/// page of posts.
pub const POSTS_UNASKED_FOR: i64 = DAY;

/// The three numbers on X's account record that move when an account's first
/// page does: how many posts it has, how many of them carry media, and which
/// one is pinned.
///
/// The record X gives its Android app does not have the second. Two sets of
/// numbers are compared by what both have ([`Self::agree`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counts {
   pub posts:  i32,
   pub media:  i32,
   pub pinned: i64,
}

impl Counts {
   pub fn of(user: &User) -> Self {
      Self {
         posts:  column(user.tweets),
         media:  column(user.media),
         pinned: user.pinned_tweet,
      }
   }

   /// Whether nothing the two say tells them apart. A number that one of them
   /// does not have is no sign of a change: taken for one, every stored page
   /// would be read again when calls begin to go out as the Android app, and
   /// again when they stop.
   pub const fn agree(self, other: Self) -> bool {
      not_told_apart(self.posts, other.posts)
         && self.media_agrees(other)
         && self.pinned == other.pinned
   }

   /// [`Self::agree`] of the media count alone.
   pub const fn media_agrees(self, other: Self) -> bool {
      not_told_apart(self.media, other.media)
   }
}

/// [`UNKNOWN_COUNT`] as a column holds it.
const UNKNOWN: i32 = -1;

const fn not_told_apart(one: i32, other: i32) -> bool {
   one == other || one == UNKNOWN || other == UNKNOWN
}

/// A count as its `integer` column holds it.
fn column(count: i64) -> i32 {
   if count == UNKNOWN_COUNT {
      return UNKNOWN;
   }
   i32::try_from(count.max(0)).unwrap_or(i32::MAX)
}

/// What a stored first page is worth once X's account record is in hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
   /// The handle now names another account.
   Moved,
   /// The account is protected or suspended: it shows no posts.
   Closed,
   /// The three numbers match and the copy is young enough. It is X's page.
   Current,
   /// The three numbers match, but the copy is past [`PROFILE_SERVED_FOR`].
   TooOld,
   /// A number moved. `rail_stands` when the media count is known not to
   /// have.
   Changed { rail_stands: bool },
}

impl Standing {
   /// `stored` and `age` are the stored page's numbers and its age in
   /// seconds; `owner` is the account record stored with it.
   ///
   /// A new handle is a change whatever the numbers say: every post on the
   /// stored page links to the old one.
   pub fn of(owner: &User, stored: Counts, age: i64, user: &User) -> Self {
      if user.id != owner.id {
         return Self::Moved;
      }
      if user.protected || user.suspended {
         return Self::Closed;
      }
      let now = Counts::of(user);
      if !now.agree(stored) || !user.username.eq_ignore_ascii_case(&owner.username) {
         return Self::Changed {
            rail_stands: now.media == stored.media && now.media != UNKNOWN,
         };
      }
      if age > PROFILE_SERVED_FOR {
         Self::TooOld
      } else {
         Self::Current
      }
   }
}

/// When the newest thing on `page` was posted, or reposted: when the account
/// was last seen to do anything. A repost is listed with the time it was
/// reposted at.
pub fn newest(page: &Page) -> Option<i64> {
   page
      .posts()
      .filter_map(|post| post.time)
      .map(OffsetDateTime::unix_timestamp)
      .max()
}

/// How long a page may be served without asking X anything, counted from
/// `known`: the moment X last vouched for it, by sending it or by sending an
/// account record that matched it.
///
/// [`FRESH_FOR`] for any page. Longer for an account that had been silent
/// for [`QUIET_AFTER`] by then: a fiftieth of that silence, and `at_most` at
/// the longest.
pub const fn unasked_for(newest: Option<i64>, known: i64, at_most: i64) -> i64 {
   let silent = silent_for(newest, known);
   if silent < QUIET_AFTER {
      return FRESH_FOR;
   }
   let quiet = silent / QUIET_SHARE;
   let quiet = if quiet > at_most { at_most } else { quiet };
   if quiet > FRESH_FOR { quiet } else { FRESH_FOR }
}

/// How long an account had been silent at `known`, in seconds: since the
/// newest thing on its page. Nothing when no post on the page has a date.
pub const fn silent_for(newest: Option<i64>, known: i64) -> i64 {
   match newest {
      Some(posted) if posted < known => known - posted,
      _ => 0,
   }
}

/// [`silent_for`], sorted for the counters.
pub const fn silence(seconds: i64) -> &'static str {
   if seconds < 7 * DAY {
      "silent_7d"
   } else if seconds < 30 * DAY {
      "silent_30d"
   } else if seconds < 365 * DAY {
      "silent_1y"
   } else {
      "silent_older"
   }
}

/// How long ago a stored page was read from X.
pub const fn copy_age(seconds: i64) -> &'static str {
   if seconds < HOUR {
      "copy_1h"
   } else if seconds < 6 * HOUR {
      "copy_6h"
   } else if seconds < DAY {
      "copy_1d"
   } else if seconds < 3 * DAY {
      "copy_3d"
   } else if seconds < 7 * DAY {
      "copy_7d"
   } else {
      "copy_older"
   }
}

/// How old `post` was, in seconds, when the page holding it was read at
/// `fetched`.
pub const fn age_when_read(fetched: i64, post: &Tweet) -> Option<i64> {
   match post.time {
      Some(posted) => Some(fetched - posted.unix_timestamp()),
      None => None,
   }
}

/// [`age_when_read`], sorted for the counters.
pub const fn post_age(fetched: i64, post: &Tweet) -> &'static str {
   let Some(seconds) = age_when_read(fetched, post) else {
      return "post_undated";
   };
   if seconds < DAY {
      "post_1d"
   } else if seconds < 7 * DAY {
      "post_7d"
   } else if seconds < 30 * DAY {
      "post_30d"
   } else {
      "post_older"
   }
}

/// Whether a count stored `copy_age` seconds ago, on a post that was
/// `age_when_read` seconds old then, can still be gone by.
pub const fn still_counts(copy_age: i64, age_when_read: Option<i64>) -> bool {
   let trusted_for = match age_when_read {
      Some(age) if age / ALONE_SHARE_OF_AGE > ALONE_AT_LEAST => age / ALONE_SHARE_OF_AGE,
      _ => ALONE_AT_LEAST,
   };
   copy_age <= trusted_for
}

/// How a stored page's posts compare with the posts X has just sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match {
   /// The newest post is the same post.
   pub newest: bool,
   /// Every post is the same post, in the same place.
   pub all:    bool,
}

/// The pin is left out of the comparison: it is one of the three numbers, and
/// X sends it on some answers and not on others.
pub fn same_posts(stored: &Page, live: &Page) -> Match {
   let mut ours = unpinned(stored);
   let mut theirs = unpinned(live);
   let newest = match (ours.next(), theirs.next()) {
      (Some(mine), Some(yours)) => mine == yours,
      (None, None) => true,
      _ => false,
   };
   Match {
      newest,
      all: newest && ours.eq(theirs),
   }
}

fn unpinned(page: &Page) -> impl Iterator<Item = i64> {
   page.posts().filter(|post| !post.pinned).map(|post| post.id)
}

/// The account's own post `id` on `page`.
///
/// A repost is listed under its own id and links to the original, on the
/// original author's handle, so it is never the post an address names.
pub fn find(page: &Page, id: i64) -> Option<&Tweet> {
   page
      .posts()
      .find(|post| post.id == id && post.retweet.is_none() && post.user.id == page.user.id)
}

/// Whether the page for `post` shows `post` and nothing else: no replies
/// under it, and nothing above it that it answers.
pub const fn stands_alone(post: &Tweet) -> bool {
   post.available
      && post.stats.replies == 0
      && post.reply_id == 0
      && post.reply.is_empty()
      && !post.has_thread
}

/// Whether `post`'s own page shows something its place on a timeline does
/// not, which only the call for that page brings: a quoted post X withheld
/// from the timeline and is asked for again, the state of a Space or a
/// broadcast, or an article's preview.
pub fn needs_its_own_call(post: &Tweet) -> bool {
   let withheld_quote = post
      .quote
      .as_ref()
      .is_some_and(|quote| !quote.available && quote.id != 0);
   let live_card = post.card.as_ref().is_some_and(|card| {
      matches!(
         card.kind,
         CardKind::Audiospace | CardKind::Broadcast | CardKind::Periscope
      )
   });
   let article = post
      .entities
      .iter()
      .any(|entity| entity.kind == EntityKind::Url && entity.url.contains("/article/"));
   withheld_quote || live_card || article
}

/// Whether the list of accounts that reposted `post` is empty.
pub const fn has_no_reposts(post: &Tweet) -> bool {
   post.available && post.stats.retweets == 0
}

/// Counts since they were last taken.
#[derive(Default)]
pub struct Tally(Mutex<BTreeMap<(&'static str, &'static str), u64>>);

impl Tally {
   pub fn add(&self, name: &'static str) {
      self.add_many(name, "", 1);
   }

   pub fn add_n(&self, name: &'static str, count: u64) {
      self.add_many(name, "", count);
   }

   /// Counted under `name`, and again under `name` sorted into `bucket`.
   pub fn sorted(&self, name: &'static str, bucket: &'static str) {
      self.add_many(name, "", 1);
      self.add_many(name, bucket, 1);
   }

   /// Counted under `name` sorted into `bucket` only: for a second way of
   /// sorting something [`sorted`](Self::sorted) has already counted.
   pub fn also(&self, name: &'static str, bucket: &'static str) {
      self.add_many(name, bucket, 1);
   }

   fn add_many(&self, name: &'static str, bucket: &'static str, count: u64) {
      *self
         .0
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .entry((name, bucket))
         .or_default() += count;
   }

   /// Everything counted since the last call, keyed `name` or `name.bucket`.
   pub fn take(&self) -> BTreeMap<String, u64> {
      let counted = mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner));
      counted
         .into_iter()
         .map(|((name, bucket), count)| {
            if bucket.is_empty() {
               (name.to_owned(), count)
            } else {
               (format!("{name}.{bucket}"), count)
            }
         })
         .collect()
   }
}

/// One line for the log from a minute of counts.
pub fn summary(counts: &BTreeMap<String, u64>) -> String {
   let of = |name: &str| counts.get(name).copied().unwrap_or(0);
   let mut line = String::new();
   let unasked = of(name::PROFILE_SERVED_FRESH) + of(name::PROFILE_SERVED_QUIET);
   let x_failed = of(name::PROFILE_SERVED_X_REFUSED)
      + of(name::PROFILE_SERVED_X_FAILED)
      + of(name::PROFILE_SERVED_OLD);
   let _ = write!(
      line,
      "served {} of {} profile first pages without the posts call, {} of them without asking X at \
       all ({} had changed, {} had no stored page)",
      of(name::PROFILE_SERVED) + unasked + x_failed,
      of(name::PROFILE_ASKED),
      unasked,
      of(name::PROFILE_CHANGED),
      of(name::PROFILE_NO_COPY) + of(name::PROFILE_NO_ACCOUNT),
   );
   if x_failed > 0 {
      let _ = write!(line, "; {x_failed} of those because X refused or failed");
   }
   if of(name::RECORD_ASKED) > 0 {
      let _ = write!(
         line,
         "; {} of {} account records for other tabs without an account-record call",
         of(name::RECORD_SERVED),
         of(name::RECORD_ASKED),
      );
   }
   let _ = write!(
      line,
      "; {} of {} post pages without X ({} not on a stored page, {} need X)",
      of(name::POST_SERVED),
      of(name::POST_ASKED),
      of(name::POST_ABSENT) + of(name::POST_NO_COPY) + of(name::POST_NO_ACCOUNT),
      of(name::POST_NEEDS_X)
         + of(name::POST_TOO_OLD)
         + of(name::POST_CLOSED)
         + of(name::POST_UNHEARD),
   );
   let _ = write!(
      line,
      "; {} of {} retweeters pages without X",
      of(name::REPOSTERS_SERVED),
      of(name::REPOSTERS_ASKED),
   );
   let answers_asked = of(name::THREAD_ASKED)
      + of(name::PEOPLE_ASKED)
      + of(name::TAB_ASKED)
      + of(name::OTHER_ASKED);
   if answers_asked > 0 {
      let answers_served = of(name::THREAD_SERVED)
         + of(name::PEOPLE_SERVED)
         + of(name::TAB_SERVED)
         + of(name::OTHER_SERVED);
      let answers_instead = of(name::THREAD_INSTEAD)
         + of(name::PEOPLE_INSTEAD)
         + of(name::TAB_INSTEAD)
         + of(name::OTHER_INSTEAD);
      let _ = write!(
         line,
         "; answers: {answers_served}/{answers_asked} served ({}/{} threads, {}/{} people, \
          {}/{} tabs, {}/{} other",
         of(name::THREAD_SERVED),
         of(name::THREAD_ASKED),
         of(name::PEOPLE_SERVED),
         of(name::PEOPLE_ASKED),
         of(name::TAB_SERVED),
         of(name::TAB_ASKED),
         of(name::OTHER_SERVED),
         of(name::OTHER_ASKED),
      );
      if answers_instead > 0 {
         let _ = write!(line, ", {answers_instead} on X failure");
      }
      let _ = write!(line, ", {} written)", of(name::ANSWERS_WRITTEN));
   }
   if of(name::PENDING_HIT) + of(name::PENDING_DUPLICATE) > 0 {
      let _ = write!(
         line,
         "; write queue: {} hits, duplicates skipped: {}",
         of(name::PENDING_HIT),
         of(name::PENDING_DUPLICATE),
      );
   }
   if of(name::COALESCED) + of(name::NEG_SERVED) > 0 {
      let _ = write!(
         line,
         "; {} coalesced, {} negative hits",
         of(name::COALESCED),
         of(name::NEG_SERVED),
      );
   }
   let quiet_right = of(name::AUDIT_QUIET_RIGHT);
   let quiet_wrong = of(name::AUDIT_QUIET_WRONG);
   let right = of(name::AUDIT_PROFILE_SAME)
      + of(name::AUDIT_POST_RIGHT)
      + of(name::AUDIT_REPOSTERS_RIGHT)
      + quiet_right;
   let wrong = of(name::AUDIT_PROFILE_DIFFERS)
      + of(name::AUDIT_POST_WRONG)
      + of(name::AUDIT_REPOSTERS_WRONG)
      + quiet_wrong;
   if right + wrong > 0 {
      let _ = write!(
         line,
         "; of {} served answers put to X afterwards, {} differed",
         right + wrong,
         wrong
      );
      if quiet_right + quiet_wrong > 0 {
         let _ = write!(
            line,
            " ({} of the {} that were served without asking, the posts themselves on {})",
            quiet_wrong,
            quiet_right + quiet_wrong,
            of(name::AUDIT_QUIET_POSTS_DIFFER),
         );
      }
   }
   let packed = of(name::PACKED);
   let _ = write!(
      line,
      "; {} rows written, {} bytes each",
      of(name::WRITTEN),
      of(name::BYTES).checked_div(packed).unwrap_or(0),
   );
   let lost = of(name::SHED)
      + of(name::LOOKUP_FAILED)
      + of(name::WRITE_FAILED)
      + of(name::FULL)
      + of(name::INVALID_BODY);
   if lost > 0 {
      let _ = write!(
         line,
         "; TROUBLE: {} lookups unanswered, {} pages not looked at, {} rows not written, {} \
          refused for space, {} invalid bodies",
         of(name::LOOKUP_FAILED),
         of(name::SHED),
         of(name::WRITE_FAILED),
         of(name::FULL),
         of(name::INVALID_BODY),
      );
   }
   line
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::types::{
      Card,
      Entity,
      TweetStats,
   };

   fn owner() -> User {
      User {
         id: "77".to_owned(),
         username: "someone".to_owned(),
         tweets: 1200,
         media: 40,
         pinned_tweet: 7,
         ..User::default()
      }
   }

   fn post(id: i64) -> Tweet {
      Tweet {
         id,
         available: true,
         user: owner(),
         ..Tweet::default()
      }
   }

   fn page(groups: Vec<Vec<Tweet>>) -> Page {
      Page {
         user: owner(),
         groups,
         ..Page::default()
      }
   }

   fn pinned(id: i64) -> Tweet {
      Tweet {
         pinned: true,
         ..post(id)
      }
   }

   #[test]
   fn the_three_numbers_are_read_off_the_account_record() {
      assert_eq!(Counts::of(&owner()), Counts {
         posts:  1200,
         media:  40,
         pinned: 7,
      });
      let odd = User {
         tweets: -5,
         media: i64::MAX,
         ..User::default()
      };
      assert_eq!(Counts::of(&odd).posts, 0);
      assert_eq!(Counts::of(&odd).media, i32::MAX);
   }

   #[test]
   fn a_page_whose_three_numbers_still_match_is_x_s_page() {
      let stored = Counts::of(&owner());
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &owner()),
         Standing::Current
      );
      assert_eq!(
         Standing::of(&owner(), stored, PROFILE_SERVED_FOR, &owner()),
         Standing::Current
      );
   }

   #[test]
   fn a_new_post_a_new_pin_or_new_media_each_send_the_profile_to_x() {
      let stored = Counts::of(&owner());
      let posted = User {
         tweets: 1201,
         ..owner()
      };
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &posted),
         Standing::Changed { rail_stands: true }
      );
      let repinned = User {
         pinned_tweet: 8,
         ..owner()
      };
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &repinned),
         Standing::Changed { rail_stands: true }
      );
      // New media moves both counts, and the rail goes with it.
      let photographed = User {
         tweets: 1201,
         media: 41,
         ..owner()
      };
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &photographed),
         Standing::Changed { rail_stands: false }
      );
   }

   /// The record X gives its Android app has no media count. Whichever of the
   /// two is without one, the page stands until something else moves; and what
   /// is then not known to stand is the rail.
   #[test]
   fn a_number_x_did_not_give_is_no_sign_of_a_change() {
      let untold = User {
         media: UNKNOWN_COUNT,
         ..owner()
      };
      let (told_page, untold_page) = (Counts::of(&owner()), Counts::of(&untold));
      assert_ne!(told_page, untold_page);
      assert!(told_page.agree(untold_page) && untold_page.agree(told_page));
      for (stored, user) in [
         (told_page, &untold),
         (untold_page, &owner()),
         (untold_page, &untold),
      ] {
         assert_eq!(
            Standing::of(&owner(), stored, HOUR, user),
            Standing::Current
         );
         let posted = User {
            tweets: 1201,
            ..user.clone()
         };
         assert_eq!(
            Standing::of(&owner(), stored, HOUR, &posted),
            Standing::Changed { rail_stands: false }
         );
      }
      // An account with no media is one X said so of.
      let none = User {
         media: 0,
         ..owner()
      };
      assert!(!Counts::of(&none).agree(told_page));
      assert!(!Counts::of(&none).media_agrees(told_page));
   }

   #[test]
   fn a_new_handle_sends_the_profile_to_x_and_new_capitals_do_not() {
      let stored = Counts::of(&owner());
      let renamed = User {
         username: "someone_else".to_owned(),
         ..owner()
      };
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &renamed),
         Standing::Changed { rail_stands: true }
      );
      let recased = User {
         username: "SomeOne".to_owned(),
         ..owner()
      };
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &recased),
         Standing::Current
      );
   }

   #[test]
   fn a_matching_page_is_not_served_past_its_age() {
      let stored = Counts::of(&owner());
      assert_eq!(
         Standing::of(&owner(), stored, PROFILE_SERVED_FOR + 1, &owner()),
         Standing::TooOld
      );
   }

   #[test]
   fn a_handle_that_moved_or_an_account_that_closed_is_not_answered_from_its_old_page() {
      let stored = Counts::of(&owner());
      let other = User {
         id: "78".to_owned(),
         ..owner()
      };
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &other),
         Standing::Moved
      );
      let protected = User {
         protected: true,
         ..owner()
      };
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &protected),
         Standing::Closed
      );
      let suspended = User {
         suspended: true,
         ..owner()
      };
      assert_eq!(
         Standing::of(&owner(), stored, HOUR, &suspended),
         Standing::Closed
      );
   }

   #[test]
   fn the_same_posts_in_the_same_places_match() {
      let stored = page(vec![vec![post(9)], vec![post(8), post(7)]]);
      let live = page(vec![vec![post(9)], vec![post(8), post(7)]]);
      assert_eq!(same_posts(&stored, &live), Match {
         newest: true,
         all:    true,
      });
   }

   #[test]
   fn a_new_post_at_the_top_is_not_the_same_page() {
      let stored = page(vec![vec![post(9)], vec![post(8)]]);
      let live = page(vec![vec![post(10)], vec![post(9)], vec![post(8)]]);
      assert_eq!(same_posts(&stored, &live), Match {
         newest: false,
         all:    false,
      });
   }

   #[test]
   fn the_same_newest_post_over_different_older_ones_is_only_that() {
      let stored = page(vec![vec![post(9)], vec![post(8)], vec![post(7)]]);
      let live = page(vec![vec![post(9)], vec![post(7)]]);
      assert_eq!(same_posts(&stored, &live), Match {
         newest: true,
         all:    false,
      });
   }

   #[test]
   fn a_pin_x_sent_once_and_not_the_next_time_does_not_make_a_page_differ() {
      let stored = page(vec![vec![pinned(3)], vec![post(9)], vec![post(8)]]);
      let live = page(vec![vec![post(9)], vec![post(8)]]);
      assert!(same_posts(&stored, &live).all);
   }

   #[test]
   fn two_pages_with_no_posts_match_and_one_with_posts_does_not_match_none() {
      assert!(same_posts(&page(vec![]), &page(vec![])).all);
      assert!(!same_posts(&page(vec![]), &page(vec![vec![post(1)]])).newest);
   }

   #[test]
   fn a_post_is_found_by_its_id_and_a_repost_is_not_the_post_it_reposts() {
      let repost = Tweet {
         retweet: Some(Box::new(post(50))),
         ..post(60)
      };
      let stored = page(vec![vec![post(9)], vec![repost]]);
      assert_eq!(find(&stored, 9).map(|found| found.id), Some(9));
      assert!(find(&stored, 50).is_none());
      assert!(find(&stored, 60).is_none());
      assert!(find(&stored, 1).is_none());
   }

   #[test]
   fn another_account_s_post_on_the_page_is_not_this_account_s_post() {
      let theirs = Tweet {
         user: User {
            id: "78".to_owned(),
            ..User::default()
         },
         ..post(9)
      };
      assert!(find(&page(vec![vec![theirs]]), 9).is_none());
   }

   #[test]
   fn a_post_with_no_replies_that_answers_nothing_stands_alone() {
      assert!(stands_alone(&post(1)));
      assert!(!needs_its_own_call(&post(1)));
   }

   #[test]
   fn replies_a_parent_or_a_thread_each_mean_the_page_needs_x() {
      let replied_to = Tweet {
         stats: TweetStats {
            replies: 1,
            ..TweetStats::default()
         },
         ..post(1)
      };
      let a_reply = Tweet {
         reply_id: 5,
         ..post(1)
      };
      let names_someone = Tweet {
         reply: vec!["someone".to_owned()],
         ..post(1)
      };
      let threaded = Tweet {
         has_thread: true,
         ..post(1)
      };
      let gone = Tweet {
         available: false,
         ..post(1)
      };
      for needs_x in [replied_to, a_reply, names_someone, threaded, gone] {
         assert!(!stands_alone(&needs_x), "{needs_x:?}");
      }
   }

   #[test]
   fn what_only_the_post_s_own_call_brings_sends_it_to_x() {
      let withheld = Tweet {
         quote: Some(Box::new(Tweet {
            id: 4,
            available: false,
            ..Tweet::default()
         })),
         ..post(1)
      };
      let quoting = Tweet {
         quote: Some(Box::new(post(4))),
         ..post(1)
      };
      let space = Tweet {
         card: Some(Card {
            kind: CardKind::Audiospace,
            ..Card::default()
         }),
         ..post(1)
      };
      let linked = Tweet {
         card: Some(Card {
            kind: CardKind::Summary,
            ..Card::default()
         }),
         ..post(1)
      };
      let article = Tweet {
         entities: vec![Entity {
            kind: EntityKind::Url,
            url: "https://x.com/i/article/123".to_owned(),
            ..Entity::default()
         }],
         ..post(1)
      };
      assert!(needs_its_own_call(&withheld));
      assert!(needs_its_own_call(&space));
      assert!(needs_its_own_call(&article));
      assert!(!needs_its_own_call(&quoting));
      assert!(!needs_its_own_call(&linked));
   }

   #[test]
   fn only_a_post_stored_with_no_reposts_has_an_empty_retweeters_page() {
      assert!(has_no_reposts(&post(1)));
      let reposted = Tweet {
         stats: TweetStats {
            retweets: 2,
            ..TweetStats::default()
         },
         ..post(1)
      };
      assert!(!has_no_reposts(&reposted));
   }

   #[test]
   fn a_count_is_gone_by_for_a_tenth_of_the_post_s_age_and_ten_minutes_at_least() {
      // Posted a minute before the page was read: ten minutes.
      assert!(still_counts(10 * 60, Some(60)));
      assert!(!still_counts(10 * 60 + 1, Some(60)));
      // A month old when read: three days.
      assert!(still_counts(3 * DAY, Some(30 * DAY)));
      assert!(!still_counts(3 * DAY + 1, Some(30 * DAY)));
      // No date on the post: ten minutes.
      assert!(still_counts(60, None));
      assert!(!still_counts(HOUR, None));
   }

   #[test]
   fn an_account_was_last_active_when_its_newest_post_or_repost_was_made() {
      let at = |seconds: i64, id: i64| {
         Tweet {
            time: OffsetDateTime::from_unix_timestamp(seconds).ok(),
            ..post(id)
         }
      };
      // A pin from long ago above a repost made later than the newest post.
      let repost = Tweet {
         retweet: Some(Box::new(at(100, 50))),
         ..at(900, 60)
      };
      let stored = page(vec![
         vec![at(300, 7)],
         vec![at(800, 9)],
         vec![repost],
         vec![post(4)],
      ]);
      assert_eq!(newest(&stored), Some(900));
      assert_eq!(newest(&page(vec![vec![post(1)]])), None);
      assert_eq!(newest(&page(vec![])), None);
   }

   #[test]
   fn a_page_is_served_unasked_for_a_fiftieth_of_the_account_s_silence() {
      let known = 1_800_000_000;
      let silent = |seconds: i64| Some(known - seconds);
      // Silent for a week when X vouched for the page: 3.4 hours.
      assert_eq!(unasked_for(silent(7 * DAY), known, DAY), 7 * DAY / 50);
      assert_eq!(7 * DAY / 50, 12_096);
      assert_eq!(silent_for(silent(7 * DAY), known), 7 * DAY);
      // Silent for fifty days: a day. For a year: still a day.
      assert_eq!(unasked_for(silent(50 * DAY), known, DAY), DAY);
      assert_eq!(unasked_for(silent(365 * DAY), known, DAY), DAY);
      // A longer allowance is used only as far as the silence goes.
      assert_eq!(unasked_for(silent(365 * DAY), known, 3 * DAY), 3 * DAY);
      assert_eq!(unasked_for(silent(100 * DAY), known, 3 * DAY), 2 * DAY);
   }

   #[test]
   fn an_account_that_posted_within_the_week_is_asked_about_after_a_minute() {
      let known = 1_800_000_000;
      // Ten minutes before, a day before, and a second short of a week: a
      // fiftieth of the last is 3.4 hours, and it earns none of it.
      for seconds in [600, DAY, 7 * DAY - 1] {
         assert_eq!(unasked_for(Some(known - seconds), known, DAY), FRESH_FOR);
      }
      // No date on any post, or one from after the page was vouched for.
      assert_eq!(unasked_for(None, known, DAY), FRESH_FOR);
      assert_eq!(unasked_for(Some(known + HOUR), known, DAY), FRESH_FOR);
      assert_eq!(silent_for(None, known), 0);
      assert_eq!(silent_for(Some(known + HOUR), known), 0);
   }

   #[test]
   fn a_silence_is_sorted_by_its_length() {
      assert_eq!(silence(0), "silent_7d");
      assert_eq!(silence(7 * DAY), "silent_30d");
      assert_eq!(silence(30 * DAY), "silent_1y");
      assert_eq!(silence(365 * DAY), "silent_older");
   }

   #[test]
   fn with_no_allowance_every_page_is_asked_about_after_its_minute() {
      let known = 1_800_000_000;
      assert_eq!(unasked_for(Some(known - 365 * DAY), known, 0), FRESH_FOR);
   }

   #[test]
   fn a_copy_is_sorted_by_how_long_ago_it_was_read() {
      assert_eq!(copy_age(0), "copy_1h");
      assert_eq!(copy_age(HOUR - 1), "copy_1h");
      assert_eq!(copy_age(HOUR), "copy_6h");
      assert_eq!(copy_age(6 * HOUR), "copy_1d");
      assert_eq!(copy_age(DAY), "copy_3d");
      assert_eq!(copy_age(3 * DAY), "copy_7d");
      assert_eq!(copy_age(7 * DAY), "copy_older");
   }

   #[test]
   fn a_post_is_sorted_by_its_age_when_the_page_was_read() {
      let fetched = 1_800_000_000;
      let aged = |seconds: i64| {
         Tweet {
            time: OffsetDateTime::from_unix_timestamp(fetched - seconds).ok(),
            ..post(1)
         }
      };
      assert_eq!(age_when_read(fetched, &aged(HOUR)), Some(HOUR));
      assert_eq!(post_age(fetched, &aged(HOUR)), "post_1d");
      assert_eq!(post_age(fetched, &aged(DAY)), "post_7d");
      assert_eq!(post_age(fetched, &aged(7 * DAY)), "post_30d");
      assert_eq!(post_age(fetched, &aged(30 * DAY)), "post_older");
      assert_eq!(post_age(fetched, &post(1)), "post_undated");
   }

   #[test]
   fn counts_are_kept_under_the_name_and_under_the_bucket_and_taken_once() {
      let tally = Tally::default();
      tally.add(name::POST_ASKED);
      tally.add_n(name::BYTES, 3000);
      tally.sorted(name::POST_SERVED, "copy_1h");
      tally.also(name::POST_SERVED, "post_30d");
      tally.sorted(name::POST_SERVED, "copy_6h");
      let counts = tally.take();
      assert_eq!(counts["post.asked"], 1);
      assert_eq!(counts["store.bytes"], 3000);
      assert_eq!(counts["post.served"], 2);
      assert_eq!(counts["post.served.copy_1h"], 1);
      assert_eq!(counts["post.served.copy_6h"], 1);
      assert_eq!(counts["post.served.post_30d"], 1);
      assert!(tally.take().is_empty());
   }

   #[test]
   fn the_log_line_says_what_was_served_and_what_the_audits_found() {
      let tally = Tally::default();
      for _ in 0..10 {
         tally.add(name::PROFILE_ASKED);
      }
      for _ in 0..4 {
         tally.sorted(name::PROFILE_SERVED, "copy_1h");
      }
      tally.sorted(name::PROFILE_CHANGED, "copy_1h");
      for _ in 0..5 {
         tally.add(name::PROFILE_NO_COPY);
      }
      tally.add(name::AUDIT_PROFILE_SAME);
      tally.add(name::AUDIT_POST_WRONG);
      tally.add(name::PACKED);
      tally.add(name::PACKED);
      tally.add_n(name::BYTES, 6000);
      let line = summary(&tally.take());
      assert!(
         line.contains(
            "served 4 of 10 profile first pages without the posts call, 0 of them without asking \
             X at all (1 had changed, 5 had no stored page)"
         ),
         "{line}"
      );
      assert!(
         line.contains("of 2 served answers put to X afterwards, 1 differed;"),
         "{line}"
      );
      assert!(line.contains("3000 bytes each"), "{line}");
      assert!(!line.contains("TROUBLE"), "{line}");
   }

   #[test]
   fn the_log_line_counts_what_was_served_without_asking_and_how_those_audits_went() {
      let tally = Tally::default();
      for _ in 0..10 {
         tally.add(name::PROFILE_ASKED);
      }
      for _ in 0..3 {
         tally.sorted(name::PROFILE_SERVED, "copy_1h");
      }
      for _ in 0..4 {
         tally.sorted(name::PROFILE_SERVED_QUIET, "copy_6h");
      }
      tally.add(name::PROFILE_SERVED_FRESH);
      tally.add(name::POST_ASKED);
      tally.sorted(name::POST_CLOSED, "copy_1h");
      tally.add(name::POST_ASKED);
      tally.sorted(name::POST_UNHEARD, "copy_3d");
      tally.add(name::AUDIT_PROFILE_SAME);
      for _ in 0..3 {
         tally.sorted(name::AUDIT_QUIET_RIGHT, "copy_6h");
      }
      tally.sorted(name::AUDIT_QUIET_WRONG, "copy_6h");
      let line = summary(&tally.take());
      assert!(
         line.contains(
            "served 8 of 10 profile first pages without the posts call, 5 of them without asking \
             X at all (0 had changed"
         ),
         "{line}"
      );
      assert!(
         line.contains("0 of 2 post pages without X (0 not on a stored page, 2 need X)"),
         "{line}"
      );
      assert!(
         line.contains(
            "of 5 served answers put to X afterwards, 1 differed (1 of the 4 that were served \
             without asking, the posts themselves on 0)"
         ),
         "{line}"
      );
   }

   #[test]
   fn the_log_line_says_what_x_s_failures_and_the_other_tabs_came_to() {
      let tally = Tally::default();
      for _ in 0..20 {
         tally.add(name::PROFILE_ASKED);
      }
      for _ in 0..9 {
         tally.sorted(name::PROFILE_SERVED, "copy_1h");
      }
      tally.add(name::PROFILE_SERVED_X_REFUSED);
      tally.add(name::PROFILE_SERVED_X_FAILED);
      tally.add(name::PROFILE_SERVED_OLD);
      for _ in 0..5 {
         tally.add(name::RECORD_ASKED);
      }
      tally.add(name::RECORD_SERVED);
      tally.add(name::RECORD_SERVED);
      let line = summary(&tally.take());
      assert!(
         line.contains("served 12 of 20 profile first pages without the posts call"),
         "{line}"
      );
      assert!(
         line.contains("; 3 of those because X refused or failed"),
         "{line}"
      );
      assert!(
         line.contains("; 2 of 5 account records for other tabs without an account-record call"),
         "{line}"
      );
   }

   #[test]
   fn the_log_line_says_so_when_the_store_is_in_trouble() {
      let tally = Tally::default();
      tally.add_n(name::LOOKUP_FAILED, 12);
      let line = summary(&tally.take());
      assert!(line.contains("TROUBLE: 12 lookups unanswered"), "{line}");
   }

   #[test]
   fn the_log_line_includes_answers_when_answers_are_asked() {
      let tally = Tally::default();
      tally.add_n(name::THREAD_ASKED, 10);
      tally.add_n(name::THREAD_SERVED, 4);
      tally.add_n(name::PEOPLE_ASKED, 5);
      tally.add_n(name::PEOPLE_SERVED, 2);
      tally.add_n(name::TAB_ASKED, 8);
      tally.add_n(name::TAB_SERVED, 3);
      tally.add_n(name::OTHER_ASKED, 6);
      tally.add_n(name::OTHER_SERVED, 5);
      tally.add(name::THREAD_INSTEAD);
      tally.add_n(name::ANSWERS_WRITTEN, 11);
      tally.add_n(name::PENDING_HIT, 3);
      tally.add(name::PENDING_DUPLICATE);
      tally.add_n(name::COALESCED, 2);
      tally.add_n(name::NEG_SERVED, 5);
      let line = summary(&tally.take());
      assert!(line.contains("write queue: 3 hits, duplicates skipped: 1"));
      assert!(line.contains("2 coalesced, 5 negative hits"));
      assert!(
         line.contains(
            "answers: 14/29 served (4/10 threads, 2/5 people, 3/8 tabs, 5/6 other, 1 on X failure, \
             11 written)"
         ),
         "{line}"
      );
   }
}
