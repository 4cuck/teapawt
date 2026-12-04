//! How far demand has outrun the account pool, and when that stops being a
//! busy minute and starts being a flood.
//!
//! Every profile page costs one call on a pool of X accounts. When a flood
//! spends that pool, the first page of a timeline has to leave `UserTweets`
//! for `UserOriginalsTimeline`, the replies timeline, or a wait, and
//! `api::timeline_route` counts how many did. That share is a direct reading
//! of the gap between demand and pool: a few percent is a busy minute, half
//! is something loading the site thousands of times a minute.
//!
//! That reading only holds over a whole rate-limit window. X hands every
//! account its `UserTweets` calls back fifteen minutes after its first one,
//! so a pool that is being spent refills on a fifteen-minute beat: accounts
//! opened together come back together, and in the minute before they do
//! every one of them is spent. That minute reads 99% with no flood at all,
//! and comes round again fifteen minutes later because no window was opened
//! in it. The share is therefore taken over the last `window_minutes` of
//! reports, weighted by the pages in each, so the dry minute is averaged
//! with the served ones around it and a real flood, which multiplies the
//! pages, still fills the window within a few minutes.
//!
//! `Pressure` takes the report of each minute and holds a `Flooding` verdict
//! for `hold_minutes` after the last one at or above `flood_percent`, so a
//! flood that pauses for a minute does not walk straight back in. It only
//! decides; `routes::anti_ddos` puts the check in front of the visitor and
//! `views::anti_ddos` explains it.
//!
//! What it decides by is a [`Limits`], and an operator changes that while
//! the site runs: `gate` hands [`Pressure::reconfigure`] the settings saved
//! on `/admin/stats/antiddos`, and [`Pressure::lift`] takes a verdict down
//! at once. Neither needs a restart, which matters here more than for most
//! settings: a restart is itself what empties the pool for a minute.

use std::{
   collections::VecDeque,
   sync::{
      Mutex,
      MutexGuard,
      PoisonError,
   },
};

use serde::Serialize;
use time::OffsetDateTime;

/// First pages in a minute before the share means anything. A dozen pages
/// that mostly fell back is a quiet minute with a hiccup, not a flood. The
/// flood window needs as many for each of its minutes.
const MIN_SAMPLE: u64 = 30;

/// Half the pages falling back means the pool, not the per-account quota, is
/// the bottleneck. Nobody reading profiles reaches that.
pub const DEFAULT_PERCENT: u32 = 50;

/// Minutes the flood share is taken over: one X rate-limit window, which is
/// the beat the pool refills on. Anything shorter can sit inside the minute
/// before a refill and call it a flood.
pub const DEFAULT_WINDOW_MINUTES: u32 = 15;

/// The longest window kept, a day of minutes.
const MAX_WINDOW_MINUTES: u32 = 24 * 60;

/// Sustained fallback share, in percent, that raises the verdict once it holds
/// for [`DEFAULT_SUSTAINED_MINUTES`].
pub const DEFAULT_SUSTAINED_PERCENT: u32 = 3;

/// Consecutive minutes at or above [`DEFAULT_SUSTAINED_PERCENT`] before the
/// sustained trigger fires.
pub const DEFAULT_SUSTAINED_MINUTES: u32 = 5;

/// Long enough that a flood which pauses cannot resume unnoticed, short
/// enough that the check comes down on its own once it is over.
pub const DEFAULT_HOLD_MINUTES: i64 = 15;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
   Calm,
   /// Demand is outrunning the pool by more than `flood_percent` over the
   /// window, or has stayed at or above `sustained_percent` for
   /// `sustained_minutes`.
   Flooding,
}

/// A verdict that changed, so the caller logs it once instead of every
/// minute.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
   /// A trigger was crossed. `share` is the reading that crossed it: the
   /// window's for [`Cause::Spike`], the minute's for [`Cause::Sustained`].
   Raised { share: u32, cause: Cause },
   /// The hold lapsed with the share back under the trigger.
   Lifted,
}

/// Which trigger put the verdict up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
   /// The share over the window ran at or above `flood_percent`.
   Spike,
   /// The share stayed at or above `sustained_percent` for
   /// `sustained_minutes`.
   Sustained,
}

/// Everything the admin dashboard shows about the verdict, read in one lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Status {
   /// The flood verdict is up right now.
   pub flooding:          bool,
   /// What raised it. `None` while calm.
   pub cause:             Option<Cause>,
   /// Unix time the verdict went up. `None` while calm.
   pub since:             Option<i64>,
   /// Unix time the verdict lapses unless another flooded report extends it.
   /// `None` while calm.
   pub until:             Option<i64>,
   /// Fallback share of the last judged minute, in percent.
   pub share:             u32,
   /// First pages counted in the last reported minute.
   pub sample:            u64,
   /// Unix time of the last reported minute. `None` before the first one.
   pub observed_at:       Option<i64>,
   /// Minutes in a row at or above `sustained_percent`.
   pub streak_minutes:    u32,
   /// The flood trigger, in percent of the window's first pages.
   pub flood_percent:     u32,
   /// Minutes the flood trigger's share is taken over.
   pub window_minutes:    u32,
   /// Fallback share over the reports in the window, in percent. This is the
   /// reading the flood trigger is held against.
   pub window_share:      u32,
   /// Reports in the window. Fewer than `window_minutes` after a start, and
   /// after a verdict went up and the window started over.
   pub window_reports:    u32,
   /// A whole window of reports has been taken since the start, so the flood
   /// trigger is being judged.
   pub window_ready:      bool,
   /// The sustained trigger, in percent. `0` means it is off.
   pub sustained_percent: u32,
   /// Minutes the sustained trigger needs.
   pub sustained_minutes: u32,
   /// Minutes the verdict is held after the last flooded report.
   pub hold_minutes:      i64,
}

