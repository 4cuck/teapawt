//! In-flight request coalescing (singleflight) and short-TTL negative caching.
//!
//! Two protections sit in front of upstream X calls inside [`super::PageStore`]:
//!
//! 1. **Singleflight ([`FlightTable`]):** When multiple concurrent requests
//!    miss Postgres for the same X resource at the same moment (viral tweets,
//!    popular profiles across 7 hostnames, crawler bursts), only one leader
//!    calls X. Followers await the leader's packed result without consuming
//!    extra account quota. If the leader is cancelled (client disconnect), an
//!    RAII guard removes the slot so followers fall through cleanly without
//!    ever deadlocking.
//! 2. **Negative cache ([`NegativeCache`]):** Deterministic terminal responses
//!    from X (`UserNotFound`, `UserSuspended`, `ProtectedUser`, `TweetNotFound`,
//!    `NotFound`, `SearchDenylisted`) are remembered in memory for a few
//!    minutes so repeated hits to deleted tweets or dead handles do not keep
//!    spending X account quota. Transient and quota errors are never stored.

use std::{
   collections::HashMap,
   iter,
   sync::{
      Arc,
      Mutex,
      PoisonError,
   },
};

use serde::Serialize;
use tokio::sync::watch;

use crate::error::Error;

const SHARDS: usize = 64;
/// Deterministic terminal X errors are remembered for this long (5 minutes).
pub const NEGATIVE_TTL: i64 = 5 * 60;
/// Cap per shard (64 * 2,048 = 131,072 entries max, ~10 MB RAM ceiling).
const MAX_NEGATIVE_PER_SHARD: usize = 2048;

fn shard_index(key: &str) -> usize {
   let mut hash = 0xCBF2_9CE4_8422_2325_u64;
   for byte in key.bytes() {
      hash ^= u64::from(byte);
      hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
   }
   usize::try_from(hash % (SHARDS as u64)).unwrap_or(0)
}

/// A deterministic terminal X error that can be cloned and cached briefly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NegativeError {
   NotFound(String),
   UserNotFound(String),
   UserSuspended(String),
   TweetNotFound(String),
   ProtectedUser(String),
   SearchDenylisted,
}

impl NegativeError {
   /// Extract a cacheable terminal error, or `None` for transient/quota/local
   /// errors that must never be cached.
   pub fn from_error(err: &Error) -> Option<Self> {
      match err {
         Error::NotFound(msg) => Some(Self::NotFound(msg.clone())),
         Error::UserNotFound(msg) => Some(Self::UserNotFound(msg.clone())),
         Error::UserSuspended(msg) => Some(Self::UserSuspended(msg.clone())),
         Error::TweetNotFound(msg) => Some(Self::TweetNotFound(msg.clone())),
         Error::ProtectedUser(msg) => Some(Self::ProtectedUser(msg.clone())),
         Error::SearchDenylisted => Some(Self::SearchDenylisted),
         _ => None,
      }
   }

   pub fn into_error(self) -> Error {
      match self {
         Self::NotFound(msg) => Error::NotFound(msg),
         Self::UserNotFound(msg) => Error::UserNotFound(msg),
         Self::UserSuspended(msg) => Error::UserSuspended(msg),
         Self::TweetNotFound(msg) => Error::TweetNotFound(msg),
         Self::ProtectedUser(msg) => Error::ProtectedUser(msg),
         Self::SearchDenylisted => Error::SearchDenylisted,
      }
   }
}

/// Error kind broadcast to concurrent followers waiting on an in-flight call.
#[derive(Clone, Debug)]
pub enum SharedError {
   Negative(NegativeError),
   RateLimited,
   IpThrottled,
   NoSessions,
   AccountRefused,
   NotAttested,
   UpstreamForbidden,
   TransientUpstream,
}

