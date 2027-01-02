use std::{
   collections::{
      BTreeMap,
      HashMap,
      HashSet,
      VecDeque,
   },
   fmt::Write as _,
   ops::Deref,
   result::Result as StdResult,
   sync::{
      Arc,
      atomic::{
         AtomicBool,
         AtomicU16,
         AtomicU32,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
      SystemTime,
      UNIX_EPOCH,
   },
};

use data_encoding::BASE64;
use ring::hmac;
use serde::Serialize;
use time::format_description::well_known::Rfc3339;
#[cfg(test)] use tokio::fs;
use tokio::{
   sync::{
      Notify,
      OwnedSemaphorePermit,
      Semaphore,
   },
   time::sleep,
};

use super::{
   exit_limits::{
      self,
      ExitLimits,
   },
   limits_db,
   log_events::{
      self,
      Event,
   },
   methods::{
      Budget,
      RequestMethods,
      Verb,
   },
   queue::{
      AccountQueue,
      Outcome,
   },
};
use crate::{
   accounts::AccountStore,
   config::{
      SearchPacingConfig,
      ViewPacingConfig,
   },
   error::{
      Error,
      Result,
   },
   types::{
      AccountPool,
      Headroom,
      POST_PREFIX,
      RateLimit,
      RefusedAccountsConfig,
      SHARED_WINDOW_KEY,
      Session,
      SessionCredentials,
      SessionKind,
      SessionLimits,
      Spend,
      closed_to_suspended,
      is_profile_call,
      is_self_service,
      key_for,
      operation_name,
      window_key,
   },
};

/// Consecutive empty `SearchTimeline` answers from a supposedly valid
/// (verified) search account before an operational alert is logged.
pub const SEARCH_EMPTY_STREAK_ALERT: u32 = 20;

/// The fewest working accounts a pool has for the share of them X is
/// refusing a query to say anything ([`SessionPool::widely_refused`]).
const WIDE_REFUSAL_MIN_ACCOUNTS: usize = 10;

const fn is_search_empty_streak_milestone(streak: u32) -> bool {
   matches!(streak, SEARCH_EMPTY_STREAK_ALERT | 50 | 100 | 150 | 187)
      || (streak > 187 && streak.is_multiple_of(100))
}

#[derive(Debug, Clone, Serialize)]
pub struct AccountState {
   pub id:                        i64,
   pub username:                  String,
   pub kind:                      SessionKind,
   /// Effective runtime pool: `"search"`, `"search-pass"`, `"view"`,
   /// `"ct0_dead"`, or `"rejected"`.
   pub pool:                      &'static str,
   /// Underlying active pool (`"search"`, `"search-pass"`, or `"view"`) that
   /// the account returns to if a stale `ct0` is replaced or an operator
   /// reinstates it.
   pub home_pool:                 &'static str,
   /// Reserved for search once, in the view pool now. A health check that
   /// finds the account alive puts it back.
   pub demoted_from_search:       bool,
   pub available:                 bool,
   pub has_auth_token:            bool,
   pub ct0_present:               bool,
   pub ct0_len:                   usize,
   pub credentials_rejected:      bool,
   pub search_banned:             bool,
   pub profile_banned:            bool,
   pub ct0_dead:                  bool,
   /// X refused this account itself, so it cannot search. Kept for profile
   /// reads until one of those is refused too.
   pub suspended:                 bool,
   /// Both pools refused it: nothing is asked of this account again.
   pub retired:                   bool,
   /// The settings that hide NSFW media are off for this account.
   pub filters_cleared:           bool,
   /// Unix seconds before which a refused settings write is not retried.
   pub filters_retry_at:          i64,
   pub filters_failed:            bool,
   pub globally_limited:          bool,
   pub limited_at:                Option<i64>,
   pub profile_strikes:           u32,
   pub active_calls:              usize,
   pub last_active:               Option<i64>,
   pub search_empty_streak:       u32,
   pub search_empty_total:        u64,
   pub search_non_empty_total:    u64,
   pub search_rate_limited_total: u64,
   pub last_search_empty:         Option<i64>,
   pub rate_limits:               BTreeMap<String, RateLimit>,
   pub refused_operations:        BTreeMap<String, i64>,
   pub verified_operations:       BTreeMap<String, i64>,
}

/// Specific reasons an account is counted under "Out / unverified" for one or
/// more tracked operations.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OutReasons {
   pub ct0_dead:             bool,
   pub credentials_rejected: bool,
   pub retired:              bool,
   pub unverified_search:    bool,
   pub search_banned:        bool,
   pub search_404_cooldown:  bool,
   pub profile_banned:       bool,
   pub globally_limited:     bool,
   pub refused_operations:   Vec<String>,
}

impl OutReasons {
   #[must_use]
   pub const fn any(&self) -> bool {
      self.ct0_dead
         || self.credentials_rejected
         || self.retired
         || self.unverified_search
         || self.search_banned
         || self.search_404_cooldown
         || self.profile_banned
         || self.globally_limited
         || !self.refused_operations.is_empty()
   }

   #[must_use]
   pub fn matches_filter(&self, reason: &str, suspended: bool) -> bool {
      match reason {
         "ct0_dead" => self.ct0_dead,
         "credentials_rejected" => self.credentials_rejected,
         "unverified" => self.unverified_search,
         "retired" => self.retired,
         "suspended" => suspended,
         "search_banned" => self.search_banned,
         "profile_banned" => self.profile_banned,
         "refused" => !self.refused_operations.is_empty() || self.search_404_cooldown,
         "search_404" => self.search_404_cooldown,
         "globally_limited" => self.globally_limited,
         _ => true,
      }
   }

   fn merge(&mut self, other: Self) {
      self.ct0_dead |= other.ct0_dead;
      self.credentials_rejected |= other.credentials_rejected;
      self.retired |= other.retired;
      self.unverified_search |= other.unverified_search;
      self.search_banned |= other.search_banned;
      self.search_404_cooldown |= other.search_404_cooldown;
      self.profile_banned |= other.profile_banned;
      self.globally_limited |= other.globally_limited;
      for op in other.refused_operations {
         if !self.refused_operations.contains(&op) {
            self.refused_operations.push(op);
         }
      }
   }

   const fn priority_rank(&self, suspended: bool) -> u8 {
      if self.ct0_dead {
         0
      } else if self.credentials_rejected {
         1
      } else if self.unverified_search {
         2
      } else if self.retired {
         3
      } else if self.search_banned || self.profile_banned || suspended {
         4
      } else if !self.refused_operations.is_empty()
         || self.search_404_cooldown
         || self.globally_limited
      {
         5
      } else {
         6
      }
   }
}

/// Live summary of one account listed on the Out / unverified investigation
/// page.
#[derive(Debug, Clone, Serialize)]
pub struct OutAccountEntry {
   pub id:                  i64,
   pub username:            String,
   pub kind:                SessionKind,
   pub pool:                &'static str,
   pub home_pool:           &'static str,
   pub demoted_from_search: bool,
   pub has_auth_token:      bool,
   pub ct0_present:         bool,
   pub ct0_len:             usize,
   pub suspended:           bool,
   pub filters_cleared:     bool,
   pub filters_failed:      bool,
   pub verified_search:     bool,
   pub last_active:         Option<i64>,
   pub search_empty_streak: u32,
   pub profile_strikes:     u32,
   pub reasons:             OutReasons,
}

/// Summary of a bulk operator transfer between `search` and `search-pass`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PoolTransferSummary {
   pub moved:             usize,
   pub requested:         usize,
   pub available_before:  usize,
   pub from:              &'static str,
   pub to:                &'static str,
   pub search_after:      usize,
   pub search_pass_after: usize,
}

/// Summary of a bulk operator transfer between any two active pools
/// (`search`, `search-pass`, `view-clean`, `view-pass`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct AnyPoolTransferSummary {
   pub moved:             usize,
   pub requested:         usize,
   pub available_before:  usize,
   pub from:              &'static str,
   pub to:                &'static str,
   pub search_after:      usize,
   pub search_pass_after: usize,
   pub view_clean_after:  usize,
   pub view_pass_after:   usize,
}

/// Summary of a bulk operator transfer between `view-clean` (`view`) and
/// `view-pass`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct ViewPoolTransferSummary {
   pub moved:            usize,
   pub requested:        usize,
   pub available_before: usize,
   pub from:             &'static str,
   pub to:               &'static str,
   pub view_clean_after: usize,
   pub view_pass_after:  usize,
}

/// Counts per reason across the currently scoped operation/pool/search filter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OutBreakdown {
   pub total:                usize,
   pub ct0_dead:             usize,
   pub credentials_rejected: usize,
   pub unverified_search:    usize,
   pub retired:              usize,
   pub suspended:            usize,
   pub search_banned:        usize,
   pub profile_banned:       usize,
   pub refused:              usize,
   pub globally_limited:     usize,
}

/// Live out / unverified counts across every tracked operation and quarantine
/// pool tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OutOperationCounts {
   pub all_out:             usize,
   pub search_timeline:     usize,
   pub search_pass:         usize,
   pub user_tweets:         usize,
   pub user_by_screen_name: usize,
   pub tweet_detail:        usize,
   pub demoted_from_search: usize,
   pub ct0_dead_pool:       usize,
   pub rejected_pool:       usize,
}

/// One paginated slice of Out / unverified accounts from the live pool.
#[derive(Debug, Clone, Serialize)]
pub struct OutAccountsSnapshot {
   pub counts:         OutOperationCounts,
   pub breakdown:      OutBreakdown,
   pub total_filtered: usize,
   pub page:           usize,
   pub total_pages:    usize,
   pub page_size:      usize,
   pub accounts:       Vec<OutAccountEntry>,
   pub now:            i64,
}

/// An account's handle and whether the pool has it marked suspended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountMark {
   pub id:        i64,
   pub username:  String,
   pub suspended: bool,
}

/// Which accounts X has answered on the degraded search endpoints, and how
/// many could be asked next.
///
/// Read from the rate-limit window each account keeps for those calls, which
/// X's own response headers write and nothing here removes. It is therefore
/// a record of who was answered that does not depend on what this process
/// counted, and it survives a restart with the saved limits.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DegradedSearchAudit {
   /// Suspended view accounts in rotation: the only ones leased for it.
   pub able:               usize,
   /// Accounts holding a window for either endpoint.
   pub answered:           usize,
   /// Those the pool has marked suspended now.
   pub answered_suspended: usize,
   /// Those it has not, lowest id first, for the operator to look at. An
   /// account restored or moved to a search pool after its last call is one.
   /// At most [`DegradedSearchAudit::LISTED`]; the counts above are complete.
   pub not_suspended:      Vec<AccountMark>,
}

impl DegradedSearchAudit {
   pub const LISTED: usize = 50;

   /// Answered accounts the pool does not have marked suspended now.
   #[must_use]
   pub const fn answered_not_suspended(&self) -> usize {
      self.answered - self.answered_suspended
   }
}

/// How the pool marks, now, the accounts the call log says the degraded
/// search was sent on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsedAccounts {
   pub suspended:     usize,
   /// Not marked suspended now. A call is only sent on an account that is,
   /// so each of these was restored or moved after it was last used.
   pub not_suspended: usize,
   /// The first [`DegradedSearchAudit::LISTED`] of those, lowest id first.
   pub named:         Vec<AccountMark>,
   /// No longer in the pool.
   pub gone:          usize,
}

/// The accounts of one pool that X is refusing a query, for the page the
/// rests and moves are set on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RefusedPool {
   /// The pool as an operator names it, or `suspended` for the view
   /// accounts X has suspended, which stay where they are.
   pub pool:     &'static str,
   /// Accounts in rotation there.
   pub accounts: usize,
   /// Those sitting a query out now after X refused it to them.
   pub resting:  usize,
   /// Those of them X has refused a query as many times in a row as it
   /// takes for a move, or more.
   pub often:    usize,
}

/// Where the accounts X keeps refusing stand, and what the pool has moved.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RefusedCensus {
   pub pools:           Vec<RefusedPool>,
   /// Accounts moved since this start: into a search pool, into the views.
   pub moved_to_search: u64,
   pub moved_to_view:   u64,
   /// Accounts moved in the last hour, against the limit set for one.
   pub moved_this_hour: usize,
}

/// What the pool has moved for being refused, since this start.
#[derive(Default)]
struct Moves {
   to_search: AtomicU64,
   to_view:   AtomicU64,
   /// When each of the last hour's moves was made, oldest first.
   recent:    std::sync::Mutex<VecDeque<i64>>,
   /// The accounts moved into a search pool that the search check has not
   /// been handed yet ([`SessionPool::search_arrivals`]).
   arrived:   std::sync::Mutex<Vec<i64>>,
   /// Wakes the search check for them.
   arrival:   Notify,
}

impl Moves {
   const HOUR_SECS: i64 = 3_600;

   /// An account has arrived in a search pool. It is unverified there, so
   /// the search check is told of it and does not leave it to its next scan.
   fn arrived_in_search(&self, id: i64) {
      self
         .arrived
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .push(id);
      self.arrival.notify_one();
   }

   /// The arrivals nobody has taken yet, oldest first.
   fn take_arrived(&self) -> Vec<i64> {
      std::mem::take(
         &mut *self
            .arrived
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
      )
   }

   fn recent_at(&self, now: i64) -> std::sync::MutexGuard<'_, VecDeque<i64>> {
      let mut recent = self
         .recent
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      while recent
         .front()
         .is_some_and(|&at| now - at >= Self::HOUR_SECS)
      {
         recent.pop_front();
      }
      recent
   }

   /// Take one of this hour's moves, if any is left of `max_per_hour`. Taken
   /// before the move is made: two accounts that come due at once do not
   /// both take the last.
   fn take(&self, now: i64, max_per_hour: u32) -> bool {
      let mut recent = self.recent_at(now);
      if recent.len() >= usize::try_from(max_per_hour).unwrap_or(usize::MAX) {
         return false;
      }
      recent.push_back(now);
      true
   }

   /// Give back one taken for a move that was not made.
   fn give_back(&self, taken_at: i64) {
      let mut recent = self
         .recent
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      if let Some(index) = recent.iter().rposition(|&at| at == taken_at) {
         recent.remove(index);
      }
   }

   fn in_last_hour(&self, now: i64) -> usize {
      self.recent_at(now).len()
   }
}

/// How many loaded accounts carry each mark, for the dashboard. One account
/// can carry several, so the marks do not add up to the total.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PoolCensus {
   pub total:                usize,
   /// Active accounts reserved for public search (excludes `ct0_dead` and
   /// `rejected` pools).
   pub search:               usize,
   /// Active accounts reserved for paid search-pass searches (excludes
   /// `ct0_dead` and `rejected` pools).
   pub search_pass:          usize,
   /// Active accounts for profile and post reads (excludes `ct0_dead`,
   /// `rejected`, and dedicated `view-pass` pools).
   pub view:                 usize,
   /// Non-suspended active accounts in the public `view` pool (`view-clean`).
   pub view_clean:           usize,
   /// Non-suspended active accounts in the dedicated paid `view-pass` pool.
   pub view_pass:            usize,
   /// Accounts quarantined in the `ct0_dead` pool until a fresh CSRF token is
   /// supplied.
   pub ct0_dead_pool:        usize,
   /// Permanently dead accounts quarantined in the `rejected` pool (locked,
   /// credentials rejected, or retired).
   pub rejected_pool:        usize,
   /// In the active view pool, but reserved for search before a verdict moved
   /// them.
   pub demoted_from_search:  usize,
   /// Out of every call until an operator acts: credentials rejected, a
   /// stale `ct0`, or retired.
   pub out_of_rotation:      usize,
   pub credentials_rejected: usize,
   pub ct0_dead:             usize,
   pub retired:              usize,
   pub suspended:            usize,
   pub search_banned:        usize,
   pub profile_banned:       usize,
   /// X refused the settings write, so the account's filters may still be on.
   pub settings_refused:     usize,
   pub filters_cleared:      usize,
   pub globally_limited:     usize,
   /// Calls parked waiting for an account right now.
   pub parked_calls:         usize,
   pub operations:           Vec<OperationPool>,
}

/// Where the accounts of one pool stand for one call, counted the way the
/// minute report counts them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct OperationPool {
   pub operation: String,
   /// The pool that owns this call: `search`, `search-pass`, or `view`.
   pub pool:      &'static str,
   /// Accounts in that pool.
   pub accounts:  usize,
   /// Has quota and a free slot.
   pub free:      usize,
   /// Has quota, every slot mid-call.
   pub busy:      usize,
   /// Free, but kept for a call already parked on it.
   pub held:      usize,
   /// Waiting out a normal search/view inter-request pacing cooldown.
   pub pacing:    usize,
   /// Sitting out a bare 429.
   pub resting:   usize,
   /// Window used up until X resets it.
   pub spent:     usize,
   /// Cannot take this call: rejected, refused, limited, or unverified.
   pub out:       usize,
}

/// X's documented `SearchTimeline` budget for one account: this many calls
/// in every [`SEARCH_BUDGET_MINUTES`].
pub const SEARCH_BUDGET_CALLS: u32 = 50;
pub const SEARCH_BUDGET_MINUTES: u32 = 15;

/// How long a search account may wait to be verified and still be counted as
/// capacity on its way. The search check takes ten seconds an account, so a
/// full order queued behind a backlog can need most of this.
pub const SEARCH_VERIFY_GRACE_SECS: u64 = 3 * 60 * 60;

/// The search budget one account is credited with, in calls a minute.
pub const SEARCH_CALLS_PER_ACCOUNT_MINUTE: f64 =
   SEARCH_BUDGET_CALLS as f64 / SEARCH_BUDGET_MINUTES as f64;

/// Where the accounts of one search pool stand for `SearchTimeline`.
///
/// Every account counted here is still in the pool: one that is rejected,
/// retired, holding a stale `ct0`, suspended or banned from search is in none
/// of these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SearchPoolCapacity {
   /// Verified and not refused search. These are the accounts the search
   /// budget ceiling counts: one resting after a bare 429, or with its
   /// window spent, is still among them, as it is on the dashboard.
   pub ready:      usize,
   /// Verified, but out until an account-wide limit or a search 404
   /// cooldown lapses. They come back without anyone acting.
   pub recovering: usize,
   /// Waiting for the search check to verify them, for the first time or
   /// again after a refusal.
   pub unverified: usize,
   /// Unverified for longer than [`SEARCH_VERIFY_GRACE_SECS`]. The search
   /// check keeps trying them, and they are no longer counted on.
   pub overdue:    usize,
}

impl SearchPoolCapacity {
   /// Every account the pool can count on for search, now or soon.
   #[must_use]
   pub const fn owned(&self) -> usize {
      self.ready + self.recovering + self.unverified
   }
}

/// Both search pools in one reading, for the account auto-buyer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SearchCapacity {
   /// The public `search` pool.
   pub public: SearchPoolCapacity,
   /// The paid `search-pass` pool.
   pub pass:   SearchPoolCapacity,
}

impl SearchCapacity {
   /// Accounts that can take a search now, in either pool.
   #[must_use]
   pub const fn ready(&self) -> usize {
      self.public.ready + self.pass.ready
   }

   /// Accounts either pool still holds for search, usable now or not.
   #[must_use]
   pub const fn owned(&self) -> usize {
      self.public.owned() + self.pass.owned()
   }

   /// The search budget ceiling in calls a minute: what the dashboard shows,
   /// and what [`crate::api::ApiClient::search_budget_estimate`] returns.
   #[must_use]
   pub fn calls_per_minute(&self) -> f64 {
      self.ready() as f64 * SEARCH_CALLS_PER_ACCOUNT_MINUTE
   }
}

/// Active non-suspended view-clean account counts across the public `view`
/// pool and the dedicated `view-pass` pool, for auto-buy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ViewCleanCapacity {
   /// Non-suspended accounts in the public `view` (`view-clean`) pool.
   pub public_ready: usize,
   /// Non-suspended accounts in the search-pass-only `view-pass` pool.
   pub pass_ready:   usize,
}

impl ViewCleanCapacity {
   #[must_use]
   pub const fn total(&self) -> usize {
      self.public_ready + self.pass_ready
   }
}

#[derive(Serialize)]
pub struct HealthResponse {
   pub sessions:  SessionStats,
   pub requests:  RequestStats,
   pub timestamp: String,
}

#[derive(Serialize)]
pub struct SessionStats {
   pub total:     usize,
   pub limited:   usize,
   pub rejected:  usize,
   pub available: usize,
}

#[derive(Serialize)]
pub struct RequestStats {
   pub total:  i32,
   pub by_api: HashMap<String, i32>,
}

#[derive(Serialize)]
pub struct DebugResponse {
   pub sessions:  Vec<SessionDetail>,
   pub count:     usize,
   pub timestamp: String,
}

#[derive(Serialize)]
pub struct SessionDetail {
   pub id:         i64,
   pub username:   String,
   pub kind:       SessionKind,
   pub limited:    bool,
   pub rejected:   bool,
   pub limited_at: i64,
   pub pending:    i32,
   pub apis:       HashMap<String, RateLimit>,
}

/// Why X refused the account, which decides what the verdict costs.
///
/// A suspension is learned **once**. The settings write is the only call that
/// asks an account to prove it is not suspended, so that write is the probe: it
/// runs, records the answer, and never runs for that account again. A data call
/// is not a probe — it is real work — and a suspension reported there is X
/// answering a call the pool had already decided was worth making.
///
/// The distinction matters because it decides whether a refusal is a new fact
/// or a repeat of one already on record. Thousands of suspended accounts each
/// re-probed daily is 1,600 wasted settings writes a day to re-learn what the
/// pool already stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SuspensionProbe {
   /// The `account/settings` write: the one call that asks the question.
   Settings,
   /// A real call the pool handed out, search or profile read.
   Data,
   /// `SearchTimeline` returned X's explicit suspended-users gate
   /// (`LatestTabSrpDenySuspendedUsers`). Marks the account suspended and
   /// moves it to the view pool immediately without retiring it, because
   /// read-only suspended accounts still read profiles and posts.
   SearchGate,
   /// A community call. X refuses these to a suspended account that it still
   /// shows profiles to, so the refusal says the account is suspended and
   /// nothing about whether it can still read.
   Communities,
   /// A list call, read the same way: the refusal marks the account, which
   /// keeps it off lists, and says nothing about whether it can still read.
   Lists,
   /// A profile/timeline call (`UserByScreenName`, `UserTweets`,
   /// `UserTweetsAndReplies`) X refuses to suspended accounts while still
   /// letting them read `TweetDetail`, `UserMedia`, `Retweeters`,
   /// `UserOriginalsTimeline`, and `UserRepostsTimeline`. Marks suspended and
   /// keeps the account off those 3 ops without retiring it.
   ProfileTimeline,
}

/// Live per-account pacing telemetry for `/admin/stats/pacing`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SearchPacingLiveStats {
   /// Verified active search accounts (`search` + `search-pass`).
   pub ready_accounts: usize,
   /// Ready search accounts currently sitting out an inter-search interval.
   pub pacing_waiting: usize,
   /// Ready search accounts that have reached their UTC daily search cap.
   pub daily_capped:   usize,
   /// Ready search accounts currently below full warm-up (`fraction < 1.0`).
   pub warming_up:     usize,
   /// Total `SearchTimeline` calls recorded today (UTC) across search accounts.
   pub today_calls:    u64,
}

/// Live per-account view-clean pacing telemetry for `/admin/stats/pacing`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ViewPacingLiveStats {
   /// Ready non-suspended clean view accounts (`view-clean` + `view-pass`).
   pub ready_accounts: usize,
   /// Public non-suspended `view-clean` accounts.
   pub public_clean:   usize,
   /// Dedicated paid `view-pass` clean accounts.
   pub view_pass:      usize,
   /// Ready clean view accounts currently sitting out an inter-request interval.
   pub pacing_waiting: usize,
   /// Ready clean view accounts that have reached their UTC daily cap.
   pub daily_capped:   usize,
   /// Ready clean view accounts currently below full warm-up (`fraction < 1.0`).
   pub warming_up:     usize,
   /// Total paced view-clean calls recorded today (UTC).
   pub today_calls:    u64,
}

/// Pool of authentication sessions for Twitter API.
#[derive(Clone)]
pub struct SessionPool {
   /// Requests clone an immutable snapshot of the roster (`slots` + O(1)
   /// `by_id` index), not all of its slots. Publishing an import swaps the
   /// snapshot without replacing existing slot identities.
   sessions:             Arc<std::sync::RwLock<Arc<SessionRoster>>>,
   max_concurrency:      usize,
   cursor:               Arc<AtomicUsize>,
   recovery_cursor:      Arc<AtomicUsize>,
   /// The last turn handed out in the search rotation
   /// ([`Self::next_search_turn`]).
   search_turns:         Arc<AtomicU64>,
   limit_writer:         Option<limits_db::LimitsDb>,
   account_store:        Option<AccountStore>,
   #[cfg(test)]
   source_path:          String,
   #[cfg(test)]
   source_write:         Arc<tokio::sync::Mutex<()>>,
   writes:               Arc<AccountWrites>,
   /// Calls parked until an account frees up, for the minute report.
   waiting:              Arc<AtomicUsize>,
   /// Time each call spent getting an account, reported every minute.
   queue:                Arc<AccountQueue>,
   telemetry:            Option<crate::stats::StatsStore>,
   /// Unix timestamp (seconds) of the latest successful non-empty tweet
   /// search across the pool, used to tell a broken account apart from a
   /// global X search outage.
   last_tweet_search_ok: Arc<AtomicU64>,
   /// Live per-account `SearchTimeline` pacing, daily caps, and warm-up ramp.
   /// Updated without restart from `/admin/stats/pacing`.
   search_pacing:        Arc<std::sync::RwLock<SearchPacingConfig>>,
   /// Live per-account view-clean pacing, daily caps, and warm-up ramp.
   /// Updated without restart from `/admin/stats/pacing`.
   view_pacing:          Arc<std::sync::RwLock<ViewPacingConfig>>,
   /// The verb each GraphQL query goes out as, chosen on the same page. The
   /// API client decides the key of every call from it. The pool reads it
   /// only to report: an operation's accounts are counted against the
   /// window its calls are being sent against.
   methods:              RequestMethods,
   /// What is done with an account X keeps refusing: how long it rests at
   /// most, and whether it is moved to the other kind of work. Set on the
   /// same page.
   refused:              Arc<std::sync::RwLock<RefusedAccountsConfig>>,
   /// The accounts moved for it since this start.
   moves:                Arc<Moves>,
   /// What each exit has sent of each query, and which were answered with
   /// the edge's rate-limit page, for the minute's report. The API client
   /// holds the same handle, and says when an answer is that page.
   exits:                ExitLimits,
}

type SessionSlots = Arc<[Arc<SessionSlot>]>;

struct SessionRoster {
   slots: SessionSlots,
   by_id: HashMap<i64, usize>,
}

impl Default for SessionRoster {
   fn default() -> Self {
      Self {
         slots: Arc::from([]),
         by_id: HashMap::new(),
      }
   }
}

#[derive(Default)]
struct PendingAccountWrites {
   ct0s:      HashMap<i64, String>,
   demotions: HashSet<i64>,
}

#[derive(Default)]
struct AccountWrites {
   pending: std::sync::Mutex<PendingAccountWrites>,
   ready:   Notify,
}

impl AccountWrites {
   fn retry_demotion(&self, id: i64) {
      self
         .pending
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .demotions
         .insert(id);
      self.ready.notify_one();
   }

   fn cancel_demotion(&self, id: i64) {
      self
         .pending
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .demotions
         .remove(&id);
   }
}

/// Coalesce account writes without making an upstream response await the DB.
const ACCOUNT_WRITE_DELAY: Duration = Duration::from_secs(2);
/// How long an account's pooled HTTP/2 connection to X stays open while idle.
const WARM_CONNECTION_SECS: u64 = 900;
/// An account on an exit that trails the fleet ranks as if it had this
/// fraction of the calls it has left, and stays strictly behind quick exits
/// that still hold at least [`SLOW_EXIT_FAST_FLOOR`] calls.
const SLOW_EXIT_DISCOUNT: i32 = 4;
/// Minimum calls remaining on a quick exit for it to rank strictly ahead of
/// any slow exit on normal calls.
const SLOW_EXIT_FAST_FLOOR: i32 = 5;
/// Minimum calls remaining for warm HTTP/2 connection affinity to prefer an
/// already-warm quick exit over spinning up a cold connection.
const WARM_HEADROOM_FLOOR: i32 = 15;
/// Accounts a parked call listens on. A release on any of them wakes it.
const WAIT_ON_ACCOUNTS: usize = 32;
/// A parked call looks at the pool again after this even if none of its
/// accounts frees, for one whose rest or window ran out meanwhile.
const RESCAN_AFTER: Duration = Duration::from_secs(1);
/// The longest a call waits for an account before the visitor is told to try
/// again. When X has most accounts resting, the few left cannot drain the
/// line, and waiting it out only ended at the 45 s page timeout.
const MAX_PARK: Duration = Duration::from_secs(2);
/// Calls allowed in line per slot on the accounts a call would wait on. A
/// profile lookup holds a slot about 150 ms, so a line this deep clears in
/// about a second; a deeper one is turned away at once instead of joining.
const QUEUE_PER_SLOT: usize = 8;

/// Who is asking, which decides the accounts it may take.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Caller {
   /// A call that has not queued. It leaves alone an account a parked call
   /// is waiting on, so the slot that frees goes to the call already waiting.
   Fresh,
   /// The second copy of a slow call: a warm connection on a quick exit
   /// first, and never an account a parked call is waiting on.
   Hedge,
   /// A parked call that was woken. It may take the accounts it waited on.
   Queued,
}

/// Which search pool a `SearchTimeline` scan inspects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SearchScope {
   /// Public `search` pool only (`search_only && !search_pass_only`).
   PublicOnly,
   /// Dedicated paid `search-pass` pool only (`search_only &&
   /// search_pass_only`).
   PassOnly,
}

impl SearchScope {
   const fn matches_flags(self, search_only: bool, search_pass_only: bool) -> bool {
      match self {
         Self::PublicOnly => search_only && !search_pass_only,
         Self::PassOnly => search_only && search_pass_only,
      }
   }

   const fn matches_view_flags(self, search_only: bool, view_pass_only: bool) -> bool {
      match self {
         Self::PublicOnly => !search_only && !view_pass_only,
         Self::PassOnly => !search_only && view_pass_only,
      }
   }
}

/// Why one pass over the pool found no account.
#[derive(Debug)]
enum Miss {
   /// None can serve this call: rejected, refused, or not acceptable.
   Nobody,
   /// Every candidate is out of quota.
   Spent,
   /// A candidate has quota but is at its concurrency cap.
   Busy,
}

impl Miss {
   /// What the queue report counts and what the caller is told, for a miss
   /// that is not waited out. Busy is not a rate limit: the account still has
   /// quota and another call holds its slot. Search has one such account, so
   /// reporting that as spent told visitors the account was out of calls.
   fn settle(self) -> (Outcome, Error) {
      match self {
         Self::Nobody => (Outcome::Nobody, Error::NoSessions),
         Self::Spent => (Outcome::Spent, Error::RateLimited),
         Self::Busy => (Outcome::Shed, Error::TransientUpstream),
      }
   }
}

/// A candidate with known budget. Quick exits with at least
/// [`SLOW_EXIT_FAST_FLOOR`] calls rank ahead of slow exits (which are also
/// discounted by [`SLOW_EXIT_DISCOUNT`]). Among quick exits, warm HTTP/2
/// connections with at least [`WARM_HEADROOM_FLOOR`] calls rank ahead of cold
/// connections on view endpoints. `SearchTimeline` is ranked by none of
/// that: it goes round its pool in turn ([`Order::Rotation`]).
#[derive(Clone, Copy)]
struct Candidate {
   index:       usize,
   remaining:   i32,
   verified:    bool,
   warm:        bool,
   slow_exit:   bool,
   idle:        bool,
   suspended:   bool,
   last_active: u64,
   /// Its turn in the search rotation ([`SessionLimits::search_turn`]) as
   /// the pass read it, for a search. Zero for every other call.
   turn:        u64,
}

/// What one pass over the pool ranks the accounts it could hand out by.
#[derive(Clone, Copy)]
enum Order {
   /// The second copy of a slow call: a quick exit, then a warm connection.
   Warm,
   /// `SearchTimeline`: the account whose turn it is, the one handed a
   /// search the longest ago, whichever exit it leaves through and however
   /// many calls it has left. Every account that can search is handed one
   /// before any is handed a second, which is the fewest searches the pool
   /// can ask of an account. On 2,000 accounts that is 1,999 searches by
   /// the others between two by the same one.
   ///
   /// It used to be the account used the longest ago, to the second, of the
   /// first [`SCAN_PROBES`] a pass came to, and one on a quick exit before
   /// any on a slow one. An account came up again as soon as it was the
   /// oldest of those looked at, with most of the pool not yet asked, and
   /// the accounts on slow exits were left out while the quick ones were
   /// asked again.
   Rotation,
   /// Paced clean view accounts: quick exits first, and of those the one
   /// used the longest ago.
   Spread,
   /// Every other call: quick exits first, and of those the most calls left.
   Headroom,
}

/// Default budget assumed for a verified `SearchTimeline` account whose
/// 15-minute window has already expired (or has not been observed yet).
/// Both `GET` and `POST` now use 50/15m (POST is kept for response quality).
const SEARCH_DEFAULT_LIMIT_GET: i32 = SEARCH_BUDGET_CALLS as i32;
const SEARCH_DEFAULT_LIMIT_POST: i32 = SEARCH_BUDGET_CALLS as i32;

/// Short cooldown after an uncorroborated `SearchTimeline` `"Internal server
/// error"` (every tried account failed the query, or immediately on failure
/// before the retry loop finishes).
pub(crate) const SEARCH_UNCORROBORATED_FAIL_REST_SECS: i64 = 45;
/// Cooldown applied across both `GET` and `POST` `SearchTimeline` buckets
/// whenever a search fails on an account (network error, timeout, proxy error,
/// 5xx, parse error, CSRF refusal, etc.) so the same account is never reused
/// immediately after a failure even when search pacing is disabled.
pub(crate) const SEARCH_FAILURE_REST_SECS: i64 = 60;
/// Cooldown after a corroborated `SearchTimeline` `"Internal server error"`
/// (another account answered the exact same query). Keeps a newly suspended
/// account out of rotation immediately while giving a transient blip one
/// second chance on a different query before demoting.
const SEARCH_CORROBORATED_FAIL_REST_SECS: i64 = 120;
/// Minimum seconds between strike 1 and strike 2 on corroborated failures so
/// two concurrent requests hitting a brief connection blip cannot demote a
/// healthy account.
const SEARCH_CORROBORATED_MIN_GAP_SECS: u64 = 10;
/// Distinct corroborated failing queries in a row (separated by at least
/// [`SEARCH_CORROBORATED_MIN_GAP_SECS`]) before demoting to the view pool.
const SEARCH_CORROBORATED_DEMOTE_THRESHOLD: u32 = 2;
/// Distinct uncorroborated failing queries in a row while the pool is healthy
/// before running one background `"news"` canary check on the account.
const SEARCH_CANARY_TRIGGER_THRESHOLD: u32 = 3;
/// How recently some account must have answered a non-empty tweet search for
/// X search to be considered globally healthy (not in an outage).
const TWEET_SEARCH_HEALTHY_WINDOW_SECS: u64 = 300;

/// What [`SessionPool::record_search_timeline_failure`] decided to do with a
/// search account after `"Internal server error"` on
/// `search_timeline.timeline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SearchFailureAction {
   Rested,
   Demoted,
   NeedsCanary,
}

#[derive(Default)]
struct SearchFailureState {
   corroborated_streak:   u32,
   corroborated_query:    u64,
   corroborated_at:       u64,
   uncorroborated_streak: u32,
   uncorroborated_query:  u64,
   canary_in_flight:      bool,
}

/// Where the accounts for one call stood, for the minute report.
#[derive(Default)]
struct PoolCount {
   free:    usize,
   busy:    usize,
   held:    usize,
   pacing:  usize,
   resting: usize,
   spent:   usize,
   out:     usize,
}

/// Number of top-ranked candidates retained during a parallel read-only scan
/// so a concurrent caller claiming the first choice falls through to the next
/// best account without rescanning the pool.
const SCAN_TOP_K: usize = 16;
/// Eligible, non-blocked slots inspected before early-stopping a scan once
/// `best` already holds [`SCAN_TOP_K`] fast-exit `Safe` candidates. A search
/// is never stopped early ([`Order::Rotation`]).
const SCAN_PROBES: usize = 96;
/// Prime stride across large pools so concurrent callers inspect different
/// windows instead of contending on the same accounts.
const SCAN_STRIDE: usize = 19;
/// Bounded rescan attempts if every top-K candidate is claimed concurrently
/// between the read pass and per-slot claim.
const SCAN_CLAIM_RETRIES: usize = 3;
/// Accounts a search keeps from one pass: the ones next in the rotation.
///
/// Any number of searches may be sent at once, each on an account of its
/// own. They all keep the same accounts, the next in line, and each takes
/// the first of them that none of the others has taken. So a pass keeps more
/// than there are threads picking at a time: a search that kept fewer could
/// find every one of its own taken, and would have to look again.
const SEARCH_TOP_K: usize = 64;
/// Every key a search is counted under: the web client's `GET`, its `POST`,
/// and the Android app's own query.
const SEARCH_KEYS: [&str; 3] = [
   super::endpoints::GRAPH_SEARCH_TIMELINE,
   super::endpoints::GRAPH_SEARCH_TIMELINE_POST,
   super::android::SEARCH_KEY,
];
/// Passes a search makes while the accounts it keeps are taken by other
/// searches before it can take one. It is not a limit on the searches sent
/// at once. A pass that comes to nothing means [`SEARCH_TOP_K`] other
/// searches were handed their account while this one looked, so it looks
/// again at once instead of waiting for one of them to be answered. The
/// bound is there to end the looking if accounts keep being offered that
/// cannot be taken.
const SEARCH_CLAIM_RETRIES: usize = 32;

/// Pre-classified operation metadata reused across all slots in a scan pass.
#[derive(Clone, Copy)]
struct ApiSpec<'a> {
   /// The call's key: its endpoint, with [`POST_PREFIX`] in front for a
   /// `POST`. A rest is kept under it.
   api:                 &'a str,
   /// The key its 15-minute window is kept under: `api`, or the one key of
   /// the window X shares between the calls that have none of their own.
   window:              &'a str,
   op_name:             &'a str,
   is_search:           bool,
   self_service:        bool,
   profile_op:          bool,
   /// A community or list call, which a suspended account is never handed.
   closed_to_suspended: bool,
}

impl<'a> ApiSpec<'a> {
   fn new(api: &'a str) -> Self {
      let op_name = operation_name(api);
      Self {
         api,
         window: window_key(api),
         op_name,
         is_search: op_name == "SearchTimeline",
         self_service: is_self_service(op_name),
         profile_op: is_profile_call(api),
         closed_to_suspended: closed_to_suspended(api),
      }
   }

   /// Calls a full window is taken to hold when X has reported none, or the
   /// last one it reported has run out, for ranking an account that is due
   /// a fresh one.
   fn full_window(&self) -> i32 {
      if let Some(query) = super::android::query(self.api) {
         query.window
      } else if self.is_search {
         if self.api == super::endpoints::GRAPH_SEARCH_TIMELINE_POST {
            SEARCH_DEFAULT_LIMIT_POST
         } else {
            SEARCH_DEFAULT_LIMIT_GET
         }
      } else if self.window == SHARED_WINDOW_KEY {
         i32::from(super::methods::SHARED_POST_WINDOW)
      } else {
         500
      }
   }
}

/// The keys one query's calls go out under while its verb is as chosen: its
/// endpoint for the `GET`, and with the prefix in front for the `POST`.
struct KeysInForce<'a> {
   get:  &'a str,
   post: String,
   verb: Verb,
   /// Its key as X's Android app's, while it goes out as that.
   app:  Option<&'static str>,
}

impl<'a> KeysInForce<'a> {
   /// `key` is the query's endpoint, or either of its keys. A call that is
   /// no query an operator can set has the one key it is made under.
   fn new(methods: &RequestMethods, key: &'a str) -> Self {
      let endpoint = key.strip_prefix(POST_PREFIX).unwrap_or(key);
      Self {
         get:  endpoint,
         post: format!("{POST_PREFIX}{endpoint}"),
         verb: methods.verb(operation_name(endpoint)),
         app:  super::android::key_for(methods.send_as(), endpoint),
      }
   }

   /// The key to count the accounts under, and the second one where the
   /// query goes out both ways.
   fn specs(&self) -> (ApiSpec<'_>, Option<ApiSpec<'_>>) {
      if let Some(app) = self.app {
         return (ApiSpec::new(app), None);
      }
      match self.verb {
         Verb::Get => (ApiSpec::new(self.get), None),
         Verb::Post => (ApiSpec::new(&self.post), None),
         Verb::Both => (ApiSpec::new(self.get), Some(ApiSpec::new(&self.post))),
      }
   }
}

/// Where an account stands for a call that goes out under either of two
/// keys, from where it stands under each as `(resting, blocked)`.
///
/// Ready while either key has room; resting when neither has and one of
/// them is sat out; spent when both windows have nothing left.
const fn either_key(one: (bool, bool), two: (bool, bool)) -> (bool, bool) {
   let any_ready = (!one.0 && !one.1) || (!two.0 && !two.1);
   if any_ready {
      (false, false)
   } else if one.0 || two.0 {
      (true, false)
   } else {
      (false, true)
   }
}

const fn candidate_rank(
   candidate: Candidate,
   order: Order,
) -> (bool, bool, bool, u64, i32, bool, bool) {
   match order {
      Order::Warm => {
         (
            candidate.suspended,
            !candidate.slow_exit,
            candidate.warm,
            0,
            candidate.remaining,
            candidate.verified,
            false,
         )
      },
      // The lowest turn first, and nothing ahead of it. Only accounts that
      // have never searched share a turn, and of those the one with the
      // most calls left goes first.
      Order::Rotation => {
         (
            false,
            false,
            false,
            u64::MAX.saturating_sub(candidate.turn),
            candidate.remaining,
            candidate.idle,
            false,
         )
      },
      Order::Spread => {
         let fast_healthy = !candidate.slow_exit && candidate.remaining >= SLOW_EXIT_FAST_FLOOR;
         (
            candidate.suspended,
            fast_healthy,
            false,
            u64::MAX.saturating_sub(candidate.last_active),
            candidate.remaining,
            candidate.idle,
            false,
         )
      },
      Order::Headroom => {
         let fast_healthy = !candidate.slow_exit && candidate.remaining >= SLOW_EXIT_FAST_FLOOR;
         let fast_warm_ample =
            fast_healthy && candidate.warm && candidate.remaining >= WARM_HEADROOM_FLOOR;
         (
            candidate.suspended,
            fast_healthy,
            fast_warm_ample,
            0,
            candidate.remaining,
            candidate.verified,
            candidate.warm,
         )
      },
   }
}

fn better_candidate(candidate: Candidate, chosen: Candidate, order: Order) -> bool {
   candidate_rank(candidate, order) > candidate_rank(chosen, order)
}

fn can_stop_early(best: &[Candidate]) -> bool {
   best.len() >= SCAN_TOP_K && best.iter().all(|chosen| !chosen.slow_exit)
}

fn insert_best(best: &mut Vec<Candidate>, candidate: Candidate, order: Order, top_k: usize) {
   let pos = best
      .iter()
      .position(|&existing| better_candidate(candidate, existing, order))
      .unwrap_or(best.len());
   if pos < top_k {
      best.insert(pos, candidate);
      if best.len() > top_k {
         best.pop();
      }
   }
}

fn insert_fallback(fallback: &mut Vec<(u8, usize)>, rank: u8, index: usize) {
   let pos = fallback
      .iter()
      .position(|&(existing, _)| rank < existing)
      .unwrap_or(fallback.len());
   if pos < SCAN_TOP_K {
      fallback.insert(pos, (rank, index));
      if fallback.len() > SCAN_TOP_K {
         fallback.pop();
      }
   }
}

struct SessionSlot {
   credentials:               Arc<SessionCredentials>,
   /// A `ct0` x.com issued on a rejection, sent in place of the stored one.
   /// The credentials are shared and loaded once, so the fresh value lives
   /// here and is written back to the account store for the next start.
   fresh_ct0:                 std::sync::RwLock<Option<String>>,
   permits:                   Arc<Semaphore>,
   /// Dedicated single-permit semaphore for `SearchTimeline` so no account
   /// ever has two search calls in flight concurrently, even when
   /// `max_concurrency > 1` for view endpoints.
   search_permit:             Arc<Semaphore>,
   max_concurrency:           usize,
   /// Signaled when a lease on this account returns its permit, waking one
   /// call parked on this account and no other.
   freed:                     Arc<Notify>,
   /// Parked calls listening on this account.
   wanted:                    AtomicUsize,
   /// Unix timestamp (seconds) when this session last completed an upstream
   /// call.
   last_active:               AtomicU64,
   /// The exit this account is pinned to answers well behind the rest.
   slow_exit:                 AtomicBool,
   /// The exit this account leaves through, by its place among the exits:
   /// what its calls are counted under for the report on the edge's rate
   /// limit.
   exit:                      AtomicU16,
   /// Lock-free mirrors of `limits` flags so scans skip wrong-pool and dead
   /// accounts without touching `limits`. Always kept in sync by
   /// `write_limits`.
   rejected:                  AtomicBool,
   search_only:               AtomicBool,
   search_pass_only:          AtomicBool,
   view_pass_only:            AtomicBool,
   unavailable:               AtomicBool,
   suspended:                 AtomicBool,
   /// Lock-free mirror of this account's turn in the search rotation
   /// (`limits.search_turn`), so a search passes over the accounts whose
   /// turn is far off without reading their limits. Kept in sync by
   /// `write_limits`.
   search_turn:               AtomicU64,
   /// Lock-free mirror of `limits.search_total_count` used to taper search
   /// accounts off residential proxies onto SOCKS5 after N total searches.
   search_total_count:        AtomicU64,
   /// Mutable rate-limit and verdict state for this account alone. Never held
   /// across `.await`.
   limits:                    std::sync::RwLock<SessionLimits>,
   /// Consecutive empty `SearchTimeline` answers without a non-empty page.
   search_empty_streak:       AtomicU32,
   /// Process-lifetime empty `SearchTimeline` answers.
   search_empty_total:        AtomicU64,
   /// Process-lifetime non-empty `SearchTimeline` answers.
   search_non_empty_total:    AtomicU64,
   /// Process-lifetime `SearchTimeline` rate-limit hits / switches.
   search_rate_limited_total: AtomicU64,
   /// Unix timestamp (seconds) of the latest empty `SearchTimeline` answer.
   last_search_empty:         AtomicU64,
   /// Fast-path flag indicating non-zero streaks inside `search_failures`.
   has_search_failures:       AtomicBool,
   /// Consecutive tweet-search `"Internal server error"` failure streaks.
   search_failures:           std::sync::Mutex<SearchFailureState>,
   /// Unix seconds since when this search account has been waiting to be
   /// verified. Zero while it is verified, or not kept for search. Kept in
   /// step with `limits` by `sync_flags`.
   unverified_since:          AtomicU64,
}

impl SessionSlot {
   fn new(credentials: SessionCredentials, limits: SessionLimits, max_concurrency: usize) -> Self {
      let rejected = limits.rejected;
      let search_only = limits.search_only;
      let search_pass_only = limits.search_pass_only;
      let view_pass_only = limits.view_pass_only;
      let unavailable = limits.ct0_dead || limits.retired;
      let suspended = limits.suspended;
      let search_turn = limits.search_turn;
      let search_total_count = limits.search_total_count;
      let unverified_since = Self::waiting_since(&limits, 0);
      Self {
         credentials: Arc::new(credentials),
         fresh_ct0: std::sync::RwLock::new(None),
         permits: Arc::new(Semaphore::new(max_concurrency)),
         search_permit: Arc::new(Semaphore::new(1)),
         max_concurrency,
         freed: Arc::new(Notify::new()),
         wanted: AtomicUsize::new(0),
         last_active: AtomicU64::new(0),
         slow_exit: AtomicBool::new(false),
         exit: AtomicU16::new(0),
         rejected: AtomicBool::new(rejected),
         search_only: AtomicBool::new(search_only),
         search_pass_only: AtomicBool::new(search_pass_only),
         view_pass_only: AtomicBool::new(view_pass_only),
         unavailable: AtomicBool::new(unavailable),
         suspended: AtomicBool::new(suspended),
         search_turn: AtomicU64::new(search_turn),
         search_total_count: AtomicU64::new(search_total_count),
         limits: std::sync::RwLock::new(limits),
         search_empty_streak: AtomicU32::new(0),
         search_empty_total: AtomicU64::new(0),
         search_non_empty_total: AtomicU64::new(0),
         search_rate_limited_total: AtomicU64::new(0),
         last_search_empty: AtomicU64::new(0),
         has_search_failures: AtomicBool::new(false),
         search_failures: std::sync::Mutex::new(SearchFailureState::default()),
         unverified_since: AtomicU64::new(unverified_since),
      }
   }

   /// Since when `lim` has been waiting for the search check, given what
   /// was last recorded: kept while it still waits, now when it has just
   /// begun to, zero when it does not.
   fn waiting_since(lim: &SessionLimits, known: u64) -> u64 {
      if !lim.search_only || lim.verified_op("SearchTimeline") {
         0
      } else if known != 0 {
         known
      } else {
         u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp())
            .unwrap_or(0)
            .max(1)
      }
   }

   fn permits_for(&self, is_search: bool) -> &Arc<Semaphore> {
      if is_search {
         &self.search_permit
      } else {
         &self.permits
      }
   }

   fn active_calls(&self) -> usize {
      self
         .max_concurrency
         .saturating_sub(self.permits.available_permits())
         .saturating_add(1_usize.saturating_sub(self.search_permit.available_permits()))
   }

   fn ct0(&self) -> String {
      self
         .fresh_ct0
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .clone()
         .unwrap_or_else(|| self.credentials.ct0.clone())
   }

   fn read_limits(&self) -> std::sync::RwLockReadGuard<'_, SessionLimits> {
      self
         .limits
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
   }

   fn try_read_limits(&self) -> Option<std::sync::RwLockReadGuard<'_, SessionLimits>> {
      match self.limits.try_read() {
         Ok(guard) => Some(guard),
         Err(std::sync::TryLockError::Poisoned(err)) => Some(err.into_inner()),
         Err(std::sync::TryLockError::WouldBlock) => None,
      }
   }

   fn write_limits<R>(&self, update: impl FnOnce(&mut SessionLimits) -> R) -> R {
      let mut guard = self
         .limits
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let result = update(&mut guard);
      self.sync_flags(&guard);
      result
   }

   fn try_write_limits<R>(&self, update: impl FnOnce(&mut SessionLimits) -> R) -> Option<R> {
      let mut guard = match self.limits.try_write() {
         Ok(guard) => guard,
         Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
         Err(std::sync::TryLockError::WouldBlock) => return None,
      };
      let result = update(&mut guard);
      self.sync_flags(&guard);
      Some(result)
   }

   fn sync_flags(&self, lim: &SessionLimits) {
      self.rejected.store(lim.rejected, Ordering::Relaxed);
      self.search_only.store(lim.search_only, Ordering::Relaxed);
      self
         .search_pass_only
         .store(lim.search_pass_only, Ordering::Relaxed);
      self
         .view_pass_only
         .store(lim.view_pass_only, Ordering::Relaxed);
      self
         .unavailable
         .store(lim.ct0_dead || lim.retired, Ordering::Relaxed);
      self.suspended.store(lim.suspended, Ordering::Relaxed);
      self.search_turn.store(lim.search_turn, Ordering::Relaxed);
      self
         .search_total_count
         .store(lim.search_total_count, Ordering::Relaxed);
      let known = self.unverified_since.load(Ordering::Relaxed);
      let since = Self::waiting_since(lim, known);
      if since != known {
         self.unverified_since.store(since, Ordering::Relaxed);
      }
   }
}

/// A parked call's claim on the accounts it listens on, given up on drop.
struct Wanted {
   sessions:  SessionSlots,
   indices:   Vec<usize>,
   is_search: bool,
}

impl Wanted {
   fn claim(sessions: SessionSlots, indices: Vec<usize>, is_search: bool) -> Self {
      for &index in &indices {
         sessions[index].wanted.fetch_add(1, Ordering::Relaxed);
      }
      Self {
         sessions,
         indices,
         is_search,
      }
   }
}

/// Letting go hands each account on: one that is free and still wanted wakes
/// the next call parked on it. Without this, a call that parked on an account
/// already free but held for others sleeps until its rescan, and a call
/// dropped right after its wake-up takes that wake-up with it.
impl Drop for Wanted {
   fn drop(&mut self) {
      for &index in &self.indices {
         let slot = &self.sessions[index];
         if slot.wanted.fetch_sub(1, Ordering::Relaxed) > 1
            && slot.permits_for(self.is_search).available_permits() > 0
         {
            slot.freed.notify_one();
         }
      }
   }
}

/// Counts a call as parked for as long as it lives.
struct Parked<'a>(&'a AtomicUsize);

impl<'a> Parked<'a> {
   fn new(waiting: &'a AtomicUsize) -> Self {
      waiting.fetch_add(1, Ordering::Relaxed);
      Self(waiting)
   }
}

impl Drop for Parked<'_> {
   fn drop(&mut self) {
      self.0.fetch_sub(1, Ordering::Relaxed);
   }
}

/// A session and the concurrency permit held for its request lifetime.
pub struct SessionLease {
   credentials:      Arc<SessionCredentials>,
   permit:           Option<OwnedSemaphorePermit>,
   /// This lease decremented the endpoint's local remaining count.
   metered:          AtomicBool,
   /// Cumulative searches completed before this lease started (for taper-off).
   pub(crate) prior_searches:   u64,
   /// Set when this lease routed out via a residential proxy provider.
   pub(crate) used_residential: AtomicBool,
   freed:            Arc<Notify>,
}

impl Drop for SessionLease {
   fn drop(&mut self) {
      // Return the slot before waking anyone. A scan that runs while the
      // permit is still held goes back to sleep and misses this signal.
      // Only a call parked on this very account is woken: one woken for an
      // account it cannot use went back to sleep and took the signal with it.
      drop(self.permit.take());
      self.freed.notify_one();
   }
}

impl Deref for SessionLease {
   type Target = SessionCredentials;

   fn deref(&self) -> &Self::Target {
      &self.credentials
   }
}

impl SessionPool {
   /// The store refuses to load until the offline migration has completed.
   pub async fn from_store(store: AccountStore, max_concurrent_requests: u32) -> Result<Self> {
      let sessions = store.load_operational().await?;
      let mut pool = Self::empty(max_concurrent_requests);
      pool.append_sessions(sessions).await;
      // Keep the existing PostgreSQL limit history, but never bootstrap it
      // from a legacy file in the web process.
      let db = limits_db::Connected::connect().await?;
      let saved = db.load().await?;
      let (restored, resting) =
         pool.restore_limits(saved, time::OffsetDateTime::now_utc().unix_timestamp());
      tracing::info!(
         sessions = pool.len(),
         restored,
         resting,
         "loaded account pool from PostgreSQL"
      );
      let snapshot_sessions = Arc::clone(&pool.sessions);
      pool.limit_writer = Some(db.spawn(move |id| {
         let roster = Arc::clone(
            &snapshot_sessions
               .read()
               .unwrap_or_else(std::sync::PoisonError::into_inner),
         );
         let &index = roster.by_id.get(&id)?;
         Some(roster.slots.get(index)?.read_limits().clone())
      }));
      pool.account_store = Some(store.clone());
      pool.spawn_account_writer(store);
      Ok(pool)
   }

   /// Put back what the last run saved for the accounts still in the pool.
   /// Returns how many had limits saved, and how many of those are still
   /// sitting out a bare 429.
   fn restore_limits(&self, saved: HashMap<i64, SessionLimits>, now: i64) -> (usize, usize) {
      let roster = self.roster();
      let mut restored = 0;
      let mut resting = 0;
      for (id, mut previous) in saved {
         let Some(&index) = roster.by_id.get(&id) else {
            continue;
         };
         // An account that was sitting out a bare 429 goes on sitting it
         // out, under the one key a query's rest is kept under whichever
         // verb was refused. Rests that ended long ago are not carried
         // forward.
         previous.fold_rests();
         // Search is kept under its compiled id, which is refreshed from
         // newer recordings. What the last run kept under the id before
         // follows the query: a spent window stays spent, and an account
         // sitting search out goes on sitting it out.
         // The Android app's keys change with the version they are taken from.
         previous.follow_query_id(super::endpoints::GRAPH_SEARCH_TIMELINE);
         previous.follow_query_id(super::endpoints::GRAPH_SEARCH_TIMELINE_POST);
         for query in super::android::QUERIES {
            previous.follow_query_id(query.key);
         }
         previous.forget_lapsed_rests(now);
         previous.seed_search_first_used();
         if previous.resting.values().any(|rest| rest.until > now) {
            resting += 1;
         }
         // The search rotation goes on from where the last run left it: no
         // turn handed out from here on is below one it handed out.
         self
            .search_turns
            .fetch_max(previous.search_turn, Ordering::Relaxed);
         roster.slots[index].write_limits(|current| {
            // The store says which pool an account is in and which one it
            // came from; the saved limits only remember what X answered.
            previous.search_only = current.search_only;
            previous.search_pass_only = current.search_pass_only;
            previous.view_pass_only = current.view_pass_only;
            previous.demoted_from_search = current.demoted_from_search;
            previous.demoted_from_search_pass = current.demoted_from_search_pass;
            *current = previous;
         });
         restored += 1;
      }
      (restored, resting)
   }

   #[cfg(test)]
   async fn load(path: &str, max_concurrent_requests: u32) -> Result<Self> {
      let content = fs::read_to_string(path).await?;
      let mut pool = Self::empty(max_concurrent_requests);
      pool.source_path = path.to_owned();
      pool
         .append_sessions(
            content
               .lines()
               .filter_map(|line| serde_json::from_str(line).ok())
               .collect(),
         )
         .await;
      Ok(pool)
   }

   #[cfg(test)]
   pub(crate) fn empty_for_pacing_tests() -> Self {
      Self::empty(2)
   }

   fn empty(max_concurrent_requests: u32) -> Self {
      Self {
         sessions:                  Arc::new(std::sync::RwLock::new(Arc::new(
            SessionRoster::default(),
         ))),
         max_concurrency:           usize::try_from(max_concurrent_requests.max(1))
            .unwrap_or(usize::MAX),
         cursor:                    Arc::default(),
         recovery_cursor:           Arc::default(),
         search_turns:              Arc::default(),
         limit_writer:              None,
         account_store:             None,
         #[cfg(test)]
         source_path:               String::new(),
         #[cfg(test)]
         source_write:              Arc::default(),
         writes:                    Arc::default(),
         waiting:                   Arc::default(),
         queue:                     Arc::default(),
         telemetry:                 None,
         last_tweet_search_ok:      Arc::new(AtomicU64::new(0)),
         search_pacing:             Arc::new(
            std::sync::RwLock::new(SearchPacingConfig::disabled()),
         ),
         view_pacing:               Arc::new(
            std::sync::RwLock::new(ViewPacingConfig::disabled()),
         ),
         methods:                   RequestMethods::default(),
         refused:                   Arc::new(std::sync::RwLock::new(
            RefusedAccountsConfig::unchanged(),
         )),
         moves:                     Arc::default(),
         exits:                     ExitLimits::default(),
      }
   }

   /// The count of what each exit sends of each query, and of the edge's
   /// rate-limit pages. One handle, shared with the API client that reads
   /// the answers.
   #[must_use]
   pub const fn exit_limits(&self) -> &ExitLimits {
      &self.exits
   }

   /// Say which exit each account leaves through, by its place among the
   /// exits. An account nobody has said this of is taken to leave through
   /// the first, which is right where there is one address and no pool.
   pub(crate) fn assign_exits(&self, exit_of: impl Fn(i64) -> Option<u16>) {
      for slot in self.slots().iter() {
         if let Some(exit) = exit_of(slot.credentials.id) {
            slot.exit.store(exit, Ordering::Relaxed);
         }
      }
   }

   /// The exit this account leaves through, by its place among the exits.
   #[must_use]
   pub(crate) fn exit_of(&self, session_id: i64) -> Option<usize> {
      self
         .slot(session_id)
         .map(|slot| usize::from(slot.exit.load(Ordering::Relaxed)))
   }

   /// The verb each GraphQL query goes out as. One handle, shared with the
   /// API client that sends them and the page that sets them.
   #[must_use]
   pub const fn request_methods(&self) -> &RequestMethods {
      &self.methods
   }

   /// What is done with an account X keeps refusing, as it is in force.
   #[must_use]
   pub fn refused_accounts(&self) -> RefusedAccountsConfig {
      *self
         .refused
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
   }

   /// Change what is done with an account X keeps refusing, without a
   /// restart. A rest already begun runs its length, and the next refusal
   /// goes by the new settings.
   pub fn set_refused_accounts(&self, settings: RefusedAccountsConfig) {
      *self
         .refused
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner) = settings;
   }

   /// Configure per-account view-clean pacing, daily caps, and warm-up.
   #[must_use]
   pub fn with_view_pacing(self, pacing: ViewPacingConfig) -> Self {
      self.set_view_pacing(pacing);
      self
   }

   /// Read the live view-clean pacing settings currently in force.
   #[must_use]
   pub fn view_pacing(&self) -> ViewPacingConfig {
      *self
         .view_pacing
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
   }

   /// Update view-clean pacing settings live without a restart. Clamps any
   /// existing `view_next_at` wait downward when `min_interval_secs` shrinks.
   pub fn set_view_pacing(&self, pacing: ViewPacingConfig) {
      {
         let mut guard = self
            .view_pacing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         *guard = pacing;
      }
      if pacing.enabled && pacing.min_interval_secs > 0 {
         let now = time::OffsetDateTime::now_utc().unix_timestamp();
         for slot in self.slots().iter() {
            if slot.search_only.load(Ordering::Relaxed)
               || slot.suspended.load(Ordering::Relaxed)
               || slot.unavailable.load(Ordering::Relaxed)
               || slot.rejected.load(Ordering::Relaxed)
            {
               continue;
            }
            let changed = slot.write_limits(|lim| {
               if lim.view_next_at > now {
                  let base = pacing.effective_min_interval_secs(lim.view_first_used, now);
                  let max_wait =
                     i64::try_from((base as f64 * 1.4).ceil() as u64).unwrap_or(i64::MAX);
                  let max_until = now.saturating_add(max_wait);
                  if lim.view_next_at > max_until {
                     lim.view_next_at = max_until;
                     return true;
                  }
               }
               false
            });
            if changed {
               self.mark_dirty(slot.credentials.id);
            }
         }
      }
   }

   /// Snapshot live view-clean pacing counters across ready non-suspended
   /// clean view accounts (`view-clean` + `view-pass`).
   #[must_use]
   pub fn view_pacing_stats(&self, now: i64) -> ViewPacingLiveStats {
      let pacing = self.view_pacing();
      let mut stats = ViewPacingLiveStats::default();
      for slot in self.slots().iter() {
         let lim = slot.read_limits();
         let pool = Self::effective_pool(&lim);
         if !matches!(pool, "view" | "view-pass") || lim.suspended {
            continue;
         }
         stats.today_calls = stats
            .today_calls
            .saturating_add(u64::from(lim.view_day_count_at(now)));
         if lim.is_globally_limited_at(now) || lim.profile_banned {
            continue;
         }
         stats.ready_accounts += 1;
         if pool == "view-pass" {
            stats.view_pass += 1;
         } else {
            stats.public_clean += 1;
         }
         if lim.view_daily_capped_at(now, &pacing) {
            stats.daily_capped += 1;
         } else if lim.view_interval_waiting_at(now, &pacing) {
            stats.pacing_waiting += 1;
         }
         if pacing.enabled && pacing.warmup_fraction(lim.view_first_used, now) < 0.999 {
            stats.warming_up += 1;
         }
      }
      stats
   }

   /// Configure per-account `SearchTimeline` pacing, daily caps, and warm-up.
   #[must_use]
   pub fn with_search_pacing(self, pacing: SearchPacingConfig) -> Self {
      self.set_search_pacing(pacing);
      self
   }

   /// Read the live `SearchTimeline` pacing settings currently in force.
   #[must_use]
   pub fn search_pacing(&self) -> SearchPacingConfig {
      *self
         .search_pacing
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
   }

   /// Update `SearchTimeline` pacing and request-mode settings live without a
   /// restart. `GET` (`GRAPH_SEARCH_TIMELINE`, 50/15m) and `POST`
   /// (`GRAPH_SEARCH_TIMELINE_POST`, 187/15m) track independent rate-limit
   /// buckets; if a legacy `187` POST window was previously stored under the
   /// unprefixed GET key, clear it when entering `Get` or `Both` mode.
   pub fn set_search_pacing(&self, pacing: SearchPacingConfig) {
      let prev_mode = {
         let mut guard = self
            .search_pacing
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         let prev = guard.effective_request_mode();
         *guard = pacing;
         prev
      };
      let next_mode = pacing.effective_request_mode();
      let clamp_interval = pacing.enabled && pacing.min_interval_secs > 0;
      let get_key = super::endpoints::GRAPH_SEARCH_TIMELINE;
      let post_key = super::endpoints::GRAPH_SEARCH_TIMELINE_POST;
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      for slot in self.slots().iter() {
         if !slot.search_only.load(Ordering::Relaxed) {
            continue;
         }
         let changed = slot.write_limits(|lim| {
            let mut dirty = false;
            if prev_mode != next_mode
               && matches!(
                  next_mode,
                  crate::types::SearchRequestMode::Get | crate::types::SearchRequestMode::Both
               )
               && lim.apis.get(get_key).is_some_and(|rate| rate.limit > 50)
            {
               lim.apis.remove(get_key);
               dirty = true;
            }
            // POST SearchTimeline is back down to 50/15m; clamp any legacy 187
            // bucket so headroom estimates match X's live 50/15m limit.
            if let Some(rate) = lim.apis.get_mut(post_key)
               && rate.limit > 50
            {
               rate.limit = 50;
               rate.remaining = rate.remaining.min(50);
               dirty = true;
            }
            if clamp_interval && lim.search_next_at > now {
               let base = pacing.effective_min_interval_secs(lim.search_first_used, now);
               let max_wait =
                  i64::try_from((base as f64 * 1.4).ceil() as u64).unwrap_or(i64::MAX);
               let max_until = now.saturating_add(max_wait);
               if lim.search_next_at > max_until {
                  lim.search_next_at = max_until;
                  dirty = true;
               }
            }
            dirty
         });
         if changed {
            self.mark_dirty(slot.credentials.id);
         }
      }
   }

   /// Snapshot live search-pacing counters across ready search accounts.
   #[must_use]
   pub fn search_pacing_stats(&self, now: i64) -> SearchPacingLiveStats {
      let pacing = self.search_pacing();
      let spec = ApiSpec::new("SearchTimeline");
      let mut stats = SearchPacingLiveStats::default();
      for slot in self.slots().iter() {
         if slot.rejected.load(Ordering::Relaxed)
            || slot.unavailable.load(Ordering::Relaxed)
            || !slot.search_only.load(Ordering::Relaxed)
         {
            continue;
         }
         let lim = slot.read_limits();
         stats.today_calls = stats
            .today_calls
            .saturating_add(u64::from(lim.search_day_count_at(now)));
         if !Self::serves_visitor_slot(&lim, spec, now) {
            continue;
         }
         stats.ready_accounts += 1;
         if lim.search_daily_capped_at(now, &pacing) {
            stats.daily_capped += 1;
         } else if lim.search_interval_waiting_at(now, &pacing) {
            stats.pacing_waiting += 1;
         }
         if pacing.enabled && pacing.warmup_fraction(lim.search_first_used, now) < 0.999 {
            stats.warming_up += 1;
         }
      }
      stats
   }

   fn roster(&self) -> Arc<SessionRoster> {
      Arc::clone(
         &self
            .sessions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
      )
   }

   fn slots(&self) -> SessionSlots {
      Arc::clone(&self.roster().slots)
   }

   fn slot(&self, session_id: i64) -> Option<Arc<SessionSlot>> {
      let roster = self.roster();
      let &index = roster.by_id.get(&session_id)?;
      roster.slots.get(index).map(Arc::clone)
   }

   /// Append accounts only. Existing slots, credentials, limits and leases
   /// retain their identity even if a caller holds the previous snapshot.
   pub(super) async fn append_sessions(&self, sessions: Vec<Session>) -> usize {
      if sessions.is_empty() {
         return 0;
      }
      let mut roster_guard = self
         .sessions
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let mut by_id = roster_guard.by_id.clone();
      let base = roster_guard.slots.len();
      let mut new_slots = Vec::new();
      let mut auto_verified = Vec::new();
      for session in sessions {
         if by_id.contains_key(&session.id) {
            continue;
         }
         let pool = AccountPool::from_stored(&session.pool);
         if !pool.is_operational() {
            continue;
         }
         let (creds, mut lims) = session.into_credentials_and_limits();
         match pool {
            AccountPool::Search => lims.reserve_for_search(),
            AccountPool::SearchPass => lims.reserve_for_search_pass(),
            AccountPool::ViewPass => lims.reserve_for_view_pass(),
            AccountPool::View => {},
            AccountPool::Reserve
            | AccountPool::Selling
            | AccountPool::SellingSuspended
            | AccountPool::Sold => unreachable!(),
         }
         // Autoreg accounts already execute a real `SearchTimelineQuery` during
         // onboarding (`first_search`). When that succeeded with results and no
         // suspension, admit them verified immediately instead of making them
         // wait on a duplicate `search_check` probe.
         if pool.is_search()
            && !lims.rejected
            && !lims.suspended
            && !lims.search_banned
            && !lims.retired
            && !lims.verified_op("SearchTimeline")
            && !lims.refuses("SearchTimeline")
            && creds
               .signup
               .as_deref()
               .is_some_and(crate::types::Signup::passed_first_search)
         {
            lims.verify(super::endpoints::GRAPH_SEARCH_TIMELINE);
            auto_verified.push(creds.id);
         }
         by_id.insert(creds.id, base + new_slots.len());
         new_slots.push(Arc::new(SessionSlot::new(
            creds,
            lims,
            self.max_concurrency,
         )));
      }
      let count = new_slots.len();
      if count > 0 {
         let mut slots = roster_guard.slots.to_vec();
         slots.extend(new_slots);
         *roster_guard = Arc::new(SessionRoster {
            slots: slots.into(),
            by_id,
         });
      }
      drop(roster_guard);
      for id in auto_verified {
         self.persist_soon(id);
      }
      count
   }

   fn mark_dirty(&self, session_id: i64) {
      if let Some(db) = &self.limit_writer {
         db.save(session_id);
      }
   }

   fn persist_soon(&self, session_id: i64) {
      self.mark_dirty(session_id);
   }

   /// Acquire an available session for an API request.
   pub(crate) async fn acquire(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
   ) -> Result<SessionLease> {
      self.acquire_excluding(api, required_kind, None).await
   }

   /// Acquire a session while avoiding a token that was just rejected.
   ///
   /// `api` is the call's key, with the `POST` prefix in front where it goes
   /// out as one. Each session is read against the key it would spend
   /// ([`key_for`]): only a cookie session posts.
   pub(crate) async fn acquire_excluding(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
      excluded_id: Option<i64>,
   ) -> Result<SessionLease> {
      self
         .acquire_with_filter(
            |kind| key_for(api, kind),
            required_kind,
            |id| excluded_id != Some(id),
         )
         .await
   }

   /// Acquire a session matching an arbitrary predicate (e.g. excluding tried
   /// sessions and stalled proxy ports).
   pub(crate) async fn acquire_where(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
      accept: impl Fn(i64) -> bool + Send,
   ) -> Result<SessionLease> {
      self
         .acquire_with_filter(|kind| key_for(api, kind), required_kind, accept)
         .await
   }

   /// Acquire when the endpoint depends on which kind of session is chosen.
   ///
   /// The OAuth and cookie flows call different endpoints for the same feature,
   /// and each keeps its own budget, so picking a session against one key and
   /// then spending the other hides an exhausted bucket from selection.
   pub(crate) async fn acquire_by_kind(
      &self,
      cookie_api: &str,
      oauth_api: &str,
   ) -> Result<SessionLease> {
      self
         .acquire_with_filter(
            |kind| {
               match kind {
                  SessionKind::OAuth => oauth_api,
                  SessionKind::Cookie => cookie_api,
               }
            },
            None,
            |_| true,
         )
         .await
   }

   /// Whether some other session still has budget for `api`.
   ///
   /// Filtered the same way acquisition is, `required_kind` included, so a
   /// caller pinned to one kind is not told a replacement exists that
   /// acquisition will then refuse.
   pub(crate) async fn has_unlimited(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
      excluded_id: i64,
   ) -> bool {
      self
         .has_unlimited_excluding(api, required_kind, &[excluded_id])
         .await
   }

   /// Whether some untried session still has budget for `api`.
   pub(crate) async fn has_unlimited_excluding(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
      excluded_ids: &[i64],
   ) -> bool {
      let spec = ApiSpec::new(api);
      // The key an OAuth session would spend, as acquisition reads it.
      let oauth_spec = ApiSpec::new(key_for(api, SessionKind::OAuth));
      let allow_pass = super::budget::has_search_pass();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let search_pacing = self.search_pacing();
      let view_pacing = self.view_pacing();
      let is_view_clean_op = !spec.is_search && !spec.self_service && spec.closed_to_suspended;
      self.slots().iter().any(|slot| {
         !excluded_ids.contains(&slot.credentials.id)
            && required_kind.is_none_or(|kind| slot.credentials.kind == kind)
            && !slot.rejected.load(Ordering::Relaxed)
            && !slot.unavailable.load(Ordering::Relaxed)
            && (spec.self_service
               || (slot.search_only.load(Ordering::Relaxed) == spec.is_search
                  && if spec.is_search {
                     allow_pass || !slot.search_pass_only.load(Ordering::Relaxed)
                  } else {
                     (is_view_clean_op && allow_pass)
                        || !slot.view_pass_only.load(Ordering::Relaxed)
                  }))
            && {
               let lim = slot.read_limits();
               let spec = match slot.credentials.kind {
                  SessionKind::Cookie => spec,
                  SessionKind::OAuth => oauth_spec,
               };
               slot.credentials.makes(spec.api)
                  && Self::serves_visitor_slot_for(&lim, spec, allow_pass, now)
                  && (!spec.is_search || !lim.search_paced_at(now, &search_pacing))
                  && (!is_view_clean_op || !lim.view_paced_at(now, &view_pacing))
            }
      })
   }

   /// Whether some account has the window of `key` left, for a query that
   /// goes out both ways and starts on the verb that still has one.
   ///
   /// By the last reading of the pool while that is recent, and by a new one
   /// when it is due ([`RequestMethods::budget`]): reading every account for
   /// every call would cost a pass over the whole pool each time one verb
   /// had none.
   pub(crate) async fn has_budget(&self, key: &str) -> bool {
      let name = operation_name(key);
      let post = key.starts_with(POST_PREFIX);
      match self.methods.budget(name, post) {
         Budget::Seen(has) => has,
         Budget::Look => {
            let has = self.has_unlimited_excluding(key, None, &[]).await;
            self.methods.note_budget(name, post, has);
            has
         },
      }
   }

   /// An account for a call that can go out under either of two keys, a
   /// query's `GET` and its `POST`, and the key it was leased under.
   ///
   /// `first` when an account is free for it now. `other` when every account
   /// with a window left for `first` is mid-call and one is free for
   /// `other`: X counts the two apart, so they are often different accounts,
   /// and a call does not wait in line one way while an account sits idle
   /// the other way. Only when neither has one free does it wait, for
   /// `first`.
   ///
   /// A key no account has a window left for is noted as it is found, so the
   /// calls after this one start on the other ([`Self::has_budget`]). The
   /// error is the one for `first`, for a caller that goes on to `other`.
   pub(crate) async fn acquire_either<'k>(
      &self,
      first: &'k str,
      other: &'k str,
   ) -> (&'k str, Result<SessionLease>) {
      let note_spent = |key: &str| {
         self
            .methods
            .note_budget(operation_name(key), key.starts_with(POST_PREFIX), false);
      };
      match self.acquire_free(first, None).await {
         Ok(Some(lease)) => return (first, Ok(lease)),
         Ok(None) => {},
         Err(err) => {
            if matches!(err, Error::RateLimited) {
               note_spent(first);
            }
            return (first, Err(err));
         },
      }
      if self.has_budget(other).await {
         match self.acquire_free(other, None).await {
            Ok(Some(lease)) => return (other, Ok(lease)),
            Err(Error::RateLimited) => note_spent(other),
            Ok(None) | Err(_) => {},
         }
      }
      let queued = self.acquire(first, None).await;
      if matches!(queued, Err(Error::RateLimited)) {
         note_spent(first);
      }
      (first, queued)
   }

   /// Whether this account may take `api`: not rejected, not refused, and in
   /// the pool that owns the call. Search never sees a view account. A view
   /// never sees a search account — except for the calls an account makes
   /// about itself, which are how a search account turns its filters off.
   fn serves_slot(lim: &SessionLimits, spec: ApiSpec<'_>, now: i64) -> bool {
      let right_pool = lim.search_only == spec.is_search || spec.self_service;
      !lim.rejected
         && !lim.is_globally_limited_at(now)
         && !lim.resting_at(spec.api, now)
         && !lim
            .apis
            .get(spec.window)
            .is_some_and(|rate| rate.remaining == 0 && rate.reset > now)
         && !lim.refuses_at_classified(
            spec.op_name,
            spec.is_search,
            spec.self_service,
            spec.profile_op,
            spec.closed_to_suspended,
            now,
         )
         && right_pool
   }

   fn serves_visitor_slot_for(
      lim: &SessionLimits,
      spec: ApiSpec<'_>,
      allow_pass: bool,
      now: i64,
   ) -> bool {
      let allow_view_pass = spec.self_service || (spec.closed_to_suspended && allow_pass);
      Self::serves_slot(lim, spec, now)
         && if spec.is_search {
            lim.verified_op(spec.op_name) && (allow_pass || !lim.search_pass_only)
         } else {
            allow_view_pass || !lim.view_pass_only
         }
   }

   fn serves_visitor_slot(lim: &SessionLimits, spec: ApiSpec<'_>, now: i64) -> bool {
      Self::serves_visitor_slot_for(lim, spec, true, now)
   }

   async fn acquire_with_filter<'a>(
      &self,
      api_for: impl Fn(SessionKind) -> &'a str + Send,
      required_kind: Option<SessionKind>,
      accept: impl Fn(i64) -> bool + Send,
   ) -> Result<SessionLease> {
      if self.is_empty() {
         return Err(Error::NoSessions);
      }

      let started = Instant::now();
      let label = api_for(required_kind.unwrap_or(SessionKind::Cookie));
      let label_spec = ApiSpec::new(label);
      let is_search = label_spec.is_search;
      let prefer_pass_pool = super::budget::has_search_pass()
         && (is_search || (!label_spec.self_service && label_spec.closed_to_suspended));
      let note = |outcome| self.queue.record(label, started.elapsed(), outcome);
      let mut parked = None;
      // This call's claim on the accounts it listened on, let go after the
      // next scan so the accounts it did not take go to the next in line.
      let mut claim: Option<Wanted> = None;
      let mut parked_scope: Option<SearchScope> = None;
      loop {
         let mut busy = Vec::new();
         let mut next_scope = SearchScope::PublicOnly;
         let sessions = self.slots();
         let pass = if prefer_pass_pool {
            let pass_caller = if parked_scope == Some(SearchScope::PassOnly) {
               Caller::Queued
            } else {
               Caller::Fresh
            };
            let mut pass_busy = Vec::new();
            match self.scan(
               &sessions,
               &api_for,
               required_kind,
               &accept,
               pass_caller,
               SearchScope::PassOnly,
               Some(&mut pass_busy),
            ) {
               Ok(lease) => Ok(lease),
               Err(Miss::Busy) if !Self::should_shed(&sessions, started, &pass_busy, is_search) => {
                  busy = pass_busy;
                  next_scope = SearchScope::PassOnly;
                  Err(Miss::Busy)
               },
               Err(pass_miss) => {
                  // When every search-pass account is rate-limited, out of
                  // rotation, or congested past the shed threshold, fall back
                  // to the public search pool so paid users keep getting answers.
                  let pub_caller = if parked_scope == Some(SearchScope::PublicOnly) {
                     Caller::Queued
                  } else {
                     Caller::Fresh
                  };
                  let pub_res = self.scan(
                     &sessions,
                     &api_for,
                     required_kind,
                     &accept,
                     pub_caller,
                     SearchScope::PublicOnly,
                     Some(&mut busy),
                  );
                  match (pass_miss, pub_res) {
                     (_, Ok(lease)) => Ok(lease),
                     (Miss::Busy, Err(Miss::Busy | Miss::Spent | Miss::Nobody)) => {
                        if !busy.is_empty()
                           && !Self::should_shed(&sessions, started, &busy, is_search)
                        {
                           Err(Miss::Busy)
                        } else {
                           busy.clear();
                           Err(Miss::Busy)
                        }
                     },
                     (Miss::Spent, Err(Miss::Nobody)) => Err(Miss::Spent),
                     (_, other) => other,
                  }
               },
            }
         } else {
            let caller = if claim.is_some() {
               Caller::Queued
            } else {
               Caller::Fresh
            };
            self.scan(
               &sessions,
               &api_for,
               required_kind,
               &accept,
               caller,
               SearchScope::PublicOnly,
               Some(&mut busy),
            )
         };
         drop(claim.take());
         match pass {
            Ok(lease) => {
               note(Outcome::Leased);
               return Ok(lease);
            },
            Err(Miss::Busy)
               if !busy.is_empty() && !Self::should_shed(&sessions, started, &busy, is_search) => {
            },
            Err(Miss::Busy) => {
               note(Outcome::Shed);
               return Err(Error::TransientUpstream);
            },
            Err(miss) => {
               let (outcome, err) = miss.settle();
               note(outcome);
               // Which call found the pool empty, and where the accounts it
               // could have been given stood at that instant. Without this
               // the 429 says only "rate limited", which is equally
               // consistent with a burst, a wave of resting accounts, and an
               // exhausted window. A pool that stays empty says so again
               // only after a wait, with the calls it turned away meanwhile
               // counted, and the accounts are read only for a line that is
               // written.
               if matches!(err, Error::RateLimited)
                  && let Some(suppressed) = self.queue.note_dry(label)
               {
                  let count = self.count_for_call(
                     &sessions,
                     &api_for,
                     required_kind,
                     &accept,
                     prefer_pass_pool,
                  );
                  tracing::warn!(
                     operation = label,
                     free = count.free,
                     mid_call = count.busy,
                     held = count.held,
                     pacing = count.pacing,
                     resting = count.resting,
                     spent = count.spent,
                     out = count.out,
                     suppressed,
                     "no account had budget for this call"
                  );
               }
               return Err(err);
            },
         }
         parked.get_or_insert_with(|| Parked::new(&self.waiting));
         let mut waiters = busy
            .iter()
            .map(|&index| Box::pin(sessions[index].freed.notified()))
            .collect::<Vec<_>>();
         // Register before claiming and re-checking permits so a release
         // during the handoff is never missed.
         for waiter in &mut waiters {
            waiter.as_mut().enable();
         }
         parked_scope = Some(next_scope);
         claim = Some(Wanted::claim(Arc::clone(&sessions), busy, is_search));
         if claim.as_ref().is_some_and(|claimed| {
            claimed.indices.iter().any(|&index| {
               sessions[index].permits_for(is_search).available_permits() > 0
                  && sessions[index].wanted.load(Ordering::Acquire) == 1
            })
         }) {
            continue;
         }
         let freed = std::future::poll_fn(|cx| {
            if waiters
               .iter_mut()
               .any(|waiter| waiter.as_mut().poll(cx).is_ready())
            {
               std::task::Poll::Ready(())
            } else {
               std::task::Poll::Pending
            }
         });
         let rescan = RESCAN_AFTER.min(MAX_PARK.saturating_sub(started.elapsed()));
         tokio::select! {
            () = freed => {},
            () = sleep(rescan) => {},
         }
      }
   }

   /// Whether a call that found every usable account mid-call should be turned
   /// away instead of parked: it has waited [`MAX_PARK`] already, or more
   /// calls wait on those accounts than their slots clear in about a second.
   /// The line is read from the busiest account, since a parked call listens
   /// on all of them.
   fn should_shed(
      sessions: &[Arc<SessionSlot>],
      started: Instant,
      busy: &[usize],
      is_search: bool,
   ) -> bool {
      if started.elapsed() >= MAX_PARK {
         return true;
      }
      let ahead = busy
         .iter()
         .map(|&index| sessions[index].wanted.load(Ordering::Relaxed))
         .max()
         .unwrap_or(0);
      let slots: usize = busy
         .iter()
         .map(|&index| {
            if is_search {
               1
            } else {
               sessions[index].max_concurrency
            }
         })
         .sum();
      ahead >= slots.max(1) * QUEUE_PER_SLOT
   }

   /// An account with quota for `api` and a free slot right now, without
   /// queueing behind the calls already holding the rest. `Ok(None)` when
   /// every such account is mid-call: the caller has another route and is
   /// better off taking it than waiting seconds for this one.
   pub(crate) async fn acquire_free(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
   ) -> Result<Option<SessionLease>> {
      if self.is_empty() {
         return Err(Error::NoSessions);
      }
      let started = Instant::now();
      let sessions = self.slots();
      let spec = ApiSpec::new(api);
      let prefer_pass_pool = super::budget::has_search_pass()
         && (spec.is_search || (!spec.self_service && spec.closed_to_suspended));
      let pass = if prefer_pass_pool {
         match self.scan(
            &sessions,
            &|kind| key_for(api, kind),
            required_kind,
            &|_| true,
            Caller::Fresh,
            SearchScope::PassOnly,
            None,
         ) {
            Ok(lease) => Ok(lease),
            Err(pass_miss) => {
               let pub_res = self.scan(
                  &sessions,
                  &|kind| key_for(api, kind),
                  required_kind,
                  &|_| true,
                  Caller::Fresh,
                  SearchScope::PublicOnly,
                  None,
               );
               match (pass_miss, pub_res) {
                  (_, Ok(lease)) => Ok(lease),
                  (Miss::Busy, Err(_)) => Err(Miss::Busy),
                  (Miss::Spent, Err(Miss::Nobody)) => Err(Miss::Spent),
                  (_, other) => other,
               }
            },
         }
      } else {
         self.scan(
            &sessions,
            &|kind| key_for(api, kind),
            required_kind,
            &|_| true,
            Caller::Fresh,
            SearchScope::PublicOnly,
            None,
         )
      };
      match pass {
         Ok(lease) => {
            self.queue.record(api, started.elapsed(), Outcome::Leased);
            Ok(Some(lease))
         },
         Err(Miss::Busy) => Ok(None),
         Err(miss) => {
            let (outcome, err) = miss.settle();
            self.queue.record(api, started.elapsed(), outcome);
            Err(err)
         },
      }
   }

   /// One pass for a spare account that `accept` allows, taken only if it
   /// has a free slot now. Used for the second copy of a slow call, which is
   /// not worth waiting for.
   ///
   /// Never waits on any slot's limits lock: contended slots are skipped rather
   /// than blocking a hedge behind an unpolled first copy.
   pub(crate) fn try_acquire_where(
      &self,
      api: &str,
      required_kind: Option<SessionKind>,
      accept: impl Fn(i64) -> bool,
   ) -> Option<SessionLease> {
      if self.is_empty() {
         return None;
      }
      let sessions = self.slots();
      let spec = ApiSpec::new(api);
      let prefer_pass_pool = super::budget::has_search_pass()
         && (spec.is_search || (!spec.self_service && spec.closed_to_suspended));
      if prefer_pass_pool {
         if let Ok(lease) = self.scan(
            &sessions,
            &|kind| key_for(api, kind),
            required_kind,
            &accept,
            Caller::Hedge,
            SearchScope::PassOnly,
            None,
         ) {
            return Some(lease);
         }
      }
      self
         .scan(
            &sessions,
            &|kind| key_for(api, kind),
            required_kind,
            &accept,
            Caller::Hedge,
            SearchScope::PublicOnly,
            None,
         )
         .ok()
   }

   /// One line per operation that asked for an account since the last call:
   /// how many got one, how long that took, and how many were turned away.
   /// An operation that queued often also gets a line on where its accounts
   /// were: free, mid-call, held for parked calls, resting, spent or out.
   pub(crate) async fn queue_report(&self) -> Vec<String> {
      let report = self.queue.report();
      let mut lines = report.lines;
      if report.crowded.is_empty() {
         return lines;
      }
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      for api in &report.crowded {
         lines.push(self.pool_line(api, now));
      }
      lines
   }

   /// Where the accounts one call may be given stand for it, sorted the way
   /// the minute report sorts them. `required_kind`, `accept` and
   /// `search_pass` narrow the pool as they narrow [`Self::scan`], so an
   /// account the call could not have taken is not counted.
   fn count_for_call<'a>(
      &self,
      sessions: &[Arc<SessionSlot>],
      api_for: &impl Fn(SessionKind) -> &'a str,
      required_kind: Option<SessionKind>,
      accept: &impl Fn(i64) -> bool,
      search_pass: bool,
   ) -> PoolCount {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let cookie_spec = ApiSpec::new(api_for(SessionKind::Cookie));
      let oauth_spec = ApiSpec::new(api_for(SessionKind::OAuth));
      let mut count = PoolCount::default();
      for slot in sessions {
         if !accept(slot.credentials.id)
            || required_kind.is_some_and(|kind| slot.credentials.kind != kind)
         {
            continue;
         }
         let spec = match slot.credentials.kind {
            SessionKind::Cookie => cookie_spec,
            SessionKind::OAuth => oauth_spec,
         };
         if !slot.credentials.makes(spec.api) {
            continue;
         }
         let lim = slot.read_limits();
         // The pool that owns the call: a search account takes no other,
         // and a public search never sees a search-pass account.
         if lim.search_only == spec.is_search
            && if spec.is_search {
               search_pass || !lim.search_pass_only
            } else {
               (spec.closed_to_suspended && search_pass) || !lim.view_pass_only
            }
         {
            self.count_slot(&mut count, slot, &lim, spec, None, now);
         }
      }
      count
   }

   /// Count one account under where it stands for `spec`'s call.
   ///
   /// `other` is the second key of a query that goes out both ways, its
   /// `POST` beside its `GET`: X counts them against separate windows, so
   /// the account is ready while either has room. The search query's keys
   /// are read from which client searches go out as, and its request mode,
   /// instead.
   fn count_slot(
      &self,
      count: &mut PoolCount,
      slot: &SessionSlot,
      lim: &SessionLimits,
      spec: ApiSpec<'_>,
      other: Option<ApiSpec<'_>>,
      now: i64,
   ) {
      let pacing = self.search_pacing();
      let view_pacing = self.view_pacing();
      let is_view_clean_op = !spec.is_search && !spec.self_service && spec.closed_to_suspended;
      // Under one key: whether the account sits the call out, and whether
      // its window has nothing left.
      let stands = |api: &str, window: &str| {
         let resting = lim.resting_at(api, now);
         let blocked = lim.headroom_at_classified(
            api,
            window,
            spec.op_name,
            spec.is_search,
            spec.self_service,
            spec.profile_op,
            spec.closed_to_suspended,
            now,
         ) == Headroom::Blocked;
         (resting, blocked)
      };
      let (is_resting, is_blocked) = if spec.is_search {
         // Each search key is its own window.
         let get_key = super::endpoints::GRAPH_SEARCH_TIMELINE;
         let post_key = super::endpoints::GRAPH_SEARCH_TIMELINE_POST;
         let app_key = super::android::SEARCH_KEY;
         match pacing.effective_request_mode() {
            _ if self.methods.send_as().covers(spec.op_name) => stands(app_key, app_key),
            crate::types::SearchRequestMode::Get => stands(get_key, get_key),
            crate::types::SearchRequestMode::Post => stands(post_key, post_key),
            crate::types::SearchRequestMode::Both => {
               either_key(stands(get_key, get_key), stands(post_key, post_key))
            },
         }
      } else {
         let own = stands(spec.api, spec.window);
         other.map_or(own, |other| {
            either_key(own, stands(other.api, other.window))
         })
      };

      let state = if lim.rejected
         || lim.is_globally_limited_at(now)
         || lim.refuses_at_classified(
            spec.op_name,
            spec.is_search,
            spec.self_service,
            spec.profile_op,
            spec.closed_to_suspended,
            now,
         )
         || (spec.is_search && (!lim.search_only || !lim.verified_op(spec.op_name)))
         || (!spec.is_search && lim.search_only)
      {
         &mut count.out
      } else if is_resting {
         &mut count.resting
      } else if (spec.is_search && lim.search_interval_waiting_at(now, &pacing))
         || (is_view_clean_op && lim.view_interval_waiting_at(now, &view_pacing))
      {
         &mut count.pacing
      } else if is_blocked
         || (spec.is_search && lim.search_daily_capped_at(now, &pacing))
         || (is_view_clean_op && lim.view_daily_capped_at(now, &view_pacing))
      {
         &mut count.spent
      } else if slot.permits_for(spec.is_search).available_permits() == 0 {
         &mut count.busy
      } else if slot.wanted.load(Ordering::Relaxed) > 0 {
         &mut count.held
      } else {
         &mut count.free
      };
      *state += 1;
   }

   /// Effective pool membership for reporting and slot utilization.
   ///
   /// Permanently dead/locked accounts (`rejected` / `retired`) live in the
   /// `rejected` pool and stale-CSRF accounts (`ct0_dead`) live in the
   /// `ct0_dead` pool, so neither pollutes active `search`, `search-pass`, or
   /// `view` slot counts.
   const fn effective_pool(lim: &SessionLimits) -> &'static str {
      if lim.rejected || lim.retired {
         "rejected"
      } else if lim.ct0_dead {
         "ct0_dead"
      } else {
         Self::home_pool(lim)
      }
   }

   const fn home_pool(lim: &SessionLimits) -> &'static str {
      if lim.search_pass_only {
         "search-pass"
      } else if lim.search_only {
         "search"
      } else if lim.view_pass_only {
         "view-pass"
      } else {
         "view"
      }
   }

   /// Every account's marks, and where each pool stands for the calls that
   /// carry most of its traffic, read in one pass for the dashboard.
   pub async fn census(&self) -> PoolCensus {
      // Each query is counted against the window its calls are sent
      // against: its `GET`'s, its `POST`'s, or either where it goes out both
      // ways. X counts the two apart, so an account with nothing left as a
      // `GET` is not spent for a query that is being posted.
      let open_view_keys = [
         super::endpoints::GRAPH_USER_BY_ID,
         super::endpoints::GRAPH_USER_MEDIA_V2,
         super::endpoints::GRAPH_RETWEETERS,
      ]
      .map(|endpoint| KeysInForce::new(&self.methods, endpoint));
      let clean_view_keys = [
         super::endpoints::GRAPH_USER_TWEETS_AND_REPLIES_V2,
         super::endpoints::GRAPH_USER_ORIGINALS,
         super::endpoints::GRAPH_USER_REPLIES,
         super::endpoints::GRAPH_TWEET_DETAIL,
      ]
      .map(|endpoint| KeysInForce::new(&self.methods, endpoint));
      let open_view_specs = open_view_keys.each_ref().map(KeysInForce::specs);
      let clean_view_specs = clean_view_keys.each_ref().map(KeysInForce::specs);
      let search_spec = ApiSpec::new(super::endpoints::GRAPH_SEARCH_TIMELINE);
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let slots = self.slots();
      let mut census = PoolCensus {
         total: slots.len(),
         parked_calls: self.waiting.load(Ordering::Relaxed),
         ..PoolCensus::default()
      };
      let mut open_view_counts = [
         PoolCount::default(),
         PoolCount::default(),
         PoolCount::default(),
      ];
      let mut clean_view_counts = [
         PoolCount::default(),
         PoolCount::default(),
         PoolCount::default(),
         PoolCount::default(),
      ];
      let mut view_pass_counts = [
         PoolCount::default(),
         PoolCount::default(),
         PoolCount::default(),
         PoolCount::default(),
      ];
      let mut search_count = PoolCount::default();
      let mut search_pass_count = PoolCount::default();
      for slot in slots.iter() {
         let lim = slot.read_limits();
         let pool = Self::effective_pool(&lim);
         match pool {
            "search" => {
               census.search += 1;
               self.count_slot(&mut search_count, slot, &lim, search_spec, None, now);
            },
            "search-pass" => {
               census.search_pass += 1;
               self.count_slot(&mut search_pass_count, slot, &lim, search_spec, None, now);
            },
            "view-pass" => {
               if !lim.suspended && !lim.retired {
                  census.view_pass += 1;
                  for (index, &(spec, other)) in clean_view_specs.iter().enumerate() {
                     self.count_slot(&mut view_pass_counts[index], slot, &lim, spec, other, now);
                  }
               }
            },
            "view" => {
               census.view += 1;
               for (index, &(spec, other)) in open_view_specs.iter().enumerate() {
                  self.count_slot(&mut open_view_counts[index], slot, &lim, spec, other, now);
               }
               let clean = !lim.suspended && !lim.retired;
               census.view_clean += usize::from(clean);
               for (index, &(spec, other)) in clean_view_specs.iter().enumerate() {
                  if clean || !spec.closed_to_suspended {
                     self.count_slot(&mut clean_view_counts[index], slot, &lim, spec, other, now);
                  }
               }
            },
            "ct0_dead" => census.ct0_dead_pool += 1,
            _ => census.rejected_pool += 1,
         }
         census.demoted_from_search += usize::from(pool == "view" && lim.demoted_from_search);
         census.out_of_rotation += usize::from(pool == "rejected" || pool == "ct0_dead");
         census.credentials_rejected += usize::from(lim.rejected);
         census.ct0_dead += usize::from(lim.ct0_dead);
         census.retired += usize::from(lim.retired);
         census.suspended += usize::from(lim.suspended);
         census.search_banned += usize::from(lim.search_banned);
         census.profile_banned += usize::from(lim.profile_banned);
         census.settings_refused += usize::from(lim.filters_failed);
         census.filters_cleared += usize::from(lim.filters_cleared);
         census.globally_limited += usize::from(lim.is_globally_limited_at(now));
      }
      let make_row = |operation: &str, pool: &'static str, accounts: usize, count: PoolCount| {
         OperationPool {
            operation: operation.to_owned(),
            pool,
            accounts,
            free: count.free,
            busy: count.busy,
            held: count.held,
            pacing: count.pacing,
            resting: count.resting,
            spent: count.spent,
            out: count.out,
         }
      };
      let [user_by_id, media_v2, retweeters] = open_view_counts;
      let [replies_v2, originals, user_replies, tweet_detail] = clean_view_counts;
      let [vp_replies_v2, vp_originals, vp_user_replies, vp_tweet_detail] = view_pass_counts;
      // The web client is refused these on a suspended account. X's Android
      // app is not, and then they are the whole view pool's.
      let clean_row = |index: usize, operation: &str, count: PoolCount| {
         if clean_view_specs[index].0.closed_to_suspended {
            make_row(operation, "view-clean", census.view_clean, count)
         } else {
            make_row(operation, "view", census.view, count)
         }
      };
      census.operations = vec![
         make_row("UserResultByIdQuery", "view", census.view, user_by_id),
         make_row("MediaTimelineV2", "view", census.view, media_v2),
         make_row("Retweeters", "view", census.view, retweeters),
         clean_row(0, "UserWithProfileTweetsAndRepliesQueryV2", replies_v2),
         clean_row(1, "UserOriginalsTimeline", originals),
         clean_row(2, "UserRepliesTimeline", user_replies),
         clean_row(3, "TweetDetail", tweet_detail),
         make_row(
            "UserWithProfileTweetsAndRepliesQueryV2",
            "view-pass",
            census.view_pass,
            vp_replies_v2,
         ),
         make_row(
            "UserOriginalsTimeline",
            "view-pass",
            census.view_pass,
            vp_originals,
         ),
         make_row(
            "UserRepliesTimeline",
            "view-pass",
            census.view_pass,
            vp_user_replies,
         ),
         make_row("TweetDetail", "view-pass", census.view_pass, vp_tweet_detail),
         make_row("SearchTimeline", "search", census.search, search_count),
         make_row(
            "SearchTimeline",
            "search-pass",
            census.search_pass,
            search_pass_count,
         ),
      ];
      census
   }

   /// Explain why a slot in the operation's owning pool is counted as `out` by
   /// [`Self::count_slot`].
   fn out_reasons_for_spec(lim: &SessionLimits, spec: ApiSpec<'_>, now: i64) -> OutReasons {
      let mut reasons = OutReasons {
         ct0_dead:             lim.ct0_dead,
         credentials_rejected: lim.rejected,
         retired:              lim.retired,
         unverified_search:    spec.is_search && !lim.verified_op(spec.op_name),
         search_banned:        spec.is_search && lim.search_banned,
         search_404_cooldown:  spec.is_search && lim.search_404_cooling_at(now),
         profile_banned:       spec.profile_op && lim.profile_banned,
         globally_limited:     lim.is_globally_limited_at(now),
         refused_operations:   Vec::new(),
      };
      if lim.op_refused_at(spec.op_name, spec.is_search, now) {
         reasons.refused_operations.push(spec.op_name.to_owned());
      }
      reasons
   }

   /// Paginated live view of every account counted as "Out / unverified" in
   /// the pool census (or demoted from search into the view pool).
   #[expect(
      clippy::too_many_arguments,
      reason = "direct filter parameters from the admin query struct"
   )]
   pub fn out_accounts_snapshot(
      &self,
      op: Option<&str>,
      pool: Option<&str>,
      reason: Option<&str>,
      query: Option<&str>,
      sort: &str,
      page: usize,
      page_size: usize,
   ) -> OutAccountsSnapshot {
      let user_tweets = ApiSpec::new(super::endpoints::GRAPH_USER_TWEETS);
      let user_by_screen_name = ApiSpec::new(super::endpoints::GRAPH_USER);
      let tweet_detail = ApiSpec::new(super::endpoints::GRAPH_TWEET_DETAIL);
      let search_timeline = ApiSpec::new(super::endpoints::GRAPH_SEARCH_TIMELINE);

      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let slots = self.slots();
      let mut counts = OutOperationCounts::default();
      let mut breakdown = OutBreakdown::default();
      let mut filtered: Vec<OutAccountEntry> = Vec::new();

      let trimmed_query = query.map(str::trim).filter(|val| !val.is_empty());
      let query_id = trimmed_query.and_then(|val| val.trim_start_matches('#').parse::<i64>().ok());
      let query_name = trimmed_query.map(|val| val.trim_start_matches('@').to_ascii_lowercase());

      for slot in slots.iter() {
         let lim = slot.read_limits();
         let slot_pool = Self::effective_pool(&lim);
         let home_pool = Self::home_pool(&lim);

         let scoped_reasons = match slot_pool {
            "rejected" => {
               counts.rejected_pool += 1;
               let reasons = OutReasons {
                  ct0_dead:             lim.ct0_dead,
                  credentials_rejected: lim.rejected,
                  retired:              lim.retired,
                  unverified_search:    lim.search_only && !lim.verified_op("SearchTimeline"),
                  search_banned:        lim.search_banned,
                  search_404_cooldown:  lim.search_404_cooling_at(now),
                  profile_banned:       lim.profile_banned,
                  globally_limited:     lim.is_globally_limited_at(now),
                  refused_operations:   Vec::new(),
               };
               let matches_scope = op.is_none()
                  && (pool == Some("rejected")
                     || (pool.is_none()
                        && matches!(reason, Some("credentials_rejected" | "retired"))));
               matches_scope.then_some(reasons)
            },
            "ct0_dead" => {
               counts.ct0_dead_pool += 1;
               let reasons = OutReasons {
                  ct0_dead:             true,
                  credentials_rejected: false,
                  retired:              false,
                  unverified_search:    lim.search_only && !lim.verified_op("SearchTimeline"),
                  search_banned:        lim.search_only && lim.search_banned,
                  search_404_cooldown:  lim.search_only && lim.search_404_cooling_at(now),
                  profile_banned:       !lim.search_only && lim.profile_banned,
                  globally_limited:     lim.is_globally_limited_at(now),
                  refused_operations:   Vec::new(),
               };
               let matches_scope = op.is_none()
                  && (pool == Some("ct0_dead") || (pool.is_none() && reason == Some("ct0_dead")));
               matches_scope.then_some(reasons)
            },
            "search" => {
               let sr = Self::out_reasons_for_spec(&lim, search_timeline, now);
               if sr.any() {
                  counts.search_timeline += 1;
                  counts.all_out += 1;
               }
               match op {
                  Some("SearchTimeline") => {
                     matches!(pool, None | Some("search"))
                        .then_some(sr)
                        .filter(OutReasons::any)
                  },
                  Some(_) => None,
                  None => {
                     match pool {
                        Some("search") | None => sr.any().then_some(sr),
                        _ => None,
                     }
                  },
               }
            },
            "search-pass" => {
               let sr = Self::out_reasons_for_spec(&lim, search_timeline, now);
               if sr.any() {
                  counts.search_timeline += 1;
                  counts.search_pass += 1;
                  counts.all_out += 1;
               }
               match op {
                  Some("SearchTimeline") => {
                     matches!(pool, None | Some("search-pass"))
                        .then_some(sr)
                        .filter(OutReasons::any)
                  },
                  Some(_) => None,
                  None => {
                     match pool {
                        Some("search-pass") | None => sr.any().then_some(sr),
                        _ => None,
                     }
                  },
               }
            },
            _ => {
               if lim.demoted_from_search {
                  counts.demoted_from_search += 1;
               }
               let ut = Self::out_reasons_for_spec(&lim, user_tweets, now);
               let ub = Self::out_reasons_for_spec(&lim, user_by_screen_name, now);
               let td = Self::out_reasons_for_spec(&lim, tweet_detail, now);
               if ut.any() {
                  counts.user_tweets += 1;
               }
               if ub.any() {
                  counts.user_by_screen_name += 1;
               }
               if td.any() {
                  counts.tweet_detail += 1;
               }
               let mut combined = ut.clone();
               combined.merge(ub.clone());
               combined.merge(td.clone());
               if combined.any() {
                  counts.all_out += 1;
               }
               match op {
                  Some("UserTweets") => ut.any().then_some(ut),
                  Some("UserByScreenName") => ub.any().then_some(ub),
                  Some("TweetDetail") => td.any().then_some(td),
                  Some(_) => None,
                  None => {
                     match pool {
                        Some("demoted") => lim.demoted_from_search.then_some(combined),
                        Some("view") | None => combined.any().then_some(combined),
                        _ => None,
                     }
                  },
               }
            },
         };

         let Some(reasons) = scoped_reasons else {
            continue;
         };

         if let Some(ref needle) = query_name {
            let id_match = query_id == Some(slot.credentials.id);
            let user_match = slot
               .credentials
               .username
               .to_ascii_lowercase()
               .contains(needle);
            if !id_match && !user_match {
               continue;
            }
         }

         breakdown.total += 1;
         breakdown.ct0_dead += usize::from(reasons.ct0_dead);
         breakdown.credentials_rejected += usize::from(reasons.credentials_rejected);
         breakdown.unverified_search += usize::from(reasons.unverified_search);
         breakdown.retired += usize::from(reasons.retired);
         breakdown.suspended += usize::from(lim.suspended);
         breakdown.search_banned += usize::from(reasons.search_banned);
         breakdown.profile_banned += usize::from(reasons.profile_banned);
         breakdown.refused +=
            usize::from(!reasons.refused_operations.is_empty() || reasons.search_404_cooldown);
         breakdown.globally_limited += usize::from(reasons.globally_limited);

         if let Some(selected_reason) = reason
            && !reasons.matches_filter(selected_reason, lim.suspended)
         {
            continue;
         }

         let ct0 = slot.ct0();
         let last_active = slot.last_active.load(Ordering::Relaxed);
         filtered.push(OutAccountEntry {
            id: slot.credentials.id,
            username: slot.credentials.username.clone(),
            kind: slot.credentials.kind,
            pool: slot_pool,
            home_pool,
            demoted_from_search: lim.demoted_from_search,
            has_auth_token: !slot.credentials.auth_token.is_empty(),
            ct0_present: !ct0.is_empty(),
            ct0_len: ct0.len(),
            suspended: lim.suspended,
            filters_cleared: lim.filters_cleared,
            filters_failed: lim.filters_failed,
            verified_search: lim.verified_op("SearchTimeline"),
            last_active: (last_active > 0).then_some(last_active as i64),
            search_empty_streak: slot.search_empty_streak.load(Ordering::Relaxed),
            profile_strikes: lim.profile_strikes,
            reasons,
         });
      }

      match sort {
         "id_desc" => filtered.sort_unstable_by(|a, b| b.id.cmp(&a.id)),
         "id_asc" => filtered.sort_unstable_by(|a, b| a.id.cmp(&b.id)),
         "last_active" => {
            filtered.sort_unstable_by(|a, b| {
               b.last_active
                  .unwrap_or(0)
                  .cmp(&a.last_active.unwrap_or(0))
                  .then_with(|| a.id.cmp(&b.id))
            });
         },
         _ => {
            filtered.sort_unstable_by(|a, b| {
               a.reasons
                  .priority_rank(a.suspended)
                  .cmp(&b.reasons.priority_rank(b.suspended))
                  .then_with(|| a.id.cmp(&b.id))
            });
         },
      }

      let page_size = page_size.clamp(1, 200);
      let total_filtered = filtered.len();
      let total_pages = total_filtered.div_ceil(page_size).max(1);
      let page = page.clamp(1, total_pages);
      let start = (page - 1).saturating_mul(page_size);
      let accounts = filtered.into_iter().skip(start).take(page_size).collect();

      OutAccountsSnapshot {
         counts,
         breakdown,
         total_filtered,
         page,
         total_pages,
         page_size,
         accounts,
         now,
      }
   }

   fn pool_line(&self, api: &str, now: i64) -> String {
      // The operation was last asked for under one of its keys. Its accounts
      // are read against the window its calls are sent against, and against
      // either where it goes out both ways, as the dashboard reads them.
      let keys = KeysInForce::new(&self.methods, api);
      let (spec, other) = keys.specs();
      let mut count = PoolCount::default();
      for slot in self.slots().iter() {
         let lim = slot.read_limits();
         if lim.search_only == spec.is_search {
            self.count_slot(&mut count, slot, &lim, spec, other, now);
         }
      }
      let pacing_suffix = if count.pacing > 0 {
         format!(", {} pacing", count.pacing)
      } else {
         String::new()
      };
      format!(
         "{} accounts: {} free, {} mid-call, {} held for parked calls, {} resting after a bare \
          429{}, {} spent, {} out; {} calls parked",
         spec.op_name,
         count.free,
         count.busy,
         count.held,
         count.resting,
         pacing_suffix,
         count.spent,
         count.out,
         self.waiting.load(Ordering::Relaxed),
      )
   }

   /// Flag the accounts pinned to an exit that trails the fleet, so they are
   /// picked after the others. Returns how many are flagged.
   pub(crate) fn mark_slow_exits(&self, slow: impl Fn(i64) -> bool) -> usize {
      self
         .slots()
         .iter()
         .map(|slot| {
            let flagged = slow(slot.credentials.id);
            slot.slow_exit.store(flagged, Ordering::Relaxed);
            usize::from(flagged)
         })
         .sum()
   }

   /// The next turn in the search rotation: higher than every turn handed
   /// out or restored before it, so the account that takes it is the last in
   /// line.
   ///
   /// It is the time in Unix microseconds, or one past the last turn where
   /// the clock is not ahead of that. Read off the clock, a turn is above
   /// those an earlier run handed out even before they are restored. Kept
   /// past the last one, no two turns are the same, and a clock set back
   /// does not bring one down.
   fn next_search_turn(&self) -> u64 {
      let clock =
         u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000).unwrap_or(0);
      let mut last = self.search_turns.load(Ordering::Relaxed);
      loop {
         let next = last.saturating_add(1).max(clock);
         match self.search_turns.compare_exchange_weak(
            last,
            next,
            Ordering::Relaxed,
            Ordering::Relaxed,
         ) {
            Ok(_) => return next,
            Err(seen) => last = seen,
         }
      }
   }

   /// The account with the most calls left, starting from the rotation point.
   /// A known window always beats an account we have never measured: that
   /// unknown account is how a 429 still gets through.
   ///
   /// A search is the exception. It goes to the account whose turn it is in
   /// the search rotation ([`Order::Rotation`]), and for that every account
   /// of the pool is looked at: the one whose turn it is may be anywhere.
   ///
   /// An account a parked call listens on counts as mid-call for anyone but
   /// a parked call. `busy` collects the accounts that could serve this call
   /// once they free up, for a caller that is about to park.
   ///
   /// Scans read-only across per-slot locks and keeps the top [`SCAN_TOP_K`]
   /// candidates ([`SEARCH_TOP_K`] for a search) so concurrent callers can
   /// claim different accounts in parallel without a global write lock. No
   /// search waits for another to pick or to be answered: searches sent at
   /// once each take the next account in the rotation that is still free.
   #[expect(
      clippy::too_many_arguments,
      reason = "internal pool scan passes pre-acquired slice, filter, caller mode, and search \
                scope"
   )]
   fn scan<'a>(
      &self,
      sessions: &[Arc<SessionSlot>],
      api_for: &impl Fn(SessionKind) -> &'a str,
      required_kind: Option<SessionKind>,
      accept: &impl Fn(i64) -> bool,
      caller: Caller,
      search_scope: SearchScope,
      mut busy_out: Option<&mut Vec<usize>>,
   ) -> StdResult<SessionLease, Miss> {
      let prefer_warm = caller == Caller::Hedge;
      let count = sessions.len();
      if count == 0 {
         return Err(Miss::Nobody);
      }
      let cookie_spec = ApiSpec::new(api_for(SessionKind::Cookie));
      let oauth_spec = ApiSpec::new(api_for(SessionKind::OAuth));
      let pacing = self.search_pacing();
      let view_pacing = self.view_pacing();
      // What goes out of each query is counted by the exit it leaves
      // through, for the report on the edge's rate limit ([`exit_limits`]).
      // Search leaves through exits of its own, and an account's calls
      // about itself are a handful.
      let edge_limits = (!cookie_spec.is_search && !cookie_spec.self_service)
         .then(|| self.exits.query(cookie_spec.op_name));
      let searching = cookie_spec.is_search || oauth_spec.is_search;
      let top_k = if searching { SEARCH_TOP_K } else { SCAN_TOP_K };
      let mut best: Vec<Candidate> = Vec::with_capacity(top_k);
      let mut fallback: Vec<(u8, usize)> = Vec::with_capacity(SCAN_TOP_K);
      let max_attempts = if caller == Caller::Hedge {
         1
      } else if searching {
         SEARCH_CLAIM_RETRIES
      } else {
         SCAN_CLAIM_RETRIES
      };
      let stride = if count > SCAN_PROBES { SCAN_STRIDE } else { 1 };

      for attempt in 0..max_attempts {
         let start = self
            .cursor
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(stride)
            % count;
         let now = time::OffsetDateTime::now_utc().unix_timestamp();
         let now_u64 = u64::try_from(now).unwrap_or(0);
         let now_ms = exit_limits::now_ms();
         let allow_early_stop = caller == Caller::Hedge || attempt + 1 < max_attempts;
         best.clear();
         fallback.clear();
         if let Some(out) = busy_out.as_deref_mut() {
            out.clear();
         }
         let mut any = false;
         let mut busy = false;
         let mut probed = 0_usize;

         for offset in 0..count {
            let index = start.wrapping_add(offset) % count;
            let slot = &sessions[index];
            if !accept(slot.credentials.id)
               || required_kind.is_some_and(|kind| slot.credentials.kind != kind)
            {
               continue;
            }
            if slot.rejected.load(Ordering::Relaxed) {
               continue;
            }
            let spec = match slot.credentials.kind {
               SessionKind::Cookie => cookie_spec,
               SessionKind::OAuth => oauth_spec,
            };
            if !slot.credentials.makes(spec.api) {
               continue;
            }
            let is_search_account = slot.search_only.load(Ordering::Relaxed);
            let is_pass_account = slot.search_pass_only.load(Ordering::Relaxed);
            let is_view_pass_account = slot.view_pass_only.load(Ordering::Relaxed);
            if spec.is_search {
               if !search_scope.matches_flags(is_search_account, is_pass_account) {
                  continue;
               }
            } else if !spec.self_service
               && !search_scope.matches_view_flags(is_search_account, is_view_pass_account)
            {
               continue;
            }
            // Permanently dead/retired view accounts (and suspended accounts
            // on calls closed to them) are always `Blocked` after `any = true`,
            // so skip them without locking `limits`.
            if !spec.is_search
               && (slot.unavailable.load(Ordering::Relaxed)
                  || (spec.closed_to_suspended && slot.suspended.load(Ordering::Relaxed)))
            {
               any = true;
               continue;
            }
            let slot_busy = slot.permits_for(spec.is_search).available_permits() == 0
               || (caller != Caller::Queued && slot.wanted.load(Ordering::Relaxed) > 0);
            if slot_busy && (!best.is_empty() || !fallback.is_empty()) {
               continue;
            }
            // A search goes to the lowest turn, so an account whose turn is
            // above all those kept so far cannot be chosen, and its limits
            // are not read. Every account of the pool is looked at for a
            // search, and in a large pool this is nearly all of them.
            if spec.is_search
               && best.len() >= top_k
               && slot.search_turn.load(Ordering::Relaxed) > best[top_k - 1].turn
            {
               continue;
            }

            let lim = if caller == Caller::Hedge {
               let Some(guard) = slot.try_read_limits() else {
                  continue;
               };
               guard
            } else {
               slot.read_limits()
            };
            if lim.rejected {
               continue;
            }
            // Only the background audit may try unchecked search accounts, and
            // public searches never see search-pass accounts.
            if spec.is_search
               && (!search_scope.matches_flags(lim.search_only, lim.search_pass_only)
                  || !lim.verified_op(spec.op_name))
            {
               continue;
            }
            // A search account is not a candidate for anything else, and public
            // view calls never see dedicated view-pass accounts.
            if !spec.is_search
               && !spec.self_service
               && !search_scope.matches_view_flags(lim.search_only, lim.view_pass_only)
            {
               continue;
            }
            any = true;
            let is_view_clean_op =
               !spec.is_search && !spec.self_service && spec.closed_to_suspended;
            if spec.is_search && lim.search_paced_at(now, &pacing) {
               continue;
            }
            if is_view_clean_op && lim.view_paced_at(now, &view_pacing) {
               continue;
            }
            let headroom = lim.headroom_at_classified(
               spec.api,
               spec.window,
               spec.op_name,
               spec.is_search,
               spec.self_service,
               spec.profile_op,
               spec.closed_to_suspended,
               now,
            );
            if headroom == Headroom::Blocked {
               continue;
            }
            if slot_busy {
               busy = true;
               if let Some(out) = busy_out.as_deref_mut()
                  && out.len() < WAIT_ON_ACCOUNTS
               {
                  out.push(index);
               }
               continue;
            }

            probed += 1;
            let slow_exit = slot.slow_exit.load(Ordering::Relaxed);
            let slot_idle = if spec.is_search {
               slot.search_permit.available_permits() == 1
            } else {
               slot.permits.available_permits() == slot.max_concurrency
            };
            let spread_lru = spec.is_search || (is_view_clean_op && view_pacing.active());
            let order = if prefer_warm {
               Order::Warm
            } else if spec.is_search {
               Order::Rotation
            } else if spread_lru {
               Order::Spread
            } else {
               Order::Headroom
            };
            let turn = if spec.is_search { lim.search_turn } else { 0 };
            // For open view endpoints that suspended accounts can still serve
            // (`UserResultByIdQuery`, `ProfileSpotlightsQuery`, `MediaTimelineV2`,
            // `Retweeters`, `SidebarUserRecommendations`, etc.), strictly prefer
            // suspended accounts so clean non-suspended accounts are never wasted.
            let prefer_suspended =
               !spec.is_search && !spec.self_service && !spec.closed_to_suspended;
            let suspended_tier = prefer_suspended && lim.suspended;
            match headroom {
               Headroom::Blocked => {},
               Headroom::Safe(remaining) => {
                  let remaining = if slow_exit {
                     remaining / SLOW_EXIT_DISCOUNT
                  } else {
                     remaining
                  };
                  let last_active = slot.last_active.load(Ordering::Relaxed);
                  let warm =
                     last_active > 0 && now_u64.saturating_sub(last_active) < WARM_CONNECTION_SECS;
                  // Skip `verified_op` (a HashMap probe) whenever even a
                  // verified copy of this slot cannot beat the worst entry
                  // already in `best`.
                  let optimistic = Candidate {
                     index,
                     remaining,
                     verified: true,
                     warm,
                     slow_exit,
                     idle: slot_idle,
                     suspended: suspended_tier,
                     last_active,
                     turn,
                  };
                  if best.len() < top_k || better_candidate(optimistic, best[top_k - 1], order) {
                     let verified = spec.is_search || lim.verified_op(spec.op_name);
                     let candidate = Candidate {
                        index,
                        remaining,
                        verified,
                        warm,
                        slow_exit,
                        idle: slot_idle,
                        suspended: suspended_tier,
                        last_active,
                        turn,
                     };
                     if best.len() < top_k || better_candidate(candidate, best[top_k - 1], order) {
                        insert_best(&mut best, candidate, order, top_k);
                     }
                  }
               },
               Headroom::Unknown if spread_lru || suspended_tier => {
                  // A verified search account, paced clean view account, or
                  // suspended account on an open endpoint whose 15-minute
                  // window has reset or has not been observed yet has a full
                  // window ready. Rank it in `best` so suspended accounts
                  // immediately absorb open-endpoint load without touching clean
                  // accounts, and paced/search pools spread evenly.
                  let raw_remaining = lim
                     .apis
                     .get(spec.window)
                     .filter(|rate| rate.limit > 0)
                     .map_or_else(|| spec.full_window(), |rate| rate.limit);
                  let remaining = if slow_exit {
                     raw_remaining / SLOW_EXIT_DISCOUNT
                  } else {
                     raw_remaining
                  };
                  let last_active = slot.last_active.load(Ordering::Relaxed);
                  let warm =
                     last_active > 0 && now_u64.saturating_sub(last_active) < WARM_CONNECTION_SECS;
                  let candidate = Candidate {
                     index,
                     remaining,
                     verified: true,
                     warm,
                     slow_exit,
                     idle: slot_idle,
                     suspended: suspended_tier,
                     last_active,
                     turn,
                  };
                  if best.len() < top_k || better_candidate(candidate, best[top_k - 1], order) {
                     insert_best(&mut best, candidate, order, top_k);
                  }
               },
               Headroom::Unknown => {
                  let verified = lim.verified_op(spec.op_name);
                  let last_active = slot.last_active.load(Ordering::Relaxed);
                  let warm =
                     last_active > 0 && now_u64.saturating_sub(last_active) < WARM_CONNECTION_SECS;
                  // Suspended before clean (on open endpoints), verified before
                  // unverified, then a quick exit, then a warm connection.
                  let rank = (u8::from(prefer_suspended && !lim.suspended) << 3)
                     | (u8::from(!verified) << 2)
                     | (u8::from(slow_exit) << 1)
                     | u8::from(!warm);
                  if fallback.len() < SCAN_TOP_K || rank < fallback[SCAN_TOP_K - 1].0 {
                     insert_fallback(&mut fallback, rank, index);
                  }
               },
            }

            // A search is never stopped short: the account whose turn it is
            // may be the last one the pass comes to.
            if allow_early_stop && !spec.is_search && probed >= SCAN_PROBES && can_stop_early(&best)
            {
               break;
            }
         }

         if best.is_empty() && fallback.is_empty() {
            return Err(if !any {
               Miss::Nobody
            } else if busy {
               Miss::Busy
            } else {
               Miss::Spent
            });
         }

         for (index, turn) in best
            .iter()
            .map(|chosen| (chosen.index, chosen.turn))
            .chain(fallback.iter().map(|&(_, index)| (index, 0)))
         {
            let slot = &sessions[index];
            let spec = match slot.credentials.kind {
               SessionKind::Cookie => cookie_spec,
               SessionKind::OAuth => oauth_spec,
            };
            if caller != Caller::Queued && slot.wanted.load(Ordering::Acquire) > 0 {
               busy = true;
               if let Some(out) = busy_out.as_deref_mut()
                  && out.len() < WAIT_ON_ACCOUNTS
                  && !out.contains(&index)
               {
                  out.push(index);
               }
               continue;
            }
            let Ok(permit) = Arc::clone(slot.permits_for(spec.is_search)).try_acquire_owned()
            else {
               busy = true;
               if let Some(out) = busy_out.as_deref_mut()
                  && out.len() < WAIT_ON_ACCOUNTS
                  && !out.contains(&index)
               {
                  out.push(index);
               }
               continue;
            };
            if caller != Caller::Queued && slot.wanted.load(Ordering::Acquire) > 0 {
               drop(permit);
               slot.freed.notify_one();
               busy = true;
               if let Some(out) = busy_out.as_deref_mut()
                  && out.len() < WAIT_ON_ACCOUNTS
                  && !out.contains(&index)
               {
                  out.push(index);
               }
               continue;
            }
            let claim = |lim: &mut SessionLimits| {
               if spec.is_search
                  && (!search_scope.matches_flags(lim.search_only, lim.search_pass_only)
                     || !lim.verified_op(spec.op_name))
               {
                  return Spend::Denied;
               }
               if !spec.is_search
                  && !spec.self_service
                  && !search_scope.matches_view_flags(lim.search_only, lim.view_pass_only)
               {
                  return Spend::Denied;
               }
               // A search account is taken at the turn it was ranked by. One
               // handed a search since then has had its turn, and the next
               // in the rotation is asked instead.
               if spec.is_search && lim.search_turn != turn {
                  return Spend::Denied;
               }
               let next_turn = if spec.is_search {
                  self.next_search_turn()
               } else {
                  0
               };
               lim.try_spend_with_pacing(spec.api, &pacing, &view_pacing, next_turn, now)
            };
            let spent = if caller == Caller::Hedge {
               let Some(spent) = slot.try_write_limits(claim) else {
                  drop(permit);
                  slot.freed.notify_one();
                  continue;
               };
               spent
            } else {
               slot.write_limits(claim)
            };
            if spent == Spend::Denied {
               drop(permit);
               slot.freed.notify_one();
               continue;
            }
            let is_view_clean_op =
               !spec.is_search && !spec.self_service && spec.closed_to_suspended;
            if spec.is_search {
               slot.last_active.store(now_u64, Ordering::Relaxed);
               // Saved with or without pacing: the turn it has just taken is
               // where a restart picks the rotation up.
               self.mark_dirty(slot.credentials.id);
            } else if is_view_clean_op && view_pacing.active() {
               slot.last_active.store(now_u64, Ordering::Relaxed);
               self.mark_dirty(slot.credentials.id);
            }
            if let Some(limits) = &edge_limits {
               limits.sent(usize::from(slot.exit.load(Ordering::Relaxed)), now_ms);
            }
            let prior_searches = if spec.is_search {
               slot.search_total_count.load(Ordering::Relaxed).saturating_sub(1)
            } else {
               0
            };
            return Ok(Self::lease(slot, permit, spent == Spend::Metered, prior_searches));
         }

         if attempt + 1 == max_attempts {
            return Err(if !any {
               Miss::Nobody
            } else if busy {
               Miss::Busy
            } else {
               Miss::Spent
            });
         }
      }

      Err(Miss::Busy)
   }

   fn lease(
      slot: &SessionSlot,
      permit: OwnedSemaphorePermit,
      metered: bool,
      prior_searches: u64,
   ) -> SessionLease {
      SessionLease {
         credentials: Arc::clone(&slot.credentials),
         permit: Some(permit),
         metered: AtomicBool::new(metered),
         prior_searches,
         used_residential: AtomicBool::new(false),
         freed: Arc::clone(&slot.freed),
      }
   }

   /// How many sessions can still call `api`.
   pub(crate) async fn available_for(&self, api: &str) -> usize {
      let spec = ApiSpec::new(api);
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self
         .slots()
         .iter()
         .filter(|slot| {
            !slot.rejected.load(Ordering::Relaxed)
               && !slot.unavailable.load(Ordering::Relaxed)
               && (spec.self_service || slot.search_only.load(Ordering::Relaxed) == spec.is_search)
               && Self::serves_visitor_slot(&slot.read_limits(), spec, now)
         })
         .count()
   }

   /// Where each search pool stands for `SearchTimeline`: the accounts the
   /// search budget ceiling counts, the ones sitting something out, and the
   /// ones still waiting to be verified.
   ///
   /// `ready` is decided exactly as [`Self::available_for`] decides it for
   /// the name `SearchTimeline`, so across both pools the two always agree.
   pub fn search_capacity(&self) -> SearchCapacity {
      // The bare operation name, as the dashboard's ceiling asks for it.
      // Rests and windows are kept under the full endpoint, so neither takes
      // an account out of `ready`.
      let spec = ApiSpec::new("SearchTimeline");
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let clock = u64::try_from(now).unwrap_or(0);
      let mut capacity = SearchCapacity::default();
      for slot in self.slots().iter() {
         if slot.rejected.load(Ordering::Relaxed)
            || slot.unavailable.load(Ordering::Relaxed)
            || !slot.search_only.load(Ordering::Relaxed)
         {
            continue;
         }
         let lim = slot.read_limits();
         let pool = if lim.search_pass_only {
            &mut capacity.pass
         } else {
            &mut capacity.public
         };
         if Self::serves_visitor_slot(&lim, spec, now) {
            pool.ready += 1;
         } else if lim.suspended || lim.search_banned {
            // Nothing brings these back but an operator.
         } else if lim.verified_op(spec.op_name) {
            pool.recovering += 1;
         } else if slot.credentials.search_checked() {
            // The search check verifies these accounts only. One it has
            // not verified in the grace is not counted on any longer.
            let since = slot.unverified_since.load(Ordering::Relaxed);
            if clock.saturating_sub(since) <= SEARCH_VERIFY_GRACE_SECS || since == 0 {
               pool.unverified += 1;
            } else {
               pool.overdue += 1;
            }
         }
      }
      capacity
   }

   /// Return a local spend when the call failed before X counted it.
   pub(crate) async fn refund_if_metered(&self, session: &SessionLease, api: &str) {
      if !session.metered.swap(false, Ordering::Relaxed) {
         return;
      }
      if let Some(slot) = self.slot(session.id) {
         slot.write_limits(|lim| lim.refund_spend(api));
         self.mark_dirty(session.id);
      }
   }

   /// The call reached X, so the local spend stands.
   pub(crate) fn disarm_meter(&self, session: &SessionLease) {
      session.metered.store(false, Ordering::Relaxed);
   }

   /// Update rate limit info for a session.
   ///
   /// A successful response with valid rate-limit headers proves the session
   /// is working, so clear the global `limited` flag if it has expired.
   pub async fn update_session_limit(
      &self,
      session_id: i64,
      api: &str,
      limit: i32,
      remaining: i32,
      reset: i64,
   ) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      slot
         .last_active
         .store(u64::try_from(now).unwrap_or(0), Ordering::Relaxed);
      slot.write_limits(|lim| {
         // Rate-limit headers also arrive on HTTP 200/403 code-326 responses,
         // so seeing a window header must never clear `lim.rejected`; only an
         // explicit operator `reinstate` lifts a credentials rejection.
         // The session responded, so clear its expired global limit
         if lim.limited && !lim.is_limited(api) {
            lim.limited = false;
         }
         // A local spend already lowered `remaining`. A late header must not
         // raise it back over calls that are still in flight, and a 429 mark
         // of zero stays zero until its reset. For a `POST` on the shared
         // window those calls are every query's on it, and so is the mark.
         let remaining = if let Some(existing) = lim.window(api) {
            if existing.reset > now && existing.remaining == 0 {
               0
            } else if existing.reset == reset && reset > now {
               remaining.min(existing.remaining)
            } else {
               remaining
            }
         } else {
            remaining
         };
         lim.update_limit(api, limit, remaining, reset);
      });

      if remaining <= 0 && reset > now {
         self.persist_soon(session_id);
      } else {
         self.mark_dirty(session_id);
      }
   }

   /// Mark one API as rate limited for a session, leaving its other endpoints
   /// usable. Each endpoint has its own budget, so a 429 on one says nothing
   /// about the rest. The `POST`s X counts in one shared window are the
   /// exception: that window is marked, for all of them.
   pub async fn mark_endpoint_limited(&self, session_id: i64, api: &str) {
      self.record_restriction(
         session_id,
         crate::stats::Restriction::RateLimited,
         api,
         "Upstream rate-limit budget reached; other endpoints remain independent",
      );
      let Some(slot) = self.slot(session_id) else {
         self.persist_soon(session_id);
         return;
      };
      let damage = slot.write_limits(|lim| lim.note_rate_limit(api));
      match damage {
         crate::types::Damage::Search => {
            tracing::info!(
               session_id,
               session_user = %slot.credentials.username,
               "account hit a search limit; leaving it out of search"
            )
         },
         crate::types::Damage::Profile => {
            tracing::info!(
               session_id,
               session_user = %slot.credentials.username,
               "account hit a second profile limit; leaving it out of profile pages"
            )
         },
         crate::types::Damage::Window => {},
      }
      self.persist_soon(session_id);
   }

   /// X refused this account `api` with a bare 429: no window, no body. Most
   /// clear within a couple of minutes, so it sits out only that long, twice
   /// as long each time X refuses it again with no answer in between, up to
   /// the longest rest set for the pool, with no strike and its real window
   /// untouched. Returns the rest in seconds.
   ///
   /// An account refused often enough in a row is moved to the other kind
   /// of work, where the settings say so ([`Self::move_refused`]).
   ///
   /// The rest is saved with the account's limits. A restart that forgot it
   /// handed every resting account a call in its first seconds, to be
   /// refused again, and started all of them resting in step.
   pub async fn rest_endpoint(&self, session_id: i64, api: &str) -> Option<i64> {
      self.queue.note_rest(api);
      self.record_restriction(
         session_id,
         crate::stats::Restriction::RateLimited,
         api,
         "Temporary cooldown after an upstream 429 without a rate-limit window",
      );
      let slot = self.slot(session_id)?;
      let settings = self.refused_accounts();
      let refusal = slot.write_limits(|lim| lim.rest_up_to(api, settings.max_rest_secs()));
      self.persist_soon(session_id);
      let long = refusal.secs > RefusedAccountsConfig::X_WINDOW_SECS;
      let due_a_move = settings.moves_at(refusal.in_a_row);
      if !refusal.counted || !(long || due_a_move) {
         return Some(refusal.secs);
      }
      // A rest longer than X's own window, and a move, are for an account
      // X refuses while it answers the others like it. When it is refusing
      // most of them the query, the trouble is the query, or X: the account
      // rests no longer than X's window, as it always did, and stays.
      let (accounts, refused) = self.refused_share(&slot, api);
      let widely = refused.saturating_mul(2) >= accounts;
      let mut secs = refusal.secs;
      if long && widely {
         secs = RefusedAccountsConfig::X_WINDOW_SECS;
         slot.write_limits(|lim| lim.rest_no_longer(api, secs));
         self.persist_soon(session_id);
      }
      // A pool of a handful has no such share to read, and is not held
      // back from moving for it.
      if due_a_move && !(widely && accounts >= WIDE_REFUSAL_MIN_ACCOUNTS) {
         self
            .move_refused(&slot, api, refusal.in_a_row, &settings)
            .await;
      } else if due_a_move {
         tracing::debug!(
            session_id,
            operation = operation_name(api),
            accounts,
            refused,
            "X is refusing most accounts like this one the query; not moving it for that"
         );
      }
      Some(secs)
   }

   /// Leave this account out of `api` for `rest`, with nothing held against
   /// it: the rest does not grow with the next one, and it is moved nowhere
   /// for it.
   ///
   /// That is for a refusal that is not of the account. The edge answered its
   /// call with a rate-limit page, which says how long it refuses the visitor
   /// the query ([`exit_limits`]). Or X would not take a call from it as its
   /// Android app ([`super::android`]).
   pub(crate) fn sit_out(&self, session_id: i64, api: &str, rest: Duration) {
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      let secs = i64::try_from(rest.as_secs()).unwrap_or(i64::MAX);
      slot.write_limits(|lim| lim.rest_for(api, secs));
   }

   /// X answered this account `api`. Whatever it refused it before, it is
   /// not refusing it now: the count of refusals in a row is over, and the
   /// next one is the first again.
   pub(crate) fn note_answered(&self, session_id: i64, api: &str) {
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      // Nearly every answer is to an account with nothing held against it,
      // and that much is a read.
      if !slot.read_limits().has_refusals_to_end(api, now) {
         return;
      }
      if slot.write_limits(|lim| lim.end_refusals(api, now)) {
         self.mark_dirty(session_id);
      }
   }

   /// The pool an account is in, by the marks its limits carry.
   const fn pool_of(lim: &SessionLimits) -> AccountPool {
      if lim.search_pass_only {
         AccountPool::SearchPass
      } else if lim.search_only {
         AccountPool::Search
      } else if lim.view_pass_only {
         AccountPool::ViewPass
      } else {
         AccountPool::View
      }
   }

   /// A pool as an operator names it: the view pool's working accounts are
   /// `view-clean` everywhere they are shown.
   const fn pool_label(pool: AccountPool) -> &'static str {
      match pool {
         AccountPool::View => "view-clean",
         other => other.as_str(),
      }
   }

   /// Where the account with these limits goes for being refused `api`
   /// again and again, with the pool it leaves. `None` where it stays and
   /// rests:
   ///
   /// * moving is off, or off for its pool, and the view-pass pool is filled by
   ///   hand;
   /// * X has suspended it, and does not let a suspended account search;
   /// * it was moved less than the minimum stay ago;
   /// * the query is not the work it is kept for. A search account is moved for
   ///   search. A view account is moved for a query only a working account is
   ///   asked: X refuses suspended ones the others too, and there are thousands
   ///   of those to ask instead;
   /// * it is a view account X has already shown it will not serve search.
   fn refused_destination(
      lim: &SessionLimits,
      api: &str,
      settings: &RefusedAccountsConfig,
      now: i64,
   ) -> Option<(AccountPool, AccountPool)> {
      if lim.suspended || lim.rejected || lim.retired || lim.ct0_dead {
         return None;
      }
      if now.saturating_sub(lim.moved_at) < settings.min_stay_secs() {
         return None;
      }
      let from = Self::pool_of(lim);
      let to = settings.destination(from)?;
      let moves = if from.is_search() {
         operation_name(api) == "SearchTimeline"
      } else {
         closed_to_suspended(api)
            && !lim.demoted_from_search
            && !lim.refuses_at("SearchTimeline", now)
      };
      moves.then_some((from, to))
   }

   /// How many accounts in rotation are like this one, in its pool and
   /// suspended or not as it is, and how many of them sit `api` out now
   /// because X refused it to them. The account itself is among both when
   /// it has just been refused.
   ///
   /// What X does to one account is told from what it does to all of them
   /// by this share. On 2026-12-16, X refused `TweetDetail` to 541 of the
   /// 2,531 working view accounts every time they came back, and answered
   /// the rest; an hour in which it refuses a query to everyone would read
   /// the same for each account taken alone.
   fn refused_share(&self, like: &SessionSlot, api: &str) -> (usize, usize) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let pool = Self::pool_of(&like.read_limits());
      let suspended = like.suspended.load(Ordering::Relaxed);
      let (mut accounts, mut refused) = (0_usize, 0_usize);
      for slot in self.slots().iter() {
         if slot.rejected.load(Ordering::Relaxed)
            || slot.unavailable.load(Ordering::Relaxed)
            || slot.suspended.load(Ordering::Relaxed) != suspended
            || slot.search_only.load(Ordering::Relaxed) != pool.is_search()
         {
            continue;
         }
         let lim = slot.read_limits();
         if Self::pool_of(&lim) != pool {
            continue;
         }
         accounts += 1;
         refused += usize::from(lim.refused_at(api, now));
      }
      (accounts, refused)
   }

   /// Mark these limits as an account's that has just been moved to `to`,
   /// a search pool or the view pool. It begins the work it is given with
   /// nothing held against it there, and in a search pool it is unverified:
   /// seen searching once, long ago, is not taken on trust.
   fn settle_in(lim: &mut SessionLimits, to: AccountPool, now: i64) {
      let search = to.is_search();
      lim.search_only = search;
      lim.search_pass_only = to == AccountPool::SearchPass;
      lim.view_pass_only = false;
      lim.demoted_from_search = false;
      lim.demoted_from_search_pass = false;
      if search {
         lim.refused_ops.remove("SearchTimeline");
         lim.verified_ops.remove("SearchTimeline");
         lim.search_404_at = None;
         lim.search_next_at = 0;
      } else {
         lim.view_next_at = 0;
      }
      lim.forget_rests_for(search);
      lim.moved_at = now;
   }

   /// X has refused this account `api` often enough in a row for the
   /// settings to move it: a working view account to search, a search
   /// account to the views. Returns whether it was moved.
   ///
   /// It arrives as a new account does. Nothing is held against it for the
   /// work it is given, and in a search pool it has to show the search
   /// check a result before a visitor's search is handed to it. The check
   /// is told of it as it arrives ([`Self::search_arrivals`]).
   async fn move_refused(
      &self,
      slot: &Arc<SessionSlot>,
      api: &str,
      in_a_row: u32,
      settings: &RefusedAccountsConfig,
   ) -> bool {
      let id = slot.credentials.id;
      if slot.credentials.kind != SessionKind::Cookie {
         return false;
      }
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let Some((from, to)) = Self::refused_destination(&slot.read_limits(), api, settings, now)
      else {
         return false;
      };
      if !self.moves.take(now, settings.max_per_hour) {
         return false;
      }
      // The store is what a restart reads, so it is written first: an
      // account it could not be written for stays, and is tried again at
      // its next refusal.
      self.writes.cancel_demotion(id);
      if let Some(store) = &self.account_store
         && let Err(err) = store.set_pool(id, to).await
      {
         self.moves.give_back(now);
         tracing::warn!(
            session_id = id,
            to = Self::pool_label(to),
            "could not move an account X keeps refusing to the other pool: {err}"
         );
         return false;
      }
      let moved = slot.write_limits(|lim| {
         // An operator, or a verdict from X, can have moved or marked it
         // while the store was written.
         let still = Self::refused_destination(lim, api, settings, now) == Some((from, to));
         if still {
            Self::settle_in(lim, to, now);
         }
         still
      });
      if !moved {
         self.moves.give_back(now);
         let stays = Self::pool_of(&slot.read_limits());
         if let Some(store) = &self.account_store
            && let Err(err) = store.set_pool(id, stays).await
         {
            tracing::warn!(
               session_id = id,
               "could not restore the pool assignment: {err}"
            );
         }
         return false;
      }
      self.note_moved(slot, api, in_a_row, (from, to));
      true
   }

   /// An account was moved for being refused `api`: counted, saved, and
   /// said, in the log and in the account's record of what happened to it.
   fn note_moved(
      &self,
      slot: &SessionSlot,
      api: &str,
      in_a_row: u32,
      (from, to): (AccountPool, AccountPool),
   ) {
      let id = slot.credentials.id;
      if to.is_search() {
         // What its searches did when it was last a search account says
         // nothing of them now.
         slot.has_search_failures.store(false, Ordering::Release);
         *slot
            .search_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SearchFailureState::default();
         slot.search_empty_streak.store(0, Ordering::Relaxed);
         self.moves.to_search.fetch_add(1, Ordering::Relaxed);
         // No visitor's search reaches it until the search check has asked
         // it for one.
         self.moves.arrived_in_search(id);
      } else {
         self.moves.to_view.fetch_add(1, Ordering::Relaxed);
      }
      self.persist_soon(id);
      let name = operation_name(api);
      let (from, to) = (Self::pool_label(from), Self::pool_label(to));
      self.record_restriction(
         id,
         crate::stats::Restriction::Moved,
         api,
         &format!("X refused it {name} {in_a_row} times in a row; moved from {from} to {to}"),
      );
      tracing::info!(
         session_id = id,
         session_user = %slot.credentials.username,
         operation = name,
         in_a_row,
         from,
         to,
         "moved an account X keeps refusing to the other pool"
      );
   }

   /// The accounts the pool has moved into a search pool since this was last
   /// asked, oldest first. Waits until there is one.
   ///
   /// Such an account is unverified, and counted out of its pool until the
   /// search check has asked it for a search. The check scans half an hour
   /// apart, and nothing else told it of these: an operator's move and an
   /// import each wake it, and the pool's own move did not. This is how it
   /// hears of one as it is made.
   ///
   /// Each account is named once. One the check cannot settle then is left
   /// to its scan, as any other unverified account is.
   pub(super) async fn search_arrivals(&self) -> Vec<i64> {
      loop {
         // Taken and returned with nothing awaited between, so a caller that
         // stops waiting never drops an account it was not handed.
         let arrived = self.moves.take_arrived();
         if !arrived.is_empty() {
            return arrived;
         }
         self.moves.arrival.notified().await;
      }
   }

   /// Where the accounts X is refusing stand, pool by pool, and what has
   /// been moved, for the page the rests and moves are set on.
   #[must_use]
   pub fn refused_census(&self) -> RefusedCensus {
      let settings = self.refused_accounts();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let mut pools = [
         "view-clean",
         "suspended",
         "view-pass",
         "search-pass",
         "search",
      ]
      .map(|pool| {
         RefusedPool {
            pool,
            ..RefusedPool::default()
         }
      });
      for slot in self.slots().iter() {
         if slot.rejected.load(Ordering::Relaxed) || slot.unavailable.load(Ordering::Relaxed) {
            continue;
         }
         let (row, refused) = {
            let lim = slot.read_limits();
            let row = match Self::pool_of(&lim) {
               AccountPool::View if lim.suspended => 1,
               AccountPool::View => 0,
               AccountPool::ViewPass => 2,
               AccountPool::SearchPass => 3,
               AccountPool::Search => 4,
               AccountPool::Reserve
               | AccountPool::Selling
               | AccountPool::SellingSuspended
               | AccountPool::Sold => 0,
            };
            // What it is refused of the work it is kept for. An account
            // moved here still carries what the other kind of work
            // refused it.
            (row, lim.most_refused_at(now, lim.search_only))
         };
         let row = &mut pools[row];
         row.accounts += 1;
         if let Some(in_a_row) = refused {
            row.resting += 1;
            row.often += usize::from(in_a_row >= settings.move_after);
         }
      }
      RefusedCensus {
         pools:           pools.to_vec(),
         moved_to_search: self.moves.to_search.load(Ordering::Relaxed),
         moved_to_view:   self.moves.to_view.load(Ordering::Relaxed),
         moved_this_hour: self.moves.in_last_hour(now),
      }
   }

   /// Record that a session got results for `api`, which moves it ahead of
   /// unchecked accounts for that call.
   pub async fn mark_verified(&self, session_id: i64, api: &str) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      slot
         .last_active
         .store(u64::try_from(now).unwrap_or(0), Ordering::Relaxed);
      if slot.read_limits().verified(api) {
         return;
      }
      let verified = slot.write_limits(|lim| {
         if operation_name(api) == "SearchTimeline" && lim.refuses(api) {
            // A response from a lease issued before quarantine cannot undo it.
            return false;
         }
         lim.verify(api);
         if operation_name(api) == "SearchTimeline" {
            lim.reserve_for_search();
         }
         true
      });
      if verified {
         self.mark_dirty(session_id);
      }
   }

   /// Whether an account was imported with its signup, by the register tool.
   pub(super) fn is_registered(&self, session_id: i64) -> bool {
      self
         .slot(session_id)
         .is_some_and(|slot| slot.credentials.signup.is_some())
   }

   /// Cookie accounts, and ones created as the Android app, that still need a
   /// successful search for visitor admission.
   pub(crate) async fn search_audit_ids(&self, api: &str) -> Vec<i64> {
      let spec = ApiSpec::new(api);
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self
         .slots()
         .iter()
         .filter(|slot| {
            slot.credentials.search_checked()
               && !slot.rejected.load(Ordering::Relaxed)
               && !slot.unavailable.load(Ordering::Relaxed)
               && (spec.self_service || slot.search_only.load(Ordering::Relaxed) == spec.is_search)
         })
         .filter(|slot| {
            let lim = slot.read_limits();
            Self::serves_slot(&lim, spec, now) && !lim.verified_op(spec.op_name)
         })
         .map(|slot| slot.credentials.id)
         .collect()
   }

   /// Cookie sessions reserved for search that have not yet returned a result
   /// or been refused.
   #[cfg(test)]
   pub async fn unchecked_for(&self, api: &str) -> Vec<i64> {
      self
         .slots()
         .iter()
         .filter(|slot| slot.credentials.kind == SessionKind::Cookie)
         .filter(|slot| {
            let lim = slot.read_limits();
            !lim.rejected && lim.unchecked(api)
         })
         .map(|slot| slot.credentials.id)
         .collect()
   }

   /// Leave a session out of one operation X answers it nothing for. A search
   /// refusal rests the account for three minutes: an empty page is also what
   /// a query with no matches and an age-gated or filtered account produce,
   /// so it is not a ban. The account stays in the search pool so it is not
   /// mixed back into profile reads. Other refusals expire after a day.
   pub async fn mark_refused(&self, session_id: i64, api: &str) {
      let search = api.ends_with("SearchTimeline");
      self.record_restriction(
         session_id,
         if search {
            crate::stats::Restriction::SearchRested
         } else {
            crate::stats::Restriction::OperationRefused
         },
         api,
         if search {
            "Search returned no usable result; temporary cooldown"
         } else {
            "Upstream refused this operation; temporary cooldown"
         },
      );
      let slot = self.slot(session_id);
      if let Some(slot) = &slot {
         slot.write_limits(|lim| lim.refuse(api));
      }
      if api.ends_with("SearchTimeline") {
         let username = slot
            .as_ref()
            .map(|slot| slot.credentials.username.as_str())
            .unwrap_or_default();
         // Rested, not banned. An empty page is also a query with no matches,
         // and a count of those banned accounts that still search. Only the
         // settings probe, which a suspended account refuses, takes it out.
         tracing::debug!(
            session_id,
            session_user = %username,
            "account answered no search while another did; resting it"
         );
         log_events::note(Event::SearchRested);
      }
      self.persist_soon(session_id);
   }

   /// Record that X refused a call for this account, with what that refusal
   /// actually tells us.
   ///
   /// * **`SuspensionProbe::Data`** — a real call the pool handed out. X said
   ///   this account may not act, on the path the caller asked for. That is a
   ///   verdict about the account: it cannot search.
   /// * **`SuspensionProbe::Settings`** — the `account/settings` write. X
   ///   answers this one with 403 code 64 for accounts that search perfectly
   ///   well: the settings endpoint is gated separately, and 10 out of 10
   ///   accounts flagged this way answered a real `SearchTimeline` call with
   ///   200 and posts. So this probe proves only that the *settings write* is
   ///   refused. It is paced and the account keeps its pool.
   /// * **`SuspensionProbe::Communities`** — a community call. X refuses those
   ///   to every suspended account and goes on showing the same account
   ///   profiles. The account is marked suspended like any other, which also
   ///   keeps it off community calls from then on, but this refusal is never
   ///   the view attempt that retires it: an account refused a community still
   ///   reads profiles, and two community calls in flight on one account would
   ///   otherwise retire it.
   /// * **`SuspensionProbe::Lists`** — a list call, handled as a community call
   ///   is. The mark keeps the account off lists from then on, and the refusal
   ///   never retires it.
   ///
   /// `restriction` is recorded in the census, or `None` when the caller
   /// already recorded it from the response it read.
   pub(super) async fn note_suspended(
      &self,
      session_id: i64,
      probe: SuspensionProbe,
      restriction: Option<crate::stats::Restriction>,
      evidence: &'static str,
   ) {
      let is_phone = self
         .slot(session_id)
         .is_some_and(|slot| slot.credentials.signup.is_some());
      if probe == SuspensionProbe::Settings && !is_phone {
         // The settings write was refused for a cookie session. Nothing about
         // search is known, so the account is paced — never benched, never
         // moved. A view account already banned from search (or refused
         // settings before) backs off aggressively instead of repeating
         // thousands of rejected POSTs every 24 hours across shared proxy exits.
         let retry_after = self
            .slot(session_id)
            .map(|slot| {
               let lim = slot.read_limits();
               if lim.search_banned && !lim.search_only {
                  Duration::MAX
               } else if lim.filters_failed {
                  crate::api::filters::REPEAT_REFUSAL_MEMORY
               } else {
                  crate::api::filters::REFUSAL_MEMORY
               }
            })
            .unwrap_or(crate::api::filters::REFUSAL_MEMORY);
         self
            .mark_filters_failed(session_id, evidence, retry_after)
            .await;
         return;
      }
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      let Some((retire, in_search)) = slot.write_limits(|lim| {
         if lim.retired {
            return None;
         }
         let already_suspended = lim.suspended;
         let in_search = lim.search_only;
         let was_search_pass = lim.search_pass_only;
         // A view account refused on a real call has nothing left: it cannot
         // search, and the pool kept for it does not work either. Settings,
         // community, list, and suspended-search-gate refusals never retire it:
         // a read-only suspended account is refused those and still reads
         // profiles and posts.
         let retire = probe == SuspensionProbe::Data && already_suspended && !in_search;
         if retire {
            lim.retired = true;
         }
         if in_search {
            lim.demoted_from_search = true;
            if was_search_pass {
               lim.demoted_from_search_pass = true;
            }
         }
         lim.suspended = true;
         lim.search_banned = true;
         lim.search_only = false;
         lim.search_pass_only = false;
         // The settings write is never spent on this account again: the refusal
         // it would report is the one that was just recorded.
         lim.filters_failed = true;
         lim.filters_retry_at = i64::MAX;
         lim.refuse("SearchTimeline");
         Some((retire, in_search))
      }) else {
         return;
      };
      if probe == SuspensionProbe::SearchGate {
         slot.has_search_failures.store(false, Ordering::Release);
         *slot
            .search_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SearchFailureState::default();
      }
      self.persist_soon(session_id);
      if let Some(restriction) = restriction {
         self.record_restriction(session_id, restriction, "account", evidence);
      }
      if retire {
         tracing::info!(
            session_id,
            "the view pool was refused too; retiring the account for good"
         );
         return;
      }
      if !in_search {
         // Already in the view pool: it is where it needs to be, and it stays
         // available for profile reads.
         return;
      }
      // A search account may still read profiles, so keep it for that.
      self.move_to_view_pool(session_id, evidence).await;
   }

   /// Clear a suspension verdict a probe has just contradicted.
   ///
   /// Only ever called from an operator's manual probe: the pool itself never
   /// re-asks, because re-asking across thousands of accounts is what starved
   /// search. When X answers for an account it had refused, the stored verdict
   /// was wrong and the account goes back to the pool its import named.
   ///
   /// Returns whether there was anything to clear. An account with no verdict
   /// against it, already in the pool it belongs to, is left alone and `false`
   /// comes back, so the caller can say "nothing to do" instead of "cleared".
   pub async fn reinstate(&self, session_id: i64) -> bool {
      let Some(slot) = self.slot(session_id) else {
         return false;
      };
      let store_pool = match &self.account_store {
         Some(store) => store.origin_pool(session_id).await,
         None => AccountPool::View,
      };
      let Some(target_pool) = slot.write_limits(|lim| {
         let target_pool = if store_pool == AccountPool::SearchPass
            || lim.search_pass_only
            || lim.demoted_from_search_pass
         {
            AccountPool::SearchPass
         } else if store_pool == AccountPool::Search || lim.demoted_from_search || lim.search_only {
            AccountPool::Search
         } else {
            AccountPool::View
         };
         let want_search = target_pool.is_search();
         let want_search_pass = target_pool == AccountPool::SearchPass;
         let anything_to_clear = lim.suspended
            || lim.retired
            || lim.rejected
            || lim.ct0_dead
            || lim.search_banned
            || lim.profile_banned
            || lim.profile_strikes > 0
            || lim.limited
            || lim.demoted_from_search
            || lim.demoted_from_search_pass
            || lim.search_only != want_search
            || lim.search_pass_only != want_search_pass
            || lim.filters_failed
            || lim.search_404_at.is_some()
            || !lim.refused_ops.is_empty();
         if !anything_to_clear {
            return None;
         }
         lim.suspended = false;
         lim.retired = false;
         lim.rejected = false;
         lim.ct0_dead = false;
         lim.search_banned = false;
         lim.profile_banned = false;
         lim.profile_strikes = 0;
         lim.limited = false;
         lim.limited_at = 0;
         lim.demoted_from_search = false;
         lim.demoted_from_search_pass = false;
         lim.search_only = want_search;
         lim.search_pass_only = want_search_pass;
         lim.filters_failed = false;
         lim.filters_retry_at = 0;
         lim.refused_ops.clear();
         lim.search_404_at = None;
         lim.resting.clear();
         lim.search_next_at = 0;
         Some(target_pool)
      }) else {
         return false;
      };
      slot.has_search_failures.store(false, Ordering::Release);
      *slot
         .search_failures
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner) = SearchFailureState::default();
      self.persist_soon(session_id);
      if target_pool.is_search() {
         self.writes.cancel_demotion(session_id);
      }
      // The store is what a restart reads, so it has to agree with the slot.
      if let Some(store) = &self.account_store
         && target_pool.is_search()
      {
         if let Err(err) = store.set_pool(session_id, target_pool).await {
            tracing::warn!(session_id, "could not restore the pool assignment: {err}");
         }
      }
      self.record_restriction(
         session_id,
         crate::stats::Restriction::Reinstated,
         "probe",
         "Manual probe found the account alive; verdict cleared",
      );
      tracing::info!(
         session_id,
         pool = target_pool.as_str(),
         "account reinstated by probe"
      );
      true
   }

   /// Leave search for the view pool without any suspension semantics.
   ///
   /// X served this account no search that another account could get, which is
   /// not a statement about the account itself: it may be a query with no
   /// matches, an age gate, or a filter. The account keeps working for profile
   /// reads and stops being tried for search.
   pub(super) async fn demote_to_view(
      &self,
      session_id: i64,
      restriction: Option<crate::stats::Restriction>,
      evidence: &'static str,
   ) {
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      let in_search = slot.write_limits(|lim| {
         let in_search = lim.search_only;
         let was_search_pass = lim.search_pass_only;
         if in_search {
            lim.demoted_from_search = true;
            if was_search_pass {
               lim.demoted_from_search_pass = true;
            }
         }
         lim.search_banned = true;
         lim.search_only = false;
         lim.search_pass_only = false;
         lim.refuse("SearchTimeline");
         in_search
      });
      self.persist_soon(session_id);
      if let Some(restriction) = restriction {
         self.record_restriction(session_id, restriction, "SearchTimeline", evidence);
      }
      if in_search {
         self.move_to_view_pool(session_id, evidence).await;
      }
   }

   /// Remove accounts from the live operational roster (used when an operator
   /// moves accounts into `reserve` or `selling`).
   pub fn remove_sessions(&self, ids: &[i64]) -> usize {
      if ids.is_empty() {
         return 0;
      }
      let drop_set: HashSet<i64> = ids.iter().copied().collect();
      let mut roster_guard = self
         .sessions
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let mut kept = Vec::with_capacity(roster_guard.slots.len());
      let mut by_id = HashMap::with_capacity(roster_guard.slots.len());
      let mut removed = 0_usize;
      for slot in roster_guard.slots.iter() {
         let id = slot.credentials.id;
         if drop_set.contains(&id) {
            slot.unavailable.store(true, Ordering::Relaxed);
            removed += 1;
            continue;
         }
         by_id.insert(id, kept.len());
         kept.push(Arc::clone(slot));
      }
      if removed > 0 {
         *roster_guard = Arc::new(SessionRoster {
            slots: kept.into(),
            by_id,
         });
      }
      removed
   }

   /// Operator override moving a loaded account into `search`, `search-pass`,
   /// `view`, `view-pass`, `reserve`, or `selling`.
   pub async fn set_account_pool(
      &self,
      session_id: i64,
      pool: AccountPool,
   ) -> crate::error::Result<bool> {
      let slot = self.slot(session_id);
      if slot.is_none() {
         if let Some(store) = &self.account_store {
            if !store.identities(&[session_id]).await?.contains_key(&session_id) {
               return Err(crate::error::Error::NotFound(format!(
                  "Account {session_id} is not loaded"
               )));
            }
            store.set_pool(session_id, pool).await?;
            return Ok(true);
         }
         return Err(crate::error::Error::NotFound(format!(
            "Account {session_id} is not loaded"
         )));
      }
      let slot = slot.expect("checked");
      self.writes.cancel_demotion(session_id);
      if let Some(store) = &self.account_store {
         store.set_pool(session_id, pool).await?;
      }
      if !pool.is_operational() {
         self.remove_sessions(&[session_id]);
         self.record_restriction(
            session_id,
            crate::stats::Restriction::Moved,
            "admin",
            match pool {
               AccountPool::Reserve => "Operator moved account to the reserve pool",
               AccountPool::Selling => "Operator moved account to the for-sale pool",
               AccountPool::SellingSuspended => {
                  "Operator moved account to the suspended-for-sale pool"
               },
               AccountPool::Sold => "Account marked sold",
               _ => "Operator moved account out of operational rotation",
            },
         );
         return Ok(true);
      }
      let want_search = pool.is_search();
      let want_search_pass = pool == AccountPool::SearchPass;
      let want_view_pass = pool == AccountPool::ViewPass;
      let changed = slot.write_limits(|lim| {
         if want_search {
            let changed = !lim.search_only
               || lim.search_pass_only != want_search_pass
               || lim.view_pass_only
               || lim.demoted_from_search
               || lim.demoted_from_search_pass
               || lim.search_banned
               || lim.suspended
               || lim.retired
               || lim.refused_ops.contains_key("SearchTimeline")
               || lim.search_404_at.is_some();
            lim.search_only = true;
            lim.search_pass_only = want_search_pass;
            lim.view_pass_only = false;
            lim.demoted_from_search = false;
            lim.demoted_from_search_pass = false;
            lim.search_banned = false;
            lim.suspended = false;
            lim.retired = false;
            lim.refused_ops.remove("SearchTimeline");
            lim.search_404_at = None;
            lim.resting.clear();
            lim.search_next_at = 0;
            changed
         } else {
            let changed = lim.search_only
               || lim.search_pass_only
               || lim.view_pass_only != want_view_pass
               || lim.demoted_from_search
               || lim.demoted_from_search_pass;
            lim.search_only = false;
            lim.search_pass_only = false;
            lim.view_pass_only = want_view_pass;
            lim.demoted_from_search = false;
            lim.demoted_from_search_pass = false;
            if want_view_pass {
               lim.view_next_at = 0;
            }
            changed
         }
      });
      if want_search {
         slot.has_search_failures.store(false, Ordering::Release);
         *slot
            .search_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = SearchFailureState::default();
      }
      if changed {
         self.persist_soon(session_id);
         self.record_restriction(
            session_id,
            if want_search || want_view_pass {
               crate::stats::Restriction::Reinstated
            } else {
               crate::stats::Restriction::SearchOnly
            },
            "admin",
            match pool {
               AccountPool::SearchPass => "Operator moved account to the search-pass pool",
               AccountPool::Search => "Operator moved account to the search pool",
               AccountPool::ViewPass => "Operator moved account to the view-pass pool",
               AccountPool::View => "Operator moved account to the view pool",
               AccountPool::Reserve => "Operator moved account to the reserve pool",
               AccountPool::Selling => "Operator moved account to the for-sale pool",
               AccountPool::SellingSuspended => {
                  "Operator moved account to the suspended-for-sale pool"
               },
               AccountPool::Sold => "Account marked sold",
            },
         );
      }
      Ok(changed)
   }

   /// Active `(search, search-pass)` account counts, matching the dashboard
   /// census (excluding `rejected`, `retired`, and `ct0_dead` slots).
   #[must_use]
   pub fn search_pool_counts(&self) -> (usize, usize) {
      let mut search = 0;
      let mut search_pass = 0;
      for slot in self.slots().iter() {
         let lim = slot.read_limits();
         match Self::effective_pool(&lim) {
            "search" => search += 1,
            "search-pass" => search_pass += 1,
            _ => {},
         }
      }
      (search, search_pass)
   }

   /// Operator bulk transfer of up to `count` active accounts between the
   /// public `search` pool and the dedicated `search-pass` pool.
   ///
   /// Verified, healthy accounts are prioritized first so the destination pool
   /// gets immediately usable capacity; `rejected`, `retired`, and `ct0_dead`
   /// slots are never moved. Verification status and rate-limit state are kept
   /// intact.
   pub async fn move_search_pool_accounts(
      &self,
      from: AccountPool,
      to: AccountPool,
      count: usize,
   ) -> crate::error::Result<PoolTransferSummary> {
      if !from.is_search() || !to.is_search() || from == to {
         return Err(Error::InvalidUrl(
            "Bulk transfer is only supported between the search and search-pass pools.".to_owned(),
         ));
      }
      let from_name = from.as_str();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let search_api = super::endpoints::GRAPH_SEARCH_TIMELINE;
      let mut candidates: Vec<(u8, i64)> = Vec::new();
      for slot in self.slots().iter() {
         let lim = slot.read_limits();
         if Self::effective_pool(&lim) != from_name {
            continue;
         }
         let clean = !lim.suspended && !lim.search_banned && !lim.refuses("SearchTimeline");
         let verified = lim.verified_op("SearchTimeline");
         let ready_now = clean
            && verified
            && !lim.is_globally_limited_at(now)
            && !lim.resting_at(search_api, now);
         let tier = if ready_now {
            0
         } else if clean && verified {
            1
         } else if clean {
            2
         } else {
            3
         };
         candidates.push((tier, slot.credentials.id));
      }
      let available_before = candidates.len();
      candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
      let selected: Vec<i64> = candidates
         .into_iter()
         .take(count)
         .map(|(_, id)| id)
         .collect();

      if !selected.is_empty() {
         for &id in &selected {
            self.writes.cancel_demotion(id);
         }
         if let Some(store) = &self.account_store {
            store.set_pool_batch(&selected, to).await?;
         }
         let want_search_pass = to == AccountPool::SearchPass;
         let note = match to {
            AccountPool::Search => "Operator moved account to the public search pool",
            AccountPool::SearchPass => "Operator moved account to the search-pass pool",
            AccountPool::ViewPass => "Operator moved account to the view-pass pool",
            AccountPool::View => "Operator moved account to the view pool",
            AccountPool::Reserve => "Operator moved account to the reserve pool",
            AccountPool::Selling => "Operator moved account to the for-sale pool",
            AccountPool::SellingSuspended => {
               "Operator moved account to the suspended-for-sale pool"
            },
            AccountPool::Sold => "Account marked sold",
         };
         for &id in &selected {
            if let Some(slot) = self.slot(id) {
               slot.write_limits(|lim| {
                  lim.search_only = true;
                  lim.search_pass_only = want_search_pass;
                  lim.demoted_from_search = false;
                  lim.demoted_from_search_pass = false;
               });
               self.persist_soon(id);
               self.record_restriction(id, crate::stats::Restriction::Reinstated, "admin", note);
            }
         }
      }

      let (search_after, search_pass_after) = self.search_pool_counts();
      Ok(PoolTransferSummary {
         moved: selected.len(),
         requested: count,
         available_before,
         from: from.as_str(),
         to: to.as_str(),
         search_after,
         search_pass_after,
      })
   }

   /// Active non-suspended `(view-clean, view-pass)` account counts, matching
   /// the dashboard census (excluding `rejected`, `retired`, `ct0_dead`, and
   /// `suspended` slots).
   #[must_use]
   pub fn view_clean_pool_counts(&self) -> (usize, usize) {
      let mut view_clean = 0;
      let mut view_pass = 0;
      for slot in self.slots().iter() {
         let lim = slot.read_limits();
         if lim.suspended {
            continue;
         }
         match Self::effective_pool(&lim) {
            "view" => view_clean += 1,
            "view-pass" => view_pass += 1,
            _ => {},
         }
      }
      (view_clean, view_pass)
   }

   /// Active non-suspended view-clean capacity snapshot for auto-buy.
   #[must_use]
   pub fn view_clean_capacity(&self) -> ViewCleanCapacity {
      let (public_ready, pass_ready) = self.view_clean_pool_counts();
      ViewCleanCapacity {
         public_ready,
         pass_ready,
      }
   }

   /// Operator bulk transfer of up to `count` non-suspended clean view
   /// accounts between the public `view-clean` (`view`) pool and the dedicated
   /// search-pass-only `view-pass` pool.
   pub async fn move_view_pool_accounts(
      &self,
      from: AccountPool,
      to: AccountPool,
      count: usize,
   ) -> crate::error::Result<ViewPoolTransferSummary> {
      if !from.is_view() || !to.is_view() || from == to {
         return Err(Error::InvalidUrl(
            "Bulk transfer is only supported between the view-clean and view-pass pools."
               .to_owned(),
         ));
      }
      let from_pool = if from == AccountPool::ViewPass {
         "view-pass"
      } else {
         "view"
      };
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let detail_api = super::endpoints::GRAPH_TWEET_DETAIL;
      let mut candidates: Vec<(u8, i64)> = Vec::new();
      for slot in self.slots().iter() {
         let lim = slot.read_limits();
         if Self::effective_pool(&lim) != from_pool || lim.suspended {
            continue;
         }
         let healthy = !lim.profile_banned && !lim.is_globally_limited_at(now);
         let ready_now = healthy && !lim.resting_at(detail_api, now);
         let tier = if ready_now {
            0
         } else if healthy {
            1
         } else {
            2
         };
         candidates.push((tier, slot.credentials.id));
      }
      let available_before = candidates.len();
      candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
      let selected: Vec<i64> = candidates
         .into_iter()
         .take(count)
         .map(|(_, id)| id)
         .collect();

      if !selected.is_empty() {
         if let Some(store) = &self.account_store {
            store.set_pool_batch(&selected, to).await?;
         }
         let want_view_pass = to == AccountPool::ViewPass;
         let note = if want_view_pass {
            "Operator moved clean view account to the view-pass pool"
         } else {
            "Operator moved clean view account to the public view-clean pool"
         };
         for &id in &selected {
            if let Some(slot) = self.slot(id) {
               slot.write_limits(|lim| {
                  lim.search_only = false;
                  lim.search_pass_only = false;
                  lim.view_pass_only = want_view_pass;
               });
               self.persist_soon(id);
               self.record_restriction(id, crate::stats::Restriction::Reinstated, "admin", note);
            }
         }
      }

      let (view_clean_after, view_pass_after) = self.view_clean_pool_counts();
      Ok(ViewPoolTransferSummary {
         moved: selected.len(),
         requested: count,
         available_before,
         from: if from == AccountPool::ViewPass {
            "view-pass"
         } else {
            "view-clean"
         },
         to: if to == AccountPool::ViewPass {
            "view-pass"
         } else {
            "view-clean"
         },
         view_clean_after,
         view_pass_after,
      })
   }

   /// Operator bulk transfer of up to `count` active accounts between ANY two
   /// active pools (`search`, `search-pass`, `view-clean` (`view`), `view-pass`).
   ///
   /// Whenever moving out of or into a clean view pool (`view` / `view-pass`),
   /// only non-suspended accounts are selected so suspended accounts never enter
   /// `view-pass` or dilute clean capacity.
   pub async fn move_pool_accounts(
      &self,
      from: AccountPool,
      to: AccountPool,
      count: usize,
   ) -> crate::error::Result<AnyPoolTransferSummary> {
      if from == to {
         return Err(Error::InvalidUrl(
            "Source and destination pools must be different.".to_owned(),
         ));
      }
      if !from.is_operational() || !to.is_operational() {
         let Some(store) = &self.account_store else {
            return Err(Error::Internal("Account store unavailable".to_owned()));
         };
         let moved_ids = store.move_pool_non_operational(from, to, count).await?;
         if !to.is_operational() && !moved_ids.is_empty() {
            self.remove_sessions(&moved_ids);
         }
         let (search_after, search_pass_after) = self.search_pool_counts();
         let (view_clean_after, view_pass_after) = self.view_clean_pool_counts();
         let label = |pool: AccountPool| match pool {
            AccountPool::View => "view-clean",
            other => other.as_str(),
         };
         return Ok(AnyPoolTransferSummary {
            moved: moved_ids.len(),
            requested: count,
            available_before: moved_ids.len(),
            from: label(from),
            to: label(to),
            search_after,
            search_pass_after,
            view_clean_after,
            view_pass_after,
         });
      }
      let from_pool = from.as_str();
      let need_clean = from.is_view() || to.is_view();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let search_api = super::endpoints::GRAPH_SEARCH_TIMELINE;
      let detail_api = super::endpoints::GRAPH_TWEET_DETAIL;
      let mut candidates: Vec<(u8, i64)> = Vec::new();
      for slot in self.slots().iter() {
         let lim = slot.read_limits();
         if Self::effective_pool(&lim) != from_pool {
            continue;
         }
         if need_clean && lim.suspended {
            continue;
         }
         let tier = if from.is_search() {
            let clean = !lim.suspended && !lim.search_banned && !lim.refuses("SearchTimeline");
            let verified = lim.verified_op("SearchTimeline");
            let ready_now = clean
               && verified
               && !lim.is_globally_limited_at(now)
               && !lim.resting_at(search_api, now);
            if ready_now {
               0
            } else if clean && verified {
               1
            } else if clean {
               2
            } else {
               3
            }
         } else {
            let healthy = !lim.profile_banned && !lim.is_globally_limited_at(now);
            let ready_now = healthy && !lim.resting_at(detail_api, now);
            if ready_now {
               0
            } else if healthy {
               1
            } else {
               2
            }
         };
         candidates.push((tier, slot.credentials.id));
      }
      let available_before = candidates.len();
      candidates.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
      let selected: Vec<i64> = candidates
         .into_iter()
         .take(count)
         .map(|(_, id)| id)
         .collect();

      if !selected.is_empty() {
         for &id in &selected {
            self.writes.cancel_demotion(id);
         }
         if let Some(store) = &self.account_store {
            store.set_pool_batch(&selected, to).await?;
         }
         let want_search = to.is_search();
         let want_search_pass = to == AccountPool::SearchPass;
         let want_view_pass = to == AccountPool::ViewPass;
         let note = match to {
            AccountPool::Search => "Operator moved account to the public search pool",
            AccountPool::SearchPass => "Operator moved account to the search-pass pool",
            AccountPool::ViewPass => "Operator moved clean account to the view-pass pool",
            AccountPool::View => "Operator moved clean account to the public view-clean pool",
            AccountPool::Reserve => "Operator moved account to the reserve pool",
            AccountPool::Selling => "Operator moved account to the for-sale pool",
            AccountPool::SellingSuspended => {
               "Operator moved account to the suspended-for-sale pool"
            },
            AccountPool::Sold => "Account marked sold",
         };
         for &id in &selected {
            if let Some(slot) = self.slot(id) {
               slot.write_limits(|lim| {
                  if want_search {
                     lim.search_only = true;
                     lim.search_pass_only = want_search_pass;
                     lim.view_pass_only = false;
                     lim.demoted_from_search = false;
                     lim.demoted_from_search_pass = false;
                     lim.search_banned = false;
                     lim.refused_ops.remove("SearchTimeline");
                     lim.search_404_at = None;
                     lim.search_next_at = 0;
                  } else {
                     lim.search_only = false;
                     lim.search_pass_only = false;
                     lim.view_pass_only = want_view_pass;
                     lim.demoted_from_search = false;
                     lim.demoted_from_search_pass = false;
                     lim.view_next_at = 0;
                  }
               });
               if want_search {
                  slot.has_search_failures.store(false, Ordering::Release);
                  *slot
                     .search_failures
                     .lock()
                     .unwrap_or_else(std::sync::PoisonError::into_inner) =
                     SearchFailureState::default();
               }
               self.persist_soon(id);
               self.record_restriction(id, crate::stats::Restriction::Reinstated, "admin", note);
            }
         }
      }

      let (search_after, search_pass_after) = self.search_pool_counts();
      let (view_clean_after, view_pass_after) = self.view_clean_pool_counts();
      let label = |pool: AccountPool| match pool {
         AccountPool::View => "view-clean",
         other => other.as_str(),
      };
      Ok(AnyPoolTransferSummary {
         moved: selected.len(),
         requested: count,
         available_before,
         from: label(from),
         to: label(to),
         search_after,
         search_pass_after,
         view_clean_after,
         view_pass_after,
      })
   }

   /// Accounts moved out of search that are eligible for trickle recovery.
   pub(super) async fn demoted_search_candidates(&self, limit: usize) -> Vec<i64> {
      if limit == 0 {
         return Vec::new();
      }
      let slots = self.slots();
      let count = slots.len();
      if count == 0 {
         return Vec::new();
      }
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let start = self.recovery_cursor.load(Ordering::Relaxed) % count;
      let mut candidates = Vec::with_capacity(limit.min(count));
      let mut next_cursor = start;
      for offset in 0..count {
         let index = (start + offset) % count;
         let slot = &slots[index];
         if slot.search_only.load(Ordering::Relaxed)
            || slot.rejected.load(Ordering::Relaxed)
            || slot.unavailable.load(Ordering::Relaxed)
         {
            continue;
         }
         let eligible = {
            let lim = slot.read_limits();
            lim.demoted_from_search
               && !lim.search_only
               && !lim.suspended
               && !lim.rejected
               && !lim.ct0_dead
               && !lim.retired
               && !lim.search_404_cooling_at(now)
               && !lim.is_globally_limited_at(now)
         };
         if eligible {
            candidates.push(slot.credentials.id);
            next_cursor = (index + 1) % count;
            if candidates.len() == limit {
               break;
            }
         }
      }
      if !candidates.is_empty() {
         self.recovery_cursor.store(next_cursor, Ordering::Relaxed);
      }
      candidates
   }

   /// Clear the search-demotion marker and persist the permanent view
   /// assignment.
   pub(super) async fn clear_demoted_from_search(&self, session_id: i64) {
      self.writes.cancel_demotion(session_id);
      if let Some(slot) = self.slot(session_id) {
         slot.write_limits(|lim| {
            lim.demoted_from_search = false;
            lim.demoted_from_search_pass = false;
         });
      }
      self.persist_soon(session_id);
      if let Some(store) = &self.account_store {
         let _ = store.set_pool(session_id, AccountPool::View).await;
      }
   }

   /// Write the view-pool assignment to the store, retrying on failure.
   async fn move_to_view_pool(&self, session_id: i64, evidence: &str) {
      if let Some(store) = &self.account_store {
         match store.demote(session_id).await {
            Ok(()) => tracing::info!(session_id, reason = evidence, "moved to the view pool"),
            Err(err) => {
               tracing::warn!(
                  session_id,
                  "could not persist view assignment; will retry: {err}"
               );
               self.writes.retry_demotion(session_id);
            },
         }
         return;
      }
      #[cfg(test)]
      {
         let _write = self.source_write.lock().await;
         if let Err(err) = demote_session_line(&self.source_path, session_id).await {
            tracing::warn!(session_id, "could not move it to the view pool: {err}");
         }
      }
   }

   /// Rest an account after an ambiguous 404 without initiating a settings
   /// write.
   pub(super) async fn record_search_404(&self, session_id: i64) -> bool {
      let Some(slot) = self.slot(session_id) else {
         return false;
      };
      let recorded = slot.write_limits(|lim| {
         if lim.refuses("SearchTimeline") {
            return false;
         }
         lim.search_404_at = Some(time::OffsetDateTime::now_utc().unix_timestamp());
         lim.refuse("SearchTimeline");
         true
      });
      if !recorded {
         return false;
      }
      log_events::note(Event::SearchRested);
      self.record_restriction(
         session_id,
         crate::stats::Restriction::SearchRested,
         "SearchTimeline",
         "Search request returned HTTP 404; temporary cooldown",
      );
      self.persist_soon(session_id);
      true
   }

   /// Mark a session's credentials as refused, taking it permanently out of
   /// rotation (including across restarts and settings sync) until an operator
   /// explicitly reinstates it.
   pub async fn mark_rejected(&self, session_id: i64) {
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      let (newly_rejected, changed) = slot.write_limits(|lim| {
         let newly_rejected = !lim.rejected;
         let changed = newly_rejected || !lim.filters_failed || lim.filters_retry_at != i64::MAX;
         lim.rejected = true;
         lim.filters_failed = true;
         lim.filters_retry_at = i64::MAX;
         (newly_rejected, changed)
      });
      if newly_rejected {
         self.record_restriction(
            session_id,
            crate::stats::Restriction::CredentialsRejected,
            "upstream",
            "Upstream rejected the account credentials",
         );
      }
      if changed {
         self.persist_soon(session_id);
      }
   }

   /// Mark a session as globally rate limited.
   pub async fn mark_limited(&self, session_id: i64) {
      if let Some(slot) = self.slot(session_id) {
         slot.write_limits(|lim| {
            lim.limited = true;
            lim.limited_at = time::OffsetDateTime::now_utc().unix_timestamp();
         });
      }
      self.persist_soon(session_id);
   }

   /// Get session count.
   pub fn len(&self) -> usize {
      self.slots().len()
   }

   /// Session ids in load order, used to detect new accounts.
   #[must_use]
   pub fn session_ids(&self) -> Vec<i64> {
      self
         .slots()
         .iter()
         .map(|slot| slot.credentials.id)
         .collect()
   }

   /// Ids of accounts reserved for search (`search` and `search-pass`),
   /// which are the only accounts routed through residential proxies.
   #[must_use]
   pub fn search_session_ids(&self) -> Vec<i64> {
      self
         .slots()
         .iter()
         .filter(|slot| slot.search_only.load(Ordering::Relaxed))
         .map(|slot| slot.credentials.id)
         .collect()
   }

   /// Ids of view-pool accounts X has suspended but still serves read-only.
   /// They answer the global community search fallback, so non-suspended
   /// accounts are never spent on it (and never risked) during maintenance.
   #[must_use]
   pub fn suspended_session_ids(&self) -> Vec<i64> {
      self
         .slots()
         .iter()
         .filter(|slot| Self::serves_degraded_search(slot))
         .map(|slot| slot.credentials.id)
         .collect()
   }

   /// A suspended view account still in rotation.
   fn serves_degraded_search(slot: &SessionSlot) -> bool {
      slot.suspended.load(Ordering::Relaxed)
         && !slot.search_only.load(Ordering::Relaxed)
         && !slot.rejected.load(Ordering::Relaxed)
         && !slot.unavailable.load(Ordering::Relaxed)
   }

   /// Whether the pool has `session_id` marked suspended right now. `None`
   /// for an account it does not hold.
   #[must_use]
   pub(crate) fn is_suspended(&self, session_id: i64) -> Option<bool> {
      self
         .slot(session_id)
         .map(|slot| slot.read_limits().suspended)
   }

   /// Who X has answered on the degraded search endpoints, and who could be
   /// asked next. One pass over the pool.
   #[must_use]
   pub fn degraded_search_audit(&self) -> DegradedSearchAudit {
      let endpoints = [
         super::endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH,
         super::endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH_LATEST,
      ];
      let mut audit = DegradedSearchAudit::default();
      for slot in self.slots().iter() {
         if Self::serves_degraded_search(slot) {
            audit.able += 1;
         }
         let lim = slot.read_limits();
         if !endpoints
            .iter()
            .any(|endpoint| lim.window(endpoint).is_some())
         {
            continue;
         }
         audit.answered += 1;
         if lim.suspended {
            audit.answered_suspended += 1;
         } else if audit.not_suspended.len() < DegradedSearchAudit::LISTED {
            audit.not_suspended.push(AccountMark {
               id:        slot.credentials.id,
               username:  slot.credentials.username.clone(),
               suspended: false,
            });
         }
      }
      audit.not_suspended.sort_unstable_by_key(|mark| mark.id);
      audit
   }

   /// How the pool marks each of `ids` now. `ids` are in ascending order.
   #[must_use]
   pub fn used_accounts(&self, ids: &[i64]) -> UsedAccounts {
      let mut used = UsedAccounts::default();
      for &id in ids {
         let Some(slot) = self.slot(id) else {
            used.gone += 1;
            continue;
         };
         if slot.read_limits().suspended {
            used.suspended += 1;
            continue;
         }
         used.not_suspended += 1;
         if used.named.len() < DegradedSearchAudit::LISTED {
            used.named.push(AccountMark {
               id,
               username: slot.credentials.username.clone(),
               suspended: false,
            });
         }
      }
      used
   }

   /// The handle and suspension mark of each of `ids` the pool still holds.
   #[must_use]
   pub fn account_marks(&self, ids: &[i64]) -> HashMap<i64, AccountMark> {
      ids.iter()
         .filter_map(|&id| {
            let slot = self.slot(id)?;
            let suspended = slot.read_limits().suspended;
            Some((id, AccountMark {
               id,
               username: slot.credentials.username.clone(),
               suspended,
            }))
         })
         .collect()
   }

   pub fn set_telemetry(&mut self, telemetry: Option<crate::stats::StatsStore>) {
      self.telemetry = telemetry;
   }

   pub async fn account_state(&self, session_id: i64) -> Option<AccountState> {
      let slot = self.slot(session_id)?;
      let lim = slot.read_limits();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      Some(self.build_account_state(&slot, &lim, now))
   }

   pub async fn account_states(&self, ids: &[i64]) -> HashMap<i64, AccountState> {
      if ids.is_empty() {
         return HashMap::new();
      }
      let roster = self.roster();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let mut states = HashMap::with_capacity(ids.len());
      for &id in ids {
         if states.contains_key(&id) {
            continue;
         }
         if let Some(&index) = roster.by_id.get(&id)
            && let Some(slot) = roster.slots.get(index)
         {
            let lim = slot.read_limits();
            states.insert(id, self.build_account_state(slot, &lim, now));
         }
      }
      states
   }

   fn build_account_state(
      &self,
      slot: &SessionSlot,
      lim: &SessionLimits,
      now: i64,
   ) -> AccountState {
      let last_active = slot.last_active.load(Ordering::Relaxed);
      let last_search_empty = slot.last_search_empty.load(Ordering::Relaxed);
      let ct0 = slot.ct0();
      AccountState {
         id:                        slot.credentials.id,
         username:                  slot.credentials.username.clone(),
         kind:                      slot.credentials.kind,
         pool:                      Self::effective_pool(lim),
         home_pool:                 Self::home_pool(lim),
         demoted_from_search:       lim.demoted_from_search,
         available:                 !(lim.rejected || lim.ct0_dead || lim.retired),
         has_auth_token:            !slot.credentials.auth_token.is_empty(),
         ct0_present:               !ct0.is_empty(),
         ct0_len:                   ct0.len(),
         credentials_rejected:      lim.rejected,
         search_banned:             lim.search_banned,
         profile_banned:            lim.profile_banned,
         ct0_dead:                  lim.ct0_dead,
         suspended:                 lim.suspended,
         retired:                   lim.retired,
         filters_cleared:           lim.filters_cleared,
         filters_retry_at:          lim.filters_retry_at,
         filters_failed:            lim.filters_failed,
         globally_limited:          lim.is_globally_limited_at(now),
         limited_at:                lim.limited.then_some(lim.limited_at),
         profile_strikes:           lim.profile_strikes,
         active_calls:              slot.active_calls(),
         last_active:               (last_active > 0).then_some(last_active as i64),
         search_empty_streak:       slot.search_empty_streak.load(Ordering::Relaxed),
         search_empty_total:        slot.search_empty_total.load(Ordering::Relaxed),
         search_non_empty_total:    slot.search_non_empty_total.load(Ordering::Relaxed),
         search_rate_limited_total: slot.search_rate_limited_total.load(Ordering::Relaxed),
         last_search_empty:         (last_search_empty > 0).then_some(last_search_empty as i64),
         rate_limits:               lim.apis.clone().into_iter().collect(),
         refused_operations:        lim
            .refused_ops
            .iter()
            .filter(|(_, seen)| **seen > now - 86400)
            .map(|(api, seen)| (api.clone(), *seen))
            .collect(),
         verified_operations:       lim.verified_ops.clone().into_iter().collect(),
      }
   }

   /// Session IDs whose live consecutive empty-search streak is at least
   /// `min_streak`.
   pub fn search_empty_streak_ids(&self, min_streak: u32) -> Vec<i64> {
      self
         .slots()
         .iter()
         .filter(|slot| slot.search_empty_streak.load(Ordering::Relaxed) >= min_streak)
         .map(|slot| slot.credentials.id)
         .collect()
   }

   /// Record that a search account answered a tweet search (`Latest`/`Top`/
   /// `Media`) without a `search_timeline.timeline` backend failure.
   ///
   /// Clears any failure streak on this account and, when the page had results,
   /// marks tweet search as globally healthy across the pool.
   pub(crate) fn record_tweet_search_ok(&self, session_id: i64, non_empty: bool) {
      let now = u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0);
      self.record_tweet_search_ok_at(session_id, non_empty, now);
   }

   fn record_tweet_search_ok_at(&self, session_id: i64, non_empty: bool, now: u64) {
      if non_empty {
         self.last_tweet_search_ok.store(now, Ordering::Relaxed);
      }
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      if slot.has_search_failures.swap(false, Ordering::AcqRel) {
         let mut state = slot
            .search_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         state.corroborated_streak = 0;
         state.corroborated_query = 0;
         state.corroborated_at = 0;
         state.uncorroborated_streak = 0;
         state.uncorroborated_query = 0;
      }
   }

   /// True when some account in the pool answered a non-empty tweet search
   /// recently, distinguishing broken individual accounts from a global X
   /// search outage.
   pub(crate) fn tweet_search_healthy(&self) -> bool {
      let now = u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0);
      self.tweet_search_healthy_at(now)
   }

   fn tweet_search_healthy_at(&self, now: u64) -> bool {
      let last = self.last_tweet_search_ok.load(Ordering::Relaxed);
      last > 0 && now.saturating_sub(last) <= TWEET_SEARCH_HEALTHY_WINDOW_SECS
   }

   /// Rest all `SearchTimeline` rate-limit buckets ([`SEARCH_KEYS`], and the
   /// exact `endpoint` key if distinct) so an account that failed a search is
   /// never immediately reused through another bucket: the opposite verb in
   /// `Both` mode, or another client's when that is switched.
   fn rest_all_search_buckets_at(lim: &mut SessionLimits, endpoint: &str, secs: i64, now: i64) {
      for key in SEARCH_KEYS {
         lim.rest_for_at(key, secs, now);
      }
      if !SEARCH_KEYS.contains(&endpoint) {
         lim.rest_for_at(endpoint, secs, now);
      }
   }

   /// Immediately rest an account across all `SearchTimeline` buckets after a
   /// search failure (network error, timeout, proxy error, 5xx, parse error,
   /// `"Internal server error"`, etc.) and put it at the back of the search
   /// rotation so concurrent or follow-up searches never reuse it.
   pub(crate) fn rest_search_failure(&self, session_id: i64, endpoint: &str, secs: i64) {
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let now_u64 = u64::try_from(now).unwrap_or(0);
      slot.last_active.fetch_max(now_u64, Ordering::Relaxed);
      // A failed search is a turn taken. The account goes behind every
      // account handed a search while this one was failing, so it is not
      // the next in line when its rest is over.
      let turn = self.next_search_turn();
      slot.write_limits(|lim| {
         lim.search_turn = turn;
         Self::rest_all_search_buckets_at(lim, endpoint, secs, now);
      });
   }

   /// Record a tweet-search `"Internal server error"` on `session_id` after the
   /// request's retry loop finishes.
   ///
   /// * **`corroborated == true`**: another account answered the exact same
   ///   query with HTTP 200. Strike 1 rests the account for 2 minutes; strike 2
   ///   (on a different query at least 10 seconds later, with no tweet-search
   ///   success in between) moves the account to the view pool with
   ///   `demoted_from_search = true`.
   /// * **`corroborated == false`**: every tried account failed this query.
   ///   Never demotes directly (protecting healthy accounts from a bad query or
   ///   a global X outage); after 3 distinct failing queries while other
   ///   accounts are healthy, returns [`SearchFailureAction::NeedsCanary`] so
   ///   one background `"news"` check decides whether the account is suspended.
   pub(crate) async fn record_search_timeline_failure(
      &self,
      session_id: i64,
      endpoint: &str,
      query_hash: u64,
      corroborated: bool,
   ) -> SearchFailureAction {
      let now = u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap_or(0);
      self
         .record_search_timeline_failure_at(session_id, endpoint, query_hash, corroborated, now)
         .await
   }

   async fn record_search_timeline_failure_at(
      &self,
      session_id: i64,
      endpoint: &str,
      query_hash: u64,
      corroborated: bool,
      now: u64,
   ) -> SearchFailureAction {
      let Some(slot) = self.slot(session_id) else {
         return SearchFailureAction::Rested;
      };
      slot.last_active.fetch_max(now, Ordering::Relaxed);
      let now_i64 = i64::try_from(now).unwrap_or(i64::MAX);

      if corroborated {
         let should_demote = {
            let mut state = slot
               .search_failures
               .lock()
               .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.corroborated_streak == 0 {
               state.corroborated_streak = 1;
               state.corroborated_query = query_hash;
               state.corroborated_at = now;
            } else if query_hash != state.corroborated_query
               && now.saturating_sub(state.corroborated_at) >= SEARCH_CORROBORATED_MIN_GAP_SECS
            {
               state.corroborated_streak = state.corroborated_streak.saturating_add(1);
               state.corroborated_query = query_hash;
               state.corroborated_at = now;
            }
            let demote = state.corroborated_streak >= SEARCH_CORROBORATED_DEMOTE_THRESHOLD;
            if demote {
               *state = SearchFailureState::default();
               slot.has_search_failures.store(false, Ordering::Release);
            } else {
               slot.has_search_failures.store(true, Ordering::Release);
            }
            demote
         };

         if should_demote {
            tracing::info!(
               session_id,
               session_user = %slot.credentials.username,
               "search account repeatedly failed with Internal server error while other accounts \
                succeeded; moving to view pool"
            );
            self
               .demote_to_view(
                  session_id,
                  Some(crate::stats::Restriction::SearchBanned),
                  "SearchTimeline repeatedly failed with Internal server error while other \
                   accounts succeeded",
               )
               .await;
            return SearchFailureAction::Demoted;
         }

         slot.write_limits(|lim| {
            Self::rest_all_search_buckets_at(
               lim,
               endpoint,
               SEARCH_CORROBORATED_FAIL_REST_SECS,
               now_i64,
            );
         });
         return SearchFailureAction::Rested;
      }

      slot.write_limits(|lim| {
         Self::rest_all_search_buckets_at(
            lim,
            endpoint,
            SEARCH_UNCORROBORATED_FAIL_REST_SECS,
            now_i64,
         );
      });
      if !self.tweet_search_healthy_at(now) {
         return SearchFailureAction::Rested;
      }

      let needs_canary = {
         let mut state = slot
            .search_failures
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         if state.uncorroborated_streak == 0 || query_hash != state.uncorroborated_query {
            state.uncorroborated_streak = state.uncorroborated_streak.saturating_add(1);
            state.uncorroborated_query = query_hash;
            slot.has_search_failures.store(true, Ordering::Release);
         }
         if state.uncorroborated_streak >= SEARCH_CANARY_TRIGGER_THRESHOLD
            && !state.canary_in_flight
         {
            state.canary_in_flight = true;
            state.uncorroborated_streak = 0;
            state.uncorroborated_query = 0;
            true
         } else {
            false
         }
      };

      if needs_canary {
         SearchFailureAction::NeedsCanary
      } else {
         SearchFailureAction::Rested
      }
   }

   /// Release the per-account canary guard after a background `"news"` check
   /// completes.
   pub(crate) fn finish_search_canary(&self, session_id: i64) {
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      slot
         .search_failures
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .canary_in_flight = false;
   }

   /// Record one upstream `SearchTimeline` outcome for an account, updating
   /// both the live streak/totals and PostgreSQL telemetry.
   ///
   /// When a supposedly valid (verified, unbanned) search account hits repeated
   /// consecutive empty responses, log an operational event so it stands out on
   /// the admin statistics and restrictions pages.
   pub(crate) async fn record_search_outcome(
      &self,
      session_id: i64,
      endpoint: &str,
      outcome: crate::stats::SearchAccountOutcome,
   ) {
      if let Some(stats) = &self.telemetry {
         stats.search_account_outcome(session_id, outcome);
      }
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      match outcome {
         crate::stats::SearchAccountOutcome::NonEmpty => {
            slot.search_empty_streak.store(0, Ordering::Relaxed);
            slot.search_non_empty_total.fetch_add(1, Ordering::Relaxed);
         },
         crate::stats::SearchAccountOutcome::RateLimited => {
            slot
               .search_rate_limited_total
               .fetch_add(1, Ordering::Relaxed);
         },
         crate::stats::SearchAccountOutcome::Empty => {
            let now = time::OffsetDateTime::now_utc().unix_timestamp();
            slot
               .last_search_empty
               .store(u64::try_from(now).unwrap_or(0), Ordering::Relaxed);
            let total_empty = slot.search_empty_total.fetch_add(1, Ordering::Relaxed) + 1;
            let total_non_empty = slot.search_non_empty_total.load(Ordering::Relaxed);
            let streak = slot.search_empty_streak.fetch_add(1, Ordering::Relaxed) + 1;
            if is_search_empty_streak_milestone(streak) {
               let maybe_evidence = {
                  let lim = slot.read_limits();
                  let supposed_valid = lim.search_only
                     && lim.verified_op("SearchTimeline")
                     && !lim.rejected
                     && !lim.ct0_dead
                     && !lim.suspended
                     && !lim.retired
                     && !lim.search_banned;
                  if supposed_valid {
                     let quota = lim.apis.get(endpoint).map_or_else(
                        || "quota unknown".to_owned(),
                        |rate| format!("quota {}/{}", rate.remaining, rate.limit),
                     );
                     let filters = if lim.filters_cleared {
                        "filters cleared"
                     } else if lim.filters_failed {
                        "filters refused"
                     } else {
                        "filters pending"
                     };
                     Some(format!(
                        "Supposed valid search account returned {streak} consecutive empty \
                         responses (since start: {total_empty} empty / {total_non_empty} with \
                         results; {filters}; {quota})"
                     ))
                  } else {
                     None
                  }
               };
               if let Some(evidence) = maybe_evidence {
                  tracing::warn!(
                     session_id,
                     session_user = %slot.credentials.username,
                     streak,
                     total_empty,
                     total_non_empty,
                     "supposed valid search account is consistently returning empty responses"
                  );
                  self.record_event(
                     crate::stats::AccountEvent::new(
                        session_id,
                        crate::stats::Restriction::SearchEmptyStreak,
                        endpoint,
                        &evidence,
                     )
                     .upstream(200, None),
                  );
               }
            }
         },
      }
   }

   pub(crate) fn cookie_credentials(&self, session_id: i64) -> Option<(String, String)> {
      let slot = self.slot(session_id)?;
      (slot.credentials.kind == SessionKind::Cookie)
         .then(|| (slot.credentials.auth_token.clone(), slot.ct0()))
   }

   pub(crate) fn record_event(&self, event: crate::stats::AccountEvent) {
      if let Some(stats) = &self.telemetry {
         stats.account_event(event);
      }
   }

   fn record_restriction(
      &self,
      session_id: i64,
      kind: crate::stats::Restriction,
      endpoint: &str,
      evidence: &str,
   ) {
      if let Some(stats) = &self.telemetry {
         stats.account_event(crate::stats::AccountEvent::new(
            session_id, kind, endpoint, evidence,
         ));
      }
   }

   /// Check if pool is empty.
   pub fn is_empty(&self) -> bool {
      self.slots().is_empty()
   }

   /// Cookie sessions whose hiding settings are not off yet. Only they are
   /// written to, so a restart does not spend thousands of settings POSTs on
   /// accounts that already had theirs changed.
   ///
   /// A refusal is retried when the account's `filters_retry_at` passes: X
   /// answers a settings write on a suspended account with code 64, and
   /// suspensions are lifted, so a permanent skip left those accounts hiding
   /// sensitive media long after they could have been fixed. The writer picks
   /// the wait — a suspension gets a day, a missing transaction id gets one
   /// rescan — and zero means retry on the next pass.
   ///
   /// The order is who the visitor is served by. A full drain is hours at one
   /// write every five seconds, so the search-pool accounts go first, then the
   /// accounts X has already answered a call for, then the rest. Sorting by id
   /// alone put the block of freshly created accounts X has locked at the front
   /// of every batch, and each of those spent two minutes of the queue to be
   /// told 326; the accounts actually carrying search waited behind them.
   ///
   /// `search_banned` does not exempt an account. It means X will not serve it
   /// search, which says nothing about whether it may read a profile — those
   /// accounts stay in the pool for view traffic, and while their filters are
   /// on they still hide sensitive posts from visitors. Exempting them left
   /// hundreds of healthy accounts that never got a settings write at all.
   pub async fn pending_filter_sync_ids(&self) -> Vec<i64> {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let mut pending: Vec<((bool, bool, bool), i64)> = self
         .slots()
         .iter()
         .filter(|slot| {
            (slot.credentials.kind == SessionKind::Cookie || slot.credentials.signup.is_some())
               && !slot.rejected.load(Ordering::Relaxed)
               && !slot.unavailable.load(Ordering::Relaxed)
         })
         .filter_map(|slot| {
            let lim = slot.read_limits();
            if lim.ct0_dead
               || lim.rejected
               || lim.filters_cleared
               // A suspension is learned once. The write that found it is
               // the last one: repeating it reports the same verdict, so the
               // account is never probed again — neither while it is kept
               // for viewing nor once it has been retired.
               || lim.suspended
               || lim.retired
               || (lim.filters_failed && lim.filters_retry_at > now)
            {
               return None;
            }
            Some((
               (
                  lim.search_pass_only,
                  lim.search_only,
                  !lim.verified_ops.is_empty(),
               ),
               slot.credentials.id,
            ))
         })
         .collect();
      pending
         .sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
      pending.into_iter().map(|(_, id)| id).collect()
   }

   /// Remember that X refused this account the settings write, so the next
   /// pass does not spend the same POSTs on it until `retry_after` has passed.
   pub async fn mark_filters_failed(&self, session_id: i64, evidence: &str, retry_after: Duration) {
      let retry_at = time::OffsetDateTime::now_utc()
         .unix_timestamp()
         .saturating_add(i64::try_from(retry_after.as_secs()).unwrap_or(i64::MAX));
      if let Some(slot) = self.slot(session_id) {
         slot.write_limits(|lim| {
            lim.filters_failed = true;
            lim.filters_retry_at = retry_at;
         });
      }
      self.record_restriction(
         session_id,
         crate::stats::Restriction::SettingsRejected,
         "settings",
         evidence,
      );
      self.persist_soon(session_id);
   }

   /// Remember that the settings that hide posts are off for this account, so
   /// a restart does not write them again.
   pub async fn mark_filters_cleared(&self, session_id: i64) {
      if let Some(slot) = self.slot(session_id) {
         slot.write_limits(|lim| {
            lim.filters_cleared = true;
            lim.filters_failed = false;
            lim.filters_retry_at = 0;
         });
      }
      self.persist_soon(session_id);
   }

   /// One account's credentials, without taking a concurrency slot or checking
   /// whether it may be used. For work that only needs to know who it is.
   pub fn credentials(&self, session_id: i64) -> Option<Arc<SessionCredentials>> {
      self
         .slot(session_id)
         .map(|slot| Arc::clone(&slot.credentials))
   }

   /// The `ct0` to send: one x.com issued on a rejection since startup, or the
   /// one loaded from the account store.
   pub fn ct0(&self, session_id: i64) -> Option<String> {
      Some(self.slot(session_id)?.ct0())
   }

   /// Whether this account is quarantined until an operator resurrects its csrf
   /// token. A 353 on a later call does not lift this.
   pub fn is_ct0_dead(&self, session_id: i64) -> bool {
      self
         .slot(session_id)
         .is_some_and(|slot| slot.read_limits().ct0_dead)
   }

   /// Cookie accounts sitting in the stale-ct0 pool, for an operator sweep.
   pub fn ct0_dead_ids(&self) -> Vec<i64> {
      let mut ids: Vec<i64> = self
         .slots()
         .iter()
         .filter(|slot| {
            slot.credentials.kind == SessionKind::Cookie
               && !slot.credentials.auth_token.is_empty()
               && slot.read_limits().ct0_dead
         })
         .map(|slot| slot.credentials.id)
         .collect();
      ids.sort_unstable();
      ids
   }

   /// Keep a `ct0` x.com just issued and write it back for the next start.
   ///
   /// No request is made for it: a csrf rejection carries the replacement
   /// token in its own `set-cookie`, so the account recovers on the call that
   /// failed instead of costing a page load of x.com.
   pub fn hold_ct0(&self, session_id: i64, ct0: String) {
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      {
         let mut pending = self
            .writes
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         *slot
            .fresh_ct0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ct0.clone());
         if self.account_store.is_some() {
            pending.ct0s.insert(session_id, ct0);
         }
      }
      self.writes.ready.notify_one();
   }

   fn spawn_account_writer(&self, store: AccountStore) {
      let writes = Arc::clone(&self.writes);
      tokio::spawn(async move {
         loop {
            writes.ready.notified().await;
            sleep(ACCOUNT_WRITE_DELAY).await;
            let PendingAccountWrites { ct0s, demotions } = std::mem::take(
               &mut *writes
                  .pending
                  .lock()
                  .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let ct0s = ct0s.into_iter().collect::<Vec<_>>();
            if !ct0s.is_empty()
               && let Err(err) = store.save_ct0(&ct0s).await
            {
               tracing::warn!("could not store the fresh ct0s; will retry: {err}");
               let mut pending = writes
                  .pending
                  .lock()
                  .unwrap_or_else(std::sync::PoisonError::into_inner);
               for (id, ct0) in ct0s {
                  // An update received during the flush supersedes the retry.
                  pending.ct0s.entry(id).or_insert(ct0);
               }
               writes.ready.notify_one();
            }
            for id in demotions {
               if let Err(err) = store.demote(id).await {
                  tracing::warn!(
                     session_id = id,
                     "could not persist view assignment; will retry: {err}"
                  );
                  writes.retry_demotion(id);
               }
            }
         }
      });
   }

   /// Operator override replacing a cookie session's `ct0` CSRF token in memory
   /// and PostgreSQL, clearing `ct0_dead` so the account can be probed or used
   /// immediately. Returns whether `ct0_dead` was cleared.
   pub async fn set_ct0(&self, session_id: i64, ct0: String) -> Result<bool> {
      let Some(slot) = self.slot(session_id) else {
         return Err(Error::NotFound(format!(
            "Account {session_id} is not loaded"
         )));
      };
      if slot.credentials.kind != SessionKind::Cookie {
         return Err(Error::InvalidConfig(
            "ct0 can only be updated for cookie-authenticated accounts".to_owned(),
         ));
      }
      if let Some(store) = &self.account_store {
         store.save_ct0(&[(session_id, ct0.clone())]).await?;
      }
      let ct0_len = ct0.len();
      {
         let mut pending = self
            .writes
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         *slot
            .fresh_ct0
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ct0);
         pending.ct0s.remove(&session_id);
      }
      let cleared_ct0_dead = slot.write_limits(|lim| {
         let was_dead = lim.ct0_dead;
         lim.ct0_dead = false;
         was_dead
      });
      if cleared_ct0_dead {
         self.persist_soon(session_id);
         self.record_restriction(
            session_id,
            crate::stats::Restriction::Reinstated,
            "admin",
            "Operator updated ct0 cookie; cleared stale CSRF flag",
         );
      }
      tracing::info!(
         session_id,
         ct0_len,
         cleared_ct0_dead,
         "operator updated account ct0"
      );
      Ok(cleared_ct0_dead)
   }

   /// Put a retired account back in rotation: x.com issued it a token again.
   pub async fn clear_ct0_dead(&self, session_id: i64) {
      if let Some(slot) = self.slot(session_id) {
         slot.write_limits(|lim| {
            lim.ct0_dead = false;
         });
      }
      self.persist_soon(session_id);
   }

   /// X rejected this account's `ct0`, so it cannot serve csrf-protected calls
   /// without a fresh token. Ordinary imports skip existing accounts.
   ///
   /// Nothing is fetched to replace it. A refresh meant a full page load of
   /// x.com per rejection — the one request a browser makes that an API client
   /// otherwise never makes, and where X's anti-bot check runs — so the token
   /// is left stale and the account is taken out of rotation instead.
   pub async fn mark_ct0_dead(&self, session_id: i64) {
      let Some(slot) = self.slot(session_id) else {
         return;
      };
      let newly_dead = slot.write_limits(|lim| {
         if lim.ct0_dead {
            return false;
         }
         lim.ct0_dead = true;
         true
      });
      if newly_dead {
         self.record_restriction(
            session_id,
            crate::stats::Restriction::CsrfRejected,
            "upstream",
            "Upstream rejected the CSRF token; account is out of rotation",
         );
         self.persist_soon(session_id);
         tracing::info!(session_id, "ct0 is stale; account is out of rotation");
      }
   }

   /// Take a specific session, for startup work that must hit that account.
   /// A search account is handed out only for search, and for the calls it
   /// makes about itself: the settings write that turns its own filters off
   /// and the id lookup that write is keyed by.
   pub async fn acquire_id(&self, session_id: i64, api: &str) -> Result<SessionLease> {
      let slot = self.slot(session_id).ok_or(Error::NoSessions)?;
      if !slot.credentials.makes(api) {
         return Err(Error::NoSessions);
      }
      let spec = ApiSpec::new(api);
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let pacing = self.search_pacing();
      {
         let lim = slot.read_limits();
         if !Self::serves_slot(&lim, spec, now) {
            return Err(if lim.rejected {
               Error::SessionRejected(format!("session {session_id} rejected"))
            } else if lim.is_limited(api) {
               Error::RateLimited
            } else {
               Error::NoSessions
            });
         }
         if spec.is_search && lim.search_paced_at(now, &pacing) {
            return Err(Error::RateLimited);
         }
      }
      let permit = Arc::clone(slot.permits_for(spec.is_search))
         .acquire_owned()
         .await
         .map_err(|_| Error::Internal("session request limiter closed".into()))?;
      if spec.is_search {
         let claim_now = time::OffsetDateTime::now_utc().unix_timestamp();
         let live_pacing = self.search_pacing();
         let ok = slot.write_limits(|lim| {
            if !Self::serves_slot(lim, spec, claim_now)
               || lim.search_paced_at(claim_now, &live_pacing)
            {
               return false;
            }
            // A search asked of one account by name is a search all the
            // same: it takes its turn, and the account goes to the back of
            // the rotation.
            lim.record_search_send_at(claim_now, self.next_search_turn(), &live_pacing);
            true
         });
         if !ok {
            drop(permit);
            slot.freed.notify_one();
            return Err(Error::RateLimited);
         }
         slot
            .last_active
            .store(u64::try_from(claim_now).unwrap_or(0), Ordering::Relaxed);
         self.mark_dirty(session_id);
      }
      let prior_searches = if spec.is_search {
         slot.search_total_count.load(Ordering::Relaxed).saturating_sub(1)
      } else {
         0
      };
      Ok(Self::lease(&slot, permit, false, prior_searches))
   }

   /// Take a specific session for a health probe the operator asked for.
   ///
   /// `acquire_id` refuses any account the pool has benched, which is the
   /// correct default: nothing should be spent on a retired account. A probe is
   /// the one caller that has to reach it anyway — the whole point is to ask X
   /// whether a verdict is still true. Only the pool-level gates are skipped;
   /// X still answers for itself, and `note_suspended` records whatever it
   /// says.
   ///
   /// The slot is not metered, so a refused probe costs the account no quota.
   pub async fn probe_lease(&self, session_id: i64) -> Result<SessionLease> {
      let slot = self.slot(session_id).ok_or(Error::NoSessions)?;
      let permit = Arc::clone(&slot.permits)
         .acquire_owned()
         .await
         .map_err(|_| Error::Internal("session request limiter closed".into()))?;
      let prior_searches = slot.search_total_count.load(Ordering::Relaxed);
      Ok(Self::lease(&slot, permit, false, prior_searches))
   }

   /// Cumulative `SearchTimeline` sends recorded for `session_id`.
   pub(crate) fn search_total_count(&self, session_id: i64) -> u64 {
      self
         .slot(session_id)
         .map_or(0, |slot| slot.search_total_count.load(Ordering::Relaxed))
   }

   /// Active search-pool accounts that have reached `threshold` searches and
   /// have tapered off residential proxies onto SOCKS5.
   pub(crate) fn count_tapered_search_accounts(&self, threshold: u32) -> usize {
      if threshold == 0 {
         return 0;
      }
      let cutoff = u64::from(threshold);
      self
         .slots()
         .iter()
         .filter(|slot| {
            slot.search_only.load(Ordering::Relaxed)
               && !slot.rejected.load(Ordering::Relaxed)
               && !slot.unavailable.load(Ordering::Relaxed)
               && !slot.suspended.load(Ordering::Relaxed)
               && slot.search_total_count.load(Ordering::Relaxed) >= cutoff
         })
         .count()
   }

   #[cfg(test)]
   pub(crate) fn note_search_for_tests(
      &self,
      session_id: i64,
      pacing: &crate::config::SearchPacingConfig,
   ) {
      if let Some(slot) = self.slot(session_id) {
         let turn = self.next_search_turn();
         slot.write_limits(|lim| {
            lim.record_search_send_at(time::OffsetDateTime::now_utc().unix_timestamp(), turn, pacing);
         });
      }
   }

   /// A specific cookie session's cookie header for fetching x.com's web app
   /// as that exact account (so each account gets its own unique
   /// `twitter-site-verification` key instead of sharing one fleet-wide).
   pub(crate) fn cookie_header_for(&self, session_id: i64) -> Option<String> {
      let slot = self.slot(session_id)?;
      let creds = &slot.credentials;
      if creds.kind != SessionKind::Cookie || creds.auth_token.is_empty() {
         return None;
      }
      let ct0 = slot.ct0();
      Some(if ct0.is_empty() {
         format!("auth_token={}", creds.auth_token)
      } else {
         format!("auth_token={}; ct0={ct0}", creds.auth_token)
      })
   }

   /// Whether a loaded session belongs to a search pool (`search` or
   /// `search-pass`).
   pub(crate) fn is_search_session(&self, session_id: i64) -> bool {
      self
         .slot(session_id)
         .is_some_and(|slot| slot.search_only.load(Ordering::Relaxed))
   }

   /// A cookie session's id and cookie header, for requests that fetch x.com's
   /// web app rather than the API. Takes no concurrency permit, since those
   /// pages are outside the per-session API rate limits. The id lets the fetch
   /// go out as that account's browser, on its proxy.
   pub(crate) fn cookie_header(&self) -> Option<(i64, String)> {
      let slots = self.slots();
      slots.iter().find_map(|slot| {
         let creds = &slot.credentials;
         if creds.kind != SessionKind::Cookie
            || creds.auth_token.is_empty()
            || slot.search_only.load(Ordering::Relaxed)
            || slot.rejected.load(Ordering::Relaxed)
            || slot.unavailable.load(Ordering::Relaxed)
         {
            return None;
         }
         let ct0 = slot.ct0();
         (!ct0.is_empty()).then(|| {
            (
               creds.id,
               format!("auth_token={}; ct0={ct0}", creds.auth_token),
            )
         })
      })
   }

   /// Get health statistics about the session pool.
   #[expect(
      clippy::iter_over_hash_type,
      reason = "iteration order irrelevant for aggregation"
   )]
   pub async fn get_health(&self) -> HealthResponse {
      let slots = self.slots();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();

      let mut limited_count = 0;
      let mut rejected_count = 0;
      let mut total_requests = 0;
      let mut by_api = HashMap::<String, i32>::new();

      for slot in slots.iter() {
         let lim = slot.read_limits();
         // Counted once by effective state, since a session can carry both
         // flags and a global limit expires on its own.
         if lim.rejected {
            rejected_count += 1;
         } else if lim.is_globally_limited_at(now) {
            limited_count += 1;
         }

         for (api, limit_info) in &lim.apis {
            let used = limit_info.limit - limit_info.remaining;
            total_requests += used;
            *by_api.entry(api.clone()).or_default() += used;
         }
      }
      let total = slots.len();

      HealthResponse {
         sessions:  SessionStats {
            total,
            limited: limited_count,
            rejected: rejected_count,
            // Endpoint budgets are per API, so this counts only sessions that
            // are unusable for every endpoint.
            available: total.saturating_sub(limited_count + rejected_count),
         },
         requests:  RequestStats {
            total: total_requests,
            by_api,
         },
         timestamp: time::OffsetDateTime::now_utc().format(&Rfc3339).unwrap(),
      }
   }

   /// Get detailed debug info about sessions.
   pub async fn get_debug(&self) -> DebugResponse {
      let slots = self.slots();
      let sessions = slots
         .iter()
         .map(|slot| {
            let sess = &slot.credentials;
            let lim = slot.read_limits();
            SessionDetail {
               id:         sess.id,
               username:   sess.username.clone(),
               kind:       sess.kind,
               limited:    lim.limited,
               rejected:   lim.rejected,
               limited_at: lim.limited_at,
               pending:    i32::try_from(slot.active_calls()).unwrap_or(i32::MAX),
               apis:       lim.apis.clone(),
            }
         })
         .collect();

      DebugResponse {
         sessions,
         count: slots.len(),
         timestamp: time::OffsetDateTime::now_utc().format(&Rfc3339).unwrap(),
      }
   }
}

/// Sign a request with `OAuth1`.
pub fn oauth1_sign(
   method: &str,
   url: &str,
   params: &[(&str, &str)],
   oauth_token: &str,
   oauth_secret: &str,
) -> String {
   // OAuth parameters
   let timestamp = time::OffsetDateTime::now_utc().unix_timestamp().to_string();
   let nonce = format!(
      "{:032x}",
      SystemTime::now()
         .duration_since(UNIX_EPOCH)
         .unwrap()
         .as_nanos()
   );

   let mut oauth_params = vec![
      ("oauth_consumer_key", super::endpoints::CONSUMER_KEY),
      ("oauth_nonce", &nonce),
      ("oauth_signature_method", "HMAC-SHA1"),
      ("oauth_timestamp", &timestamp),
      ("oauth_token", oauth_token),
      ("oauth_version", "1.0"),
   ];

   // RFC 5849 requires sorting by percent-encoded key and then encoded value.
   let mut all_params: Vec<(&str, &str)> = params.to_vec();
   all_params.extend(oauth_params.iter().copied());
   let param_string = normalized_parameter_string(&all_params);

   // Create signature base string
   let base_string = format!(
      "{}&{}&{}",
      method.to_uppercase(),
      percent_encode(url),
      percent_encode(&param_string)
   );

   // Create signing key
   let signing_key = format!(
      "{}&{}",
      percent_encode(super::endpoints::CONSUMER_SECRET),
      percent_encode(oauth_secret)
   );

   // Generate signature
   let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, signing_key.as_bytes());
   let tag = hmac::sign(&key, base_string.as_bytes());
   let signature = BASE64.encode(tag.as_ref());

   oauth_params.push(("oauth_signature", &signature));

   // Build Authorization header
   let auth_header = oauth_params
      .iter()
      .map(|&(param, val)| format!("{}=\"{}\"", param, percent_encode(val)))
      .collect::<Vec<_>>()
      .join(", ");

   format!("OAuth {auth_header}")
}

#[cfg(test)]
/// Drop `pool` from one account's line, so the next start loads it into the
/// view pool. `false` when the line carried no pool already.
async fn demote_session_line(path: &str, session_id: i64) -> Result<bool> {
   let content = fs::read_to_string(path).await?;
   let mut kept = String::with_capacity(content.len());
   let mut changed = false;
   for line in content.lines() {
      if line.trim().is_empty() {
         continue;
      }
      if session_line_id(line) == Some(session_id) {
         let mut value: serde_json::Value = serde_json::from_str(line)?;
         if let Some(map) = value.as_object_mut()
            && map.remove("pool").is_some()
         {
            kept.push_str(&serde_json::to_string(&value)?);
            kept.push('\n');
            changed = true;
            continue;
         }
      }
      kept.push_str(line);
      kept.push('\n');
   }
   if !changed {
      return Ok(false);
   }
   let tmp = format!(
      "{path}.{}.{}.tmp",
      std::process::id(),
      time::OffsetDateTime::now_utc().unix_timestamp_nanos()
   );
   fs::write(&tmp, kept).await?;
   fs::rename(&tmp, path).await?;
   Ok(true)
}

#[cfg(test)]
fn session_line_id(line: &str) -> Option<i64> {
   let value: serde_json::Value = serde_json::from_str(line).ok()?;
   value.get("id")?.as_i64()
}

fn percent_encode(input: &str) -> String {
   let mut encoded = String::with_capacity(input.len());
   for byte in input.as_bytes() {
      if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
         encoded.push(char::from(*byte));
      } else {
         let _ = write!(encoded, "%{byte:02X}");
      }
   }
   encoded
}

fn normalized_parameter_string(params: &[(&str, &str)]) -> String {
   let mut encoded = params
      .iter()
      .map(|&(key, value)| (percent_encode(key), percent_encode(value)))
      .collect::<Vec<_>>();
   encoded.sort();
   encoded
      .into_iter()
      .map(|(key, value)| format!("{key}={value}"))
      .collect::<Vec<_>>()
      .join("&")
}

#[cfg(test)]
mod tests {
   use std::{
      collections::HashMap,
      env,
      process,
      time::{
         Duration,
         Instant,
      },
   };

   use tokio::{
      fs,
      time::timeout,
   };

   use super::{
      Headroom,
      MAX_PARK,
      POST_PREFIX,
      QUEUE_PER_SLOT,
      RefusedAccountsConfig,
      SearchFailureAction,
      SearchPoolCapacity,
      Session,
      SessionKind,
      SessionLimits,
      SessionPool,
      SuspensionProbe,
      normalized_parameter_string,
      percent_encode,
   };
   use crate::error::Error;

   /// A cookie account whose filters were refused is retried once the wait
   /// passes. Zero means "retry now", which is how a refusal recorded by a
   /// writer that minted transaction ids X would not take comes back.
   #[tokio::test]
   async fn a_refused_settings_write_waits_out_its_retry_time() {
      let path = env::temp_dir().join(format!("teapot-filter-retry-{}.jsonl", process::id()));
      fs::write(
         &path,
         r#"{"id":7,"username":"x-1","kind":"cookie","auth_token":"a","ct0":"c"}"#,
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 1).await.unwrap();

      assert_eq!(pool.pending_filter_sync_ids().await, vec![7]);

      pool
         .mark_filters_failed(7, "synthetic refusal", Duration::from_hours(24))
         .await;
      assert!(
         pool.pending_filter_sync_ids().await.is_empty(),
         "a refusal inside its wait is not retried"
      );

      pool.slot(7).unwrap().write_limits(|lim| {
         lim.filters_retry_at = 0;
      });
      assert_eq!(
         pool.pending_filter_sync_ids().await,
         vec![7],
         "a refusal with no retry time is retried"
      );

      pool.mark_filters_cleared(7).await;
      assert!(pool.pending_filter_sync_ids().await.is_empty());

      // An imported phone (`signup`) account uses OAuth, not Cookie, yet must
      // still be picked up for filter clearing instead of staying pending.
      let mut phone = crate::types::Session {
         id: 8,
         username: "phoneuser".to_owned(),
         kind: SessionKind::OAuth,
         oauth_token: "1234567890-token".to_owned(),
         oauth_secret: "secret".to_owned(),
         pool: "search-pass".to_owned(),
         signup: Some(Box::new(crate::types::Signup::default())),
         ..crate::types::Session::default()
      };
      assert_eq!(pool.append_sessions(vec![phone.clone()]).await, 1);
      assert_eq!(pool.pending_filter_sync_ids().await, vec![8]);
      pool.mark_filters_cleared(8).await;
      assert!(pool.pending_filter_sync_ids().await.is_empty());
      phone.id = 9;
      phone.signup = None;
      assert_eq!(pool.append_sessions(vec![phone]).await, 1);
      assert!(pool.pending_filter_sync_ids().await.is_empty());

      fs::remove_file(path).await.unwrap();
   }

   #[test]
   fn oauth_percent_encoding_follows_rfc_5849() {
      assert_eq!(
         percent_encode("Ladies + Gentlemen"),
         "Ladies%20%2B%20Gentlemen"
      );
      assert_eq!(percent_encode("-._~"), "-._~");
      assert_eq!(percent_encode("☃"), "%E2%98%83");
   }

   #[test]
   fn oauth_parameters_sort_by_encoded_key_and_value() {
      let params = [
         ("b5", "="),
         ("a3", "a"),
         ("c@", ""),
         ("a2", "r b"),
         ("c2", ""),
         ("a3", "2 q"),
      ];
      assert_eq!(
         normalized_parameter_string(&params),
         "a2=r%20b&a3=2%20q&a3=a&b5=%3D&c%40=&c2="
      );
   }

   #[tokio::test]
   async fn appending_preserves_credentials_leases_and_parked_calls() {
      let pool = SessionPool::empty(1);
      let session = |line| serde_json::from_str(line).unwrap();
      assert_eq!(
         pool
            .append_sessions(vec![session(
               r#"{"id":1,"username":"first","kind":"cookie","auth_token":"a","ct0":"initial"}"#,
            )])
            .await,
         1
      );
      let first = pool.acquire("TweetDetail", None).await.unwrap();
      let original = pool.slots();
      let queued = pool.acquire_where("TweetDetail", None, |id| id == 1);
      tokio::pin!(queued);
      std::future::poll_fn(|cx| {
         assert!(queued.as_mut().poll(cx).is_pending());
         std::task::Poll::Ready(())
      })
      .await;
      assert_eq!(original[0].wanted.load(super::Ordering::Relaxed), 1);
      pool.hold_ct0(1, "fresh".to_owned());

      assert_eq!(
         pool
            .append_sessions(vec![
               session(r#"{"id":1,"username":"replacement","pool":"search","ct0":"stale"}"#),
               session(
                  r#"{"id":2,"username":"second","kind":"cookie","auth_token":"b","ct0":"initial"}"#
               ),
            ])
            .await,
         1
      );
      let after = pool.slots();
      assert!(std::sync::Arc::ptr_eq(&original[0], &after[0]));
      assert_eq!(pool.credentials(1).unwrap().username, "first");
      assert_eq!(pool.ct0(1).as_deref(), Some("fresh"));
      assert_eq!(after[0].permits.available_permits(), 0);
      assert_eq!(after[0].wanted.load(super::Ordering::Relaxed), 1);
      let second = pool.acquire("TweetDetail", None).await.unwrap();
      assert_eq!(second.id, 2);
      drop(first);
      assert_eq!(
         timeout(Duration::from_millis(200), queued)
            .await
            .unwrap()
            .unwrap()
            .id,
         1
      );
      assert_eq!(after[0].wanted.load(super::Ordering::Relaxed), 0);
   }

   #[tokio::test]
   async fn a_full_account_hands_the_next_call_over_immediately() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-spread-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"two","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 2).await.unwrap();

      let first = pool
         .acquire("TweetDetail", Some(SessionKind::Cookie))
         .await
         .unwrap();
      let other = if first.id == 1 { 2 } else { 1 };
      let second = pool
         .acquire_excluding("TweetDetail", Some(SessionKind::Cookie), Some(other))
         .await
         .unwrap();
      assert_eq!(first.id, second.id);

      let next = timeout(
         Duration::from_millis(50),
         pool.acquire("TweetDetail", Some(SessionKind::Cookie)),
      )
      .await
      .expect("a full account should be skipped, not waited on")
      .unwrap();
      assert_eq!(next.id, other);

      drop(first);
      drop(second);
      drop(next);
      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn the_account_with_the_most_remaining_goes_next() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-richest-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"two","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      pool
         .update_session_limit(1, "TweetDetail", 50, 3, reset)
         .await;
      pool
         .update_session_limit(2, "TweetDetail", 50, 40, reset)
         .await;
      let got = pool
         .acquire("TweetDetail", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(got.id, 2, "the fuller account is used before the thin one");

      pool
         .update_session_limit(2, "TweetDetail", 50, 1, reset)
         .await;
      let next = pool
         .acquire("TweetDetail", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(
         next.id, 1,
         "the account with more calls left is still preferred"
      );

      drop(got);
      drop(next);
      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_full_pool_takes_whichever_account_frees() {
      let path = env::temp_dir().join(format!("teapot-session-pool-frees-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"two","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 1).await.unwrap();
      let first = pool
         .acquire("TweetDetail", Some(SessionKind::Cookie))
         .await
         .unwrap();
      let second = pool
         .acquire("TweetDetail", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_ne!(first.id, second.id);

      let waiting_pool = pool.clone();
      let waiting = tokio::spawn(async move {
         waiting_pool
            .acquire("TweetDetail", Some(SessionKind::Cookie))
            .await
      });
      tokio::time::sleep(Duration::from_millis(30)).await;
      let freed = second.id;
      drop(second);
      let woke = timeout(Duration::from_millis(200), waiting)
         .await
         .expect("a free account should be taken without waiting out another call")
         .unwrap()
         .unwrap();
      assert_eq!(woke.id, freed);

      drop(first);
      drop(woke);
      fs::remove_file(path).await.unwrap();
   }

   /// Two accounts, one slot each. Account 1 cannot look up profiles.
   async fn profile_pool(name: &str) -> (SessionPool, std::path::PathBuf) {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-{name}-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"two","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 1).await.unwrap();
      pool.mark_refused(1, "x/UserByScreenName").await;
      (pool, path)
   }

   #[tokio::test]
   async fn a_release_wakes_a_call_that_can_use_that_account() {
      let (pool, path) = profile_pool("own-wake").await;
      let lookup = pool.acquire("x/UserByScreenName", None).await.unwrap();
      assert_eq!(lookup.id, 2);
      let detail = pool.acquire("x/TweetDetail", None).await.unwrap();
      assert_eq!(detail.id, 1);

      // Parked first, on account 2 only. One shared wake-up went to it when
      // account 1 freed, and the call that could use account 1 slept on.
      let profile_pool = pool.clone();
      let profile =
         tokio::spawn(async move { profile_pool.acquire("x/UserByScreenName", None).await });
      tokio::time::sleep(Duration::from_millis(30)).await;
      let detail_pool = pool.clone();
      let next_detail =
         tokio::spawn(async move { detail_pool.acquire("x/TweetDetail", None).await });
      tokio::time::sleep(Duration::from_millis(30)).await;

      drop(detail);
      let next_detail = timeout(Duration::from_millis(300), next_detail)
         .await
         .expect("the call that can use the freed account is the one woken")
         .unwrap()
         .unwrap();
      assert_eq!(next_detail.id, 1);
      assert!(!profile.is_finished(), "account 2 is still mid-call");

      drop(lookup);
      let profile = timeout(Duration::from_millis(300), profile)
         .await
         .expect("account 2 freeing wakes the profile lookup")
         .unwrap()
         .unwrap();
      assert_eq!(profile.id, 2);

      drop(next_detail);
      drop(profile);
      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_new_call_leaves_the_account_a_parked_call_waits_on() {
      let (pool, path) = profile_pool("held").await;
      let lookup = pool.acquire("x/UserByScreenName", None).await.unwrap();
      let detail = pool.acquire("x/TweetDetail", None).await.unwrap();

      let profile_pool = pool.clone();
      let profile =
         tokio::spawn(async move { profile_pool.acquire("x/UserByScreenName", None).await });
      tokio::time::sleep(Duration::from_millis(30)).await;

      // Account 2 frees while the profile lookup is still parked on it. A
      // call that could go anywhere does not take the only account the
      // lookup can use.
      drop(lookup);
      let barged = pool.acquire_free("x/TweetDetail", None).await.unwrap();
      assert!(barged.is_none(), "account 2 is held for the parked lookup");

      let profile = timeout(Duration::from_millis(300), profile)
         .await
         .expect("the parked lookup gets the account it waited on")
         .unwrap()
         .unwrap();
      assert_eq!(profile.id, 2);

      drop(detail);
      drop(profile);
      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_free_pick_steps_aside_instead_of_queueing() {
      let path = env::temp_dir().join(format!("teapot-session-pool-free-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 1).await.unwrap();

      let held = pool.acquire_free("x/UserTweets", None).await.unwrap();
      assert!(held.is_some(), "an idle account is taken at once");
      let busy = timeout(
         Duration::from_millis(50),
         pool.acquire_free("x/UserTweets", None),
      )
      .await
      .expect("a busy pool answers at once instead of waiting for the call to end")
      .unwrap();
      assert!(busy.is_none());

      drop(held);
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      pool
         .update_session_limit(1, "x/UserTweets", 50, 0, reset)
         .await;
      assert!(matches!(
         pool.acquire_free("x/UserTweets", None).await,
         Err(Error::RateLimited)
      ));

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_call_stuck_behind_a_held_account_is_turned_away_not_kept() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-shed-wait-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 1).await.unwrap();

      let held = pool.acquire("x/UserByScreenName", None).await.unwrap();
      let started = Instant::now();
      let waited = timeout(
         MAX_PARK + Duration::from_secs(1),
         pool.acquire("x/UserByScreenName", None),
      )
      .await
      .expect("a parked call gives up at its limit instead of the page timeout");
      assert!(matches!(waited, Err(Error::TransientUpstream)));
      assert!(started.elapsed() >= MAX_PARK);

      drop(held);
      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_line_too_long_to_clear_is_not_joined() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-shed-line-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 1).await.unwrap();

      let held = pool.acquire("x/UserByScreenName", None).await.unwrap();
      let parked = (0..QUEUE_PER_SLOT)
         .map(|_| {
            let pool = pool.clone();
            tokio::spawn(async move { pool.acquire("x/UserByScreenName", None).await })
         })
         .collect::<Vec<_>>();
      tokio::time::sleep(Duration::from_millis(50)).await;

      let late = timeout(
         Duration::from_millis(100),
         pool.acquire("x/UserByScreenName", None),
      )
      .await
      .expect("a full line answers at once");
      assert!(matches!(late, Err(Error::TransientUpstream)));

      // The calls already in line still get the account as it frees.
      drop(held);
      timeout(Duration::from_millis(500), async {
         while !parked.iter().any(tokio::task::JoinHandle::is_finished) {
            tokio::time::sleep(Duration::from_millis(5)).await;
         }
      })
      .await
      .expect("a parked call is woken when the account frees");
      for task in parked {
         task.abort();
      }
      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn pool_filters_kinds_rotates_and_enforces_concurrency() {
      let path = env::temp_dir().join(format!("teapot-session-pool-{}.jsonl", process::id()));
      let sessions = concat!(
         r#"{"id":1,"username":"cookie","kind":"cookie","auth_token":"a","ct0":"c"}"#,
         "\n",
         r#"{"id":2,"username":"oauth-one","kind":"oauth","oauth_token":"a","oauth_secret":"s"}"#,
         "\n",
         r#"{"id":3,"username":"oauth-two","kind":"oauth","oauth_token":"b","oauth_secret":"t"}"#,
         "\n"
      );
      fs::write(&path, sessions).await.unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 1).await.unwrap();

      let cookie = pool
         .acquire("cookie-api", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(cookie.id, 1);
      assert!(
         timeout(
            Duration::from_millis(10),
            pool.acquire("cookie-api", Some(SessionKind::Cookie)),
         )
         .await
         .is_err()
      );
      drop(cookie);

      let first = pool
         .acquire("oauth-api", Some(SessionKind::OAuth))
         .await
         .unwrap();
      let first_id = first.id;
      drop(first);
      let second = pool
         .acquire("oauth-api", Some(SessionKind::OAuth))
         .await
         .unwrap();
      assert_ne!(first_id, second.id);

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_spent_window_is_not_handed_out_again() {
      // Keep the test from flushing into the live session-limits file.
      // The setter is process-global; this binary is the test run, not teapot.
      let path = env::temp_dir().join(format!("teapot-session-pool-spend-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"cookie","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 1).await.unwrap();
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 3600;
      pool
         .update_session_limit(1, "UserTweets", 50, 1, reset)
         .await;

      let held = pool
         .acquire("UserTweets", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(held.id, 1);
      let next = pool.acquire("UserTweets", Some(SessionKind::Cookie)).await;
      assert!(matches!(next, Err(Error::RateLimited)));
      drop(held);

      pool.update_session_limit(1, "Other", 50, 5, reset).await;
      let held = pool
         .acquire("Other", Some(SessionKind::Cookie))
         .await
         .unwrap();
      let waiting_pool = pool.clone();
      let waiting = tokio::spawn(async move {
         waiting_pool
            .acquire("Other", Some(SessionKind::Cookie))
            .await
      });
      tokio::time::sleep(Duration::from_millis(30)).await;
      pool.mark_endpoint_limited(1, "Other").await;
      drop(held);
      let woke = timeout(Duration::from_millis(500), waiting)
         .await
         .unwrap()
         .unwrap();
      assert!(matches!(woke, Err(Error::RateLimited)));

      fs::remove_file(path).await.unwrap();
   }

   /// A pool with no quota left used to write a warning for every call it
   /// turned away. The first one says so, with where the accounts stand, and
   /// the rest are counted for the next line.
   #[tokio::test]
   async fn a_pool_out_of_quota_says_so_once_and_counts_the_calls_it_turns_away() {
      let api = super::super::endpoints::GRAPH_USER;
      let pool = SessionPool::empty(2);
      let accounts = [(1_i64, ""), (2, ""), (3, ""), (4, "search")]
         .into_iter()
         .map(|(id, kept_for)| {
            crate::types::Session {
               id,
               username: format!("account_{id}"),
               kind: SessionKind::Cookie,
               auth_token: format!("a{id}"),
               ct0: format!("c{id}"),
               pool: kept_for.to_owned(),
               ..crate::types::Session::default()
            }
         })
         .collect::<Vec<_>>();
      assert_eq!(pool.append_sessions(accounts).await, 4);
      // Account 1 sits out a bare 429, account 2 has used its window up, and
      // X refuses account 3 the call. Account 4 is kept for search, so it is
      // not one a profile lookup could have been given.
      assert_eq!(pool.rest_endpoint(1, api).await, Some(120));
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      pool.update_session_limit(2, api, 150, 0, reset).await;
      pool.mark_refused(3, api).await;

      for _ in 0..50 {
         assert!(matches!(
            pool.acquire(api, None).await,
            Err(Error::RateLimited)
         ));
      }
      // The first of them said so. The other 49 are what the next line
      // carries, once the wait is long over.
      let later = Instant::now() + Duration::from_hours(1);
      assert_eq!(pool.queue.note_dry_at(api, later), Some(49));

      // What a line says of the accounts. The search account is not among
      // them, and neither is one the call was not allowed to take.
      let sessions = pool.slots();
      let all = pool.count_for_call(&sessions, &|_| api, None, &|_| true, false);
      assert_eq!((all.free, all.busy, all.held), (0, 0, 0));
      assert_eq!((all.resting, all.spent, all.out), (1, 1, 1));
      let allowed = pool.count_for_call(&sessions, &|_| api, None, &|id| id != 1, false);
      assert_eq!(
         (allowed.resting, allowed.spent, allowed.out),
         (0, 1, 1),
         "account 1 was not the call's to take"
      );
   }

   #[tokio::test]
   async fn a_refused_operation_skips_that_account_only() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-refused-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"blocked","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"fine","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      pool.mark_verified(2, "old-id/SearchTimeline").await;
      pool.mark_refused(1, "old-id/SearchTimeline").await;

      for _ in 0..4 {
         let lease = pool
            .acquire("new-id/SearchTimeline", Some(SessionKind::Cookie))
            .await
            .unwrap();
         assert_eq!(lease.id, 2);
      }
      // Account 1 was refused before it was reserved, so it stays a viewer.
      // Account 2 can search and is no longer available for views.
      assert_eq!(pool.available_for("new-id/SearchTimeline").await, 1);
      assert_eq!(pool.available_for("x/UserTweets").await, 1);

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn accounts_known_to_search_go_first() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-verified-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"new","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"known","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n",
            r#"{"id":3,"username":"new-too","kind":"cookie","auth_token":"e","ct0":"f"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      pool.mark_verified(2, "a/SearchTimeline").await;
      assert_eq!(
         pool.unchecked_for("b/SearchTimeline").await,
         Vec::<i64>::new()
      );

      for _ in 0..5 {
         let lease = pool
            .acquire("b/SearchTimeline", Some(SessionKind::Cookie))
            .await
            .unwrap();
         assert_eq!(lease.id, 2);
      }
      // The account that can search is no longer in the view pool.
      assert!(
         pool
            .acquire("x/UserTweets", Some(SessionKind::Cookie))
            .await
            .is_err()
            || pool
               .acquire_excluding("x/UserTweets", Some(SessionKind::Cookie), Some(2))
               .await
               .unwrap()
               .id
               != 2
      );
      let view = pool
         .acquire("x/UserTweets", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_ne!(view.id, 2);
      drop(view);
      assert!(
         pool
            .acquire_excluding("b/SearchTimeline", Some(SessionKind::Cookie), Some(2))
            .await
            .is_err()
      );

      pool.mark_refused(2, "b/SearchTimeline").await;
      assert!(pool.unchecked_for("b/SearchTimeline").await.is_empty());
      assert!(
         pool
            .acquire("b/SearchTimeline", Some(SessionKind::Cookie))
            .await
            .is_err()
      );
      // A refused search account is not put back into views. Mixing it back
      // is how a search suspension spreads to the accounts people browse with.
      for _ in 0..4 {
         let back = pool
            .acquire("x/UserTweets", Some(SessionKind::Cookie))
            .await
            .unwrap();
         assert_ne!(back.id, 2);
      }

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn ambiguous_search_404_quarantines_once_and_only_confirmation_moves_the_account() {
      let path = env::temp_dir().join(format!("teapot-search-404-{}.jsonl", process::id()));
      let search = "id/SearchTimeline";
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"first","kind":"cookie","auth_token":"a","ct0":"c","pool":"search"}"#,
            "\n",
            r#"{"id":2,"username":"second","kind":"cookie","auth_token":"b","ct0":"d","pool":"search"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let (first, duplicate) = tokio::join!(pool.record_search_404(1), pool.record_search_404(1));
      assert_ne!(first, duplicate);
      pool.mark_verified(1, search).await;
      assert!(pool.acquire_id(1, search).await.is_err());
      assert!(pool.acquire_id(1, "id/UserTweets").await.is_err());
      assert!(pool.acquire_id(1, "account/settings").await.is_ok());
      assert!(
         pool
            .acquire_id(1, crate::api::android::SETTINGS_KEY)
            .await
            .is_ok()
      );
      assert_eq!(pool.acquire_id(2, search).await.unwrap().id, 2);
      assert!(pool.acquire(search, None).await.is_err());
      assert!(pool.acquire_free(search, None).await.is_err());
      assert!(pool.try_acquire_where(search, None, |_| true).is_none());
      pool.mark_verified(2, search).await;
      assert_eq!(pool.acquire(search, None).await.unwrap().id, 2);
      pool
         .demote_to_view(
            2,
            Some(crate::stats::Restriction::SearchBanned),
            "search refused",
         )
         .await;
      assert!(pool.acquire(search, None).await.is_err());
      assert!(pool.acquire_id(2, search).await.is_err());

      assert!(pool.acquire_id(1, search).await.is_err());
      assert!(pool.acquire_id(1, "id/UserTweets").await.is_err());
      pool.slot(1).unwrap().write_limits(|lim| {
         lim.search_404_at = Some(0);
         lim.refused_ops.clear();
      });
      assert!(pool.acquire_id(1, search).await.is_ok());
      pool
         .demote_to_view(
            1,
            Some(crate::stats::Restriction::SearchBanned),
            "search refused",
         )
         .await;
      assert!(
         pool
            .slots()
            .iter()
            .all(|slot| slot.read_limits().search_banned)
      );

      let reloaded = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      for pool in [&pool, &reloaded] {
         for id in [1, 2] {
            assert!(pool.acquire_id(id, search).await.is_err());
            assert!(pool.acquire_id(id, "id/UserTweets").await.is_ok());
         }
      }
      fs::remove_file(path).await.unwrap();
   }

   /// A refused settings write is not a verdict on search.
   ///
   /// X answers `account/settings` with 403 code 64 for accounts that search
   /// fine — 10 out of 10 sampled answered `SearchTimeline` with 200 and posts.
   /// Reading that refusal as "suspended" took 2,000 accounts out of the search
   /// pool and left the site returning rate-limit errors with nothing left to
   /// search with. Only a real data call may bench an account.
   #[tokio::test]
   async fn a_refused_settings_write_does_not_take_the_account_out_of_search() {
      let path = env::temp_dir().join(format!("teapot-settings-probe-{}.jsonl", process::id()));
      fs::write(
         &path,
         r#"{"id":1,"username":"searching","kind":"cookie","auth_token":"a","ct0":"c","pool":"search"}
"#,
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let search = "id/SearchTimeline";
      pool.mark_verified(1, search).await;

      pool
         .note_suspended(
            1,
            SuspensionProbe::Settings,
            None,
            "Settings write refused: account suspended",
         )
         .await;

      // It keeps searching, which is the whole point.
      assert!(pool.acquire_id(1, search).await.is_ok());
      // The write is paced instead, so the rescan does not repeat it today.
      let slot = pool.slot(1).unwrap();
      let lim = slot.read_limits();
      assert!(lim.filters_failed);
      assert!(lim.filters_retry_at > 0);
      // And no search verdict was written at all.
      assert!(!lim.suspended);
      assert!(!lim.search_banned);
      assert!(lim.search_only);
      drop(lim);

      // By contrast, a phone-signup OAuth account has no web fallback: if X
      // refuses its settings write as suspended, it moves out of search-pass
      // into the public suspended view pool automatically.
      let phone = crate::types::Session {
         id: 2,
         username: "phone".to_owned(),
         kind: SessionKind::OAuth,
         oauth_token: "1234567890-tok".to_owned(),
         oauth_secret: "secret".to_owned(),
         pool: "search-pass".to_owned(),
         signup: Some(Box::new(crate::types::Signup::default())),
         ..crate::types::Session::default()
      };
      assert_eq!(pool.append_sessions(vec![phone]).await, 1);
      pool.mark_verified(2, crate::api::android::SEARCH_KEY).await;
      pool
         .note_suspended(
            2,
            SuspensionProbe::Settings,
            None,
            "Settings write refused: account suspended",
         )
         .await;
      let state = pool.account_state(2).await.unwrap();
      assert_eq!(state.pool, "view");
      assert!(state.suspended);
      assert!(state.search_banned);
      assert!(state.filters_failed);
      assert_eq!(state.filters_retry_at, i64::MAX);

      fs::remove_file(path).await.unwrap();
   }

   /// A refused data call does bench the account: X said it may not act on the
   /// path the caller asked for, which is a real verdict.
   #[tokio::test]
   async fn a_refused_search_call_moves_the_account_to_the_view_pool() {
      let path = env::temp_dir().join(format!("teapot-data-probe-{}.jsonl", process::id()));
      fs::write(
         &path,
         r#"{"id":1,"username":"searching","kind":"cookie","auth_token":"a","ct0":"c","pool":"search"}
"#,
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let search = "id/SearchTimeline";
      pool.mark_verified(1, search).await;

      pool
         .note_suspended(1, SuspensionProbe::Data, None, "Account suspended")
         .await;

      assert!(pool.acquire_id(1, search).await.is_err());
      assert!(pool.acquire_id(1, "id/UserTweets").await.is_err());
      // Kept for read-only endpoints X still answers for suspended accounts.
      assert!(pool.acquire_id(1, "id/UserResultByIdQuery").await.is_ok());
      let slot = pool.slot(1).unwrap();
      let lim = slot.read_limits();
      assert!(lim.suspended);
      assert!(lim.search_banned);
      assert!(!lim.retired);
      drop(lim);

      fs::remove_file(path).await.unwrap();
   }

   /// X refuses a suspended account every community call and still shows it
   /// profiles. That refusal marks the account and costs it nothing else.
   #[tokio::test]
   async fn a_refused_community_call_keeps_the_account_for_everything_else() {
      let path = env::temp_dir().join(format!("teapot-community-probe-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"suspended","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"healthy","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let community = "id/CommunityQuery";
      let members = "id/membersSliceTimeline_Query";
      let profile = "id/UserResultByIdQuery";

      // A community page asks two things at once, and both can land on the
      // same account: two refusals, one after the other.
      for _ in 0..2 {
         pool
            .note_suspended(
               1,
               SuspensionProbe::Communities,
               None,
               "Community call refused (code 64)",
            )
            .await;
      }
      let slot = pool.slot(1).unwrap();
      let lim = slot.read_limits();
      assert!(lim.suspended);
      assert!(!lim.retired);
      drop(lim);

      // It is not handed another community call...
      assert!(matches!(
         pool.acquire_id(1, community).await,
         Err(Error::NoSessions)
      ));
      assert!(matches!(
         pool.acquire_id(1, members).await,
         Err(Error::NoSessions)
      ));
      // ...the account X has not refused takes them...
      for api in [community, members, community] {
         let lease = pool.acquire(api, None).await.expect("a healthy account");
         assert_eq!(lease.id, 2, "{api}");
      }
      // ...and the suspended one goes on reading profiles.
      drop(
         pool
            .acquire_id(1, profile)
            .await
            .expect("still reads profiles"),
      );

      // A read X refuses is still what retires a suspended account.
      pool
         .note_suspended(1, SuspensionProbe::Data, None, "Account suspended")
         .await;
      assert!(pool.slot(1).unwrap().read_limits().retired);
      assert!(matches!(
         pool.acquire_id(1, profile).await,
         Err(Error::NoSessions)
      ));
      // With no account left that X shows communities, the pool says what it
      // says of any call nobody has room for, and profiles go on being read.
      pool
         .note_suspended(
            2,
            SuspensionProbe::Communities,
            None,
            "Community call refused (code 64)",
         )
         .await;
      assert!(matches!(
         pool.acquire(community, None).await,
         Err(Error::RateLimited)
      ));
      let lease = pool
         .acquire(profile, None)
         .await
         .expect("a reading account");
      assert_eq!(lease.id, 2);

      fs::remove_file(path).await.unwrap();
   }

   /// An account known to be suspended is never tried on a list, by any of
   /// the ways a call gets an account: the first pick, the replacement after
   /// a failure, the second copy of a slow call, or by name.
   #[tokio::test]
   async fn a_suspended_account_is_never_handed_a_list_call() {
      let path = env::temp_dir().join(format!("teapot-list-probe-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"suspended","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"healthy","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n",
            r#"{"id":3,"username":"spare","kind":"cookie","auth_token":"e","ct0":"f"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let lists = [
         "id/ListLatestTweetsTimeline",
         "id/ListByRestId",
         "id/ListBySlug",
         "id/ListMembers",
         "id/UserByScreenName",
         "id/UserTweets",
         "id/UserTweetsAndReplies",
         "id/TweetDetail",
      ];
      let profile = "id/UserResultByIdQuery";
      // Whether an account is marked suspended, and whether it is retired.
      let marks = |id: i64| {
         let slot = pool.slot(id).unwrap();
         let lim = slot.read_limits();
         (lim.suspended, lim.retired)
      };

      // Before anything is known, every account may read a list.
      for api in lists {
         assert_eq!(pool.available_for(api).await, 3, "{api}");
         drop(pool.acquire_id(1, api).await.expect("not yet suspended"));
      }

      // The pool learns of the suspension from a read X refused.
      pool
         .note_suspended(1, SuspensionProbe::Data, None, "Account suspended")
         .await;
      assert_eq!(marks(1), (true, false));

      for api in lists {
         assert!(
            matches!(pool.acquire_id(1, api).await, Err(Error::NoSessions)),
            "{api}"
         );
         assert_eq!(pool.available_for(api).await, 2, "{api}");
         // More picks than there are accounts, so rotation comes round to it.
         for _ in 0..9 {
            let lease = pool.acquire(api, None).await.expect("a healthy account");
            assert_ne!(lease.id, 1, "{api}");
         }
         // The replacement after account 2 failed the call.
         let replacement = pool
            .acquire_where(api, None, |id| id != 2)
            .await
            .expect("the spare account");
         assert_eq!(replacement.id, 3, "{api}");
         drop(replacement);
         // The second copy of a slow call.
         let hedge = pool
            .try_acquire_where(api, None, |id| id != 2)
            .expect("the spare account");
         assert_eq!(hedge.id, 3, "{api}");
         drop(hedge);
         let free = pool
            .acquire_free(api, None)
            .await
            .expect("a free account")
            .expect("a free account");
         assert_ne!(free.id, 1, "{api}");
         drop(free);
         // No replacement is promised when the suspended one is all that is left.
         assert!(
            !pool.has_unlimited_excluding(api, None, &[2, 3]).await,
            "{api}"
         );
         assert!(pool.has_unlimited_excluding(api, None, &[2]).await, "{api}");
         assert!(
            matches!(
               pool.acquire_where(api, None, |id| id == 1).await,
               Err(Error::RateLimited)
            ),
            "{api}"
         );
         assert!(
            pool.try_acquire_where(api, None, |id| id == 1).is_none(),
            "{api}"
         );
      }
      // It goes on reading profiles.
      drop(
         pool
            .acquire_id(1, profile)
            .await
            .expect("still reads profiles"),
      );

      // A list call X refuses marks the account and costs it nothing else,
      // however many of them were in flight.
      for _ in 0..2 {
         pool
            .note_suspended(
               2,
               SuspensionProbe::Lists,
               None,
               "List call refused (code 64)",
            )
            .await;
      }
      assert_eq!(marks(2), (true, false));
      for api in lists {
         let lease = pool.acquire(api, None).await.expect("the spare account");
         assert_eq!(lease.id, 3, "{api}");
      }
      drop(
         pool
            .acquire_id(2, profile)
            .await
            .expect("still reads profiles"),
      );

      fs::remove_file(path).await.unwrap();
   }

   /// The reverse of the test above. The degraded search fallback is asked
   /// of suspended accounts only, by every way a call gets an account, and
   /// the dashboard's record of who was answered says which they were.
   #[tokio::test]
   async fn the_degraded_search_is_only_ever_leased_to_a_suspended_account() {
      let path = env::temp_dir().join(format!("teapot-degraded-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"suspended","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"healthy","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n",
            r#"{"id":3,"username":"spare","kind":"cookie","auth_token":"e","ct0":"f"}"#,
            "\n",
            r#"{"id":4,"username":"searching","kind":"cookie","auth_token":"g","ct0":"h","pool":"search"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let degraded = [
         super::super::endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH,
         super::super::endpoints::GRAPH_GLOBAL_COMMUNITIES_SEARCH_LATEST,
      ];

      // With no suspended account, nobody is leased for it, whoever asks and
      // however: a working account is not a stand-in.
      assert!(pool.suspended_session_ids().is_empty());
      for api in degraded {
         assert_eq!(pool.available_for(api).await, 0, "{api}");
         assert!(pool.acquire(api, None).await.is_err(), "{api}");
         assert!(
            pool.acquire_where(api, None, |_| true).await.is_err(),
            "{api}"
         );
         assert!(
            pool.try_acquire_where(api, None, |_| true).is_none(),
            "{api}"
         );
         assert!(
            !matches!(pool.acquire_free(api, None).await, Ok(Some(_))),
            "{api}"
         );
         assert!(!pool.has_unlimited_excluding(api, None, &[]).await, "{api}");
         for id in 1..=4 {
            assert!(pool.acquire_id(id, api).await.is_err(), "{api} {id}");
         }
      }

      pool
         .note_suspended(1, SuspensionProbe::Data, None, "Account suspended")
         .await;
      assert_eq!(pool.suspended_session_ids(), [1]);
      assert_eq!(pool.is_suspended(1), Some(true));
      assert_eq!(pool.is_suspended(2), Some(false));
      assert_eq!(pool.is_suspended(99), None);

      for api in degraded {
         assert_eq!(pool.available_for(api).await, 1, "{api}");
         // More picks than there are accounts: rotation never leaves it.
         for _ in 0..9 {
            let lease = pool
               .acquire(api, None)
               .await
               .expect("the suspended account");
            assert_eq!(lease.id, 1, "{api}");
         }
         let free = pool
            .acquire_free(api, None)
            .await
            .expect("a free account")
            .expect("a free account");
         assert_eq!(free.id, 1, "{api}");
         drop(free);
         drop(pool.acquire_id(1, api).await.expect("by name"));
         // A caller that asks for anyone but the suspended account gets
         // nobody, not a working one.
         assert!(
            pool.acquire_where(api, None, |id| id != 1).await.is_err(),
            "{api}"
         );
         assert!(
            pool.try_acquire_where(api, None, |id| id != 1).is_none(),
            "{api}"
         );
         assert!(!pool.has_unlimited_excluding(api, None, &[1]).await, "{api}");
         for id in 2..=4 {
            assert!(pool.acquire_id(id, api).await.is_err(), "{api} {id}");
         }
      }
      // The working accounts go on with what they did before.
      drop(
         pool
            .acquire_id(2, "id/UserTweets")
            .await
            .expect("still reads profiles"),
      );

      // Nobody has been answered yet, and one account could be asked.
      let audit = pool.degraded_search_audit();
      assert_eq!((audit.able, audit.answered), (1, 0));
      assert!(audit.not_suspended.is_empty());

      // X answers the suspended account, which writes its window. A working
      // account holding one too is what the dashboard is there to show: here,
      // one that was restored after it was used.
      let answered = |id: i64, api: &str| {
         pool
            .slot(id)
            .unwrap()
            .write_limits(|lim| lim.update_limit(api, 50, 49, i64::MAX));
      };
      answered(1, degraded[1]);
      answered(2, degraded[0]);
      let audit = pool.degraded_search_audit();
      assert_eq!(
         (audit.able, audit.answered, audit.answered_suspended),
         (1, 2, 1)
      );
      assert_eq!(audit.answered_not_suspended(), 1);
      assert_eq!(audit.not_suspended, [super::AccountMark {
         id:        2,
         username:  "healthy".to_owned(),
         suspended: false,
      }]);

      // The call log is checked against the same marks.
      let used = pool.used_accounts(&[1, 2, 99]);
      assert_eq!((used.suspended, used.not_suspended, used.gone), (1, 1, 1));
      assert_eq!(used.named.len(), 1);
      assert_eq!(used.named[0].id, 2);
      let marks = pool.account_marks(&[1, 2, 99]);
      assert_eq!(marks.len(), 2);
      assert!(marks[&1].suspended);
      assert_eq!(marks[&1].username, "suspended");
      assert!(!marks[&2].suspended);

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_suspended_search_account_moves_to_the_view_pool_and_stays_usable() {
      let path = env::temp_dir().join(format!("teapot-suspend-view-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"searching","kind":"cookie","auth_token":"a","ct0":"c","pool":"search"}"#,
            "\n",
            r#"{"id":2,"username":"viewing","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let search = "id/SearchTimeline";

      // The search account is reserved for search, so it never takes a view call.
      assert!(pool.acquire_id(1, "id/UserTweets").await.is_err());

      pool
         .demote_to_view(1, None, "Account suspended; moved to the view pool")
         .await;

      // It leaves search for good...
      assert!(pool.acquire_id(1, search).await.is_err());
      assert!(pool.acquire(search, None).await.is_err());
      // ...and the view pool picks it up, which is the point of keeping it.
      assert!(pool.acquire_id(1, "id/UserTweets").await.is_ok());

      // A view account that is refused keeps working for reads; the verdict is
      // already on record as `search_banned`, and no store write is spent on an
      // account that is already in the pool it would move to.
      pool
         .demote_to_view(2, None, "Account suspended; moved to the view pool")
         .await;
      assert!(pool.slot(2).unwrap().read_limits().search_banned);
      assert!(pool.acquire_id(2, "id/UserTweets").await.is_ok());

      // The split survives a restart.
      let reloaded = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      assert!(reloaded.acquire_id(1, search).await.is_err());
      assert!(reloaded.acquire_id(1, "id/UserTweets").await.is_ok());

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_spare_account_is_not_waited_for_behind_a_queued_first_copy() {
      let path = env::temp_dir().join(format!("teapot-session-pool-spare-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"two","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();

      // Holding account 1's per-slot lock never blocks a hedge from claiming
      // account 2.
      let slot1 = pool.slot(1).unwrap();
      let busy1 = slot1.limits.write().unwrap();
      let spare = pool
         .try_acquire_where("TweetDetail", Some(SessionKind::Cookie), |id| id != 1)
         .expect("a free spare on another account does not wait on account 1");
      assert_eq!(spare.id, 2);
      drop(spare);
      drop(busy1);

      // Holding account 2's per-slot lock makes `try_acquire_where` return
      // `None` immediately rather than blocking on it.
      let slot2 = pool.slot(2).unwrap();
      let busy2 = slot2.limits.write().unwrap();
      assert!(
         pool
            .try_acquire_where("TweetDetail", Some(SessionKind::Cookie), |id| id != 1)
            .is_none()
      );
      drop(busy2);
      let spare = pool
         .try_acquire_where("TweetDetail", Some(SessionKind::Cookie), |id| id != 1)
         .expect("a free spare once its slot lock is free");
      assert_eq!(spare.id, 2);

      drop(spare);
      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn accounts_on_a_slow_exit_go_after_the_quick_ones() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-slow-exit-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"far","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"near","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n",
            r#"{"id":3,"username":"near-too","kind":"cookie","auth_token":"e","ct0":"f"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      assert_eq!(pool.mark_slow_exits(|id| id == 1), 1);

      // Known windows: quick exits with at least SLOW_EXIT_FAST_FLOOR calls
      // stay strictly ahead of slow exits, and the slow exit's 40 calls rank
      // as 10 (discounted by SLOW_EXIT_DISCOUNT = 4).
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      pool
         .update_session_limit(1, "UserTweets", 50, 40, reset)
         .await;
      pool
         .update_session_limit(2, "UserTweets", 50, 25, reset)
         .await;
      pool
         .update_session_limit(3, "UserTweets", 50, 10, reset)
         .await;
      let fuller_quick = pool
         .acquire("UserTweets", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(fuller_quick.id, 2);
      drop(fuller_quick);
      pool
         .update_session_limit(2, "UserTweets", 50, 15, reset)
         .await;
      let still_quick = pool
         .acquire("UserTweets", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(
         still_quick.id, 2,
         "a quick exit with ample budget still beats a slow exit"
      );
      drop(still_quick);
      pool
         .update_session_limit(2, "UserTweets", 50, 4, reset)
         .await;
      pool
         .update_session_limit(3, "UserTweets", 50, 3, reset)
         .await;
      let slow_fullest = pool
         .acquire("UserTweets", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(
         slow_fullest.id, 1,
         "a slow exit still serves once the quick ones run low"
      );
      drop(slow_fullest);

      // No window yet: the slow exit's warm connection loses to a quick exit.
      pool.update_session_limit(1, "Other", 50, 50, 0).await;
      pool.slots()[1]
         .last_active
         .store(0, super::Ordering::Relaxed);
      pool.slots()[2]
         .last_active
         .store(0, super::Ordering::Relaxed);
      for _ in 0..4 {
         let unmeasured = pool
            .acquire("TweetDetail", Some(SessionKind::Cookie))
            .await
            .unwrap();
         assert_ne!(unmeasured.id, 1);
      }

      // A hedge wants the quickest path, whatever is left.
      pool
         .update_session_limit(1, "TweetDetail", 150, 140, reset)
         .await;
      pool
         .update_session_limit(2, "TweetDetail", 150, 30, reset)
         .await;
      let spare = pool
         .try_acquire_where("TweetDetail", Some(SessionKind::Cookie), |id| id != 3)
         .unwrap();
      assert_eq!(spare.id, 2);
      drop(spare);

      assert_eq!(pool.mark_slow_exits(|_| false), 0);
      let caught_up = pool
         .acquire("UserTweets", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(
         caught_up.id, 1,
         "back in step, the fullest account goes first again"
      );
      drop(caught_up);

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_warm_account_beats_a_cold_one_for_a_new_endpoint_and_hedge() {
      let path = env::temp_dir().join(format!("teapot-session-pool-warm-{}.jsonl", process::id()));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"cold","kind":"cookie","auth_token":"a","ct0":"c"}"#,
            "\n",
            r#"{"id":2,"username":"warm","kind":"cookie","auth_token":"b","ct0":"d"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      // Session 2 just answered `UserByScreenName`, so its HTTP/2 connection is warm.
      pool
         .update_session_limit(2, "UserByScreenName", 95, 94, reset)
         .await;

      // For `UserTweets` (where both have Unknown headroom), the warm session wins.
      for _ in 0..4 {
         let lease = pool
            .acquire("UserTweets", Some(SessionKind::Cookie))
            .await
            .unwrap();
         assert_eq!(lease.id, 2);
      }

      // And for a hedge (`try_acquire_where`), a warm Safe session beats a cold Safe
      // session.
      pool
         .update_session_limit(1, "TweetDetail", 150, 140, reset)
         .await;
      pool.slots()[0]
         .last_active
         .store(0, super::Ordering::Relaxed);
      pool
         .update_session_limit(2, "TweetDetail", 150, 100, reset)
         .await;
      let spare = pool
         .try_acquire_where("TweetDetail", Some(SessionKind::Cookie), |_| true)
         .unwrap();
      assert_eq!(spare.id, 2);
      drop(spare);

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn a_warm_account_with_headroom_beats_a_cold_one_on_fresh_acquire() {
      let pool = SessionPool::empty(4);
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "cold".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a".to_owned(),
            ct0: "c".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "warm".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "b".to_owned(),
            ct0: "d".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 2);

      pool
         .update_session_limit(1, "TweetDetail", 150, 140, reset)
         .await;
      pool.slots()[0]
         .last_active
         .store(0, super::Ordering::Relaxed);
      pool
         .update_session_limit(2, "TweetDetail", 150, 20, reset)
         .await;

      let warm = pool
         .acquire("TweetDetail", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(
         warm.id, 2,
         "warm connection with >= WARM_HEADROOM_FLOOR calls beats cold account"
      );
      drop(warm);

      pool
         .update_session_limit(2, "TweetDetail", 150, 10, reset)
         .await;
      let fuller_cold = pool
         .acquire("TweetDetail", Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(
         fuller_cold.id, 1,
         "once warm account falls below WARM_HEADROOM_FLOOR, fullest account wins"
      );
      drop(fuller_cold);
   }

   #[tokio::test]
   async fn bounded_scan_still_finds_quick_and_only_available_accounts() {
      let pool = SessionPool::empty(2);
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      let mut sessions = Vec::with_capacity(200);
      for id in 1..=200_i64 {
         let mut apis = std::collections::HashMap::new();
         apis.insert("x/UserTweets".to_owned(), crate::types::RateLimit {
            limit: 150,
            remaining: 100,
            reset,
         });
         apis.insert("x/TweetDetail".to_owned(), crate::types::RateLimit {
            limit: 150,
            remaining: if id == 200 { 50 } else { 0 },
            reset,
         });
         sessions.push(crate::types::Session {
            id,
            username: format!("u{id}"),
            kind: SessionKind::Cookie,
            auth_token: "tok".to_owned(),
            ct0: "ct0".to_owned(),
            apis,
            ..crate::types::Session::default()
         });
      }
      assert_eq!(pool.append_sessions(sessions).await, 200);

      // Even when 180 of 200 accounts (> SCAN_PROBES) are on slow exits, the
      // bounded scan must keep scanning and always pick a quick exit.
      assert_eq!(pool.mark_slow_exits(|id| id <= 180), 180);
      for _ in 0..10 {
         let lease = pool
            .acquire("x/UserTweets", Some(SessionKind::Cookie))
            .await
            .unwrap();
         assert!(lease.id > 180, "picked slow exit account {}", lease.id);
      }

      // Even when 199 of 200 accounts are spent, the scan must still find the
      // lone available account rather than falsely returning RateLimited.
      assert_eq!(pool.mark_slow_exits(|_| false), 0);
      for _ in 0..5 {
         let lease = pool
            .acquire("x/TweetDetail", Some(SessionKind::Cookie))
            .await
            .unwrap();
         assert_eq!(lease.id, 200);
      }
   }

   #[tokio::test]
   async fn demoted_search_lifecycle_and_pool_overrides() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-demoted-lifecycle-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"s1","kind":"cookie","auth_token":"a","ct0":"c","pool":"search"}"#,
            "\n",
            r#"{"id":2,"username":"s2","kind":"cookie","auth_token":"b","ct0":"d","pool":"search"}"#,
            "\n",
            r#"{"id":3,"username":"v1","kind":"cookie","auth_token":"e","ct0":"f"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      pool.mark_verified(1, "id/SearchTimeline").await;

      {
         let now = time::OffsetDateTime::now_utc().unix_timestamp();
         assert!(pool.pool_line("UserTweets", now).starts_with(
            "UserTweets accounts: 1 free, 0 mid-call, 0 held for parked calls, 0 resting after a \
             bare 429, 0 spent, 0 out;"
         ));
         assert!(pool.pool_line("SearchTimeline", now).starts_with(
            "SearchTimeline accounts: 1 free, 0 mid-call, 0 held for parked calls, 0 resting \
             after a bare 429, 0 spent, 1 out;"
         ));
      }

      pool
         .note_suspended(1, SuspensionProbe::Data, None, "Account suspended")
         .await;
      pool.demote_to_view(2, None, "search refused").await;

      let states = pool.account_states(&[1, 2, 3, 999]).await;
      assert_eq!(states.len(), 3);
      assert_eq!(states[&1].pool, "view");
      assert!(states[&1].demoted_from_search);
      assert!(states[&1].suspended);
      assert_eq!(states[&2].pool, "view");
      assert!(states[&2].demoted_from_search);
      assert_eq!(states[&3].pool, "view");
      assert!(!states[&3].demoted_from_search);

      // Confirmed suspended accounts (#1) are skipped by trickle search
      // recovery so dead accounts are not re-probed every 30 minutes; only
      // non-suspended demoted accounts (#2) are candidates.
      assert_eq!(pool.demoted_search_candidates(10).await, vec![2]);

      assert!(pool.reinstate(1).await);
      assert!(!pool.reinstate(1).await);
      let s1 = pool.account_state(1).await.unwrap();
      assert_eq!(s1.pool, "search");
      assert!(!s1.demoted_from_search);
      assert!(!s1.suspended);
      assert!(!s1.search_banned);

      pool.clear_demoted_from_search(2).await;
      assert!(!pool.account_state(2).await.unwrap().demoted_from_search);
      assert!(pool.demoted_search_candidates(10).await.is_empty());

      assert!(matches!(
         pool.set_account_pool(999, super::AccountPool::Search).await,
         Err(Error::NotFound(_))
      ));
      assert!(
         !pool
            .set_account_pool(3, super::AccountPool::View)
            .await
            .unwrap()
      );
      assert!(
         pool
            .set_account_pool(3, super::AccountPool::Search)
            .await
            .unwrap()
      );
      assert_eq!(pool.account_state(3).await.unwrap().pool, "search");
      assert!(
         !pool
            .set_account_pool(3, super::AccountPool::Search)
            .await
            .unwrap()
      );
      assert!(
         pool
            .set_account_pool(3, super::AccountPool::SearchPass)
            .await
            .unwrap()
      );
      assert_eq!(pool.account_state(3).await.unwrap().pool, "search-pass");
      assert!(
         !pool
            .set_account_pool(3, super::AccountPool::SearchPass)
            .await
            .unwrap()
      );
      assert!(
         pool
            .set_account_pool(3, super::AccountPool::View)
            .await
            .unwrap()
      );
      assert_eq!(pool.account_state(3).await.unwrap().pool, "view");

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test]
   async fn search_outcome_tracker_counts_streaks_resets_and_excludes_tried_ids() {
      let path = env::temp_dir().join(format!(
         "teapot-session-pool-empty-tracker-{}.jsonl",
         process::id()
      ));
      fs::write(
         &path,
         concat!(
            r#"{"id":1,"username":"broken","kind":"cookie","auth_token":"a","ct0":"c","pool":"search"}"#,
            "\n",
            r#"{"id":2,"username":"healthy","kind":"cookie","auth_token":"b","ct0":"d","pool":"search"}"#,
            "\n"
         ),
      )
      .await
      .unwrap();
      let pool = SessionPool::load(path.to_str().unwrap(), 4).await.unwrap();
      let api = "id/SearchTimeline";
      pool.mark_verified(1, api).await;
      pool.mark_verified(2, api).await;

      assert!(pool.has_unlimited_excluding(api, None, &[1]).await);
      assert!(!pool.has_unlimited_excluding(api, None, &[1, 2]).await);

      for _ in 0..super::SEARCH_EMPTY_STREAK_ALERT {
         pool
            .record_search_outcome(1, api, crate::stats::SearchAccountOutcome::Empty)
            .await;
      }
      pool
         .record_search_outcome(1, api, crate::stats::SearchAccountOutcome::RateLimited)
         .await;

      let s1 = pool.account_state(1).await.unwrap();
      assert_eq!(s1.search_empty_streak, super::SEARCH_EMPTY_STREAK_ALERT);
      assert_eq!(
         s1.search_empty_total,
         u64::from(super::SEARCH_EMPTY_STREAK_ALERT)
      );
      assert_eq!(s1.search_non_empty_total, 0);
      assert_eq!(s1.search_rate_limited_total, 1);
      assert!(s1.last_search_empty.is_some());
      assert_eq!(
         pool.search_empty_streak_ids(super::SEARCH_EMPTY_STREAK_ALERT),
         vec![1]
      );

      pool
         .record_search_outcome(1, api, crate::stats::SearchAccountOutcome::NonEmpty)
         .await;
      let s1_after = pool.account_state(1).await.unwrap();
      assert_eq!(s1_after.search_empty_streak, 0);
      assert_eq!(s1_after.search_non_empty_total, 1);
      assert!(
         pool
            .search_empty_streak_ids(super::SEARCH_EMPTY_STREAK_ALERT)
            .is_empty()
      );

      fs::remove_file(path).await.unwrap();
   }

   #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
   async fn concurrent_acquire_and_update_stays_fast_at_fleet_scale() {
      let pool = SessionPool::empty(2);
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      let endpoints = [
         "abc1234567890abcdef123/UserByScreenName",
         "def1234567890abcdef123/TweetDetail",
         "ghi1234567890abcdef123/UserTweets",
         "jkl1234567890abcdef123/UserMedia",
         "mno1234567890abcdef123/Retweeters",
         "pqr1234567890abcdef123/UserOriginalsTimeline",
         "stu1234567890abcdef123/UserRepostsTimeline",
         "vwx1234567890abcdef123/UserTweetsAndReplies",
         "yza1234567890abcdef123/UserHighlightsTweets",
         "bcd1234567890abcdef123/TweetEditHistory",
         "efg1234567890abcdef123/AudioSpaceById",
         "hij1234567890abcdef123/ListByRestId",
      ];
      let mut sessions = Vec::with_capacity(5440);
      for id in 1..=5440_i64 {
         let search = id <= 546;
         let mut apis = std::collections::HashMap::with_capacity(endpoints.len());
         for &ep in &endpoints {
            apis.insert(ep.to_owned(), crate::types::RateLimit {
               limit: 150,
               remaining: 50 + (id % 100) as i32,
               reset,
            });
         }
         sessions.push(crate::types::Session {
            id,
            username: format!("u{id}"),
            kind: SessionKind::Cookie,
            auth_token: "tok".to_owned(),
            ct0: "ct0".to_owned(),
            pool: if search {
               "search".to_owned()
            } else {
               String::new()
            },
            apis,
            ..crate::types::Session::default()
         });
      }
      assert_eq!(pool.append_sessions(sessions).await, 5440);
      for id in 547..=(547 + 780) {
         pool.mark_ct0_dead(id).await;
      }

      let started = Instant::now();
      let mut tasks = Vec::new();
      for worker in 0..16_usize {
         let pool = pool.clone();
         let ep = endpoints[worker % 4];
         tasks.push(tokio::spawn(async move {
            let mut latencies_us = Vec::with_capacity(200);
            for _ in 0..200 {
               let t0 = Instant::now();
               let lease = pool.acquire(ep, Some(SessionKind::Cookie)).await.unwrap();
               let us = t0.elapsed().as_micros() as u64;
               latencies_us.push(us);
               let id = lease.id;
               pool.update_session_limit(id, ep, 150, 120, reset).await;
               pool.mark_verified(id, ep).await;
               drop(lease);
            }
            latencies_us
         }));
      }
      // Exercise concurrent reads (census / queue_report / cookie_header) beside
      // acquires.
      let reader_pool = pool.clone();
      let reader = tokio::spawn(async move {
         for _ in 0..5 {
            let _ = reader_pool.census().await;
            let _ = reader_pool.cookie_header();
         }
      });

      let mut all = Vec::with_capacity(16 * 200);
      for task in tasks {
         all.extend(task.await.unwrap());
      }
      reader.await.unwrap();
      let elapsed = started.elapsed();
      all.sort_unstable();
      let p50 = all[all.len() / 2];
      let p99 = all[all.len() * 99 / 100];
      let max = *all.last().unwrap();
      let qps = (all.len() as f64) / elapsed.as_secs_f64();
      eprintln!(
         "fleet-scale 5440 accounts: {} ops in {:?} ({:.0} ops/s), acquire p50={}us p99={}us \
          max={}us",
         all.len(),
         elapsed,
         qps,
         p50,
         p99,
         max
      );
      // Even in debug/dev opt-level=1, each acquire must stay well below 100 ms.
      assert!(p99 < 100_000, "p99 acquire latency too high: {p99} us");
   }

   /// A pool of `accounts` verified public search accounts, numbered from 1.
   async fn search_pool(accounts: i64, api: &str) -> SessionPool {
      let pool = SessionPool::empty(2);
      let sessions = (1..=accounts)
         .map(|id| {
            Session {
               id,
               username: format!("s{id}"),
               kind: SessionKind::Cookie,
               auth_token: format!("a{id}"),
               ct0: format!("c{id}"),
               pool: "search".to_owned(),
               ..Session::default()
            }
         })
         .collect::<Vec<_>>();
      assert_eq!(
         pool.append_sessions(sessions).await,
         usize::try_from(accounts).unwrap()
      );
      for id in 1..=accounts {
         pool.mark_verified(id, api).await;
      }
      pool
   }

   /// Say of `id` that it was handed a search just now: it takes the next
   /// turn in the search rotation, and is the last in line.
   fn searched(pool: &SessionPool, id: i64) {
      let turn = pool.next_search_turn();
      pool
         .slot(id)
         .unwrap()
         .write_limits(|lim| lim.search_turn = turn);
   }

   /// One search: the account it was handed, given back at once.
   async fn search_once(pool: &SessionPool, api: &str) -> i64 {
      pool.acquire(api, None).await.unwrap().id
   }

   #[tokio::test]
   async fn search_spreads_across_expired_and_warm_accounts_instead_of_pinning_warm() {
      let api = "ph2f/SearchTimeline";
      let pool = search_pool(3, api).await;
      let now = time::OffsetDateTime::now_utc().unix_timestamp();

      // Account 2 searched long enough ago that its window is over (full 187
      // ready). Account 1 took the search after it, and is the one in use:
      // warm, with 160 remaining. Account 3 has never searched and has no
      // recorded window yet.
      pool.update_session_limit(2, api, 187, 0, now - 10).await;
      searched(&pool, 2);
      pool.update_session_limit(1, api, 187, 160, now + 900).await;
      searched(&pool, 1);

      // The accounts that have waited go before warm account 1 is asked
      // again: the one that never searched, then the one whose turn is older.
      let first = pool.acquire(api, Some(SessionKind::Cookie)).await.unwrap();
      assert_eq!(
         first.id, 3,
         "an account that never searched goes before the warm one with 160 left"
      );
      let second = pool.acquire(api, Some(SessionKind::Cookie)).await.unwrap();
      assert_eq!(
         second.id, 2,
         "concurrent searches fan out to the accounts whose turn it is"
      );
      // Only with both of them mid-search is account 1 asked again.
      let third = pool.acquire(api, Some(SessionKind::Cookie)).await.unwrap();
      assert_eq!(third.id, 1);
      drop((first, second, third));
   }

   /// The search rotation at the size it is run at. Of 2,000 search accounts
   /// none is handed a second search until each of the other 1,999 has been
   /// handed one, and they come round in the same order every lap. Neither a
   /// slow exit nor a window that is nearly spent moves an account from its
   /// turn: both used to decide who was asked, and left most of the pool out.
   #[tokio::test]
   async fn a_search_goes_round_every_account_before_any_is_asked_again() {
      const ACCOUNTS: i64 = 2_000;
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = search_pool(ACCOUNTS, api).await;
      // A third of them leave through slow exits. A quarter have a window X
      // never reported, and the others have from 36 calls of 50 left down
      // to 12.
      assert_eq!(pool.mark_slow_exits(|id| id % 3 == 0), 666);
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      for id in 1..=ACCOUNTS {
         let left = i32::try_from(id % 4).unwrap() * 12;
         if left > 0 {
            pool.update_session_limit(id, api, 50, left, reset).await;
         }
      }

      let per_lap = usize::try_from(ACCOUNTS).unwrap();
      let mut handed = Vec::with_capacity(3 * per_lap);
      let mut took = Vec::with_capacity(3);
      for _ in 0..3 {
         let started = Instant::now();
         for _ in 0..per_lap {
            handed.push(search_once(&pool, api).await);
         }
         took.push(started.elapsed());
      }
      let (lap, later) = handed.split_at(per_lap);
      let mut once = lap.to_vec();
      once.sort_unstable();
      assert_eq!(
         once,
         (1..=ACCOUNTS).collect::<Vec<_>>(),
         "every account is handed one search before any is handed a second"
      );
      for (n, again) in later.chunks(per_lap).enumerate() {
         assert!(again == lap, "lap {} went round in another order", n + 2);
      }

      // Every account is looked at for every search. On the first lap the
      // ones that have never searched are all read; from then on nearly all
      // are passed over on their turn alone.
      let each = |whole: Duration| whole / u32::try_from(per_lap).unwrap();
      eprintln!(
         "search rotation over {ACCOUNTS} accounts: {:?} a search on the first lap, {:?} and {:?} \
          on the next two",
         each(took[0]),
         each(took[1]),
         each(took[2]),
      );
      assert!(
         each(took[2]) < Duration::from_millis(5),
         "picking a search account took {:?}",
         each(took[2])
      );
   }

   /// The account whose turn it is is found wherever it sits in the pool.
   /// Here every account a pass comes to has waited longer than the one
   /// before it, so a pass that stopped at the first hundred it read, as the
   /// passes for every other call may, would hand the search to the wrong
   /// one.
   #[tokio::test]
   async fn the_account_whose_turn_it_is_is_found_wherever_it_sits() {
      const ACCOUNTS: i64 = 400;
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = search_pool(ACCOUNTS, api).await;
      // The last account searched first, and the first one last.
      for id in (1..=ACCOUNTS).rev() {
         searched(&pool, id);
      }
      for lap in 1..=2 {
         for id in (1..=ACCOUNTS).rev() {
            assert_eq!(search_once(&pool, api).await, id, "lap {lap}");
         }
      }
   }

   /// An account that cannot take its turn is passed over, and the others
   /// keep theirs. Back from its rest it has waited the longest, and goes
   /// first. One that is mid-search took its turn when it was handed the
   /// search: it comes up again after the rest of the pool, not when it is
   /// done.
   #[tokio::test]
   async fn an_account_that_missed_its_turn_goes_first_when_it_is_back() {
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = search_pool(5, api).await;
      let mut lap = [0_i64; 5];
      for handed in &mut lap {
         *handed = search_once(&pool, api).await;
      }
      let [first, second, third, fourth, fifth] = lap;

      // The first is next, and sits search out.
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      pool
         .slot(first)
         .unwrap()
         .write_limits(|lim| lim.rest_for_at(api, 120, now));
      assert_eq!(search_once(&pool, api).await, second);
      assert_eq!(search_once(&pool, api).await, third);
      // Its rest over, it has waited longer than the fourth and fifth have.
      pool
         .slot(first)
         .unwrap()
         .write_limits(|lim| lim.resting.clear());
      assert_eq!(search_once(&pool, api).await, first);

      // The fourth is handed its search, and is still at it while two more
      // come in.
      let held = pool.acquire(api, None).await.unwrap();
      assert_eq!(held.id, fourth);
      assert_eq!(search_once(&pool, api).await, fifth);
      assert_eq!(search_once(&pool, api).await, second);
      drop(held);
      for next in [third, first, fourth, fifth, second] {
         assert_eq!(search_once(&pool, api).await, next);
      }
   }

   /// One rotation for the search whichever way it is asked. The `GET` and
   /// the `POST` are two windows at X and one account to it, and a search
   /// the check asks of an account by name is a search like any other.
   #[tokio::test]
   async fn every_search_takes_a_turn_whichever_way_it_is_asked() {
      let get = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let post = super::super::endpoints::GRAPH_SEARCH_TIMELINE_POST;
      let pool = search_pool(4, get).await;
      let first = search_once(&pool, get).await;
      let second = search_once(&pool, post).await;
      let third = search_once(&pool, get).await;
      let fourth = search_once(&pool, post).await;
      let mut lap = [first, second, third, fourth];
      lap.sort_unstable();
      assert_eq!(lap, [1, 2, 3, 4]);
      // Round again in the same order, with the verbs the other way about.
      assert_eq!(search_once(&pool, post).await, first);
      assert_eq!(search_once(&pool, get).await, second);

      // The third is next, and the search check asks it by name. That was
      // its turn.
      drop(pool.acquire_id(third, get).await.unwrap());
      for next in [fourth, first, second, third] {
         assert_eq!(search_once(&pool, get).await, next);
      }
   }

   /// The public search pool and the one kept for pass holders each go round
   /// their own accounts, in turn, however the two kinds of search fall.
   #[tokio::test]
   async fn each_search_pool_goes_round_its_own_accounts() {
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = SessionPool::empty(2);
      let sessions = (1..=6_i64)
         .map(|id| {
            Session {
               id,
               username: format!("s{id}"),
               kind: SessionKind::Cookie,
               auth_token: format!("a{id}"),
               ct0: format!("c{id}"),
               pool: if id <= 3 { "search" } else { "search-pass" }.to_owned(),
               ..Session::default()
            }
         })
         .collect::<Vec<_>>();
      assert_eq!(pool.append_sessions(sessions).await, 6);
      for id in 1..=6 {
         pool.mark_verified(id, api).await;
      }

      // Six searches of each kind, mixed: two laps of each pool.
      let mut public = Vec::new();
      let mut paid = Vec::new();
      for pass_holder in [
         false, true, true, false, true, false, true, false, false, true, false, true,
      ] {
         if pass_holder {
            let lease = crate::api::budget::SEARCH_PASS
               .scope(true, pool.acquire(api, None))
               .await
               .unwrap();
            paid.push(lease.id);
         } else {
            public.push(search_once(&pool, api).await);
         }
      }
      for (handed, accounts) in [(public, [1, 2, 3]), (paid, [4, 5, 6])] {
         let (lap, again) = handed.split_at(3);
         let mut once = lap.to_vec();
         once.sort_unstable();
         assert_eq!(once, accounts);
         assert_eq!(again, lap);
      }
   }

   /// A restart goes on with the search rotation where the last run left it:
   /// the turn each account took is saved with the rest of its limits.
   /// Without it every account started a run level, and the first searches
   /// after a restart could go to the accounts that had just had one.
   ///
   /// The second time round the saved turns are a year ahead of this run's
   /// clock, as after a clock set back. The turns it hands out are above
   /// them all the same.
   #[tokio::test]
   async fn a_restart_goes_on_with_the_search_rotation() {
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let before = search_pool(6, api).await;
      let mut next = [0_i64; 6];
      for handed in &mut next {
         *handed = search_once(&before, api).await;
      }
      // Two searches into the next lap, by the two that went first. They are
      // now the last in line.
      for again in [next[0], next[1]] {
         assert_eq!(search_once(&before, api).await, again);
      }
      next.rotate_left(2);

      let year = 365 * 86_400 * 1_000_000_u64;
      for ahead in [0, year] {
         // What the run saved, as the limits table hands it back.
         let saved = (1..=6_i64)
            .map(|id| {
               let row = serde_json::to_value(&*before.slot(id).unwrap().read_limits()).unwrap();
               let mut limits: SessionLimits = serde_json::from_value(row).unwrap();
               assert!(limits.search_turn > 0);
               limits.search_turn += ahead;
               (id, limits)
            })
            .collect::<HashMap<_, _>>();
         let after = search_pool(6, api).await;
         let now = time::OffsetDateTime::now_utc().unix_timestamp();
         assert_eq!(after.restore_limits(saved, now), (6, 0));
         for lap in 1..=2 {
            for id in next {
               assert_eq!(
                  search_once(&after, api).await,
                  id,
                  "lap {lap} after the restart, turns {ahead} ahead"
               );
            }
         }
      }
   }

   /// Searches that overlap take the accounts in turn as well. Between two
   /// searches by the same account, every account that was not mid-search
   /// for another caller at the time was handed one.
   #[tokio::test]
   async fn overlapping_searches_take_the_accounts_in_turn() {
      const ACCOUNTS: i64 = 64;
      const CALLERS: usize = 8;
      const EACH: usize = 200;
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = search_pool(ACCOUNTS, api).await;
      let mut callers = Vec::new();
      for caller in 0..CALLERS {
         let pool = pool.clone();
         callers.push(tokio::spawn(async move {
            let mut taken = Vec::with_capacity(EACH);
            for n in 0..EACH {
               let lease = pool.acquire(api, None).await.unwrap();
               let turn = pool.slot(lease.id).unwrap().read_limits().search_turn;
               taken.push((turn, lease.id));
               // Held while the other callers make from none to four of
               // their own searches.
               for _ in 0..(caller + n) % 5 {
                  tokio::task::yield_now().await;
               }
               drop(lease);
               tokio::task::yield_now().await;
            }
            taken
         }));
      }
      let mut taken = Vec::with_capacity(CALLERS * EACH);
      for caller in callers {
         taken.extend(caller.await.unwrap());
      }
      taken.sort_unstable();
      assert!(
         taken.windows(2).all(|pair| pair[0].0 < pair[1].0),
         "a turn was handed out twice"
      );

      let free = usize::try_from(ACCOUNTS).unwrap() - CALLERS;
      let mut last_at = HashMap::new();
      for (at, &(_, id)) in taken.iter().enumerate() {
         if let Some(before) = last_at.insert(id, at) {
            let mut between = taken[before + 1..at]
               .iter()
               .map(|&(_, other)| other)
               .collect::<Vec<_>>();
            between.sort_unstable();
            between.dedup();
            assert!(
               between.len() >= free,
               "account {id} was handed a search again after {} of the other {} accounts",
               between.len(),
               ACCOUNTS - 1
            );
         }
      }
   }

   /// Any number of searches may be sent at once, each on an account of its
   /// own. They take the accounts next in the rotation, as many as there are
   /// searches, and the ones sent after them take the accounts that follow:
   /// through the whole pool, and then from the beginning again. The last
   /// burst here is a search for every account of the pool, all at once.
   ///
   /// None waits for another to be answered. No search here is answered
   /// until every search sent with it has its account, so one that waited
   /// would wait out [`RESCAN_AFTER`](super::RESCAN_AFTER).
   #[tokio::test(flavor = "multi_thread", worker_threads = 32)]
   async fn searches_sent_at_once_each_take_the_next_account_however_many_they_are() {
      const ACCOUNTS: usize = 2_000;
      // Once round the pool, in bursts of every size.
      const LAP: [usize; 6] = [1, 50, 7, 442, 500, 1_000];
      assert_eq!(LAP.iter().sum::<usize>(), ACCOUNTS);
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = search_pool(i64::try_from(ACCOUNTS).unwrap(), api).await;
      // The rotation as it stands: account 1 is next, account 2,000 last.
      for id in 1..=i64::try_from(ACCOUNTS).unwrap() {
         searched(&pool, id);
      }

      let mut sent = 0;
      let mut slowest = Duration::ZERO;
      // Twice round in those bursts, then the whole pool at once.
      for at_once in LAP.into_iter().chain(LAP).chain([ACCOUNTS]) {
         let gate = std::sync::Arc::new(tokio::sync::Barrier::new(at_once));
         let mut searches = Vec::with_capacity(at_once);
         for _ in 0..at_once {
            let pool = pool.clone();
            let gate = std::sync::Arc::clone(&gate);
            searches.push(tokio::spawn(async move {
               gate.wait().await;
               let asked = Instant::now();
               let lease = pool.acquire(api, None).await.unwrap();
               (lease, asked.elapsed())
            }));
         }
         // Every one of them is mid-search before any is answered.
         let mut leases = Vec::with_capacity(at_once);
         for search in searches {
            let (lease, took) = search.await.unwrap();
            slowest = slowest.max(took);
            leases.push(lease);
         }
         let mut accounts = leases.iter().map(|lease| lease.id).collect::<Vec<_>>();
         accounts.sort_unstable();
         let first = sent % ACCOUNTS + 1;
         assert_eq!(
            accounts,
            (first..first + at_once)
               .map(|id| i64::try_from(id).unwrap())
               .collect::<Vec<_>>(),
            "{at_once} searches at once, after {sent}"
         );
         sent += at_once;
      }
      eprintln!(
         "{sent} searches over {ACCOUNTS} accounts in bursts of up to {ACCOUNTS} at once: the \
          slowest was handed its account in {slowest:?}"
      );
      assert!(
         slowest < super::RESCAN_AFTER / 2,
         "a search waited {slowest:?} for an account while others were free"
      );
   }

   /// Callers on threads of their own, each giving its account back at once
   /// and asking again, so that one picks its account while others are
   /// taking theirs and giving them back. No account is handed to two
   /// searches at once, no turn is handed out twice, and no account is left
   /// out.
   ///
   /// The order is not looked at here. A search that is answered in less
   /// time than another takes to pick its account is not one X ever
   /// answers, and it is what puts two picks out of step.
   #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
   async fn searches_on_many_threads_share_neither_an_account_nor_a_turn() {
      const ACCOUNTS: i64 = 400;
      const CALLERS: usize = 16;
      const EACH: usize = 250;
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = search_pool(ACCOUNTS, api).await;
      // By account id, which starts at 1.
      let in_use = std::sync::Arc::new(
         std::iter::repeat_with(|| std::sync::atomic::AtomicBool::new(false))
            .take(usize::try_from(ACCOUNTS).unwrap() + 1)
            .collect::<Vec<_>>(),
      );
      let mut callers = Vec::new();
      for _ in 0..CALLERS {
         let pool = pool.clone();
         let in_use = std::sync::Arc::clone(&in_use);
         callers.push(tokio::spawn(async move {
            let mut taken = Vec::with_capacity(EACH);
            for _ in 0..EACH {
               // A caller that lost every account it picked to the others
               // asks again.
               let lease = loop {
                  match pool.acquire(api, None).await {
                     Ok(lease) => break lease,
                     Err(_) => tokio::task::yield_now().await,
                  }
               };
               let mine = &in_use[usize::try_from(lease.id).unwrap()];
               assert!(
                  !mine.swap(true, super::Ordering::SeqCst),
                  "account {} was handed to two searches at once",
                  lease.id
               );
               let turn = pool.slot(lease.id).unwrap().read_limits().search_turn;
               taken.push((turn, lease.id));
               tokio::task::yield_now().await;
               mine.store(false, super::Ordering::SeqCst);
               drop(lease);
            }
            taken
         }));
      }
      let mut taken = Vec::with_capacity(CALLERS * EACH);
      for caller in callers {
         taken.extend(caller.await.unwrap());
      }
      taken.sort_unstable();
      assert!(
         taken.windows(2).all(|pair| pair[0].0 < pair[1].0),
         "a turn was handed out twice"
      );
      let mut accounts = taken.iter().map(|&(_, id)| id).collect::<Vec<_>>();
      accounts.sort_unstable();
      accounts.dedup();
      assert_eq!(
         accounts.len(),
         usize::try_from(ACCOUNTS).unwrap(),
         "an account was left out of {} searches",
         taken.len()
      );
   }

   #[tokio::test]
   async fn corroborated_search_failures_rest_first_then_demote_on_distinct_later_query() {
      let pool = SessionPool::empty(2);
      let api = "ph2f/SearchTimeline";
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "suspended_s1".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a".to_owned(),
            ct0: "c".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "healthy_s2".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "b".to_owned(),
            ct0: "d".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 2);
      pool.mark_verified(1, api).await;
      pool.mark_verified(2, api).await;

      let now = u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap();
      // Strike 1 on query A rests account 1 without demoting it or stripping
      // verified_ops.
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 111, true, now)
            .await,
         SearchFailureAction::Rested
      );
      let s1 = pool.account_state(1).await.unwrap();
      assert_eq!(s1.pool, "search");
      assert!(!s1.search_banned);
      assert!(s1.verified_operations.contains_key("SearchTimeline"));
      // While resting, acquires route exclusively to healthy account 2.
      let lease = pool.acquire(api, Some(SessionKind::Cookie)).await.unwrap();
      assert_eq!(lease.id, 2);
      drop(lease);

      // Repeating the SAME query after the min gap does NOT double-strike.
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 111, true, now + 20)
            .await,
         SearchFailureAction::Rested
      );
      // A different query too soon (< 10s after strike 1) does NOT double-strike
      // either.
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 222, true, now + 3)
            .await,
         SearchFailureAction::Rested
      );
      assert_eq!(pool.account_state(1).await.unwrap().pool, "search");

      // A different query after the min gap demotes the broken account to view.
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 222, true, now + 15)
            .await,
         SearchFailureAction::Demoted
      );
      let demoted = pool.account_state(1).await.unwrap();
      assert_eq!(demoted.pool, "view");
      assert!(demoted.demoted_from_search);
      assert!(demoted.search_banned);

      // Reinstating clears rest and failure state so it can search again.
      assert!(pool.reinstate(1).await);
      pool.mark_verified(1, api).await;
      assert_eq!(pool.account_state(1).await.unwrap().pool, "search");
      assert!(pool.acquire_id(1, api).await.is_ok());
   }

   #[tokio::test]
   async fn tweet_search_success_resets_corroborated_failure_streak() {
      let pool = SessionPool::empty(2);
      let api = "ph2f/SearchTimeline";
      let sessions = vec![crate::types::Session {
         id: 1,
         username: "healthy_s1".to_owned(),
         kind: SessionKind::Cookie,
         auth_token: "a".to_owned(),
         ct0: "c".to_owned(),
         pool: "search".to_owned(),
         ..crate::types::Session::default()
      }];
      assert_eq!(pool.append_sessions(sessions).await, 1);
      pool.mark_verified(1, api).await;

      let now = u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap();
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 111, true, now)
            .await,
         SearchFailureAction::Rested
      );
      // Answering a tweet search clears the streak.
      pool.record_tweet_search_ok_at(1, true, now + 130);
      // A later corroborated failure starts fresh at strike 1, not demotion.
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 222, true, now + 150)
            .await,
         SearchFailureAction::Rested
      );
      assert_eq!(pool.account_state(1).await.unwrap().pool, "search");
   }

   #[tokio::test]
   async fn uncorroborated_failures_never_demote_directly_and_canary_only_when_pool_healthy() {
      let pool = SessionPool::empty(2);
      let api = "ph2f/SearchTimeline";
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "s1".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a".to_owned(),
            ct0: "c".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "s2".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "b".to_owned(),
            ct0: "d".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 2);
      pool.mark_verified(1, api).await;
      pool.mark_verified(2, api).await;

      let now = u64::try_from(time::OffsetDateTime::now_utc().unix_timestamp()).unwrap();
      // With no recent pool-wide tweet search success (e.g. global outage),
      // uncorroborated failures never trigger a canary or demotion.
      for q in 1..=5_u64 {
         assert_eq!(
            pool
               .record_search_timeline_failure_at(1, api, q, false, now + q)
               .await,
            SearchFailureAction::Rested
         );
      }
      assert_eq!(pool.account_state(1).await.unwrap().pool, "search");

      // Once another account proves tweet search is healthy, 3 distinct
      // uncorroborated failures trigger exactly one background canary.
      pool.record_tweet_search_ok_at(2, true, now + 10);
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 10, false, now + 11)
            .await,
         SearchFailureAction::Rested
      );
      // Repeating the same bad query does not advance the count.
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 10, false, now + 12)
            .await,
         SearchFailureAction::Rested
      );
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 20, false, now + 13)
            .await,
         SearchFailureAction::Rested
      );
      assert_eq!(
         pool
            .record_search_timeline_failure_at(1, api, 30, false, now + 14)
            .await,
         SearchFailureAction::NeedsCanary
      );
      // While the canary is in flight, no duplicate canary is spawned.
      for q in [40_u64, 50, 60] {
         assert_eq!(
            pool
               .record_search_timeline_failure_at(1, api, q, false, now + 15)
               .await,
            SearchFailureAction::Rested
         );
      }
      pool.finish_search_canary(1);
      assert_eq!(pool.account_state(1).await.unwrap().pool, "search");
   }

   #[tokio::test]
   async fn out_accounts_snapshot_matches_census_and_set_ct0_repairs_stale_csrf() {
      let pool = SessionPool::empty(2);
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "search_ok".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a1".to_owned(),
            ct0: "c1".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "search_unverified".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a2".to_owned(),
            ct0: "c2".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 3,
            username: "search_bad_ct0".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a3".to_owned(),
            ct0: "old_ct0".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 4,
            username: "view_ok".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a4".to_owned(),
            ct0: "c4".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 5,
            username: "view_rejected".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a5".to_owned(),
            ct0: "c5".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 6,
            username: "view_demoted".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a6".to_owned(),
            ct0: "c6".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 7,
            username: "oauth_acct".to_owned(),
            kind: SessionKind::OAuth,
            oauth_token: "ot".to_owned(),
            oauth_secret: "os".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 7);

      pool.mark_verified(1, "id/SearchTimeline").await;
      pool.mark_verified(3, "id/SearchTimeline").await;
      pool.mark_ct0_dead(3).await;
      pool.mark_rejected(5).await;
      pool.demote_to_view(6, None, "search refused").await;

      let census = pool.census().await;
      // 7 accounts partition cleanly into active search (#1,#2), active view
      // (#4,#6,#7), ct0_dead (#3), and rejected (#5).
      assert_eq!(census.total, 7);
      assert_eq!(census.search, 2);
      assert_eq!(census.view, 3);
      assert_eq!(census.ct0_dead_pool, 1);
      assert_eq!(census.rejected_pool, 1);
      let search_op = census
         .operations
         .iter()
         .find(|op| op.operation == "SearchTimeline")
         .unwrap();
      let tweets_op = census
         .operations
         .iter()
         .find(|op| op.operation == "UserWithProfileTweetsAndRepliesQueryV2")
         .unwrap();
      // Quarantined ct0_dead (#3) and rejected (#5) accounts are excluded from
      // active operation slot counts.
      assert_eq!(search_op.accounts, 2);
      assert_eq!(search_op.out, 1);
      assert_eq!(tweets_op.accounts, 3);
      assert_eq!(tweets_op.out, 0);

      let search_snap =
         pool.out_accounts_snapshot(Some("SearchTimeline"), None, None, None, "priority", 1, 50);
      assert_eq!(search_snap.counts.search_timeline, search_op.out);
      assert_eq!(search_snap.total_filtered, search_op.out);
      assert_eq!(search_snap.counts.ct0_dead_pool, 1);
      assert_eq!(search_snap.counts.rejected_pool, 1);
      // Only active unverified search account (#2) is in SearchTimeline out.
      assert_eq!(
         search_snap
            .accounts
            .iter()
            .map(|a| a.id)
            .collect::<Vec<_>>(),
         vec![2]
      );
      assert_eq!(search_snap.breakdown.unverified_search, 1);

      let tweets_snap =
         pool.out_accounts_snapshot(Some("UserTweets"), None, None, None, "priority", 1, 50);
      assert_eq!(tweets_snap.counts.user_tweets, tweets_op.out);
      assert!(tweets_snap.accounts.is_empty());

      // Stale ct0 (#3) lives in the ct0_dead pool and remembers home_pool=search.
      let ct0_snap =
         pool.out_accounts_snapshot(None, Some("ct0_dead"), None, None, "priority", 1, 50);
      assert_eq!(ct0_snap.accounts.len(), 1);
      assert_eq!(ct0_snap.accounts[0].id, 3);
      assert_eq!(ct0_snap.accounts[0].pool, "ct0_dead");
      assert_eq!(ct0_snap.accounts[0].home_pool, "search");

      // Rejected credentials (#5) live in the rejected pool.
      let rejected_snap =
         pool.out_accounts_snapshot(None, Some("rejected"), None, None, "priority", 1, 50);
      assert_eq!(rejected_snap.accounts.len(), 1);
      assert_eq!(rejected_snap.accounts[0].id, 5);
      assert_eq!(rejected_snap.accounts[0].pool, "rejected");
      assert_eq!(rejected_snap.accounts[0].home_pool, "view");

      let demoted_snap =
         pool.out_accounts_snapshot(None, Some("demoted"), None, None, "priority", 1, 50);
      assert_eq!(demoted_snap.counts.demoted_from_search, 1);
      assert_eq!(
         demoted_snap
            .accounts
            .iter()
            .map(|a| a.id)
            .collect::<Vec<_>>(),
         vec![6]
      );

      // Updating ct0 replaces the token, clears ct0_dead, and returns #3 to the
      // active search pool immediately.
      assert!(
         pool
            .set_ct0(3, "fresh_operator_ct0".to_owned())
            .await
            .unwrap()
      );
      assert_eq!(pool.ct0(3).as_deref(), Some("fresh_operator_ct0"));
      let after = pool.account_state(3).await.unwrap();
      assert!(!after.ct0_dead);
      assert!(after.available);
      assert_eq!(after.pool, "search");
      assert_eq!(after.ct0_len, "fresh_operator_ct0".len());

      let census_after = pool.census().await;
      assert_eq!(census_after.search, 3);
      assert_eq!(census_after.ct0_dead_pool, 0);
      assert_eq!(census_after.rejected_pool, 1);

      // Account #3 is active in SearchTimeline and #2 remains unverified.
      let search_snap_after =
         pool.out_accounts_snapshot(Some("SearchTimeline"), None, None, None, "priority", 1, 50);
      assert_eq!(
         search_snap_after
            .accounts
            .iter()
            .map(|a| a.id)
            .collect::<Vec<_>>(),
         vec![2]
      );
      assert_eq!(search_snap_after.counts.ct0_dead_pool, 0);

      // OAuth sessions cannot receive a ct0 override.
      assert!(matches!(
         pool.set_ct0(7, "nope".to_owned()).await,
         Err(Error::InvalidConfig(_))
      ));
      // Unknown sessions return NotFound.
      assert!(matches!(
         pool.set_ct0(999, "nope".to_owned()).await,
         Err(Error::NotFound(_))
      ));

      // Reinstating a rejected account clears credentials_rejected and returns
      // it to its home pool.
      assert!(pool.reinstate(5).await);
      let s5 = pool.account_state(5).await.unwrap();
      assert!(!s5.credentials_rejected);
      assert!(s5.available);
      assert_eq!(s5.pool, "view");
   }

   #[tokio::test]
   async fn rejected_credentials_stay_permanently_benched_across_headers_and_filters() {
      let pool = SessionPool::empty(2);
      let sessions = vec![
         crate::types::Session {
            id: 10,
            username: "locked_search".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a10".to_owned(),
            ct0: "c10".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 11,
            username: "locked_view".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a11".to_owned(),
            ct0: "c11".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 2);

      pool.mark_rejected(10).await;
      pool.mark_rejected(11).await;

      // Rate-limit headers from HTTP 200/403 code-326 responses must never
      // un-reject the account.
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      pool
         .update_session_limit(10, "ph2f/SearchTimeline", 187, 186, reset)
         .await;
      pool
         .update_session_limit(11, "x/UserTweets", 150, 149, reset)
         .await;

      let s10 = pool.account_state(10).await.unwrap();
      assert!(s10.credentials_rejected);
      assert!(!s10.available);
      assert_eq!(s10.pool, "rejected");
      assert_eq!(s10.home_pool, "search");
      assert!(s10.filters_failed);
      assert_eq!(s10.filters_retry_at, i64::MAX);

      let s11 = pool.account_state(11).await.unwrap();
      assert!(s11.credentials_rejected);
      assert!(!s11.available);
      assert_eq!(s11.pool, "rejected");
      assert_eq!(s11.home_pool, "view");
      assert!(s11.filters_failed);
      assert_eq!(s11.filters_retry_at, i64::MAX);

      assert!(pool.pending_filter_sync_ids().await.is_empty());
      assert!(
         pool
            .search_audit_ids("ph2f/SearchTimeline")
            .await
            .is_empty()
      );
      assert!(pool.cookie_header().is_none());
      assert!(matches!(
         pool.acquire_id(10, "ph2f/SearchTimeline").await,
         Err(Error::SessionRejected(_))
      ));
      assert!(matches!(
         pool.acquire_id(11, "x/UserTweets").await,
         Err(Error::SessionRejected(_))
      ));

      // Only an explicit reinstate lifts the rejection and resets the settings
      // retry fence.
      assert!(pool.reinstate(10).await);
      let reinstated = pool.account_state(10).await.unwrap();
      assert!(!reinstated.credentials_rejected);
      assert!(reinstated.available);
      assert!(!reinstated.filters_failed);
      assert_eq!(reinstated.filters_retry_at, 0);
      assert_eq!(pool.pending_filter_sync_ids().await, vec![10]);
      assert_eq!(pool.search_audit_ids("ph2f/SearchTimeline").await, vec![10]);
   }

   #[tokio::test]
   async fn search_pass_pool_is_isolated_from_public_and_falls_back_when_rate_limited() {
      let pool = SessionPool::empty(2);
      let api = "ph2f/SearchTimeline";
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "pub_search_1".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a1".to_owned(),
            ct0: "c1".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "pass_search_1".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a2".to_owned(),
            ct0: "c2".to_owned(),
            pool: "search-pass".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 3,
            username: "pass_search_2".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a3".to_owned(),
            ct0: "c3".to_owned(),
            pool: "search-pass".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 4,
            username: "viewer".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a4".to_owned(),
            ct0: "c4".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 4);
      for id in [1, 2, 3] {
         pool.mark_verified(id, api).await;
      }
      // Give the public account higher remaining quota than search-pass accounts
      // to prove paid requests still choose search-pass first, and public
      // requests never touch search-pass accounts.
      pool.update_session_limit(1, api, 187, 150, reset).await;
      pool.update_session_limit(2, api, 187, 40, reset).await;
      pool.update_session_limit(3, api, 187, 30, reset).await;

      // View requests never touch search or search-pass accounts.
      let view_lease = pool.acquire("x/UserTweets", None).await.unwrap();
      assert_eq!(view_lease.id, 4);
      drop(view_lease);

      // Public search always uses public search (#1) and never touches #2 or #3.
      let pub_lease = pool.acquire(api, None).await.unwrap();
      assert_eq!(pub_lease.id, 1);
      drop(pub_lease);

      // Paid search-pass always picks from the search-pass pool (#2 before #3),
      // even though public #1 has more remaining calls.
      let pass_lease = crate::api::budget::SEARCH_PASS
         .scope(true, pool.acquire(api, None))
         .await
         .unwrap();
      assert_eq!(pass_lease.id, 2);
      drop(pass_lease);

      // Exhaust the public pool: public search gets RateLimited and MUST NOT
      // touch search-pass accounts #2 or #3.
      pool.update_session_limit(1, api, 187, 0, reset).await;
      assert!(!pool.has_unlimited_excluding(api, None, &[]).await);
      assert!(matches!(
         pool.acquire(api, None).await,
         Err(Error::RateLimited)
      ));
      // Paid search-pass STILL works on its dedicated pool while public is exhausted!
      assert!(
         crate::api::budget::SEARCH_PASS
            .scope(true, pool.has_unlimited_excluding(api, None, &[]))
            .await
      );
      let pass_lease = crate::api::budget::SEARCH_PASS
         .scope(true, pool.acquire(api, None))
         .await
         .unwrap();
      assert!(matches!(pass_lease.id, 2 | 3));
      drop(pass_lease);

      // Add a fresh public search account (#5) and exhaust ALL search-pass
      // accounts (#2 spent, #3 resting).
      assert_eq!(
         pool
            .append_sessions(vec![crate::types::Session {
               id: 5,
               username: "pub_search_2".to_owned(),
               kind: SessionKind::Cookie,
               auth_token: "a5".to_owned(),
               ct0: "c5".to_owned(),
               pool: "search".to_owned(),
               ..crate::types::Session::default()
            }])
            .await,
         1
      );
      pool.mark_verified(5, api).await;
      pool.update_session_limit(5, api, 187, 50, reset).await;
      pool.update_session_limit(2, api, 187, 0, reset).await;
      pool.rest_endpoint(3, api).await;

      // Paid search-pass sees public #5 is available and falls back to it!
      assert!(
         crate::api::budget::SEARCH_PASS
            .scope(true, pool.has_unlimited_excluding(api, None, &[2, 3]))
            .await
      );
      let fallback_lease = crate::api::budget::SEARCH_PASS
         .scope(true, pool.acquire(api, None))
         .await
         .unwrap();
      assert_eq!(fallback_lease.id, 5);
      drop(fallback_lease);

      // When BOTH search-pass and public pools are rate-limited, paid search
      // returns RateLimited.
      pool.update_session_limit(5, api, 187, 0, reset).await;
      assert!(matches!(
         crate::api::budget::SEARCH_PASS
            .scope(true, pool.acquire(api, None))
            .await,
         Err(Error::RateLimited)
      ));

      // Demoting a search-pass account and reinstating it returns it to search-pass.
      pool.demote_to_view(2, None, "search refused").await;
      let demoted = pool.account_state(2).await.unwrap();
      assert_eq!(demoted.pool, "view");
      assert!(demoted.demoted_from_search);
      assert!(pool.reinstate(2).await);
      let reinstated = pool.account_state(2).await.unwrap();
      assert_eq!(reinstated.pool, "search-pass");
      assert_eq!(reinstated.home_pool, "search-pass");
      assert!(!reinstated.demoted_from_search);

      // Census separates search and search-pass cleanly.
      let census = pool.census().await;
      assert_eq!(census.search, 2);
      assert_eq!(census.search_pass, 2);
      assert_eq!(census.view, 1);
      let pass_op = census
         .operations
         .iter()
         .find(|op| op.operation == "SearchTimeline" && op.pool == "search-pass")
         .unwrap();
      assert_eq!(pass_op.accounts, 2);

      // When only search-pass accounts exist and all are rate-limited (no public
      // search accounts at all), paid search still reports RateLimited, not
      // NoSessions.
      let pass_only_pool = SessionPool::empty(2);
      assert_eq!(
         pass_only_pool
            .append_sessions(vec![crate::types::Session {
               id: 10,
               username: "solo_pass".to_owned(),
               kind: SessionKind::Cookie,
               auth_token: "a10".to_owned(),
               ct0: "c10".to_owned(),
               pool: "search-pass".to_owned(),
               ..crate::types::Session::default()
            }])
            .await,
         1
      );
      pass_only_pool.mark_verified(10, api).await;
      pass_only_pool
         .update_session_limit(10, api, 187, 0, reset)
         .await;
      assert!(matches!(
         crate::api::budget::SEARCH_PASS
            .scope(true, pass_only_pool.acquire(api, None))
            .await,
         Err(Error::RateLimited)
      ));
   }

   #[tokio::test]
   async fn search_capacity_sorts_each_pool_and_agrees_with_the_budget_ceiling() {
      let pool = SessionPool::empty(2);
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      let account = |id: i64, home: &str| {
         crate::types::Session {
            id,
            username: format!("account_{id}"),
            kind: SessionKind::Cookie,
            auth_token: format!("a{id}"),
            ct0: format!("c{id}"),
            pool: home.to_owned(),
            ..crate::types::Session::default()
         }
      };
      let mut sessions = vec![
         account(1, "search"),
         account(2, "search"),
         account(3, "search"),
         account(4, "search"),
         account(5, "search"),
         account(6, "search-pass"),
         account(7, "search-pass"),
         account(8, "search-pass"),
         account(9, "search-pass"),
         account(10, "search-pass"),
         account(11, "search-pass"),
         account(12, ""),
      ];
      // The search check leaves out an OAuth account that came without the
      // phone it was created on, so one left unverified in a search pool is
      // never going to be capacity.
      sessions.push(crate::types::Session {
         kind: SessionKind::OAuth,
         ..account(13, "search")
      });
      assert_eq!(pool.append_sessions(sessions).await, 13);
      assert!(!pool.search_audit_ids(api).await.contains(&13));

      // Public pool: #1 verified; #2 verified with its window spent and a
      // rest running; #3 verified under an account-wide limit; #4 never
      // verified; #5 rejected.
      for id in [1, 2, 3] {
         pool.mark_verified(id, api).await;
      }
      pool.update_session_limit(2, api, 187, 0, reset).await;
      pool.rest_endpoint(2, api).await;
      pool.mark_limited(3).await;
      pool.mark_rejected(5).await;

      // Search-pass pool: #6 verified; #7 verified in a 404 cooldown; #8
      // verified and then refused, which unverifies it; #9 never verified;
      // #10 moved to the view pool; #11 holding a stale ct0.
      for id in [6, 7, 8, 10, 11] {
         pool.mark_verified(id, api).await;
      }
      pool.slot(7).unwrap().write_limits(|lim| {
         lim.search_404_at = Some(time::OffsetDateTime::now_utc().unix_timestamp());
      });
      pool.mark_refused(8, api).await;
      pool.demote_to_view(10, None, "search refused").await;
      pool.mark_ct0_dead(11).await;

      let capacity = pool.search_capacity();
      assert_eq!(capacity.public, SearchPoolCapacity {
         ready:      2,
         recovering: 1,
         unverified: 1,
         overdue:    0,
      });
      assert_eq!(capacity.pass, SearchPoolCapacity {
         ready:      1,
         recovering: 1,
         unverified: 2,
         overdue:    0,
      });
      assert_eq!(capacity.ready(), 3);
      assert_eq!(capacity.owned(), 8);

      // The ceiling is the dashboard's: the same accounts, the same rate.
      assert_eq!(capacity.ready(), pool.available_for("SearchTimeline").await);
      assert!((capacity.calls_per_minute() - 10.0).abs() < 1.0e-9);

      // A search-pool account an operator has to act on is not capacity that
      // is on its way back.
      pool
         .slot(4)
         .unwrap()
         .write_limits(|lim| lim.search_banned = true);
      pool
         .slot(9)
         .unwrap()
         .write_limits(|lim| lim.suspended = true);
      let capacity = pool.search_capacity();
      assert_eq!(capacity.public.unverified, 0);
      assert_eq!(capacity.pass.unverified, 1);
      assert_eq!(capacity.ready(), pool.available_for("SearchTimeline").await);

      // One that has waited too long to be verified is not counted on any
      // longer, and is counted again the moment it is verified.
      let relaxed = std::sync::atomic::Ordering::Relaxed;
      let waiting = pool.slot(8).unwrap();
      assert_ne!(waiting.unverified_since.load(relaxed), 0);
      waiting.unverified_since.store(1, relaxed);
      let capacity = pool.search_capacity();
      assert_eq!((capacity.pass.unverified, capacity.pass.overdue), (0, 1));
      assert_eq!(capacity.pass.owned(), 2);
      waiting.write_limits(|lim| {
         lim.refused_ops.clear();
         lim.verify(api);
      });
      assert_eq!(waiting.unverified_since.load(relaxed), 0);
      let capacity = pool.search_capacity();
      assert_eq!((capacity.pass.ready, capacity.pass.overdue), (2, 0));
      // A view account is never waiting on the search check.
      assert_eq!(pool.slot(12).unwrap().unverified_since.load(relaxed), 0);
   }

   /// An account created on a phone is handed what the app asks, and never a
   /// call that would leave as a browser, not even when it is the only one.
   #[tokio::test]
   async fn a_phone_s_account_is_only_handed_the_app_s_calls() {
      use super::super::{
         android,
         endpoints,
         methods::SendAs,
      };

      let phone = |id: i64| crate::types::Session {
         id,
         username: format!("made_{id}"),
         kind: SessionKind::OAuth,
         oauth_token: format!("{id}-token"),
         oauth_secret: "secret".to_owned(),
         signup: Some(Box::default()),
         ..crate::types::Session::default()
      };
      let pool = SessionPool::empty_for_pacing_tests();
      assert_eq!(pool.append_sessions(vec![phone(1)]).await, 1);
      let app = android::key_for(SendAs::Android, endpoints::GRAPH_TWEET_DETAIL).unwrap();
      assert!(pool.has_unlimited(app, None, 0).await);
      assert_eq!(pool.acquire(app, None).await.unwrap().id, 1);
      assert!(pool.acquire_id(1, app).await.is_ok());
      for web in [
         endpoints::GRAPH_TWEET_DETAIL,
         endpoints::GRAPH_FOLLOWING,
         endpoints::STRATO_TRANSLATE,
         endpoints::ACCOUNT_SETTINGS,
      ] {
         assert!(!pool.has_unlimited(web, None, 0).await, "{web}");
         assert!(pool.acquire(web, None).await.is_err(), "{web}");
         assert!(pool.acquire_id(1, web).await.is_err(), "{web}");
      }

      // An account that is no phone's takes them, and is the one that does.
      let browser = crate::types::Session {
         signup: None,
         kind: SessionKind::Cookie,
         auth_token: "a".to_owned(),
         ct0: "c".to_owned(),
         ..phone(2)
      };
      assert_eq!(pool.append_sessions(vec![browser]).await, 1);
      for _ in 0..5 {
         let lease = pool.acquire(endpoints::GRAPH_FOLLOWING, None).await.unwrap();
         assert_eq!(lease.id, 2);
      }
   }

   /// A restart used to forget every rest, hand each resting account a call
   /// in its first seconds, and have X refuse the lot again.
   #[tokio::test]
   async fn a_restart_finds_a_resting_account_still_resting() {
      let api = super::super::endpoints::GRAPH_USER_TWEETS;
      let accounts = || {
         [1_i64, 2, 3]
            .into_iter()
            .map(|id| {
               crate::types::Session {
                  id,
                  username: format!("account_{id}"),
                  kind: SessionKind::Cookie,
                  auth_token: format!("a{id}"),
                  ct0: format!("c{id}"),
                  ..crate::types::Session::default()
               }
            })
            .collect::<Vec<_>>()
      };

      // The run before: X refused account 1 with a bare 429 just now, and
      // account 2 long enough ago that its rest and the memory of it are
      // over. A refusal is remembered for a day after its rest.
      let before = SessionPool::empty(2);
      assert_eq!(before.append_sessions(accounts()).await, 3);
      assert_eq!(before.rest_endpoint(1, api).await, Some(120));
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      before
         .slot(2)
         .unwrap()
         .write_limits(|lim| lim.rest_for_at(api, 120, now - 2 * 86_400));

      // What it saved, as the limits table hands it back.
      let saved = [1_i64, 2, 3]
         .into_iter()
         .map(|id| {
            let row = serde_json::to_value(&*before.slot(id).unwrap().read_limits()).unwrap();
            (id, serde_json::from_value(row).unwrap())
         })
         .collect::<std::collections::HashMap<i64, crate::types::SessionLimits>>();

      let after = SessionPool::empty(2);
      assert_eq!(after.append_sessions(accounts()).await, 3);
      assert_eq!(after.available_for(api).await, 3);
      assert_eq!(after.restore_limits(saved, now), (3, 1));

      // Account 1 is still sitting its rest out, and is not handed a call.
      assert_eq!(after.available_for(api).await, 2);
      let first = after.acquire(api, None).await.unwrap().id;
      let second = after
         .acquire_excluding(api, None, Some(first))
         .await
         .unwrap()
         .id;
      let mut handed_out = [first, second];
      handed_out.sort_unstable();
      assert_eq!(handed_out, [2, 3]);
      // The rest that ended two days ago was not carried over.
      assert!(after.slot(2).unwrap().read_limits().resting.is_empty());

      // X refusing it again straight after is a relapse, as it would have
      // been without the restart: the second rest is twice the first.
      let relapse = after.slot(1).unwrap().write_limits(|lim| {
         let until = lim.resting[api].until;
         lim.resting.get_mut(api).unwrap().until = until - 121;
         lim.rest(api)
      });
      assert_eq!(relapse, 240);
   }

   /// What a run keeps for search is under the id it was compiled with. A
   /// build with a newer id used to find none of it: an account that had
   /// spent its window, or was sitting search out, looked fresh to it.
   #[tokio::test]
   async fn a_restart_with_a_newer_search_id_finds_what_the_last_one_kept() {
      let get = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let post = super::super::endpoints::GRAPH_SEARCH_TIMELINE_POST;
      // The keys the limits table held for search on 2026-12-18.
      let old_get = "ph2fARFabkwfxqmSKQ1OPw/SearchTimeline";
      let old_post = "post:ph2fARFabkwfxqmSKQ1OPw/SearchTimeline";
      let older_get = "hyPfJYJ_XAtDYoslQc-Rgg/SearchTimeline";
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let accounts = [1_i64, 2, 3]
         .into_iter()
         .map(|id| {
            Session {
               id,
               username: format!("account_{id}"),
               kind: SessionKind::Cookie,
               auth_token: format!("a{id}"),
               ct0: format!("c{id}"),
               ..Session::default()
            }
         })
         .collect::<Vec<_>>();

      // Account 1 has spent its `POST` window. Account 2 is sitting the
      // `POST` out. Account 3 has a `GET` window with calls left, beside one
      // long reset that a build two ids ago left behind.
      let mut spent = SessionLimits::default();
      spent.update_limit(old_post, 50, 0, now + 600);
      let mut resting = SessionLimits::default();
      resting.rest_for_at(old_post, 120, now);
      let mut open = SessionLimits::default();
      open.update_limit(older_get, 50, 3, now - 86_400);
      open.update_limit(old_get, 50, 41, now + 300);
      let saved = HashMap::from([(1_i64, spent), (2, resting), (3, open)]);

      let after = SessionPool::empty(2);
      assert_eq!(after.append_sessions(accounts).await, 3);
      assert_eq!(after.restore_limits(saved, now), (3, 1));

      let kept = |id: i64| after.slot(id).unwrap().read_limits().clone();
      assert_eq!(
         kept(1).headroom_at(post, "SearchTimeline", now),
         Headroom::Blocked
      );
      assert!(kept(2).resting_at(post, now));
      assert_eq!(
         kept(3).headroom_at(get, "SearchTimeline", now),
         Headroom::Safe(41)
      );
      // Nothing is left where this build does not look.
      for id in 1..=3 {
         let limits = kept(id);
         let keys: Vec<&String> = limits.apis.keys().chain(limits.resting.keys()).collect();
         assert!(
            keys.iter().all(|key| *key == get || *key == post),
            "account {id}: {keys:?}"
         );
      }
   }

   /// The same through the limits table: the rest is written when it starts,
   /// and the pool a restart loads has the account still sitting it out.
   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn a_rest_is_written_to_postgres_and_a_restart_reads_it_back() {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      let socket = url
         .strip_prefix("host=")
         .and_then(|url| url.strip_suffix(" user=postgres dbname=postgres"))
         .unwrap();
      assert!(socket.starts_with("/tmp/teapot-runtime-test-"));
      let store = super::AccountStore::connect().await.unwrap();
      let file = format!("{socket}/rests.jsonl");
      fs::write(
         &file,
         concat!(
            r#"{"id":1,"username":"one","kind":"cookie","auth_token":"a1","ct0":"c1"}"#,
            "\n",
            r#"{"id":2,"username":"two","kind":"cookie","auth_token":"a2","ct0":"c2"}"#,
            "\n",
         ),
      )
      .await
      .unwrap();
      store.migrate_legacy(&file, "").await.unwrap();

      let api = super::super::endpoints::GRAPH_USER_TWEETS;
      let pool = SessionPool::from_store(store.clone(), 1).await.unwrap();
      assert_eq!(pool.available_for(api).await, 2);
      assert_eq!(pool.rest_endpoint(1, api).await, Some(120));
      assert_eq!(pool.available_for(api).await, 1);

      // The writer gathers accounts for two seconds before it flushes.
      timeout(Duration::from_secs(25), async {
         let limits = super::limits_db::Connected::connect().await.unwrap();
         loop {
            let saved = limits.load().await.unwrap();
            if saved
               .get(&1)
               .is_some_and(|row| row.resting.contains_key(api))
            {
               break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
         }
      })
      .await
      .unwrap();

      let restart = SessionPool::from_store(store, 1).await.unwrap();
      assert_eq!(restart.available_for(api).await, 1);
      assert_eq!(restart.acquire(api, None).await.unwrap().id, 2);
   }

   #[tokio::test]
   async fn bulk_pool_transfer_prioritizes_ready_accounts_and_skips_dead_ones() {
      let pool = SessionPool::empty(2);
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "pass_unverified".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a1".to_owned(),
            ct0: "c1".to_owned(),
            pool: "search-pass".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "pass_ready".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a2".to_owned(),
            ct0: "c2".to_owned(),
            pool: "search-pass".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 3,
            username: "pass_rejected".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a3".to_owned(),
            ct0: "c3".to_owned(),
            pool: "search-pass".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 4,
            username: "viewer".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a4".to_owned(),
            ct0: "c4".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 4);
      pool.mark_verified(2, api).await;
      pool.mark_rejected(3).await;

      assert_eq!(pool.search_pool_counts(), (0, 2));

      // Moving 1 account from search-pass to public search picks the ready,
      // verified account (#2) and preserves its verified status.
      let moved = pool
         .move_search_pool_accounts(
            super::AccountPool::SearchPass,
            super::AccountPool::Search,
            1,
         )
         .await
         .unwrap();
      assert_eq!(moved.moved, 1);
      assert_eq!(moved.available_before, 2);
      assert_eq!((moved.search_after, moved.search_pass_after), (1, 1));
      let state2 = pool.account_state(2).await.unwrap();
      assert_eq!(state2.pool, "search");
      assert!(state2.verified_operations.contains_key("SearchTimeline"));
      assert_eq!(pool.account_state(1).await.unwrap().pool, "search-pass");
      assert_eq!(pool.account_state(3).await.unwrap().pool, "rejected");
      assert_eq!(pool.account_state(4).await.unwrap().pool, "view");

      // Public search immediately acquires #2 without re-verifying.
      let lease = pool.acquire(api, None).await.unwrap();
      assert_eq!(lease.id, 2);
      drop(lease);

      // Moving more than available back to search-pass moves all public search
      // accounts cleanly.
      let back = pool
         .move_search_pool_accounts(
            super::AccountPool::Search,
            super::AccountPool::SearchPass,
            50,
         )
         .await
         .unwrap();
      assert_eq!(back.moved, 1);
      assert_eq!((back.search_after, back.search_pass_after), (0, 2));
      assert_eq!(pool.account_state(2).await.unwrap().pool, "search-pass");
   }

   #[tokio::test]
   async fn suspended_search_gate_marks_suspended_and_skips_recovery_without_retiring() {
      let pool = SessionPool::empty(2);
      let api = "ph2f/SearchTimeline";
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "pass_acc".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a1".to_owned(),
            ct0: "c1".to_owned(),
            pool: "search-pass".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "healthy_pass".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a2".to_owned(),
            ct0: "c2".to_owned(),
            pool: "search-pass".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 2);
      pool.mark_verified(1, api).await;
      pool.mark_verified(2, api).await;

      // LatestTabSrpDenySuspendedUsers immediately marks suspended + search_banned
      // and moves the account to the view pool without retiring it.
      pool
         .note_suspended(
            1,
            SuspensionProbe::SearchGate,
            None,
            "SearchTimeline refused by suspended-users gate (LatestTabSrpDenySuspendedUsers)",
         )
         .await;

      let state1 = pool.account_state(1).await.unwrap();
      assert_eq!(state1.pool, "view");
      assert!(state1.suspended);
      assert!(state1.search_banned);
      assert!(!state1.retired);
      assert!(state1.demoted_from_search);
      assert_eq!(state1.filters_retry_at, i64::MAX);

      // Skipped by trickle search recovery and closed to lists/communities/settings,
      // while remaining usable for profile reads.
      assert!(pool.demoted_search_candidates(10).await.is_empty());
      assert!(pool.acquire_id(1, api).await.is_err());
      assert!(
         pool
            .acquire_id(1, "id/ListLatestTweetsTimeline")
            .await
            .is_err()
      );
      assert!(pool.acquire_id(1, "id/CommunityQuery").await.is_err());
      assert!(pool.acquire_id(1, "id/UserTweets").await.is_err());
      assert!(pool.acquire_id(1, "id/UserByScreenName").await.is_err());
      assert!(pool.acquire_id(1, "id/TweetDetail").await.is_err());
      assert!(pool.acquire_id(1, "id/UserResultByIdQuery").await.is_ok());
      assert!(
         pool
            .pending_filter_sync_ids()
            .await
            .iter()
            .all(|&id| id != 1)
      );

      // A second SearchGate or ProfileTimeline refusal on the already-suspended
      // view account never retires it.
      pool
         .note_suspended(1, SuspensionProbe::SearchGate, None, "gate again")
         .await;
      pool
         .note_suspended(
            1,
            SuspensionProbe::ProfileTimeline,
            None,
            "Profile/timeline call refused (code 64)",
         )
         .await;
      assert!(!pool.account_state(1).await.unwrap().retired);
      assert!(pool.acquire_id(1, "id/UserResultByIdQuery").await.is_ok());

      // Manual reinstate still knows it originated from search-pass.
      assert!(pool.reinstate(1).await);
      let restored = pool.account_state(1).await.unwrap();
      assert_eq!(restored.pool, "search-pass");
      assert!(!restored.suspended);
      assert!(!restored.search_banned);
   }

   #[tokio::test]
   async fn search_concurrency_is_capped_at_one_even_when_view_concurrency_is_higher() {
      let pool = SessionPool::empty(4);
      let search = "ph2f/SearchTimeline";
      let view = "id/UserTweets";
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "searcher".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a1".to_owned(),
            ct0: "c1".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "viewer".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a2".to_owned(),
            ct0: "c2".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 2);
      pool.mark_verified(1, search).await;

      // Search account only allows 1 concurrent call despite max_concurrency = 4.
      let s_lease = pool.acquire(search, None).await.unwrap();
      assert_eq!(s_lease.id, 1);
      assert_eq!(pool.account_state(1).await.unwrap().active_calls, 1);
      assert!(pool.acquire_free(search, None).await.unwrap().is_none());
      drop(s_lease);
      assert_eq!(pool.account_state(1).await.unwrap().active_calls, 0);

      // View account still allows all 4 concurrent calls.
      let v1 = pool.acquire(view, None).await.unwrap();
      let v2 = pool.acquire(view, None).await.unwrap();
      let v3 = pool.acquire(view, None).await.unwrap();
      let v4 = pool.acquire(view, None).await.unwrap();
      assert_eq!(pool.account_state(2).await.unwrap().active_calls, 4);
      assert!(pool.acquire_free(view, None).await.unwrap().is_none());
      drop((v1, v2, v3, v4));
   }

   #[tokio::test]
   async fn search_pacing_enforces_rotation_jitter_daily_cap_and_warmup() {
      let pacing = crate::config::SearchPacingConfig {
         enabled:               true,
         use_post:              false,
         request_mode:          Some(crate::types::SearchRequestMode::Get),
         min_interval_secs:     15,
         daily_cap:             10,
         warmup_days:           5,
         warmup_start_fraction: 0.2, // Day 0: cap=2, min_interval=75s
      };
      let pool = SessionPool::empty(2).with_search_pacing(pacing);
      let api = "ph2f/SearchTimeline";
      let sessions = (1..=2_i64)
         .map(|id| {
            crate::types::Session {
               id,
               username: format!("s{id}"),
               kind: SessionKind::Cookie,
               auth_token: format!("a{id}"),
               ct0: format!("c{id}"),
               pool: "search".to_owned(),
               ..crate::types::Session::default()
            }
         })
         .collect();
      assert_eq!(pool.append_sessions(sessions).await, 2);
      for id in [1, 2] {
         pool.mark_verified(id, api).await;
      }
      // Account 1 took the last search; account 2 has never searched => it is
      // account 2's turn.
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      searched(&pool, 1);

      let first = pool.acquire(api, None).await.unwrap();
      assert_eq!(
         first.id, 2,
         "the search goes to the account whose turn it is"
      );
      drop(first);

      // Account #2 is now paced for 75..=105s, so the next acquire picks #1.
      let second = pool.acquire(api, None).await.unwrap();
      assert_eq!(second.id, 1);
      drop(second);

      // Both accounts are now paced: acquire returns RateLimited, while
      // search_capacity still reports both as ready so auto-buy does not panic.
      assert!(matches!(
         pool.acquire(api, None).await,
         Err(Error::RateLimited)
      ));
      assert_eq!(pool.search_capacity().public.ready, 2);

      // Advance account #2 past its interval wait (still same UTC day): it can
      // take call #2 of day 0 (reaching day-0 cap = 2), then is daily-capped.
      pool.slot(2).unwrap().write_limits(|lim| {
         lim.search_next_at = now - 1;
      });
      let third = pool.acquire(api, None).await.unwrap();
      assert_eq!(third.id, 2);
      drop(third);

      // Even after clearing search_next_at, day-0 daily cap (2) blocks #2.
      pool.slot(2).unwrap().write_limits(|lim| {
         lim.search_next_at = 0;
      });
      assert!(matches!(
         pool.acquire(api, None).await,
         Err(Error::RateLimited)
      ));

      // Next UTC day resets daily count and ramps warm-up cap upward.
      let tomorrow = now + 86_400;
      let slot2 = pool.slot(2).unwrap();
      let lim2 = slot2.read_limits();
      assert!(lim2.search_daily_capped_at(now, &pacing));
      assert!(!lim2.search_daily_capped_at(tomorrow, &pacing));
      drop(lim2);

      // GET and POST buckets stay independent under Both mode: exhausting POST
      // leaves GET free, and census marks the account spent only once BOTH
      // buckets are exhausted.
      let post_api = super::super::endpoints::GRAPH_SEARCH_TIMELINE_POST;
      let get_api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      pool
         .update_session_limit(1, get_api, 187, 0, now + 600)
         .await;
      pool
         .update_session_limit(1, post_api, 187, 100, now + 600)
         .await;
      pool.set_search_pacing(
         crate::config::SearchPacingConfig::disabled()
            .with_request_mode(crate::types::SearchRequestMode::Both),
      );
      assert!(
         !pool
            .slot(1)
            .unwrap()
            .read_limits()
            .apis
            .contains_key(get_api)
      );
      assert!(
         pool
            .slot(1)
            .unwrap()
            .read_limits()
            .apis
            .contains_key(post_api)
      );

      // Exhaust POST on account 1 while GET still has budget -> GET acquire works
      // and census still counts account 1 as free (not spent).
      pool
         .update_session_limit(1, post_api, 187, 0, now + 600)
         .await;
      pool
         .update_session_limit(1, get_api, 50, 25, now + 600)
         .await;
      pool
         .update_session_limit(2, post_api, 187, 0, now + 600)
         .await;
      pool
         .update_session_limit(2, get_api, 50, 0, now + 600)
         .await;
      let census = pool.census().await;
      let search_row = census
         .operations
         .iter()
         .find(|op| op.operation == "SearchTimeline" && op.pool == "search")
         .unwrap();
      assert_eq!(search_row.free, 1);
      assert_eq!(search_row.spent, 1);
      assert!(matches!(
         pool.acquire(post_api, None).await,
         Err(Error::RateLimited)
      ));
      let get_lease = pool.acquire(get_api, None).await.unwrap();
      assert_eq!(get_lease.id, 1);
      drop(get_lease);
   }

   #[tokio::test]
   async fn settings_refusal_escalates_backoff_and_stops_retrying_search_banned_view_accounts() {
      let pool = SessionPool::empty(2);
      let sessions = vec![
         crate::types::Session {
            id: 1,
            username: "live_search".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a1".to_owned(),
            ct0: "c1".to_owned(),
            pool: "search".to_owned(),
            ..crate::types::Session::default()
         },
         crate::types::Session {
            id: 2,
            username: "banned_view".to_owned(),
            kind: SessionKind::Cookie,
            auth_token: "a2".to_owned(),
            ct0: "c2".to_owned(),
            ..crate::types::Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 2);
      pool.mark_verified(1, "ph2f/SearchTimeline").await;
      pool
         .slot(2)
         .unwrap()
         .write_limits(|lim| lim.search_banned = true);

      // First refusal on live search account backs off ~7 days without demoting.
      let before = time::OffsetDateTime::now_utc().unix_timestamp();
      pool
         .note_suspended(1, SuspensionProbe::Settings, None, "refused 1")
         .await;
      let retry1 = pool.account_state(1).await.unwrap().filters_retry_at;
      assert!(retry1 >= before + 6 * 86_400 && retry1 < before + 8 * 86_400);
      assert_eq!(pool.account_state(1).await.unwrap().pool, "search");

      // Repeat refusal escalates to ~30 days.
      pool
         .note_suspended(1, SuspensionProbe::Settings, None, "refused 2")
         .await;
      let retry2 = pool.account_state(1).await.unwrap().filters_retry_at;
      assert!(retry2 >= before + 29 * 86_400);

      // Already search-banned view account stops retrying settings writes altogether.
      pool
         .note_suspended(2, SuspensionProbe::Settings, None, "refused view")
         .await;
      assert_eq!(
         pool.account_state(2).await.unwrap().filters_retry_at,
         i64::MAX
      );
      assert!(pool.pending_filter_sync_ids().await.is_empty());
   }

   #[tokio::test]
   async fn rest_search_failure_rests_both_buckets_and_keeps_account_at_back_of_rotation() {
      let pool = SessionPool::empty(2);
      let get_api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let post_api = super::super::endpoints::GRAPH_SEARCH_TIMELINE_POST;
      let sessions = (1..=2_i64)
         .map(|id| {
            crate::types::Session {
               id,
               username: format!("s{id}"),
               kind: SessionKind::Cookie,
               auth_token: format!("a{id}"),
               ct0: format!("c{id}"),
               pool: "search".to_owned(),
               ..crate::types::Session::default()
            }
         })
         .collect();
      assert_eq!(pool.append_sessions(sessions).await, 2);
      for id in [1, 2] {
         pool.mark_verified(id, get_api).await;
      }
      // Account 1 searched before account 2 did, so it is the next in line.
      searched(&pool, 1);
      searched(&pool, 2);
      let turn = |id: i64| pool.slot(id).unwrap().read_limits().search_turn;
      assert!(turn(1) < turn(2));

      // Account 1 fails on POST SearchTimeline -> BOTH POST and GET buckets must
      // rest so Both-mode spillover never reuses account 1.
      pool.rest_search_failure(1, post_api, super::SEARCH_FAILURE_REST_SECS);
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      {
         let slot1 = pool.slot(1).unwrap();
         let lim1 = slot1.read_limits();
         assert!(lim1.resting_at(post_api, now));
         assert!(lim1.resting_at(get_api, now));
      }
      assert!(
         turn(1) > turn(2),
         "failed search account must go to the back of the rotation, never stay at the front"
      );

      // Next acquire on EITHER GET or POST must route strictly to account 2.
      let get_lease = pool.acquire(get_api, None).await.unwrap();
      assert_eq!(get_lease.id, 2);
      drop(get_lease);
      let post_lease = pool.acquire(post_api, None).await.unwrap();
      assert_eq!(post_lease.id, 2);
      drop(post_lease);

      // Even if only account 1 is left when account 2 is excluded, acquire must
      // refuse rather than reuse resting account 1.
      assert!(matches!(
         pool.acquire_excluding(get_api, None, Some(2)).await,
         Err(Error::RateLimited)
      ));
      assert!(matches!(
         pool.acquire_excluding(post_api, None, Some(2)).await,
         Err(Error::RateLimited)
      ));
   }

   #[tokio::test]
   async fn search_pacing_supports_3m_and_5m_intervals_and_clamps_on_live_decrease() {
      let three_min = crate::config::SearchPacingConfig {
         enabled:               true,
         use_post:              false,
         request_mode:          Some(crate::types::SearchRequestMode::Get),
         min_interval_secs:     180,
         daily_cap:             0,
         warmup_days:           0,
         warmup_start_fraction: 1.0,
      };
      let pool = SessionPool::empty(2).with_search_pacing(three_min);
      let api = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let sessions = vec![crate::types::Session {
         id: 1,
         username: "s1".to_owned(),
         kind: SessionKind::Cookie,
         auth_token: "a1".to_owned(),
         ct0: "c1".to_owned(),
         pool: "search".to_owned(),
         ..crate::types::Session::default()
      }];
      assert_eq!(pool.append_sessions(sessions).await, 1);
      pool.mark_verified(1, api).await;

      let before = time::OffsetDateTime::now_utc().unix_timestamp();
      let lease = pool.acquire(api, None).await.unwrap();
      assert_eq!(lease.id, 1);
      drop(lease);

      let next_at = pool.slot(1).unwrap().read_limits().search_next_at;
      assert!(
         next_at >= before + 180 && next_at <= before + 255,
         "3-minute pacing must schedule next search in [180s, 252s], got {}s",
         next_at - before
      );
      // Immediately re-acquiring is blocked by pacing even across POST bucket.
      assert!(matches!(
         pool.acquire(api, None).await,
         Err(Error::RateLimited)
      ));
      assert!(matches!(
         pool
            .acquire(super::super::endpoints::GRAPH_SEARCH_TIMELINE_POST, None)
            .await,
         Err(Error::RateLimited)
      ));

      // Raising to 5 minutes (300s), then lowering to 60s clamps an outsized
      // existing search_next_at down to at most ceil(60 * 1.4) = 84s from now.
      pool.slot(1).unwrap().write_limits(|lim| {
         lim.search_next_at = before + 600;
      });
      pool.set_search_pacing(crate::config::SearchPacingConfig {
         min_interval_secs: 60,
         ..three_min
      });
      let clamped = pool.slot(1).unwrap().read_limits().search_next_at;
      let after = time::OffsetDateTime::now_utc().unix_timestamp();
      assert!(
         clamped <= after + 85,
         "lowering min_interval_secs live must clamp stale search_next_at; got +{}s",
         clamped - after
      );
   }

   #[tokio::test]
   async fn view_pass_pool_isolates_public_falls_back_moves_and_enforces_view_pacing() {
      use crate::types::{
         AccountPool,
         Session,
      };
      let pool = SessionPool::empty(2);
      let sessions = vec![
         Session {
            id: 1,
            username: "public_clean".into(),
            kind: SessionKind::Cookie,
            pool: "view".into(),
            ..Session::default()
         },
         Session {
            id: 2,
            username: "pass_clean".into(),
            kind: SessionKind::Cookie,
            pool: "view-pass".into(),
            ..Session::default()
         },
         Session {
            id: 3,
            username: "public_suspended".into(),
            kind: SessionKind::Cookie,
            pool: "view".into(),
            ..Session::default()
         },
      ];
      assert_eq!(pool.append_sessions(sessions).await, 3);
      pool.slot(3).unwrap().write_limits(|lim| {
         lim.suspended = true;
      });

      assert_eq!(pool.view_clean_pool_counts(), (1, 1));
      let census = pool.census().await;
      assert_eq!(census.view_clean, 1);
      assert_eq!(census.view_pass, 1);
      assert!(census.operations.iter().any(|op| op.pool == "view-pass"));

      let detail_api = super::super::endpoints::GRAPH_TWEET_DETAIL;

      // Public visitor NEVER gets view-pass account 2.
      let pub_lease = super::super::budget::SEARCH_PASS
         .scope(false, pool.acquire(detail_api, None))
         .await
         .unwrap();
      assert_eq!(pub_lease.id, 1);
      drop(pub_lease);

      // Paid timeline reads prefer view-pass, including both queries that
      // can back user_with_replies. They don't need SearchTimeline accounts.
      for api in [
         detail_api,
         super::super::endpoints::GRAPH_COMMUNITY_TWEETS,
         super::super::endpoints::GRAPH_USER_REPLIES,
         super::super::endpoints::GRAPH_USER_TWEETS_AND_REPLIES_V2,
      ] {
         let pass_lease = super::super::budget::SEARCH_PASS
            .scope(true, pool.acquire(api, None))
            .await
            .unwrap();
         assert_eq!(pass_lease.id, 2, "{api}");
      }

      // Enable view-clean pacing (120s interval): account 2 is paced after 1 call,
      // so Search Pass holder falls back to public clean account 1, then both are paced.
      pool.set_view_pacing(crate::config::ViewPacingConfig {
         enabled:               true,
         min_interval_secs:     120,
         daily_cap:             0,
         warmup_days:           0,
         warmup_start_fraction: 1.0,
      });
      let first = super::super::budget::SEARCH_PASS
         .scope(true, pool.acquire(detail_api, None))
         .await
         .unwrap();
      assert_eq!(first.id, 2);
      drop(first);

      let fallback = super::super::budget::SEARCH_PASS
         .scope(true, pool.acquire(detail_api, None))
         .await
         .unwrap();
      assert_eq!(fallback.id, 1);
      drop(fallback);

      // Now both clean accounts are paced; suspended account 3 cannot serve TweetDetail.
      assert!(matches!(
         super::super::budget::SEARCH_PASS
            .scope(true, pool.acquire(detail_api, None))
            .await,
         Err(Error::RateLimited)
      ));
      // Open endpoint (UserResultByIdQuery) is NOT paced and MUST prefer
      // suspended account 3 so clean accounts 1 & 2 are never wasted on it.
      let open_lease = super::super::budget::SEARCH_PASS
         .scope(false, pool.acquire(super::super::endpoints::GRAPH_USER_BY_ID, None))
         .await
         .unwrap();
      assert_eq!(open_lease.id, 3);
      drop(open_lease);

      // Bulk transfer moves only non-suspended clean accounts between view-clean and view-pass.
      let moved = pool
         .move_view_pool_accounts(AccountPool::View, AccountPool::ViewPass, 10)
         .await
         .unwrap();
      assert_eq!(moved.moved, 1);
      assert_eq!(moved.view_clean_after, 0);
      assert_eq!(moved.view_pass_after, 2);

      let moved_back = pool
         .move_view_pool_accounts(AccountPool::ViewPass, AccountPool::View, 1)
         .await
         .unwrap();
      assert_eq!(moved_back.moved, 1);
      assert_eq!(moved_back.view_clean_after, 1);
      assert_eq!(moved_back.view_pass_after, 1);

      // Cross-pool transfer: move view-pass -> search-pass -> public view-clean -> view-pass.
      let to_sp = pool
         .move_pool_accounts(AccountPool::ViewPass, AccountPool::SearchPass, 1)
         .await
         .unwrap();
      assert_eq!(to_sp.moved, 1);
      assert_eq!(to_sp.search_pass_after, 1);
      assert_eq!(to_sp.view_pass_after, 0);

      let sp_to_vp = pool
         .move_pool_accounts(AccountPool::SearchPass, AccountPool::ViewPass, 1)
         .await
         .unwrap();
      assert_eq!(sp_to_vp.moved, 1);
      assert_eq!(sp_to_vp.search_pass_after, 0);
      assert_eq!(sp_to_vp.view_pass_after, 1);

      let vp_to_pub = pool
         .move_pool_accounts(AccountPool::ViewPass, AccountPool::View, 1)
         .await
         .unwrap();
      assert_eq!(vp_to_pub.moved, 1);
      assert_eq!(vp_to_pub.view_clean_after, 2);
      assert_eq!(vp_to_pub.view_pass_after, 0);
   }

   /// A cookie account in the pool for profile and post reads.
   fn view_account(id: i64) -> crate::types::Session {
      crate::types::Session {
         id,
         username: format!("view_{id}"),
         kind: SessionKind::Cookie,
         auth_token: format!("a{id}"),
         ct0: format!("c{id}"),
         ..crate::types::Session::default()
      }
   }

   /// What is left of the window `key` is counted in, on account `id`.
   fn left(pool: &SessionPool, id: i64, key: &str) -> i32 {
      pool
         .slot(id)
         .unwrap()
         .read_limits()
         .window(key)
         .unwrap()
         .remaining
   }

   /// X counts a query's `GET` and its `POST` against separate windows. An
   /// account with nothing left one way is not asked that way, where X would
   /// refuse it and the call would be spent finding out, and is still used
   /// the other way.
   #[tokio::test]
   async fn an_account_spent_one_way_is_passed_over_for_it_and_used_the_other_way() {
      let get = super::super::endpoints::GRAPH_TWEET_DETAIL;
      let post = format!("post:{get}");
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions(vec![view_account(1), view_account(2)])
            .await,
         2
      );
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      // X answered account 1's POST with nothing left and its GET with 40.
      pool.update_session_limit(1, &post, 300, 0, reset).await;
      pool.update_session_limit(1, get, 300, 40, reset).await;
      // Account 2 the other way about.
      pool.update_session_limit(2, get, 300, 0, reset).await;
      pool.update_session_limit(2, &post, 300, 25, reset).await;

      for _ in 0..3 {
         let posted = pool.acquire(&post, None).await.unwrap();
         assert_eq!(posted.id, 2);
         drop(posted);
         let got = pool.acquire(get, None).await.unwrap();
         assert_eq!(got.id, 1);
         drop(got);
      }
      // Each call came off the window it was sent against.
      assert_eq!(left(&pool, 2, &post), 22);
      assert_eq!(left(&pool, 1, get), 37);
      assert_eq!(left(&pool, 1, &post), 0);
      assert_eq!(left(&pool, 2, get), 0);

      // Without account 2 there is nobody to post from, and the pool says so
      // before a call is made. The GET is still there.
      assert!(matches!(
         pool.acquire_excluding(&post, None, Some(2)).await,
         Err(Error::RateLimited)
      ));
      assert!(!pool.has_unlimited_excluding(&post, None, &[2]).await);
      assert!(pool.has_unlimited_excluding(&post, None, &[1]).await);
      assert!(pool.has_unlimited_excluding(get, None, &[2]).await);
      assert!(!pool.has_unlimited_excluding(get, None, &[1]).await);
      let got = pool.acquire_excluding(get, None, Some(2)).await.unwrap();
      assert_eq!(got.id, 1);
      drop(got);

      // A pool of one. The account that was refused the POST is the only
      // one there is: left out as already tried, there is nobody, which is
      // how the caller knows to ask it for the GET all the same.
      let small = SessionPool::empty(2);
      assert_eq!(small.append_sessions(vec![view_account(1)]).await, 1);
      small.update_session_limit(1, &post, 300, 0, reset).await;
      assert!(matches!(
         small.acquire(&post, None).await,
         Err(Error::RateLimited)
      ));
      assert!(matches!(
         small.acquire_where(get, None, |id| id != 1).await,
         Err(Error::NoSessions)
      ));
      assert_eq!(small.acquire(get, None).await.unwrap().id, 1);
   }

   /// A bare 429 is X refusing the account the query, and it refuses the
   /// other verb the same. The account sits the query out both ways, so the
   /// refusal is not asked for a second time the other way.
   #[tokio::test]
   async fn an_account_refused_one_way_is_not_asked_the_other_way() {
      use super::super::endpoints;
      let get = endpoints::GRAPH_USER_BY_ID;
      let post = format!("post:{get}");
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions(vec![view_account(1), view_account(2)])
            .await,
         2
      );
      // X answered account 1's POST with a bare 429.
      assert_eq!(pool.rest_endpoint(1, &post).await, Some(120));
      for key in [get, post.as_str()] {
         for _ in 0..3 {
            let lease = pool.acquire(key, None).await.unwrap();
            assert_eq!(lease.id, 2, "{key}");
         }
         assert!(
            !pool.has_unlimited_excluding(key, None, &[2]).await,
            "{key}"
         );
      }
      // Another query still has the account, either way.
      for other in [
         endpoints::GRAPH_RETWEETERS.to_owned(),
         format!("post:{}", endpoints::GRAPH_RETWEETERS),
      ] {
         let lease = pool
            .acquire_where(&other, None, |id| id == 1)
            .await
            .unwrap();
         assert_eq!(lease.id, 1, "{other}");
      }
      // Refused again straight after its rest, this time as a GET: the
      // second refusal in a row, whichever verb each was.
      let again = pool.slot(1).unwrap().write_limits(|lim| {
         let until = lim.resting[get].until;
         lim.resting.get_mut(get).unwrap().until = until - 121;
         lim.rest(get)
      });
      assert_eq!(again, 240);
      assert!(matches!(
         pool.acquire_where(&post, None, |id| id == 1).await,
         Err(Error::RateLimited)
      ));
   }

   /// A query sent both ways does not wait in line one way while an account
   /// is free the other way. X counts the two apart, so the accounts with a
   /// `POST` left and the ones with a `GET` left are often different ones.
   #[tokio::test]
   async fn a_call_that_can_go_either_way_takes_the_way_with_an_account_free() {
      use super::super::methods::Budget;
      let get = super::super::endpoints::GRAPH_TWEET_DETAIL;
      let post = format!("post:{get}");
      // One call at a time on each account.
      let pool = SessionPool::empty(1);
      assert_eq!(
         pool
            .append_sessions(vec![view_account(1), view_account(2)])
            .await,
         2
      );
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      // Account 1 has only its POST window left, account 2 only its GET.
      pool.update_session_limit(1, get, 300, 0, reset).await;
      pool.update_session_limit(1, &post, 300, 50, reset).await;
      pool.update_session_limit(2, &post, 300, 0, reset).await;
      pool.update_session_limit(2, get, 300, 50, reset).await;

      // An account is free the first way: the call goes that way.
      let (key, lease) = pool.acquire_either(&post, get).await;
      let posted = lease.unwrap();
      assert_eq!((key, posted.id), (post.as_str(), 1));
      // Account 1 is mid-call now, and no other has a POST left. The next
      // call does not wait for it: account 2 is free for the GET.
      let (key, lease) = timeout(Duration::from_millis(250), pool.acquire_either(&post, get))
         .await
         .expect("waited in line with an account free the other way");
      let got = lease.unwrap();
      assert_eq!((key, got.id), (get, 2));

      // Both are mid-call: the third call waits in line the first way, and
      // is handed that account when it frees.
      let waiting_pool = pool.clone();
      let first = post.clone();
      let waiting = tokio::spawn(async move {
         let (key, lease) = waiting_pool.acquire_either(&first, get).await;
         (key.to_owned(), lease.map(|lease| lease.id))
      });
      tokio::time::sleep(Duration::from_millis(40)).await;
      assert!(!waiting.is_finished());
      drop(posted);
      let (key, id) = timeout(Duration::from_millis(500), waiting)
         .await
         .unwrap()
         .unwrap();
      assert_eq!((key.as_str(), id.unwrap()), (post.as_str(), 1));
      drop(got);

      // No account has the first way's window left: the call is told at
      // once, for its caller to go the other way, and the pool remembers,
      // so the calls after it start there.
      pool.update_session_limit(1, &post, 300, 0, reset).await;
      let (key, lease) = pool.acquire_either(&post, get).await;
      assert_eq!(key, post);
      assert!(matches!(lease, Err(Error::RateLimited)));
      assert_eq!(
         pool.request_methods().budget("TweetDetail", true),
         Budget::Seen(false)
      );
      assert!(!pool.has_budget(&post).await);
      assert!(pool.has_budget(get).await);
      // The other way about, the GET is the first way and is still there.
      let (key, lease) = pool.acquire_either(get, &post).await;
      assert_eq!((key, lease.unwrap().id), (get, 2));
   }

   /// X keeps one window for every call that has none of its own: the
   /// `POST` of most queries, and translating a post. The pool keeps one
   /// too: what one call spends is gone for the others, and an account X
   /// turned away on one is not offered to the next.
   #[tokio::test]
   async fn the_shared_window_is_one_budget_for_every_call_on_it() {
      use super::super::endpoints;
      let post = |endpoint: &str| format!("post:{endpoint}");
      let retweeters = post(endpoints::GRAPH_RETWEETERS);
      let media = post(endpoints::GRAPH_USER_MEDIA_V2);
      let space = post(endpoints::GRAPH_AUDIO_SPACE);
      let profile = post(endpoints::GRAPH_USER_BY_ID);
      let detail = post(endpoints::GRAPH_TWEET_DETAIL);
      let pool = SessionPool::empty(4);
      assert_eq!(pool.append_sessions(vec![view_account(1)]).await, 1);
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;

      // X answered a POST of Retweeters: 2 of 187 left. That is the one
      // record the account has, whichever query it came from.
      pool
         .update_session_limit(1, &retweeters, 187, 2, reset)
         .await;
      {
         let slot = pool.slot(1).unwrap();
         let lim = slot.read_limits();
         assert_eq!(lim.apis.len(), 1);
         assert_eq!(lim.apis[crate::types::SHARED_WINDOW_KEY].remaining, 2);
      }

      // Two other queries on the window take them.
      let first = pool.acquire(&media, None).await.unwrap();
      let second = pool.acquire(&space, None).await.unwrap();
      assert_eq!((first.id, second.id), (1, 1));
      // The account is not handed a third, whichever query asks.
      for spent in [&retweeters, &media, &space, &profile] {
         assert!(
            matches!(pool.acquire(spent, None).await, Err(Error::RateLimited)),
            "{spent}"
         );
         assert!(
            !pool.has_unlimited_excluding(spent, None, &[]).await,
            "{spent}"
         );
      }
      // Nor a translation, which X counts in the same window.
      assert!(matches!(
         pool
            .acquire(endpoints::STRATO_TRANSLATE, Some(SessionKind::Cookie))
            .await,
         Err(Error::RateLimited)
      ));
      assert!(
         !pool
            .has_unlimited(endpoints::STRATO_TRANSLATE, Some(SessionKind::Cookie), 0)
            .await
      );
      // Their GETs are other windows, and so is the POST of a query that has
      // a window of its own.
      for open in [
         endpoints::GRAPH_RETWEETERS,
         endpoints::GRAPH_USER_MEDIA_V2,
         detail.as_str(),
      ] {
         assert!(
            pool.has_unlimited_excluding(open, None, &[]).await,
            "{open}"
         );
         let lease = pool.acquire(open, None).await.unwrap();
         assert_eq!(lease.id, 1, "{open}");
      }

      // A call that never reached X gives its one back, to all of them.
      pool.refund_if_metered(&second, &space).await;
      drop((first, second));
      let again = pool.acquire(&retweeters, None).await.unwrap();
      assert_eq!(again.id, 1);
      drop(again);
      assert!(matches!(
         pool.acquire(&media, None).await,
         Err(Error::RateLimited)
      ));

      // A second account. Headers that come back late for one query do not
      // raise the window over another query's calls still on their way.
      assert_eq!(pool.append_sessions(vec![view_account(2)]).await, 1);
      pool
         .update_session_limit(2, &retweeters, 187, 100, reset)
         .await;
      let one = pool.acquire(&media, None).await.unwrap();
      let two = pool.acquire(&space, None).await.unwrap();
      assert_eq!((one.id, two.id), (2, 2));
      pool
         .update_session_limit(2, &retweeters, 187, 99, reset)
         .await;
      assert_eq!(left(&pool, 2, &profile), 98);
      drop((one, two));

      // X's own word that the window is spent, on one query, closes it for
      // every query, and a late answer with calls left does not reopen it.
      pool.update_session_limit(2, &media, 187, 0, reset).await;
      pool.update_session_limit(2, &space, 187, 7, reset).await;
      for spent in [&retweeters, &media, &space, &profile] {
         assert!(
            matches!(pool.acquire(spent, None).await, Err(Error::RateLimited)),
            "{spent}"
         );
      }
      // The same from a 429 that named no window.
      assert_eq!(pool.append_sessions(vec![view_account(3)]).await, 1);
      pool.mark_endpoint_limited(3, &space).await;
      assert!(matches!(
         pool.acquire(&profile, None).await,
         Err(Error::RateLimited)
      ));
      // All three still take the GET.
      assert!(
         pool
            .has_unlimited_excluding(endpoints::GRAPH_USER_BY_ID, None, &[])
            .await
      );

      // A translation comes off the window the POSTs draw on, and what X
      // says is left after one is what is left for them.
      assert_eq!(pool.append_sessions(vec![view_account(4)]).await, 1);
      pool.update_session_limit(4, &media, 187, 10, reset).await;
      let translation = pool
         .acquire(endpoints::STRATO_TRANSLATE, Some(SessionKind::Cookie))
         .await
         .unwrap();
      assert_eq!(translation.id, 4);
      assert_eq!(left(&pool, 4, &retweeters), 9);
      pool
         .update_session_limit(4, endpoints::STRATO_TRANSLATE, 187, 3, reset)
         .await;
      assert_eq!(left(&pool, 4, &profile), 3);
      // The filter sync's search-safety write is counted there as well.
      pool
         .update_session_limit(4, endpoints::SEARCH_SAFETY, 187, 0, reset)
         .await;
      drop(translation);
      assert!(matches!(
         pool.acquire(&retweeters, None).await,
         Err(Error::RateLimited)
      ));
   }

   /// Calls that go out as X's Android app: a suspended account is answered
   /// them, goes first, and is counted for them; what they are refused or run
   /// out of is theirs alone, and stops no call of the web client's.
   #[tokio::test]
   async fn the_android_app_is_served_by_suspended_accounts_and_judges_none() {
      use super::super::{
         android,
         endpoints,
         methods::SendAs,
      };

      let web = endpoints::GRAPH_TWEET_DETAIL;
      let app = android::key_for(SendAs::Android, web).unwrap();
      let pool = SessionPool::empty(2);
      let accounts = (1..=3).map(view_account).collect();
      assert_eq!(pool.append_sessions(accounts).await, 3);
      // Suspended, as X's web client was told of it.
      for id in [2, 3] {
         let slot = pool.slot(id).unwrap();
         slot.write_limits(|lim| lim.suspended = true);
      }
      // A working account is paced on what only it is answered.
      pool.set_view_pacing(crate::config::ViewPacingConfig {
         enabled:               true,
         min_interval_secs:     600,
         daily_cap:             0,
         warmup_days:           0,
         warmup_start_fraction: 1.0,
      });
      assert_eq!(pool.available_for(web).await, 1);
      assert_eq!(pool.available_for(app).await, 3);
      for _ in 0..12 {
         let lease = pool.acquire(app, None).await.unwrap();
         assert_ne!(lease.id, 1, "the working account is spared");
      }

      // The dashboard reads the window calls are sent against now.
      let detail = |census: &super::PoolCensus| {
         let row = census
            .operations
            .iter()
            .find(|row| row.operation == "TweetDetail" && row.pool != "view-pass")
            .unwrap();
         (row.pool, row.accounts, row.free, row.spent + row.resting)
      };
      let methods = pool.request_methods().clone();
      methods.set_send_as(SendAs::Android);
      assert_eq!(detail(&pool.census().await), ("view", 3, 3, 0));
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      pool.update_session_limit(2, app, 187, 0, reset).await;
      assert_eq!(detail(&pool.census().await), ("view", 3, 2, 1));
      methods.set_send_as(SendAs::AndroidSearch);
      assert_eq!(detail(&pool.census().await), ("view-clean", 1, 1, 0));

      // However often the working account runs out of the app's calls, its
      // profile pages are not taken from it. The web client's take two.
      for _ in 0..5 {
         pool.mark_endpoint_limited(1, app).await;
      }
      let state = pool.account_state(1).await.unwrap();
      assert_eq!((state.profile_strikes, state.profile_banned), (0, false));
      assert_eq!(pool.available_for(app).await, 1);
      assert_eq!(pool.available_for(web).await, 1);
      // Refused one, it sits that one out and nothing else.
      pool.sit_out(3, app, android::REFUSED_REST);
      assert_eq!(pool.available_for(app).await, 0);
      let other = android::key_for(SendAs::Android, endpoints::GRAPH_USER_ORIGINALS).unwrap();
      assert_eq!(pool.available_for(other).await, 3);
      for id in 1..=3 {
         let state = pool.account_state(id).await.unwrap();
         assert!(!state.credentials_rejected && !state.retired && !state.ct0_dead);
      }
   }

   /// A failed search rests its account whichever client searches go out as,
   /// and a rest is kept across a change of that.
   #[tokio::test]
   async fn a_failed_search_is_sat_out_by_every_client() {
      use super::super::{
         android,
         endpoints,
      };

      let pool = SessionPool::empty(1);
      let mut account = view_account(1);
      account.pool = "search".to_owned();
      assert_eq!(pool.append_sessions(vec![account]).await, 1);
      pool
         .mark_verified(1, endpoints::GRAPH_SEARCH_TIMELINE)
         .await;
      let keys = [
         endpoints::GRAPH_SEARCH_TIMELINE,
         endpoints::GRAPH_SEARCH_TIMELINE_POST,
         android::SEARCH_KEY,
      ];
      for key in keys {
         assert_eq!(pool.available_for(key).await, 1, "{key}");
      }
      pool.rest_search_failure(1, android::SEARCH_KEY, 60);
      for key in keys {
         assert_eq!(pool.available_for(key).await, 0, "{key}");
      }
   }

   /// The dashboard counts each query's accounts against the window its
   /// calls are being sent against, and against either where it goes out
   /// both ways.
   #[tokio::test]
   async fn the_census_reads_the_window_a_query_is_sent_against() {
      use super::super::{
         endpoints,
         methods::{
            Verb,
            Verbs,
         },
      };
      let get = endpoints::GRAPH_TWEET_DETAIL;
      let post = format!("post:{get}");
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions(vec![view_account(1), view_account(2)])
            .await,
         2
      );
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;
      // Neither account has a GET left. Account 2 has no POST left either.
      pool.update_session_limit(1, get, 300, 0, reset).await;
      pool.update_session_limit(2, get, 300, 0, reset).await;
      pool.update_session_limit(2, &post, 300, 0, reset).await;

      // (free, resting, spent) of one operation's row.
      let row = |census: &super::PoolCensus, operation: &str, pool_name: &str| {
         let row = census
            .operations
            .iter()
            .find(|op| op.operation == operation && op.pool == pool_name)
            .unwrap();
         (row.free, row.resting, row.spent)
      };
      let methods = pool.request_methods().clone();

      methods.set(Verbs::all(Verb::Get));
      assert_eq!(
         row(&pool.census().await, "TweetDetail", "view-clean"),
         (0, 0, 2)
      );
      // Posted, account 1 has its whole POST window.
      methods.set(Verbs::all(Verb::Post));
      assert_eq!(
         row(&pool.census().await, "TweetDetail", "view-clean"),
         (1, 0, 1)
      );
      // Both ways, an account is ready while either window has room.
      methods.set(Verbs::all(Verb::Both));
      assert_eq!(
         row(&pool.census().await, "TweetDetail", "view-clean"),
         (1, 0, 1)
      );
      // X refused account 1 the POST with a bare 429. It sits the query out,
      // whichever way it is sent: resting, not spent.
      pool.rest_endpoint(1, &post).await;
      for verb in Verb::ALL {
         methods.set(Verbs::all(verb));
         assert_eq!(
            row(&pool.census().await, "TweetDetail", "view-clean"),
            (0, 1, 1),
            "{verb:?}"
         );
      }

      // A query on the shared window is spent by the POSTs of another.
      let media = format!("post:{}", endpoints::GRAPH_USER_MEDIA_V2);
      pool.update_session_limit(1, &media, 187, 0, reset).await;
      methods.set(Verbs::all(Verb::Get));
      assert_eq!(row(&pool.census().await, "Retweeters", "view"), (2, 0, 0));
      methods.set(Verbs::all(Verb::Post));
      assert_eq!(row(&pool.census().await, "Retweeters", "view"), (1, 0, 1));
      // And has its GET to go on with where it is sent both ways.
      methods.set(Verbs::all(Verb::Both));
      assert_eq!(row(&pool.census().await, "Retweeters", "view"), (2, 0, 0));
   }

   /// Only a cookie session posts. An OAuth session handed a call that was
   /// asked for as a `POST` sends a `GET`, so it is read, and spent, against
   /// its `GET` window.
   #[tokio::test]
   async fn an_oauth_account_is_read_against_the_get_window_whatever_was_asked() {
      let get = super::super::endpoints::GRAPH_USER_BY_ID;
      let post = format!("post:{get}");
      let oauth = |id: i64| {
         crate::types::Session {
            id,
            username: format!("oauth_{id}"),
            kind: SessionKind::OAuth,
            oauth_token: format!("t{id}"),
            oauth_secret: format!("s{id}"),
            ..crate::types::Session::default()
         }
      };
      let pool = SessionPool::empty(2);
      assert_eq!(pool.append_sessions(vec![oauth(1)]).await, 1);
      let reset = time::OffsetDateTime::now_utc().unix_timestamp() + 900;

      // Its GET window is spent, so it is not handed the call under either
      // key: it would leave as the GET X refuses.
      pool.update_session_limit(1, get, 500, 0, reset).await;
      for key in [get, post.as_str()] {
         assert!(
            matches!(pool.acquire(key, None).await, Err(Error::RateLimited)),
            "{key}"
         );
         assert!(!pool.has_unlimited_excluding(key, None, &[]).await, "{key}");
      }

      // Another has calls left as a GET. Whatever is recorded under the POST
      // key says nothing of it: it is handed the call, and its GET window is
      // what the call comes off.
      assert_eq!(pool.append_sessions(vec![oauth(2)]).await, 1);
      pool.update_session_limit(2, &post, 187, 0, reset).await;
      pool.update_session_limit(2, get, 500, 9, reset).await;
      assert!(pool.has_unlimited_excluding(&post, None, &[]).await);
      let lease = pool.acquire(&post, None).await.unwrap();
      assert_eq!(lease.id, 2);
      assert_eq!(left(&pool, 2, get), 8);
      // A cookie session in its place would have been refused the POST.
      assert_eq!(pool.append_sessions(vec![view_account(3)]).await, 1);
      pool.update_session_limit(3, &post, 187, 0, reset).await;
      assert!(matches!(
         pool.acquire_where(&post, None, |id| id == 3).await,
         Err(Error::RateLimited)
      ));
   }

   fn account_in(id: i64, pool: &str) -> crate::types::Session {
      crate::types::Session {
         pool: pool.to_owned(),
         ..view_account(id)
      }
   }

   /// X refuses account `id` the call `key` `times` times in a row, each
   /// time it comes back from the rest before. Returns the rests.
   async fn refused(pool: &SessionPool, id: i64, key: &str, times: usize) -> Vec<i64> {
      // A query's rest is kept under its `GET` key, and the search query's
      // under each of its two.
      let rested = [key, key.strip_prefix(POST_PREFIX).unwrap_or(key)];
      let mut rests = Vec::new();
      for _ in 0..times {
         let now = time::OffsetDateTime::now_utc().unix_timestamp();
         pool.slot(id).unwrap().write_limits(|lim| {
            for key in rested {
               if let Some(rest) = lim.resting.get_mut(key) {
                  rest.until = now - 1;
               }
            }
         });
         rests.push(pool.rest_endpoint(id, key).await.unwrap());
      }
      rests
   }

   fn moving(after: u32) -> RefusedAccountsConfig {
      RefusedAccountsConfig {
         move_enabled: true,
         move_after: after,
         ..RefusedAccountsConfig::default()
      }
   }

   async fn pool_name(pool: &SessionPool, id: i64) -> &'static str {
      pool.account_state(id).await.unwrap().pool
   }

   /// The accounts the search check is told have arrived in a search pool,
   /// or none where it is left waiting.
   async fn arrivals(pool: &SessionPool) -> Vec<i64> {
      timeout(Duration::from_millis(20), pool.search_arrivals())
         .await
         .unwrap_or_default()
   }

   /// The longest rest is the setting's. Until one is set it is X's own
   /// window, as it was.
   #[tokio::test]
   async fn an_account_x_keeps_refusing_rests_up_to_the_longest_rest_set() {
      let key = super::super::endpoints::GRAPH_USER_BY_ID;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions((1..=4).map(view_account).collect())
            .await,
         4
      );
      assert_eq!(
         refused(&pool, 1, super::super::endpoints::GRAPH_RETWEETERS, 5).await,
         [120, 240, 480, 900, 900]
      );

      let resting = RefusedAccountsConfig {
         move_enabled: false,
         ..RefusedAccountsConfig::default()
      };
      pool.set_refused_accounts(resting);
      assert_eq!(pool.refused_accounts().max_rest_mins, 120);
      assert_eq!(refused(&pool, 2, key, 8).await, [
         120, 240, 480, 960, 1_920, 3_840, 7_200, 7_200
      ]);
      // The setting is read at each refusal: shortened, the next rest is.
      pool.set_refused_accounts(RefusedAccountsConfig {
         max_rest_mins: 30,
         ..resting
      });
      assert_eq!(refused(&pool, 2, key, 1).await, [1_800]);
      // Nothing moves an account while moving is off, on a query that
      // would move it.
      let detail = super::super::endpoints::GRAPH_TWEET_DETAIL;
      assert_eq!(refused(&pool, 2, detail, 7).await.len(), 7);
      assert_eq!(pool_name(&pool, 2).await, "view");
      assert_eq!(pool.refused_census().moved_this_hour, 0);
   }

   /// A rest longer than X's own window is for an account X refuses while
   /// it answers the others. When X refuses a query to most accounts, each
   /// rests no longer than X's window, as before: a long rest would keep
   /// the query short of accounts well after X began answering again.
   #[tokio::test]
   async fn a_query_x_refuses_to_most_accounts_rests_none_of_them_long() {
      use super::super::endpoints;
      let key = endpoints::GRAPH_TWEET_DETAIL;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions((1..=8).map(view_account).collect())
            .await,
         8
      );
      // Four working accounts, and four X has suspended.
      for id in 5..=8 {
         pool
            .slot(id)
            .unwrap()
            .write_limits(|lim| lim.suspended = true);
      }
      pool.set_refused_accounts(RefusedAccountsConfig {
         move_enabled: false,
         ..RefusedAccountsConfig::default()
      });
      // One of the four is refused: that is the account, and it rests long.
      assert_eq!(refused(&pool, 1, key, 5).await, [120, 240, 480, 960, 1_920]);
      // Two of the four are: that is the query. The second is not rested
      // beyond X's window, though its refusals are counted all the same.
      assert_eq!(refused(&pool, 2, key, 6).await, [
         120, 240, 480, 900, 900, 900
      ]);
      {
         let slot = pool.slot(2).unwrap();
         let lim = slot.read_limits();
         let now = time::OffsetDateTime::now_utc().unix_timestamp();
         assert_eq!(lim.resting[key].relapses, 5);
         assert!(lim.resting[key].until <= now + 900);
      }
      // And the first, refused again while the second sits it out too.
      assert_eq!(refused(&pool, 1, key, 1).await, [900]);
      // Another query is refused to one account alone, and rests it long.
      assert_eq!(
         refused(&pool, 2, endpoints::GRAPH_RETWEETERS, 5).await[4],
         1_920
      );
      // What X does to the suspended accounts says nothing of the working
      // ones: each is told from the accounts like it. Half of the
      // suspended ones are refused a query they are still asked, and a
      // working account refused it rests long all the same.
      let open = endpoints::GRAPH_USER_BY_ID;
      assert_eq!(refused(&pool, 5, open, 4).await, [120, 240, 480, 960]);
      assert_eq!(refused(&pool, 6, open, 4).await, [120, 240, 480, 900]);
      assert_eq!(refused(&pool, 1, open, 5).await[4], 1_920);
   }

   /// "In a row" ends with an answer. An account X answers again starts
   /// over at two minutes, however often it was refused before.
   #[tokio::test]
   async fn an_answer_from_x_ends_the_refusals_in_a_row() {
      let get = super::super::endpoints::GRAPH_TWEET_DETAIL;
      let post = format!("post:{get}");
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions((1..=4).map(view_account).collect())
            .await,
         4
      );
      pool.set_refused_accounts(RefusedAccountsConfig {
         move_enabled: false,
         ..RefusedAccountsConfig::default()
      });
      assert_eq!(refused(&pool, 1, get, 3).await, [120, 240, 480]);

      // An answer while it sits the refusal out is to a call that was on
      // its way before, and changes nothing.
      pool.note_answered(1, get);
      assert_eq!(refused(&pool, 1, get, 1).await, [960]);

      // Back from its rest and answered, as a POST this time: the count is
      // over for the query, whichever way it is asked.
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      pool
         .slot(1)
         .unwrap()
         .write_limits(|lim| lim.resting.get_mut(get).unwrap().until = now - 1);
      // An answer to another query says nothing of this one.
      pool.note_answered(1, super::super::endpoints::GRAPH_RETWEETERS);
      assert!(
         pool
            .slot(1)
            .unwrap()
            .read_limits()
            .resting
            .contains_key(get)
      );
      pool.note_answered(1, &post);
      assert!(pool.slot(1).unwrap().read_limits().resting.is_empty());
      assert_eq!(refused(&pool, 1, get, 2).await, [120, 240]);
      // An account the pool does not hold is nothing to note.
      pool.note_answered(99, get);
   }

   /// A working view account X refuses a query again and again is tried at
   /// search instead, and arrives there as a new account does.
   #[tokio::test]
   async fn a_view_account_x_keeps_refusing_is_moved_to_search() {
      use super::super::endpoints;
      let detail = endpoints::GRAPH_TWEET_DETAIL;
      let search = endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions(vec![view_account(1), view_account(2)])
            .await,
         2
      );
      pool.set_refused_accounts(moving(3));
      // Seen searching once, long ago. That is not taken on trust.
      pool
         .slot(1)
         .unwrap()
         .write_limits(|lim| lim.verified_ops.insert("SearchTimeline".to_owned(), 1));

      // Twice is not enough, and a refusal that comes back with the second
      // is the second.
      assert_eq!(refused(&pool, 1, detail, 2).await, [120, 240]);
      assert!(matches!(
         pool.rest_endpoint(1, detail).await,
         Some(239..=240)
      ));
      assert_eq!(pool_name(&pool, 1).await, "view");
      let census = pool.refused_census();
      assert_eq!(census.pools[0], super::RefusedPool {
         pool:     "view-clean",
         accounts: 2,
         resting:  1,
         often:    0,
      });
      // Resting where it is, it is nothing to the search check.
      assert!(arrivals(&pool).await.is_empty());

      // The third in a row moves it.
      assert_eq!(refused(&pool, 1, detail, 1).await, [480]);
      assert_eq!(pool_name(&pool, 1).await, "search-pass");
      let moved_at = {
         let slot = pool.slot(1).unwrap();
         let lim = slot.read_limits();
         assert!(lim.search_only && lim.search_pass_only && !lim.view_pass_only);
         assert!(!lim.verified_op("SearchTimeline"));
         // What it was refused where it came from is kept.
         assert_eq!(lim.resting[detail].relapses, 2);
         lim.moved_at
      };
      assert!(moved_at > 0);
      // The search check finds it, and no view call does.
      assert_eq!(pool.search_audit_ids(search).await, [1]);
      assert!(
         pool
            .acquire_where(detail, None, |id| id == 1)
            .await
            .is_err()
      );
      // It is told of it too, once, and does not leave it to its next scan:
      // until it has asked it for a search the account is out of its pool.
      assert_eq!(arrivals(&pool).await, [1]);
      assert!(arrivals(&pool).await.is_empty());
      let census = pool.refused_census();
      assert_eq!(
         (
            census.moved_to_search,
            census.moved_to_view,
            census.moved_this_hour
         ),
         (1, 0, 1)
      );
      assert_eq!(census.pools[0].accounts, 1);
      // Counted where it is now, by the work it is kept for there: what
      // the views refused it is not a search account resting.
      assert_eq!(census.pools[3], super::RefusedPool {
         pool:     "search-pass",
         accounts: 1,
         resting:  0,
         often:    0,
      });

      // It stays where it was sent, whatever X refuses it there, until it
      // has been there the hours set. The one account of its pool, it is
      // not rested beyond X's window.
      assert_eq!(refused(&pool, 1, search, 4).await, [120, 240, 480, 900]);
      assert_eq!(pool_name(&pool, 1).await, "search-pass");
      assert_eq!(pool.refused_census().pools[3], super::RefusedPool {
         pool:     "search-pass",
         accounts: 1,
         resting:  1,
         often:    1,
      });
      pool
         .slot(1)
         .unwrap()
         .write_limits(|lim| lim.moved_at -= 12 * 3_600);
      assert_eq!(refused(&pool, 1, search, 1).await, [900]);
      assert_eq!(pool_name(&pool, 1).await, "view");
      {
         let slot = pool.slot(1).unwrap();
         let lim = slot.read_limits();
         assert!(!lim.search_only && !lim.search_pass_only && !lim.search_banned);
         // Back at the views with nothing held against it there, and what
         // search refused it kept.
         assert!(!lim.resting.contains_key(detail));
         assert_eq!(lim.resting[search].relapses, 4);
         assert!(lim.moved_at > moved_at - 12 * 3_600);
      }
      let lease = pool
         .acquire_where(detail, None, |id| id == 1)
         .await
         .unwrap();
      assert_eq!(lease.id, 1);
      assert_eq!(pool.refused_census().moved_to_view, 1);
      // An account that leaves search is nothing to the search check.
      assert!(arrivals(&pool).await.is_empty());
   }

   /// The edge's rate-limit page is not X refusing the account. The account
   /// sits the query out for the time the page says, and nothing is held
   /// against it: no refusal is counted, the next rest is no longer for it,
   /// and it is not moved to another pool however often it happens.
   #[tokio::test]
   async fn an_account_the_edge_rate_limited_sits_the_ban_out_and_is_not_blamed() {
      use super::super::{
         endpoints,
         exit_limits,
      };
      let detail = endpoints::GRAPH_TWEET_DETAIL;
      let user = endpoints::GRAPH_USER;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions((1..=4).map(view_account).collect())
            .await,
         4
      );
      // Two refusals in a row would move an account.
      pool.set_refused_accounts(moving(2));
      pool.exit_limits().set_exits(2);
      // Accounts 1 and 2 leave through the first exit, 3 and 4 the second.
      pool.assign_exits(|id| Some(u16::from(id > 2)));
      assert_eq!(
         [1, 2, 3, 4].map(|id| pool.exit_of(id)),
         [Some(0), Some(0), Some(1), Some(1)]
      );
      assert_eq!(pool.exit_of(99), None);

      // What goes out is counted by the exit it leaves through.
      for _ in 0..6 {
         drop(
            pool
               .acquire_where(detail, None, |id| id == 1)
               .await
               .unwrap(),
         );
      }
      let limits = pool.exit_limits().query("TweetDetail");
      let ban = limits
         .banned(0, Some(Duration::from_secs(50)), exit_limits::now_ms())
         .unwrap();
      assert_eq!(
         (ban.secs, ban.news, ban.in_ten_secs, ban.in_a_minute),
         (51, true, 6, 6)
      );

      // Refused with the page five times over, as it was all day.
      for _ in 0..5 {
         pool.sit_out(1, detail, Duration::from_secs(ban.secs));
      }
      // It sits that query out, as a GET and as a POST, and no other.
      assert!(matches!(
         pool.acquire_where(detail, None, |id| id == 1).await,
         Err(Error::RateLimited)
      ));
      assert!(
         pool
            .acquire_where(&format!("post:{detail}"), None, |id| id == 1)
            .await
            .is_err()
      );
      assert_eq!(
         pool
            .acquire_where(user, None, |id| id == 1)
            .await
            .unwrap()
            .id,
         1
      );
      // The other account on that exit was not refused, and is not kept
      // from the query: only a refusal says an account is the visitor the
      // edge has banned.
      assert_eq!(
         pool
            .acquire_where(detail, None, |id| id == 2)
            .await
            .unwrap()
            .id,
         2
      );

      // Nothing is held against it: it was not refused by X, was not moved,
      // and when X does refuse it, that is the first time.
      let slot = pool.slot(1).unwrap();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      {
         let lim = slot.read_limits();
         assert!(lim.resting_at(detail, now));
         assert!(!lim.resting_at(detail, now + 52));
         assert!(!lim.refused_at(detail, now));
         assert_eq!(lim.most_refused_at(now, false), None);
      }
      assert_eq!(pool_name(&pool, 1).await, "view");
      let census = pool.refused_census();
      assert_eq!(census.moved_to_search, 0);
      assert!(arrivals(&pool).await.is_empty());
      assert_eq!(refused(&pool, 1, detail, 1).await, [120]);
      assert_eq!(pool_name(&pool, 1).await, "view");
   }

   /// The search check waits to be told of an account the pool moves into a
   /// search pool, and is told of each once, in the order they were moved.
   /// Nothing else told it: its own scan is half an hour apart, and until it
   /// has asked the account for a search the account is out of its pool.
   #[tokio::test]
   async fn the_search_check_is_told_of_each_account_moved_into_search() {
      let detail = super::super::endpoints::GRAPH_TWEET_DETAIL;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions((1..=3).map(view_account).collect())
            .await,
         3
      );
      pool.set_refused_accounts(moving(2));

      // Nothing has moved, and it is left waiting.
      assert!(arrivals(&pool).await.is_empty());
      // A first refusal moves nothing, and tells it nothing.
      assert_eq!(refused(&pool, 2, detail, 1).await, [120]);
      assert!(arrivals(&pool).await.is_empty());

      // Waiting when an account is moved, it is woken with that account.
      let waiting = {
         let pool = pool.clone();
         tokio::spawn(async move { pool.search_arrivals().await })
      };
      tokio::task::yield_now().await;
      assert_eq!(refused(&pool, 2, detail, 1).await, [240]);
      assert_eq!(pool_name(&pool, 2).await, "search-pass");
      assert_eq!(
         timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap(),
         [2]
      );

      // Moved while it was busy, they are kept for it, oldest first.
      assert_eq!(refused(&pool, 3, detail, 2).await.len(), 2);
      assert_eq!(refused(&pool, 1, detail, 2).await.len(), 2);
      assert_eq!(pool_name(&pool, 3).await, "search-pass");
      assert_eq!(pool_name(&pool, 1).await, "search-pass");
      assert_eq!(arrivals(&pool).await, [3, 1]);
      // Each is named once.
      assert!(arrivals(&pool).await.is_empty());
      assert_eq!(pool.refused_census().moved_to_search, 3);
   }

   /// The public search pool is where they go when the setting names it,
   /// and a search account goes to the views.
   #[tokio::test]
   async fn the_setting_names_the_pool_a_refused_account_goes_to() {
      use super::super::endpoints;
      let detail = endpoints::GRAPH_TWEET_DETAIL;
      let search = endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions(vec![
               view_account(1),
               account_in(2, "search-pass"),
               account_in(3, "search"),
               account_in(4, "search"),
            ])
            .await,
         4
      );
      pool.set_refused_accounts(RefusedAccountsConfig {
         view_clean_to: crate::types::MoveTo::Search,
         search_to: crate::types::MoveTo::Off,
         ..moving(2)
      });
      assert_eq!(refused(&pool, 1, detail, 2).await.len(), 2);
      assert_eq!(pool_name(&pool, 1).await, "search");
      // As a POST as well: the search query's two keys are counted apart.
      let posted = format!("post:{search}");
      assert_eq!(refused(&pool, 2, &posted, 2).await, [120, 240]);
      assert_eq!(pool_name(&pool, 2).await, "view");
      // The public search pool is switched off, and stays.
      assert_eq!(refused(&pool, 3, search, 3).await.len(), 3);
      assert_eq!(pool_name(&pool, 3).await, "search");
      // A search account is moved for search and nothing else: its own
      // settings write refused is not the work it is kept for.
      pool.set_refused_accounts(moving(2));
      assert_eq!(refused(&pool, 4, "account/settings", 3).await.len(), 3);
      assert_eq!(pool_name(&pool, 4).await, "search");
      assert_eq!(refused(&pool, 4, search, 2).await.len(), 2);
      assert_eq!(pool_name(&pool, 4).await, "view");
      // The search check was told of the one that arrived in a search pool,
      // the public pool as it would be of the paid one, and of neither that
      // left one for the views.
      assert_eq!(arrivals(&pool).await, [1]);
   }

   /// The accounts that stay where they are and rest, whatever X refuses
   /// them.
   #[tokio::test]
   async fn the_accounts_a_refusal_does_not_move() {
      use super::super::endpoints;
      let detail = endpoints::GRAPH_TWEET_DETAIL;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions(vec![
               view_account(1),
               view_account(2),
               account_in(3, "view-pass"),
               view_account(4),
               view_account(5),
               view_account(6),
               crate::types::Session {
                  kind: SessionKind::OAuth,
                  oauth_token: "t".to_owned(),
                  oauth_secret: "s".to_owned(),
                  ..view_account(7)
               },
               view_account(8),
            ])
            .await,
         8
      );
      pool.set_refused_accounts(moving(2));
      let mark = |id: i64, change: fn(&mut SessionLimits)| {
         pool.slot(id).unwrap().write_limits(change);
      };
      // X has suspended it: it is not let to search.
      mark(1, |lim| lim.suspended = true);
      // X has shown it will not serve it search: banned from it, moved out
      // of it, or refused it within the hour.
      mark(4, |lim| lim.search_banned = true);
      mark(5, |lim| lim.demoted_from_search = true);
      mark(6, |lim| lim.refuse("SearchTimeline"));
      for id in [1, 3, 4, 5, 6, 7] {
         // The suspended account is refused a query it is still asked.
         let key = if id == 1 {
            endpoints::GRAPH_USER_BY_ID
         } else {
            detail
         };
         assert_eq!(refused(&pool, id, key, 4).await.len(), 4, "{id}");
         assert_eq!(
            pool_name(&pool, id).await,
            if id == 3 { "view-pass" } else { "view" },
            "{id}"
         );
      }
      // A working account refused a query the suspended ones are asked too:
      // there are thousands of those to ask instead, and it stays for the
      // queries only a working account gets.
      assert_eq!(
         refused(&pool, 2, endpoints::GRAPH_USER_BY_ID, 4)
            .await
            .len(),
         4
      );
      assert_eq!(pool_name(&pool, 2).await, "view");
      // Out of rotation, an account is asked nothing and goes nowhere.
      mark(8, |lim| lim.ct0_dead = true);
      assert_eq!(refused(&pool, 8, detail, 3).await.len(), 3);
      assert!(!pool.slot(8).unwrap().read_limits().search_only);

      let census = pool.refused_census();
      assert_eq!(
         (
            census.moved_to_search,
            census.moved_to_view,
            census.moved_this_hour
         ),
         (0, 0, 0)
      );
      // Each of them rests, and is counted where it is.
      let rows: Vec<_> = census
         .pools
         .iter()
         .map(|row| (row.pool, row.accounts, row.resting, row.often))
         .collect();
      assert_eq!(rows, [
         ("view-clean", 5, 5, 5),
         ("suspended", 1, 1, 1),
         ("view-pass", 1, 1, 1),
         ("search-pass", 0, 0, 0),
         ("search", 0, 0, 0),
      ]);
      // The same account is moved once it is switched on for it.
      mark(5, |lim| lim.demoted_from_search = false);
      assert_eq!(refused(&pool, 5, detail, 1).await.len(), 1);
      assert_eq!(pool_name(&pool, 5).await, "search-pass");
   }

   /// When X refuses a query to most of a pool, it is not the account, and
   /// none is moved for it.
   #[tokio::test]
   async fn nothing_is_moved_while_x_refuses_most_of_a_pool() {
      let detail = super::super::endpoints::GRAPH_TWEET_DETAIL;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions((1..=12).map(view_account).collect())
            .await,
         12
      );
      pool.set_refused_accounts(moving(3));
      // Half of them sit the query out, refused.
      for id in 2..=6 {
         assert_eq!(pool.rest_endpoint(id, detail).await, Some(120));
      }
      assert_eq!(refused(&pool, 1, detail, 3).await, [120, 240, 480]);
      assert_eq!(pool_name(&pool, 1).await, "view");
      assert_eq!(pool.refused_census().moved_this_hour, 0);

      // X answers one of them again. Fewer than half are refused now, and
      // the next refusal moves the account.
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      pool
         .slot(6)
         .unwrap()
         .write_limits(|lim| lim.resting.get_mut(detail).unwrap().until = now - 1);
      pool.note_answered(6, detail);
      assert_eq!(refused(&pool, 1, detail, 1).await, [960]);
      assert_eq!(pool_name(&pool, 1).await, "search-pass");

      // A rest for another reason is not a refusal: a search pool resting
      // after failed searches is not being refused.
      let search = super::super::endpoints::GRAPH_SEARCH_TIMELINE;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions((1..=12).map(|id| account_in(id, "search-pass")).collect())
            .await,
         12
      );
      pool.set_refused_accounts(moving(2));
      for id in 2..=12 {
         pool.rest_search_failure(id, search, 600);
      }
      assert_eq!(refused(&pool, 1, search, 2).await, [120, 240]);
      assert_eq!(pool_name(&pool, 1).await, "view");
   }

   /// No more accounts are moved in an hour than the setting allows, so a
   /// bad hour cannot empty a pool.
   #[tokio::test]
   async fn no_more_accounts_are_moved_in_an_hour_than_the_limit() {
      let detail = super::super::endpoints::GRAPH_TWEET_DETAIL;
      let pool = SessionPool::empty(2);
      assert_eq!(
         pool
            .append_sessions((1..=9).map(view_account).collect())
            .await,
         9
      );
      pool.set_refused_accounts(RefusedAccountsConfig {
         max_per_hour: 2,
         ..moving(2)
      });
      for id in 1..=3 {
         assert_eq!(refused(&pool, id, detail, 2).await, [120, 240], "{id}");
      }
      assert_eq!(pool_name(&pool, 1).await, "search-pass");
      assert_eq!(pool_name(&pool, 2).await, "search-pass");
      assert_eq!(pool_name(&pool, 3).await, "view");
      assert_eq!(pool.refused_census().moved_this_hour, 2);
      // Still refused when the hour is over, it is moved then.
      pool
         .moves
         .recent
         .lock()
         .unwrap()
         .iter_mut()
         .for_each(|at| *at -= super::Moves::HOUR_SECS);
      assert_eq!(refused(&pool, 3, detail, 1).await, [480]);
      assert_eq!(pool_name(&pool, 3).await, "search-pass");
      let census = pool.refused_census();
      assert_eq!((census.moved_to_search, census.moved_this_hour), (3, 1));
   }

   #[test]
   fn the_hours_moves_are_counted_and_given_back() {
      let moves = super::Moves::default();
      assert!(moves.take(1_000, 2));
      assert!(moves.take(1_500, 2));
      assert!(!moves.take(1_600, 2));
      assert_eq!(moves.in_last_hour(1_600), 2);
      // One that was not made is not counted.
      moves.give_back(1_500);
      assert_eq!(moves.in_last_hour(1_600), 1);
      assert!(moves.take(1_600, 2));
      // An hour after the first, there is room for one more.
      assert!(!moves.take(4_599, 2));
      assert!(moves.take(4_600, 2));
      assert_eq!(moves.in_last_hour(5_200), 1);
      assert_eq!(moves.in_last_hour(8_200), 0);
      // A limit of none moves nothing.
      assert!(!moves.take(9_000, 0));
   }

   #[tokio::test]
   async fn autoreg_accounts_that_passed_onboarding_first_search_auto_verify_on_import() {
      use serde_json::json;

      use crate::types::{
         Session,
         SessionKind,
         Signup,
      };

      let passed: Signup = serde_json::from_value(json!({
         "onboarding": {
            "first_search_sent": true,
            "first_search_results": 23,
            "first_search_suspended": false
         }
      }))
      .unwrap();
      assert!(passed.passed_first_search());

      let empty: Signup = serde_json::from_value(json!({
         "onboarding": {
            "first_search_sent": true,
            "first_search_results": 0,
            "first_search_suspended": false
         }
      }))
      .unwrap();
      assert!(!empty.passed_first_search());

      let suspended: Signup = serde_json::from_value(json!({
         "onboarding": {
            "first_search_sent": true,
            "first_search_results": 20,
            "first_search_suspended": true
         }
      }))
      .unwrap();
      assert!(!suspended.passed_first_search());

      let pool = SessionPool::empty(4);
      let mk = |id: i64, signup: Option<Signup>| Session {
         id,
         username: format!("u{id}"),
         kind: SessionKind::OAuth,
         oauth_token: format!("{id}-tok"),
         oauth_secret: "sec".to_owned(),
         pool: "search-pass".to_owned(),
         signup: signup.map(Box::new),
         ..Session::default()
      };
      assert_eq!(
         pool
            .append_sessions(vec![
               mk(1, Some(passed)),
               mk(2, Some(empty)),
               mk(3, Some(suspended)),
               mk(4, None),
            ])
            .await,
         4
      );
      let audit = pool
         .search_audit_ids(super::super::endpoints::GRAPH_SEARCH_TIMELINE)
         .await;
      assert!(!audit.contains(&1), "account #1 should be auto-verified: {audit:?}");
      assert!(audit.contains(&2), "account #2 should wait for search_check: {audit:?}");
      assert!(audit.contains(&3), "account #3 should wait for search_check: {audit:?}");
   }

   #[tokio::test]
   async fn reserve_selling_and_sold_accounts_never_enter_operational_session_pool() {
      let pool = SessionPool::empty(4);
      let mk = |id: i64, p: &str| Session {
         id,
         username: format!("u{id}"),
         kind: SessionKind::OAuth,
         oauth_token: format!("{id}-tok"),
         oauth_secret: "sec".to_owned(),
         pool: p.to_owned(),
         ..Session::default()
      };
      let added = pool
         .append_sessions(vec![
            mk(1, "reserve"),
            mk(2, "selling"),
            mk(3, "selling_claimed"),
            mk(4, "sold"),
            mk(5, "search-pass"),
         ])
         .await;
      assert_eq!(added, 1);
      assert_eq!(pool.len(), 1);
      assert!(pool.slot(1).is_none());
      assert!(pool.slot(2).is_none());
      assert!(pool.slot(3).is_none());
      assert!(pool.slot(4).is_none());
      assert!(pool.slot(5).is_some());
      assert_eq!(
         pool
            .append_sessions(vec![
               mk(6, "selling-suspended"),
               mk(7, "selling_suspended_claimed"),
            ])
            .await,
         0
      );
      assert!(pool.slot(6).is_none());
      assert!(pool.slot(7).is_none());
   }
}
