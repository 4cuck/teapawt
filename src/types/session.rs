use std::collections::HashMap;

use ring::rand::SecureRandom as _;
use serde::{
   Deserialize,
   Serialize,
};

const fn default_search_min_interval_secs() -> u64 {
   15
}

const fn default_search_daily_cap() -> u32 {
   0
}

const fn default_search_warmup_days() -> u32 {
   7
}

const fn default_search_warmup_start_fraction() -> f64 {
   0.15
}

/// HTTP method strategy for cookie `SearchTimeline` calls.
///
/// X enforces independent 15-minute rate-limit windows for `GET` (50/15m) and
/// `POST` (50/15m) `SearchTimeline`, and answers the query either way. Its
/// own web client sends a `GET`: every one of the 52 searches in the Chrome
/// recordings of 2026-12-16 and 2026-12-18 is one, each answered `200`
/// against a window of 50. [`Both`](Self::Both) sends that `GET` and keeps
/// the `POST` for when it is refused or spent, with the room of both
/// windows, up to 100 calls / 15 min per account.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchRequestMode {
   /// `GET SearchTimeline` (50 calls / 15 min), as the web client sends it.
   #[default]
   Get,
   /// `POST SearchTimeline` (50 calls / 15 min). No browser sends this query
   /// as a `POST`; X answers it.
   Post,
   /// `GET` first, as the web client sends it, and `POST` on another account
   /// when the `GET` is refused, answers nothing, or has no account with a
   /// call left in its window. The two windows (50/15m each) are tracked
   /// under separate buckets.
   Both,
}

impl SearchRequestMode {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Get => "get",
         Self::Post => "post",
         Self::Both => "both",
      }
   }

   #[must_use]
   pub fn parse(raw: &str) -> Option<Self> {
      match raw.trim().to_ascii_lowercase().as_str() {
         "get" => Some(Self::Get),
         "post" => Some(Self::Post),
         "both" | "post_and_get" | "post+get" | "get_and_post" | "get+post" => Some(Self::Both),
         _ => None,
      }
   }

   #[must_use]
   pub const fn badge(self) -> &'static str {
      match self {
         Self::Get => "GET · 50/15m",
         Self::Post => "POST · 50/15m",
         Self::Both => "GET, then POST · 100/15m",
      }
   }

   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Get => "GET (50/15m)",
         Self::Post => "POST (50/15m)",
         Self::Both => "GET, then POST (100/15m)",
      }
   }
}

/// Per-account `SearchTimeline` pacing, daily request cap, and warm-up ramp.
///
/// Disabled by default (`enabled = false`) so smaller pools are never
/// throttled unexpectedly; enable and tune live from `/admin/stats/pacing` or
/// under `[searchPacing]` in `config/teapot.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub struct SearchPacingConfig {
   /// Master switch. When `false`, inter-request pacing, daily caps, and
   /// warm-up are inactive regardless of the numeric fields below.
   #[serde(default)]
   pub enabled:               bool,
   /// Legacy boolean mirror for `POST` mode (`false` = `GET`, `true` = `POST`)
   /// kept for backwards compatibility with saved JSON and TOML files. Prefer
   /// `request_mode`.
   #[serde(default, rename = "usePost")]
   pub use_post:              bool,
   /// HTTP method mode for cookie `SearchTimeline`: `get` (50/15m), `post`
   /// (50/15m), or `both` (`GET` first and `POST` as the fallback, 50 + 50 =
   /// 100/15m across two separate buckets).
   #[serde(default, rename = "requestMode")]
   pub request_mode:          Option<SearchRequestMode>,
   /// Minimum seconds between two `SearchTimeline` calls on the same account,
   /// randomized with uniform jitter in `[1.0x, 1.4x]`. `0` disables pacing.
   #[serde(
      default = "default_search_min_interval_secs",
      rename = "minIntervalSecs"
   )]
   pub min_interval_secs:     u64,
   /// Maximum `SearchTimeline` calls one account may make per UTC day. `0`
   /// disables daily caps.
   #[serde(default = "default_search_daily_cap", rename = "dailyCap")]
   pub daily_cap:             u32,
   /// UTC days over which a new search account ramps from
   /// `warmup_start_fraction` up to full pace and `daily_cap`. `0` disables
   /// warm-up.
   #[serde(default = "default_search_warmup_days", rename = "warmupDays")]
   pub warmup_days:           u32,
   /// Starting fraction on day 0 of warm-up (in `[0.05, 1.0]`).
   #[serde(
      default = "default_search_warmup_start_fraction",
      rename = "warmupStartFraction"
   )]
   pub warmup_start_fraction: f64,
}

impl Default for SearchPacingConfig {
   fn default() -> Self {
      Self {
         enabled:               false,
         use_post:              false,
         request_mode:          None,
         min_interval_secs:     default_search_min_interval_secs(),
         daily_cap:             default_search_daily_cap(),
         warmup_days:           default_search_warmup_days(),
         warmup_start_fraction: default_search_warmup_start_fraction(),
      }
   }
}

impl SearchPacingConfig {
   /// All pacing, daily-cap, and warm-up checks turned off.
   #[must_use]
   pub const fn disabled() -> Self {
      Self {
         enabled:               false,
         use_post:              false,
         request_mode:          None,
         min_interval_secs:     0,
         daily_cap:             0,
         warmup_days:           0,
         warmup_start_fraction: 1.0,
      }
   }

   /// Effective HTTP method mode for cookie `SearchTimeline` calls.
   #[must_use]
   pub const fn effective_request_mode(&self) -> SearchRequestMode {
      match self.request_mode {
         Some(mode) => mode,
         None if self.use_post => SearchRequestMode::Post,
         None => SearchRequestMode::Get,
      }
   }

   /// Return a copy configured with `mode` (updating the legacy `use_post`
   /// mirror alongside `request_mode`).
   #[must_use]
   pub const fn with_request_mode(mut self, mode: SearchRequestMode) -> Self {
      self.request_mode = Some(mode);
      self.use_post = matches!(mode, SearchRequestMode::Post);
      self
   }

   /// True when pacing is enabled and either an inter-request interval or a
   /// daily cap is configured.
   #[must_use]
   pub const fn active(&self) -> bool {
      self.enabled && (self.min_interval_secs > 0 || self.daily_cap > 0)
   }

   /// Warm-up capacity fraction at `now` for an account first used at
   /// `first_used` (Unix seconds). Uses whole UTC day boundaries so an
   /// account's daily cap never drifts upward mid-day.
   #[must_use]
   pub fn warmup_fraction(&self, first_used: i64, now: i64) -> f64 {
      if !self.enabled || self.warmup_days == 0 {
         return 1.0;
      }
      let start = self.warmup_start_fraction.clamp(0.05, 1.0);
      if first_used <= 0 {
         return start;
      }
      let today = now.div_euclid(86_400);
      let first_day = first_used.div_euclid(86_400);
      let age_days = today.saturating_sub(first_day).max(0) as f64;
      let progress = (age_days / f64::from(self.warmup_days)).clamp(0.0, 1.0);
      start + (1.0 - start) * progress
   }

   /// Effective UTC daily cap for an account first used at `first_used`.
   #[must_use]
   pub fn effective_daily_cap(&self, first_used: i64, now: i64) -> Option<u32> {
      if !self.enabled || self.daily_cap == 0 {
         return None;
      }
      let scaled = (f64::from(self.daily_cap) * self.warmup_fraction(first_used, now)).floor();
      Some((scaled as u32).max(1))
   }

   /// Effective minimum interval in seconds before jitter for an account first
   /// used at `first_used`.
   #[must_use]
   pub fn effective_min_interval_secs(&self, first_used: i64, now: i64) -> u64 {
      if !self.enabled || self.min_interval_secs == 0 {
         return 0;
      }
      let frac = self.warmup_fraction(first_used, now).max(0.05);
      ((self.min_interval_secs as f64 / frac).ceil() as u64).max(1)
   }

   /// Randomized inter-request wait in `[base, base * 1.4]` so accounts never
   /// emit requests on a fixed machine cadence.
   #[must_use]
   pub fn jittered_interval_secs(&self, first_used: i64, now: i64) -> i64 {
      let base = self.effective_min_interval_secs(first_used, now);
      if base == 0 {
         return 0;
      }
      let mut bytes = [0_u8; 8];
      let unit = if ring::rand::SystemRandom::new().fill(&mut bytes).is_ok() {
         u64::from_le_bytes(bytes) as f64 / u64::MAX as f64
      } else {
         0.2
      };
      let jittered = (base as f64 * (1.0 + 0.4 * unit)).round() as u64;
      i64::try_from(jittered.max(base)).unwrap_or(i64::MAX)
   }
}

/// Per-account view-clean pacing, daily request cap, and warm-up ramp.
///
/// Mirrors [`SearchPacingConfig`] for non-suspended clean view accounts
/// (`view-clean` and `view-pass`) on endpoints closed to suspended accounts
/// (timelines, `TweetDetail`, follows, etc.). Disabled by default until enabled
/// live from `/admin/stats/pacing` or under `[viewPacing]` in `config/teapot.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
pub struct ViewPacingConfig {
   #[serde(default)]
   pub enabled:               bool,
   /// Minimum seconds between two view-clean calls on the same account,
   /// randomized with uniform jitter in `[1.0x, 1.4x]`. `0` disables pacing.
   #[serde(
      default = "default_view_min_interval_secs",
      rename = "minIntervalSecs"
   )]
   pub min_interval_secs:     u64,
   /// Maximum view-clean calls one account may make per UTC day. `0` disables
   /// daily caps.
   #[serde(default = "default_view_daily_cap", rename = "dailyCap")]
   pub daily_cap:             u32,
   /// UTC days over which a new clean view account ramps from
   /// `warmup_start_fraction` up to full pace and `daily_cap`. `0` disables
   /// warm-up.
   #[serde(default = "default_view_warmup_days", rename = "warmupDays")]
   pub warmup_days:           u32,
   /// Starting fraction on day 0 of warm-up (in `[0.05, 1.0]`).
   #[serde(
      default = "default_view_warmup_start_fraction",
      rename = "warmupStartFraction"
   )]
   pub warmup_start_fraction: f64,
}

const fn default_view_min_interval_secs() -> u64 {
   15
}

const fn default_view_daily_cap() -> u32 {
   0
}

const fn default_view_warmup_days() -> u32 {
   7
}

const fn default_view_warmup_start_fraction() -> f64 {
   0.15
}

impl Default for ViewPacingConfig {
   fn default() -> Self {
      Self {
         enabled:               false,
         min_interval_secs:     default_view_min_interval_secs(),
         daily_cap:             default_view_daily_cap(),
         warmup_days:           default_view_warmup_days(),
         warmup_start_fraction: default_view_warmup_start_fraction(),
      }
   }
}

impl ViewPacingConfig {
   #[must_use]
   pub const fn disabled() -> Self {
      Self {
         enabled:               false,
         min_interval_secs:     0,
         daily_cap:             0,
         warmup_days:           0,
         warmup_start_fraction: 1.0,
      }
   }

   #[must_use]
   pub const fn active(&self) -> bool {
      self.enabled && (self.min_interval_secs > 0 || self.daily_cap > 0)
   }

   #[must_use]
   pub fn warmup_fraction(&self, first_used: i64, now: i64) -> f64 {
      if !self.enabled || self.warmup_days == 0 {
         return 1.0;
      }
      let start = self.warmup_start_fraction.clamp(0.05, 1.0);
      if first_used <= 0 {
         return start;
      }
      let today = now.div_euclid(86_400);
      let first_day = first_used.div_euclid(86_400);
      let age_days = today.saturating_sub(first_day).max(0) as f64;
      let progress = (age_days / f64::from(self.warmup_days)).clamp(0.0, 1.0);
      start + (1.0 - start) * progress
   }

   #[must_use]
   pub fn effective_daily_cap(&self, first_used: i64, now: i64) -> Option<u32> {
      if !self.enabled || self.daily_cap == 0 {
         return None;
      }
      let scaled = (f64::from(self.daily_cap) * self.warmup_fraction(first_used, now)).floor();
      Some((scaled as u32).max(1))
   }

   #[must_use]
   pub fn effective_min_interval_secs(&self, first_used: i64, now: i64) -> u64 {
      if !self.enabled || self.min_interval_secs == 0 {
         return 0;
      }
      let frac = self.warmup_fraction(first_used, now).max(0.05);
      ((self.min_interval_secs as f64 / frac).ceil() as u64).max(1)
   }

   #[must_use]
   pub fn jittered_interval_secs(&self, first_used: i64, now: i64) -> i64 {
      let base = self.effective_min_interval_secs(first_used, now);
      if base == 0 {
         return 0;
      }
      let mut bytes = [0_u8; 8];
      let unit = if ring::rand::SystemRandom::new().fill(&mut bytes).is_ok() {
         u64::from_le_bytes(bytes) as f64 / u64::MAX as f64
      } else {
         0.2
      };
      let jittered = (base as f64 * (1.0 + 0.4 * unit)).round() as u64;
      i64::try_from(jittered.max(base)).unwrap_or(i64::MAX)
   }
}

/// Where an account X keeps refusing is sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MoveTo {
   /// Nowhere. It stays where it is and rests longer each time.
   #[default]
   Off,
   /// The public pool of clean view accounts.
   ViewClean,
   /// The search pool kept for pass holders.
   SearchPass,
   /// The public search pool.
   Search,
}

