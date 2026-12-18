//! Transaction ID generation for Twitter/X API requests.
//!
//! Uses the `xitter-txid` crate to generate client transaction IDs matching
//! what the X web app sends. Each account gets its own `ClientTransaction`
//! minted from a `GET https://x.com` through that account's browser profile,
//! cookie jar, and pinned proxy so accounts never share a single
//! `twitter-site-verification` key across the fleet.
//!
//! Static signing-script key indices (`ondemand.s.*.js` in `client-web`, or
//! hashed chunks discovered via static/dynamic imports in `x-web`) are cached
//! by bundle URL so per-account refreshes only need the homepage HTML.

use std::{
   collections::{
      HashMap,
      HashSet,
   },
   future::Future,
   sync::{
      Arc,
      LazyLock,
      Mutex as StdMutex,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicU32,
         AtomicU64,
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

use axum::http::{
   HeaderMap,
   header,
};
use regex::Regex;
use ring::rand::{
   SecureRandom as _,
   SystemRandom,
};
use tokio::{
   sync::{
      Mutex,
      Semaphore,
      watch,
   },
   task::JoinSet,
   time::{
      sleep,
      timeout,
   },
};
use xitter_txid::transaction::ClientTransaction;

use super::{
   ProxyPool,
   auth::SessionPool,
   http::{
      Egress,
      HttpClient,
   },
   operations::{
      self,
      Operations,
   },
};

/// Shards for per-session TID caches and fetch locks.
const SESSION_SHARDS: usize = 64;

/// Minimum lifetime of one account's cached `ClientTransaction` before a
/// background refresh starts. Randomized up to `SESSION_TTL_MIN +
/// SESSION_TTL_JITTER_SECS` so accounts never refresh in lockstep.
const SESSION_TTL_MIN: Duration = Duration::from_hours(4);
const SESSION_TTL_JITTER_SECS: u64 = 2 * 3600;
/// Grace window past `refresh_at` during which the existing client continues
/// serving while a background refresh runs.
const SESSION_STALE_GRACE: Duration = Duration::from_hours(1);

/// Backoff after a per-account TID fetch failure.
const SESSION_RETRY_INTERVAL: Duration = Duration::from_mins(10);
/// Longer backoff when X served the logged-out web app shell to an account.
const LOGGED_OUT_RETRY_INTERVAL: Duration = Duration::from_mins(30);

/// How often to refresh the view-only fallback TID client and learn live
/// GraphQL operations.
const REFRESH_INTERVAL: Duration = Duration::from_hours(1);

/// How long to wait before retrying a failed view-fallback bootstrap.
const RETRY_INTERVAL: Duration = Duration::from_mins(5);

/// How long an endpoint keeps being asked without a transaction ID after X
/// refused one. Short enough that the endpoint recovers on its own once X
/// starts accepting IDs again.
const REFUSAL_INTERVAL: Duration = Duration::from_mins(10);

/// Shortest gap between two reads of the operations prompted by empty
/// answers. A deploy is caught on the first one; the rest are X blips.
const RECHECK_INTERVAL: Duration = Duration::from_mins(1);

/// Shortest gap between two reads of the operations prompted by a homepage
/// of a web client that has not been read. X's deploy is one such homepage
/// after another, from every account that loads one, and is read once.
const NEW_BUILD_GAP: Duration = Duration::from_mins(1);

/// How long into a read of the web client a call still waits for it, when
/// its operation has never been read ([`TidClient::read_operations_first`]).
///
/// The read is a homepage and a script or two where the chunks are known
/// from an earlier run, a few seconds, and a search through every chunk
/// where they are not, which is minutes. Only the first is worth a
/// visitor's wait: a call that arrives later than this into a read, or has
/// waited until then, goes out with the compiled id, as every such call did
/// before, and the read goes on behind it.
const FIRST_READ_PATIENCE: Duration = Duration::from_secs(5);

/// Background mint concurrency and minimum gap for view-pool accounts so a
/// multi-thousand-account view fleet warms per-account TIDs gently instead of
/// storming `x.com` at startup.
const VIEW_BG_CONCURRENCY: usize = 2;
const VIEW_BG_GAP: Duration = Duration::from_millis(1500);
const VIEW_BG_QUEUE_CAP: usize = 256;

/// Limits for discovering the signing chunk in hashed `x-web` builds.
const MAX_IMPORT_DEPTH: usize = 2;
const MAX_IMPORTED_ASSETS: usize = 32;
const ASSET_FETCH_CONCURRENCY: usize = 8;

static INDICES_FILE_RE: LazyLock<Regex> = LazyLock::new(|| {
   Regex::new(r"(?:\.{0,2}/)?[\w./-]*?\b(?:ondemand\.s|sign\.o)[\w.-]*\.js")
      .expect("indices file regex")
});
static STATIC_IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
   Regex::new(r#"\b(?:from|import)\s*["'\x60]([\w./-]+\.js)["'\x60]"#).expect("static import regex")
});
static DEFAULT_IMPORT_RE: LazyLock<Regex> = LazyLock::new(|| {
   Regex::new(
      r#"\bimport\(\s*["'\x60]([\w./-]+\.js)["'\x60]\s*\)\.then\(\s*\(?([A-Za-z_$][\w$]*)\)?\s*=>\s*([A-Za-z_$][\w$]*)\.default\(\)"#,
   )
   .expect("default import regex")
});

#[derive(Clone)]
enum SessionTidEntry {
   Ready {
      client:        Arc<ClientTransaction>,
      /// Last X-epoch whole second signed for this session, so strict
      /// (`SearchTimeline`) calls never replay the same `(key_bytes, time)`
      /// pair within a single 1-second tick.
      last_tid_time: Arc<AtomicU32>,
      refresh_at:    Instant,
      hard_until:    Instant,
   },
   Backoff {
      until: Instant,
   },
}

type SessionTidShard = RwLock<HashMap<i64, SessionTidEntry>>;

fn session_shard_index(session_id: i64) -> usize {
   let mixed = session_id
      .cast_unsigned()
      .wrapping_mul(0x9E37_79B9_7F4A_7C15);
   let finalized = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
   usize::try_from((finalized >> 58) % (SESSION_SHARDS as u64)).unwrap_or(0)
}

fn jittered_session_ttl() -> Duration {
   let mut bytes = [0_u8; 8];
   let extra = if SystemRandom::new().fill(&mut bytes).is_ok() {
      u64::from_le_bytes(bytes) % SESSION_TTL_JITTER_SECS.max(1)
   } else {
      0
   };
   SESSION_TTL_MIN + Duration::from_secs(extra)
}

/// Outcome of attempting to bootstrap one session's `ClientTransaction` from
/// `https://x.com`.
enum TidFetchError {
   /// X unambiguously refused the session's credentials on the homepage
   /// (`302 -> /account/access`, `302 -> /i/flow/login`, or `200` with
   /// `entry-client-logged-out`).
   CredentialsRejected(&'static str),
   /// Network blip, edge 429/5xx, or parse issue — keep the account and back
   /// off transiently.
   Transient(String),
}

impl From<String> for TidFetchError {
   fn from(reason: String) -> Self {
      Self::Transient(reason)
   }
}

/// Cached transaction ID client with per-account `ClientTransaction` isolation.
#[derive(Clone)]
pub struct TidClient {
   /// View-only fallback client used only while a view account has not yet
   /// finished its background per-account homepage fetch. Never handed to
   /// strict-isolation (search) calls.
   view_fallback:  Arc<RwLock<Option<Arc<ClientTransaction>>>>,
   /// Per-account `ClientTransaction` cache sharded by session id.
   session_tids:   Arc<[SessionTidShard]>,
   /// Per-shard async locks serializing cold fetches for the same account.
   session_locks:  Arc<[Mutex<()>]>,
   /// Parsed `(e[N], 16)` key-byte indices cached by static script/entry URL.
   indices_cache:  Arc<RwLock<HashMap<String, Vec<usize>>>>,
   http:           HttpClient,
   /// Loads the web client's script chunks from abs.twimg.com.
   scripts:        HttpClient,
   sessions:       Option<SessionPool>,
   proxies:        Option<Arc<ProxyPool>>,
   operations:     Operations,
   last_fetch:     Arc<Mutex<Instant>>,
   /// Unix millis before which `ensure_view_fallback` can return without
   /// locking.
   next_refresh:   Arc<AtomicU64>,
   refused:        Arc<RwLock<HashMap<String, Instant>>>,
   /// When GraphQL operations were last read again after an empty answer.
   rechecked:      Arc<Mutex<Option<Instant>>>,
   /// Throttles `operations.learn` triggered from per-account homepage fetches.
   last_ops_learn: Arc<AtomicU64>,
   /// A read of the operations is running in the background.
   ops_reading:    Arc<AtomicBool>,
   /// Unix millis at which that read began.
   ops_read_began: Arc<AtomicU64>,
   /// Counts the background reads that have ended, for whoever waits on one.
   ops_read:       Arc<watch::Sender<u64>>,
   /// Unix millis of the last read begun for a call whose operation had
   /// never been read.
   first_read_at:  Arc<AtomicU64>,
   /// Bounds background homepage fetches for view-pool accounts.
   view_bg_sem:    Arc<Semaphore>,
   view_bg_pace:   Arc<Mutex<Instant>>,
   view_bg_queued: Arc<StdMutex<HashSet<i64>>>,
}

/// A background read of the operations, held by the task that runs it. Its
/// end, however it ends, lets the next read begin and wakes whoever waited.
struct Reading(TidClient);

impl Drop for Reading {
   fn drop(&mut self) {
      self.0.ops_reading.store(false, Ordering::Release);
      self
         .0
         .ops_read
         .send_modify(|reads| *reads = reads.wrapping_add(1));
   }
}

impl TidClient {
   pub fn new(
      http: HttpClient,
      scripts: HttpClient,
      sessions: SessionPool,
      proxies: Option<Arc<ProxyPool>>,
      operations: Operations,
   ) -> Self {
      let session_tids: Arc<[SessionTidShard]> = (0..SESSION_SHARDS)
         .map(|_| RwLock::new(HashMap::new()))
         .collect::<Vec<_>>()
         .into();
      let session_locks: Arc<[Mutex<()>]> = (0..SESSION_SHARDS)
         .map(|_| Mutex::new(()))
         .collect::<Vec<_>>()
         .into();
      Self {
         view_fallback: Arc::new(RwLock::new(None)),
         session_tids,
         session_locks,
         indices_cache: Arc::new(RwLock::new(HashMap::new())),
         http,
         scripts,
         sessions: Some(sessions),
         proxies,
         operations,
         last_fetch: Arc::new(Mutex::new(
            Instant::now().checked_sub(REFRESH_INTERVAL).unwrap(),
         )),
         next_refresh: Arc::new(AtomicU64::new(0)),
         refused: Arc::new(RwLock::new(HashMap::new())),
         rechecked: Arc::new(Mutex::new(None)),
         last_ops_learn: Arc::new(AtomicU64::new(0)),
         ops_reading: Arc::new(AtomicBool::new(false)),
         ops_read_began: Arc::new(AtomicU64::new(0)),
         ops_read: Arc::new(watch::channel(0).0),
         first_read_at: Arc::new(AtomicU64::new(0)),
         view_bg_sem: Arc::new(Semaphore::new(VIEW_BG_CONCURRENCY)),
         view_bg_pace: Arc::new(Mutex::new(Instant::now().checked_sub(VIEW_BG_GAP).unwrap())),
         view_bg_queued: Arc::new(StdMutex::new(HashSet::new())),
      }
   }

   /// Warm the view fallback client, static signing indices, and live GraphQL
   /// operations at startup so the first visitor does not wait for them.
   pub async fn warmup(&self) {
      self.ensure_view_fallback().await;
   }

   /// Drop any cached `ClientTransaction` for `session_id` (e.g. after an empty
   /// 404) so the account's next call fetches a fresh homepage verification
   /// key.
   pub fn invalidate_session(&self, session_id: i64) {
      let shard = &self.session_tids[session_shard_index(session_id)];
      shard
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .remove(&session_id);
   }

   /// Read the GraphQL operations again after two accounts got an empty 404
   /// for the same call. Callers that arrive during a read wait for it, and
   /// reads are at least a minute apart.
   pub async fn recheck_operations(&self) {
      let mut last = self.rechecked.lock().await;
      if last.is_some_and(|at| at.elapsed() < RECHECK_INTERVAL) {
         return;
      }
      *last = Some(Instant::now());
      let outcome = match self.fetch_home_any().await {
         Ok((home, egress)) => self.operations.learn(&self.scripts, &egress, &home).await,
         Err(TidFetchError::CredentialsRejected(reason)) => Err(reason.to_owned()),
         Err(TidFetchError::Transient(err)) => Err(err),
      };
      if let Err(err) = outcome {
         tracing::warn!("could not read GraphQL operations from X's client: {err}");
      }
   }

   /// Generate a transaction ID for a specific cookie session.
   ///
   /// X hashes the method into the transaction ID, so a POST must pass
   /// `"POST"`.
   ///
   /// When `strict_per_session` is `true` (used for search accounts and
   /// self-service settings writes), the account always uses its own homepage
   /// verification key and never borrows another account's fallback key. When
   /// `false` (view pool), a missing per-account entry triggers a rate-limited
   /// background mint and uses the view-only fallback until ready so visitor
   /// latency is unaffected.
   pub async fn generate_for_session(
      &self,
      session_id: i64,
      strict_per_session: bool,
      method: &str,
      path: &str,
   ) -> Option<String> {
      if self.is_refused(method, path).await {
         return None;
      }

      let now = Instant::now();
      let cached = {
         let shard = &self.session_tids[session_shard_index(session_id)];
         shard
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&session_id)
            .cloned()
      };

      match cached {
         Some(SessionTidEntry::Ready {
            client,
            last_tid_time,
            refresh_at,
            ..
         }) if now < refresh_at => {
            return Some(
               Self::sign_for_session(&client, &last_tid_time, strict_per_session, method, path)
                  .await,
            );
         },
         Some(SessionTidEntry::Ready {
            client,
            last_tid_time,
            hard_until,
            ..
         }) if now < hard_until => {
            if strict_per_session {
               self.spawn_strict_refresh(session_id);
            } else {
               self.spawn_view_bg_refresh(session_id);
            }
            return Some(
               Self::sign_for_session(&client, &last_tid_time, strict_per_session, method, path)
                  .await,
            );
         },
         Some(SessionTidEntry::Backoff { until }) if now < until => {
            if strict_per_session {
               return None;
            }
            return self.generate_view_fallback(method, path).await;
         },
         _ => {},
      }

      if strict_per_session {
         let (client, last_tid_time) = self.fetch_session_client(session_id).await?;
         return Some(Self::sign_for_session(&client, &last_tid_time, true, method, path).await);
      }

      self.spawn_view_bg_refresh(session_id);
      self.generate_view_fallback(method, path).await
   }

   /// Mint a transaction ID for one session, waiting for the next Unix second
   /// when `strict_per_session` is true and this account already signed a call
   /// in the current second (preventing X's edge replay check from answering
   /// HTTP 404 to duplicate `(key_bytes, time)` pairs on `GET SearchTimeline`).
   async fn sign_for_session(
      client: &ClientTransaction,
      last_tid_time: &AtomicU32,
      strict_per_session: bool,
      method: &str,
      path: &str,
   ) -> String {
      if !strict_per_session {
         return client.generate_transaction_id(method, path);
      }
      loop {
         let now = ClientTransaction::current_time();
         let prev = last_tid_time.load(Ordering::Acquire);
         if now > prev {
            if last_tid_time
               .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Acquire)
               .is_ok()
            {
               return client.generate_transaction_id_at(method, path, now);
            }
            continue;
         }
         let subsec_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| u64::from(elapsed.subsec_millis()));
         let wait_ms = 1000_u64.saturating_sub(subsec_ms).saturating_add(15);
         sleep(Duration::from_millis(wait_ms)).await;
      }
   }

   async fn generate_view_fallback(&self, method: &str, path: &str) -> Option<String> {
      self.ensure_view_fallback().await;
      let guard = self
         .view_fallback
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      guard
         .as_ref()
         .map(|ct| ct.generate_transaction_id(method, path))
   }

   fn spawn_strict_refresh(&self, session_id: i64) {
      let this = self.clone();
      tokio::spawn(async move {
         let _ = this.fetch_session_client(session_id).await;
      });
   }

   fn spawn_view_bg_refresh(&self, session_id: i64) {
      {
         let mut queued = self
            .view_bg_queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         if queued.len() >= VIEW_BG_QUEUE_CAP || !queued.insert(session_id) {
            return;
         }
      }
      let this = self.clone();
      tokio::spawn(async move {
         let _permit = this.view_bg_sem.acquire().await;
         {
            let mut last = this.view_bg_pace.lock().await;
            let elapsed = last.elapsed();
            if elapsed < VIEW_BG_GAP {
               sleep(VIEW_BG_GAP - elapsed).await;
            }
            *last = Instant::now();
         }
         let _ = this.fetch_session_client(session_id).await;
         this
            .view_bg_queued
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&session_id);
      });
   }

   async fn fetch_session_client(
      &self,
      session_id: i64,
   ) -> Option<(Arc<ClientTransaction>, Arc<AtomicU32>)> {
      let shard_idx = session_shard_index(session_id);
      let _guard = self.session_locks[shard_idx].lock().await;

      // Re-check under the shard lock so concurrent callers coalesce.
      let now = Instant::now();
      let existing = {
         self.session_tids[shard_idx]
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&session_id)
            .cloned()
      };
      match existing {
         Some(SessionTidEntry::Ready {
            client,
            last_tid_time,
            refresh_at,
            ..
         }) if now < refresh_at => return Some((client, last_tid_time)),
         Some(SessionTidEntry::Backoff { until }) if now < until => return None,
         _ => {},
      }

      match self.build_client_for_session(session_id).await {
         Ok(client) => {
            let client = Arc::new(client);
            let last_tid_time = Arc::new(AtomicU32::new(0));
            let ttl = jittered_session_ttl();
            let refresh_at = Instant::now() + ttl;
            let entry = SessionTidEntry::Ready {
               client: Arc::clone(&client),
               last_tid_time: Arc::clone(&last_tid_time),
               refresh_at,
               hard_until: refresh_at + SESSION_STALE_GRACE,
            };
            self.session_tids[shard_idx]
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner)
               .insert(session_id, entry);
            tracing::debug!(
               session_id,
               ttl_mins = ttl.as_secs() / 60,
               "per-account TID client ready"
            );
            Some((client, last_tid_time))
         },
         Err(TidFetchError::CredentialsRejected(reason)) => {
            tracing::warn!(
               session_id,
               reason,
               "X rejected session on homepage fetch; marking account rejected"
            );
            if let Some(pool) = &self.sessions {
               pool.record_event(crate::stats::AccountEvent::new(
                  session_id,
                  crate::stats::Restriction::CredentialsRejected,
                  "x.com",
                  reason,
               ));
               pool.mark_rejected(session_id).await;
            }
            self.session_tids[shard_idx]
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner)
               .insert(session_id, SessionTidEntry::Backoff {
                  until: Instant::now() + LOGGED_OUT_RETRY_INTERVAL,
               });
            None
         },
         Err(TidFetchError::Transient(err)) => {
            tracing::warn!(
               session_id,
               backoff_secs = SESSION_RETRY_INTERVAL.as_secs(),
               "Failed to refresh per-account TID client: {err}"
            );
            self.session_tids[shard_idx]
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner)
               .insert(session_id, SessionTidEntry::Backoff {
                  until: Instant::now() + SESSION_RETRY_INTERVAL,
               });
            None
         },
      }
   }

   /// Record that X answered this request with a bodyless 404, which is how it
   /// refuses a transaction ID it will not accept. Returns `true` when the
   /// refusal is new or its previous window had expired.
   pub async fn note_refused(&self, method: &str, path: &str) -> bool {
      let mut guard = self
         .refused
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let key = Self::refusal_key(method, path);
      let now = Instant::now();
      let newly_refused = guard
         .insert(key, now)
         .is_none_or(|prev| prev.elapsed() >= REFUSAL_INTERVAL);
      drop(guard);
      newly_refused
   }

   /// Forget a refusal once a call with a transaction ID works again.
   pub async fn clear_refused(&self, method: &str, path: &str) {
      self
         .refused
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .remove(&Self::refusal_key(method, path));
   }

   pub(crate) async fn is_refused(&self, method: &str, path: &str) -> bool {
      let key = {
         let guard = self
            .refused
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         if guard.is_empty() {
            return false;
         }
         let key = Self::refusal_key(method, path);
         let refused_at = guard.get(&key).copied();
         match refused_at {
            Some(at) if at.elapsed() < REFUSAL_INTERVAL => return true,
            Some(_) => key,
            None => return false,
         }
      };
      self
         .refused
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .remove(&key);
      false
   }

   fn refusal_key(method: &str, path: &str) -> String {
      format!("{method} {path}")
   }

   /// Refresh the view-only fallback TID client if stale.
   async fn ensure_view_fallback(&self) {
      if now_millis() < self.next_refresh.load(Ordering::Relaxed) {
         return;
      }

      let bootstrapping = self
         .view_fallback
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .is_none();
      let mut last = if bootstrapping {
         self.last_fetch.lock().await
      } else {
         match self.last_fetch.try_lock() {
            Ok(last) => last,
            Err(_) => return,
         }
      };

      if last.elapsed() < REFRESH_INTERVAL {
         return;
      }

      if self
         .view_fallback
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .is_none()
      {
         let outcome = self.fetch_fallback_client().await;
         Self::record_refresh(&mut last, &self.next_refresh, &outcome);
         if let Ok(ct) = outcome {
            *self
               .view_fallback
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(ct));
         }
         return;
      }

      *last = Instant::now();
      self.next_refresh.store(
         now_millis().saturating_add(u64::try_from(REFRESH_INTERVAL.as_millis()).unwrap_or(0)),
         Ordering::Relaxed,
      );
      drop(last);
      let this = self.clone();
      tokio::spawn(async move {
         let outcome = this.fetch_fallback_client().await;
         let mut last = this.last_fetch.lock().await;
         Self::record_refresh(&mut last, &this.next_refresh, &outcome);
         if let Ok(ct) = outcome {
            *this
               .view_fallback
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::new(ct));
         }
      });
   }

   fn record_refresh(
      last: &mut Instant,
      next_refresh: &AtomicU64,
      outcome: &Result<ClientTransaction, String>,
   ) {
      match outcome {
         Ok(_) => {
            *last = Instant::now();
            next_refresh.store(
               now_millis()
                  .saturating_add(u64::try_from(REFRESH_INTERVAL.as_millis()).unwrap_or(0)),
               Ordering::Relaxed,
            );
            tracing::info!("TID client refreshed");
         },
         Err(err) => {
            tracing::warn!("Failed to refresh TID client: {err}");
            *last = Instant::now()
               .checked_sub(REFRESH_INTERVAL.saturating_sub(RETRY_INTERVAL))
               .unwrap_or_else(Instant::now);
            next_refresh.store(
               now_millis().saturating_add(u64::try_from(RETRY_INTERVAL.as_millis()).unwrap_or(0)),
               Ordering::Relaxed,
            );
         },
      }
   }

   async fn fetch_fallback_client(&self) -> Result<ClientTransaction, String> {
      let (home_html, egress) = self.fetch_home_any().await.map_err(|err| {
         match err {
            TidFetchError::CredentialsRejected(reason) => reason.to_owned(),
            TidFetchError::Transient(reason) => reason,
         }
      })?;
      self
         .client_from_homepage(&home_html, &egress)
         .await
         .map_err(|err| {
            match err {
               TidFetchError::CredentialsRejected(reason) => reason.to_owned(),
               TidFetchError::Transient(reason) => reason,
            }
         })
   }

   async fn build_client_for_session(
      &self,
      session_id: i64,
   ) -> Result<ClientTransaction, TidFetchError> {
      let (home_html, egress) = self.fetch_home_for(session_id).await?;
      self.client_from_homepage(&home_html, &egress).await
   }

   async fn client_from_homepage(
      &self,
      home_html: &str,
      egress: &Egress,
   ) -> Result<ClientTransaction, TidFetchError> {
      if home_html.contains("entry-client-logged-out") {
         return Err(TidFetchError::CredentialsRejected(
            "X served the logged-out web app on x.com",
         ));
      }
      if ClientTransaction::is_logged_out_html(home_html) {
         return Err(TidFetchError::Transient(format!(
            "x.com homepage missing twitter-site-verification ({} bytes)",
            home_html.len()
         )));
      }

      let indices = self
         .find_signing_indices(home_html, egress)
         .await
         .map_err(TidFetchError::Transient)?;
      self.maybe_learn_operations(home_html, egress);

      ClientTransaction::from_indices(home_html, &indices)
         .map_err(|err| TidFetchError::Transient(format!("create TID client: {err}")))
   }

   fn maybe_learn_operations(&self, home_html: &str, egress: &Egress) {
      // Only `client-web` homepages carry the main webpack bundle and feature
      // switches; hashed `x-web` builds do not.
      if !home_html.contains("responsive-web/client-web/main.") {
         return;
      }
      // The hourly look keeps the feature values fresh. A homepage of a web
      // client that has not been read is X's deploy, with a new id for most
      // queries, and is not left for the hour to come round: accounts load
      // their homepages all day, so the first of them to be served the new
      // build has it read within the minute. X answers the old ids for a
      // while after a deploy and then with an empty 404; read hourly, a
      // deploy was up to an hour of calls on ids already replaced.
      let gap = if self.operations.names_new_build(home_html) {
         NEW_BUILD_GAP
      } else {
         REFRESH_INTERVAL
      };
      let now = now_millis();
      let gap_ms = u64::try_from(gap.as_millis()).unwrap_or(u64::MAX);
      let prev = self.last_ops_learn.load(Ordering::Relaxed);
      if now.saturating_sub(prev) < gap_ms {
         return;
      }
      if self
         .last_ops_learn
         .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
         .is_err()
      {
         return;
      }
      self.read_operations(Some((home_html.to_owned(), egress.clone())));
   }

   /// Read the operations in the background: from `home` where the caller
   /// has a homepage in hand, and from one fetched for the purpose where it
   /// has not. One read runs at a time, and whoever waits on one is told
   /// when it ends. Whether this call began it.
   fn read_operations(&self, home: Option<(String, Egress)>) -> bool {
      if self.ops_reading.swap(true, Ordering::AcqRel) {
         return false;
      }
      self.ops_read_began.store(now_millis(), Ordering::Release);
      let reading = Reading(self.clone());
      tokio::spawn(async move {
         let this = &reading.0;
         let fetched = match home {
            Some(found) => Ok(found),
            None => this.fetch_home_any().await,
         };
         let outcome = match fetched {
            Ok((page, egress)) => this.operations.learn(&this.scripts, &egress, &page).await,
            Err(TidFetchError::CredentialsRejected(reason)) => Err(reason.to_owned()),
            Err(TidFetchError::Transient(err)) => Err(err),
         };
         if let Err(err) = outcome {
            tracing::warn!("could not read GraphQL operations from X's client: {err}");
         }
      });
      true
   }

   /// Read the web client before a call whose operation has never been read
   /// from it ([`Operations::unread`]), and wait for the read, though no
   /// later than [`FIRST_READ_PATIENCE`] into it.
   ///
   /// Such a call has only its compiled id to go out with, an id as old as
   /// the build. X answers one it has replaced with an empty 404, and what
   /// followed was a failed search, an account rested for it, the same again
   /// on a second account, and only then a read. That is every first call
   /// of a first start, and of a start whose saved operations are gone.
   ///
   /// A read that fails is not begun again within [`RECHECK_INTERVAL`]: the
   /// calls of that minute go out with their compiled ids, as they did.
   pub async fn read_operations_first(&self) {
      let mut done = self.ops_read.subscribe();
      if !self.ops_reading.load(Ordering::Acquire) {
         let now = now_millis();
         let gap_ms = u64::try_from(RECHECK_INTERVAL.as_millis()).unwrap_or(u64::MAX);
         let prev = self.first_read_at.load(Ordering::Relaxed);
         if now.saturating_sub(prev) < gap_ms {
            return;
         }
         // Whoever loses this is a call that arrived with the one beginning
         // the read, and waits for it below.
         if self
            .first_read_at
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
         {
            self.read_operations(None);
         }
      }
      // A read that has run this long is searching every chunk. Nobody
      // waits that out.
      let patience = u64::try_from(FIRST_READ_PATIENCE.as_millis()).unwrap_or(u64::MAX);
      let began = self.ops_read_began.load(Ordering::Acquire);
      let left = patience.saturating_sub(now_millis().saturating_sub(began));
      if left > 0 {
         let _ = timeout(Duration::from_millis(left), done.changed()).await;
      }
   }

   async fn find_signing_indices(
      &self,
      home_html: &str,
      egress: &Egress,
   ) -> Result<Vec<usize>, String> {
      // Fast path: classic `client-web` webpack manifest (`ondemand.s.<hash>a.js`).
      if let Ok(js_url) = ClientTransaction::extract_ondemand_url(home_html) {
         if let Some(cached) = self.cached_indices(&js_url) {
            return Ok(cached);
         }
         let js_text = operations::fetch_script(&self.scripts, egress, &js_url).await?;
         let indices = ClientTransaction::parse_key_indices(&js_text)
            .map_err(|err| format!("parse signing indices from {js_url}: {err}"))?;
         self.store_indices(js_url, indices.clone());
         return Ok(indices);
      }

      // Fallback path: hashed `x-web` build where chunks have hash-only names
      // (`assets/Cm5_4wZ7.js`) and the signing chunk is loaded via
      // `import(...).then(e => e.default())` beneath the entry script.
      let page_scripts = ClientTransaction::extract_script_urls(home_html);
      if page_scripts.is_empty() {
         return Err("extract ondemand URL: no script URLs found on homepage".to_owned());
      }
      let cache_key = page_scripts[0].clone();
      if let Some(cached) = self.cached_indices(&cache_key) {
         return Ok(cached);
      }

      let scripts_client = self.scripts.clone();
      let egress_owned = egress.clone();
      let indices = find_signing_indices_in_scripts(page_scripts, move |url| {
         let scripts_client = scripts_client.clone();
         let egress_owned = egress_owned.clone();
         async move {
            operations::fetch_script(&scripts_client, &egress_owned, &url)
               .await
               .ok()
         }
      })
      .await?;

      self.store_indices(cache_key, indices.clone());
      Ok(indices)
   }

   fn cached_indices(&self, key: &str) -> Option<Vec<usize>> {
      self
         .indices_cache
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .get(key)
         .cloned()
   }

   fn store_indices(&self, key: String, indices: Vec<usize>) {
      let mut cache = self
         .indices_cache
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      if cache.len() >= 32 {
         cache.clear();
      }
      cache.insert(key, indices);
   }

   async fn fetch_home_any(&self) -> Result<(String, Egress), TidFetchError> {
      let (session_id, cookie) = self
         .sessions
         .as_ref()
         .and_then(SessionPool::cookie_header)
         .ok_or_else(|| {
            TidFetchError::Transient("no cookie session available for TID bootstrap".to_owned())
         })?;
      self.fetch_home_with_cookie(session_id, &cookie).await
   }

   async fn fetch_home_for(&self, session_id: i64) -> Result<(String, Egress), TidFetchError> {
      let cookie = self
         .sessions
         .as_ref()
         .and_then(|pool| pool.cookie_header_for(session_id))
         .ok_or_else(|| {
            TidFetchError::Transient(format!(
               "no cookie credentials available for session {session_id}"
            ))
         })?;
      self.fetch_home_with_cookie(session_id, &cookie).await
   }

   /// Load the logged-in x.com homepage as `session_id`.
   ///
   /// This is a page load, so it carries navigation fetch metadata rather than
   /// the API client's XHR defaults, and it goes out as the browser of the
   /// account whose cookie it uses. Response `Set-Cookie` headers are absorbed
   /// into that session's cookie jar by [`HttpClient`].
   async fn fetch_home_with_cookie(
      &self,
      session_id: i64,
      cookie: &str,
   ) -> Result<(String, Egress), TidFetchError> {
      // The API client marks every call as an XHR, so this restates the three
      // headers that make a request a page load and leaves the rest of the
      // navigation to the account's browser profile. `sec-fetch-site`,
      // `sec-fetch-user`, `upgrade-insecure-requests` and `priority` are not
      // the same in every engine, and neither is `accept`: Chrome's lists
      // image formats that Firefox's and Safari's do not, and gained
      // `image/jxl` in 155.
      let mut headers = HeaderMap::new();
      if let Some(accept) = super::browser::profile_header(session_id, "accept")
         && let Ok(accept) = header::HeaderValue::from_str(&accept)
      {
         headers.insert(header::ACCEPT, accept);
      }
      headers.insert(
         "sec-fetch-dest",
         header::HeaderValue::from_static("document"),
      );
      headers.insert(
         "sec-fetch-mode",
         header::HeaderValue::from_static("navigate"),
      );
      headers.insert(
         header::COOKIE,
         cookie
            .parse()
            .map_err(|_| TidFetchError::Transient("invalid cookie header value".to_owned()))?,
      );
      let egress = Egress {
         session: session_id,
         proxy:   self
            .proxies
            .as_ref()
            .map(|pool| pool.for_session(session_id)),
      };

      let mut url = "https://x.com".to_owned();
      for _hop in 0..3 {
         let response = self
            .http
            .get_on(&url, &headers, Some(&egress))
            .await
            .map_err(|err| TidFetchError::Transient(format!("fetch {url}: {err}")))?;
         let status = response.status();
         if status.is_redirection() {
            let location = response
               .headers()
               .get(header::LOCATION)
               .and_then(|val| val.to_str().ok())
               .unwrap_or("")
               .to_owned();
            let _ = response.text().await;
            if let Some(reason) = classify_homepage_redirect(&location) {
               return Err(TidFetchError::CredentialsRejected(reason));
            }
            if let Some(next) = resolve_x_redirect(&location) {
               url = next;
               continue;
            }
            return Err(TidFetchError::Transient(format!(
               "fetch {url}: unexpected redirect {status} -> {location}"
            )));
         }
         if !status.is_success() {
            return Err(TidFetchError::Transient(format!(
               "fetch {url}: HTTP {status}"
            )));
         }
         let home_html = response
            .text()
            .await
            .map_err(|err| TidFetchError::Transient(format!("read {url} body: {err}")))?;
         return Ok((home_html, egress));
      }
      Err(TidFetchError::Transient(
         "fetch https://x.com: too many redirects".to_owned(),
      ))
   }
}