impl SharedError {
   pub fn from_error(err: &Error) -> Option<Self> {
      if let Some(neg) = NegativeError::from_error(err) {
         return Some(Self::Negative(neg));
      }
      match err {
         Error::RateLimited => Some(Self::RateLimited),
         Error::IpThrottled => Some(Self::IpThrottled),
         Error::NoSessions => Some(Self::NoSessions),
         Error::AccountRefused => Some(Self::AccountRefused),
         Error::NotAttested => Some(Self::NotAttested),
         Error::UpstreamForbidden => Some(Self::UpstreamForbidden),
         Error::TransientUpstream => Some(Self::TransientUpstream),
         _ => None,
      }
   }

   pub fn into_error(self) -> Error {
      match self {
         Self::Negative(neg) => neg.into_error(),
         Self::RateLimited => Error::RateLimited,
         Self::IpThrottled => Error::IpThrottled,
         Self::NoSessions => Error::NoSessions,
         Self::AccountRefused => Error::AccountRefused,
         Self::NotAttested => Error::NotAttested,
         Self::UpstreamForbidden => Error::UpstreamForbidden,
         Self::TransientUpstream => Error::TransientUpstream,
      }
   }
}

/// Outcome delivered from a singleflight leader to waiting followers.
#[derive(Clone, Debug)]
pub enum FlightOutcome {
   /// JSON shared by the callers waiting on this key.
   Bytes(Arc<Vec<u8>>),
   /// Shared upstream error (terminal or rate-limit/transient).
   Err(SharedError),
}

type FlightMap = HashMap<String, watch::Sender<Option<FlightOutcome>>>;

/// Sharded singleflight coalescer.
pub struct FlightTable {
   shards: Arc<[Mutex<FlightMap>]>,
}

impl Default for FlightTable {
   fn default() -> Self {
      Self {
         shards: iter::repeat_with(Mutex::default).take(SHARDS).collect(),
      }
   }
}

pub enum FlightRole {
   Leader(FlightLeader),
   Follower(watch::Receiver<Option<FlightOutcome>>),
}

/// RAII handle held by the singleflight leader.
///
/// Removes the in-flight key on drop whether the leader finished, errored,
/// panicked, or was cancelled by a client disconnect.
pub struct FlightLeader {
   shards: Arc<[Mutex<FlightMap>]>,
   shard:  usize,
   key:    String,
   tx:     Option<watch::Sender<Option<FlightOutcome>>>,
}

impl FlightLeader {
   /// The common case is one caller. Do not build a second copy of the row
   /// or serialize it on the request thread unless someone needs that copy.
   pub fn finish_value<T: Serialize>(self, value: impl FnOnce() -> T) {
      self.finish_with(|| {
         serde_json::to_vec(&value())
            .ok()
            .map(|bytes| FlightOutcome::Bytes(Arc::new(bytes)))
      });
   }

   pub fn finish_error(self, error: &Error) {
      self.finish_with(|| SharedError::from_error(error).map(FlightOutcome::Err));
   }

   fn finish_with(mut self, make: impl FnOnce() -> Option<FlightOutcome>) {
      // Detach before checking the count: otherwise a follower could join
      // between a zero count and removal. Never serialize under the lock.
      self.remove_slot();
      if let Some(tx) = self.tx.take()
         && tx.receiver_count() > 0
         && let Some(outcome) = make()
      {
         let _ = tx.send(Some(outcome));
      }
   }

   fn remove_slot(&self) {
      let Some(tx) = &self.tx else {
         return;
      };
      let mut map = self.shards[self.shard]
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      if let Some(existing) = map.get(&self.key)
         && existing.same_channel(tx)
      {
         map.remove(&self.key);
      }
   }
}

impl Drop for FlightLeader {
   fn drop(&mut self) {
      self.remove_slot();
   }
}

impl FlightTable {
   /// Join an in-flight call for `key`, or become the leader responsible for
   /// executing it.
   pub fn enter(&self, key: String) -> FlightRole {
      let shard = shard_index(&key);
      let mut map = self.shards[shard]
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      if let Some(existing) = map.get(&key) {
         return FlightRole::Follower(existing.subscribe());
      }
      let (tx, _rx) = watch::channel(None);
      map.insert(key.clone(), tx.clone());
      drop(map);
      FlightRole::Leader(FlightLeader {
         shards: Arc::clone(&self.shards),
         shard,
         key,
         tx: Some(tx),
      })
   }
}

