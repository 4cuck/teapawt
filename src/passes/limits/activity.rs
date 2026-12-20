//! Local quota decisions before an upstream fetch. Cached Quotes skip this
//! check.

use std::{
   collections::VecDeque,
   time::Instant,
};

use time::OffsetDateTime;

use super::{
   HOUR,
   Limited,
};
use crate::error::Throttle;

pub const RECENT_429S: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tier {
   Public,
   PublicDegraded,
   Standard,
   Boost,
   Custom,
   Unlimited,
}

impl Tier {
   pub const ALL: [Self; 6] = [
      Self::Public,
      Self::PublicDegraded,
      Self::Standard,
      Self::Boost,
      Self::Custom,
      Self::Unlimited,
   ];

   pub const fn label(self) -> &'static str {
      match self {
         Self::Public => "Public · live",
         Self::PublicDegraded => "Public · degraded",
         Self::Standard => "Standard",
         Self::Boost => "Search Boost",
         Self::Custom => "Custom",
         Self::Unlimited => "Unlimited",
      }
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Group {
   Browser,
   Api,
}

impl Group {
   pub const ALL: [Self; 2] = [Self::Browser, Self::Api];

   pub const fn label(self) -> &'static str {
      match self {
         Self::Browser => "Browser",
         Self::Api => "API",
      }
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
   Browser,
   Api,
   WebSocket,
   Rss,
   Agent,
}

impl Channel {
   pub const ALL: [Self; 5] = [
      Self::Browser,
      Self::Api,
      Self::WebSocket,
      Self::Rss,
      Self::Agent,
   ];

   pub const fn label(self) -> &'static str {
      match self {
         Self::Browser => "Browser",
         Self::Api => "HTTP API",
         Self::WebSocket => "WebSocket",
         Self::Rss => "Search RSS",
         Self::Agent => "MCP / A2A",
      }
   }

   pub const fn code(self) -> &'static str {
      match self {
         Self::Browser => "browser",
         Self::Api => "api",
         Self::WebSocket => "websocket",
         Self::Rss => "rss",
         Self::Agent => "agent",
      }
   }

   pub const fn group(self) -> Group {
      match self {
         Self::Browser => Group::Browser,
         Self::Api | Self::WebSocket | Self::Rss | Self::Agent => Group::Api,
      }
   }
}

/// Only route templates, never the caller's path, query, handle or key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Endpoint {
   Search,
   Hashtag,
   Profile,
   Quotes,
   Api,
   WebSocket,
   // Community search has no quota decisions, but can still receive an
   // upstream or socket 429. Keep those distinct from live searches.
   CommunityApi,
   CommunityWebSocket,
   Rss,
   ProfileRss,
   Mcp,
   A2a,
}

impl Endpoint {
   pub const fn channel(self) -> Channel {
      match self {
         Self::Search | Self::Hashtag | Self::Profile | Self::Quotes => Channel::Browser,
         Self::Api | Self::CommunityApi => Channel::Api,
         Self::WebSocket | Self::CommunityWebSocket => Channel::WebSocket,
         Self::Rss | Self::ProfileRss => Channel::Rss,
         Self::Mcp | Self::A2a => Channel::Agent,
      }
   }

   pub const fn path(self) -> &'static str {
      match self {
         Self::Search => "/search",
         Self::Hashtag => "/hashtag/{tag}",
         Self::Profile => "/{user}/search",
         Self::Quotes => "/{user}/status/{id}/quotes",
         Self::Api => "/api/search",
         Self::WebSocket => "/api/ws · search",
         Self::CommunityApi => "/api/communities/search",
         Self::CommunityWebSocket => "/api/ws · community_search",
         Self::Rss => "/search/rss",
         Self::ProfileRss => "/{user}/search/rss",
         Self::Mcp => "/mcp · search",
         Self::A2a => "/a2a · search",
      }
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cause {
   Minute,
   Hour,
   Both,
}

impl Cause {
   pub const fn code(self) -> &'static str {
      match self {
         Self::Minute => "minute",
         Self::Hour => "hour",
         Self::Both => "both",
      }
   }

   pub const fn label(self) -> &'static str {
      match self {
         Self::Minute => "Minute only",
         Self::Hour => "Hour only",
         Self::Both => "Minute + hour",
      }
   }

   pub const fn message(self) -> &'static str {
      match self {
         Self::Minute => "Per-minute search limit reached",
         Self::Hour => "Hourly search limit reached",
         Self::Both => "Minute and hourly search limits reached",
      }
   }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Activity {
   pub allowed:     u64,
   pub minute_only: u64,
   pub hour_only:   u64,
   pub both:        u64,
   /// Subset of the above blocks decided by the shared network allowance.
   pub network:     u64,
}

