//! Verify unchecked search accounts independently of visitor traffic, with
//! live per-exit pacing (residential vs non-residential proxies) persisted in
//! Postgres and editable on `/admin/stats/pacing`.

use std::{
   env,
   sync::{
      Arc,
      PoisonError,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicU64,
         Ordering,
      },
   },
   time::Duration,
};

use ring::rand::{
   SecureRandom as _,
   SystemRandom,
};
use serde::{
   Deserialize,
   Serialize,
};
use tokio::time::{
   Instant,
   sleep,
   sleep_until,
   timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use super::{
   ApiClient,
   client::search_answer_is_empty,
   endpoints,
   filters::format_gap_ms,
   schema::SearchTimelineData,
};
use crate::error::{
   Error,
   Result,
};

const WORDS: [&str; 40] = [
   "pets", "music", "football", "recipes", "movies", "weather", "coffee", "travel", "dogs", "cats",
   "memes", "gaming", "basketball", "art", "photography", "cars", "books", "fashion", "fitness",
   "space", "history", "gardening", "pizza", "hiking", "anime", "baking", "soccer", "nature",
   "comedy", "science", "camping", "tennis", "sneakers", "makeup", "guitar", "fishing", "beach",
   "running", "design", "christmas",
];
/// Default gap between two search-verification probes over a residential proxy
/// (each account has its own sticky residential exit).
pub const DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS: u64 = 1_000;
/// Default gap between two search-verification probes when not routing over a
/// residential proxy (SOCKS5 / `proxies.txt` exits).
pub const DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS: u64 = 3_000;
/// Upper bound on configurable search-check gaps (60 seconds).
pub const SEARCH_CHECK_MAX_GAP_MS: u64 = 60_000;

const CHECK_EVERY: Duration = Duration::from_mins(30);
const CHECK_TIMEOUT: Duration = Duration::from_secs(25);

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const START_PATIENCE: Duration = Duration::from_secs(3);
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS search_check_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   residential_gap_ms bigint NOT NULL,
   non_residential_gap_ms bigint NOT NULL,
   updated_at bigint NOT NULL
);
";

/// Live pacing settings for `search_check` (`SearchTimeline` verification).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchCheckSettings {
   pub residential_gap_ms:     u64,
   pub non_residential_gap_ms: u64,
}

impl Default for SearchCheckSettings {
   fn default() -> Self {
      Self {
         residential_gap_ms:     DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS,
         non_residential_gap_ms: DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS,
      }
   }
}

/// JSON payload accepted by `/admin/stats/pacing/search-check/settings`.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct SearchCheckInput {
   pub residential_gap_ms:     u64,
   pub non_residential_gap_ms: u64,
}

impl SearchCheckInput {
   pub fn validate(self) -> std::result::Result<SearchCheckSettings, String> {
      if self.residential_gap_ms > SEARCH_CHECK_MAX_GAP_MS {
         return Err(format!(
            "Residential proxy interval must be between 0 and {} seconds.",
            SEARCH_CHECK_MAX_GAP_MS / 1_000
         ));
      }
      if self.non_residential_gap_ms > SEARCH_CHECK_MAX_GAP_MS {
         return Err(format!(
            "Non-residential proxy interval must be between 0 and {} seconds.",
            SEARCH_CHECK_MAX_GAP_MS / 1_000
         ));
      }
      Ok(SearchCheckSettings {
         residential_gap_ms:     self.residential_gap_ms,
         non_residential_gap_ms: self.non_residential_gap_ms,
      })
   }
}

/// Snapshot of search-verification pacing and queue depth for `/admin/stats/pacing`.
#[derive(Clone, Debug, Serialize)]
pub struct SearchCheckPanel {
   pub settings:    SearchCheckSettings,
   pub pending:     usize,
   pub saved_at:    Option<i64>,
   pub store_error: Option<String>,
}