/// What the verdict is decided by. Set from `[antiDdos]` at start and changed
/// while the site runs by [`Pressure::reconfigure`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
   /// The automatic switch. Off, every minute is still read, so the
   /// dashboard goes on showing the share, and no verdict is raised.
   pub automatic:         bool,
   /// Fallback share over the window, in percent, that counts as a flood.
   pub percent:           u32,
   /// Minutes of reports the flood share is taken over.
   pub window_minutes:    u32,
   /// Sustained fallback share, in percent. `0` disables the sustained trigger.
   pub sustained_percent: u32,
   /// Consecutive minutes at or above `sustained_percent` needed to raise.
   pub sustained_minutes: u32,
   /// Minutes a verdict outlives the last report over a trigger.
   pub hold_minutes:      i64,
}

impl Limits {
   /// The limits with what cannot be acted on put right: a window between a
   /// minute and a day, a hold of at least a minute, and a streak of at
   /// least one minute when the sustained trigger is on.
   #[must_use]
   const fn settled(mut self) -> Self {
      if self.window_minutes < 1 {
         self.window_minutes = 1;
      } else if self.window_minutes > MAX_WINDOW_MINUTES {
         self.window_minutes = MAX_WINDOW_MINUTES;
      }
      if self.sustained_percent > 0 && self.sustained_minutes < 1 {
         self.sustained_minutes = 1;
      }
      if self.hold_minutes < 1 {
         self.hold_minutes = 1;
      }
      self
   }
}

/// One minute's report, kept while it is inside the flood window.
#[derive(Clone, Copy)]
struct Minute {
   off_primary: u64,
   total:       u64,
}

struct State {
   /// What the verdict is decided by, as last set.
   limits:         Limits,
   /// Last measured fallback share, kept for the page copy even after it
   /// falls back under the trigger.
   share:          u32,
   /// First pages counted in the last reported minute.
   sample:         u64,
   /// Unix time of the last reported minute.
   observed_at:    Option<i64>,
   /// Minutes in a row at or above `sustained_percent`.
   streak_minutes: u32,
   /// Which trigger raised the active verdict.
   cause:          Option<Cause>,
   /// Unix time the active verdict went up.
   since:          Option<i64>,
   /// Unix time the flood verdict lapses. `0` when none is up.
   until:          i64,
   /// The reports the flood share is taken over, oldest first. There is one
   /// a minute, so the last `window_minutes` of them are the window.
   window:         VecDeque<Minute>,
   /// Reports taken since the start, counted no further than the window.
   seen:           u32,
}

impl State {
   const fn new(limits: Limits) -> Self {
      Self {
         limits,
         share: 0,
         sample: 0,
         observed_at: None,
         streak_minutes: 0,
         cause: None,
         since: None,
         until: 0,
         window: VecDeque::new(),
         seen: 0,
      }
   }

   /// Add this minute's report and let go of the one that left the window.
   fn record(&mut self, minute: Minute) {
      self.window.push_back(minute);
      self.trim_window();
      self.seen = self.seen.saturating_add(1).min(self.limits.window_minutes);
   }

   /// Let go of the reports the window no longer reaches back to.
   fn trim_window(&mut self) {
      let keep = usize::try_from(self.limits.window_minutes).unwrap_or(usize::MAX);
      while self.window.len() > keep {
         self.window.pop_front();
      }
   }

   /// First pages off `UserTweets`, and first pages in all, over the window.
   fn window_totals(&self) -> (u64, u64) {
      self.window.iter().fold((0, 0), |(off, total), minute| {
         (off + minute.off_primary, total + minute.total)
      })
   }

   /// The window's fallback share, once it can be held against the trigger.
   ///
   /// Not before a whole window of reports has been taken: a process that
   /// starts into the pool's dry minute has nothing to weigh it against.
   /// Not on a window with too few pages to mean anything either.
   fn flood_reading(&self) -> Option<u32> {
      let window_minutes = self.limits.window_minutes;
      if self.seen < window_minutes {
         return None;
      }
      let (off_primary, total) = self.window_totals();
      (total >= MIN_SAMPLE.saturating_mul(u64::from(window_minutes)))
         .then(|| percent_of(off_primary, total))
   }

   /// Take the verdict down. `true` when one was up at `now`.
   const fn clear_verdict(&mut self, now: i64) -> bool {
      let was_up = self.until > now;
      self.until = 0;
      self.since = None;
      self.cause = None;
      was_up
   }
}

