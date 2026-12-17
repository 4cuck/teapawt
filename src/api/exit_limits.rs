//! Cloudflare's rate limit on a visitor, and what was mistaken for it.
//!
//! X's edge answers some calls `429` with Cloudflare's "Error 1015, you are
//! being rate limited" page, and a `retry-after` that counts down from 60 to
//! the second. For a week these were taken for X refusing the account: the
//! account was rested two minutes or more, and after enough of them moved to
//! another pool. On 2026-12-16 there were a thousand a minute.
//!
//! They are not the account's, and they are not quite the exit's either.
//! The edge limits a *visitor*: the calls that carry Cloudflare's clearance
//! cookie (`cf_clearance`, what a browser is handed for passing the
//! JavaScript check on x.com), from one address and one browser's
//! fingerprint. Whichever accounts' cookies those calls carry, they are one
//! visitor to it, and one visitor may make about sixty calls of one query in
//! a minute. Past that, every such call is answered with the page for a
//! minute. Calls without the cookie are not counted with them.
//!
//! This server mints a clearance for every Chrome account, for its searches
//! and its settings, and the jar then sent it back on every call. So the
//! thirty or forty Chrome accounts pinned to each exit were one visitor
//! asking for `TweetDetail` seven times a second, and were banned from it
//! within seconds of each ban ending. The fix is in
//! [`takes_clearance`](super::cookies::takes_clearance): the cookie goes
//! only where it is minted for.
//!
//! Measured on 2026-12-16, through single exits, with `UserByScreenName`,
//! which nothing else here sends:
//!
//! * With the cookie, at twelve calls a second between a dozen accounts, the
//!   ban came after 85 to 126 calls, seven to ten seconds in, five times out
//!   of five; at five a second, after about a hundred, half a minute in.
//!   Sixty calls in three seconds and nothing after were answered.
//! * Without it, the same accounts through such an exit made 1,560 calls in
//!   eighty seconds, thirty a second at the end, and every one was answered.
//! * During a ban, every Chrome account on the exit was refused, those that
//!   had sent nothing included; the Edge, Firefox, Opera and Safari accounts
//!   there, which hold no clearance, were answered. A refused account was
//!   answered at once when the same call left the cookie out, and went on
//!   being refused when it left out any other, Cloudflare's `__cf_bm`
//!   included. It was answered with the cookie too over HTTP/2, or under
//!   another browser's TLS, and refused under any browser's headers: the
//!   visitor is told by the address and the transport's fingerprint.
//! * The ban is on one query: through an exit refusing `TweetDetail`, the
//!   same account was answered `UserByScreenName` in the same second.
//! * A refusal with `retry-after: 50` was followed, two seconds apart, by `45,
//!   43, 41` and so on down to `0`, and by an answer 49 seconds after it.
//! * In an hour of the server's own calls, 47,000 were refused this way.
//!   Fifty-nine of them were calls that carried no clearance.
//! * The header a browser sends that this did not, `timezone`, changed
//!   nothing: of 24 calls on accounts the pool had resting, 20 were answered
//!   without it and the same 20 with it.
//!
//! What is kept here is a count, for the minute's report: which exits were
//! answered with the page for which query, and what they had sent of it. A
//! call so refused is given back to its account, the account sits that query
//! out for exactly the time the page says, with nothing held against it, and
//! the call is sent again through another exit.
//!
//! Two things were tried before the cookie was found, and taken out again:
//! passing over every account on an exit while it was banned, and holding
//! each exit to what the ban said the edge allowed. Both took the ban for
//! the exit's, and so kept the accounts that were never banned, the ones
//! without a clearance, from the calls they were being answered. More than
//! half of every busy query was turned away for the minutes each ran.