impl Activity {
   pub const fn blocked(self) -> u64 {
      self.minute_only + self.hour_only + self.both
   }

   pub const fn attempts(self) -> u64 {
      self.allowed + self.blocked()
   }

   fn record(&mut self, decision: Result<(), Limited>) {
      match decision {
         Ok(()) => self.allowed += 1,
         Err(limit) => {
            self.network += u64::from(limit.network);
            match limit.cause {
               Cause::Minute => self.minute_only += 1,
               Cause::Hour => self.hour_only += 1,
               Cause::Both => self.both += 1,
            }
         },
      }
   }

   fn add(&mut self, other: Self) {
      self.allowed += other.allowed;
      self.minute_only += other.minute_only;
      self.hour_only += other.hour_only;
      self.both += other.both;
      self.network += other.network;
   }
}

#[derive(Clone, Copy, Default)]
pub struct Traffic {
   pub tiers:    [Activity; Tier::ALL.len()],
   pub channels: [Activity; Channel::ALL.len()],
   /// Final 429s from other layers are not additional quota decisions.
   pub other:    [u64; Throttle::ALL.len()],
}

impl Traffic {
   fn record(&mut self, tier: Tier, channel: Channel, decision: Result<(), Limited>) {
      self.tiers[tier as usize].record(decision);
      self.channels[channel as usize].record(decision);
   }

   pub fn total(&self) -> Activity {
      let mut total = Activity::default();
      for row in self.tiers {
         total.add(row);
      }
      total
   }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
   Quota {
      account: Option<i64>,
      tier:    Tier,
      limit:   Limited,
   },
   Other {
      cause:       Throttle,
      retry_after: Option<u64>,
   },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Search429 {
   pub at:       OffsetDateTime,
   pub endpoint: Endpoint,
   pub trigger:  Trigger,
}

pub(super) struct Log {
   start:    Instant,
   lifetime: Traffic,
   recent:   VecDeque<(u64, Traffic)>,
   events:   VecDeque<(u64, Search429)>,
}

impl Default for Log {
   fn default() -> Self {
      Self {
         start:    Instant::now(),
         lifetime: Traffic::default(),
         recent:   VecDeque::new(),
         events:   VecDeque::new(),
      }
   }
}

impl Log {
   fn bucket(&mut self, second: u64) -> &mut Traffic {
      if self.recent.back().is_none_or(|&(at, _)| at != second) {
         while self
            .recent
            .front()
            .is_some_and(|&(at, _)| second - at >= HOUR.as_secs())
         {
            self.recent.pop_front();
         }
         self.expire_events(second);
         self.recent.push_back((second, Traffic::default()));
      }
      &mut self.recent.back_mut().unwrap().1
   }

   pub(super) fn record(
      &mut self,
      now: Instant,
      tier: Tier,
      account: Option<i64>,
      endpoint: Endpoint,
      decision: Result<(), Limited>,
   ) {
      let second = now.duration_since(self.start).as_secs();
      let channel = endpoint.channel();
      self.bucket(second).record(tier, channel, decision);
      self.lifetime.record(tier, channel, decision);
      if let Err(limit) = decision {
         self.push(second, endpoint, Trigger::Quota {
            account,
            tier,
            limit,
         });
      }
   }

   pub(super) fn other(
      &mut self,
      now: Instant,
      endpoint: Endpoint,
      cause: Throttle,
      retry_after: Option<u64>,
   ) {
      let second = now.duration_since(self.start).as_secs();
      self.bucket(second).other[cause as usize] += 1;
      self.lifetime.other[cause as usize] += 1;
      self.push(second, endpoint, Trigger::Other { cause, retry_after });
   }

   fn push(&mut self, second: u64, endpoint: Endpoint, trigger: Trigger) {
      if self.events.len() == RECENT_429S {
         self.events.pop_front();
      }
      self.events.push_back((second, Search429 {
         at: OffsetDateTime::now_utc(),
         endpoint,
         trigger,
      }));
   }

   fn expire_events(&mut self, second: u64) {
      while self
         .events
         .front()
         .is_some_and(|&(at, _)| second - at >= HOUR.as_secs())
      {
         self.events.pop_front();
      }
   }