/// `part` of `whole` in percent, rounded down. Zero of nothing.
fn percent_of(part: u64, whole: u64) -> u32 {
   if whole == 0 {
      return 0;
   }
   u32::try_from(part.saturating_mul(100) / whole).unwrap_or(100)
}

pub struct Pressure {
   state: Mutex<State>,
}

impl Pressure {
   /// Judged minute by minute until [`Self::over_window`] widens the window.
   #[must_use]
   pub fn new(percent: u32, hold_minutes: i64) -> Self {
      Self::with_sustained(percent, 0, 0, hold_minutes)
   }

   #[must_use]
   pub fn with_sustained(
      percent: u32,
      sustained_percent: u32,
      sustained_minutes: u32,
      hold_minutes: i64,
   ) -> Self {
      Self::with_limits(Limits {
         automatic: true,
         percent,
         window_minutes: 1,
         sustained_percent,
         sustained_minutes,
         hold_minutes,
      })
   }

   #[must_use]
   pub const fn with_limits(limits: Limits) -> Self {
      Self {
         state: Mutex::new(State::new(limits.settled())),
      }
   }

   /// Take the flood share over the last `minutes` of reports instead of
   /// the last one alone.
   #[must_use]
   pub fn over_window(mut self, minutes: u32) -> Self {
      let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
      state.limits.window_minutes = minutes;
      state.limits = state.limits.settled();
      self
   }

   fn state(&self) -> MutexGuard<'_, State> {
      self.state.lock().unwrap_or_else(PoisonError::into_inner)
   }

   /// What the verdict is decided by right now.
   #[must_use]
   pub fn limits(&self) -> Limits {
      self.state().limits
   }

   /// Decide by `limits` from the next report on, without a restart.
   ///
   /// The reports already taken are kept: a window made shorter drops its
   /// oldest minutes, and one made longer is not held against the flood
   /// trigger until it has been filled. A streak counted against another
   /// sustained share starts over. A verdict that is up stays up, for no
   /// longer than the new hold, unless the automatic switch was turned off:
   /// then it comes down here and now, and `true` is returned.
   pub fn reconfigure(&self, limits: Limits, now: i64) -> bool {
      let limits = limits.settled();
      let mut state = self.state();
      let before = state.limits;
      state.limits = limits;
      state.trim_window();
      state.seen = state.seen.min(limits.window_minutes);
      if limits.sustained_percent != before.sustained_percent {
         state.streak_minutes = 0;
      }
      if !limits.automatic {
         return state.clear_verdict(now);
      }
      if state.until > now {
         state.until = state
            .until
            .min(now.saturating_add(limits.hold_minutes * 60));
      }
      false
   }

   /// Take the verdict down now, because an operator said so. `true` when
   /// one was up.
   ///
   /// The readings start over as well. Left as they were, the same minutes
   /// that raised the verdict would raise it again at the next report: so
   /// the flood trigger waits for a whole new window, and the sustained
   /// one for a whole new streak, before either can put it back.
   pub fn lift(&self, now: i64) -> bool {
      let mut state = self.state();
      state.streak_minutes = 0;
      state.window.clear();
      state.seen = 0;
      state.clear_verdict(now)
   }

   /// Record one minute's report: `off_primary` first pages left
   /// `UserTweets` out of `total`. Called for every minute, an empty one
   /// included, since each is a minute of the window. `None` when the minute
   /// says nothing new, or is too small to judge.
   pub fn observe(&self, off_primary: u64, total: u64, now: i64) -> Option<Change> {
      let mut state = self.state();
      let limits = state.limits;
      state.record(Minute { off_primary, total });
      if total < MIN_SAMPLE {
         return None;
      }
      let share = percent_of(off_primary, total);
      let was_up = state.until > now;
      state.share = share;
      state.sample = total;
      state.observed_at = Some(now);
      if limits.sustained_percent > 0 && share >= limits.sustained_percent {
         state.streak_minutes = state.streak_minutes.saturating_add(1);
      } else {
         state.streak_minutes = 0;
      }
      // Switched off, the minute is read for the dashboard and judged by
      // nobody. `reconfigure` took down whatever verdict there was.
      if !limits.automatic {
         return None;
      }

      let sustained =
         limits.sustained_percent > 0 && state.streak_minutes >= limits.sustained_minutes;
      let triggered = state
         .flood_reading()
         .filter(|reading| *reading >= limits.percent)
         .map(|reading| (Cause::Spike, reading))
         .or_else(|| sustained.then_some((Cause::Sustained, share)));

      if let Some((cause, reading)) = triggered {
         state.until = now.saturating_add(limits.hold_minutes * 60);
         if !was_up {
            state.since = Some(now);
            state.cause = Some(cause);
            // From here on the reports count the visitors the check let
            // through. The minutes that raised the verdict are what the hold
            // is for; left in the window they would go on extending it until
            // the last of them aged out, a whole window later.
            state.window.clear();
            return Some(Change::Raised {
               share: reading,
               cause,
            });
         }
         if cause == Cause::Spike {
            state.cause = Some(Cause::Spike);
         }
         return None;
      }

      // Under the trigger, but the verdict stands until it lapses.
      if was_up || state.until == 0 {
         return None;
      }
      state.clear_verdict(now);
      drop(state);
      Some(Change::Lifted)
   }

   #[must_use]
   pub fn level(&self, now: i64) -> Level {
      if self.state().until > now {
         Level::Flooding
      } else {
         Level::Calm
      }
   }

   /// The share to show while the gate is up for a flood, `None` when it is
   /// not. The gate calls this on every request, so it is one lock.
   #[must_use]
   pub fn flood_share(&self, now: i64) -> Option<u32> {
      let state = self.state();
      (state.until > now).then_some(state.share)
   }

   /// The last measured fallback share, in percent.
   #[must_use]
   pub fn share(&self) -> u32 {
      self.state().share
   }

   /// Minutes a verdict is held after the last flooded report.
   #[must_use]
   pub fn hold_minutes(&self) -> i64 {
      self.state().limits.hold_minutes
   }

   /// The verdict and the numbers behind it, for the admin dashboard.
   #[must_use]
   pub fn status(&self, now: i64) -> Status {
      let state = self.state();
      let limits = state.limits;
      let flooding = state.until > now;
      let (off_primary, total) = state.window_totals();
      Status {
         flooding,
         cause: state.cause.filter(|_| flooding),
         since: state.since.filter(|_| flooding),
         until: flooding.then_some(state.until),
         share: state.share,
         sample: state.sample,
         observed_at: state.observed_at,
         streak_minutes: state.streak_minutes,
         flood_percent: limits.percent,
         window_minutes: limits.window_minutes,
         window_share: percent_of(off_primary, total),
         window_reports: u32::try_from(state.window.len()).unwrap_or(u32::MAX),
         window_ready: state.seen >= limits.window_minutes,
         sustained_percent: limits.sustained_percent,
         sustained_minutes: limits.sustained_minutes,
         hold_minutes: limits.hold_minutes,
      }
   }

   /// Minutes the flood share is taken over.
   #[must_use]
   pub fn window_minutes(&self) -> u32 {
      self.state().limits.window_minutes
   }
}

