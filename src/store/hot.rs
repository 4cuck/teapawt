//! A byte-bounded front tier for the page store. A hit replaces a database
//! read, never the caller's freshness, visibility or envelope checks.

use std::{
   hash::{
      BuildHasher as _,
      RandomState,
   },
   iter,
   sync::{
      Mutex,
      PoisonError,
   },
   time::Instant,
};

use bytes::Bytes;
use lru::LruCache;

use super::judge::{
   Counts,
   FRESH_FOR,
};

const SHARDS: usize = 64;
// Charge small entries for the LRU node, hash table, allocator and key, too.
// In particular a flood of zero-byte hints cannot grow the cache unbounded.
const OVERHEAD: usize = 384;
const RESIDENCE: i64 = 180;
const WRITE_HINT_FOR: i64 = 5;
pub const EMPTY_REPOSTS_FOR: i64 = 60;

#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
pub enum Key {
   Page(i64),
   Header(i64),
   Answer(i16, i64),
   EmptyReposts(i64),
}

#[derive(Clone)]
pub enum Value {
   Page {
      counts:   Counts,
      has_rail: bool,
      body:     Bytes,
   },
   Header(Bytes),
   Answer(Bytes),
   /// Only a writer may use a known absence to skip a comparison. A reader
   /// still asks Postgres: another request may have just filled the row.
   NoPage,
   EmptyReposts,
}

impl Value {
   const fn cost(&self) -> usize {
      OVERHEAD
         + match self {
            Self::Page { body, .. } | Self::Answer(body) | Self::Header(body) => body.len(),
            Self::NoPage | Self::EmptyReposts => 0,
         }
   }
}

#[derive(Clone)]
pub struct Hit {
   pub fetched: i64,
   pub value:   Value,
}

struct Shard {
   rows:        LruCache<Key, (i64, Hit)>,
   used:        usize,
   // A SELECT that raced a commit must not reinstall the previous copy.
   // A concurrent commit for an unrelated key can only cost one cache fill.
   invalidated: Option<Instant>,
}

impl Shard {
   fn remove(&mut self, key: Key) {
      if let Some((_, old)) = self.rows.pop(&key) {
         self.used -= old.value.cost();
      }
   }
}

pub struct Hot {
   shards: Box<[Mutex<Shard>]>,
   hash:   RandomState,
   limit:  usize,
}

impl Hot {
   pub fn new(mib: u32) -> Self {
      let limit = usize::try_from(mib)
         .unwrap_or_default()
         .saturating_mul(1 << 20)
         / SHARDS;
      let shards = iter::repeat_with(|| {
         Mutex::new(Shard {
            rows:        LruCache::unbounded(),
            used:        0,
            invalidated: None,
         })
      })
      .take(if limit == 0 { 0 } else { SHARDS })
      .collect();
      Self {
         shards,
         hash: RandomState::new(),
         limit,
      }
   }

   pub const fn enabled(&self) -> bool {
      self.limit > 0
   }

   fn shard(&self, key: Key) -> Option<&Mutex<Shard>> {
      if !self.enabled() {
         return None;
      }
      let index = self.hash.hash_one(key) % (SHARDS as u64);
      self.shards.get(usize::try_from(index).ok()?)
   }

   pub fn get(&self, key: Key, now: i64) -> Option<Hit> {
      let mut shard = self
         .shard(key)?
         .lock()
         .unwrap_or_else(PoisonError::into_inner);
      let (expires, row) = shard.rows.get(&key)?;
      if now >= *expires {
         shard.remove(key);
         return None;
      }
      let hit = (row.fetched <= now).then(|| row.clone());
      drop(shard);
      hit
   }