impl MoveTo {
   /// The value the configuration file and the form carry for it.
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Off => "off",
         Self::ViewClean => "view-clean",
         Self::SearchPass => "search-pass",
         Self::Search => "search",
      }
   }

   /// As an operator reads it.
   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Off => "Stay (rest longer)",
         Self::ViewClean => "view-clean",
         Self::SearchPass => "search-pass",
         Self::Search => "search (public)",
      }
   }

   #[must_use]
   pub fn parse(value: &str) -> Option<Self> {
      [Self::Off, Self::ViewClean, Self::SearchPass, Self::Search]
         .into_iter()
         .find(|choice| choice.as_str() == value.trim())
   }

   /// The pool it names, if it names one.
   #[must_use]
   pub const fn pool(self) -> Option<AccountPool> {
      match self {
         Self::Off => None,
         Self::ViewClean => Some(AccountPool::View),
         Self::SearchPass => Some(AccountPool::SearchPass),
         Self::Search => Some(AccountPool::Search),
      }
   }
}

/// What is done with an account X keeps refusing: `[refusedAccounts]`.
///
/// X refuses an account a query with a bare 429, no window and no body, and
/// the account sits that query out, twice as long for each refusal in a row.
/// Two things are set here. How long the longest rest is: X refuses some
/// accounts every time they come back, for hours, and each return costs a
/// call and a visitor's retry. And whether an account refused often enough
/// in a row is taken out of its pool and tried at the other kind of work:
/// a clean view account at search, a search account at views.
///
/// Changed live on `/admin/stats/pacing`; what is saved there is kept in
/// Postgres over this section until reset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct RefusedAccountsConfig {
   /// The longest an account sits a query out, in minutes. Rests double
   /// from two minutes up to this, and past X's own window only while X
   /// answers most of the accounts like it ([`Self::X_WINDOW_SECS`]).
   #[serde(default = "default_max_rest_mins", rename = "maxRestMins")]
   pub max_rest_mins:  u32,
   /// Whether an account refused `move_after` times in a row is moved to
   /// the pool named for the one it is in. Off, it only rests.
   #[serde(default = "default_move_enabled", rename = "moveEnabled")]
   pub move_enabled:   bool,
   /// Refusals in a row, with no answer from X for that query in between,
   /// after which an account is moved.
   #[serde(default = "default_move_after", rename = "moveAfter")]
   pub move_after:     u32,
   /// Where a clean view account goes: `search-pass`, `search`, or `off`.
   /// A suspended account is never moved: X does not let it search.
   #[serde(default = "default_view_clean_to", rename = "viewCleanTo")]
   pub view_clean_to:  MoveTo,
   /// Where a search-pass account goes: `view-clean` or `off`.
   #[serde(default = "default_search_to", rename = "searchPassTo")]
   pub search_pass_to: MoveTo,
   /// Where a public search account goes: `view-clean` or `off`.
   #[serde(default = "default_search_to", rename = "searchTo")]
   pub search_to:      MoveTo,
   /// Hours an account stays where it was moved to before it can be moved
   /// again, so one X refuses everywhere is not passed back and forth.
   #[serde(default = "default_min_stay_hours", rename = "minStayHours")]
   pub min_stay_hours: u32,
   /// The most accounts moved in any hour. When X refuses a query to every
   /// account for a while, each of them reaches `move_after`, and without
   /// this a whole pool would leave for the other one.
   #[serde(default = "default_max_moves_per_hour", rename = "maxMovesPerHour")]
   pub max_per_hour:   u32,
}

const fn default_max_rest_mins() -> u32 {
   120
}

const fn default_move_enabled() -> bool {
   true
}

const fn default_move_after() -> u32 {
   6
}

const fn default_view_clean_to() -> MoveTo {
   MoveTo::SearchPass
}

const fn default_search_to() -> MoveTo {
   MoveTo::ViewClean
}

const fn default_min_stay_hours() -> u32 {
   12
}

const fn default_max_moves_per_hour() -> u32 {
   30
}

impl Default for RefusedAccountsConfig {
   fn default() -> Self {
      Self {
         max_rest_mins:  default_max_rest_mins(),
         move_enabled:   default_move_enabled(),
         move_after:     default_move_after(),
         view_clean_to:  default_view_clean_to(),
         search_pass_to: default_search_to(),
         search_to:      default_search_to(),
         min_stay_hours: default_min_stay_hours(),
         max_per_hour:   default_max_moves_per_hour(),
      }
   }
}

impl RefusedAccountsConfig {
   /// The shortest longest rest: X's own 15-minute window, what it was
   /// before it could be set.
   pub const MAX_REST_MINS_MIN: u32 = 15;
   /// X's own window, in seconds. An account rests longer than this only
   /// while X answers most of the other accounts like it the same query:
   /// when it refuses them all, a long rest keeps the query short of
   /// accounts well after X has begun answering again.
   pub const X_WINDOW_SECS: i64 = Self::MAX_REST_MINS_MIN as i64 * 60;
   /// The longest longest rest: a day.
   pub const MAX_REST_MINS_MAX: u32 = 24 * 60;
   pub const MOVE_AFTER_MIN: u32 = 2;
   pub const MOVE_AFTER_MAX: u32 = 20;
   pub const MIN_STAY_HOURS_MIN: u32 = 1;
   pub const MIN_STAY_HOURS_MAX: u32 = 7 * 24;
   pub const MAX_PER_HOUR_MIN: u32 = 1;
   pub const MAX_PER_HOUR_MAX: u32 = 1_000;

   /// What the pool does before anything is configured, and in tests: rests
   /// as long as X's window, and moves nothing.
   #[must_use]
   pub const fn unchanged() -> Self {
      Self {
         max_rest_mins:  Self::MAX_REST_MINS_MIN,
         move_enabled:   false,
         move_after:     default_move_after(),
         view_clean_to:  MoveTo::Off,
         search_pass_to: MoveTo::Off,
         search_to:      MoveTo::Off,
         min_stay_hours: default_min_stay_hours(),
         max_per_hour:   default_max_moves_per_hour(),
      }
   }

   /// What is wrong with these settings, if anything is: a number out of
   /// its range, or a pool sent somewhere that is not the other kind.
   pub fn check(&self) -> Result<(), String> {
      let within = |value: u32, min: u32, max: u32, name: &str| {
         if (min..=max).contains(&value) {
            Ok(())
         } else {
            Err(format!("{name} must be between {min} and {max}."))
         }
      };
      within(
         self.max_rest_mins,
         Self::MAX_REST_MINS_MIN,
         Self::MAX_REST_MINS_MAX,
         "The longest rest (minutes)",
      )?;
      within(
         self.move_after,
         Self::MOVE_AFTER_MIN,
         Self::MOVE_AFTER_MAX,
         "Refusals in a row before a move",
      )?;
      within(
         self.min_stay_hours,
         Self::MIN_STAY_HOURS_MIN,
         Self::MIN_STAY_HOURS_MAX,
         "Hours an account stays after a move",
      )?;
      within(
         self.max_per_hour,
         Self::MAX_PER_HOUR_MIN,
         Self::MAX_PER_HOUR_MAX,
         "The most accounts moved in an hour",
      )?;
      if !matches!(
         self.view_clean_to,
         MoveTo::Off | MoveTo::SearchPass | MoveTo::Search
      ) {
         return Err("A view-clean account can be moved to search-pass or search.".to_owned());
      }
      for (to, pool) in [
         (self.search_pass_to, "search-pass"),
         (self.search_to, "search"),
      ] {
         if !matches!(to, MoveTo::Off | MoveTo::ViewClean) {
            return Err(format!("A {pool} account can be moved to view-clean."));
         }
      }
      Ok(())
   }

   /// The longest rest, in seconds.
   #[must_use]
   pub fn max_rest_secs(&self) -> i64 {
      i64::from(
         self
            .max_rest_mins
            .clamp(Self::MAX_REST_MINS_MIN, Self::MAX_REST_MINS_MAX),
      ) * 60
   }

   /// How long an account stays where it was moved to, in seconds.
   #[must_use]
   pub fn min_stay_secs(&self) -> i64 {
      i64::from(self.min_stay_hours.max(Self::MIN_STAY_HOURS_MIN)) * 3_600
   }

   /// Where an account in `from` goes once X has refused it often enough,
   /// or `None` where it stays: moving is off, or off for that pool. A
   /// view-pass account stays: that pool is filled by hand.
   #[must_use]
   pub const fn destination(&self, from: AccountPool) -> Option<AccountPool> {
      if !self.move_enabled {
         return None;
      }
      match from {
         AccountPool::View => {
            match self.view_clean_to {
               MoveTo::SearchPass => Some(AccountPool::SearchPass),
               MoveTo::Search => Some(AccountPool::Search),
               MoveTo::Off | MoveTo::ViewClean => None,
            }
         },
         AccountPool::SearchPass => {
            match self.search_pass_to {
               MoveTo::ViewClean => Some(AccountPool::View),
               MoveTo::Off | MoveTo::SearchPass | MoveTo::Search => None,
            }
         },
         AccountPool::Search => {
            match self.search_to {
               MoveTo::ViewClean => Some(AccountPool::View),
               MoveTo::Off | MoveTo::SearchPass | MoveTo::Search => None,
            }
         },
         AccountPool::ViewPass
         | AccountPool::Reserve
         | AccountPool::Selling
         | AccountPool::SellingSuspended
         | AccountPool::Sold => None,
      }
   }

   /// Whether `in_a_row` refusals are enough for a move.
   #[must_use]
   pub const fn moves_at(&self, in_a_row: u32) -> bool {
      // Never on a first refusal, whatever a hand-written file says.
      let after = if self.move_after < Self::MOVE_AFTER_MIN {
         Self::MOVE_AFTER_MIN
      } else {
         self.move_after
      };
      self.move_enabled && in_a_row >= after
   }
}

#[expect(
   clippy::trivially_copy_pass_by_ref,
   reason = "serde skip_serializing_if passes a shared reference"
)]
const fn is_zero_i64(value: &i64) -> bool {
   *value == 0
}

#[expect(
   clippy::trivially_copy_pass_by_ref,
   reason = "serde skip_serializing_if passes a shared reference"
)]
const fn is_zero_u32(value: &u32) -> bool {
   *value == 0
}

#[expect(
   clippy::trivially_copy_pass_by_ref,
   reason = "serde skip_serializing_if passes a shared reference"
)]
const fn is_zero_u64(value: &u64) -> bool {
   *value == 0
}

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
   /// Shared profile and tweet read pool (public view / view-clean).
   #[default]
   View,
   /// Dedicated view-clean pool reserved for paid search-pass holders.
   ViewPass,
   /// Public search pool.
   Search,
   /// Dedicated search pool for paid search-pass holders.
   SearchPass,
   /// Untouched reserve pool — never used by any scraping, probe, or automated task.
   Reserve,
   /// Storefront inventory ("for sale") — checked right before sale, never used for scraping.
   Selling,
   /// Storefront inventory for suspended accounts ("selling-suspended") — never used for scraping.
   SellingSuspended,
   /// Delivered to a buyer from the selling pool — retired from inventory and rotation.
   Sold,
}

impl AccountPool {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::View => "view",
         Self::ViewPass => "view-pass",
         Self::Search => "search",
         Self::SearchPass => "search-pass",
         Self::Reserve => "reserve",
         Self::Selling => "selling",
         Self::SellingSuspended => "selling-suspended",
         Self::Sold => "sold",
      }
   }

   /// Value stored in `account_sessions.body->>'pool'`.
   #[must_use]
   pub const fn stored(self) -> &'static str {
      match self {
         Self::View => "",
         Self::ViewPass => "view-pass",
         Self::Search => "search",
         Self::SearchPass => "search-pass",
         Self::Reserve => "reserve",
         Self::Selling => "selling",
         Self::SellingSuspended => "selling-suspended",
         Self::Sold => "sold",
      }
   }

   #[must_use]
   pub fn parse(value: &str) -> Option<Self> {
      match value.trim().to_ascii_lowercase().as_str() {
         "view" | "view-clean" => Some(Self::View),
         "view-pass" => Some(Self::ViewPass),
         "search" => Some(Self::Search),
         "search-pass" => Some(Self::SearchPass),
         "reserve" => Some(Self::Reserve),
         "selling" | "for-sale" | "for_sale" | "sale" => Some(Self::Selling),
         "selling-suspended" | "selling_suspended" | "suspended-sale" | "suspended-for-sale" => {
            Some(Self::SellingSuspended)
         },
         _ => None,
      }
   }

   #[must_use]
   pub fn from_stored(value: &str) -> Self {
      if value.eq_ignore_ascii_case("search-pass") {
         Self::SearchPass
      } else if value.eq_ignore_ascii_case("search") {
         Self::Search
      } else if value.eq_ignore_ascii_case("view-pass") {
         Self::ViewPass
      } else if value.eq_ignore_ascii_case("reserve") {
         Self::Reserve
      } else if value.eq_ignore_ascii_case("selling")
         || value.eq_ignore_ascii_case("selling_claimed")
      {
         Self::Selling
      } else if value.eq_ignore_ascii_case("selling-suspended")
         || value.eq_ignore_ascii_case("selling_suspended_claimed")
      {
         Self::SellingSuspended
      } else if value.eq_ignore_ascii_case("sold") {
         Self::Sold
      } else {
         Self::View
      }
   }

   #[must_use]
   pub const fn is_operational(self) -> bool {
      matches!(
         self,
         Self::View | Self::ViewPass | Self::Search | Self::SearchPass
      )
   }

   #[must_use]
   pub const fn is_search(self) -> bool {
      matches!(self, Self::Search | Self::SearchPass)
   }

   #[must_use]
   pub const fn is_view(self) -> bool {
      matches!(self, Self::View | Self::ViewPass)
   }
}