#[must_use]
pub fn now() -> i64 {
   OffsetDateTime::now_utc().unix_timestamp()
}

#[cfg(test)]
mod tests {
   use super::*;

   fn pressure() -> Pressure {
      Pressure::new(50, 10)
   }

   #[test]
   fn a_small_sample_is_never_a_flood() {
      let pressure = pressure();
      assert_eq!(pressure.observe(9, 10, 1_000), None);
      assert_eq!(pressure.level(1_000), Level::Calm);
      assert_eq!(pressure.flood_share(1_000), None);
   }

   #[test]
   fn half_the_pages_falling_back_raises_the_verdict_once() {
      let pressure = pressure();
      assert_eq!(
         pressure.observe(100, 200, 1_000),
         Some(Change::Raised {
            share: 50,
            cause: Cause::Spike,
         })
      );
      assert_eq!(pressure.observe(120, 200, 1_060), None);
      assert_eq!(pressure.share(), 60);
      assert_eq!(pressure.level(1_060), Level::Flooding);
      assert_eq!(pressure.flood_share(1_060), Some(60));
   }

   #[test]
   fn a_busy_minute_under_the_trigger_does_not_raise_it() {
      let pressure = pressure();
      assert_eq!(pressure.observe(98, 200, 1_000), None);
      assert_eq!(pressure.share(), 49);
      assert_eq!(pressure.level(1_000), Level::Calm);
   }

   #[test]
   fn the_verdict_outlives_the_last_minute_above_the_trigger() {
      let pressure = pressure();
      pressure.observe(150, 200, 1_000);
      // Quiet, but held: a flood that pauses does not get straight back in.
      assert_eq!(pressure.observe(0, 200, 1_060), None);
      assert_eq!(pressure.level(1_060), Level::Flooding);
      // Lapsed, and the lift is reported once.
      assert_eq!(pressure.observe(0, 200, 1_600), Some(Change::Lifted));
      assert_eq!(pressure.level(1_600), Level::Calm);
      assert_eq!(pressure.observe(0, 200, 1_660), None);
   }

   #[test]
   fn a_second_flood_after_the_lift_raises_again() {
      let pressure = pressure();
      pressure.observe(100, 200, 1_000);
      pressure.observe(0, 200, 1_600);
      assert_eq!(
         pressure.observe(100, 200, 2_000),
         Some(Change::Raised {
            share: 50,
            cause: Cause::Spike,
         })
      );
   }