   /// Even "since restart" never discloses more than an hour of examples.
   /// Expiry uses monotonic time, just like enforcement, not the UTC label.
   pub(super) fn events(&mut self, now: Instant, minutes: u32) -> Vec<Search429> {
      let second = now.duration_since(self.start).as_secs();
      self.expire_events(second);
      self
         .events
         .iter()
         .rev()
         .take_while(|(at, _)| minutes == 0 || second - at < u64::from(minutes) * 60)
         .map(|(_, event)| *event)
         .collect()
   }

   /// Zero is the entire process lifetime. Idle time must age buckets out
   /// even if no subsequent search has arrived to prune the deque.
   pub(super) fn snapshot(&self, now: Instant, minutes: u32) -> Traffic {
      if minutes == 0 {
         return self.lifetime;
      }
      let second = now.duration_since(self.start).as_secs();
      let mut total = Traffic::default();
      for (at, traffic) in self.recent.iter().rev() {
         if second - at >= u64::from(minutes) * 60 {
            break;
         }
         for (sum, row) in total.tiers.iter_mut().zip(traffic.tiers) {
            sum.add(row);
         }
         for (sum, row) in total.channels.iter_mut().zip(traffic.channels) {
            sum.add(row);
         }
         for (sum, n) in total.other.iter_mut().zip(traffic.other) {
            *sum += n;
         }
      }
      total
   }
}

#[cfg(test)]
mod tests {
   use std::time::Duration;

   use super::*;
   use crate::passes::limits::{
      SearchLimits,
      WindowState,
   };

   #[test]
   fn windows_expire_while_idle_and_each_check_counts_once_in_each_breakdown() {
      let mut log = Log::default();
      let start = log.start;
      log.record(start, Tier::Unlimited, Some(1), Endpoint::Search, Ok(()));
      for cause in [Cause::Minute, Cause::Hour, Cause::Both] {
         log.record(
            start + Duration::from_secs(70),
            Tier::Custom,
            Some(2),
            Endpoint::Api,
            Err(Limited {
               cause,
               rates: SearchLimits::default().standard,
               network: cause == Cause::Minute,
               retry_after: 1,
               own: WindowState {
                  used:        SearchLimits::default().standard,
                  minute_wait: u64::from(cause != Cause::Hour),
                  hour_wait:   u64::from(cause != Cause::Minute),
               },
               shared: None,
            }),
         );
      }
      let at = start + Duration::from_secs(90);
      let recent = log.snapshot(at, 1);
      assert_eq!(recent.total(), Activity {
         allowed:     0,
         minute_only: 1,
         hour_only:   1,
         both:        1,
         network:     1,
      });
      assert_eq!(recent.channels[Channel::Api as usize].blocked(), 3);
      assert_eq!(log.snapshot(at, 15).total().attempts(), 4);
      assert_eq!(log.snapshot(at + HOUR, 60).total().attempts(), 0);
      assert_eq!(log.snapshot(at + HOUR, 0).total().attempts(), 4);
      log.record(at + HOUR, Tier::Public, None, Endpoint::Rss, Ok(()));
      assert_eq!(log.recent.len(), 1);
      assert_eq!(log.snapshot(at + HOUR, 0).total().attempts(), 5);
   }

   #[test]
   fn examples_are_bounded_newest_first_and_never_count_as_extra_checks() {
      let mut log = Log::default();
      let start = log.start;
      for _ in 0..RECENT_429S {
         log.other(start, Endpoint::Search, Throttle::Challenge, Some(60));
      }
      let later = start + Duration::from_secs(60);
      log.other(later, Endpoint::WebSocket, Throttle::Socket, Some(1));
      let events = log.events(later, 0);
      assert_eq!(events.len(), RECENT_429S);
      assert_eq!(events[0].endpoint, Endpoint::WebSocket);
      assert_eq!(log.events(later, 1), events[..1]);
      let total = log.snapshot(later, 15);
      assert_eq!(
         total.other[Throttle::Challenge as usize],
         RECENT_429S as u64
      );
      assert_eq!(total.other[Throttle::Socket as usize], 1);
      assert_eq!(total.total().attempts(), 0);
      assert!(log.events(later + HOUR, 0).is_empty());
      assert!(log.events.is_empty());
      assert_eq!(
         log.snapshot(later + HOUR, 60).other[Throttle::Socket as usize],
         0
      );
      assert_eq!(
         log.snapshot(later + HOUR, 0).other[Throttle::Socket as usize],
         1
      );
   }
}