/// Human-readable one-liner describing saved search-check settings.
#[must_use]
pub fn describe_search_check(settings: SearchCheckSettings) -> String {
   format!(
      "Residential proxies every {} · other proxies every {}.",
      format_gap_ms(settings.residential_gap_ms),
      format_gap_ms(settings.non_residential_gap_ms),
   )
}

/// Short badge label for the `/admin/stats/pacing` toolbar.
#[must_use]
pub fn search_check_tally(settings: SearchCheckSettings) -> String {
   format!(
      "Search check: {} resi · {} other",
      format_gap_ms(settings.residential_gap_ms),
      format_gap_ms(settings.non_residential_gap_ms),
   )
}

/// Live, Postgres-persisted pacing settings for search verification.
pub struct SearchCheck {
   residential_gap_ms:     AtomicU64,
   non_residential_gap_ms: AtomicU64,
   saved_at:               RwLock<Option<i64>>,
   error:                  RwLock<Option<String>>,
   unread:                 AtomicBool,
   in_memory:              bool,
   db:                     tokio::sync::Mutex<Option<Client>>,
}

impl SearchCheck {
   /// Build an in-memory instance for tests (defaults: 1s residential, 3s other).
   #[must_use]
   pub fn in_memory() -> Arc<Self> {
      Arc::new(Self {
         residential_gap_ms:     AtomicU64::new(DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS),
         non_residential_gap_ms: AtomicU64::new(DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS),
         saved_at:               RwLock::new(None),
         error:                  RwLock::new(None),
         unread:                 AtomicBool::new(false),
         in_memory:              true,
         db:                     tokio::sync::Mutex::new(None),
      })
   }

   /// Open with compiled defaults (`1s` residential / `3s` other) and lay any
   /// saved Postgres override over them.
   pub async fn open() -> Arc<Self> {
      let this = Arc::new(Self {
         residential_gap_ms:     AtomicU64::new(DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS),
         non_residential_gap_ms: AtomicU64::new(DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS),
         saved_at:               RwLock::new(None),
         error:                  RwLock::new(None),
         unread:                 AtomicBool::new(false),
         in_memory:              false,
         db:                     tokio::sync::Mutex::new(None),
      });
      let _ = timeout(START_PATIENCE, this.restore()).await;
      this
   }

   fn note_error(&self, message: String) {
      *self.error.write().unwrap_or_else(PoisonError::into_inner) = Some(message);
   }

   async fn connect() -> std::result::Result<Client, tokio_postgres::Error> {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
      tokio::spawn(async move {
         if connection.await.is_err() {
            tracing::warn!("postgres search-check settings connection closed");
         }
      });
      client.batch_execute(SCHEMA).await?;
      Ok(client)
   }

   async fn with<T>(
      &self,
      work: impl AsyncFnOnce(&Client) -> std::result::Result<T, tokio_postgres::Error>,
   ) -> std::result::Result<T, String> {
      let mut db = self.db.lock().await;
      if db.as_ref().is_none_or(Client::is_closed) {
         *db = Some(Self::connect().await.map_err(|err| err.to_string())?);
      }
      let Some(client) = db.as_ref() else {
         return Err("postgres: no connection".to_owned());
      };
      work(client).await.map_err(|err| err.to_string())
   }

   #[must_use]
   pub fn unread(&self) -> bool {
      self.unread.load(Ordering::Relaxed)
   }