/// Classify a `Location` header from `GET https://x.com` that unambiguously
/// means X locked or logged out this account.
fn classify_homepage_redirect(location: &str) -> Option<&'static str> {
   let lower = location.to_ascii_lowercase();
   if lower.contains("/account/access") {
      Some("X redirected x.com to /account/access (account locked / requires verification)")
   } else if lower.contains("/i/flow/login")
      || lower == "/login"
      || lower.starts_with("/login?")
      || lower.starts_with("https://x.com/login")
   {
      Some("X redirected x.com to login (session logged out)")
   } else {
      None
   }
}

/// Resolve a safe same-origin `x.com` redirect (e.g. `/home`) for homepage
/// bootstrap.
fn resolve_x_redirect(location: &str) -> Option<String> {
   let location = location.trim();
   if location.starts_with('/') {
      Some(format!("https://x.com{location}"))
   } else if location.starts_with("https://x.com/") || location == "https://x.com" {
      Some(location.to_owned())
   } else {
      None
   }
}

/// Resolve a relative JS import specifier (`./assets/Foo.js`, `../Bar.js`,
/// `/x-web/Baz.js`, or `https://...`) against its importing script URL.
fn resolve_script_url(base_url: &str, reference: &str) -> Option<String> {
   let reference = reference.trim();
   if reference.is_empty() {
      return None;
   }
   if reference.starts_with("https://") || reference.starts_with("http://") {
      return Some(reference.to_owned());
   }
   let scheme_end = base_url.find("://")?;
   let after_scheme = &base_url[scheme_end + 3..];
   let path_start = after_scheme
      .find('/')
      .map_or(base_url.len(), |offset| scheme_end + 3 + offset);
   let origin = &base_url[..path_start];
   let base_path = &base_url[path_start..];
   let base_path = base_path.split(['?', '#']).next().unwrap_or(base_path);

   let combined = if reference.starts_with('/') {
      reference.to_owned()
   } else {
      let dir = match base_path.rfind('/') {
         Some(slash) => &base_path[..=slash],
         None => "/",
      };
      format!("{dir}{reference}")
   };

   let mut stack: Vec<&str> = Vec::new();
   for segment in combined.split('/') {
      match segment {
         "" | "." => {},
         ".." => {
            stack.pop();
         },
         other => stack.push(other),
      }
   }
   Some(format!("{origin}/{}", stack.join("/")))
}

