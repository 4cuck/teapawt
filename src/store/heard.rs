//! What X last said about an account, and when. Kept in memory only.
//!
//! A row is written when a page is read from X and not again while it stays
//! X's page, so a row's own time says when its page was read and nothing
//! later. Every answer from X about the account afterwards says more: that
//! the page is still X's page, that it no longer is, or that the account
//! shows no posts at all. A row cannot hold that without being rewritten,
//! which the store never does, so it is held here.
//!
//! It is lost at a restart. That costs one question to X for each account,
//! the next time it is asked for, and nothing else.

use std::{
   collections::HashMap,
   iter,
   sync::{
      Mutex,
      PoisonError,
   },
};

/// What an answer from X said of an account's stored page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Said {
   /// The stored page was still X's page.
   Holds,
   /// X had another page. The account was open.
   Changed,
   /// The account showed no posts: it is protected, suspended or gone, it
   /// has deleted them, or its handle is now another account's.
   Closed,
}

/// The last thing X said about an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Word {
   pub said: Said,
   /// When, in Unix seconds.
   pub at:   i64,
}

impl Word {
   /// One `i64` a word: there are millions of them. The time is above the
   /// two bits that say which word it was.
   const fn packed(self) -> i64 {
      let said = match self.said {
         Said::Holds => 0,
         Said::Changed => 1,
         Said::Closed => 2,
      };
      (self.at << 2_u32) | said
   }

   const fn unpacked(packed: i64) -> Self {
      let said = match packed & 3 {
         0 => Said::Holds,
         1 => Said::Changed,
         _ => Said::Closed,
      };
      Self {
         said,
         at: packed >> 2_u32,
      }
   }
}

/// Locks, so that a request is not kept waiting by another account's.
const SHARDS: usize = 64;
/// A table under one lock is left alone while it has no more room than this.
const ROOMY: usize = 4096;

/// The last word on every account X has lately answered about.
pub struct Heard(Box<[Mutex<HashMap<i64, i64>>]>);

impl Default for Heard {
   fn default() -> Self {
      Self(iter::repeat_with(Mutex::default).take(SHARDS).collect())
   }
}

impl Heard {
   /// Account ids end in a sequence number that is nearly always small, so
   /// the shard is taken from the top of a multiple and not from the end.
   fn shard(&self, owner: i64) -> &Mutex<HashMap<i64, i64>> {
      let spread = owner.cast_unsigned().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58_u32;
      &self.0[spread as usize % self.0.len()]
   }

   /// X said `said` about `owner` at `at`.
   ///
   /// Two answers can arrive out of order, and the later one stands. Of two
   /// in the same second the one that is not [`Said::Holds`] stands: it
   /// sends the next request to X, which is where a doubt belongs.
   pub fn say(&self, owner: i64, said: Said, at: i64) {
      let word = Word { said, at };
      let mut words = self
         .shard(owner)
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let stands = words.get(&owner).is_none_or(|&held| {
         let held = Word::unpacked(held);
         at > held.at || (at == held.at && said != Said::Holds)
      });
      if stands {
         words.insert(owner, word.packed());
      }
   }

   /// The last word on `owner`, if X has said anything lately.
   pub fn word(&self, owner: i64) -> Option<Word> {
      self
         .shard(owner)
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .get(&owner)
         .copied()
         .map(Word::unpacked)
   }

   /// Forget every word said before `horizon`, and any dated after `now`,
   /// which no answer was. Returns how many are left.
   pub fn forget(&self, horizon: i64, now: i64) -> usize {
      self
         .0
         .iter()
         .map(|shard| {
            let mut words = shard.lock().unwrap_or_else(PoisonError::into_inner);
            words.retain(|_, held| {
               let at = Word::unpacked(*held).at;
               at >= horizon && at <= now
            });
            // Given back once most of it is empty, and not each time: a table
            // that is shrunk to fit is grown again by the next word.
            if words.capacity() > words.len().saturating_mul(4).max(ROOMY) {
               words.shrink_to_fit();
            }
            words.len()
         })
         .sum()
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_word_comes_back_as_it_was_said() {
      for said in [Said::Holds, Said::Changed, Said::Closed] {
         for at in [0, 1, 1_796_900_000, i64::from(u32::MAX)] {
            let word = Word { said, at };
            assert_eq!(Word::unpacked(word.packed()), word);
         }
      }
   }

   #[test]
   fn the_last_word_on_an_account_is_the_one_held() {
      let heard = Heard::default();
      assert_eq!(heard.word(7), None);
      heard.say(7, Said::Holds, 100);
      heard.say(8, Said::Closed, 100);
      assert_eq!(
         heard.word(7),
         Some(Word {
            said: Said::Holds,
            at:   100,
         })
      );
      heard.say(7, Said::Changed, 160);
      assert_eq!(
         heard.word(7),
         Some(Word {
            said: Said::Changed,
            at:   160,
         })
      );
      assert_eq!(heard.word(8).map(|word| word.said), Some(Said::Closed));
   }

   #[test]
   fn an_answer_that_arrives_late_does_not_replace_a_later_one() {
      let heard = Heard::default();
      heard.say(7, Said::Changed, 200);
      heard.say(7, Said::Holds, 150);
      assert_eq!(
         heard.word(7),
         Some(Word {
            said: Said::Changed,
            at:   200,
         })
      );
   }

   #[test]
   fn of_two_answers_in_one_second_the_doubt_stands() {
      let heard = Heard::default();
      heard.say(7, Said::Changed, 200);
      heard.say(7, Said::Holds, 200);
      assert_eq!(heard.word(7).map(|word| word.said), Some(Said::Changed));
      heard.say(9, Said::Holds, 200);
      heard.say(9, Said::Closed, 200);
      assert_eq!(heard.word(9).map(|word| word.said), Some(Said::Closed));
   }

   #[test]
   fn old_words_are_forgotten_and_so_is_one_dated_after_now() {
      let heard = Heard::default();
      // Ids as X makes them, and small ones: every shard gets some.
      for account in 0..2000_i64 {
         heard.say(account, Said::Holds, 100);
         heard.say(((account + 1) << 22_u32) | 1, Said::Holds, 500);
      }
      heard.say(-5, Said::Holds, 9000);
      assert_eq!(heard.forget(0, 1000), 4000);
      assert_eq!(heard.word(-5), None);
      assert_eq!(heard.forget(300, 1000), 2000);
      assert_eq!(heard.word(3), None);
      assert!(heard.word((3 << 22_u32) | 1).is_some());
      assert_eq!(heard.forget(501, 1000), 0);
   }

   #[test]
   fn accounts_are_spread_over_the_locks() {
      let heard = Heard::default();
      for account in 0..6400_i64 {
         heard.say(
            (account << 22_u32) | account.rem_euclid(3),
            Said::Holds,
            100,
         );
      }
      let fullest = heard
         .0
         .iter()
         .map(|shard| shard.lock().unwrap_or_else(PoisonError::into_inner).len())
         .max()
         .unwrap_or(0);
      // A hundred each if they were spread evenly.
      assert!(fullest < 200, "{fullest}");
   }
}