/// Wait for a singleflight leader's outcome. Returns `None` if the leader was
/// cancelled before producing a result (so the caller should run its own fetch).
pub async fn await_flight(
   mut rx: watch::Receiver<Option<FlightOutcome>>,
) -> Option<FlightOutcome> {
   loop {
      if let Some(outcome) = rx.borrow().clone() {
         return Some(outcome);
      }
      if rx.changed().await.is_err() {
         return rx.borrow().clone();
      }
   }
}

struct NegativeEntry {
   error:   NegativeError,
   expires: i64,
}

/// Bounded in-memory negative cache for deterministic terminal X errors.
pub struct NegativeCache {
   shards: Box<[Mutex<HashMap<String, NegativeEntry>>]>,
}

impl Default for NegativeCache {
   fn default() -> Self {
      Self {
         shards: iter::repeat_with(Mutex::default).take(SHARDS).collect(),
      }
   }
}

impl NegativeCache {
   pub fn get(&self, key: &str, now: i64) -> Option<Error> {
      let mut map = self.shards[shard_index(key)]
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let expired = match map.get(key) {
         Some(entry) if entry.expires > now => return Some(entry.error.clone().into_error()),
         Some(_) => true,
         None => false,
      };
      if expired {
         map.remove(key);
      }
      None
   }

   pub fn put(&self, key: &str, err: &Error, now: i64) {
      let Some(neg) = NegativeError::from_error(err) else {
         return;
      };
      let mut map = self.shards[shard_index(key)]
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      if map.len() >= MAX_NEGATIVE_PER_SHARD && !map.contains_key(key) {
         map.retain(|_, entry| entry.expires > now);
         if map.len() >= MAX_NEGATIVE_PER_SHARD {
            // Drop an arbitrary entry to keep memory strictly bounded.
            if let Some(victim) = map.keys().next().cloned() {
               map.remove(&victim);
            }
         }
      }
      map.insert(
         key.to_owned(),
         NegativeEntry {
            error:   neg,
            expires: now + NEGATIVE_TTL,
         },
      );
   }

   pub fn clear(&self, key: &str) {
      let mut map = self.shards[shard_index(key)]
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      map.remove(key);
   }

   pub fn prune(&self, now: i64) -> usize {
      let mut left = 0;
      for shard in &self.shards {
         let mut map = shard.lock().unwrap_or_else(PoisonError::into_inner);
         map.retain(|_, entry| entry.expires > now);
         left += map.len();
      }
      left
   }
}

#[cfg(test)]
mod tests {
   use std::sync::atomic::{
      AtomicUsize,
      Ordering,
   };

   use tokio::sync::Barrier;

   use super::*;

   #[tokio::test]
   async fn concurrent_callers_coalesce_into_one_upstream_call() {
      let table = Arc::new(FlightTable::default());
      let calls = Arc::new(AtomicUsize::new(0));
      let joined = Arc::new(Barrier::new(8));
      let mut handles = Vec::new();
      for _ in 0..8 {
         let table = Arc::clone(&table);
         let calls = Arc::clone(&calls);
         let joined = Arc::clone(&joined);
         handles.push(tokio::spawn(async move {
            let role = table.enter("thread|42".to_owned());
            joined.wait().await;
            match role {
               FlightRole::Leader(leader) => {
                  calls.fetch_add(1, Ordering::SeqCst);
                  leader.finish_value(|| "hello");
                  "hello".to_owned()
               },
               FlightRole::Follower(rx) => {
                  match await_flight(rx).await {
                     Some(FlightOutcome::Bytes(bytes)) => serde_json::from_slice(&bytes).unwrap(),
                     other => panic!("unexpected outcome: {other:?}"),
                  }
               },
            }
         }));
      }
      for handle in handles {
         assert_eq!(handle.await.unwrap(), "hello");
      }
      assert_eq!(calls.load(Ordering::SeqCst), 1);
   }