/// Walk static imports from `page_scripts` (up to [`MAX_IMPORT_DEPTH`] levels
/// and [`MAX_IMPORTED_ASSETS`] extra chunks) looking for either a named
/// `ondemand.s`/`sign.o` reference or a hashed `x-web` signing chunk loaded via
/// `import(...).then(m => m.default())` containing at least two key byte
/// indices.
async fn find_signing_indices_in_scripts<F, Fut>(
   page_scripts: Vec<String>,
   fetch: F,
) -> Result<Vec<usize>, String>
where
   F: Fn(String) -> Fut + Clone + Send + Sync + 'static,
   Fut: Future<Output = Option<String>> + Send + 'static,
{
   let mut seen: HashSet<String> = HashSet::new();
   let mut level: Vec<String> = Vec::new();
   for url in page_scripts {
      if seen.insert(url.clone()) {
         level.push(url);
      }
   }
   let limit = seen.len() + MAX_IMPORTED_ASSETS;
   let mut loaded: usize = 0;
   let mut failed: usize = 0;

   for _depth in 0..=MAX_IMPORT_DEPTH {
      if level.is_empty() {
         break;
      }
      let (named, texts, level_loaded, level_failed) =
         scan_script_level(level, fetch.clone()).await;
      loaded += level_loaded;
      failed += level_failed;

      if let Some(named_url) = named {
         let Some(body) = fetch(named_url.clone()).await else {
            return Err(format!("fetch named signing script {named_url} failed"));
         };
         return ClientTransaction::parse_key_indices(&body)
            .map_err(|err| format!("parse named signing script {named_url}: {err}"));
      }

      let mut candidate_urls: Vec<String> = Vec::new();
      let mut candidate_seen: HashSet<String> = HashSet::new();
      for (script_url, text) in &texts {
         for caps in DEFAULT_IMPORT_RE.captures_iter(text) {
            if caps.get(2).map(|item| item.as_str()) != caps.get(3).map(|item| item.as_str()) {
               continue;
            }
            if let Some(spec) = caps.get(1)
               && let Some(resolved) = resolve_script_url(script_url, spec.as_str())
               && candidate_seen.insert(resolved.clone())
            {
               candidate_urls.push(resolved);
               if candidate_urls.len() >= MAX_IMPORTED_ASSETS {
                  break;
               }
            }
         }
         if candidate_urls.len() >= MAX_IMPORTED_ASSETS {
            break;
         }
      }

      if !candidate_urls.is_empty() {
         let (cand_named, cand_texts, cand_loaded, cand_failed) =
            scan_script_level(candidate_urls, fetch.clone()).await;
         loaded += cand_loaded;
         failed += cand_failed;
         if let Some(named_url) = cand_named {
            let Some(body) = fetch(named_url.clone()).await else {
               return Err(format!("fetch named signing script {named_url} failed"));
            };
            return ClientTransaction::parse_key_indices(&body)
               .map_err(|err| format!("parse named signing script {named_url}: {err}"));
         }
         // A real signing chunk holds at least two `(e[N], 16)` indices; an
         // unrelated chunk can match the pattern once by coincidence.
         for (_, text) in cand_texts {
            if let Ok(indices) = ClientTransaction::parse_key_indices(&text)
               && indices.len() >= 2
            {
               return Ok(indices);
            }
         }
      }

      let mut next_level: Vec<String> = Vec::new();
      for (script_url, text) in &texts {
         for caps in STATIC_IMPORT_RE.captures_iter(text) {
            if seen.len() >= limit {
               break;
            }
            if let Some(spec) = caps.get(1)
               && let Some(resolved) = resolve_script_url(script_url, spec.as_str())
               && seen.insert(resolved.clone())
            {
               next_level.push(resolved);
            }
         }
         if seen.len() >= limit {
            break;
         }
      }
      level = next_level;
   }

   Err(format!(
      "Signing script not found (assets: {loaded} loaded, {failed} failed)"
   ))
}

