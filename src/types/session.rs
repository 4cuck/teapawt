use std::collections::HashMap;

use serde::{
   Deserialize,
   Serialize,
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RateLimit {
   pub limit:     i32,
   pub remaining: i32,
   pub reset:     i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionKind {
   #[default]
   OAuth,
   Cookie,
}

/// Active pool assignment for an account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountPool {
   /// Shared profile and tweet read pool.
   #[default]
   View,
   /// Public search pool.
   Search,
   /// Dedicated search pool for paid search-pass holders.
   SearchPass,
}

impl AccountPool {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::View => "view",
         Self::Search => "search",
         Self::SearchPass => "search-pass",
      }
   }

   /// Value stored in `account_sessions.body->>'pool'`.
   #[must_use]
   pub const fn stored(self) -> &'static str {
      match self {
         Self::View => "",
         Self::Search => "search",
         Self::SearchPass => "search-pass",
      }
   }

   #[must_use]
   pub fn parse(value: &str) -> Option<Self> {
      match value.trim() {
         "view" => Some(Self::View),
         "search" => Some(Self::Search),
         "search-pass" => Some(Self::SearchPass),
         _ => None,
      }
   }

   #[must_use]
   pub fn from_stored(value: &str) -> Self {
      if value.eq_ignore_ascii_case("search-pass") {
         Self::SearchPass
      } else if value.eq_ignore_ascii_case("search") {
         Self::Search
      } else {
         Self::View
      }
   }

   #[must_use]
   pub const fn is_search(self) -> bool {
      matches!(self, Self::Search | Self::SearchPass)
   }
}

/// Immutable session credentials, loaded once and `Arc`-shared.
#[derive(Debug, Clone, Serialize)]
pub struct SessionCredentials {
   pub id:           i64,
   pub username:     String,
   pub kind:         SessionKind,
   pub oauth_token:  String,
   pub oauth_secret: String,
   pub auth_token:   String,
   pub ct0:          String,
}

/// Mutable rate-limit state, stored separately in the pool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionLimits {
   pub limited:             bool,
   pub limited_at:          i64,
   /// The credentials themselves were refused (HTTP 401 or code 326 lock),
   /// which no amount of waiting fixes. Persisted so a restart does not put
   /// locked or dead-token accounts back into rotation; only an explicit
   /// operator reinstate clears it.
   #[serde(default)]
   pub rejected:            bool,
   /// The settings that hide posts are already off for this session: sensitive
   /// media is shown, and search hides neither sensitive posts nor posts from
   /// blocked and muted accounts. A start does not spend the same writes again.
   #[serde(default)]
   pub filters_cleared:     bool,
   /// X refused the settings write itself, as it does for a suspended account
   /// ("not permitted to access this feature"). Waiting does not fix that, so
   /// the account is not asked again before `filters_retry_at`.
   #[serde(default)]
   pub filters_failed:      bool,
   /// Unix seconds before which the write is not retried. Zero means the next
   /// pass may try. A refusal recorded before this was kept has no time, so it
   /// is retried instead of being trusted: the writer that recorded it minted
   /// transaction ids X refused, and that verdict said nothing about the
   /// account.
   #[serde(default)]
   pub filters_retry_at:    i64,
   pub apis:                HashMap<String, RateLimit>,
   /// Operations X answers with an empty 404 from this account while another
   /// account gets a result, by operation name, with when that was seen.
   #[serde(default)]
   pub refused_ops:         HashMap<String, i64>,
   /// Operations this account has been seen getting results for, by
   /// operation name, with when.
   #[serde(default)]
   pub verified_ops:        HashMap<String, i64>,
   /// 429s on profile reads. Two means the account is done viewing profiles.
   #[serde(default)]
   pub profile_strikes:     u32,
   /// Kept out of profile pages. Search is tracked separately in `refused_ops`.
   #[serde(default)]
   pub profile_banned:      bool,
   /// Most recent ambiguous search 404. It warrants a rest, not a ban.
   #[serde(default)]
   pub search_404_at:       Option<i64>,
   /// Reserved for search. Set when the account has returned search results,
   /// or when it was imported as a search account. View calls never take it,
   /// so a search suspension cannot spread through profile traffic.
   #[serde(default)]
   pub search_only:              bool,
   /// Reserved for paid search-pass holders. Always paired with `search_only`:
   /// public searches never use this account, and view calls never take it.
   #[serde(default)]
   pub search_pass_only:         bool,
   /// X will not serve this account search, and waiting does not change it.
   /// It stays in the pool for profile reads and stops being tried for search.
   #[serde(default)]
   pub search_banned:            bool,
   /// This account was reserved for search (public or search-pass) and has
   /// been moved to the view pool. Remembered so that a verdict later shown to
   /// be wrong can be undone: without it nothing says which pool the account
   /// came from.
   #[serde(default)]
   pub demoted_from_search:      bool,
   /// This account was reserved specifically for the search-pass pool before
   /// being moved to the view pool, so reinstatement returns it to
   /// `search-pass`.
   #[serde(default)]
   pub demoted_from_search_pass: bool,
   /// X refused the account itself with a 403 the settings write also gets
   /// ("not permitted to access this feature"). The account is out of search,
   /// and the view pool gets exactly one attempt to show it can still read
   /// profiles. It is never handed a community call: X refuses a suspended
   /// account those while it goes on showing it profiles. It is never handed
   /// a list call either.
   #[serde(default)]
   pub suspended:           bool,
   /// That one view attempt also came back suspended, so this account is done:
   /// no search, no view, no settings write, ever. Persisted, because a restart
   /// that forgot it would put the account straight back into rotation and
   /// spend calls re-learning what is already known.
   ///
   /// This is the same verdict a dead `ct0` carries, reached from the account
   /// side: the credentials are kept, and re-importing the account is how it
   /// gets another chance.
   #[serde(default)]
   pub retired:             bool,
   /// The `ct0` this account holds is no longer the one X accepts.
   ///
   /// Every call teapot makes is csrf-protected, so an account whose token has
   /// rotated cannot do any of the work the pool asks of it. It is not
   /// refreshed: that meant a full page load of x.com per rejection, which is
   /// where X's anti-bot check runs, and the traffic cost more accounts than
   /// the tokens were worth. The credentials are kept so the account can be
   /// re-imported with a fresh token later.
   #[serde(default)]
   pub ct0_dead:            bool,
   /// Calls X refused this account with a bare 429, by endpoint. Kept apart
   /// from `apis`, which holds X's real window.
   ///
   /// Persisted, because a restart that forgot it put every resting account
   /// back in rotation at once. On 2026-12-02 one restart spent a call on
   /// each of the 3,474 accounts sitting out `UserTweets`, nearly all of
   /// them refused again within half a minute. From then on they rested in
   /// step, so there were minutes in which no account came back from a
   /// rest. The next one that fell on the minute before the pool's windows
   /// reset left `UserTweets` with nothing at all, and the Anti-DDoS gate
   /// read that minute as a flood.
   #[serde(default, skip_serializing_if = "HashMap::is_empty")]
   pub resting:             HashMap<String, Rest>,
}