   #[test]
   fn sustained_fallback_streak_raises_and_extends_hold() {
      let pressure = Pressure::with_sustained(50, 3, 5, 10);
      for minute in 0..4_i64 {
         assert_eq!(pressure.observe(349, 9_240, 1_000 + minute * 60), None);
         assert_eq!(pressure.level(1_000 + minute * 60), Level::Calm);
      }
      assert_eq!(pressure.status(1_180), Status {
         flooding:          false,
         cause:             None,
         since:             None,
         until:             None,
         share:             3,
         sample:            9_240,
         observed_at:       Some(1_180),
         streak_minutes:    4,
         flood_percent:     50,
         window_minutes:    1,
         window_share:      3,
         window_reports:    1,
         window_ready:      true,
         sustained_percent: 3,
         sustained_minutes: 5,
         hold_minutes:      10,
      });

      // 5th consecutive minute at >= 3% triggers Cause::Sustained.
      assert_eq!(
         pressure.observe(349, 9_240, 1_240),
         Some(Change::Raised {
            share: 3,
            cause: Cause::Sustained,
         })
      );
      // The window starts over under the verdict.
      assert_eq!(pressure.status(1_240), Status {
         flooding:          true,
         cause:             Some(Cause::Sustained),
         since:             Some(1_240),
         until:             Some(1_840),
         share:             3,
         sample:            9_240,
         observed_at:       Some(1_240),
         streak_minutes:    5,
         flood_percent:     50,
         window_minutes:    1,
         window_share:      0,
         window_reports:    0,
         window_ready:      true,
         sustained_percent: 3,
         sustained_minutes: 5,
         hold_minutes:      10,
      });

      // Continuing sustained pressure extends `until` while preserving `since`.
      assert_eq!(pressure.observe(400, 9_240, 1_300), None);
      let extended = pressure.status(1_300);
      assert!(extended.flooding);
      assert_eq!(extended.cause, Some(Cause::Sustained));
      assert_eq!(extended.since, Some(1_240));
      assert_eq!(extended.until, Some(1_900));
      assert_eq!(extended.streak_minutes, 6);

      // A single-minute spike while already sustained upgrades cause to Spike.
      assert_eq!(pressure.observe(5_000, 9_240, 1_360), None);
      assert_eq!(pressure.status(1_360).cause, Some(Cause::Spike));
      assert_eq!(pressure.status(1_360).until, Some(1_960));

      // Quiet minute inside the hold resets the streak without lifting yet.
      assert_eq!(pressure.observe(0, 9_240, 1_420), None);
      assert_eq!(pressure.status(1_420).streak_minutes, 0);
      assert!(pressure.status(1_420).flooding);

      // Once hold expires (`1_960`), the next calm report lifts and clears state.
      assert_eq!(pressure.observe(0, 9_240, 1_960), Some(Change::Lifted));
      assert_eq!(pressure.status(1_960), Status {
         flooding:          false,
         cause:             None,
         since:             None,
         until:             None,
         share:             0,
         sample:            9_240,
         observed_at:       Some(1_960),
         streak_minutes:    0,
         flood_percent:     50,
         window_minutes:    1,
         window_share:      0,
         window_reports:    1,
         window_ready:      true,
         sustained_percent: 3,
         sustained_minutes: 5,
         hold_minutes:      10,
      });
   }

   #[test]
   fn broken_sustained_streak_resets_before_reaching_threshold() {
      let pressure = Pressure::with_sustained(50, 3, 5, 10);
      for minute in 0..4_i64 {
         assert_eq!(pressure.observe(4, 100, 1_000 + minute * 60), None);
      }
      assert_eq!(pressure.status(1_180).streak_minutes, 4);

      // Below sustained_percent (2%) resets streak to 0.
      assert_eq!(pressure.observe(2, 100, 1_240), None);
      assert_eq!(pressure.status(1_240).streak_minutes, 0);
      assert_eq!(pressure.level(1_240), Level::Calm);

      // Must accumulate another full 5 minutes to trigger.
      for minute in 0..4_i64 {
         assert_eq!(pressure.observe(3, 100, 1_300 + minute * 60), None);
      }
      assert_eq!(pressure.level(1_480), Level::Calm);
      assert_eq!(
         pressure.observe(3, 100, 1_540),
         Some(Change::Raised {
            share: 3,
            cause: Cause::Sustained,
         })
      );
   }

   /// First pages off `UserTweets` and first pages in all, as reported each
   /// minute from 08:42 to 08:57 UTC on 2026-12-02. The pool's dry minute is
   /// at both ends, fifteen minutes apart, and between them `UserTweets`
   /// served 86% of the pages.
   const A_DRY_MINUTE: [(u64, u64); 15] = [
      (12_205, 13_414),
      (3_195, 15_195),
      (1_817, 14_324),
      (892, 12_814),
      (1_747, 14_660),
      (363, 13_458),
      (3_988, 16_341),
      (351, 11_548),
      (57, 13_532),
      (186, 13_834),
      (3_473, 14_364),
      (1_759, 14_455),
      (617, 13_733),
      (6_226, 14_404),
      (14_924, 15_065),
   ];

   #[test]
   fn the_minute_before_the_pool_refills_is_not_a_flood() {
      // Judged minute by minute, the last of them is: 99% of its pages fell
      // back, and the gate went up with `floodPercent = 99`.
      let by_the_minute = Pressure::new(99, 15);
      // Over the quarter hour it ends, a quarter of the pages did.
      let by_the_window = Pressure::new(99, 15).over_window(15);
      let even_at_half = Pressure::new(50, 15).over_window(15);
      let mut now = 1_000;
      let mut raised = Vec::new();
      for (off_primary, total) in A_DRY_MINUTE {
         raised.push(by_the_minute.observe(off_primary, total, now));
         assert_eq!(by_the_window.observe(off_primary, total, now), None);
         assert_eq!(even_at_half.observe(off_primary, total, now), None);
         now += 60;
      }
      assert_eq!(
         raised.last(),
         Some(&Some(Change::Raised {
            share: 99,
            cause: Cause::Spike,
         }))
      );
      assert_eq!(by_the_window.level(now), Level::Calm);
      assert_eq!(by_the_window.flood_share(now), None);
      let status = by_the_window.status(now);
      assert_eq!(status.share, 99);
      assert_eq!(status.window_share, 24);
      assert_eq!(status.window_reports, 15);
      assert!(status.window_ready);
   }