async fn scan_script_level<F, Fut>(
   urls: Vec<String>,
   fetch: F,
) -> (Option<String>, Vec<(String, String)>, usize, usize)
where
   F: Fn(String) -> Fut + Clone + Send + Sync + 'static,
   Fut: Future<Output = Option<String>> + Send + 'static,
{
   let permits = Arc::new(Semaphore::new(ASSET_FETCH_CONCURRENCY));
   let mut tasks = JoinSet::new();
   for url in urls {
      let fetch = fetch.clone();
      let permits = Arc::clone(&permits);
      tasks.spawn(async move {
         let _permit = permits.acquire_owned().await.ok()?;
         let body = fetch(url.clone()).await;
         Some((url, body))
      });
   }

   let mut texts = Vec::new();
   let mut loaded = 0_usize;
   let mut failed = 0_usize;
   while let Some(joined) = tasks.join_next().await {
      let Ok(Some((url, body))) = joined else {
         continue;
      };
      let Some(text) = body else {
         failed += 1;
         continue;
      };
      loaded += 1;
      if let Some(found) = INDICES_FILE_RE.find(&text)
         && let Some(resolved) = resolve_script_url(&url, found.as_str())
      {
         tasks.abort_all();
         return (Some(resolved), texts, loaded, failed);
      }
      texts.push((url, text));
   }
   (None, texts, loaded, failed)
}