/// How an account was created as X's Android app: the phone it signed up on
/// and what X gave that phone. The account's app calls present this phone, and
/// not one worked out from its credential.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Signup {
   pub device:       SignupDevice,
   /// The guest token the account signed up under, sent on its app calls.
   pub guest_token:  String,
   /// The brand of the keybox that attested the signup.
   pub keybox_brand: String,
   /// The keybox record id that attested the signup (pinned for re-enrolment).
   #[serde(default, skip_serializing_if = "Option::is_none")]
   pub keybox_id:    Option<i64>,
   /// The kind of keybox that attested the signup (`hardware` or `rkp`).
   #[serde(default, skip_serializing_if = "String::is_empty")]
   pub keybox_kind:  String,
   /// The rest of the record: the proxy it went through, the address it was
   /// made with, when, and whatever the tool has come to write since. Kept as
   /// it came, for [`crate::signups`] to tell what the accounts X suspends
   /// have in common. The importer leaves the credentials out.
   #[serde(flatten)]
   pub rest:         serde_json::Map<String, serde_json::Value>,
}

/// The key a phone enrolled with X and the `x-attest-token` it was last given.
///
/// With both, an account goes on as the phone it was before. With neither it
/// enrols a new key, which X sees as the app installed afresh.
#[derive(Clone, PartialEq, Eq)]
pub struct Attestation {
   /// PKCS#8, in base64.
   pub private_key: String,
   pub token:       String,
   /// In unix seconds. 0 once X has refused the token.
   pub expires_at:  i64,
}

impl std::fmt::Debug for Attestation {
   fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      f.debug_struct("Attestation")
         .field("expires_at", &self.expires_at)
         .finish_non_exhaustive()
   }
}

/// The phone of a [`Signup`], as the register tool wrote it down.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SignupDevice {
   pub user_agent:        String,
   pub client_uuid:       String,
   pub trusted_device_id: String,
   pub device_id:         String,
   pub model:             String,
   pub os_version_number: String,
   pub app:               SignupApp,
   /// The rest of the phone, which no header names. Kept as it came.
   #[serde(flatten)]
   pub rest:              serde_json::Map<String, serde_json::Value>,
}

/// The version of the app on a [`SignupDevice`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct SignupApp {
   pub version:      String,
   pub version_code: String,
   pub flavor:       String,
   pub api_version:  String,
   #[serde(flatten)]
   pub rest:         serde_json::Map<String, serde_json::Value>,
}

impl Signup {
   /// Whether onboarding's `SearchTimelineQuery` (`first_search`) returned
   /// real results without hitting the suspended-users gate. Such accounts
   /// already proved they can search seconds before import and can enter the
   /// search pool verified immediately without waiting on `search_check`.
   #[must_use]
   pub fn passed_first_search(&self) -> bool {
      let Some(ob) = self
         .rest
         .get("onboarding")
         .and_then(serde_json::Value::as_object)
      else {
         return false;
      };
      if ob
         .get("first_search_suspended")
         .and_then(serde_json::Value::as_bool)
         == Some(true)
      {
         return false;
      }
      ob.get("first_search_results")
         .and_then(serde_json::Value::as_u64)
         .is_some_and(|n| n > 0)
   }

   /// Preferred residential `(provider, session)` recorded at signup, if any.
   #[must_use]
   pub fn proxy_hint(&self) -> Option<(&str, &str)> {
      let proxy = self.rest.get("proxy")?.as_object()?;
      let provider = proxy.get("provider")?.as_str()?.trim();
      let session = proxy.get("session")?.as_str()?.trim();
      (!provider.is_empty() && !session.is_empty()).then_some((provider, session))
   }

   /// The `(version, build, version_code)` this account signed up under, read
   /// from `device.app` (falling back to the user-agent's `(<build>)` or
   /// `<versionCode>-r-01` when `app.build` was omitted).
   #[must_use]
   pub fn app_release(&self) -> Option<(String, String, String)> {
      let version = self.device.app.version.trim();
      let version_code = self.device.app.version_code.trim();
      if version.is_empty()
         || version_code.is_empty()
         || !version_code.bytes().all(|byte| byte.is_ascii_digit())
      {
         return None;
      }
      let from_ua = self
         .device
         .user_agent
         .split_once('(')
         .and_then(|(_, rest)| rest.split_once(')'))
         .map(|(inside, _)| inside.trim())
         .filter(|build| !build.is_empty());
      let build = self
         .device
         .app
         .rest
         .get("build")
         .and_then(serde_json::Value::as_str)
         .map(str::trim)
         .filter(|build| !build.is_empty())
         .or(from_ua)
         .map_or_else(|| format!("{version_code}-r-01"), str::to_owned);
      Some((version.to_owned(), build, version_code.to_owned()))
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
   /// Set for an account created as the Android app and imported with its phone.
   pub signup:       Option<Box<Signup>>,
}

impl SessionCredentials {
   /// Whether the search check can verify this account: one held as cookies,
   /// or one that signs its searches as the Android app it was created on.
   #[must_use]
   pub fn search_checked(&self) -> bool {
      self.kind == SessionKind::Cookie || self.signup.is_some()
   }

   /// Whether this account may make the call `api`. One created on a phone
   /// makes the app's own calls and no other: what the app has no query for
   /// would leave as a browser, signed with the phone's token. A bare
   /// operation name says nothing of which client asks, and passes.
   #[must_use]
   pub fn makes(&self, api: &str) -> bool {
      self.signup.is_none() || is_app_call(api) || !api.contains('/')
   }
}

/// Mutable rate-limit state, stored separately in the pool.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionLimits {
   pub limited:                  bool,
   pub limited_at:               i64,
   /// The credentials themselves were refused (HTTP 401 or code 326 lock),
   /// which no amount of waiting fixes. Persisted so a restart does not put
   /// locked or dead-token accounts back into rotation; only an explicit
   /// operator reinstate clears it.
   #[serde(default)]
   pub rejected:                 bool,
   /// The settings that hide posts are already off for this session: sensitive
   /// media is shown, and search hides neither sensitive posts nor posts from
   /// blocked and muted accounts. A start does not spend the same writes again.
   #[serde(default)]
   pub filters_cleared:          bool,
   /// X refused the settings write itself, as it does for a suspended account
   /// ("not permitted to access this feature"). Waiting does not fix that, so
   /// the account is not asked again before `filters_retry_at`.
   #[serde(default)]
   pub filters_failed:           bool,
   /// Unix seconds before which the write is not retried. Zero means the next
   /// pass may try. A refusal recorded before this was kept has no time, so it
   /// is retried instead of being trusted: the writer that recorded it minted
   /// transaction ids X refused, and that verdict said nothing about the
   /// account.
   #[serde(default)]
   pub filters_retry_at:         i64,
   pub apis:                     HashMap<String, RateLimit>,
   /// Operations X answers with an empty 404 from this account while another
   /// account gets a result, by operation name, with when that was seen.
   #[serde(default)]
   pub refused_ops:              HashMap<String, i64>,
   /// Operations this account has been seen getting results for, by
   /// operation name, with when.
   #[serde(default)]
   pub verified_ops:             HashMap<String, i64>,
   /// 429s on profile reads. Two means the account is done viewing profiles.
   #[serde(default)]
   pub profile_strikes:          u32,
   /// Kept out of profile pages. Search is tracked separately in `refused_ops`.
   #[serde(default)]
   pub profile_banned:           bool,
   /// Most recent ambiguous search 404. It warrants a rest, not a ban.
   #[serde(default)]
   pub search_404_at:            Option<i64>,
   /// Reserved for search. Set when the account has returned search results,
   /// or when it was imported as a search account. View calls never take it,
   /// so a search suspension cannot spread through profile traffic.
   #[serde(default)]
   pub search_only:              bool,
   /// Reserved for paid search-pass holders. Always paired with `search_only`:
   /// public searches never use this account, and view calls never take it.
   #[serde(default)]
   pub search_pass_only:         bool,
   /// Dedicated view-clean account reserved for active search-pass holders.
   /// Public visitors never use this account; search calls never take it.
   #[serde(default)]
   pub view_pass_only:           bool,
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
   pub suspended:                bool,
   /// That one view attempt also came back suspended, so this account is done:
   /// no search, no view, no settings write, ever. Persisted, because a restart
   /// that forgot it would put the account straight back into rotation and
   /// spend calls re-learning what is already known.
   ///
   /// This is the same verdict a dead `ct0` carries, reached from the account
   /// side: the credentials are kept, and re-importing the account is how it
   /// gets another chance.
   #[serde(default)]
   pub retired:                  bool,
   /// The `ct0` this account holds is no longer the one X accepts.
   ///
   /// Every call teapot makes is csrf-protected, so an account whose token has
   /// rotated cannot do any of the work the pool asks of it. It is not
   /// refreshed: that meant a full page load of x.com per rejection, which is
   /// where X's anti-bot check runs, and the traffic cost more accounts than
   /// the tokens were worth. The credentials are kept so the account can be
   /// re-imported with a fresh token later.
   #[serde(default)]
   pub ct0_dead:                 bool,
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
   pub resting:                  HashMap<String, Rest>,
   /// Unix timestamp (seconds) of the last time the pool moved this account
   /// to another pool because X kept refusing it where it was. Zero when it
   /// never has. An account is not moved again until it has stayed
   /// [`RefusedAccountsConfig::min_stay_hours`], so one X refuses everywhere
   /// is not passed back and forth.
   #[serde(default, skip_serializing_if = "is_zero_i64")]
   pub moved_at:                 i64,
   /// Unix timestamp (seconds) of this account's first `SearchTimeline` send,
   /// used to compute whole-UTC-day warm-up age.
   #[serde(default, skip_serializing_if = "is_zero_i64")]
   pub search_first_used:        i64,
   /// UTC day (`unix_timestamp / 86_400`) for `search_day_count`.
   #[serde(default, skip_serializing_if = "is_zero_i64")]
   pub search_day:               i64,
   /// `SearchTimeline` calls made by this account on `search_day`.
   #[serde(default, skip_serializing_if = "is_zero_u32")]
   pub search_day_count:         u32,
   /// Cumulative `SearchTimeline` sends made by this account across restarts.
   /// Used to taper accounts off residential proxies onto SOCKS5 once they
   /// finish `taperAfterSearches` searches.
   #[serde(default, skip_serializing_if = "is_zero_u64")]
   pub search_total_count:       u64,
   /// Unix timestamp (seconds) before which this account is paced between
   /// `SearchTimeline` calls.
   #[serde(default, skip_serializing_if = "is_zero_i64")]
   pub search_next_at:           i64,
   /// This account's turn in the search rotation: the stamp it was given
   /// with its last `SearchTimeline` call, which is higher than every stamp
   /// the pool gave out before it. A search goes to the account whose stamp
   /// is the lowest, so an account is handed its next search only after
   /// every other account that can take one has been handed one since. Zero
   /// for an account that has never searched, which goes first.
   ///
   /// Persisted, because a restart that forgot it would start the rotation
   /// over, and hand a search to the accounts that had just had one.
   #[serde(default, skip_serializing_if = "is_zero_u64")]
   pub search_turn:              u64,
   /// Unix timestamp (seconds) of this account's first paced view-clean send,
   /// used to compute whole-UTC-day warm-up age.
   #[serde(default, skip_serializing_if = "is_zero_i64")]
   pub view_first_used:          i64,
   /// UTC day (`unix_timestamp / 86_400`) for `view_day_count`.
   #[serde(default, skip_serializing_if = "is_zero_i64")]
   pub view_day:                 i64,
   /// Paced view-clean calls made by this account on `view_day`.
   #[serde(default, skip_serializing_if = "is_zero_u32")]
   pub view_day_count:           u32,
   /// Unix timestamp (seconds) before which this account is paced between
   /// view-clean calls.
   #[serde(default, skip_serializing_if = "is_zero_i64")]
   pub view_next_at:             i64,
}

/// One endpoint an account sits out: after a bare 429, or after a search
/// that failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rest {
   pub until:      i64,
   /// Refusals in a row before this one: X has answered the account nothing
   /// for this query since the first of them.
   pub relapses:   u32,
   /// X refused nothing here: the account sits the query out after a search
   /// that failed for another reason, a timeout or an error on X's side. A
   /// refusal that follows is the first, not one more.
   #[serde(skip_serializing_if = "std::ops::Not::not")]
   pub no_refusal: bool,
}

impl Rest {
   /// Whether this rest is kept at `now`: it is still running, or ended
   /// less than [`REFUSAL_MEMORY_SECS`] ago.
   const fn remembered_at(&self, now: i64) -> bool {
      self.until.saturating_add(REFUSAL_MEMORY_SECS) > now
   }

   /// Refusals in a row that a refusal at `now` adds one to: none after a
   /// rest X refused nothing for, or one too long ago.
   const fn refusals_at(&self, now: i64) -> u32 {
      if self.no_refusal || !self.remembered_at(now) {
         0
      } else {
         self.relapses.saturating_add(1)
      }
   }
}

/// What a bare 429 came to: how long the account sits the query out, and how
/// many times in a row X has now refused it that query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
   pub secs:     i64,
   /// This refusal included: 1 for the first.
   pub in_a_row: u32,
   /// Whether this refusal began a rest. A call that was already on its way
   /// when the account was refused comes back refused too, and is the same
   /// refusal, not one more.
   pub counted:  bool,
}

/// How long an account first sits out a call X refused it with a bare 429.
/// Half of those refusals cleared within 36 s and nine in ten within 150 s;
/// sitting every account out the whole 15-minute window took 1,130 accounts
/// off profile lookups.
const BARE_429_REST_SECS: i64 = 120;

/// The longest rest when nobody has set one: X's own window. Reached only by
/// an account X refuses again each time it comes back: with a flat two
/// minutes, three refusals in four were the account's first call after its
/// rest, about 1,000 wasted calls and visitor retries a minute.
///
/// The pool rests an account up to [`RefusedAccountsConfig::max_rest_mins`]
/// instead. With this as the longest, on 2026-12-16, 1,173 suspended accounts
/// that X refused `UserResultByIdQuery` every time they came back drew 99% of
/// that query's bare 429s, about 28 each in five hours.
const BARE_429_REST_MAX_SECS: i64 = 15 * 60;