   #[test]
   fn a_flood_fills_the_window_within_minutes_and_the_hold_is_not_stretched() {
      let pressure = Pressure::new(50, 15).over_window(15);
      let mut now = 1_000;
      // A quarter hour of 14,000 pages a minute, one in twenty falling back.
      for _ in 0..15 {
         assert_eq!(pressure.observe(700, 14_000, now), None);
         now += 60;
      }
      // Then 100,000 a minute that the pool cannot serve. Weighted by pages,
      // three such minutes outweigh the twelve calm ones left beside them.
      assert_eq!(pressure.observe(90_000, 100_000, now), None);
      assert_eq!(pressure.status(now).window_share, 33);
      now += 60;
      assert_eq!(pressure.observe(90_000, 100_000, now), None);
      assert_eq!(pressure.status(now).window_share, 49);
      now += 60;
      assert_eq!(
         pressure.observe(90_000, 100_000, now),
         Some(Change::Raised {
            share: 59,
            cause: Cause::Spike,
         })
      );
      let raised_at = now;
      assert_eq!(pressure.status(now).until, Some(raised_at + 15 * 60));
      assert_eq!(pressure.status(now).window_reports, 0);

      // The check cuts the flood off. The minutes that raised the verdict
      // do not go on extending it from inside the window: it lapses one
      // hold after it went up.
      for _ in 0..14 {
         now += 60;
         assert_eq!(pressure.observe(0, 3_500, now), None);
         assert_eq!(pressure.status(now).until, Some(raised_at + 15 * 60));
      }
      now += 60;
      assert_eq!(pressure.level(now), Level::Calm);
      assert_eq!(pressure.observe(0, 3_500, now), Some(Change::Lifted));

      // A flood that comes straight back is weighed against the quiet
      // minutes under the check, and outweighs them at once.
      now += 60;
      assert_eq!(
         pressure.observe(90_000, 100_000, now),
         Some(Change::Raised {
            share: 60,
            cause: Cause::Spike,
         })
      );
   }

   #[test]
   fn a_flood_that_gets_past_the_check_keeps_the_verdict_up() {
      let pressure = Pressure::new(50, 15).over_window(3);
      for minute in 0..3_i64 {
         pressure.observe(0, 1_000, 1_000 + minute * 60);
      }
      assert_eq!(
         pressure.observe(9_000, 10_000, 1_180),
         Some(Change::Raised {
            share: 75,
            cause: Cause::Spike,
         })
      );
      // Still flooded a minute later: the hold starts over from there.
      assert_eq!(pressure.observe(9_000, 10_000, 1_240), None);
      assert_eq!(pressure.status(1_240).until, Some(1_240 + 15 * 60));
   }

   #[test]
   fn nothing_is_called_a_flood_before_a_whole_window_has_been_seen() {
      let pressure = Pressure::new(50, 10).over_window(5);
      for minute in 0..4_i64 {
         let now = 1_000 + minute * 60;
         assert_eq!(pressure.observe(900, 1_000, now), None);
         assert_eq!(pressure.level(now), Level::Calm);
         assert!(!pressure.status(now).window_ready);
      }
      assert_eq!(pressure.status(1_180).window_share, 90);
      assert_eq!(
         pressure.observe(900, 1_000, 1_240),
         Some(Change::Raised {
            share: 90,
            cause: Cause::Spike,
         })
      );
   }

   #[test]
   fn an_empty_minute_is_a_minute_of_the_window_and_a_thin_window_is_not_judged() {
      // A quiet site: nothing was asked for, then a flood. The empty minutes
      // weigh nothing, so its first minute is the whole reading.
      let quiet = Pressure::new(50, 10).over_window(3);
      assert_eq!(quiet.observe(0, 0, 1_000), None);
      assert_eq!(quiet.observe(0, 0, 1_060), None);
      assert_eq!(
         quiet.observe(4_000, 5_000, 1_120),
         Some(Change::Raised {
            share: 80,
            cause: Cause::Spike,
         })
      );

      // A window needs `MIN_SAMPLE` pages for each of its minutes. Forty in
      // three minutes is a hiccup, a hundred and twenty is a reading.
      let thin = Pressure::new(50, 10).over_window(3);
      assert_eq!(thin.observe(0, 0, 1_000), None);
      assert_eq!(thin.observe(0, 0, 1_060), None);
      assert_eq!(thin.observe(40, 40, 1_120), None);
      assert_eq!(thin.observe(40, 40, 1_180), None);
      assert_eq!(
         thin.observe(40, 40, 1_240),
         Some(Change::Raised {
            share: 100,
            cause: Cause::Spike,
         })
      );
   }