   pub async fn restore(&self) {
      if self.in_memory {
         return;
      }
      let read = self
         .with(async |db| {
            db.query_opt(
               "SELECT residential_gap_ms, non_residential_gap_ms, updated_at \
                FROM search_check_settings WHERE id = 1",
               &[],
            )
            .await
         })
         .await;
      match read {
         Ok(Some(row)) => {
            let resi: i64 = row
               .try_get(0)
               .unwrap_or(DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS as i64);
            let other: i64 = row
               .try_get(1)
               .unwrap_or(DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS as i64);
            let updated: i64 = row.try_get(2).unwrap_or(0);
            let resi = u64::try_from(resi.max(0))
               .unwrap_or(DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS)
               .min(SEARCH_CHECK_MAX_GAP_MS);
            let other = u64::try_from(other.max(0))
               .unwrap_or(DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS)
               .min(SEARCH_CHECK_MAX_GAP_MS);
            self.residential_gap_ms.store(resi, Ordering::Relaxed);
            self.non_residential_gap_ms.store(other, Ordering::Relaxed);
            *self.saved_at.write().unwrap_or_else(PoisonError::into_inner) =
               (updated > 0).then_some(updated);
            *self.error.write().unwrap_or_else(PoisonError::into_inner) = None;
            self.unread.store(false, Ordering::Relaxed);
         },
         Ok(None) => {
            *self.error.write().unwrap_or_else(PoisonError::into_inner) = None;
            self.unread.store(false, Ordering::Relaxed);
         },
         Err(err) => {
            self.unread.store(true, Ordering::Relaxed);
            self.note_error(err);
         },
      }
   }

   #[must_use]
   pub fn settings(&self) -> SearchCheckSettings {
      SearchCheckSettings {
         residential_gap_ms:     self.residential_gap_ms.load(Ordering::Relaxed),
         non_residential_gap_ms: self.non_residential_gap_ms.load(Ordering::Relaxed),
      }
   }

   #[must_use]
   pub fn gap(&self, is_residential: bool) -> Duration {
      let ms = if is_residential {
         self.residential_gap_ms.load(Ordering::Relaxed)
      } else {
         self.non_residential_gap_ms.load(Ordering::Relaxed)
      };
      Duration::from_millis(ms)
   }

   #[must_use]
   pub fn panel(&self, pending: usize) -> SearchCheckPanel {
      SearchCheckPanel {
         settings:    self.settings(),
         pending,
         saved_at:    *self.saved_at.read().unwrap_or_else(PoisonError::into_inner),
         store_error: self.error.read().unwrap_or_else(PoisonError::into_inner).clone(),
      }
   }

   pub async fn save(&self, settings: SearchCheckSettings) -> std::result::Result<(), String> {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      if !self.in_memory {
         let resi = i64::try_from(settings.residential_gap_ms).unwrap_or(i64::MAX);
         let other = i64::try_from(settings.non_residential_gap_ms).unwrap_or(i64::MAX);
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO search_check_settings \
                   (id, residential_gap_ms, non_residential_gap_ms, updated_at) \
                   VALUES (1, $1, $2, $3) \
                   ON CONFLICT (id) DO UPDATE SET \
                      residential_gap_ms = EXCLUDED.residential_gap_ms, \
                      non_residential_gap_ms = EXCLUDED.non_residential_gap_ms, \
                      updated_at = EXCLUDED.updated_at",
                  &[&resi, &other, &now],
               )
               .await
               .map(|_| ())
            })
            .await?;
      }
      self
         .residential_gap_ms
         .store(settings.residential_gap_ms, Ordering::Relaxed);
      self
         .non_residential_gap_ms
         .store(settings.non_residential_gap_ms, Ordering::Relaxed);
      *self.saved_at.write().unwrap_or_else(PoisonError::into_inner) = Some(now);
      *self.error.write().unwrap_or_else(PoisonError::into_inner) = None;
      self.unread.store(false, Ordering::Relaxed);
      Ok(())
   }

   pub async fn reset(&self) -> std::result::Result<bool, String> {
      let cleared = if self.in_memory {
         self
            .saved_at
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
      } else {
         let rows = self
            .with(async |db| {
               db.execute("DELETE FROM search_check_settings WHERE id = 1", &[])
                  .await
            })
            .await?;
         rows > 0
      };
      self
         .residential_gap_ms
         .store(DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS, Ordering::Relaxed);
      self
         .non_residential_gap_ms
         .store(DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS, Ordering::Relaxed);
      *self.saved_at.write().unwrap_or_else(PoisonError::into_inner) = None;
      *self.error.write().unwrap_or_else(PoisonError::into_inner) = None;
      self.unread.store(false, Ordering::Relaxed);
      Ok(cleared)
   }
}

