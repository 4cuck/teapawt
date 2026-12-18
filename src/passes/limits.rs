//! Visitor search quotas, independent of upstream pacing and search access.
//! Rolling histories contain timestamps, never the query or a credential.

mod activity;
mod boost;

use std::{
   collections::{
      HashMap,
      VecDeque,
   },
   fmt,
   hash::Hash,
   num::NonZeroUsize,
   sync::PoisonError,
   time::{
      Duration,
      Instant,
   },
};

use axum_extra::extract::CookieJar;
use lru::LruCache;
use serde::{
   Deserialize,
   Serialize,
};
use time::Date;
use tokio_postgres::Client;

pub use self::{
   activity::{
      Activity,
      Cause,
      Channel,
      Endpoint,
      Group,
      RECENT_429S,
      Search429,
      Tier,
      Traffic,
      Trigger,
   },
   boost::{
      BoostStatus,
      Boosts,
      MAX_BUYERS,
      MAX_PACKS,
      Market,
      match_offer,
   },
};
use super::{
   Index,
   PassError,
   PassStore,
   now,
};
use crate::{
   api::budget::{
      self,
      ClientKey,
   },
   donations,
   error::Throttle,
   search_gate::SearchSource,
};

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);
pub const MAX_MINUTE: usize = 600;
pub const MAX_HOUR: usize = 3600;
// Public limits and individual overrides can be higher than paid plan rates.
// Retain at most this many admissions even for unlimited accounts so a
// downgrade can enforce every supported finite cap.
pub const MAX_CUSTOM_MINUTE: usize = 10_000;
pub const MAX_CUSTOM_HOUR: usize = 60_000;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Rates {
   pub minute: usize,
   pub hour:   usize,
}

impl Rates {
   fn validate(self) -> Result<(), &'static str> {
      if !(1..=MAX_CUSTOM_MINUTE).contains(&self.minute)
         || !(1..=MAX_CUSTOM_HOUR).contains(&self.hour)
      {
         return Err("Use 1–10,000 searches per minute and 1–60,000 per hour.");
      }
      if self.hour < self.minute {
         return Err("The hourly limit cannot be lower than the minute limit.");
      }
      Ok(())
   }

   fn increase(self, boosted: Self) -> Self {
      Self {
         minute: boosted.minute - self.minute,
         hour:   boosted.hour - self.hour,
      }
   }

   fn with_packs(self, extra: Self, packs: usize) -> Self {
      Self {
         minute: self.minute + packs * extra.minute,
         hour:   self.hour + packs * extra.hour,
      }
   }
}

/// A pass has exactly two independent allowances, not one per transport.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Allowances {
   pub browser: Rates,
   pub api:     Rates,
}

impl Allowances {
   pub const fn get(self, group: Group) -> Rates {
      match group {
         Group::Browser => self.browser,
         Group::Api => self.api,
      }
   }
}

// A privately negotiated limit stored before the split applies to each
// group until the administrator edits it. No migration or loss of expiry.
fn custom_allowances<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Allowances, D::Error> {
   #[derive(Deserialize)]
   #[serde(untagged)]
   enum Saved {
      Split(Allowances),
      Legacy(Rates),
   }
   Ok(match Saved::deserialize(d)? {
      Saved::Split(limits) => limits,
      Saved::Legacy(rates) => {
         Allowances {
            browser: rates,
            api:     rates,
         }
      },
   })
}