   #[test]
   fn a_report_that_left_the_window_no_longer_counts() {
      let pressure = Pressure::new(50, 10).over_window(3);
      assert_eq!(pressure.observe(900, 1_000, 1_000), None);
      assert_eq!(pressure.observe(0, 1_000, 1_060), None);
      assert_eq!(pressure.observe(0, 1_000, 1_120), None);
      assert_eq!(pressure.status(1_120).window_share, 30);
      // The fourth report pushes the first out.
      assert_eq!(pressure.observe(0, 1_000, 1_180), None);
      assert_eq!(pressure.status(1_180).window_share, 0);
      assert_eq!(pressure.status(1_180).window_reports, 3);
   }

   #[test]
   fn the_window_is_kept_within_a_minute_and_a_day() {
      assert_eq!(Pressure::new(50, 10).window_minutes(), 1);
      assert_eq!(Pressure::new(50, 10).over_window(0).window_minutes(), 1);
      assert_eq!(Pressure::new(50, 10).over_window(15).window_minutes(), 15);
      assert_eq!(
         Pressure::new(50, 10).over_window(u32::MAX).window_minutes(),
         MAX_WINDOW_MINUTES
      );
   }

   /// The flood trigger alone, over `window_minutes`, held a quarter hour.
   const fn limits(percent: u32, window_minutes: u32) -> Limits {
      Limits {
         automatic: true,
         percent,
         window_minutes,
         sustained_percent: 0,
         sustained_minutes: 0,
         hold_minutes: 15,
      }
   }

   #[test]
   fn limits_that_cannot_be_acted_on_are_put_right() {
      let pressure = Pressure::with_limits(Limits {
         automatic:         true,
         percent:           50,
         window_minutes:    0,
         sustained_percent: 3,
         sustained_minutes: 0,
         hold_minutes:      -5,
      });
      assert_eq!(pressure.limits(), Limits {
         automatic:         true,
         percent:           50,
         window_minutes:    1,
         sustained_percent: 3,
         sustained_minutes: 1,
         hold_minutes:      1,
      });
      // The same through a change made while it runs.
      pressure.reconfigure(limits(50, u32::MAX), 1_000);
      assert_eq!(pressure.window_minutes(), MAX_WINDOW_MINUTES);
      assert_eq!(pressure.hold_minutes(), 15);
   }

   #[test]
   fn the_window_is_widened_while_it_runs_and_judged_once_it_has_filled() {
      // As the site ran on 2026-12-02: 99%, judged by the minute.
      let pressure = Pressure::with_limits(limits(99, 1));
      assert_eq!(pressure.observe(700, 14_000, 940), None);
      // The operator widens it to X's quarter hour. No restart.
      assert!(!pressure.reconfigure(limits(99, 15), 1_000));
      assert_eq!(pressure.limits(), limits(99, 15));
      assert!(!pressure.status(1_000).window_ready);

      // The window fills, and the dry minute that ends the quarter hour is
      // weighed with the fourteen before it. None of them is a flood.
      let mut now = 1_000;
      for (off_primary, total) in A_DRY_MINUTE {
         assert_eq!(pressure.observe(off_primary, total, now), None);
         now += 60;
      }
      assert!(pressure.status(now).window_ready);
      assert_eq!(pressure.status(now).window_share, 24);
      assert_eq!(pressure.level(now), Level::Calm);

      // A trigger set under the window's reading does nothing by itself: the
      // next report is what is judged by it.
      assert!(!pressure.reconfigure(limits(15, 15), now));
      assert_eq!(pressure.level(now), Level::Calm);
      assert_eq!(
         pressure.observe(700, 14_000, now),
         Some(Change::Raised {
            share: 19,
            cause: Cause::Spike,
         })
      );
   }

   #[test]
   fn a_window_made_shorter_keeps_its_newest_minutes() {
      let pressure = Pressure::with_limits(limits(80, 5));
      for (minute, off_primary) in [0, 0, 0, 900, 900].into_iter().enumerate() {
         let now = 1_000 + i64::try_from(minute).unwrap() * 60;
         assert_eq!(pressure.observe(off_primary, 1_000, now), None);
      }
      assert_eq!(pressure.status(1_240).window_share, 36);

      // Two minutes back, it is the two flooded ones that are left, and
      // there are enough of them to be judged.
      assert!(!pressure.reconfigure(limits(80, 2), 1_250));
      let status = pressure.status(1_250);
      assert_eq!((status.window_reports, status.window_share), (2, 90));
      assert!(status.window_ready);
      assert_eq!(
         pressure.observe(900, 1_000, 1_300),
         Some(Change::Raised {
            share: 90,
            cause: Cause::Spike,
         })
      );
   }

   #[test]
   fn switched_off_it_reads_every_minute_and_raises_nothing() {
      let pressure = Pressure::with_limits(limits(50, 1));
      assert_eq!(
         pressure.observe(900, 1_000, 1_000),
         Some(Change::Raised {
            share: 90,
            cause: Cause::Spike,
         })
      );
      let off = Limits {
         automatic: false,
         ..limits(50, 1)
      };
      // The verdict comes down with the switch, not a hold later.
      assert!(pressure.reconfigure(off, 1_010));
      assert_eq!(pressure.level(1_010), Level::Calm);
      assert_eq!(pressure.flood_share(1_010), None);
      assert!(!pressure.reconfigure(off, 1_020));

      // The flood goes on and is read, for the dashboard, and judged by
      // nobody. No lift is reported either: there was nothing left to lift.
      assert_eq!(pressure.observe(950, 1_000, 1_060), None);
      assert_eq!(pressure.share(), 95);
      assert_eq!(pressure.level(1_060), Level::Calm);

      // Switched on again, the next report decides.
      assert!(!pressure.reconfigure(limits(50, 1), 1_070));
      assert_eq!(pressure.level(1_070), Level::Calm);
      assert_eq!(
         pressure.observe(900, 1_000, 1_120),
         Some(Change::Raised {
            share: 90,
            cause: Cause::Spike,
         })
      );
   }