   /// `fetched` is the origin timestamp; `now` is when we observed the row.
   /// Reading a row again does not move its origin timestamp.
   pub fn put(&self, key: Key, now: i64, fetched: i64, value: Value, started: Instant) {
      let Some(lock) = self.shard(key) else {
         return;
      };
      let cost = value.cost();
      let expires = match value {
         Value::Header(_) => fetched + FRESH_FOR,
         Value::EmptyReposts => fetched + EMPTY_REPOSTS_FOR,
         Value::NoPage => now + WRITE_HINT_FOR,
         Value::Page { .. } | Value::Answer(_) => now + RESIDENCE,
      };
      if cost > self.limit || fetched > now || expires <= now {
         return;
      }
      let mut shard = lock.lock().unwrap_or_else(PoisonError::into_inner);
      if shard.invalidated.is_some_and(|at| at >= started) {
         return;
      }
      if let Some((until, old)) = shard.rows.peek(&key)
         && *until > now
         && !matches!(old.value, Value::NoPage)
         && (old.fetched > fetched || matches!(value, Value::NoPage))
      {
         return;
      }
      shard.remove(key);
      while shard.used + cost > self.limit {
         let Some((_, (_, old))) = shard.rows.pop_lru() else {
            break;
         };
         shard.used -= old.value.cost();
      }
      shard.rows.put(key, (expires, Hit { fetched, value }));
      shard.used += cost;
   }

   pub fn invalidate(&self, key: Key) {
      if let Some(lock) = self.shard(key) {
         let mut shard = lock.lock().unwrap_or_else(PoisonError::into_inner);
         shard.invalidated = Some(Instant::now());
         shard.remove(key);
      }
   }

   pub fn used(&self) -> usize {
      self
         .shards
         .iter()
         .map(|shard| shard.lock().unwrap_or_else(PoisonError::into_inner).used)
         .sum()
   }
}

#[cfg(test)]
mod tests {
   use std::time::Duration;

   use super::*;

   #[test]
   fn bounded_even_with_small_entries_and_replacements() {
      let cache = Hot::new(1);
      for owner in 0..10_000 {
         cache.put(Key::Page(owner), 1, 1, Value::NoPage, Instant::now());
      }
      assert!(cache.used() <= 1 << 20);
      let key = Key::Header(42);
      for _ in 0..100 {
         cache.put(
            key,
            2,
            2,
            Value::Header(Bytes::from_static(b"ok")),
            Instant::now(),
         );
      }
      assert!(cache.used() <= 1 << 20);
      assert!(cache.get(key, 2).is_some());
      assert!(cache.get(key, 2 + FRESH_FOR).is_none());
      assert!(cache.get(Key::Page(9999), 1 + WRITE_HINT_FOR).is_none());
      assert!(!Hot::new(0).enabled());
   }

   #[test]
   fn empty_tabs_expire_and_cache_hits_do_not_extend_the_window() {
      let cache = Hot::new(1);
      let key = Key::EmptyReposts(8);
      cache.put(key, 10, 10, Value::EmptyReposts, Instant::now());
      assert!(cache.get(key, 10 + EMPTY_REPOSTS_FOR - 1).is_some());
      assert!(cache.get(key, 10 + EMPTY_REPOSTS_FOR).is_none());
      assert_eq!(cache.used(), 0);
      cache.put(
         key,
         50,
         50,
         Value::Answer(Bytes::from(vec![0; 1 << 20])),
         Instant::now(),
      );
      assert_eq!(cache.used(), 0);
   }

   #[test]
   fn invalidation_fences_in_flight_reads_and_newer_data_wins() {
      let cache = Hot::new(1);
      let key = Key::Answer(2, 10);
      let body = || Value::Answer(Bytes::from_static(b"body"));
      let pending = Instant::now();
      cache.invalidate(key);
      cache.put(key, 10, 5, body(), pending);
      assert!(cache.get(key, 10).is_none());
      let next = Instant::now() + Duration::from_millis(1);
      cache.put(key, 10, 8, body(), next);
      cache.put(key, 10, 7, body(), next);
      assert_eq!(cache.get(key, 10).unwrap().fetched, 8);
      assert!(cache.get(key, 7).is_none());
      cache.invalidate(key);
      assert_eq!(cache.used(), 0);
   }
}