/// One endpoint an account sits out after a bare 429.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rest {
   pub until:    i64,
   /// Refusals in a row, each within [`BARE_429_MEMORY_SECS`] of the last rest
   /// ending.
   pub relapses: u32,
}

impl Rest {
   /// Whether a refusal at `now` is a relapse of this rest: it is still
   /// running, or ended less than [`BARE_429_MEMORY_SECS`] ago.
   const fn remembered_at(&self, now: i64) -> bool {
      self.until.saturating_add(BARE_429_MEMORY_SECS) > now
   }
}

/// How long an account first sits out a call X refused it with a bare 429.
/// Half of those refusals cleared within 36 s and nine in ten within 150 s;
/// sitting every account out the whole 15-minute window took 1,130 accounts
/// off profile lookups.
const BARE_429_REST_SECS: i64 = 120;

/// The longest rest, X's own window. Reached only by an account X refuses
/// again each time it comes back: with a flat two minutes, three refusals in
/// four were the account's first call after its rest, about 1,000 wasted
/// calls and visitor retries a minute.
const BARE_429_REST_MAX_SECS: i64 = 15 * 60;

/// A refusal this soon after the last rest ended doubles the next one.
const BARE_429_MEMORY_SECS: i64 = 5 * 60;

/// How long a globally-limited session stays limited before auto-recovery (15
/// min).
const GLOBAL_LIMIT_DURATION_SECS: i64 = 15 * 60;

/// How long an account sits out an operation X refused it, before it is
/// tried again in case X lifted the restriction.
const REFUSED_OP_SECS: i64 = 24 * 60 * 60;

/// How long an account sits out search after an empty page.
///
/// An empty page is weak evidence — a query with no matches, an age gate, or
/// an NSFW filter all produce one — so the account is rested rather than
/// retired. Three minutes keeps it out of the way of the query that just came
/// back empty. A ban is a separate decision: only a settings write that X
/// refuses sets one.
const SEARCH_REFUSED_SECS: i64 = 3 * 60;

/// Keep repeated ambiguous 404s from cycling through the pool every few
/// minutes.
const SEARCH_404_COOLDOWN_SECS: i64 = 30 * 60;

/// `SearchTimeline` from `ph2fARFabkwfxqmSKQ1OPw/SearchTimeline`, so a mark
/// outlives a change of query id.
pub(crate) fn operation_name(api: &str) -> &str {
   api.trim_end_matches('/')
      .rsplit('/')
      .next()
      .filter(|name| !name.is_empty())
      .unwrap_or("rest")
}

/// Calls an account makes about itself rather than on a visitor's behalf.
///
/// A search account is kept out of every non-search call so view traffic
/// cannot burn it, but these two are how it turns its own NSFW filters off:
/// the settings write, and the `verify_credentials` lookup that names the
/// numeric id the search-safety write is keyed by. Without them a search
/// account refuses its own settings write, and its filters stay on forever.
///
/// Both the operation name (`account/settings`) and a full URL
/// (`.../account/settings.json`) are accepted, so a caller cannot land on the
/// wrong side of this by passing the other form.
pub(crate) fn is_self_service(name: &str) -> bool {
   let name = name.strip_suffix(".json").unwrap_or(name);
   matches!(name, "settings" | "verify_credentials")
}

