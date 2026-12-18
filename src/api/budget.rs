//! Per-client budget for authenticated upstream calls.
//!
//! Charged where teapawt spends X API quota, so cache hits, media proxying and
//! static assets are free without being listed anywhere. Every tier must admit
//! the call, so a crawler settles onto the slowest refill while a reader stays
//! in the fastest.

use std::{
   collections::HashMap,
   future::Future,
   net::IpAddr,
   sync::Arc,
   time::{
      Duration,
      Instant,
   },
};

use axum::http::HeaderMap;
use tokio::sync::Mutex;

#[derive(Clone, Copy)]
pub struct Tier {
   pub refill_per_sec: f64,
   pub capacity:       f64,
}

/// Widening horizons. The tightest tier decides.
pub type Tiers = [Tier; 3];

/// Every upstream call, when `clientBudget` is on.
pub const READER_TIERS: Tiers = [
   Tier {
      refill_per_sec: 5.0,
      capacity:       100.0,
   },
   Tier {
      refill_per_sec: 1.0,
      capacity:       300.0,
   },
   Tier {
      refill_per_sec: 0.25,
      capacity:       1000.0,
   },
];

/// Retweeter lists, always on. Every post page links one, and a crawler
/// that follows them all spent more of X's quota than any page readers
/// open: `Retweeters` peaked at 8,000 calls a minute. A reader paging
/// through a few lists stays well inside this.
pub const LIST_PAGE_TIERS: Tiers = [
   Tier {
      refill_per_sec: 0.5,
      capacity:       20.0,
   },
   Tier {
      refill_per_sec: 0.1,
      capacity:       60.0,
   },
   Tier {
      refill_per_sec: 0.02,
      capacity:       150.0,
   },
];

const IDLE_EVICTION: Duration = Duration::from_secs(600);

/// Reaching this evicts the coldest entries, so a caller cycling through
/// addresses cannot turn the map itself into a memory attack.
const MAX_CLIENTS: usize = 0x8000;

/// Sweeping is O(n), so a timer rather than a per-insert threshold, which a
/// flood of new keys would make quadratic.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

struct Buckets {
   tokens: [f64; 3],
   seen:   Instant,
}

impl Buckets {
   fn new(tiers: &Tiers) -> Self {
      Self {
         tokens: tiers.map(|tier| tier.capacity),
         seen:   Instant::now(),
      }
   }

   fn refund(&mut self, cost: f64, tiers: &Tiers) {
      for (tokens, tier) in self.tokens.iter_mut().zip(tiers) {
         *tokens = (*tokens + cost).min(tier.capacity);
      }
   }

   fn try_spend(&mut self, cost: f64, now: Instant, tiers: &Tiers) -> bool {
      let elapsed = now.duration_since(self.seen).as_secs_f64();
      self.seen = now;

      for (tokens, tier) in self.tokens.iter_mut().zip(tiers) {
         *tokens = tier
            .refill_per_sec
            .mul_add(elapsed, *tokens)
            .min(tier.capacity);
      }

      if self.tokens.iter().any(|tokens| *tokens < cost) {
         return false;
      }
      for tokens in &mut self.tokens {
         *tokens -= cost;
      }

      true
   }
}

#[derive(Clone)]
#[expect(
   clippy::module_name_repetitions,
   reason = "ClientBudget reads better than Budget at its call sites"
)]
pub struct ClientBudget {
   clients: Arc<Mutex<Clients>>,
   enabled: bool,
   tiers:   &'static Tiers,
}

struct Clients {
   buckets:    HashMap<ClientKey, Buckets>,
   last_sweep: Instant,
}

impl Clients {
   fn evict(&mut self, now: Instant) {
      if now.duration_since(self.last_sweep) < SWEEP_INTERVAL && self.buckets.len() < MAX_CLIENTS {
         return;
      }
      self.last_sweep = now;
      self
         .buckets
         .retain(|_, buckets| now.duration_since(buckets.seen) < IDLE_EVICTION);

      if self.buckets.len() <= MAX_CLIENTS {
         return;
      }
      let mut seen = self
         .buckets
         .iter()
         .map(|(key, buckets)| (buckets.seen, key.clone()))
         .collect::<Vec<_>>();
      seen.sort_unstable_by_key(|&(seen, _)| seen);
      for (_, key) in seen
         .into_iter()
         .take(self.buckets.len() - MAX_CLIENTS * 3 / 4)
      {
         self.buckets.remove(&key);
      }
   }
}

/// A caller, narrowed to the IPv6 /64 so that rotating within one allocation
/// does not hand out a fresh budget per request.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct ClientKey(String);

impl ClientKey {
   #[must_use]
   pub fn as_str(&self) -> &str {
      &self.0
   }

   #[must_use]
   pub fn from_ip(ip: IpAddr) -> Self {
      // Match the pass whitelist. IPv4-mapped addresses are individual IPv4
      // clients, not one shared IPv6 /64 for every such connection.
      match ip.to_canonical() {
         IpAddr::V4(v4) => Self(v4.to_string()),
         IpAddr::V6(v6) => {
            let [one, two, three, four, ..] = v6.segments();
            Self(format!("{one:x}:{two:x}:{three:x}:{four:x}::/64"))
         },
      }
   }
}