#[expect(
   clippy::multiple_inherent_impl,
   reason = "the search check is split from GraphQL endpoint methods"
)]
impl ApiClient {
   /// Per-account pacing interval for search verification: shorter on sticky
   /// residential proxies, longer on shared/datacenter exits.
   fn search_check_gap(&self, session_id: i64) -> Duration {
      let is_residential = self.app_exit_with_kind(session_id).1;
      self.search_check().gap(is_residential)
   }

   pub fn spawn_search_check(&self) {
      let client = self.clone();
      tokio::spawn(async move {
         loop {
            client.check_search_accounts().await;
            client.recover_demoted_search_accounts().await;
            // Until the next scan, an account the pool moves into a search
            // pool is checked as it arrives: it is counted out of that pool
            // and serves no search before it has been. It alone is asked.
            // The scan of every unverified account, and the demoted ones
            // tried again after it, keep to their half hour however many
            // arrive, so no account is asked the more often for it.
            let next_scan = Instant::now() + CHECK_EVERY;
            loop {
               tokio::select! {
                  () = sleep_until(next_scan) => break,
                  () = client.search_check_wakeup.notified() => break,
                  arrived = client.sessions.search_arrivals() => {
                     client.check_arrivals(arrived).await;
                  },
               }
            }
         }
      });
   }

   async fn check_search_accounts(&self) {
      let ids = self
         .sessions
         .search_audit_ids(endpoints::GRAPH_SEARCH_TIMELINE)
         .await;
      self
         .check_accounts(ids, "checking which accounts X lets search")
         .await;
   }

   /// Check the accounts the pool has just moved into a search pool, the
   /// ones of them that still wait for it: a scan, or an operator, can have
   /// got to one first, and one that is resting is left to the scan.
   async fn check_arrivals(&self, arrived: Vec<i64>) {
      let waiting = self
         .sessions
         .search_audit_ids(endpoints::GRAPH_SEARCH_TIMELINE)
         .await;
      let ids = arrived
         .into_iter()
         .filter(|id| waiting.contains(id))
         .collect();
      self
         .check_accounts(ids, "checking the accounts moved into search")
         .await;
   }

   /// Ask each of `ids` for a search, paced by [`Self::search_check_gap`], and
   /// record what X answered it.
   async fn check_accounts(&self, ids: Vec<i64>, what: &'static str) {
      let api = endpoints::GRAPH_SEARCH_TIMELINE;
      if ids.is_empty() {
         return;
      }
      tracing::info!(count = ids.len(), "{what}");
      let (mut allowed, mut demoted, mut rejected, mut unknown) =
         (0_usize, 0_usize, 0_usize, 0_usize);
      for id in ids {
         let started = Instant::now();
         let res = timeout(CHECK_TIMEOUT, self.search_as(id)).await;
         let no_session = matches!(res, Ok(Err(Error::NoSessions)));
         match res {
            Ok(Ok(true)) => {
               self.sessions.mark_verified(id, api).await;
               self.sessions.record_tweet_search_ok(id, true);
               allowed += 1;
            },
            Ok(Err(Error::AccountRefused)) => {
               // `graphql_attempt` already marked the account suspended and
               // moved it to the view pool on `LatestTabSrpDenySuspendedUsers`.
               demoted += 1;
            },
            Ok(Err(Error::SearchTimelineFailed)) if self.sessions.tweet_search_healthy() => {
               self
                  .sessions
                  .demote_to_view(
                     id,
                     Some(crate::stats::Restriction::SearchBanned),
                     "Search audit failed with Internal server error",
                  )
                  .await;
               demoted += 1;
            },
            Ok(Err(Error::SessionRejected(_))) => {
               self.sessions.mark_rejected(id).await;
               rejected += 1;
            },
            _ => unknown += 1,
         }
         if !no_session
            && let Some(remaining) = self.search_check_gap(id).checked_sub(started.elapsed())
         {
            sleep(remaining).await;
         }
      }
      tracing::info!(allowed, demoted, rejected, unknown, "search check done");
   }