/// How long a refusal is remembered after its rest ended. One that follows
/// within this, with no answer from X for that query in between, is one more
/// in a row, and the next rest is twice as long.
///
/// It used to be five minutes, which stood in for "with no answer in
/// between" while nothing recorded an answer: an account on a busy query is
/// asked again within seconds of coming back. An answer now ends the count
/// itself ([`SessionLimits::end_refusals`]), so the time only bounds how
/// long a count is kept for a query nobody asks the account for.
const REFUSAL_MEMORY_SECS: i64 = 24 * 60 * 60;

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

/// `SearchTimeline` from `sWZ1gDRWJeyq091NSuyu8A/SearchTimeline`, so a mark
/// outlives a change of query id.
pub(crate) fn operation_name(api: &str) -> &str {
   let path = api.trim_end_matches('/');
   // The stream endpoint is keyed by its path prefix, not the media key.
   // Keep it distinct from unrelated REST operations named `status`.
   if path.ends_with("/live_video_stream/status") {
      return "LiveVideoStreamStatus";
   }
   path
      .rsplit('/')
      .next()
      .filter(|name| !name.is_empty())
      .unwrap_or("rest")
}

/// In front of an endpoint, the key of its `POST`.
///
/// X counts a query's `GET` and its `POST` against separate 15-minute
/// windows, so the two are kept apart: the endpoint as it is for the `GET`,
/// and with this in front for the `POST`. The prefix is dropped before the
/// path goes on the wire, and [`operation_name`] reads the same name with it
/// or without.
pub(crate) const POST_PREFIX: &str = "post:";

/// In front of an endpoint, the key of the query X's Android app sends for the
/// same thing (`api::android`).
///
/// The app's queries are its own and X counts each against a window of its
/// own, so they are kept apart from the web client's `GET` and `POST` as those
/// two are from each other. The endpoint is the app's query id with the web
/// client's name for the call, so that [`operation_name`] reads one name
/// however a call is sent.
pub(crate) const ANDROID_PREFIX: &str = "android:";

/// Whether a call made under `api` goes out as X's Android app.
pub(crate) fn is_app_call(api: &str) -> bool {
   api.starts_with(ANDROID_PREFIX)
}

/// Whether X refuses a suspended account the call made under `api`.
///
/// That is known of the web client's calls by name
/// ([`is_closed_to_suspended`]). The app's are open: on 2026-12-22 a suspended
/// account was answered every one of them, with the posts a working account was
/// given.
pub(crate) fn closed_to_suspended(api: &str) -> bool {
   !is_app_call(api) && is_closed_to_suspended(operation_name(api))
}

/// Whether a 429 to the call made under `api` is held against the account's
/// profile reads ([`is_profile_op`]), which a second one takes it off for
/// good. The app's windows are a tenth the size of the web client's and are
/// run out sooner, which says nothing of the account.
pub(crate) fn is_profile_call(api: &str) -> bool {
   !is_app_call(api) && is_profile_op(operation_name(api))
}

/// What stands in front of a key's endpoint: [`POST_PREFIX`],
/// [`ANDROID_PREFIX`], or nothing for a `GET`.
fn key_prefix(key: &str) -> &'static str {
   [POST_PREFIX, ANDROID_PREFIX]
      .into_iter()
      .find(|prefix| key.starts_with(prefix))
      .unwrap_or("")
}

/// What the one window X keeps for every call it has given none of its own
/// is recorded under. It is 187 calls per account, and any such call spends
/// it for all of them. Never a call's own key: only where a window is kept.
pub(crate) const SHARED_WINDOW_KEY: &str = "shared/SharedWindow";

/// Queries whose `POST` X counts against a window of its own, the size of
/// their `GET` window. The `POST` of every other query draws on the window
/// kept under [`SHARED_WINDOW_KEY`].
///
/// Read from X's answers on 2026-12-15. `api::methods` lists the sizes, and
/// a test there holds the two lists together.
pub(crate) fn has_own_post_window(name: &str) -> bool {
   matches!(
      name,
      "SearchTimeline"
         | "UserByScreenName"
         | "AboutAccountQuery"
         | "UserOriginalsTimeline"
         | "UserWithProfileTweetsAndRepliesQueryV2"
         | "UserRepliesTimeline"
         | "Following"
         | "Followers"
         | "TweetDetail"
         | "TweetResultsByRestIds"
         | "ListLatestTweetsTimeline"
         | "GenericTimelineById"
   )
}

/// Calls that are no GraphQL query and that X counts in the shared window
/// all the same, by the key each is made under: translating a post, a `GET`,
/// and the search-safety write of the filter sync, a `POST`.
///
/// Read from the windows the pool had on record on 2026-12-15. A window
/// resets 15 minutes after the call that opened it, so two windows share a
/// reset second only by chance. On every one of the 161 accounts that had a
/// translation window and a shared `POST` window open, the two reset in the
/// same second, and none of the 71 windows those accounts had open for
/// calls with a window of their own did. The search-safety write was on
/// record at 186 of 187 on 24 accounts whose search `POST`, which X still
/// counted in the shared window then, read 185 with the same reset.
fn draws_on_shared_window(api: &str) -> bool {
   matches!(api, "strato/translateTweet" | "search/searchSafety")
}

/// The key `api`'s 15-minute window is recorded under.
///
/// The call's own key, except for a call that draws on the shared window:
/// the `POST` of a query that has no window of its own, and the two calls
/// named in [`draws_on_shared_window`]. Those are all kept under
/// [`SHARED_WINDOW_KEY`], so that an account which spent it on one of them
/// is known to have none left for the others, without asking X once per
/// call to find out.
pub(crate) fn window_key(api: &str) -> &str {
   let shared = api.strip_prefix(POST_PREFIX).map_or_else(
      || draws_on_shared_window(api),
      |endpoint| !has_own_post_window(operation_name(endpoint)),
   );
   if shared { SHARED_WINDOW_KEY } else { api }
}

/// The key the rest after a bare 429 is kept under: the query's endpoint,
/// whichever verb the refused call went out as.
///
/// X counts the two verbs against separate windows and refuses them
/// together. A bare 429 is X refusing the account the query for a while, and
/// it refuses the other verb the same. Kept per verb, on 2026-12-15, with
/// every query sent both ways, the rest left the refused account first in
/// line for the other verb: within ten seconds of a bare 429 on one verb of
/// `UserResultByIdQuery` the same account drew one on the other 384 times in
/// 1,039, and of the accounts sitting out one verb of `TweetDetail` that
/// were tried on the other, 14 were refused and none was answered.
///
/// The search query's two keys are rested apart, as its own handling of a
/// failed search rests both where it means to.
fn rest_key(api: &str) -> &str {
   match api.strip_prefix(POST_PREFIX) {
      Some(endpoint) if operation_name(endpoint) != "SearchTimeline" => endpoint,
      _ => api,
   }
}