tokio::task_local! {
   /// The caller of the request being served, if a trusted proxy named one.
   pub static CLIENT: ClientKey;
   /// Whether the current request holds an active paid search pass (via its
   /// signed-in cookie or a whitelisted IP address).
   pub static SEARCH_PASS: bool;
}

/// A spawned task starts with an empty task-local scope, so anything reaching
/// the API from `tokio::spawn` or a `JoinSet` must wrap its future in this or
/// those calls go unbilled and lose their search-pass tier.
pub fn scoped<F>(fut: F) -> impl Future<Output = F::Output>
where
   F: Future,
{
   let client = current_client();
   let search_pass = has_search_pass();
   async move {
      let fut = async move {
         if search_pass {
            SEARCH_PASS.scope(true, fut).await
         } else {
            fut.await
         }
      };
      match client {
         Some(client) => CLIENT.scope(client, fut).await,
         None => fut.await,
      }
   }
}

#[must_use]
pub fn current_client() -> Option<ClientKey> {
   CLIENT.try_with(Clone::clone).ok()
}

/// Whether the current request is admitted by a paid search pass.
#[must_use]
pub fn has_search_pass() -> bool {
   SEARCH_PASS.try_with(|pass| *pass).unwrap_or(false)
}

/// The socket peer is the only address a caller cannot choose, so it wins
/// unless the peer is a configured proxy.
///
/// `X-Forwarded-For` is read right to left because nginx's
/// `$proxy_add_x_forwarded_for` appends rather than replaces, leaving the
/// leftmost entry attacker-controlled.
#[must_use]
pub fn client_from(peer: IpAddr, headers: &HeaderMap, trusted: &[IpAddr]) -> ClientKey {
   if !trusted.contains(&peer) {
      return ClientKey::from_ip(peer);
   }

   let forwarded = headers
      .get("x-forwarded-for")
      .and_then(|value| value.to_str().ok())
      .into_iter()
      .flat_map(|value| value.rsplit(','))
      .filter_map(|entry| entry.trim().parse::<IpAddr>().ok())
      .find(|address| !trusted.contains(address));

   ClientKey::from_ip(forwarded.unwrap_or(peer))
}

impl ClientBudget {
   #[must_use]
   pub fn new(enabled: bool) -> Self {
      Self::with_tiers(enabled, &READER_TIERS)
   }

   #[must_use]
   pub fn with_tiers(enabled: bool, tiers: &'static Tiers) -> Self {
      Self {
         clients: Arc::new(Mutex::new(Clients {
            buckets:    HashMap::new(),
            last_sweep: Instant::now(),
         })),
         enabled,
         tiers,
      }
   }

   /// Charging happens before a session is acquired, so every path that fails
   /// between the two has to come back here or the caller pays for nothing.
   pub async fn refund(&self, client: &ClientKey, cost: f64) {
      if !self.enabled {
         return;
      }

      let mut clients = self.clients.lock().await;
      if let Some(buckets) = clients.buckets.get_mut(client) {
         buckets.refund(cost, self.tiers);
      }
   }

   pub async fn try_spend(&self, client: &ClientKey, cost: f64) -> bool {
      if !self.enabled {
         return true;
      }

      let now = Instant::now();
      let mut clients = self.clients.lock().await;

      if let Some(buckets) = clients.buckets.get_mut(client) {
         return buckets.try_spend(cost, now, self.tiers);
      }

      clients.evict(now);
      clients
         .buckets
         .entry(client.clone())
         .or_insert_with(|| Buckets::new(self.tiers))
         .try_spend(cost, now, self.tiers)
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn mapped_ipv4_clients_keep_their_own_network_budgets() {
      let key = |ip: &str| ClientKey::from_ip(ip.parse().unwrap());
      assert_eq!(key("192.0.2.1"), key("::ffff:192.0.2.1"));
      assert_ne!(key("::ffff:192.0.2.1"), key("::ffff:192.0.2.2"));
   }

   #[tokio::test]
   async fn list_pages_run_dry_long_before_reader_pages() {
      let reader = ClientBudget::new(true);
      let lists = ClientBudget::with_tiers(true, &LIST_PAGE_TIERS);
      let client = ClientKey::from_ip("203.0.113.9".parse().unwrap());

      let mut listed = 0;
      while lists.try_spend(&client, 1.0).await {
         listed += 1;
      }
      assert_eq!(listed, 20);
      assert!(reader.try_spend(&client, 1.0).await);

      lists.refund(&client, 1.0).await;
      assert!(lists.try_spend(&client, 1.0).await);
      assert!(!lists.try_spend(&client, 1.0).await);

      let other = ClientKey::from_ip("198.51.100.4".parse().unwrap());
      assert!(lists.try_spend(&other, 1.0).await);
   }
}