/// A profile read. One 429 sits the account out for the window. A second
/// takes it off profile pages for good.
pub(crate) fn is_profile_op(name: &str) -> bool {
   matches!(
      name,
      "UserTweets"
         | "UserTweetsAndReplies"
         | "UserByScreenName"
         | "UserMedia"
         | "TweetDetail"
         | "UserOriginalsTimeline"
         | "UserHighlightsTweets"
         | "UserArticlesTweets"
         | "UserRepostsTimeline"
   )
}

/// A call into a community: its header, its timelines, its member lists.
///
/// X answers every one of them with 403 code 64 for a suspended account,
/// while it still shows that account profiles and posts. A suspended account
/// is kept off these calls and stays in rotation for the rest.
pub(crate) fn is_community_op(name: &str) -> bool {
   matches!(
      name,
      "CommunityQuery"
         | "CommunityTweetsTimeline"
         | "CommunityMediaTimeline"
         | "CommunityHashtagsTimeline"
         | "membersSliceTimeline_Query"
         | "moderatorsSliceTimeline_Query"
   )
}

/// A call into a list: its header, its posts, its members.
///
/// An account the pool has marked suspended is kept off these as it is kept
/// off communities, and stays in rotation for the rest. That is the
/// operator's rule and not something X was seen to enforce: on 2026-12-01
/// six accounts whose settings write X refuses as suspended were each
/// answered a list's posts, header and members. None of them carried the
/// pool's own mark, which only a refused read sets.
pub(crate) fn is_list_op(name: &str) -> bool {
   matches!(
      name,
      "ListByRestId" | "ListBySlug" | "ListLatestTweetsTimeline" | "ListMembers"
   )
}

/// A call a suspended account is never handed: communities and lists.
pub(crate) fn is_closed_to_suspended(name: &str) -> bool {
   is_community_op(name) || is_list_op(name)
}

/// What a 429 did to the account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Damage {
   /// Out of this call until its window resets.
   Window,
   /// Out of search for good. Profile pages still use it.
   Search,
   /// Out of profile pages for good.
   Profile,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Spend {
   /// Remaining was decremented.
   Metered,
   /// No active window, so the call proceeds without a local hold.
   Unmetered,
   /// The account cannot make this call.
   Denied,
}

/// How much room `api` has. [`Headroom::Safe`] is a known window with at
/// least one call left. The account with the most left is used next, so the
/// last recorded call is spent only after every fuller account is used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Headroom {
   Safe(i32),
   /// No window yet. Usable only when nobody has a known budget.
   Unknown,
   Blocked,
}

impl SessionLimits {
   /// Room for another call to `api` that will not be the one X rejects.
   pub(crate) fn headroom_at(&self, api: &str, op_name: &str, now: i64) -> Headroom {
      self.headroom_at_classified(
         api,
         op_name,
         op_name == "SearchTimeline",
         is_self_service(op_name),
         is_profile_op(op_name),
         is_closed_to_suspended(op_name),
         now,
      )
   }