/// Unlimited must be selected explicitly. Zero, null and missing numbers
/// never turn into an exemption.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AccountLimit {
   Custom(#[serde(deserialize_with = "custom_allowances")] Allowances),
   Unlimited,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SearchOverride {
   pub limit:   AccountLimit,
   /// Last calendar day included, UTC. None means until manually removed.
   pub through: Option<Date>,
}

impl SearchOverride {
   pub fn validate(self) -> Result<(), &'static str> {
      if let AccountLimit::Custom(rates) = self.limit {
         rates.browser.validate()?;
         rates.api.validate()?;
      }
      Ok(())
   }

   pub fn current(self, at: i64) -> bool {
      self.through.is_none_or(|day| {
         day.next_day()
            .is_some_and(|end| at < end.midnight().assume_utc().unix_timestamp())
      })
   }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct SearchLimits {
   /// Per-IP public browser allowances and non-browser (RSS/agent) allowances.
   pub public:              Rates,
   pub public_degraded:     Rates,
   pub public_api:          Rates,
   pub public_degraded_api: Rates,
   /// Keep the original paid plan keys for the API, including WebSocket.
   pub standard:            Rates,
   /// Totals with one pack. Each additional pack adds the same difference.
   pub boost:               Rates,
   pub browser_standard:    Rates,
   pub browser_boost:       Rates,
   /// Maximum price of one pack. Existing settings keep their price ceiling.
   pub boost_price_cents:   i64,
   pub full_price_at:       usize,
   pub max_packs:           usize,
   pub share_pass_ip:       bool,
   pub sell_boost:          bool,
}

impl Default for SearchLimits {
   fn default() -> Self {
      Self {
         public:              Rates {
            minute: 15,
            hour:   30,
         },
         public_degraded:     Rates {
            minute: 300,
            hour:   3_600,
         },
         public_api:          Rates {
            minute: 15,
            hour:   60,
         },
         public_degraded_api: Rates {
            minute: 60,
            hour:   600,
         },
         standard:            Rates {
            minute: 30,
            hour:   120,
         },
         boost:               Rates {
            minute: 60,
            hour:   240,
         },
         browser_standard:    Rates {
            minute: 60,
            hour:   240,
         },
         browser_boost:       Rates {
            minute: 120,
            hour:   480,
         },
         boost_price_cents:   630,
         full_price_at:       20,
         max_packs:           MAX_PACKS,
         share_pass_ip:       true,
         sell_boost:          true,
      }
   }
}

impl SearchLimits {
   /// An older single-Boost plan can have a larger increase per minute
   /// than per hour. Keep that plan (including any sales pause) if scaling
   /// it to the new default pack count would make its limits inconsistent.
   fn from_saved(mut body: serde_json::Value, file: Self) -> Result<Self, PassError> {
      let legacy = body.get("maxPacks").is_none();
      // Inherit missing fields from the operator's file, never overwrite a
      // saved price, rate, pack cap or sales pause on upgrade.
      if let Some(saved) = body.as_object_mut() {
         let defaults = serde_json::to_value(file).map_err(|err| PassError(err.to_string()))?;
         for (name, value) in defaults.as_object().unwrap() {
            saved.entry(name).or_insert_with(|| value.clone());
         }
      }
      let mut settings: Self =
         serde_json::from_value(body).map_err(|err| PassError(err.to_string()))?;
      if legacy && settings.validate().is_err() {
         settings.max_packs = 1;
      }
      settings
         .validate()
         .map_err(|why| PassError(why.to_owned()))?;
      Ok(settings)
   }

   pub const fn public_rates(self, source: SearchSource) -> Allowances {
      match source {
         SearchSource::Live => {
            Allowances {
               browser: self.public,
               api:     self.public_api,
            }
         },
         SearchSource::Degraded => {
            Allowances {
               browser: self.public_degraded,
               api:     self.public_degraded_api,
            }
         },
      }
   }

   pub fn increment(self) -> Allowances {
      Allowances {
         browser: self.browser_standard.increase(self.browser_boost),
         api:     self.standard.increase(self.boost),
      }
   }

   pub fn rates(self, packs: usize) -> Allowances {
      let extra = self.increment();
      Allowances {
         browser: self.browser_standard.with_packs(extra.browser, packs),
         api:     self.standard.with_packs(extra.api, packs),
      }
   }

   /// An account override replaces either plan without changing paid time.
   /// A missing rate pair is reserved for an explicit unlimited override.
   pub fn for_pass(self, packs: usize, rule: Option<SearchOverride>) -> (Tier, Option<Allowances>) {
      match rule.map(|rule| rule.limit) {
         Some(AccountLimit::Unlimited) => (Tier::Unlimited, None),
         Some(AccountLimit::Custom(rates)) => (Tier::Custom, Some(rates)),
         None if packs > 0 => (Tier::Boost, Some(self.rates(packs))),
         None => (Tier::Standard, Some(self.rates(0))),
      }
   }

   pub(crate) fn validate(self) -> Result<(), &'static str> {
      self.public.validate()?;
      self.public_degraded.validate()?;
      self.public_api.validate()?;
      self.public_degraded_api.validate()?;
      for rate in [
         self.standard,
         self.boost,
         self.browser_standard,
         self.browser_boost,
      ] {
         if !(1..=MAX_MINUTE).contains(&rate.minute) || !(1..=MAX_HOUR).contains(&rate.hour) {
            return Err("Use 1–600 searches per minute and 1–3,600 per hour.");
         }
         if rate.minute > rate.hour {
            return Err("The hourly limit cannot be lower than the minute limit.");
         }
      }
      for (base, boosted) in [
         (self.standard, self.boost),
         (self.browser_standard, self.browser_boost),
      ] {
         if boosted.minute <= base.minute || boosted.hour <= base.hour {
            return Err("Search Boost must raise both minute and hour limits for browser and API.");
         }
      }
      if !(donations::MIN_CENTS..=donations::MAX_CENTS).contains(&self.boost_price_cents) {
         return Err("The Search Boost price ceiling must be between $1 and $10,000.");
      }
      if self.full_price_at > MAX_BUYERS {
         return Err("Use 0–100,000 buyers for the full-price threshold.");
      }
      if !(1..=MAX_PACKS).contains(&self.max_packs) {
         return Err("Allow between 1 and 16 packs per pass.");
      }
      let max = self.rates(self.max_packs);
      if max.api.minute > max.api.hour || max.browser.minute > max.browser.hour {
         return Err("Increase the hourly allowance so every pack can deliver its minute limit.");
      }
      Ok(())
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowState {
   pub used:        Rates,
   /// Seconds until this scope can accept another request; zero means
   /// there is room already. These are not wall-clock reset times.
   pub minute_wait: u64,
   pub hour_wait:   u64,
}

fn seconds(delay: Duration) -> u64 {
   delay.as_secs() + u64::from(delay.subsec_nanos() != 0)
}

impl WindowState {
   pub fn blocked(self) -> bool {
      self.minute_wait > 0 || self.hour_wait > 0
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limited {
   pub rates:       Rates,
   pub cause:       Cause,
   /// True when the network window imposed a longer wait than this pass.
   pub network:     bool,
   pub retry_after: u64,
   pub own:         WindowState,
   pub shared:      Option<WindowState>,
}

impl Limited {
   pub fn waits(self) -> (u64, u64) {
      let shared = self.shared;
      (
         self
            .own
            .minute_wait
            .max(shared.map_or(0, |w| w.minute_wait)),
         self.own.hour_wait.max(shared.map_or(0, |w| w.hour_wait)),
      )
   }

   pub fn shared_full(self) -> bool {
      self.shared.is_some_and(WindowState::blocked)
   }
}

impl fmt::Display for Limited {
   fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
      let (minute, hour) = self.waits();
      write!(
         f,
         "{} ({} per minute, {} per hour). ",
         self.cause.message(),
         self.rates.minute,
         self.rates.hour,
      )?;
      if self.shared_full() {
         f.write_str("The shared IP limit was reached. ")?;
      }
      if self.cause == Cause::Both {
         write!(f, "Minute wait: {minute}s. Hour wait: {hour}s. ")?;
      }
      write!(
         f,
         "Try again in {} second{}.",
         self.retry_after,
         if self.retry_after == 1 { "" } else { "s" }
      )
   }
}

#[derive(Default)]
struct Window {
   admitted: VecDeque<Instant>,
}

impl Window {
   fn used(&self, now: Instant) -> Rates {
      let times = &self.admitted;
      let count =
         |period| times.len() - times.partition_point(|&at| now.duration_since(at) >= period);
      Rates {
         minute: count(MINUTE),
         hour:   count(HOUR),
      }
   }

   /// The Nth most recent search must leave the window. This also works
   /// after a live decrease below the number already used.
   fn wait(&self, now: Instant, rates: Rates) -> (Duration, Duration) {
      let wait = |cap, period: Duration| {
         self
            .admitted
            .len()
            .checked_sub(cap)
            .map_or(Duration::ZERO, |i| {
               period.saturating_sub(now.duration_since(self.admitted[i]))
            })
      };
      (wait(rates.minute, MINUTE), wait(rates.hour, HOUR))
   }

   fn record(&mut self, now: Instant) {
      let times = &mut self.admitted;
      while times
         .front()
         .is_some_and(|&at| now.duration_since(at) >= HOUR)
      {
         times.pop_front();
      }
      if times.len() == MAX_CUSTOM_HOUR {
         times.pop_front();
      }
      times.push_back(now);
   }

   /// Both histories are locked by Counters. Check both before recording
   /// either, so 429s never consume a slot or push the retry time out.
   fn take(
      &mut self,
      now: Instant,
      rates: Option<Rates>,
      network: Option<&mut Self>,
   ) -> Result<(), Limited> {
      if let Some(rates) = rates {
         let (own_minute, own_hour) = self.wait(now, rates);
         let (shared_minute, shared_hour) = network
            .as_deref()
            .map_or((Duration::ZERO, Duration::ZERO), |w| w.wait(now, rates));
         let minute = own_minute.max(shared_minute);
         let hour = own_hour.max(shared_hour);
         let delay = minute.max(hour);
         if !delay.is_zero() {
            // Count only on refusal, under the same lock and at the exact
            // instant of the check. Later plan changes cannot rewrite it.
            let snapshot = |w: &Window, minute, hour| {
               WindowState {
                  used:        w.used(now),
                  minute_wait: seconds(minute),
                  hour_wait:   seconds(hour),
               }
            };
            let cause = if hour.is_zero() {
               Cause::Minute
            } else if minute.is_zero() {
               Cause::Hour
            } else {
               Cause::Both
            };
            return Err(Limited {
               rates,
               cause,
               network: delay > own_minute.max(own_hour),
               retry_after: seconds(delay),
               own: snapshot(self, own_minute, own_hour),
               shared: network
                  .as_deref()
                  .map(|w| snapshot(w, shared_minute, shared_hour)),
            });
         }
      }
      self.record(now);
      if let Some(network) = network {
         network.record(now);
      }
      Ok(())
   }
}

pub struct Panel {
   pub market:     Market,
   pub overridden: bool,
   pub overrides:  HashMap<i64, SearchOverride>,
   pub minutes:    u32,
   pub traffic:    Traffic,
   pub events:     Vec<Search429>,
}

pub(super) struct Counters {
   // Degraded traffic doesn't exhaust live capacity. Switching back reuses
   // the previous rolling history instead of granting fresh live searches.
   public:   LruCache<(Option<ClientKey>, Tier, Group), Window>,
   accounts: LruCache<(i64, Group), Window>,
   networks: LruCache<(ClientKey, Group), Window>,
   activity: activity::Log,
}

impl Default for Counters {
   fn default() -> Self {
      Self {
         public:   LruCache::new(NonZeroUsize::new(0x0001_0000).unwrap()),
         accounts: LruCache::new(NonZeroUsize::new(0x8000).unwrap()),
         networks: LruCache::new(NonZeroUsize::new(0x8000).unwrap()),
         activity: activity::Log::default(),
      }
   }
}

fn window<K>(book: &mut LruCache<K, Window>, key: K, now: Instant) -> &mut Window
where
   K: Eq + Hash,
{
   while book.peek_lru().is_some_and(|(_, window)| {
      window
         .admitted
         .back()
         .is_none_or(|&at| now.duration_since(at) >= HOUR)
   }) {
      book.pop_lru();
   }
   book.get_or_insert_mut(key, Window::default)
}

impl Counters {
   fn take(
      &mut self,
      owner: Option<i64>,
      endpoint: Endpoint,
      tier: Tier,
      rates: Option<Allowances>,
      share_pass_ip: bool,
   ) -> Result<(), Limited> {
      // Take the time under the lock, so concurrent admissions stay ordered.
      let now = Instant::now();
      let group = endpoint.channel().group();
      let history = match owner {
         Some(id) => window(&mut self.accounts, (id, group), now),
         None => {
            window(
               &mut self.public,
               (budget::current_client(), tier, group),
               now,
            )
         },
      };
      // Paid plans do not stack on the same trusted IP or IPv6 /64. Look
      // at the requesting plan's cap, not the sum of the passes seen there.
      // Free visitors cannot consume a subscriber's network allowance.
      let network = if share_pass_ip && matches!(tier, Tier::Standard | Tier::Boost) {
         budget::current_client().map(|key| window(&mut self.networks, (key, group), now))
      } else {
         None
      };
      let result = history.take(now, rates.map(|allowance| allowance.get(group)), network);
      self.activity.record(now, tier, owner, endpoint, result);
      result
   }
}

impl Index {
   pub(super) async fn read_limits(
      &mut self,
      db: &Client,
      file: SearchLimits,
   ) -> Result<(), PassError> {
      if let Some(row) = db
         .query_opt("SELECT body FROM pass_search_limits WHERE id = 1", &[])
         .await?
      {
         match SearchLimits::from_saved(row.get(0), file) {
            Ok(limits) => self.saved_limits = Some(limits),
            Err(err) => tracing::warn!("invalid saved search limits; using [searchLimits]: {err}"),
         }
      }
      Ok(())
   }

   fn packs(&self, id: i64, at: i64) -> usize {
      self
         .boosts
         .get(&id)
         .filter(|_| self.active(id, at))
         .map_or(0, |boosts| boosts.status(at).packs)
   }

   fn account_override(&self, id: i64, at: i64) -> Option<SearchOverride> {
      self
         .overrides
         .get(&id)
         .copied()
         .filter(|rule| self.active(id, at) && rule.current(at))
   }
}

impl PassStore {
   pub(crate) fn boost_market(&self) -> Market {
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .market(self.config.search_limits, now())
   }

   pub(crate) fn account_override(&self, id: i64) -> Option<SearchOverride> {
      self
         .index
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .account_override(id, now())
   }

   pub(crate) fn limits_panel(&self, minutes: u32) -> Panel {
      let at = now();
      let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
      let overrides: HashMap<_, _> = index
         .overrides
         .iter()
         .filter(|(_, rule)| rule.current(at))
         .map(|(&id, &rule)| (id, rule))
         .collect();
      let market = index.market(self.config.search_limits, at);
      let overridden = index.saved_limits.is_some();
      drop(index);
      let mut searches = self.searches.lock().unwrap_or_else(PoisonError::into_inner);
      let instant = Instant::now();
      Panel {
         market,
         overridden,
         overrides,
         minutes,
         traffic: searches.activity.snapshot(instant, minutes),
         events: searches.activity.events(instant, minutes),
      }
   }

   pub(crate) fn record_other_429(
      &self,
      endpoint: Endpoint,
      cause: Throttle,
      retry_after: Option<u64>,
   ) {
      self
         .searches
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .activity
         .other(Instant::now(), endpoint, cause, retry_after);
   }

   /// A rule belongs to one paid pass, never a key, IP or upstream account.
   /// The update and in-memory publication are serialized with index reloads.
   /// Allow removing a rule even after the underlying pass expires.
   pub(crate) async fn set_account_override(
      &self,
      id: i64,
      rule: Option<SearchOverride>,
   ) -> Result<bool, PassError> {
      if id <= 0 || rule.is_some_and(|r| r.validate().is_err() || !r.current(now())) {
         return Ok(false);
      }
      let body = rule
         .map(serde_json::to_value)
         .transpose()
         .map_err(|err| PassError(err.to_string()))?;
      self
         .with(async |db| {
            let updated = db
               .execute(
                  "UPDATE pass_accounts SET search_override = $2 WHERE id = $1 AND ($2::jsonb IS \
                   NULL OR paid_until > $3)",
                  &[&id, &body, &now()],
               )
               .await?;
            if updated == 0 {
               return Ok(false);
            }
            let mut index = self.index.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(rule) = rule {
               index.overrides.insert(id, rule);
            } else {
               index.overrides.remove(&id);
            }
            tracing::info!(account_id = id, ?rule, "Search Pass quota override updated");
            Ok(true)
         })
         .await
   }

   /// Publish only after the database accepts the change. Reload and save
   /// publish under the same connection lock, without touching usage.
   pub(crate) async fn set_search_limits(
      &self,
      settings: Option<SearchLimits>,
   ) -> Result<(), PassError> {
      self
         .with(async |db| {
            if let Some(limits) = settings {
               limits.validate().map_err(|why| PassError(why.to_owned()))?;
               let body = serde_json::to_value(limits).map_err(|err| PassError(err.to_string()))?;
               db.execute(
                  "INSERT INTO pass_search_limits (id, body) VALUES (1, $1) ON CONFLICT (id) DO \
                   UPDATE SET body = EXCLUDED.body",
                  &[&body],
               )
               .await?;
            } else {
               db.execute("DELETE FROM pass_search_limits WHERE id = 1", &[])
                  .await?;
            }
            self
               .index
               .write()
               .unwrap_or_else(PoisonError::into_inner)
               .saved_limits = settings;
            Ok(())
         })
         .await
   }

   /// Only call after the interface's own access and input checks. Use the
   /// returned source for the lookup: paid searches never use public quotas.
   pub(crate) fn take_search(
      &self,
      jar: Option<&CookieJar>,
      endpoint: Endpoint,
      public: SearchSource,
   ) -> Result<SearchSource, Limited> {
      self
         .take_search_with_offer(jar, endpoint, public)
         .map_err(|(limit, _)| limit)
   }

   /// Only a free live browser refusal should offer a pass. Decide from the
   /// same owner and settings snapshot as the charge, not the numeric cap:
   /// an operator can give two different plans the same limit.
   pub(crate) fn take_search_with_offer(
      &self,
      jar: Option<&CookieJar>,
      endpoint: Endpoint,
      public: SearchSource,
   ) -> Result<SearchSource, (Limited, Option<Rates>)> {
      let (source, charge) = self.prepare_search(jar, endpoint, public);
      charge()?;
      Ok(source)
   }

   /// Resolve the source and the matching allowance together. A Quotes page
   /// can then check its cache without spending quota or holding an index lock.
   /// The one-shot charge still checks both rolling windows under one lock.
   pub(crate) fn prepare_search(
      &self,
      jar: Option<&CookieJar>,
      endpoint: Endpoint,
      public: SearchSource,
   ) -> (
      SearchSource,
      impl FnOnce() -> Result<(), (Limited, Option<Rates>)>,
   ) {
      let at = now();
      let index = self.index.read().unwrap_or_else(PoisonError::into_inner);
      let owner = index.request_account(jar, at);
      let limits = index.saved_limits.unwrap_or(self.config.search_limits);
      let (tier, rates, source) = match owner {
         Some(id) => {
            let (tier, rates) =
               limits.for_pass(index.packs(id, at), index.account_override(id, at));
            (tier, rates, SearchSource::Live)
         },
         None => {
            let tier = match public {
               SearchSource::Live => Tier::Public,
               SearchSource::Degraded => Tier::PublicDegraded,
            };
            (tier, Some(limits.public_rates(public)), public)
         },
      };
      drop(index);
      let offer = (tier == Tier::Public && endpoint.channel() == Channel::Browser)
         .then_some(limits.browser_standard);
      let charge = move || {
         self
            .searches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(owner, endpoint, tier, rates, limits.share_pass_ip)
            .map_err(|limit| (limit, offer))
      };
      (source, charge)
   }

   pub(crate) fn search_usage(&self, account_id: i64) -> Allowances {
      let counters = self.searches.lock().unwrap_or_else(PoisonError::into_inner);
      let now = Instant::now();
      let usage = |group| {
         counters
            .accounts
            .peek(&(account_id, group))
            .map_or_else(Rates::default, |window| window.used(now))
      };
      Allowances {
         browser: usage(Group::Browser),
         api:     usage(Group::Api),
      }
   }
}

#[cfg(test)]
mod tests {
   use std::sync::Arc;

   use axum_extra::extract::cookie::Cookie;
   use tokio::task::JoinSet;

   use super::*;
   use crate::{
      config::SearchGateMode,
      passes::{
         SESSION_COOKIE,
         scope_presented,
      },
      search_gate::{
         SearchGate,
         SearchSource::{
            Degraded,
            Live,
         },
      },
   };

   #[test]
   fn defaults_and_validation_keep_all_tiers_bounded() {
      let cfg = SearchLimits::default();
      assert_eq!(cfg.public, Rates {
         minute: 15,
         hour:   30,
      });
      assert_eq!(cfg.public_degraded, Rates {
         minute: 300,
         hour:   3600,
      });
      assert_eq!(cfg.public_api, Rates {
         minute: 15,
         hour:   60,
      });
      assert_eq!(cfg.standard, Rates {
         minute: 30,
         hour:   120,
      });
      assert_eq!(cfg.boost, Rates {
         minute: 60,
         hour:   240,
      });
      let legacy = SearchLimits::from_saved(
         serde_json::json!({
            "standard": {"minute": 30, "hour": 120},
            "boost": {"minute": 60, "hour": 240},
            "boostPriceCents": 630, "sellBoost": true
         }),
         cfg,
      )
      .unwrap();
      assert_eq!(legacy, cfg);
      let mut asymmetric = serde_json::json!({
         "boost": {"minute": 90, "hour": 130}, "sellBoost": false
      });
      let saved = SearchLimits::from_saved(asymmetric.clone(), cfg).unwrap();
      assert_eq!(saved.max_packs, 1);
      assert!(!saved.sell_boost);
      asymmetric["maxPacks"] = serde_json::json!(16);
      assert!(SearchLimits::from_saved(asymmetric, cfg).is_err());
      assert_eq!(cfg.rates(0).browser, Rates {
         minute: 60,
         hour:   240,
      });
      assert_eq!(cfg.rates(MAX_PACKS).browser, Rates {
         minute: 1020,
         hour:   4080,
      });
      assert_eq!(cfg.rates(MAX_PACKS).api, Rates {
         minute: 510,
         hour:   2040,
      });
      cfg.validate().unwrap();
      for bad in [
         SearchLimits {
            browser_boost: cfg.browser_standard,
            ..cfg
         },
         SearchLimits {
            browser_boost: Rates {
               minute: 120,
               hour:   242,
            },
            ..cfg
         },
         SearchLimits {
            public_api: Rates::default(),
            ..cfg
         },
         SearchLimits {
            public_degraded_api: Rates {
               minute: 70,
               hour:   15,
            },
            ..cfg
         },
         SearchLimits {
            public: Rates {
               minute: 0,
               hour:   60,
            },
            ..cfg
         },
         SearchLimits {
            public_degraded: Rates {
               minute: 61,
               hour:   60,
            },
            ..cfg
         },
         SearchLimits {
            public_degraded: Rates {
               minute: 1000,
               hour:   MAX_CUSTOM_HOUR + 1,
            },
            ..cfg
         },
         SearchLimits {
            standard: Rates {
               minute: 0,
               hour:   1,
            },
            ..cfg
         },
         SearchLimits {
            standard: Rates {
               minute: 10,
               hour:   9,
            },
            ..cfg
         },
         SearchLimits {
            boost: cfg.standard,
            ..cfg
         },
         SearchLimits {
            boost: Rates {
               minute: 16,
               hour:   MAX_HOUR + 1,
            },
            ..cfg
         },
         SearchLimits {
            boost_price_cents: 0,
            ..cfg
         },
         SearchLimits {
            full_price_at: MAX_BUYERS + 1,
            ..cfg
         },
         SearchLimits {
            max_packs: 0,
            ..cfg
         },
         SearchLimits {
            max_packs: MAX_PACKS + 1,
            ..cfg
         },
         SearchLimits {
            boost: Rates {
               minute: 60,
               hour:   121,
            },
            ..cfg
         },
      ] {
         assert!(bad.validate().is_err());
      }
   }

   #[test]
   fn old_saved_plans_inherit_only_the_missing_limits_from_the_file() {
      let file = SearchLimits {
         public: Rates {
            minute: 48,
            hour:   720,
         },
         public_degraded: Rates {
            minute: 240,
            hour:   4500,
         },
         public_api: Rates {
            minute: 7,
            hour:   91,
         },
         browser_standard: Rates {
            minute: 24,
            hour:   105,
         },
         ..SearchLimits::default()
      };
      let legacy = serde_json::json!({
         "standard": {"minute": 10, "hour": 45},
         "boost": {"minute": 25, "hour": 105},
         "boostPriceCents": 890, "maxPacks": 6, "sellBoost": false
      });
      let mut saved = SearchLimits::from_saved(legacy, file).unwrap();
      assert_eq!(saved.public, file.public);
      assert_eq!(saved.public_degraded, file.public_degraded);
      assert_eq!(saved.public_api, file.public_api);
      assert_eq!(saved.browser_standard, file.browser_standard);
      assert_eq!(saved.standard.minute, 10);
      assert_eq!(saved.boost_price_cents, 890);
      assert!(!saved.sell_boost);
      let before = Market {
         settings: saved,
         buyers:   4,
      };
      saved.public.minute = 400;
      saved.public_degraded.hour = 12000;
      let after = Market {
         settings: saved,
         ..before
      };
      assert_eq!(before.unit_cents(), after.unit_cents());
      assert_eq!(before.settings.rates(6), after.settings.rates(6));
      let body = serde_json::to_value(saved).unwrap();
      assert_eq!(SearchLimits::from_saved(body, file).unwrap(), saved);
   }

   #[test]
   fn old_private_overrides_apply_to_each_group_and_reject_partial_or_zero_rates() {
      let read = |custom| {
         serde_json::from_value::<SearchOverride>(serde_json::json!({
            "limit": {"custom": custom}, "through": null
         }))
      };
      let rates = Rates {
         minute: 55,
         hour:   1000,
      };
      let rule = read(serde_json::json!(rates)).unwrap();
      assert_eq!(
         rule.limit,
         AccountLimit::Custom(Allowances {
            browser: rates,
            api:     rates,
         })
      );
      let saved = serde_json::to_value(rule).unwrap();
      assert_eq!(
         serde_json::from_value::<SearchOverride>(saved).unwrap(),
         rule
      );
      assert!(read(serde_json::json!({"api": rates})).is_err());
      assert!(
         read(serde_json::json!({"api": rates, "browser": Rates::default()}))
            .unwrap()
            .validate()
            .is_err()
      );
   }

   #[tokio::test]
   async fn public_windows_follow_the_gate_without_spending_or_resetting_other_quotas() {
      let gate = SearchGate::for_tests(SearchGateMode::Turnstile);
      let store = PassStore::for_tests(None, &[1], &[], &[]);
      let mut policy = SearchLimits {
         public: Rates {
            minute: 1,
            hour:   10,
         },
         public_degraded: Rates {
            minute: 3,
            hour:   30,
         },
         public_api: Rates {
            minute: 1,
            hour:   1,
         },
         public_degraded_api: Rates {
            minute: 2,
            hour:   7,
         },
         ..SearchLimits::default()
      };
      store.index.write().unwrap().saved_limits = Some(policy);
      let take = |endpoint| store.take_search(None, endpoint, gate.access(None).public_source());
      let client = ClientKey::from_ip("192.0.2.1".parse().unwrap());
      budget::CLIENT
         .scope(client, async {
            assert_eq!(take(Endpoint::Search), Ok(Live));
            assert_eq!(take(Endpoint::Hashtag).unwrap_err().rates, policy.public);
            assert_eq!(take(Endpoint::Rss), Ok(Live));
            assert_eq!(take(Endpoint::Mcp).unwrap_err().cause, Cause::Both);

            gate.set_maintenance_cache_only(true).await.unwrap();
            assert_eq!(take(Endpoint::Search), Ok(Degraded));
            assert_eq!(take(Endpoint::Profile), Ok(Degraded));
            assert_eq!(take(Endpoint::ProfileRss), Ok(Degraded));
            assert_eq!(take(Endpoint::Mcp), Ok(Degraded));
            assert_eq!(
               take(Endpoint::A2a).unwrap_err().rates,
               policy.public_degraded_api
            );
            gate.save(SearchGateMode::Off).await.unwrap();
            assert_eq!(take(Endpoint::Quotes), Ok(Degraded));
            gate.save(SearchGateMode::BrowserMaintenance).await.unwrap();
            let blocked = take(Endpoint::Search).unwrap_err();
            assert_eq!(blocked.rates, policy.public_degraded);
            assert_eq!(blocked.cause, Cause::Minute);
            assert!((1..=60).contains(&blocked.retry_after));
            assert!(!blocked.network);
            scope_presented(1, async {
               assert_eq!(take(Endpoint::Search), Ok(Live));
            })
            .await;
            assert_eq!(store.search_usage(1).browser.minute, 1);

            gate.set_maintenance_cache_only(false).await.unwrap();
            assert_eq!(take(Endpoint::Search).unwrap_err().rates, policy.public);
            policy.public.minute = 2;
            store.index.write().unwrap().saved_limits = Some(policy);
            assert_eq!(take(Endpoint::Search), Ok(Live));
            assert_eq!(take(Endpoint::Search).unwrap_err().rates, policy.public);
            gate.set_maintenance_cache_only(true).await.unwrap();
            assert_eq!(
               take(Endpoint::Search).unwrap_err().rates,
               policy.public_degraded
            );
         })
         .await;
      let panel = store.limits_panel(0);
      let traffic = panel.traffic;
      let live = traffic.tiers[Tier::Public as usize];
      let degraded = traffic.tiers[Tier::PublicDegraded as usize];
      assert_eq!((live.allowed, live.blocked()), (3, 4));
      assert_eq!((degraded.allowed, degraded.blocked()), (5, 3));
      assert_eq!(traffic.tiers[Tier::Standard as usize].allowed, 1);
      assert_eq!(traffic.total().attempts(), 16);
      assert_eq!(panel.events.len(), 7);
      let first = panel.events.last().unwrap();
      assert_eq!(first.endpoint, Endpoint::Hashtag);
      let Trigger::Quota {
         account: None,
         tier: Tier::Public,
         limit,
      } = first.trigger
      else {
         panic!()
      };
      assert_eq!((limit.own.used.minute, limit.rates.minute), (1, 1));
      assert_eq!(panel.market.settings.public.minute, 2);
      assert!(limit.shared.is_none());
   }

   #[test]
   fn free_live_browser_defaults_allow_two_bursts_per_rolling_hour() {
      let rates = Some(SearchLimits::default().public);
      let mut history = Window::default();
      let start = Instant::now();
      for at in [start, start + MINUTE] {
         for _ in 0..15 {
            history.take(at, rates, None).unwrap();
         }
         let limit = history.take(at, rates, None).unwrap_err();
         if at == start {
            assert_eq!((limit.cause, limit.retry_after), (Cause::Minute, 60));
         } else {
            assert_eq!((limit.cause, limit.retry_after), (Cause::Both, 3540));
         }
      }
      let limit = history.take(start + 2 * MINUTE, rates, None).unwrap_err();
      assert_eq!((limit.cause, limit.retry_after), (Cause::Hour, 3480));
      history.take(start + HOUR, rates, None).unwrap();
   }

   #[tokio::test]
   async fn pass_offer_follows_the_refused_tier_even_when_rates_match() {
      let store = PassStore::for_tests(None, &[42], &[], &[]);
      let public = Rates {
         minute: 1,
         hour:   5,
      };
      let paid = Rates {
         minute: 2,
         hour:   12,
      };
      store.index.write().unwrap().saved_limits = Some(SearchLimits {
         public,
         public_degraded: public,
         public_api: public,
         browser_standard: paid,
         ..SearchLimits::default()
      });
      let take = |endpoint, source| store.take_search_with_offer(None, endpoint, source);
      take(Endpoint::Search, Live).unwrap();
      let (limit, offer) = take(Endpoint::Profile, Live).unwrap_err();
      assert_eq!(limit.rates, public);
      assert_eq!(offer, Some(paid));
      take(Endpoint::Search, Degraded).unwrap();
      assert_eq!(take(Endpoint::Quotes, Degraded).unwrap_err().1, None);
      take(Endpoint::Rss, Live).unwrap();
      assert_eq!(take(Endpoint::Mcp, Live).unwrap_err().1, None);
      scope_presented(42, async {
         take(Endpoint::Hashtag, Live).unwrap();
         take(Endpoint::Quotes, Live).unwrap();
         assert_eq!(take(Endpoint::Search, Live).unwrap_err().1, None);
      })
      .await;
      assert_eq!(store.limits_panel(60).events.len(), 4);
   }

   #[test]
   fn sharing_waits_for_the_slowest_window_and_never_spends_on_a_block() {
      let rates = Some(Rates {
         minute: 1,
         hour:   2,
      });
      let start = Instant::now();
      let mut account = Window::default();
      let mut network = Window::default();
      // One request by the pass elsewhere; two earlier ones from this IP.
      account.record(start + 2 * MINUTE);
      network.record(start);
      network.record(start + MINUTE);
      let at = start + 2 * MINUTE + Duration::from_secs(5);
      let blocked = account.take(at, rates, Some(&mut network)).unwrap_err();
      assert_eq!(blocked.cause, Cause::Both);
      assert!(blocked.network);
      assert_eq!(blocked.retry_after, 3475);
      assert_eq!(blocked.waits(), (55, 3475));
      assert_eq!(blocked.own.minute_wait, 55);
      assert_eq!(blocked.own.hour_wait, 0);
      let shared = blocked.shared.unwrap();
      assert_eq!((shared.minute_wait, shared.hour_wait), (0, 3475));
      assert_eq!(shared.used, Rates {
         minute: 0,
         hour:   2,
      });
      assert_eq!(blocked.own.used, Rates {
         minute: 1,
         hour:   1,
      });
      assert_eq!(account.used(at).hour, 1);
      assert_eq!(network.used(at).hour, 2);
      account
         .take(start + HOUR, rates, Some(&mut network))
         .unwrap();
      assert_eq!(account.used(start + HOUR).hour, 2);
      assert_eq!(network.used(start + HOUR).hour, 2);
   }

   #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
   async fn rotating_pass_accounts_does_not_multiply_capacity_on_one_network() {
      let ids: Vec<_> = (1..=32).collect();
      let store = Arc::new(PassStore::for_tests(None, &ids, &[], &[]));
      let mut tasks = JoinSet::new();
      for id in ids {
         let client = ClientKey::from_ip(format!("2001:db8:4::1:{id}").parse().unwrap());
         let store = Arc::clone(&store);
         tasks.spawn(budget::CLIENT.scope(
            client,
            scope_presented(
               id,
               async move { store.take_search(None, Endpoint::Api, Live) },
            ),
         ));
      }
      let outcomes = tasks.join_all().await;
      assert_eq!(outcomes.iter().filter(|r| r.is_ok()).count(), 30);
      assert!(
         outcomes
            .into_iter()
            .filter_map(Result::err)
            .all(|e| e.network)
      );
      let total = store.limits_panel(1).traffic.total();
      assert_eq!(
         (total.allowed, total.blocked(), total.network),
         (30, 2, 2)
      );

      let client = ClientKey::from_ip("2001:db8:4::1".parse().unwrap());
      budget::CLIENT
         .scope(client, async {
            // Guests use a different budget, and an upgrade increases the
            // network cap only on the upgraded pass's requests.
            store.take_search(None, Endpoint::Search, Live).unwrap();
            store
               .index
               .write()
               .unwrap()
               .boosts
               .insert(1, Boosts::from_db(now() + 200, vec![]));
            scope_presented(1, async {
               for _ in 0..30 {
                  store.take_search(None, Endpoint::WebSocket, Live).unwrap();
               }
               assert!(
                  store
                     .take_search(None, Endpoint::Rss, Live)
                     .unwrap_err()
                     .network
               );
            })
            .await;
            scope_presented(2, async {
               assert!(
                  store
                     .take_search(None, Endpoint::Api, Live)
                     .unwrap_err()
                     .network
               );
               // A full shared API window must not affect browser searches.
               for _ in 0..60 {
                  store.take_search(None, Endpoint::Profile, Live).unwrap();
               }
               assert_eq!(
                  store
                     .take_search(None, Endpoint::Search, Live)
                     .unwrap_err()
                     .rates
                     .minute,
                  60
               );
               scope_presented(3, async {
                  let shared = store.take_search(None, Endpoint::Quotes, Live).unwrap_err();
                  assert!(shared.network);
                  assert_eq!(shared.own.used.minute, 0);
                  assert_eq!(shared.shared.unwrap().used.minute, 60);
               })
               .await;
               store.index.write().unwrap().saved_limits = Some(SearchLimits {
                  share_pass_ip: false,
                  ..SearchLimits::default()
               });
               store.take_search(None, Endpoint::Api, Live).unwrap();
            })
            .await;
         })
         .await;
   }

   #[test]
   fn rolling_windows_require_room_in_both_and_refusals_never_extend_the_wait() {
      let rates = Some(SearchLimits::default().standard);
      let mut history = Window::default();
      let start = Instant::now();
      for minute in 0..4 {
         let at = start + minute * MINUTE;
         for _ in 0..30 {
            history.take(at, rates, None).unwrap();
         }
         let blocked = history
            .take(at + Duration::from_millis(100), rates, None)
            .unwrap_err();
         assert_eq!(blocked.retry_after, if minute == 3 { 3420 } else { 60 });
         assert_eq!(blocked.waits(), (60, if minute == 3 { 3420 } else { 0 }));
         assert_eq!(blocked.own.used, history.used(at));
         assert_eq!(
            blocked.cause,
            if minute == 3 {
               Cause::Both
            } else {
               Cause::Minute
            }
         );
      }
      let almost = (start + HOUR).checked_sub(Duration::from_nanos(1)).unwrap();
      let blocked = history.take(almost, rates, None).unwrap_err();
      assert_eq!(blocked.retry_after, 1);
      assert_eq!(blocked.cause, Cause::Hour);
      assert_eq!(blocked.waits(), (0, 1));
      assert_eq!(history.used(almost), Rates {
         minute: 0,
         hour:   120,
      });
      history.take(start + HOUR, rates, None).unwrap();
      assert_eq!(history.used(start + HOUR), Rates {
         minute: 1,
         hour:   91,
      });
      assert_eq!(history.used(start + 2 * HOUR), Rates::default());
   }

   #[test]
   fn lowering_limits_waits_for_enough_history_to_age_out() {
      let mut history = Window::default();
      let start = Instant::now();
      for i in 0..5 {
         history
            .take(
               start + Duration::from_secs(10 * i),
               Some(SearchLimits::default().boost),
               None,
            )
            .unwrap();
      }
      let smaller = Some(Rates {
         minute: 2,
         hour:   4,
      });
      let at = start + Duration::from_secs(41);
      assert_eq!(
         history.take(at, smaller, None).unwrap_err().retry_after,
         3569
      );
      history
         .take(start + HOUR + Duration::from_secs(10), smaller, None)
         .unwrap();
   }

   #[tokio::test]
   async fn signed_in_key_and_listed_addresses_share_one_pass_across_tier_changes() {
      let token = PassStore::test_token();
      let passes = PassStore::for_tests(None, &[1, 2], &[(&token, 2)], &[
         ("192.0.2.1", 2),
         ("192.0.2.2", 2),
         ("192.0.2.2", 1),
      ]);
      let jar = CookieJar::new().add(Cookie::new(SESSION_COOKIE, token));
      let listed = ClientKey::from_ip("192.0.2.1".parse().unwrap());
      let shared = ClientKey::from_ip("192.0.2.2".parse().unwrap());
      budget::CLIENT
         .scope(shared, async {
            // Cookie wins over the address; a verified key wins over both.
            for _ in 0..28 {
               assert_eq!(
                  passes.take_search(Some(&jar), Endpoint::Api, Degraded),
                  Ok(Live)
               );
            }
            scope_presented(1, async {
               passes.take_search(Some(&jar), Endpoint::Api, Live).unwrap()
            })
            .await;
            passes.take_search(None, Endpoint::Mcp, Degraded).unwrap();
            assert_eq!(passes.search_usage(1).api.minute, 2);
         })
         .await;
      budget::CLIENT
         .scope(listed, async {
            passes.take_search(None, Endpoint::Rss, Degraded).unwrap()
         })
         .await;
      scope_presented(2, async {
         passes.take_search(None, Endpoint::WebSocket, Live).unwrap()
      })
      .await;
      assert_eq!(passes.search_usage(2).api.minute, 30);
      assert_eq!(passes.search_usage(2).browser.minute, 0);
      let limited = passes
         .take_search(Some(&jar), Endpoint::Api, Live)
         .unwrap_err();
      for _ in 0..60 {
         assert_eq!(
            passes.take_search(Some(&jar), Endpoint::Search, Degraded),
            Ok(Live)
         );
      }
      assert_eq!(
         passes
            .take_search(Some(&jar), Endpoint::Hashtag, Degraded)
            .unwrap_err()
            .rates
            .minute,
         60
      );
      passes
         .index
         .write()
         .unwrap()
         .boosts
         .insert(2, Boosts::from_db(now() + 100, Vec::new()));
      for _ in 0..30 {
         passes.take_search(Some(&jar), Endpoint::Api, Live).unwrap();
      }
      passes
         .take_search(Some(&jar), Endpoint::Search, Live)
         .unwrap();
      assert_eq!(
         passes
            .take_search(Some(&jar), Endpoint::Api, Live)
            .unwrap_err()
            .rates
            .minute,
         60
      );
      passes.index.write().unwrap().boosts.remove(&2);
      assert_eq!(
         passes
            .take_search(Some(&jar), Endpoint::Api, Live)
            .unwrap_err()
            .rates
            .minute,
         30
      );
      let panel = passes.limits_panel(60);
      assert_eq!(panel.traffic.tiers[Tier::Boost as usize].allowed, 31);
      assert_eq!(panel.events.len(), 4);
      assert_eq!(panel.events[3].trigger, Trigger::Quota {
         account: Some(2),
         tier:    Tier::Standard,
         limit:   limited,
      });
      assert_eq!(panel.events[2].endpoint, Endpoint::Hashtag);
      let Trigger::Quota {
         tier: Tier::Boost,
         limit,
         ..
      } = panel.events[1].trigger
      else {
         panic!()
      };
      assert_eq!(limit.own.used.minute, 60);
      assert_eq!(limit.rates.minute, 60);
   }

   #[tokio::test]
   async fn private_rates_follow_the_active_customer_and_never_other_accounts() {
      let token = PassStore::test_token();
      let passes = PassStore::for_tests(None, &[1, 2], &[(&token, 1)], &[("192.0.2.1", 1)]);
      let jar = CookieJar::new().add(Cookie::new(SESSION_COOKIE, token));
      let custom = SearchOverride {
         limit:   AccountLimit::Custom(Allowances {
            browser: Rates {
               minute: 1000,
               hour:   3000,
            },
            api:     Rates {
               minute: 1,
               hour:   5,
            },
         }),
         through: Some(time::OffsetDateTime::now_utc().date()),
      };
      custom.validate().unwrap();
      passes.index.write().unwrap().overrides.insert(1, custom);
      let address = ClientKey::from_ip("192.0.2.1".parse().unwrap());
      budget::CLIENT
         .scope(address, async {
            for _ in 0..1000 {
               passes
                  .take_search(Some(&jar), Endpoint::Search, Live)
                  .unwrap();
            }
            scope_presented(1, async {
               passes.take_search(None, Endpoint::Api, Live).unwrap()
            })
            .await;
            let block = passes
               .take_search(None, Endpoint::Profile, Live)
               .unwrap_err();
            assert_eq!(block.rates.minute, 1000);
            assert_eq!(
               passes
                  .take_search(None, Endpoint::Rss, Live)
                  .unwrap_err()
                  .rates
                  .minute,
               1
            );
            scope_presented(2, async {
               for _ in 0..30 {
                  passes
                     .take_search(Some(&jar), Endpoint::WebSocket, Live)
                     .unwrap();
               }
               assert_eq!(
                  passes
                     .take_search(None, Endpoint::Api, Live)
                     .unwrap_err()
                     .rates
                     .minute,
                  30
               );
            })
            .await;
            passes
               .index
               .write()
               .unwrap()
               .overrides
               .insert(1, SearchOverride {
                  limit:   AccountLimit::Unlimited,
                  through: None,
               });
            passes.take_search(None, Endpoint::A2a, Live).unwrap();
            passes.take_search(None, Endpoint::Quotes, Live).unwrap();
            passes.index.write().unwrap().paid_until.insert(1, now());
            assert!(passes.account_override(1).is_none());
            passes
               .take_search(Some(&jar), Endpoint::Search, Live)
               .unwrap();
         })
         .await;
      let traffic = passes.limits_panel(0).traffic;
      assert_eq!(traffic.tiers[Tier::Standard as usize].allowed, 30);
      assert_eq!(traffic.tiers[Tier::Custom as usize].allowed, 1001);
      assert_eq!(traffic.tiers[Tier::Unlimited as usize].allowed, 2);
      assert_eq!(traffic.tiers[Tier::Public as usize].allowed, 1);
      assert_eq!(traffic.total().blocked(), 3);
   }

   #[test]
   fn unlimited_keeps_only_the_history_needed_for_any_downgrade() {
      let mut window = Window::default();
      let start = Instant::now();
      for _ in 0..=MAX_CUSTOM_HOUR {
         window.take(start, None, None).unwrap();
      }
      assert_eq!(window.admitted.len(), MAX_CUSTOM_HOUR);
      let rates = Some(Rates {
         minute: 1000,
         hour:   MAX_CUSTOM_HOUR,
      });
      assert_eq!(
         window.take(start + MINUTE, rates, None).unwrap_err().cause,
         Cause::Hour
      );
      window.take(start + HOUR, rates, None).unwrap();
   }

   #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
   async fn concurrent_guests_cannot_overdraw_one_ipv6_allocation() {
      let store = Arc::new(PassStore::for_tests(None, &[], &[], &[]));
      let mut tasks = JoinSet::new();
      for i in 1..=90 {
         let client = ClientKey::from_ip(format!("2001:db8::1:{i}").parse().unwrap());
         let store = Arc::clone(&store);
         tasks.spawn(budget::CLIENT.scope(client, async move {
            store.take_search(None, Endpoint::Search, Live).is_ok()
         }));
      }
      let allowed = store.boost_market().settings.public.minute;
      assert_eq!(
         tasks.join_all().await.into_iter().filter(|&ok| ok).count(),
         allowed
      );
      assert_eq!(
         store.limits_panel(60).traffic.tiers[Tier::Public as usize].blocked(),
         90 - allowed as u64
      );
      let other = ClientKey::from_ip("2001:db8:0:1::1".parse().unwrap());
      budget::CLIENT
         .scope(other, async {
            store.take_search(None, Endpoint::Search, Live).unwrap()
         })
         .await;
   }
}