use std::{
   array,
   collections::HashMap,
   sync::{
      Arc,
      PoisonError,
      RwLock,
      atomic::{
         AtomicU32,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
   time::{
      Duration,
      SystemTime,
      UNIX_EPOCH,
   },
};

/// The seconds an exit's calls of a query are kept for.
const KEPT_SECS: u64 = 60;

/// The seconds before a refusal that say how fast the exit was sending.
const BEFORE_SECS: u64 = 10;

/// How long the edge refuses a visitor a query, where its answer does not
/// say. Every ban measured was this long.
const DEFAULT_BAN: Duration = Duration::from_secs(60);

/// The longest a ban is believed for, whatever the answer says.
const LONGEST_BAN: Duration = Duration::from_secs(300);

/// Added to what the answer says is left of a ban, so the first call after
/// it is not the last one refused.
const BAN_MARGIN: Duration = Duration::from_secs(1);

/// Bits of a second's counter that hold the count, under the second itself.
const COUNT_BITS: u32 = 24;
const COUNT_MASK: u64 = (1 << COUNT_BITS) - 1;

/// What a refusal with the edge's page came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ban {
   /// Seconds the page says are left, and one more: how long the account
   /// that was refused sits the query out.
   pub secs:        u64,
   /// Whether this is the first refusal of this ban seen through the exit.
   /// The ones after it, of calls on other accounts, are the same ban.
   pub news:        bool,
   /// Calls the exit had sent of the query in the ten seconds before, and in
   /// the minute before, on every account pinned to it.
   pub in_ten_secs: u32,
   pub in_a_minute: u32,
}

/// One exit, one query.
struct Cell {
   /// Unix milliseconds the last ban seen through the exit runs until.
   banned_until: AtomicU64,
   /// Calls sent in each of the last [`KEPT_SECS`] seconds: the second in
   /// the high bits over its count, so one compare-and-swap moves both.
   seconds:      [AtomicU64; KEPT_SECS as usize],
   /// Bans, and calls refused, since the last report.
   bans:         AtomicU32,
   refused:      AtomicU32,
}

impl Default for Cell {
   fn default() -> Self {
      Self {
         banned_until: AtomicU64::new(0),
         seconds:      array::from_fn(|_| AtomicU64::new(0)),
         bans:         AtomicU32::new(0),
         refused:      AtomicU32::new(0),
      }
   }
}

impl Cell {
   fn sent(&self, now_secs: u64) {
      let slot = &self.seconds[usize::try_from(now_secs % KEPT_SECS).unwrap_or(0)];
      let mut seen = slot.load(Ordering::Relaxed);
      loop {
         let next = if seen >> COUNT_BITS == now_secs {
            seen + 1
         } else {
            (now_secs << COUNT_BITS) | 1
         };
         match slot.compare_exchange_weak(seen, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(actual) => seen = actual,
         }
      }
   }

   /// Calls sent in the `span` seconds that end with `now_secs`.
   fn recent(&self, now_secs: u64, span: u64) -> u32 {
      self
         .seconds
         .iter()
         .map(|slot| {
            let seen = slot.load(Ordering::Relaxed);
            let second = seen >> COUNT_BITS;
            if second <= now_secs && now_secs - second < span {
               u32::try_from(seen & COUNT_MASK).unwrap_or(u32::MAX)
            } else {
               0
            }
         })
         .fold(0, u32::saturating_add)
   }
}

/// Every exit's count for one query.
pub struct QueryLimits {
   cells:       Box<[Cell]>,
   /// What the banned exits had sent in the ten seconds before their bans,
   /// added up over the bans since the last report.
   sent_before: AtomicU64,
}

impl QueryLimits {
   fn new(exits: usize) -> Self {
      Self {
         cells:       (0..exits.max(1)).map(|_| Cell::default()).collect(),
         sent_before: AtomicU64::new(0),
      }
   }

   /// A call of the query went out through `exit`.
   pub fn sent(&self, exit: usize, now_ms: u64) {
      if let Some(cell) = self.cells.get(exit) {
         cell.sent(now_ms / 1000);
      }
   }

   /// The edge answered a call of the query through `exit` with its page,
   /// and `wait` is what it said is left of the ban.
   ///
   /// `None` for an exit nobody knows.
   pub fn banned(&self, exit: usize, wait: Option<Duration>, now_ms: u64) -> Option<Ban> {
      let cell = self.cells.get(exit)?;
      let wait = wait
         .map_or(DEFAULT_BAN, |left| left.saturating_add(BAN_MARGIN))
         .clamp(BAN_MARGIN, LONGEST_BAN);
      let until = now_ms.saturating_add(u64::try_from(wait.as_millis()).unwrap_or(u64::MAX));
      cell.refused.fetch_add(1, Ordering::Relaxed);
      // Calls refused while a ban seen here still runs are that ban. Two
      // refused together are one, and the first to say so counts it.
      let known = cell.banned_until.load(Ordering::Relaxed);
      let news = known <= now_ms
         && cell
            .banned_until
            .compare_exchange(known, until, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok();
      let now_secs = now_ms / 1000;
      let in_ten_secs = cell.recent(now_secs, BEFORE_SECS);
      if news {
         cell.bans.fetch_add(1, Ordering::Relaxed);
         self
            .sent_before
            .fetch_add(u64::from(in_ten_secs), Ordering::Relaxed);
      }
      Some(Ban {
         secs: wait.as_secs(),
         news,
         in_ten_secs,
         in_a_minute: cell.recent(now_secs, KEPT_SECS),
      })
   }
}

#[derive(Default)]
struct Inner {
   /// How many exits there are. One, the server's own address, until told.
   exits:   AtomicUsize,
   queries: RwLock<HashMap<String, Arc<QueryLimits>>>,
}

/// Which exits the edge has answered with its rate-limit page, for which
/// queries. One handle, shared by the pool that counts what goes out and the
/// client that reads the answers.
#[derive(Clone, Default)]
pub struct ExitLimits {
   inner: Arc<Inner>,
}

/// Unix milliseconds now.
#[must_use]
pub fn now_ms() -> u64 {
   SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(u64::MAX))
}

impl ExitLimits {
   /// How many exits the accounts are pinned across. Said once, before a
   /// query is asked for: a query's exits are the ones there were when it
   /// was first seen.
   pub fn set_exits(&self, exits: usize) {
      self.inner.exits.store(exits.max(1), Ordering::Relaxed);
   }

   /// The counts of the query named `name`.
   #[must_use]
   pub fn query(&self, name: &str) -> Arc<QueryLimits> {
      if let Some(known) = self
         .inner
         .queries
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .get(name)
      {
         return Arc::clone(known);
      }
      let exits = self.inner.exits.load(Ordering::Relaxed);
      Arc::clone(
         self
            .inner
            .queries
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(QueryLimits::new(exits))),
      )
   }

   /// One line for each query the edge refused with its page since the last
   /// report: the calls refused, the bans they came to and what an exit had
   /// sent in the ten seconds before one, the exits with a ban still
   /// running, and what the exits sent of the query in the last minute, the
   /// busiest of them and all together.
   ///
   /// There should be none. A query that is here minute after minute is
   /// being counted by the edge again, and what it carried when the bans
   /// came says at what rate.
   #[must_use]
   pub fn report(&self, now_ms: u64) -> Vec<String> {
      let now_secs = now_ms / 1000;
      let queries = self
         .inner
         .queries
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let mut lines: Vec<(u32, String)> = queries
         .iter()
         .filter_map(|(name, limits)| {
            let exits = limits.cells.len();
            let (mut bans, mut refused, mut banned) = (0_u32, 0_u32, 0_usize);
            let (mut busiest, mut all) = (0_u32, 0_u64);
            for cell in &limits.cells {
               bans = bans.saturating_add(cell.bans.swap(0, Ordering::Relaxed));
               refused = refused.saturating_add(cell.refused.swap(0, Ordering::Relaxed));
               banned += usize::from(cell.banned_until.load(Ordering::Relaxed) > now_ms);
               let sent = cell.recent(now_secs, KEPT_SECS);
               busiest = busiest.max(sent);
               all += u64::from(sent);
            }
            let sent_before = limits.sent_before.swap(0, Ordering::Relaxed);
            (refused != 0).then(|| {
               let before = if bans == 0 {
                  String::new()
               } else {
                  format!(
                     " after {} calls in ten seconds each",
                     sent_before / u64::from(bans)
                  )
               };
               (
                  refused,
                  format!(
                     "{name}: {refused} calls refused with the edge's rate-limit page, in {bans} \
                      bans{before}; {banned} of {exits} exits have one running; in the last \
                      minute the busiest exit sent {busiest} and all of them {all}"
                  ),
               )
            })
         })
         .collect();
      lines.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
      lines.into_iter().map(|(_, line)| line).collect()
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   const T0: u64 = 1_800_000_000_000;

   const fn secs(count: u64) -> u64 {
      count * 1000
   }

   fn send(limits: &QueryLimits, exit: usize, calls: u32, at_ms: u64) {
      for _ in 0..calls {
         limits.sent(exit, at_ms);
      }
   }

   #[test]
   fn an_exits_calls_are_counted_by_the_second() {
      let cell = Cell::default();
      let start = T0 / 1000;
      assert_eq!(cell.recent(start, KEPT_SECS), 0);
      for second in 0..60 {
         cell.sent(start + second);
         cell.sent(start + second);
      }
      assert_eq!(cell.recent(start + 59, KEPT_SECS), 120);
      assert_eq!(cell.recent(start + 59, BEFORE_SECS), 20);
      // A second on, the first second's calls are out of the minute.
      assert_eq!(cell.recent(start + 60, KEPT_SECS), 118);
      assert_eq!(cell.recent(start + 60, BEFORE_SECS), 18);
      assert_eq!(cell.recent(start + 89, KEPT_SECS), 60);
      // Sent into a second the minute has been round to, the old count goes.
      cell.sent(start + 60);
      assert_eq!(cell.recent(start + 60, KEPT_SECS), 119);
      // Nothing sent for longer than is kept, nothing is counted.
      assert_eq!(cell.recent(start + 180, KEPT_SECS), 0);
      // A clock that steps back does not count what is ahead of it.
      assert_eq!(cell.recent(start - 1, KEPT_SECS), 0);
   }

   #[test]
   fn a_refusal_says_how_long_and_what_the_exit_had_sent() {
      let limits = ExitLimits::default();
      limits.set_exits(3);
      let detail = limits.query("TweetDetail");
      send(&detail, 1, 7, T0 - secs(30));
      send(&detail, 1, 80, T0 - secs(4));
      // What X said is left, and a second; and what the exit had sent.
      assert_eq!(
         detail.banned(1, Some(Duration::from_secs(50)), T0),
         Some(Ban {
            secs:        51,
            news:        true,
            in_ten_secs: 80,
            in_a_minute: 87,
         })
      );
      // The same handle is the pool's and the client's, and calls refused
      // on other accounts while that ban runs are the same ban, each with
      // what is left of it.
      let again = limits
         .clone()
         .query("TweetDetail")
         .banned(1, Some(Duration::from_secs(47)), T0 + secs(3))
         .unwrap();
      assert_eq!((again.secs, again.news), (48, false));
      // Another exit's is its own, and so is the next one here.
      assert!(detail.banned(2, None, T0 + secs(3)).unwrap().news);
      assert!(!detail.banned(1, None, T0 + secs(50)).unwrap().news);
      assert!(detail.banned(1, None, T0 + secs(51)).unwrap().news);
   }

   #[test]
   fn a_ban_with_no_time_is_a_minute_and_none_is_believed_for_ever() {
      let limits = QueryLimits::new(2);
      assert_eq!(limits.banned(0, None, T0).unwrap().secs, 60);
      assert_eq!(
         limits
            .banned(1, Some(Duration::from_secs(86_400)), T0)
            .unwrap()
            .secs,
         300
      );
      // `retry-after: 0` is the ban ending now: a second, and no less.
      let limits = QueryLimits::new(1);
      assert_eq!(limits.banned(0, Some(Duration::ZERO), T0).unwrap().secs, 1);
      assert!(limits.banned(0, None, T0 + 1_000).unwrap().news);
   }

   #[test]
   fn an_exit_nobody_knows_is_left_alone() {
      let limits = ExitLimits::default();
      // Never told how many exits there are: one, the server's own address.
      let query = limits.query("TweetDetail");
      query.sent(7, T0);
      assert_eq!(query.banned(7, None, T0), None);
      assert!(limits.report(T0).is_empty());
      // The one there is counts like any other.
      assert!(query.banned(0, None, T0).unwrap().news);
   }

   #[test]
   fn the_report_says_which_queries_the_edge_refused_and_is_empty_otherwise() {
      let limits = ExitLimits::default();
      limits.set_exits(4);
      assert!(limits.report(T0).is_empty());
      // A query that is only being sent has nothing to say.
      limits.query("Followers").sent(0, T0);
      assert!(limits.report(T0).is_empty());

      let detail = limits.query("TweetDetail");
      for second in 0..60 {
         send(&detail, 2, 8, T0 - secs(second));
         send(&detail, 3, 12, T0 - secs(second));
      }
      detail
         .banned(2, Some(Duration::from_secs(60)), T0)
         .unwrap();
      detail
         .banned(2, Some(Duration::from_secs(60)), T0)
         .unwrap();
      limits.query("Retweeters").banned(0, None, T0).unwrap();
      assert_eq!(limits.report(T0), [
         "TweetDetail: 2 calls refused with the edge's rate-limit page, in 1 bans after 80 calls \
          in ten seconds each; 1 of 4 exits have one running; in the last minute the busiest \
          exit sent 720 and all of them 1200",
         "Retweeters: 1 calls refused with the edge's rate-limit page, in 1 bans after 0 calls \
          in ten seconds each; 1 of 4 exits have one running; in the last minute the busiest \
          exit sent 0 and all of them 0",
      ]);
      // What was said is not said again.
      assert!(limits.report(T0 + secs(30)).is_empty());
      // A call refused later in the same ban is said, as that ban's.
      detail.banned(2, None, T0 + secs(40)).unwrap();
      assert_eq!(limits.report(T0 + secs(45)), [
         "TweetDetail: 1 calls refused with the edge's rate-limit page, in 0 bans; 1 of 4 exits \
          have one running; in the last minute the busiest exit sent 180 and all of them 300"
      ]);
   }
}