   /// Same as [`Self::headroom_at`], reusing pre-classified flags for `op_name`
   /// across a full pool scan.
   #[expect(
      clippy::too_many_arguments,
      reason = "the flags are worked out once for a scan of the pool and passed as they are"
   )]
   pub(crate) fn headroom_at_classified(
      &self,
      api: &str,
      op_name: &str,
      is_search: bool,
      self_service: bool,
      profile_op: bool,
      closed_to_suspended: bool,
      now: i64,
   ) -> Headroom {
      if self.rejected
         || self.is_globally_limited_at(now)
         || self.refuses_at_classified(
            op_name,
            is_search,
            self_service,
            profile_op,
            closed_to_suspended,
            now,
         )
         || self.resting_at(api, now)
      {
         return Headroom::Blocked;
      }
      if self.apis.is_empty() {
         return Headroom::Unknown;
      }
      let Some(rate) = self.apis.get(api) else {
         return Headroom::Unknown;
      };
      if rate.reset <= now {
         return Headroom::Unknown;
      }
      if rate.remaining <= 0 {
         return Headroom::Blocked;
      }
      Headroom::Safe(rate.remaining)
   }
   /// Check if rate limited for a specific API.
   pub fn is_limited(&self, api: &str) -> bool {
      if self.is_globally_limited() {
         return true;
      }
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      if self.resting_at(api, now) {
         return true;
      }
      if let Some(limit) = self.apis.get(api) {
         if limit.remaining == 0 && limit.reset > now {
            return true;
         }
      }
      false
   }

   /// Sit this account out of `api`, leaving its recorded window as X last
   /// reported it. [`BARE_429_REST_SECS`] at first, doubling while X keeps
   /// refusing it straight after each rest. Returns the rest in seconds.
   pub fn rest(&mut self, api: &str) -> i64 {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self.rest_at(api, now)
   }

   /// Temporarily sit this account out of `api` for `secs` seconds without
   /// touching its recorded rate-limit window, `verified_ops`, or bare-429
   /// relapse counter.
   pub fn rest_for(&mut self, api: &str, secs: i64) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self.rest_for_at(api, secs, now);
   }

   pub(crate) fn rest_for_at(&mut self, api: &str, secs: i64, now: i64) {
      let until = now + secs;
      let entry = self.resting.entry(api.to_owned()).or_default();
      if until > entry.until {
         entry.until = until;
      }
   }

   fn rest_at(&mut self, api: &str, now: i64) -> i64 {
      let relapses = self
         .resting
         .get(api)
         .filter(|last| last.remembered_at(now))
         .map_or(0, |last| last.relapses.saturating_add(1));
      let secs = BARE_429_REST_SECS
         .saturating_mul(1 << relapses.min(8))
         .min(BARE_429_REST_MAX_SECS);
      self.forget_lapsed_rests(now);
      self.resting.insert(api.to_owned(), Rest {
         until: now + secs,
         relapses,
      });
      secs
   }

   /// Drop the rests that are over and too long ago for the next refusal to
   /// count as a relapse. A start does this to what it reads back, so a row
   /// saved days ago does not carry its rests forward.
   pub(crate) fn forget_lapsed_rests(&mut self, now: i64) {
      self.resting.retain(|_, rest| rest.remembered_at(now));
   }

   pub(crate) fn resting_at(&self, api: &str, now: i64) -> bool {
      !self.resting.is_empty() && self.resting.get(api).is_some_and(|rest| rest.until > now)
   }

   /// Whether X refuses this account `api`. A confirmed suspension is
   /// permanent; every other refusal, search included, expires. A search-only
   /// account refuses every call that is not search — and not about itself —
   /// so view traffic cannot burn it.
   #[must_use]
   pub fn refuses(&self, api: &str) -> bool {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self.refuses_at(operation_name(api), now)
   }

   pub(crate) fn refuses_at(&self, name: &str, now: i64) -> bool {
      self.refuses_at_classified(
         name,
         name == "SearchTimeline",
         is_self_service(name),
         is_profile_op(name),
         is_closed_to_suspended(name),
         now,
      )
   }

   pub(crate) fn search_404_cooling_at(&self, now: i64) -> bool {
      self
         .search_404_at
         .is_some_and(|at| now - at < SEARCH_404_COOLDOWN_SECS)
   }

   pub(crate) fn op_refused_at(&self, name: &str, is_search: bool, now: i64) -> bool {
      if self.refused_ops.is_empty() {
         return false;
      }
      let Some(&at) = self.refused_ops.get(name) else {
         return false;
      };
      // An empty search page is what a query with no matches gets, and what an
      // account X age-gated or filtered hides, so a search refusal is a rest
      // rather than a verdict: the account is tried again within the hour.
      let window = if is_search {
         SEARCH_REFUSED_SECS
      } else {
         REFUSED_OP_SECS
      };
      now - at < window
   }

   pub(crate) fn refuses_at_classified(
      &self,
      name: &str,
      is_search: bool,
      self_service: bool,
      profile_op: bool,
      closed_to_suspended: bool,
      now: i64,
   ) -> bool {
      // A rotated `ct0` closes every call the pool makes, not one of them.
      if self.ct0_dead {
         return true;
      }
      // X refused the account itself twice: once at the settings write, then
      // again on the one view attempt. Nothing is asked of it again.
      if self.retired {
         return true;
      }
      // A suspended account does not get another settings write. The write is
      // what confirmed the suspension, so repeating it only spends a call to
      // learn the same thing. Its one view attempt is still allowed — that is
      // how a suspended account shows whether it can read profiles.
      if self.suspended && self_service {
         return true;
      }
      // X refuses a suspended account every community call and still shows it
      // profiles. Asking would spend the call, and the reader's wait, on a
      // refusal that is already on record. A list call is closed to it the
      // same way: an account known to be suspended is never tried on one.
      if self.suspended && closed_to_suspended {
         return true;
      }
      if self.search_only && !is_search && !self_service {
         return true;
      }
      if is_search && (self.search_banned || self.search_404_cooling_at(now)) {
         return true;
      }
      if self.profile_banned && profile_op {
         return true;
      }
      self.op_refused_at(name, is_search, now)
   }

   /// Leave this account out of `api` for a while. The account stays reserved
   /// for search, so it is not mixed back into views. Anything older than
   /// [`REFUSED_OP_SECS`], or [`SEARCH_REFUSED_SECS`] for search, is dropped.
   pub fn refuse(&mut self, api: &str) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let name = operation_name(api);
      self.refused_ops.retain(|_, at| now - *at < REFUSED_OP_SECS);
      self.refused_ops.insert(name.to_owned(), now);
      self.verified_ops.remove(name);
   }

   /// Whether this account has been seen getting results for `api`.
   #[must_use]
   pub fn verified(&self, api: &str) -> bool {
      self.verified_op(operation_name(api))
   }

   #[must_use]
   pub(crate) fn verified_op(&self, op_name: &str) -> bool {
      !self.verified_ops.is_empty() && self.verified_ops.contains_key(op_name)
   }

   /// Record that this account got results for `api`.
   ///
   /// A page with posts contradicts an earlier refusal of the same call, which
   /// is only ever recorded from an empty answer, so the refusal is dropped.
   /// Otherwise an account the search check just proved works would still sit
   /// out its hour, since [`SessionLimits::refuses`] reads the refusal first.
   pub fn verify(&mut self, api: &str) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let name = operation_name(api);
      self.refused_ops.remove(name);
      self.verified_ops.insert(name.to_owned(), now);
   }

   #[cfg(test)]
   pub fn unchecked(&self, api: &str) -> bool {
      if operation_name(api) == "SearchTimeline" && !self.search_only {
         return false;
      }
      !self.refuses(api) && !self.verified(api)
   }

   /// Keep this account for search alone. View calls never take it. A later
   /// failed search does not clear this: the account stays out of both pools
   /// rather than being mixed back into profiles.
   pub fn reserve_for_search(&mut self) {
      self.search_only = true;
   }

   /// Keep this account for paid search-pass requests alone.
   pub fn reserve_for_search_pass(&mut self) {
      self.search_only = true;
      self.search_pass_only = true;
   }

   /// Spend one local call against `api` when its window is known.
   ///
   /// The decrement happens before the request is handed out, so the next
   /// acquire sees the account as exhausted instead of piling onto it.
   pub(crate) fn try_spend(&mut self, api: &str) -> Spend {
      if self.rejected || self.is_globally_limited() || self.refuses(api) {
         return Spend::Denied;
      }
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      if self.resting_at(api, now) {
         return Spend::Denied;
      }
      let Some(rate) = self.apis.get_mut(api) else {
         return Spend::Unmetered;
      };
      if rate.reset <= now {
         return Spend::Unmetered;
      }
      if rate.remaining <= 0 {
         return Spend::Denied;
      }
      rate.remaining -= 1;
      Spend::Metered
   }

   /// Give back a local spend when the call never reached X's quota.
   pub(crate) fn refund_spend(&mut self, api: &str) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let Some(rate) = self.apis.get_mut(api) else {
         return;
      };
      if rate.reset <= now {
         return;
      }
      if rate.limit > 0 && rate.remaining >= rate.limit {
         return;
      }
      rate.remaining += 1;
   }

   /// Whether the session-wide limit is set and has not yet expired.
   #[must_use]
   pub fn is_globally_limited(&self) -> bool {
      self.is_globally_limited_at(time::OffsetDateTime::now_utc().unix_timestamp())
   }

   #[must_use]
   pub(crate) const fn is_globally_limited_at(&self, now: i64) -> bool {
      // Cleared on the next mutable access rather than here.
      self.limited && now - self.limited_at < GLOBAL_LIMIT_DURATION_SECS
   }

   pub fn update_limit(&mut self, api: &str, limit: i32, remaining: i32, reset: i64) {
      self.apis.insert(api.to_owned(), RateLimit {
         limit,
         remaining,
         reset,
      });
   }

   /// Record a single API as exhausted for the rest of the window.
   ///
   /// For a 429 that arrives without `x-rate-limit-*` headers, where nothing
   /// would otherwise be recorded and the session would retry immediately.
   pub fn limit_endpoint(&mut self, api: &str) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let limit = self.apis.get(api).map_or(0, |rate| rate.limit);
      self.update_limit(api, limit, 0, now + GLOBAL_LIMIT_DURATION_SECS);
   }

   /// Record a 429. Search is removed immediately. A profile read is removed
   /// for the window, and a second one removes the account from profile pages.
   pub fn note_rate_limit(&mut self, api: &str) -> Damage {
      self.limit_endpoint(api);
      let name = operation_name(api);
      if name == "SearchTimeline" {
         self.refuse(api);
         return Damage::Search;
      }
      if is_profile_op(name) {
         self.profile_strikes = self.profile_strikes.saturating_add(1);
         if self.profile_strikes >= 2 {
            self.profile_banned = true;
            return Damage::Profile;
         }
      }
      Damage::Window
   }
}