/// The key a session of `kind` spends for a call made under `api`.
///
/// Only a cookie session posts. An OAuth session signs its query string, so
/// a call handed to one leaves as a `GET` whatever key it was asked for
/// under, and is counted against the `GET` window X counts it against.
pub(crate) fn key_for(api: &str, kind: SessionKind) -> &str {
   match kind {
      SessionKind::Cookie => api,
      SessionKind::OAuth => api.strip_prefix(POST_PREFIX).unwrap_or(api),
   }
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
         | "UserLiveTimeline"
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

/// Profile, timeline, and post calls that X refuses suspended accounts with
/// 403 code 64 (Waves 1 & 2 on 2026-12-10), while still letting those accounts
/// read `UserResultByIdQuery`, `ProfileSpotlightsQuery`, `MediaTimelineV2`,
/// `UserRepostsTimeline`, `UserHighlightsTweets`, `UserArticlesTweets`, and
/// `Retweeters`.
pub(crate) fn is_suspended_closed_profile_op(name: &str) -> bool {
   matches!(
      name,
      "UserByScreenName"
         | "UserTweets"
         | "UserTweetsAndReplies"
         | "UserWithProfileTweetsAndRepliesQueryV2"
         | "UserOriginalsTimeline"
         | "UserRepliesTimeline"
         | "UserMedia"
         | "UserLiveTimeline"
         | "TweetDetail"
         | "TweetResultsByRestIds"
         | "Following"
         | "Followers"
         | "GenericTimelineById"
   )
}

/// The degraded search fallback: X's global community post search.
///
/// The mirror of [`is_closed_to_suspended`]. These are asked of suspended
/// accounts only, so no caller can spend a working account on them or put one
/// at risk, whatever filter it leases with.
pub(crate) fn is_suspended_only(name: &str) -> bool {
   matches!(
      name,
      "GlobalCommunitiesPostSearchTimeline"
         | "GlobalCommunitiesLatestPostSearchTimeline"
         | "ListSearch"
         | "PeopleSearch"
   )
}

/// Keep suspended accounts off both playback lookups, just as we do for
/// the profile's Livestreams tab.
pub(crate) fn is_closed_to_suspended(name: &str) -> bool {
   is_community_op(name)
      || is_list_op(name)
      || is_suspended_closed_profile_op(name)
      || matches!(name, "BroadcastQuery" | "LiveVideoStreamStatus")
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
         window_key(api),
         op_name,
         op_name == "SearchTimeline",
         is_self_service(op_name),
         is_profile_call(api),
         closed_to_suspended(api),
         now,
      )
   }

   /// Same as [`Self::headroom_at`], reusing pre-classified flags for `op_name`
   /// across a full pool scan. `window` is [`window_key`] of `api`, worked out
   /// once with them: a rest is kept under the call's own key, and its window
   /// under that one.
   #[expect(
      clippy::too_many_arguments,
      reason = "the flags are worked out once for a scan of the pool and passed as they are"
   )]
   pub(crate) fn headroom_at_classified(
      &self,
      api: &str,
      window: &str,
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
      let Some(rate) = self.apis.get(window) else {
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

   /// The 15-minute window X last reported for `api`, if any was: the one
   /// kept under [`window_key`], which a `POST` may share with other queries.
   #[must_use]
   pub(crate) fn window(&self, api: &str) -> Option<&RateLimit> {
      self.apis.get(window_key(api))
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
      if let Some(limit) = self.window(api) {
         if limit.remaining == 0 && limit.reset > now {
            return true;
         }
      }
      false
   }

   /// Sit this account out of `api`, leaving its recorded window as X last
   /// reported it. [`BARE_429_REST_SECS`] at first, twice as long for each
   /// refusal in a row, up to X's own window. Returns the rest in seconds.
   pub fn rest(&mut self, api: &str) -> i64 {
      self.rest_up_to(api, BARE_429_REST_MAX_SECS).secs
   }

   /// [`Self::rest`] where the longest rest is the caller's to say, and with
   /// what the refusal came to: the pool rests an account X keeps refusing
   /// for longer than X's window, and moves it once it has been refused
   /// often enough in a row.
   pub(crate) fn rest_up_to(&mut self, api: &str, max_secs: i64) -> Refusal {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self.refuse_at(api, now, max_secs)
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
      // A rest begun here is not X refusing the account, and is marked so:
      // it does not count towards the refusals in a row. One that only
      // lengthens a refusal's rest leaves the refusal what it is.
      let entry = self
         .resting
         .entry(rest_key(api).to_owned())
         .or_insert(Rest {
            until:      0,
            relapses:   0,
            no_refusal: true,
         });
      if until > entry.until {
         entry.until = until;
      }
   }

   /// [`Self::rest`] by the caller's clock, up to X's own window.
   #[cfg(test)]
   fn rest_at(&mut self, api: &str, now: i64) -> i64 {
      self.refuse_at(api, now, BARE_429_REST_MAX_SECS).secs
   }

   /// X refused this account `api` with a bare 429 at `now`.
   ///
   /// The first refusal rests it [`BARE_429_REST_SECS`]. Each one after it
   /// in a row, with no answer from X for that query in between
   /// ([`Self::end_refusals`]), rests it twice as long as the last, up to
   /// `max_secs`.
   ///
   /// A refusal that arrives while the account is already sitting the query
   /// out is not one more: an account takes several calls at once, and the
   /// ones on their way when X refused the first come back refused with it.
   /// Counted, each of those doubled the rest again, and two refusals read
   /// as four.
   pub(crate) fn refuse_at(&mut self, api: &str, now: i64, max_secs: i64) -> Refusal {
      let key = rest_key(api);
      let last = self.resting.get(key).copied();
      if let Some(last) = last
         && last.until > now
         && !last.no_refusal
      {
         return Refusal {
            secs:     last.until - now,
            in_a_row: last.relapses.saturating_add(1),
            counted:  false,
         };
      }
      let relapses = last.map_or(0, |last| last.refusals_at(now));
      let secs = BARE_429_REST_SECS
         .saturating_mul(1 << relapses.min(10))
         .min(max_secs.max(BARE_429_REST_SECS));
      // A rest that was running for another reason is not cut short.
      let until = last.map_or(0, |last| last.until).max(now + secs);
      self.forget_lapsed_rests(now);
      self.resting.insert(key.to_owned(), Rest {
         until,
         relapses,
         no_refusal: false,
      });
      Refusal {
         secs:     until - now,
         in_a_row: relapses.saturating_add(1),
         counted:  true,
      }
   }

   /// End the rest this account sits `api` out with no later than `secs`
   /// from now, leaving its count of refusals as it is. For a refusal that
   /// turned out to be X refusing the query to most accounts, not to this
   /// one.
   pub(crate) fn rest_no_longer(&mut self, api: &str, secs: i64) {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self.rest_no_longer_at(api, secs, now);
   }

   pub(crate) fn rest_no_longer_at(&mut self, api: &str, secs: i64, now: i64) {
      if let Some(rest) = self.resting.get_mut(rest_key(api)) {
         rest.until = rest.until.min(now.saturating_add(secs));
      }
   }

   /// X answered this account `api`: whatever it refused it before, it is
   /// not refusing it now, and the count of refusals in a row is over.
   ///
   /// Not while the account still sits a refusal out: an answer then is to
   /// a call that was on its way before X refused the account, and the rest
   /// stands. Returns whether a count was ended.
   pub(crate) fn end_refusals(&mut self, api: &str, now: i64) -> bool {
      if !self.has_refusals_to_end(api, now) {
         return false;
      }
      self.resting.remove(rest_key(api));
      true
   }

   /// Whether [`Self::end_refusals`] would end a count, for a caller that
   /// holds the limits only to read.
   pub(crate) fn has_refusals_to_end(&self, api: &str, now: i64) -> bool {
      !self.resting.is_empty()
         && self
            .resting
            .get(rest_key(api))
            .is_some_and(|rest| rest.until <= now)
   }

   /// The most refusals in a row X is holding against this account at
   /// `now`, over the search it sits out (`search`) or over every other
   /// query it does. `None` when it sits none of them out after a refusal.
   pub(crate) fn most_refused_at(&self, now: i64, search: bool) -> Option<u32> {
      self
         .resting
         .iter()
         .filter(|(key, rest)| {
            rest.until > now
               && !rest.no_refusal
               && (operation_name(key) == "SearchTimeline") == search
         })
         .map(|(_, rest)| rest.relapses.saturating_add(1))
         .max()
   }

   /// Whether this account sits `api` out at `now` because X refused it the
   /// query, and not for another reason.
   pub(crate) fn refused_at(&self, api: &str, now: i64) -> bool {
      !self.resting.is_empty()
         && self
            .resting
            .get(rest_key(api))
            .is_some_and(|rest| rest.until > now && !rest.no_refusal)
   }

   /// Drop what this account sits out of search (`search`), or of every
   /// other query. An account moved to the other kind of work begins it
   /// with nothing held against it there; what it was refused where it came
   /// from is kept.
   pub(crate) fn forget_rests_for(&mut self, search: bool) {
      self
         .resting
         .retain(|key, _| (operation_name(key) == "SearchTimeline") != search);
   }

   /// Drop the rests that are over and too long ago for the next refusal to
   /// count as one more in a row. A start does this to what it reads back,
   /// so a row saved days ago does not carry its rests forward.
   pub(crate) fn forget_lapsed_rests(&mut self, now: i64) {
      self.resting.retain(|_, rest| rest.remembered_at(now));
   }

   /// Put every rest under the key rests are kept under ([`rest_key`]). A
   /// start does this to what it reads back: for an afternoon a build kept a
   /// query's rest once per verb, and what it wrote for the `POST` is the
   /// query's rest, the longer of the two and with the more refusals in a
   /// row.
   pub(crate) fn fold_rests(&mut self) {
      let moved: Vec<String> = self
         .resting
         .keys()
         .filter(|key| rest_key(key) != key.as_str())
         .cloned()
         .collect();
      for key in moved {
         if let Some(rest) = self.resting.remove(&key) {
            let kept = self
               .resting
               .entry(rest_key(&key).to_owned())
               .or_insert(rest);
            kept.until = kept.until.max(rest.until);
            kept.relapses = kept.relapses.max(rest.relapses);
            kept.no_refusal &= rest.no_refusal;
         }
      }
   }

   /// Bring what is kept under a query's former id to the key it has now:
   /// `current`, with a [`key_prefix`] in front or without. A start does this
   /// to what it reads back, for a query whose window is its own.
   ///
   /// A window and a rest are kept under the query's endpoint, id and all
   /// ([`window_key`], [`rest_key`]), and the compiled id changes when it is
   /// taken from a newer recording. Left under the old key, neither is found
   /// again: an account whose window is spent, or which is sitting the query
   /// out, looks fresh at the next start and is sent the call. On 2026-12-18
   /// the limits table still held windows for 688 accounts under a search id
   /// two ids old.
   ///
   /// Of two windows for the one key the one that resets later stands, and
   /// two rests are folded as [`Self::fold_rests`] folds them.
   pub(crate) fn follow_query_id(&mut self, current: &str) {
      let prefix = key_prefix(current);
      let name = operation_name(current);
      let former =
         |key: &String| key != current && key_prefix(key) == prefix && operation_name(key) == name;
      if window_key(current) == current {
         let moved: Vec<String> = self
            .apis
            .keys()
            .filter(|key| former(key))
            .cloned()
            .collect();
         for key in moved {
            let Some(window) = self.apis.remove(&key) else {
               continue;
            };
            match self.apis.get_mut(current) {
               Some(kept) if kept.reset >= window.reset => {},
               Some(kept) => *kept = window,
               None => {
                  self.apis.insert(current.to_owned(), window);
               },
            }
         }
      }
      if rest_key(current) == current {
         let moved: Vec<String> = self
            .resting
            .keys()
            .filter(|key| former(key))
            .cloned()
            .collect();
         for key in moved {
            if let Some(rest) = self.resting.remove(&key) {
               let kept = self.resting.entry(current.to_owned()).or_insert(rest);
               kept.until = kept.until.max(rest.until);
               kept.relapses = kept.relapses.max(rest.relapses);
               kept.no_refusal &= rest.no_refusal;
            }
         }
      }
   }

   pub(crate) fn resting_at(&self, api: &str, now: i64) -> bool {
      !self.resting.is_empty()
         && self
            .resting
            .get(rest_key(api))
            .is_some_and(|rest| rest.until > now)
   }

   /// Whether X refuses this account `api`. A confirmed suspension is
   /// permanent; every other refusal, search included, expires. A search-only
   /// account refuses every call that is not search — and not about itself —
   /// so view traffic cannot burn it.
   #[must_use]
   pub fn refuses(&self, api: &str) -> bool {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self.refuses_call_at(api, now)
   }

   /// [`Self::refuses`] by the caller's clock. It goes by the key and not the
   /// name alone: the same thing asked for as X's Android app is not refused
   /// where the web client's call would be.
   fn refuses_call_at(&self, api: &str, now: i64) -> bool {
      let name = operation_name(api);
      self.refuses_at_classified(
         name,
         name == "SearchTimeline",
         is_self_service(name),
         is_profile_call(api),
         closed_to_suspended(api),
         now,
      )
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
      // And the reverse: the degraded search fallback is reserved for
      // suspended accounts. A working account is never leased for it.
      if !self.suspended && is_suspended_only(name) {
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
      self.view_pass_only = false;
   }

   /// Keep this clean view account for paid search-pass holders alone.
   pub fn reserve_for_view_pass(&mut self) {
      self.search_only = false;
      self.search_pass_only = false;
      self.view_pass_only = true;
   }

   /// Spend one local call against `api` when its window is known.
   ///
   /// The decrement happens before the request is handed out, so the next
   /// acquire sees the account as exhausted instead of piling onto it.
   #[cfg(test)]
   pub(crate) fn try_spend(&mut self, api: &str) -> Spend {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      self.try_spend_with_pacing(
         api,
         &SearchPacingConfig::disabled(),
         &ViewPacingConfig::disabled(),
         0,
         now,
      )
   }

   /// Same as [`Self::try_spend`], enforcing per-account `SearchTimeline` and
   /// view-clean inter-request pacing, UTC daily caps, and warm-up atomically
   /// on claim. A search that is spent takes `search_turn` in the rotation
   /// ([`Self::search_turn`]); no other call reads it.
   pub(crate) fn try_spend_with_pacing(
      &mut self,
      api: &str,
      search_pacing: &SearchPacingConfig,
      view_pacing: &ViewPacingConfig,
      search_turn: u64,
      now: i64,
   ) -> Spend {
      let op_name = operation_name(api);
      let is_search = op_name == "SearchTimeline";
      let is_view_clean = !is_search && !is_self_service(op_name) && closed_to_suspended(api);
      if self.rejected || self.is_globally_limited_at(now) || self.refuses_call_at(api, now) {
         return Spend::Denied;
      }
      if self.resting_at(api, now) {
         return Spend::Denied;
      }
      if is_search && self.search_paced_at(now, search_pacing) {
         return Spend::Denied;
      }
      if is_view_clean && self.view_paced_at(now, view_pacing) {
         return Spend::Denied;
      }
      // A `POST` on the shared window spends the calls of every query on it.
      let outcome = match self.apis.get_mut(window_key(api)) {
         None => Spend::Unmetered,
         Some(rate) if rate.reset <= now => Spend::Unmetered,
         Some(rate) if rate.remaining <= 0 => Spend::Denied,
         Some(rate) => {
            rate.remaining -= 1;
            Spend::Metered
         },
      };
      if outcome != Spend::Denied {
         if is_search {
            self.record_search_send_at(now, search_turn, search_pacing);
         } else if is_view_clean {
            self.record_view_send_at(now, view_pacing);
         }
      }
      outcome
   }

   /// Paced view-clean sends recorded for this account on `now`'s UTC day.
   #[must_use]
   pub(crate) const fn view_day_count_at(&self, now: i64) -> u32 {
      if self.view_day == now.div_euclid(86_400) {
         self.view_day_count
      } else {
         0
      }
   }

   /// True when this account has reached its effective UTC daily view-clean cap.
   #[must_use]
   pub(crate) fn view_daily_capped_at(&self, now: i64, pacing: &ViewPacingConfig) -> bool {
      pacing
         .effective_daily_cap(self.view_first_used, now)
         .is_some_and(|cap| self.view_day_count_at(now) >= cap)
   }

   /// True when this account is still waiting out its jittered inter-view-clean
   /// interval.
   #[must_use]
   pub(crate) const fn view_interval_waiting_at(&self, now: i64, pacing: &ViewPacingConfig) -> bool {
      pacing.enabled && pacing.min_interval_secs > 0 && self.view_next_at > now
   }

   /// True when either the inter-request interval or UTC daily cap holds this
   /// account back from taking a view-clean call right now.
   #[must_use]
   pub(crate) fn view_paced_at(&self, now: i64, pacing: &ViewPacingConfig) -> bool {
      pacing.enabled
         && (self.view_interval_waiting_at(now, pacing)
            || self.view_daily_capped_at(now, pacing))
   }

   /// Record one view-clean claim at `now`: initialize warm-up start, advance
   /// the UTC daily counter, and schedule the next jittered eligible timestamp.
   pub(crate) fn record_view_send_at(&mut self, now: i64, pacing: &ViewPacingConfig) {
      if self.view_first_used == 0 {
         self.view_first_used = now;
      }
      let today = now.div_euclid(86_400);
      if self.view_day != today {
         self.view_day = today;
         self.view_day_count = 0;
      }
      self.view_day_count = self.view_day_count.saturating_add(1);
      if pacing.enabled && pacing.min_interval_secs > 0 {
         let wait = pacing.jittered_interval_secs(self.view_first_used, now);
         self.view_next_at = now.saturating_add(wait);
      }
   }

   /// Seed `search_first_used` from an existing `SearchTimeline` verification
   /// timestamp so mature search accounts restored from storage keep their real
   /// warm-up age instead of restarting at day 0.
   pub(crate) fn seed_search_first_used(&mut self) {
      if self.search_first_used == 0
         && let Some(&verified_at) = self.verified_ops.get("SearchTimeline")
         && verified_at > 0
      {
         self.search_first_used = verified_at;
      }
   }

   /// `SearchTimeline` sends recorded for this account on `now`'s UTC day.
   #[must_use]
   pub(crate) const fn search_day_count_at(&self, now: i64) -> u32 {
      if self.search_day == now.div_euclid(86_400) {
         self.search_day_count
      } else {
         0
      }
   }

   /// True when this account has reached its effective UTC daily search cap.
   #[must_use]
   pub(crate) fn search_daily_capped_at(&self, now: i64, pacing: &SearchPacingConfig) -> bool {
      pacing
         .effective_daily_cap(self.search_first_used, now)
         .is_some_and(|cap| self.search_day_count_at(now) >= cap)
   }

   /// True when this account is still waiting out its jittered inter-search
   /// interval.
   #[must_use]
   pub(crate) const fn search_interval_waiting_at(
      &self,
      now: i64,
      pacing: &SearchPacingConfig,
   ) -> bool {
      pacing.enabled && pacing.min_interval_secs > 0 && self.search_next_at > now
   }

   /// True when either the inter-request interval or UTC daily cap holds this
   /// account back from taking a `SearchTimeline` call right now.
   #[must_use]
   pub(crate) fn search_paced_at(&self, now: i64, pacing: &SearchPacingConfig) -> bool {
      pacing.enabled
         && (self.search_interval_waiting_at(now, pacing)
            || self.search_daily_capped_at(now, pacing))
   }

   /// Record one `SearchTimeline` claim at `now`: take `turn` in the search
   /// rotation, initialize warm-up start, advance the UTC daily counter, and
   /// schedule the next jittered eligible timestamp.
   pub(crate) fn record_search_send_at(
      &mut self,
      now: i64,
      turn: u64,
      pacing: &SearchPacingConfig,
   ) {
      self.search_turn = turn;
      if self.search_first_used == 0 {
         self.search_first_used = now;
      }
      let today = now.div_euclid(86_400);
      if self.search_day != today {
         self.search_day = today;
         self.search_day_count = 0;
      }
      self.search_day_count = self.search_day_count.saturating_add(1);
      self.search_total_count = self.search_total_count.saturating_add(1);
      if pacing.enabled && pacing.min_interval_secs > 0 {
         let wait = pacing.jittered_interval_secs(self.search_first_used, now);
         self.search_next_at = now.saturating_add(wait);
      }
   }

   /// Give back a local spend when the call never reached X's quota.
   pub(crate) fn refund_spend(&mut self, api: &str) {
      if operation_name(api) == "SearchTimeline" {
         self.search_total_count = self.search_total_count.saturating_sub(1);
      }
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let Some(rate) = self.apis.get_mut(window_key(api)) else {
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

   /// Record the window X reported for `api`, under [`window_key`]: what a
   /// `POST` on the shared window reports is that window, whichever query it
   /// was, and is the window of every other query on it.
   pub fn update_limit(&mut self, api: &str, limit: i32, remaining: i32, reset: i64) {
      self.apis.insert(window_key(api).to_owned(), RateLimit {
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
      let limit = self.window(api).map_or(0, |rate| rate.limit);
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
      if is_profile_call(api) {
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
   /// The phone the account was created on, where it was imported with one.
   #[serde(skip_serializing_if = "Option::is_none")]
   pub signup:       Option<Box<Signup>>,
   /// The key and token that phone came with, on their way to a table of their
   /// own. They are never part of the account's record.
   #[serde(skip)]
   pub attestation:  Option<Box<Attestation>>,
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
            signup:       self.signup,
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
            view_pass_only:           pool == AccountPool::ViewPass,
            search_banned:            false,
            demoted_from_search:      demoted_from.is_search() && !pool.is_search(),
            demoted_from_search_pass: demoted_from == AccountPool::SearchPass && !pool.is_search(),
            suspended:                false,
            retired:                  false,
            ct0_dead:                 false,
            resting:                  HashMap::new(),
            moved_at:                 0,
            search_first_used:        0,
            search_day:               0,
            search_day_count:         0,
            search_total_count:       0,
            search_next_at:           0,
            search_turn:              0,
            view_first_used:          0,
            view_day:                 0,
            view_day_count:           0,
            view_next_at:             0,
         },
      )
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn signup_app_release_reads_build_or_falls_back_to_user_agent() {
      let mut signup = Signup::default();
      signup.device.app.version = "12.54.3-prod.01".to_owned();
      signup.device.app.version_code = "312543001".to_owned();
      signup.device.app.rest.insert(
         "build".to_owned(),
         serde_json::Value::String("312543001-r-01".to_owned()),
      );
      assert_eq!(
         signup.app_release(),
         Some((
            "12.54.3-prod.01".to_owned(),
            "312543001-r-01".to_owned(),
            "312543001".to_owned(),
         ))
      );

      // Missing `app.build`: extracts `(build)` from `userAgent`.
      signup.device.app.rest.clear();
      signup.device.user_agent =
         "TwitterAndroid/12.54.4-prod.01 (312544002-r-02) Pixel+10/16 (Google;...)".to_owned();
      assert_eq!(
         signup.app_release(),
         Some((
            "12.54.3-prod.01".to_owned(),
            "312544002-r-02".to_owned(),
            "312543001".to_owned(),
         ))
      );
   }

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
         until: now + 121 + 240,
         relapses: 1,
         ..Rest::default()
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
   fn a_search_that_is_spent_takes_its_turn_and_the_turn_is_saved() {
      let search = "x/SearchTimeline";
      let now = 1_000_000;
      let (searches, views) = (SearchPacingConfig::disabled(), ViewPacingConfig::disabled());
      let mut limits = SessionLimits::default();

      // No other call takes a turn, and neither does a search that is not
      // handed out.
      assert_eq!(
         limits.try_spend_with_pacing("x/UserTweets", &searches, &views, 7, now),
         Spend::Unmetered
      );
      limits.rest_for_at(search, 60, now);
      assert_eq!(
         limits.try_spend_with_pacing(search, &searches, &views, 8, now),
         Spend::Denied
      );
      assert_eq!(limits.search_turn, 0);
      assert_eq!(
         limits.try_spend_with_pacing(search, &searches, &views, 9, now + 61),
         Spend::Unmetered
      );
      assert_eq!(limits.search_turn, 9);

      // The turn is in the row a restart reads back. A row saved before turns
      // were kept has none, which is the turn of an account that has never
      // searched, and an account that never has writes no key.
      let saved = serde_json::to_string(&limits).unwrap();
      assert!(saved.contains(r#""search_turn":9"#));
      let restored: SessionLimits = serde_json::from_str(&saved).unwrap();
      assert_eq!(restored.search_turn, 9);
      let legacy: SessionLimits = serde_json::from_str(r#"{"limited":false}"#).unwrap();
      assert_eq!(legacy.search_turn, 0);
      let unsearched = serde_json::to_string(&SessionLimits::default()).unwrap();
      assert!(!unsearched.contains("search_turn"));
   }

   #[test]
   fn a_rest_that_ended_long_ago_is_not_read_back() {
      let mut limits = SessionLimits::default();
      assert_eq!(limits.rest_at("x/UserTweets", 1_000_000), 120);
      limits.rest_for_at("x/SearchTimeline", 45, 1_000_300);

      // The first rest ended at 1_000_120, and a refusal this long after it
      // would start over. The second ended later and is still remembered.
      limits.forget_lapsed_rests(1_000_120 + REFUSAL_MEMORY_SECS);
      assert!(!limits.resting.contains_key("x/UserTweets"));
      assert!(limits.resting.contains_key("x/SearchTimeline"));
      assert!(!limits.resting_at("x/SearchTimeline", 1_000_120 + REFUSAL_MEMORY_SECS));
   }

   #[test]
   fn a_refusal_long_after_the_last_rest_starts_over() {
      let mut limits = SessionLimits::default();
      let api = "x/UserTweets";
      let now = 1_000_000;
      assert_eq!(limits.rest_at(api, now), 120);
      assert_eq!(limits.rest_at(api, now + 121), 240);
      let later = now + 121 + 240 + REFUSAL_MEMORY_SECS + 1;
      assert_eq!(limits.rest_at(api, later), 120);
   }

   /// "In a row" is by what X answered, not by the clock: a refusal hours
   /// after the last one is one more in a row while X has answered the
   /// account nothing for that query in between. A search account is asked
   /// once an hour, and by the clock it was never refused twice.
   #[test]
   fn refusals_are_in_a_row_until_x_answers() {
      let mut limits = SessionLimits::default();
      let api = "x/TweetDetail";
      let hour = 3_600;
      let now = 1_000_000;
      let first = limits.refuse_at(api, now, 900);
      assert_eq!((first.secs, first.in_a_row, first.counted), (120, 1, true));
      // Asked again an hour later, and refused again: the second in a row.
      let second = limits.refuse_at(api, now + hour, 900);
      assert_eq!((second.secs, second.in_a_row), (240, 2));
      let third = limits.refuse_at(api, now + 2 * hour, 900);
      assert_eq!((third.secs, third.in_a_row), (480, 3));

      // While it sits the refusal out, an answer is to a call that was on
      // its way before, and the rest stands.
      assert!(!limits.end_refusals(api, now + 2 * hour + 10));
      assert!(limits.resting_at(api, now + 2 * hour + 10));
      // Once it is back, an answer ends the count: the next refusal is the
      // first again.
      assert!(limits.has_refusals_to_end(api, now + 3 * hour));
      assert!(limits.end_refusals(api, now + 3 * hour));
      assert!(limits.resting.is_empty());
      assert!(!limits.end_refusals(api, now + 3 * hour));
      let again = limits.refuse_at(api, now + 4 * hour, 900);
      assert_eq!((again.secs, again.in_a_row), (120, 1));

      // An answer to the query's other verb ends it too, and an answer to
      // another query does not.
      assert!(!limits.end_refusals("x/Retweeters", now + 5 * hour));
      assert!(limits.end_refusals("post:x/TweetDetail", now + 5 * hour));
   }

   /// An account takes several calls at once. The ones on their way when X
   /// refuses the first come back refused with it, and are that refusal.
   #[test]
   fn a_refusal_while_already_resting_is_not_one_more() {
      let mut limits = SessionLimits::default();
      let api = "x/UserResultByIdQuery";
      let now = 1_000_000;
      assert!(limits.refuse_at(api, now, 900).counted);
      for later in [0, 1, 60, 119] {
         let same = limits.refuse_at(api, now + later, 900);
         assert_eq!(
            (same.secs, same.in_a_row, same.counted),
            (120 - later, 1, false),
            "{later}"
         );
      }
      assert_eq!(limits.resting[api], Rest {
         until: now + 120,
         ..Rest::default()
      });
      // The next one after the rest is the second.
      let next = limits.refuse_at(api, now + 120, 900);
      assert_eq!((next.secs, next.in_a_row, next.counted), (240, 2, true));
      // The most it is held to, over the queries of one kind of work.
      limits.refuse_at("x/Retweeters", now + 121, 900);
      limits.refuse_at("post:ph2f/SearchTimeline", now + 121, 900);
      assert_eq!(limits.most_refused_at(now + 121, false), Some(2));
      assert_eq!(limits.most_refused_at(now + 121, true), Some(1));
      assert_eq!(limits.most_refused_at(now + 241, true), None);
      assert_eq!(limits.most_refused_at(now + 120 + 240, false), None);

      // Moved to the views, it keeps what search refused it and begins the
      // views with nothing held against it; moved to search, the reverse.
      assert!(limits.refused_at(api, now + 121));
      assert!(!limits.refused_at(api, now + 120 + 240));
      let mut to_views = limits.clone();
      to_views.forget_rests_for(false);
      assert_eq!(to_views.resting.len(), 1);
      assert!(to_views.resting.contains_key("post:ph2f/SearchTimeline"));
      limits.forget_rests_for(true);
      assert_eq!(limits.resting.len(), 2);
      assert!(limits.resting.contains_key(api));
   }

   #[test]
   fn the_longest_rest_is_the_callers_to_say() {
      let ladder = |max_secs: i64| {
         let mut limits = SessionLimits::default();
         let mut now = 1_000_000;
         std::iter::repeat_with(|| {
            let refusal = limits.refuse_at("x/TweetDetail", now, max_secs);
            now += refusal.secs;
            refusal.secs
         })
         .take(9)
         .collect::<Vec<_>>()
      };
      // X's own window, as it was.
      assert_eq!(ladder(900), [120, 240, 480, 900, 900, 900, 900, 900, 900]);
      // Two hours.
      assert_eq!(ladder(7_200), [
         120, 240, 480, 960, 1_920, 3_840, 7_200, 7_200, 7_200
      ]);
      // A day is reached too, and less than the first rest is not a rest.
      assert_eq!(ladder(86_400)[8], 30_720);
      assert_eq!(ladder(86_400).len(), 9);
      assert_eq!(ladder(5)[0], 120);

      // A long rest is cut back to X's window when the refusal turns out
      // to be the query's and not the account's. The count stands.
      let mut limits = SessionLimits::default();
      let now = 1_000_000;
      for step in 0..5 {
         // Refused, and back from that rest a second later.
         let at = now - 10_000 + step * 10;
         limits.refuse_at("x/TweetDetail", at, 7_200);
         limits.resting.get_mut("x/TweetDetail").unwrap().until = at + 1;
      }
      let long = limits.refuse_at("x/TweetDetail", now, 7_200);
      assert_eq!((long.secs, long.in_a_row), (3_840, 6));
      limits.rest_no_longer_at("x/TweetDetail", RefusedAccountsConfig::X_WINDOW_SECS, now);
      assert!(limits.resting_at("x/TweetDetail", now + 899));
      assert!(!limits.resting_at("x/TweetDetail", now + 900));
      assert_eq!(limits.resting["x/TweetDetail"].relapses, 5);
      // A rest already shorter is left alone, and so is a query not rested.
      limits.rest_no_longer_at("x/TweetDetail", 5_000, now);
      limits.rest_no_longer_at("x/Retweeters", 900, now);
      assert!(!limits.resting_at("x/TweetDetail", now + 900));
      assert_eq!(limits.resting.len(), 1);
      let mut limits = SessionLimits::default();
      limits.resting.insert("x/TweetDetail".to_owned(), Rest {
         until: 999_000,
         relapses: 30,
         ..Rest::default()
      });
      assert_eq!(
         limits.refuse_at("x/TweetDetail", 1_000_000, 86_400).secs,
         86_400
      );
   }

   /// A search that failed for another reason rests the account too, under
   /// the same key. That is not X refusing the account, and the refusal
   /// that follows it is the first.
   #[test]
   fn a_rest_for_another_reason_is_not_a_refusal() {
      let api = "ph2f/SearchTimeline";
      let now = 1_000_000;
      let mut limits = SessionLimits::default();
      limits.rest_for_at(api, 45, now);
      assert!(limits.resting_at(api, now + 44));
      assert!(!limits.refused_at(api, now + 1));
      assert_eq!(limits.most_refused_at(now + 1, true), None);
      // Saved with its mark, so a restart does not read it as a refusal.
      let saved = serde_json::to_string(&limits).unwrap();
      assert!(saved.contains("no_refusal"), "{saved}");
      let mut limits: SessionLimits = serde_json::from_str(&saved).unwrap();

      // Refused once it is back: the first refusal.
      let first = limits.refuse_at(api, now + 60, 900);
      assert_eq!((first.secs, first.in_a_row, first.counted), (120, 1, true));
      assert!(
         !serde_json::to_string(&limits)
            .unwrap()
            .contains("no_refusal")
      );
      // A failed search after that lengthens the rest and leaves the count.
      limits.rest_for_at(api, 600, now + 100);
      assert!(limits.resting_at(api, now + 699));
      let second = limits.refuse_at(api, now + 700, 900);
      assert_eq!(
         (second.secs, second.in_a_row, second.counted),
         (240, 2, true)
      );

      // A refusal that arrives during a rest for another reason is counted,
      // and does not cut that rest short.
      let mut limits = SessionLimits::default();
      limits.rest_for_at(api, 600, now);
      let during = limits.refuse_at(api, now + 10, 900);
      assert_eq!(
         (during.secs, during.in_a_row, during.counted),
         (590, 1, true)
      );
      assert!(limits.resting_at(api, now + 599));
      let mut limits = SessionLimits::default();
      limits.rest_for_at(api, 45, now);
      let during = limits.refuse_at(api, now + 10, 900);
      assert_eq!(
         (during.secs, during.in_a_row, during.counted),
         (120, 1, true)
      );
      // And the calls that come back refused with it are that refusal.
      assert!(!limits.refuse_at(api, now + 11, 900).counted);
   }

   #[test]
   fn refused_account_settings_say_where_each_pool_goes() {
      let on = RefusedAccountsConfig::default();
      assert_eq!(on.max_rest_secs(), 2 * 3_600);
      assert!(on.move_enabled);
      on.check().unwrap();
      // Switched off nothing moves, whatever the pools say.
      let off = RefusedAccountsConfig {
         move_enabled: false,
         ..on
      };
      off.check().unwrap();
      for pool in [
         AccountPool::View,
         AccountPool::ViewPass,
         AccountPool::Search,
         AccountPool::SearchPass,
         AccountPool::Reserve,
         AccountPool::Selling,
         AccountPool::Sold,
      ] {
         assert_eq!(off.destination(pool), None, "{pool:?}");
      }
      assert!(!off.moves_at(100));

      assert_eq!(
         on.destination(AccountPool::View),
         Some(AccountPool::SearchPass)
      );
      assert_eq!(
         on.destination(AccountPool::SearchPass),
         Some(AccountPool::View)
      );
      assert_eq!(on.destination(AccountPool::Search), Some(AccountPool::View));
      // The view-pass, reserve, selling, and sold pools are left alone.
      assert_eq!(on.destination(AccountPool::ViewPass), None);
      assert_eq!(on.destination(AccountPool::Reserve), None);
      assert_eq!(on.destination(AccountPool::Selling), None);
      assert_eq!(on.destination(AccountPool::Sold), None);

      assert!(AccountPool::SearchPass.is_operational());
      assert!(!AccountPool::Reserve.is_operational());
      assert!(!AccountPool::Selling.is_operational());
      assert!(!AccountPool::SellingSuspended.is_operational());
      assert!(!AccountPool::Sold.is_operational());
      assert_eq!(AccountPool::parse("reserve"), Some(AccountPool::Reserve));
      assert_eq!(AccountPool::parse("for-sale"), Some(AccountPool::Selling));
      assert_eq!(AccountPool::parse("selling"), Some(AccountPool::Selling));
      assert_eq!(
         AccountPool::parse("selling-suspended"),
         Some(AccountPool::SellingSuspended)
      );
      assert_eq!(AccountPool::parse("sold"), None);
      assert_eq!(AccountPool::from_stored("sold"), AccountPool::Sold);
      assert!(!on.moves_at(5));
      assert!(on.moves_at(6));

      // Clean view accounts to the public search pool, search-pass staying.
      let public = RefusedAccountsConfig {
         view_clean_to: MoveTo::Search,
         search_pass_to: MoveTo::Off,
         ..on
      };
      public.check().unwrap();
      assert_eq!(
         public.destination(AccountPool::View),
         Some(AccountPool::Search)
      );
      assert_eq!(public.destination(AccountPool::SearchPass), None);

      // A pool is sent to the other kind of work or nowhere.
      for wrong in [
         RefusedAccountsConfig {
            view_clean_to: MoveTo::ViewClean,
            ..on
         },
         RefusedAccountsConfig {
            search_pass_to: MoveTo::Search,
            ..on
         },
         RefusedAccountsConfig {
            search_to: MoveTo::SearchPass,
            ..on
         },
         RefusedAccountsConfig {
            max_rest_mins: 14,
            ..on
         },
         RefusedAccountsConfig {
            max_rest_mins: 1_441,
            ..on
         },
         RefusedAccountsConfig {
            move_after: 1,
            ..on
         },
         RefusedAccountsConfig {
            min_stay_hours: 0,
            ..on
         },
         RefusedAccountsConfig {
            max_per_hour: 0,
            ..on
         },
      ] {
         assert!(wrong.check().is_err(), "{wrong:?}");
      }
      // A first refusal never moves an account, whatever a file says.
      let hasty = RefusedAccountsConfig {
         move_after: 0,
         ..on
      };
      assert!(!hasty.moves_at(1));
      assert!(hasty.moves_at(2));
      // What was in force before any of this: X's window, and no moves.
      let unchanged = RefusedAccountsConfig::unchanged();
      assert_eq!(unchanged.max_rest_secs(), 900);
      assert_eq!(unchanged.destination(AccountPool::View), None);

      // As the configuration file and the saved row spell it.
      let read: RefusedAccountsConfig = serde_json::from_value(serde_json::json!({
         "maxRestMins": 60,
         "moveEnabled": true,
         "moveAfter": 4,
         "viewCleanTo": "search",
         "searchPassTo": "off",
         "searchTo": "view-clean",
         "minStayHours": 6,
         "maxMovesPerHour": 10,
      }))
      .unwrap();
      assert_eq!(read, RefusedAccountsConfig {
         max_rest_mins:  60,
         move_enabled:   true,
         move_after:     4,
         view_clean_to:  MoveTo::Search,
         search_pass_to: MoveTo::Off,
         search_to:      MoveTo::ViewClean,
         min_stay_hours: 6,
         max_per_hour:   10,
      });
      assert_eq!(
         serde_json::from_value::<RefusedAccountsConfig>(serde_json::to_value(read).unwrap())
            .unwrap(),
         read
      );
      // Left out, a field is its default.
      let partial: RefusedAccountsConfig =
         serde_json::from_value(serde_json::json!({ "moveEnabled": false })).unwrap();
      assert_eq!(partial, off);
      let empty: RefusedAccountsConfig = serde_json::from_value(serde_json::json!({})).unwrap();
      assert_eq!(empty, on);
      for choice in [
         MoveTo::Off,
         MoveTo::ViewClean,
         MoveTo::SearchPass,
         MoveTo::Search,
      ] {
         assert_eq!(MoveTo::parse(choice.as_str()), Some(choice));
      }
      assert_eq!(MoveTo::parse("view"), None);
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
         "x/UserByScreenName",
         "x/UserTweets",
         "x/UserTweetsAndReplies",
         "x/UserWithProfileTweetsAndRepliesQueryV2",
         "x/UserOriginalsTimeline",
         "x/UserRepliesTimeline",
         "x/UserMedia",
         "x/UserLiveTimeline",
         "x/BroadcastQuery",
         "/i/api/1.1/live_video_stream/status/",
         "x/TweetDetail",
         "x/TweetResultsByRestIds",
         "x/Followers",
         "x/Following",
      ];
      let reads = [
         "x/UserResultByIdQuery",
         "x/ProfileSpotlightsQuery",
         "x/MediaTimelineV2",
         "x/UserRepostsTimeline",
         "x/UserHighlightsTweets",
         "x/UserArticlesTweets",
         "x/AudioSpaceById",
         "x/Retweeters",
      ];
      let mut limits = SessionLimits::default();
      for api in closed.iter().chain(&reads) {
         assert!(!limits.refuses(api), "{api}");
      }

      // An account known to be suspended is never tried on communities, lists,
      // or the profile/timeline ops X refuses them, and goes on reading posts,
      // media, originals, reposts, retweeters, and follows.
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
         "Retweeters",
         "UserResultByIdQuery",
         "MediaTimelineV2",
         "UserRepostsTimeline",
      ] {
         assert!(!is_list_op(name), "{name}");
         assert!(!is_closed_to_suspended(name), "{name}");
      }
      assert!(!is_list_op("UserTweets"));
      assert!(is_suspended_closed_profile_op("UserTweets"));
      assert!(is_closed_to_suspended("UserTweets"));
      assert_eq!(operation_name("/i/api/1.1/friends/list.json"), "list.json");
   }

   #[test]
   fn the_global_community_search_fallback_is_a_plain_view_call_suspended_accounts_serve() {
      for endpoint in [
         "NmHwTyC9Og3VP8Kl5cMYcA/GlobalCommunitiesPostSearchTimeline",
         "LZT5Y3qRJDPEIvSXL7RyHg/GlobalCommunitiesLatestPostSearchTimeline",
      ] {
         let name = operation_name(endpoint);
         // Not search, so it never touches the SearchTimeline buckets or pool.
         assert_ne!(name, "SearchTimeline", "{endpoint}");
         // Not community/list/profile, so a suspended account is still handed it.
         assert!(!is_closed_to_suspended(name), "{endpoint}");
         assert!(!is_community_op(name), "{endpoint}");
         assert!(!is_list_op(name), "{endpoint}");
         assert!(!is_profile_op(name), "{endpoint}");
         assert!(!is_self_service(name), "{endpoint}");
         // A suspended account would not refuse it the way it refuses communities.
         let mut suspended = SessionLimits {
            suspended: true,
            ..SessionLimits::default()
         };
         assert!(!suspended.refuses(endpoint), "{endpoint}");
         // And it is served by view accounts, not the search pool.
         suspended.search_only = true;
         assert!(suspended.refuses(endpoint), "{endpoint}");

         // It is reserved for suspended accounts: a working one is never
         // leased for it, in the view pool or the search pool.
         assert!(is_suspended_only(name), "{endpoint}");
         let working = SessionLimits::default();
         assert!(working.refuses(endpoint), "{endpoint}");
         assert_eq!(
            working.headroom_at(endpoint, name, 0),
            Headroom::Blocked,
            "{endpoint}"
         );
         let working_search = SessionLimits {
            search_only: true,
            ..SessionLimits::default()
         };
         assert!(working_search.refuses(endpoint), "{endpoint}");
      }
      // The rule names these two calls and nothing else a working account makes.
      for name in ["SearchTimeline", "UserTweets", "CommunityTweetsTimeline", "MediaTimelineV2"] {
         assert!(!is_suspended_only(name), "{name}");
      }
      assert!(!SessionLimits::default().refuses("x/MediaTimelineV2"));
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
      assert_eq!(
         operation_name("/i/api/1.1/live_video_stream/status/"),
         "LiveVideoStreamStatus"
      );
      assert_eq!(operation_name("other/status/"), "status");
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
   fn a_window_and_a_rest_follow_a_query_to_its_new_id() {
      let now = 1_000_000;
      let (get, post) = ("new/SearchTimeline", "post:new/SearchTimeline");
      let mut limits = SessionLimits::default();
      limits.reserve_for_search();
      limits.verify(get);
      // What two builds before this one kept, each under its own id for the
      // search query: a `GET` window that is spent and one long reset, a
      // `POST` window with calls left, and a rest for each verb. Beside them,
      // another query and the window the other `POST`s share.
      limits.update_limit("old/SearchTimeline", 50, 0, now + 600);
      limits.update_limit("older/SearchTimeline", 50, 31, now - 9_000);
      limits.update_limit("post:old/SearchTimeline", 50, 12, now + 300);
      limits.update_limit("x/TweetDetail", 300, 7, now + 100);
      limits.update_limit("post:y/Retweeters", 187, 90, now + 200);
      limits
         .resting
         .insert("old/SearchTimeline".to_owned(), Rest {
            until:      now - 60,
            relapses:   3,
            no_refusal: false,
         });
      limits
         .resting
         .insert("post:old/SearchTimeline".to_owned(), Rest {
            until:      now + 120,
            relapses:   1,
            no_refusal: false,
         });
      limits.rest_for_at("x/TweetDetail", 90, now);

      // Before, the new keys find nothing: the account looks fresh.
      assert_eq!(
         limits.headroom_at(get, "SearchTimeline", now),
         Headroom::Unknown
      );
      assert!(!limits.resting_at(post, now));

      limits.follow_query_id(get);
      limits.follow_query_id(post);

      // The spent `GET` window is still spent, and the older one is gone.
      let window = limits.window(get).unwrap();
      assert_eq!(
         (window.limit, window.remaining, window.reset),
         (50, 0, now + 600)
      );
      assert_eq!(
         limits.headroom_at(get, "SearchTimeline", now),
         Headroom::Blocked
      );
      // The `POST` has its own window and its own rest, and both came along.
      assert_eq!(limits.window(post).unwrap().remaining, 12);
      assert!(limits.resting_at(post, now));
      assert_eq!(limits.resting[post].relapses, 1);
      // A rest that is over is still remembered, with its refusals in a row.
      assert!(!limits.resting_at(get, now));
      assert_eq!(limits.resting[get].relapses, 3);
      // Nothing is left under a former id, and nothing else moved.
      let mut windows: Vec<&str> = limits.apis.keys().map(String::as_str).collect();
      windows.sort_unstable();
      assert_eq!(windows, [get, post, SHARED_WINDOW_KEY, "x/TweetDetail"]);
      let mut rests: Vec<&str> = limits.resting.keys().map(String::as_str).collect();
      rests.sort_unstable();
      assert_eq!(rests, [get, post, "x/TweetDetail"]);
      assert_eq!(limits.window("x/TweetDetail").unwrap().remaining, 7);
      assert_eq!(limits.window("post:y/Retweeters").unwrap().remaining, 90);
      assert!(limits.verified(get));

      // A window already kept under the new key stands when it resets later,
      // and gives way when it resets sooner. Doing it again changes nothing.
      limits.update_limit("old/SearchTimeline", 50, 44, now + 60);
      limits.follow_query_id(get);
      assert_eq!(limits.window(get).unwrap().remaining, 0);
      limits.update_limit("old/SearchTimeline", 50, 49, now + 899);
      limits.follow_query_id(get);
      limits.follow_query_id(get);
      assert_eq!(limits.window(get).unwrap().remaining, 49);
      assert_eq!(limits.apis.len(), 4);

      // A `POST` that draws on the shared window has no window of its own to
      // bring along, and its rest is kept under the query's `GET` key.
      limits.follow_query_id("post:z/Retweeters");
      assert_eq!(limits.window("post:y/Retweeters").unwrap().remaining, 90);
      assert_eq!(limits.apis.len(), 4);
   }

   /// The three ways a search is sent go by one name and have three windows.
   /// A start that took the app's for a former id of the web client's would
   /// fold a spent one into one with calls left.
   #[test]
   fn the_apps_search_window_is_not_taken_for_the_web_clients() {
      let now = 1_000_000;
      let (get, post) = ("new/SearchTimeline", "post:new/SearchTimeline");
      let app = "android:new/SearchTimeline";
      let mut limits = SessionLimits::default();
      limits.reserve_for_search();
      limits.update_limit("old/SearchTimeline", 50, 40, now + 100);
      limits.update_limit("post:old/SearchTimeline", 50, 30, now + 200);
      limits.update_limit("android:old/SearchTimeline", 50, 0, now + 300);
      limits.rest_for_at("android:old/SearchTimeline", 60, now);

      for key in [get, post, app] {
         limits.follow_query_id(key);
      }
      let left = |key: &str| limits.window(key).unwrap().remaining;
      assert_eq!([left(get), left(post), left(app)], [40, 30, 0]);
      assert_eq!(limits.apis.len(), 3);
      assert!(limits.resting_at(app, now));
      assert!(!limits.resting_at(get, now) && !limits.resting_at(post, now));
      // The query has one name however it is sent, and a window of its own.
      assert_eq!(operation_name(app), "SearchTimeline");
      assert_eq!(window_key(app), app);
      assert_eq!(key_for(app, SessionKind::OAuth), app);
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

   #[test]
   fn a_post_is_kept_under_its_own_key_or_the_one_every_shared_query_uses() {
      // A GET is its own window, whatever the query.
      for get in [
         "x/Retweeters",
         "x/TweetDetail",
         "ph2f/SearchTimeline",
         "account/settings",
      ] {
         assert_eq!(window_key(get), get);
      }
      // Some queries, search among them, have a POST window to themselves,
      // under whatever id they are sent.
      for own in [
         "post:x/TweetDetail",
         "post:x/UserByScreenName",
         "post:ph2f/SearchTimeline",
         "post:newId/ListLatestTweetsTimeline",
      ] {
         assert_eq!(window_key(own), own);
      }
      // Every other POST is counted in the one window, and so are the two
      // calls X counts there that are no query: translating a post, and the
      // filter sync's search-safety write.
      for shared in [
         "post:x/Retweeters",
         "post:x/UserResultByIdQuery",
         "post:y/MediaTimelineV2",
         "post:z/BroadcastQuery",
         "strato/translateTweet",
         "search/searchSafety",
      ] {
         assert_eq!(window_key(shared), SHARED_WINDOW_KEY, "{shared}");
      }
      // The other calls that are no query keep the window they have.
      for own in ["account/settings", "account/verify_credentials"] {
         assert_eq!(window_key(own), own);
      }
      // That window's key is no call's, and it reads back as itself.
      assert_eq!(window_key(SHARED_WINDOW_KEY), SHARED_WINDOW_KEY);
      assert!(!SHARED_WINDOW_KEY.starts_with(POST_PREFIX));
      // The verb in front does not change the operation a mark is kept by.
      assert_eq!(operation_name("post:x/Retweeters"), "Retweeters");
   }

   #[test]
   fn only_a_cookie_session_spends_the_post_key() {
      for (asked, kind, spent) in [
         (
            "post:x/TweetDetail",
            SessionKind::Cookie,
            "post:x/TweetDetail",
         ),
         ("post:x/TweetDetail", SessionKind::OAuth, "x/TweetDetail"),
         ("x/TweetDetail", SessionKind::Cookie, "x/TweetDetail"),
         ("x/TweetDetail", SessionKind::OAuth, "x/TweetDetail"),
      ] {
         assert_eq!(key_for(asked, kind), spent, "{asked} {kind:?}");
      }
   }

   #[test]
   fn the_get_and_the_post_of_a_query_are_counted_apart() {
      let mut limits = SessionLimits::default();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let (get, post) = ("x/TweetDetail", "post:x/TweetDetail");
      // The GET window is spent, and X answered the POST at 299 of 300.
      limits.update_limit(get, 300, 0, now + 600);
      limits.update_limit(post, 300, 299, now + 700);

      assert_eq!(
         limits.headroom_at(get, "TweetDetail", now),
         Headroom::Blocked
      );
      assert_eq!(
         limits.headroom_at(post, "TweetDetail", now),
         Headroom::Safe(299)
      );
      assert!(limits.is_limited(get));
      assert!(!limits.is_limited(post));
      assert_eq!(limits.try_spend(get), Spend::Denied);
      assert_eq!(limits.try_spend(post), Spend::Metered);
      assert_eq!(limits.window(post).unwrap().remaining, 298);
      assert_eq!(limits.window(get).unwrap().remaining, 0);

      // And the other way about.
      limits.update_limit(post, 300, 0, now + 700);
      limits.update_limit(get, 300, 12, now + 900);
      assert_eq!(limits.try_spend(post), Spend::Denied);
      assert_eq!(limits.try_spend(get), Spend::Metered);
      limits.refund_spend(get);
      assert_eq!(limits.window(get).unwrap().remaining, 12);
      assert_eq!(limits.window(post).unwrap().remaining, 0);
   }

   #[test]
   fn one_window_is_kept_for_every_post_without_its_own() {
      let mut limits = SessionLimits::default();
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      // X answered a POST of Retweeters: two calls left in the shared window.
      limits.update_limit("post:x/Retweeters", 187, 2, now + 600);
      assert_eq!(limits.apis.len(), 1);
      assert_eq!(limits.apis[SHARED_WINDOW_KEY].remaining, 2);

      // The other queries on it have the same two calls, and spend them.
      assert_eq!(
         limits.headroom_at("post:y/MediaTimelineV2", "MediaTimelineV2", now),
         Headroom::Safe(2)
      );
      assert_eq!(limits.try_spend("post:y/MediaTimelineV2"), Spend::Metered);
      assert_eq!(limits.try_spend("post:z/AudioSpaceById"), Spend::Metered);
      // None is left for a third, whichever query asks, or for a translation.
      for spent in [
         "post:x/Retweeters",
         "post:y/MediaTimelineV2",
         "post:w/ListMembers",
         "strato/translateTweet",
      ] {
         assert_eq!(limits.try_spend(spent), Spend::Denied, "{spent}");
         assert!(limits.is_limited(spent), "{spent}");
         assert_eq!(
            limits.headroom_at(spent, operation_name(spent), now),
            Headroom::Blocked,
            "{spent}"
         );
      }
      // Their GETs are other windows, and so is the POST of a query that has
      // a window of its own.
      for open in ["x/Retweeters", "y/MediaTimelineV2", "post:d/TweetDetail"] {
         assert!(!limits.is_limited(open), "{open}");
         assert_eq!(limits.try_spend(open), Spend::Unmetered, "{open}");
      }

      // A call that never reached X gives its one back to all of them.
      limits.refund_spend("post:w/ListMembers");
      assert_eq!(
         limits.headroom_at("post:x/Retweeters", "Retweeters", now),
         Headroom::Safe(1)
      );

      // X's next answer, to any of them, is the window's new reading.
      limits.update_limit("post:z/AudioSpaceById", 187, 186, now + 1_500);
      assert_eq!(limits.apis.len(), 1);
      assert_eq!(limits.window("post:x/Retweeters").unwrap().remaining, 186);
      // A translation is a GET, and comes off the same window.
      assert_eq!(limits.try_spend("strato/translateTweet"), Spend::Metered);
      assert_eq!(limits.window("post:x/Retweeters").unwrap().remaining, 185);
      limits.update_limit("strato/translateTweet", 187, 120, now + 1_500);
      assert_eq!(limits.apis.len(), 1);
      assert_eq!(
         limits.headroom_at("post:y/MediaTimelineV2", "MediaTimelineV2", now),
         Headroom::Safe(120)
      );
   }

   #[test]
   fn a_429_with_no_window_closes_the_shared_one_and_a_rest_only_its_own_query() {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let mut limits = SessionLimits::default();
      limits.update_limit("post:x/Retweeters", 187, 40, now + 600);

      // "Rate limit exceeded" with no headers: the window is taken as spent,
      // and it is the window of every query on it.
      assert_eq!(
         limits.note_rate_limit("post:y/AudioSpaceById"),
         Damage::Window
      );
      let window = limits.window("post:x/Retweeters").unwrap();
      assert_eq!((window.limit, window.remaining), (187, 0));
      assert!(limits.is_limited("post:x/Retweeters"));
      assert!(!limits.is_limited("y/AudioSpaceById"));

      // A bare 429 says nothing of the window, so only that query sits out,
      // and the window the others share is as X left it.
      let mut rested = SessionLimits::default();
      rested.update_limit("post:x/Retweeters", 187, 40, now + 600);
      rested.rest("post:x/Retweeters");
      assert!(rested.is_limited("post:x/Retweeters"));
      assert!(!rested.is_limited("post:y/AudioSpaceById"));
      assert!(!rested.is_limited("y/AudioSpaceById"));
      assert_eq!(
         rested.window("post:y/AudioSpaceById").unwrap().remaining,
         40
      );
   }

   /// X counts a query's two verbs apart and refuses them together: an
   /// account it answers a bare 429 one way is refused the other way too,
   /// so the rest is the query's, with one count of refusals in a row.
   #[test]
   fn a_bare_429_rests_the_query_whichever_verb_was_refused() {
      let mut limits = SessionLimits::default();
      let (get, post) = ("x/TweetDetail", "post:x/TweetDetail");
      let now = 1_000_000;

      assert_eq!(limits.rest_at(post, now), 120);
      assert!(limits.resting_at(post, now + 1));
      assert!(limits.resting_at(get, now + 1));
      assert_eq!(
         limits.headroom_at(get, "TweetDetail", now + 1),
         Headroom::Blocked
      );
      assert_eq!(limits.resting.len(), 1, "one rest for the query");
      // Another query is not touched, under either verb.
      assert!(!limits.resting_at("post:x/Retweeters", now + 1));
      assert!(!limits.resting_at("x/Retweeters", now + 1));

      // Refused again straight after, the other way: a relapse of the same
      // rest, not a first refusal.
      assert_eq!(limits.rest_at(get, now + 121), 240);
      assert_eq!(limits.rest_at(post, now + 121 + 241), 480);
      assert!(limits.resting_at(get, now + 121 + 242));

      // A fixed rest is the query's too.
      let mut fixed = SessionLimits::default();
      fixed.rest_for_at(post, 45, now);
      assert!(fixed.resting_at(get, now + 44));
      assert!(!fixed.resting_at(get, now + 45));

      // The search query's two keys are rested apart: its own handling of
      // a failed search rests both where it means to.
      let mut search = SessionLimits::default();
      search.rest_at("post:ph2f/SearchTimeline", now);
      assert!(search.resting_at("post:ph2f/SearchTimeline", now + 1));
      assert!(!search.resting_at("ph2f/SearchTimeline", now + 1));
   }

   /// For an afternoon a query's rest was kept once per verb. What that
   /// wrote is read back as the query's rest: the longer of the two, with
   /// the more refusals in a row.
   #[test]
   fn rests_kept_per_verb_are_read_back_as_the_querys() {
      let now = 1_000_000;
      let mut limits: SessionLimits = serde_json::from_value(serde_json::json!({
         "resting": {
            // Refused both ways: the GET's long history, the POST's later end.
            "x/TweetDetail": { "until": now + 300, "relapses": 12 },
            "post:x/TweetDetail": { "until": now + 400, "relapses": 1 },
            // Refused as a POST alone.
            "post:x/Retweeters": { "until": now + 100, "relapses": 2 },
            // Refused as a GET alone.
            "x/Followers": { "until": now + 50, "relapses": 0 },
            // The search query keeps its two.
            "ph2f/SearchTimeline": { "until": now + 10, "relapses": 0 },
            "post:ph2f/SearchTimeline": { "until": now + 20, "relapses": 3 },
         }
      }))
      .unwrap();
      limits.fold_rests();

      assert_eq!(limits.resting.len(), 5);
      assert_eq!(limits.resting["x/TweetDetail"], Rest {
         until: now + 400,
         relapses: 12,
         ..Rest::default()
      });
      assert_eq!(limits.resting["x/Retweeters"], Rest {
         until: now + 100,
         relapses: 2,
         ..Rest::default()
      });
      assert_eq!(limits.resting["x/Followers"].until, now + 50);
      assert_eq!(limits.resting["ph2f/SearchTimeline"].relapses, 0);
      assert_eq!(limits.resting["post:ph2f/SearchTimeline"].relapses, 3);
      for both in ["x/TweetDetail", "post:x/TweetDetail"] {
         assert!(limits.resting_at(both, now + 399), "{both}");
         assert!(!limits.resting_at(both, now + 400), "{both}");
      }
      // The next refusal, either way, is the thirteenth in a row.
      assert_eq!(limits.rest_at("post:x/TweetDetail", now + 401), 900);
      assert_eq!(limits.resting["x/TweetDetail"].relapses, 13);
      // Done twice, it changes nothing.
      let once = limits.resting.clone();
      limits.fold_rests();
      assert_eq!(limits.resting, once);
   }

   #[test]
   fn search_total_count_tracks_sends_and_search_refunds() {
      let mut limits = SessionLimits::default();
      let pacing = SearchPacingConfig::default();
      limits.record_search_send_at(1_700_000_000, 1, &pacing);
      limits.record_search_send_at(1_700_000_030, 2, &pacing);
      assert_eq!(limits.search_total_count, 2);

      // Non-search refund does not decrement search_total_count.
      limits.refund_spend("x/TweetDetail");
      assert_eq!(limits.search_total_count, 2);

      // Search refund decrements cleanly without underflowing.
      limits.refund_spend("ph2f/SearchTimeline");
      assert_eq!(limits.search_total_count, 1);
      limits.refund_spend("ph2f/SearchTimeline");
      limits.refund_spend("ph2f/SearchTimeline");
      assert_eq!(limits.search_total_count, 0);
   }
}