   #[test]
   fn a_shorter_hold_shortens_a_verdict_that_is_up_and_a_longer_one_waits() {
      let pressure = Pressure::with_limits(limits(50, 1));
      pressure.observe(900, 1_000, 1_000);
      assert_eq!(pressure.status(1_000).until, Some(1_000 + 15 * 60));

      let held = |minutes| {
         Limits {
            hold_minutes: minutes,
            ..limits(50, 1)
         }
      };
      assert!(!pressure.reconfigure(held(5), 1_060));
      assert_eq!(pressure.status(1_060).until, Some(1_060 + 5 * 60));
      // Longer, it is the next flooded report that is held longer.
      assert!(!pressure.reconfigure(held(60), 1_070));
      assert_eq!(pressure.status(1_070).until, Some(1_060 + 5 * 60));
      assert_eq!(pressure.observe(900, 1_000, 1_120), None);
      assert_eq!(pressure.status(1_120).until, Some(1_120 + 60 * 60));
   }

   #[test]
   fn a_streak_counted_against_another_share_starts_over() {
      let sustained = |percent, minutes| {
         Limits {
            sustained_percent: percent,
            sustained_minutes: minutes,
            ..limits(99, 1)
         }
      };
      let pressure = Pressure::with_limits(sustained(3, 5));
      for minute in 0..4_i64 {
         assert_eq!(pressure.observe(40, 1_000, 1_000 + minute * 60), None);
      }
      assert_eq!(pressure.status(1_180).streak_minutes, 4);

      // Fewer minutes of the same share: the four already counted stand.
      assert!(!pressure.reconfigure(sustained(3, 4), 1_190));
      assert_eq!(pressure.status(1_190).streak_minutes, 4);
      // Another share: they were not counted against it.
      assert!(!pressure.reconfigure(sustained(4, 2), 1_200));
      assert_eq!(pressure.status(1_200).streak_minutes, 0);
      assert_eq!(pressure.observe(40, 1_000, 1_240), None);
      assert_eq!(
         pressure.observe(40, 1_000, 1_300),
         Some(Change::Raised {
            share: 4,
            cause: Cause::Sustained,
         })
      );
   }

   #[test]
   fn an_operator_lifts_the_verdict_and_the_readings_start_over() {
      let pressure = Pressure::with_limits(limits(50, 3));
      assert_eq!(pressure.observe(900, 1_000, 1_000), None);
      assert_eq!(pressure.observe(900, 1_000, 1_060), None);
      assert_eq!(
         pressure.observe(900, 1_000, 1_120),
         Some(Change::Raised {
            share: 90,
            cause: Cause::Spike,
         })
      );

      assert!(pressure.lift(1_130));
      assert_eq!(pressure.level(1_130), Level::Calm);
      assert_eq!(pressure.flood_share(1_130), None);
      let status = pressure.status(1_130);
      assert_eq!(
         (status.cause, status.since, status.until),
         (None, None, None)
      );
      assert!(!status.window_ready);
      // There is nothing to lift twice.
      assert!(!pressure.lift(1_131));

      // The flood goes on. The minutes that raised the verdict do not put
      // it straight back: it takes a whole new window of them, and the lift
      // is not reported a second time by the report that follows it.
      assert_eq!(pressure.observe(900, 1_000, 1_180), None);
      assert_eq!(pressure.observe(900, 1_000, 1_240), None);
      assert_eq!(pressure.level(1_240), Level::Calm);
      assert_eq!(
         pressure.observe(900, 1_000, 1_300),
         Some(Change::Raised {
            share: 90,
            cause: Cause::Spike,
         })
      );
   }

   #[test]
   fn a_lifted_sustained_verdict_needs_a_whole_new_streak() {
      let pressure = Pressure::with_sustained(99, 3, 3, 10);
      assert_eq!(pressure.observe(40, 1_000, 1_000), None);
      assert_eq!(pressure.observe(40, 1_000, 1_060), None);
      assert_eq!(
         pressure.observe(40, 1_000, 1_120),
         Some(Change::Raised {
            share: 4,
            cause: Cause::Sustained,
         })
      );
      assert!(pressure.lift(1_130));
      assert_eq!(pressure.status(1_130).streak_minutes, 0);
      assert_eq!(pressure.observe(40, 1_000, 1_180), None);
      assert_eq!(pressure.observe(40, 1_000, 1_240), None);
      assert_eq!(
         pressure.observe(40, 1_000, 1_300),
         Some(Change::Raised {
            share: 4,
            cause: Cause::Sustained,
         })
      );
   }
}