   #[test]
   fn no_row_is_built_for_a_solo_caller_or_a_disconnected_follower() {
      let table = FlightTable::default();
      for disconnected in [false, true] {
         let FlightRole::Leader(leader) = table.enter("solo".to_owned()) else {
            panic!("finished slot was not released");
         };
         if disconnected {
            let FlightRole::Follower(rx) = table.enter("solo".to_owned()) else {
               panic!("expected follower");
            };
            drop(rx);
         }
         leader.finish_value(|| -> String { panic!("unnecessary row copy") });
      }
   }

   #[tokio::test]
   async fn a_shared_error_reaches_followers_and_releases_the_slot() {
      let table = FlightTable::default();
      let FlightRole::Leader(leader) = table.enter("test".to_owned()) else {
         panic!("expected leader");
      };
      let FlightRole::Follower(rx) = table.enter("test".to_owned()) else {
         panic!("expected follower");
      };
      leader.finish_error(&Error::TransientUpstream);
      assert!(matches!(
         await_flight(rx).await,
         Some(FlightOutcome::Err(SharedError::TransientUpstream))
      ));
      assert!(matches!(
         table.enter("test".to_owned()),
         FlightRole::Leader(_)
      ));
   }

   #[tokio::test]
   async fn a_denial_is_shared_with_waiters_but_never_negative_cached() {
      let table = FlightTable::default();
      let FlightRole::Leader(leader) = table.enter("denied".to_owned()) else {
         unreachable!()
      };
      let FlightRole::Follower(rx) = table.enter("denied".to_owned()) else {
         unreachable!()
      };
      leader.finish_error(&Error::UpstreamForbidden);
      assert!(matches!(
         await_flight(rx).await,
         Some(FlightOutcome::Err(SharedError::UpstreamForbidden))
      ));
      assert!(NegativeError::from_error(&Error::UpstreamForbidden).is_none());
   }

   #[tokio::test]
   async fn cancelled_leader_unblocks_follower_without_hanging() {
      let table = FlightTable::default();
      let FlightRole::Leader(leader) = table.enter("tweet|99".to_owned()) else {
         panic!("expected leader");
      };
      let FlightRole::Follower(rx) = table.enter("tweet|99".to_owned()) else {
         panic!("expected follower");
      };
      drop(leader);
      assert!(await_flight(rx).await.is_none());
      // Slot is now free for a new leader.
      assert!(matches!(
         table.enter("tweet|99".to_owned()),
         FlightRole::Leader(_)
      ));
   }

   #[test]
   fn negative_cache_keeps_terminal_errors_and_ignores_transient_ones() {
      let cache = NegativeCache::default();
      let now = 1_800_000_000;

      // Transient / rate-limit errors must never be stored.
      cache.put("k1", &Error::RateLimited, now);
      cache.put("k2", &Error::TransientUpstream, now);
      cache.put("k3", &Error::NoSessions, now);
      cache.put("k4", &Error::AccountRefused, now);
      assert!(cache.get("k1", now).is_none());
      assert!(cache.get("k2", now).is_none());
      assert!(cache.get("k3", now).is_none());
      assert!(cache.get("k4", now).is_none());

      // Deterministic terminal errors are kept until NEGATIVE_TTL.
      cache.put("u1", &Error::UserNotFound("gone".into()), now);
      cache.put("t1", &Error::TweetNotFound("deleted".into()), now);
      assert!(matches!(cache.get("u1", now + 60), Some(Error::UserNotFound(_))));
      assert!(matches!(
         cache.get("t1", now + NEGATIVE_TTL - 1),
         Some(Error::TweetNotFound(_))
      ));
      assert!(cache.get("t1", now + NEGATIVE_TTL).is_none());

      cache.clear("u1");
      assert!(cache.get("u1", now + 60).is_none());
   }
}
