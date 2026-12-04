//! Transaction ID generation for Twitter/X API requests.
//!
//! Uses the `xitter-txid` crate to generate client transaction IDs
//! matching what the X web app sends. This is required for cookie-based
//! sessions to get full API responses (e.g., conversation-grouped entries
//! in `UserTweetsAndReplies`).

use std::{
   collections::HashMap,
   sync::{
      Arc,
      RwLock,
      atomic::{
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
use tokio::sync::Mutex;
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

/// Cached transaction ID client that refreshes periodically.
#[derive(Clone)]
pub struct TidClient {
   inner:        Arc<RwLock<Option<ClientTransaction>>>,
   http:         HttpClient,
   /// Loads the web client's script chunks from abs.twimg.com.
   scripts:      HttpClient,
   sessions:     Option<SessionPool>,
   proxies:      Option<Arc<ProxyPool>>,
   operations:   Operations,
   last_fetch:   Arc<Mutex<Instant>>,
   /// Unix millis before which `ensure_fresh` can return without locking.
   next_refresh: Arc<AtomicU64>,
   refused:      Arc<RwLock<HashMap<String, Instant>>>,
   /// When GraphQL operations were last read again after an empty answer.
   rechecked:    Arc<Mutex<Option<Instant>>>,
}

/// How often to refresh the TID client.
const REFRESH_INTERVAL: Duration = Duration::from_hours(1);

/// How long to wait before retrying a failed bootstrap.
const RETRY_INTERVAL: Duration = Duration::from_mins(5);

/// How long an endpoint keeps being asked without a transaction ID after X
/// refused one. Short enough that the endpoint recovers on its own once X
/// starts accepting IDs again.
const REFUSAL_INTERVAL: Duration = Duration::from_mins(10);

/// Shortest gap between two reads of the operations prompted by empty
/// answers. A deploy is caught on the first one; the rest are X blips.
const RECHECK_INTERVAL: Duration = Duration::from_mins(1);

impl TidClient {
   pub fn new(
      http: HttpClient,
      scripts: HttpClient,
      sessions: SessionPool,
      proxies: Option<Arc<ProxyPool>>,
      operations: Operations,
   ) -> Self {
      Self {
         inner: Arc::new(RwLock::new(None)),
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
      }
   }

   /// Warm the transaction ID client and live GraphQL operations at startup so
   /// the first visitor does not wait for the homepage and script fetch.
   pub async fn warmup(&self) {
      self.ensure_fresh().await;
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
      let outcome = match self.fetch_home().await {
         Ok((home, egress)) => self.operations.learn(&self.scripts, &egress, &home).await,
         Err(err) => Err(err),
      };
      if let Err(err) = outcome {
         tracing::warn!("could not read GraphQL operations from X's client: {err}");
      }
   }

   /// Same as [`Self::generate_for`], for a GET.
   ///
   /// X hashes the method into the transaction ID, so a POST must not reuse
   /// this: pass the method to [`Self::generate_for`] instead.
   pub async fn generate_for(&self, method: &str, path: &str) -> Option<String> {
      if self.is_refused(method, path).await {
         return None;
      }
      self.ensure_fresh().await;
      let guard = self
         .inner
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      guard
         .as_ref()
         .map(|ct| ct.generate_transaction_id(method, path))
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
      // Expired entries are dropped here so the map cannot grow forever.
      // Only an expired entry takes the write lock; the common case of no
      // entry at all stays a shared read.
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

   /// Refresh the TID client if stale.
   ///
   /// With no client at all the caller waits for the bootstrap: there is
   /// nothing to mint an id from, and a request sent without one comes back as
   /// a bodyless 404 that has nothing to do with the account. Startup warms
   /// this in the background, but a settings write that arrived in the same
   /// instant used to skip the wait through `try_lock` and cost its account an
   /// hour of being believed refused.
   ///
   /// Once a client exists the hourly refresh runs in the background so no
   /// request pays for two page fetches; concurrent callers use the existing
   /// (possibly stale) client.
   async fn ensure_fresh(&self) {
      if now_millis() < self.next_refresh.load(Ordering::Relaxed) {
         return;
      }

      let bootstrapping = self
         .inner
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .is_none();
      let mut last = if bootstrapping {
         self.last_fetch.lock().await
      } else {
         match self.last_fetch.try_lock() {
            Ok(last) => last,
            Err(_) => return, // another task is already refreshing
         }
      };

      if last.elapsed() < REFRESH_INTERVAL {
         return;
      }

      if self
         .inner
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .is_none()
      {
         let outcome = self.fetch_client().await;
         Self::record_refresh(&mut last, &self.next_refresh, &outcome);
         if let Ok(ct) = outcome {
            *self
               .inner
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ct);
         }
         return;
      }

      // Claim the window before spawning so concurrent callers do not each
      // start a refresh; a failure rewinds it to the retry interval.
      *last = Instant::now();
      self.next_refresh.store(
         now_millis().saturating_add(u64::try_from(REFRESH_INTERVAL.as_millis()).unwrap_or(0)),
         Ordering::Relaxed,
      );
      drop(last);
      let this = self.clone();
      tokio::spawn(async move {
         let outcome = this.fetch_client().await;
         let mut last = this.last_fetch.lock().await;
         Self::record_refresh(&mut last, &this.next_refresh, &outcome);
         if let Ok(ct) = outcome {
            *this
               .inner
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(ct);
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
            // Back off, or a persistent failure re-bootstraps on every request.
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

   /// Fetch the x.com homepage and ondemand JS to create a new
   /// [`ClientTransaction`]. The GraphQL operations are read from the same
   /// homepage in the background.
   async fn fetch_client(&self) -> Result<ClientTransaction, String> {
      let (home_html, egress) = self.fetch_home().await?;

      let js_url = ClientTransaction::extract_ondemand_url(&home_html)
         .map_err(|err| format!("extract ondemand URL: {err}"))?;
      let js_text = operations::fetch_script(&self.scripts, &egress, &js_url).await?;

      let operations = self.operations.clone();
      let scripts = self.scripts.clone();
      let home = home_html.clone();
      let learn_egress = egress.clone();
      tokio::spawn(async move {
         if let Err(err) = operations.learn(&scripts, &learn_egress, &home).await {
            tracing::warn!("could not read GraphQL operations from X's client: {err}");
         }
      });

      ClientTransaction::new(&home_html, &js_text)
         .map_err(|err| format!("create TID client: {err}"))
   }

   /// Load the logged-in x.com homepage.
   ///
   /// This is a page load, so it carries navigation fetch metadata rather than
   /// the API client's XHR defaults, and it goes out as the browser of the
   /// account whose cookie it uses. Client hints and user agent stay with that
   /// browser profile.
   async fn fetch_home(&self) -> Result<(String, Egress), String> {
      let mut headers = HeaderMap::new();
      headers.insert(
         header::ACCEPT,
         header::HeaderValue::from_static(
            "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/\
             apng,*/*;q=0.8,application/signed-exchange;v=b3;q=0.7",
         ),
      );
      headers.insert(
         "sec-fetch-dest",
         header::HeaderValue::from_static("document"),
      );
      headers.insert(
         "sec-fetch-mode",
         header::HeaderValue::from_static("navigate"),
      );
      headers.insert("sec-fetch-site", header::HeaderValue::from_static("none"));
      headers.insert("sec-fetch-user", header::HeaderValue::from_static("?1"));
      headers.insert(
         "upgrade-insecure-requests",
         header::HeaderValue::from_static("1"),
      );
      headers.insert("priority", header::HeaderValue::from_static("u=0, i"));

      // Logged-out visitors get a stripped shell built from a different bundle
      // that carries no chunk manifest, so the bootstrap needs a session cookie
      // to reach the client-web app the transaction ID is derived from.
      let (session_id, cookie) = self
         .sessions
         .as_ref()
         .and_then(SessionPool::cookie_header)
         .ok_or("no cookie session available for TID bootstrap")?;
      headers.insert(
         header::COOKIE,
         cookie
            .parse()
            .map_err(|_| "invalid cookie header value".to_owned())?,
      );
      let egress = Egress {
         session:  session_id,
         proxy:    self
            .proxies
            .as_ref()
            .map(|pool| pool.for_session(session_id)),
         identity: None,
      };

      let home_html = self
         .http
         .get_on("https://x.com", &headers, Some(&egress))
         .await
         .map_err(|err| format!("fetch x.com: {err}"))?
         .text()
         .await
         .map_err(|err| format!("read x.com body: {err}"))?;
      Ok((home_html, egress))
   }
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
      TidClient {
         inner:        Arc::new(RwLock::new(None)),
         http:         HttpClient::new("", "", Purpose::Api),
         scripts:      HttpClient::new("", "", Purpose::Script),
         sessions:     None,
         proxies:      None,
         operations:   Operations::load(),
         last_fetch:   Arc::new(Mutex::new(
            Instant::now().checked_sub(REFRESH_INTERVAL).unwrap(),
         )),
         next_refresh: Arc::new(AtomicU64::new(0)),
         refused:      Arc::new(RwLock::new(HashMap::new())),
         rechecked:    Arc::new(Mutex::new(None)),
      }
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
}