   async fn recover_demoted_search_accounts(&self) {
      let ids = self.sessions.demoted_search_candidates(8).await;
      if ids.is_empty() {
         return;
      }
      let mut reinstated = 0_usize;
      for id in ids {
         let started = Instant::now();
         match timeout(CHECK_TIMEOUT, self.probe_search_capable(id)).await {
            Ok(Ok(true)) => {
               self.sessions.reinstate(id).await;
               self
                  .sessions
                  .mark_verified(id, endpoints::GRAPH_SEARCH_TIMELINE)
                  .await;
               self.sessions.record_tweet_search_ok(id, true);
               reinstated += 1;
            },
            Ok(Err(Error::AccountRefused)) => {
               // `LatestTabSrpDenySuspendedUsers`: `graphql_attempt` already
               // marked the account suspended so `demoted_search_candidates`
               // stops re-probing it.
            },
            Ok(Err(Error::SessionRejected(_))) => {
               self.sessions.mark_rejected(id).await;
               self.sessions.clear_demoted_from_search(id).await;
            },
            Ok(Err(Error::IpThrottled | Error::RateLimited)) => break,
            _ => {},
         }
         if let Some(remaining) = self.search_check_gap(id).checked_sub(started.elapsed()) {
            sleep(remaining).await;
         }
      }
      if reinstated != 0 {
         tracing::info!(reinstated, "recovered demoted search accounts");
      }
   }

   /// The words and the tab an account is checked with. For one the register
   /// tool made this can be its first search here, so it is asked what someone
   /// might ask, on the tab the app opens, and not what every other is asked.
   pub(super) fn check_search(&self, session_id: i64) -> (&'static str, &'static str) {
      if !self.sessions.is_registered(session_id) {
         return ("news", "Latest");
      }
      let mut raw = [0_u8; 2];
      let _ = SystemRandom::new().fill(&mut raw);
      (WORDS[usize::from(u16::from_le_bytes(raw)) % WORDS.len()], "Top")
   }

   async fn search_as(&self, session_id: i64) -> Result<bool> {
      let api = self.search_probe_endpoint_for(self.sessions.is_registered(session_id));
      let session = self.sessions.acquire_id(session_id, api).await?;
      if self.liveness().enabled() && self.sessions.is_search_session(session_id) {
         self.liveness_badge(&session).await;
      }
      let (words, tab) = self.check_search(session_id);
      self
         .graphql_request_inner::<SearchTimelineData>(
            &session,
            api,
            &endpoints::search_vars(words, None, tab),
            endpoints::SEARCH_FEATURES,
            None,
         )
         .await
         .map(|(_, body)| !search_answer_is_empty(&body.text()))
   }
}

#[cfg(test)]
mod tests {
   use std::time::Duration;

   use super::*;

   #[tokio::test]
   async fn search_check_defaults_to_1s_residential_3s_other_and_validates() {
      let sc = SearchCheck::in_memory();
      assert_eq!(sc.gap(true), Duration::from_secs(1));
      assert_eq!(sc.gap(false), Duration::from_secs(3));

      assert!(
         SearchCheckInput {
            residential_gap_ms:     SEARCH_CHECK_MAX_GAP_MS + 1,
            non_residential_gap_ms: 3_000,
         }
         .validate()
         .is_err()
      );
      let valid = SearchCheckInput {
         residential_gap_ms:     500,
         non_residential_gap_ms: 2_000,
      }
      .validate()
      .unwrap();
      sc.save(valid).await.unwrap();
      assert_eq!(sc.gap(true), Duration::from_millis(500));
      assert_eq!(sc.gap(false), Duration::from_secs(2));
      assert!(sc.panel(7).saved_at.is_some());

      assert!(sc.reset().await.unwrap());
      assert_eq!(sc.gap(true), Duration::from_secs(1));
      assert_eq!(sc.gap(false), Duration::from_secs(3));
      assert!(sc.panel(0).saved_at.is_none());
   }
}