fn now_millis() -> u64 {
   SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
      .unwrap_or(0)
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::api::http::Purpose;

   fn test_client() -> TidClient {
      let session_tids: Arc<[SessionTidShard]> = (0..SESSION_SHARDS)
         .map(|_| RwLock::new(HashMap::new()))
         .collect::<Vec<_>>()
         .into();
      let session_locks: Arc<[Mutex<()>]> = (0..SESSION_SHARDS)
         .map(|_| Mutex::new(()))
         .collect::<Vec<_>>()
         .into();
      TidClient {
         view_fallback: Arc::new(RwLock::new(None)),
         session_tids,
         session_locks,
         indices_cache: Arc::new(RwLock::new(HashMap::new())),
         http: HttpClient::new("", "", Purpose::Api),
         scripts: HttpClient::new("", "", Purpose::Script),
         sessions: None,
         proxies: None,
         operations: Operations::load(),
         last_fetch: Arc::new(Mutex::new(
            Instant::now().checked_sub(REFRESH_INTERVAL).unwrap(),
         )),
         next_refresh: Arc::new(AtomicU64::new(0)),
         refused: Arc::new(RwLock::new(HashMap::new())),
         rechecked: Arc::new(Mutex::new(None)),
         last_ops_learn: Arc::new(AtomicU64::new(0)),
         ops_reading: Arc::new(AtomicBool::new(false)),
         ops_read_began: Arc::new(AtomicU64::new(0)),
         ops_read: Arc::new(watch::channel(0).0),
         first_read_at: Arc::new(AtomicU64::new(0)),
         view_bg_sem: Arc::new(Semaphore::new(VIEW_BG_CONCURRENCY)),
         view_bg_pace: Arc::new(Mutex::new(Instant::now().checked_sub(VIEW_BG_GAP).unwrap())),
         view_bg_queued: Arc::new(StdMutex::new(HashSet::new())),
      }
   }

   /// A read that cannot be made (here, no account to load a homepage with)
   /// ends at once, wakes the call that waited on it, and is not begun again
   /// for the calls that follow within the minute.
   #[tokio::test]
   async fn a_first_read_that_fails_holds_no_call_up() {
      let tid = test_client();
      let started = Instant::now();
      timeout(Duration::from_secs(3), tid.read_operations_first())
         .await
         .expect("the call is woken when the read ends");
      assert!(started.elapsed() < FIRST_READ_PATIENCE);
      assert!(!tid.ops_reading.load(Ordering::Acquire));
      let reads = *tid.ops_read.borrow();
      assert_eq!(reads, 1);

      // Within the minute no read is begun, and nothing is waited for.
      let again = Instant::now();
      tid.read_operations_first().await;
      assert!(again.elapsed() < Duration::from_millis(500));
      assert_eq!(*tid.ops_read.borrow(), 1);

      // One read runs at a time: while one is marked running, another is
      // not begun, and a call that arrives late into it does not wait.
      tid.ops_reading.store(true, Ordering::Release);
      tid.ops_read_began
         .store(now_millis().saturating_sub(60_000), Ordering::Release);
      assert!(!tid.read_operations(None));
      let late = Instant::now();
      tid.read_operations_first().await;
      assert!(late.elapsed() < Duration::from_millis(500));
   }

   #[tokio::test]
   async fn note_refused_returns_true_first_then_false_on_duplicate() {
      let tid = test_client();
      let path = "/i/api/graphql/abc/TweetDetail";

      assert!(tid.note_refused("GET", path).await);
      assert!(!tid.note_refused("GET", path).await);
      assert!(tid.is_refused("GET", path).await);

      assert!(tid.note_refused("POST", path).await);
      assert!(!tid.note_refused("POST", path).await);

      tid.clear_refused("GET", path).await;
      assert!(tid.note_refused("GET", path).await);

      tid.refused.write().unwrap().insert(
         TidClient::refusal_key("GET", path),
         Instant::now().checked_sub(REFUSAL_INTERVAL).unwrap(),
      );
      assert!(tid.note_refused("GET", path).await);
   }

   #[test]
   fn resolves_relative_script_urls() {
      let base = "https://abs.twimg.com/x-web/x-web/entry-client-Ab1.js";
      assert_eq!(
         resolve_script_url(base, "./assets/Lvl_1.js").as_deref(),
         Some("https://abs.twimg.com/x-web/x-web/assets/Lvl_1.js")
      );
      assert_eq!(
         resolve_script_url(
            "https://abs.twimg.com/x-web/x-web/assets/Lvl_1.js",
            "../sign.o-abc.js"
         )
         .as_deref(),
         Some("https://abs.twimg.com/x-web/x-web/sign.o-abc.js")
      );
      assert_eq!(
         resolve_script_url(base, "/root/file.js").as_deref(),
         Some("https://abs.twimg.com/root/file.js")
      );
      assert!(classify_homepage_redirect("/account/access").is_some());
      assert!(
         classify_homepage_redirect("https://x.com/i/flow/login?redirect_after_login=%2F")
            .is_some()
      );
      assert!(classify_homepage_redirect("/home").is_none());
      assert_eq!(
         resolve_x_redirect("/home").as_deref(),
         Some("https://x.com/home")
      );
      assert!(resolve_x_redirect("https://evil.example/home").is_none());
   }

   #[tokio::test]
   async fn finds_signing_indices_in_hashed_x_web_build() {
      let base = "https://abs.twimg.com/x-web/x-web";
      let entry = format!("{base}/entry-client-Ab1.js");
      let routes = Arc::new(HashMap::from([
         (
            entry.clone(),
            r#"import{a as b}from"./assets/Lvl_1.js";import"./assets/Css1.js";"#.to_owned(),
         ),
         (
            format!("{base}/assets/Lvl_1.js"),
            concat!(
               r#"import("./One.js").then(e=>e.default());"#,
               r#"import(`./None.js`).then(n=>n.default());"#,
               r#"import('./Sg_9x.js').then((t) => t.default());"#,
               r#"import("./Plain.js").then(e=>e.foo())"#,
            )
            .to_owned(),
         ),
         (format!("{base}/assets/Css1.js"), String::new()),
         (format!("{base}/assets/One.js"), "x=(a[5], 16)".to_owned()),
         (format!("{base}/assets/None.js"), "nothing here".to_owned()),
         (
            format!("{base}/assets/Sg_9x.js"),
            "let a=t;x=(a[3], 16);y=(a[7], 16);z=(a[1], 16)".to_owned(),
         ),
         (
            format!("{base}/assets/Plain.js"),
            "x=(a[9], 16);y=(a[8], 16)".to_owned(),
         ),
      ]));

      let indices = find_signing_indices_in_scripts(vec![entry], move |url| {
         let routes = Arc::clone(&routes);
         async move { routes.get(&url).cloned() }
      })
      .await
      .expect("discovered hashed signing chunk");

      assert_eq!(indices, vec![3, 7, 1]);
   }

   #[tokio::test]
   async fn prefers_named_sign_o_reference_over_hashed_candidates() {
      let base = "https://abs.twimg.com/x-web/x-web";
      let entry = format!("{base}/entry-client-Ab1.js");
      let routes = Arc::new(HashMap::from([
         (
            entry.clone(),
            r#"import("./assets/Hash1.js").then(e=>e.default());import("./sign.o-abc123.js")"#
               .to_owned(),
         ),
         (
            format!("{base}/sign.o-abc123.js"),
            "x=(a[19], 16);y=(a[15], 16)".to_owned(),
         ),
         (
            format!("{base}/assets/Hash1.js"),
            "x=(a[1], 16);y=(a[2], 16)".to_owned(),
         ),
      ]));

      let indices = find_signing_indices_in_scripts(vec![entry], move |url| {
         let routes = Arc::clone(&routes);
         async move { routes.get(&url).cloned() }
      })
      .await
      .expect("discovered named signing chunk");

      assert_eq!(indices, vec![19, 15]);
   }

   #[tokio::test]
   async fn per_account_tids_stay_isolated_and_invalidate_independently() {
      let tid = test_client();
      let make_html = |key_b64: &str| {
         format!(
            r#"<html><head><meta name="twitter-site-verification" content="{key_b64}"/></head><body>
            <svg id="loading-x-anim-0"><path d="M0 0 0 0C10 20 30 40 50 60 70 80 90 100 110 120"/></svg>
            <svg id="loading-x-anim-1"><path d="M0 0 0 0C10 20 30 40 50 60 70 80 90 100 110 120"/></svg>
            <svg id="loading-x-anim-2"><path d="M0 0 0 0C10 20 30 40 50 60 70 80 90 100 110 120"/></svg>
            <svg id="loading-x-anim-3"><path d="M0 0 0 0C10 20 30 40 50 60 70 80 90 100 110 120"/></svg>
            </body></html>"#
         )
      };
      let mut raw1 = [1_u8; 48];
      raw1[0] = 0;
      let mut raw2 = [2_u8; 48];
      raw2[0] = 0;
      let key1 = data_encoding::BASE64.encode(&raw1);
      let key2 = data_encoding::BASE64.encode(&raw2);
      let ct1 =
         Arc::new(ClientTransaction::from_indices(&make_html(&key1), &[0, 1, 2, 3]).unwrap());
      let ct2 =
         Arc::new(ClientTransaction::from_indices(&make_html(&key2), &[0, 1, 2, 3]).unwrap());

      let now = Instant::now();
      for (sid, ct) in [(10_i64, ct1), (20_i64, ct2)] {
         tid.session_tids[session_shard_index(sid)]
            .write()
            .unwrap()
            .insert(sid, SessionTidEntry::Ready {
               client:        ct,
               last_tid_time: Arc::new(AtomicU32::new(0)),
               refresh_at:    now + Duration::from_hours(4),
               hard_until:    now + Duration::from_hours(5),
            });
      }

      let id1 = tid
         .generate_for_session(10, true, "GET", "/i/api/graphql/abc/SearchTimeline")
         .await
         .unwrap();
      let id2 = tid
         .generate_for_session(20, true, "GET", "/i/api/graphql/abc/SearchTimeline")
         .await
         .unwrap();
      assert_ne!(id1, id2);

      // Invalidating session 10 removes only session 10; session 20 still mints
      // and session 10 (strict) does NOT fall back to view_fallback.
      tid.invalidate_session(10);
      assert!(
         tid.generate_for_session(10, true, "GET", "/i/api/graphql/abc/SearchTimeline")
            .await
            .is_none()
      );
      assert!(
         tid.generate_for_session(20, true, "GET", "/i/api/graphql/abc/SearchTimeline")
            .await
            .is_some()
      );
   }
}