/// Authentication session for Twitter API (used for JSONL deserialization).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
   pub id:         i64,
   pub username:   String,
   pub pending:    i32,
   pub limited:    bool,
   pub limited_at: i64,
   pub apis:       HashMap<String, RateLimit>,
   pub kind:       SessionKind,

   // OAuth credentials
   pub oauth_token:  String,
   pub oauth_secret: String,

   // Cookie credentials
   pub auth_token:   String,
   pub ct0:          String,
   /// `"search"` or `"search-pass"` keeps this account out of profile and
   /// tweet reads. Absent means the shared view pool, which is every account
   /// already on disk.
   #[serde(default)]
   pub pool:         String,
   /// `"search"` or `"search-pass"` when this account was reserved for search
   /// and a verdict moved it to the view pool. Written with the move and
   /// removed when the account goes back, so the move can be undone.
   #[serde(default)]
   pub demoted_from: String,
}

impl Session {
   /// Split into immutable credentials and mutable rate-limit state.
   pub fn into_credentials_and_limits(self) -> (SessionCredentials, SessionLimits) {
      let pool = AccountPool::from_stored(&self.pool);
      let demoted_from = AccountPool::from_stored(&self.demoted_from);
      (
         SessionCredentials {
            id:           self.id,
            username:     self.username,
            kind:         self.kind,
            oauth_token:  self.oauth_token,
            oauth_secret: self.oauth_secret,
            auth_token:   self.auth_token,
            ct0:          self.ct0,
         },
         SessionLimits {
            limited:                  self.limited,
            limited_at:               self.limited_at,
            rejected:                 false,
            filters_cleared:          false,
            filters_failed:           false,
            filters_retry_at:         0,
            apis:                     self.apis,
            refused_ops:              HashMap::new(),
            verified_ops:             HashMap::new(),
            profile_strikes:          0,
            profile_banned:           false,
            search_404_at:            None,
            search_only:              pool.is_search(),
            search_pass_only:         pool == AccountPool::SearchPass,
            search_banned:            false,
            demoted_from_search:      demoted_from.is_search() && !pool.is_search(),
            demoted_from_search_pass: demoted_from == AccountPool::SearchPass && !pool.is_search(),
            suspended:                false,
            retired:                  false,
            ct0_dead:                 false,
            resting:                  HashMap::new(),
         },
      )
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_bare_429_rests_the_call_briefly_and_keeps_the_window() {
      let mut limits = SessionLimits::default();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      limits.update_limit("x/UserByScreenName", 150, 90, now + 600);
      limits.rest("x/UserByScreenName");

      assert_eq!(limits.try_spend("x/UserByScreenName"), super::Spend::Denied);
      assert!(limits.is_limited("x/UserByScreenName"));
      assert_eq!(limits.apis["x/UserByScreenName"].remaining, 90);
      assert_eq!(limits.profile_strikes, 0);
      assert_eq!(limits.try_spend("x/TweetDetail"), super::Spend::Unmetered);

      let later = now + BARE_429_REST_SECS + 1;
      assert_eq!(
         limits.headroom_at("x/UserByScreenName", "UserByScreenName", later),
         Headroom::Safe(90)
      );
   }

   #[test]
   fn a_refusal_straight_after_a_rest_doubles_the_next_one() {
      let mut limits = SessionLimits::default();
      let api = "x/UserTweets";
      let mut now = 1_000_000;
      let mut rests = Vec::new();
      for _ in 0..5 {
         let secs = limits.rest_at(api, now);
         rests.push(secs);
         now += secs + 1;
      }
      assert_eq!(rests, [120, 240, 480, 900, 900]);
      assert!(!limits.resting_at("x/TweetDetail", now));
   }

   #[test]
   fn a_rest_is_saved_with_the_limits_and_read_back() {
      let mut limits = SessionLimits::default();
      let api = "x/UserTweets";
      let now = 1_000_000;
      // Refused, and refused again straight after the rest.
      assert_eq!(limits.rest_at(api, now), 120);
      assert_eq!(limits.rest_at(api, now + 121), 240);

      // What a restart reads back, ten seconds into the second rest.
      let saved = serde_json::to_string(&limits).unwrap();
      let mut restored: SessionLimits = serde_json::from_str(&saved).unwrap();
      restored.forget_lapsed_rests(now + 131);
      assert_eq!(restored.resting[api], Rest {
         until:    now + 121 + 240,
         relapses: 1,
      });
      assert!(restored.resting_at(api, now + 131));
      assert_eq!(
         restored.headroom_at(api, "UserTweets", now + 131),
         Headroom::Blocked
      );
      // The next refusal is the third in a row, not the first.
      assert_eq!(restored.rest_at(api, now + 121 + 241), 480);

      // A row saved before rests were kept has none, and an account with
      // none writes no key.
      let legacy: SessionLimits = serde_json::from_str(r#"{"limited":false}"#).unwrap();
      assert!(legacy.resting.is_empty());
      let unrested = serde_json::to_string(&SessionLimits::default()).unwrap();
      assert!(!unrested.contains("resting"));
   }

   #[test]
   fn a_rest_that_ended_long_ago_is_not_read_back() {
      let mut limits = SessionLimits::default();
      assert_eq!(limits.rest_at("x/UserTweets", 1_000_000), 120);
      limits.rest_for_at("x/SearchTimeline", 45, 1_000_300);

      // The first rest ended at 1_000_120, and a refusal this long after it
      // would start over. The second ended a minute ago and is remembered.
      limits.forget_lapsed_rests(1_000_120 + BARE_429_MEMORY_SECS);
      assert!(!limits.resting.contains_key("x/UserTweets"));
      assert!(limits.resting.contains_key("x/SearchTimeline"));
      assert!(!limits.resting_at("x/SearchTimeline", 1_000_120 + BARE_429_MEMORY_SECS));
   }

   #[test]
   fn a_refusal_long_after_the_last_rest_starts_over() {
      let mut limits = SessionLimits::default();
      let api = "x/UserTweets";
      let now = 1_000_000;
      assert_eq!(limits.rest_at(api, now), 120);
      assert_eq!(limits.rest_at(api, now + 121), 240);
      let later = now + 121 + 240 + BARE_429_MEMORY_SECS + 1;
      assert_eq!(limits.rest_at(api, later), 120);
   }

   #[test]
   fn a_search_account_never_serves_a_view() {
      let mut limits = SessionLimits::default();
      limits.reserve_for_search();
      assert!(limits.refuses("x/UserTweets"));
      assert!(limits.refuses("x/UserByScreenName"));
      assert!(limits.refuses("x/TweetDetail"));
      assert!(!limits.refuses("ph2f/SearchTimeline"));
      assert!(limits.unchecked("ph2f/SearchTimeline"));

      limits.verify("ph2f/SearchTimeline");
      assert!(!limits.unchecked("ph2f/SearchTimeline"));
      assert!(limits.refuses("x/UserTweets"));
   }

   #[test]
   fn a_view_account_is_not_probed_for_search() {
      let limits = SessionLimits::default();
      assert!(limits.unchecked("x/UserTweets"));
      assert!(!limits.unchecked("ph2f/SearchTimeline"));
      assert!(!limits.refuses("x/UserTweets"));
   }

   #[test]
   fn an_imported_search_account_starts_search_only() {
      let session = Session {
         id: 9,
         pool: "search".to_owned(),
         ..Session::default()
      };
      let (_, limits) = session.into_credentials_and_limits();
      assert!(limits.search_only);
      assert!(!limits.search_pass_only);
      assert!(limits.refuses("x/UserTweets"));
      assert!(!limits.refuses("ph2f/SearchTimeline"));
   }

   #[test]
   fn an_imported_search_pass_account_starts_search_pass_only() {
      let session = Session {
         id: 10,
         pool: "search-pass".to_owned(),
         ..Session::default()
      };
      let (_, limits) = session.into_credentials_and_limits();
      assert!(limits.search_only);
      assert!(limits.search_pass_only);
      assert!(limits.refuses("x/UserTweets"));
      assert!(!limits.refuses("account/settings"));
      assert!(!limits.refuses("ph2f/SearchTimeline"));
   }

   #[test]
   fn demoted_search_pass_account_remembers_its_origin_pool() {
      let session = Session {
         id: 11,
         pool: String::new(),
         demoted_from: "search-pass".to_owned(),
         ..Session::default()
      };
      let (_, limits) = session.into_credentials_and_limits();
      assert!(!limits.search_only);
      assert!(!limits.search_pass_only);
      assert!(limits.demoted_from_search);
      assert!(limits.demoted_from_search_pass);
   }

   #[test]
   fn a_search_account_still_may_turn_its_own_filters_off() {
      let mut limits = SessionLimits::default();
      limits.reserve_for_search();

      // Kept out of everything a visitor's page would ask for...
      for api in ["x/UserTweets", "x/UserByScreenName", "x/TweetDetail"] {
         assert!(limits.refuses(api), "{api}");
      }

      // ...but not out of the two calls that are how it stops hiding NSFW
      // posts. Refusing those left every search-pool account with its filters
      // on, which is the opposite of what the pool is for.
      assert!(!limits.refuses("account/settings"));
      assert!(!limits.refuses("/1.1/account/verify_credentials.json"));
      assert!(!limits.refuses("ph2f/SearchTimeline"));
   }

   #[test]
   fn a_search_refusal_expires_after_three_minutes() {
      let mut limits = SessionLimits::default();
      limits.refuse("old/SearchTimeline");
      assert!(limits.refuses("new/SearchTimeline"));

      // Three minutes of rest, then search is tried again: the empty page may
      // have been the query's, or the account's own filters hiding it.
      *limits.refused_ops.get_mut("SearchTimeline").unwrap() -= 4 * 60;
      assert!(!limits.refuses("new/SearchTimeline"));

      // Other operations come back after a day.
      let mut limits = SessionLimits::default();
      limits.refuse("x/UserTweets");
      *limits.refused_ops.get_mut("UserTweets").unwrap() -= 25 * 60 * 60;
      assert!(!limits.refuses("x/UserTweets"));
   }

   #[test]
   fn repeated_empty_searches_do_not_ban_the_account() {
      let mut limits = SessionLimits::default();

      // A query with no matches comes back empty from every account, so a
      // count of them is not a suspension. Only the settings probe sets this.
      for _ in 0..6 {
         limits.refuse("ph2f/SearchTimeline");
      }
      assert!(!limits.search_banned);
      assert!(limits.refuses("ph2f/SearchTimeline"));
      assert!(!limits.refuses("x/UserTweets"));
   }

   #[test]
   fn a_stale_ct0_closes_every_call() {
      let mut limits = SessionLimits::default();
      assert!(!limits.refuses("ph2f/SearchTimeline"));

      // X rotated the token: nothing the pool asks of the account can run,
      // and no page load is made to replace it.
      limits.ct0_dead = true;
      assert!(limits.refuses("ph2f/SearchTimeline"));
      assert!(limits.refuses("x/UserTweets"));
      assert!(limits.refuses("x/UserByScreenName"));
      assert!(!limits.unchecked("ph2f/SearchTimeline"));
   }

   #[test]
   fn a_suspended_account_is_kept_off_communities_and_lists_and_still_reads() {
      let closed = [
         "x/CommunityQuery",
         "x/CommunityTweetsTimeline",
         "x/CommunityMediaTimeline",
         "x/CommunityHashtagsTimeline",
         "x/membersSliceTimeline_Query",
         "x/moderatorsSliceTimeline_Query",
         "x/ListByRestId",
         "x/ListBySlug",
         "x/ListLatestTweetsTimeline",
         "x/ListMembers",
      ];
      let reads = [
         "x/UserTweets",
         "x/UserByScreenName",
         "x/TweetDetail",
         "x/Followers",
         "x/Following",
         "x/AudioSpaceById",
         "x/Retweeters",
      ];
      let mut limits = SessionLimits::default();
      for api in closed.iter().chain(&reads) {
         assert!(!limits.refuses(api), "{api}");
      }

      // An account known to be suspended is never tried on a community or a
      // list, and goes on reading profiles and posts.
      limits.suspended = true;
      for api in closed {
         assert!(limits.refuses(api), "{api}");
         assert_eq!(
            limits.headroom_at(api, operation_name(api), 0),
            Headroom::Blocked,
            "{api}"
         );
      }
      for api in reads {
         assert!(!limits.refuses(api), "{api}");
      }

      // A refused settings write is not that mark. X refuses the write to
      // accounts it goes on answering lists and communities for.
      let settings_refused = SessionLimits {
         filters_failed: true,
         ..SessionLimits::default()
      };
      for api in closed.iter().chain(&reads) {
         assert!(!settings_refused.refuses(api), "{api}");
      }
   }

   #[test]
   fn only_x_lists_are_list_calls() {
      for name in [
         "ListByRestId",
         "ListBySlug",
         "ListLatestTweetsTimeline",
         "ListMembers",
      ] {
         assert!(is_list_op(name), "{name}");
         assert!(is_closed_to_suspended(name), "{name}");
         assert!(!is_community_op(name), "{name}");
      }
      // The 1.1 follow lists, whose `operation_name` is `list.json`, and the
      // Lists tab of search are named alike and are neither.
      for name in [
         "list.json",
         "SearchTimeline",
         "Followers",
         "Following",
         "Retweeters",
         "UserTweets",
      ] {
         assert!(!is_list_op(name), "{name}");
         assert!(!is_closed_to_suspended(name), "{name}");
      }
      assert_eq!(operation_name("/i/api/1.1/friends/list.json"), "list.json");
   }

   #[test]
   fn a_verified_call_drops_the_refusal_it_contradicts() {
      let mut limits = SessionLimits::default();
      limits.refuse("old/SearchTimeline");
      assert!(limits.refuses("new/SearchTimeline"));

      // The account returned posts, so the empty page was not its verdict.
      limits.verify("ph2f/SearchTimeline");
      assert!(!limits.refuses("new/SearchTimeline"));
      assert!(limits.verified("ph2f/SearchTimeline"));
   }

   #[test]
   fn a_search_limit_removes_the_account_at_once_and_a_profile_limit_waits_for_a_second_strike() {
      let mut limits = SessionLimits::default();
      assert_eq!(
         limits.note_rate_limit("ph2f/SearchTimeline"),
         Damage::Search
      );
      assert!(limits.refuses("other/SearchTimeline"));
      assert!(!limits.profile_banned);
      assert!(limits.try_spend("ph2f/SearchTimeline") == super::Spend::Denied);

      assert_eq!(limits.note_rate_limit("x/UserTweets"), Damage::Window);
      assert!(!limits.profile_banned);
      assert!(!limits.refuses("x/TweetDetail"));
      assert_eq!(limits.note_rate_limit("x/TweetDetail"), Damage::Profile);
      assert!(limits.profile_banned);
      assert!(limits.refuses("x/UserByScreenName"));
      assert!(limits.refuses("x/UserTweets"));
      assert!(limits.refuses("other/SearchTimeline"));
      assert_eq!(limits.try_spend("x/UserTweets"), super::Spend::Denied);
   }

   #[test]
   fn operation_name_handles_trailing_slashes_and_empty_inputs() {
      assert_eq!(operation_name("abc/UserTweets"), "UserTweets");
      assert_eq!(operation_name("account/settings/"), "settings");
      assert_eq!(operation_name(""), "rest");
      assert_eq!(operation_name("/"), "rest");
   }

   #[test]
   fn rest_for_sits_out_api_without_clearing_verified_or_window() {
      let mut limits = SessionLimits::default();
      let api = "ph2f/SearchTimeline";
      let now = 1_000_000;
      limits.reserve_for_search();
      limits.verify(api);
      limits.update_limit(api, 187, 150, now + 900);

      limits.rest_for_at(api, 120, now);
      assert!(limits.resting_at(api, now));
      assert!(limits.verified(api));
      assert_eq!(limits.apis[api].remaining, 150);
      assert_eq!(
         limits.headroom_at(api, "SearchTimeline", now),
         Headroom::Blocked
      );

      // A shorter rest does not shorten a longer active cooldown.
      limits.rest_for_at(api, 45, now);
      assert!(limits.resting_at(api, now + 100));
      assert!(!limits.resting_at(api, now + 120));
      assert_eq!(
         limits.headroom_at(api, "SearchTimeline", now + 120),
         Headroom::Safe(150)
      );
   }

   #[test]
   fn rejected_flag_persists_across_serialization() {
      let limits = SessionLimits {
         rejected: true,
         filters_failed: true,
         filters_retry_at: i64::MAX,
         ..SessionLimits::default()
      };
      let encoded = serde_json::to_string(&limits).unwrap();
      let decoded: SessionLimits = serde_json::from_str(&encoded).unwrap();
      assert!(decoded.rejected);
      assert!(decoded.filters_failed);
      assert_eq!(decoded.filters_retry_at, i64::MAX);

      // Legacy rows without a `rejected` field still deserialize cleanly.
      let legacy: SessionLimits = serde_json::from_str(r#"{"limited":false}"#).unwrap();
      assert!(!legacy.rejected);
   }
}
