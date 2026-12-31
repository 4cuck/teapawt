//! Turn off the settings that hide posts from a cookie account.
//!
//! A fresh account hides sensitive media, and its search leaves out sensitive
//! posts and anything from an account it blocked or muted. That leaks into
//! teapawt search, so each cookie session is asked once to show sensitive
//! media and to switch both search settings off.
//!
//! The account is asked as the client its searches go out as. As the web
//! client that takes a visit to x.com, for the check Cloudflare makes there
//! and for a transaction id. As X's Android app it is the writes alone, and an
//! account that is only ever used as the app is never seen in a browser.
//!
//! The adult birthdate that lifts X's age gate is written during signup, so
//! nothing here touches the profile. Rewriting it on an account that already
//! had one was what broke the signup flow.

use std::{
   collections::BTreeMap,
   env,
   future::Future,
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

use axum::http::header;
use bytes::Bytes;
use serde::{
   Deserialize,
   Serialize,
};
use tokio::time::{
   Instant,
   sleep,
   timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use super::{
   ApiClient,
   SessionLease,
   android,
   auth::SuspensionProbe,
   endpoints,
   methods::SendAs,
};
use crate::{
   error::{
      Error,
      Result,
   },
   types::SessionKind,
};

/// "Display media that may contain sensitive content", the toggle on
/// x.com/settings/content_you_see.
const DISPLAY_SENSITIVE_BODY: &str = concat!(
   "include_mention_filter=true&include_nsfw_user_flag=true&include_nsfw_admin_flag=true",
   "&include_ranked_timeline=true&include_alt_text_compose=true",
   "&include_ext_dm_av_call_settings=true&display_sensitive_media=true",
);

/// The two toggles under that page's search settings: `optInFiltering` is
/// "Hide sensitive content", `optInBlocking` is "Remove blocked and muted
/// accounts". Both are on for a new account.
const SEARCH_SAFETY_BODY: &str = r#"{"optInFiltering":false,"optInBlocking":false}"#;

/// The media toggle as the Android app writes it: the one setting that
/// changes, where the web client's form names what it has X send back too.
const DISPLAY_SENSITIVE_FIELD: &str = "display_sensitive_media=true";

/// Default gap between two accounts clearing NSFW / search-safety filters over
/// a residential proxy (each account has its own sticky residential exit).
pub const DEFAULT_RESIDENTIAL_GAP_MS: u64 = 1_000;
/// Default gap between two accounts when not routing over a residential proxy
/// (e.g. SOCKS5 / `proxies.txt` exits).
pub const DEFAULT_NON_RESIDENTIAL_GAP_MS: u64 = 3_000;
/// Upper bound on configurable filter-sync gaps (60 seconds).
pub const FILTER_SYNC_MAX_GAP_MS: u64 = 60_000;

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const START_PATIENCE: Duration = Duration::from_secs(3);
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS filter_sync_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   residential_gap_ms bigint NOT NULL,
   non_residential_gap_ms bigint NOT NULL,
   updated_at bigint NOT NULL
);
";

/// Live pacing settings for clearing NSFW / search-safety filters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterSyncSettings {
   pub residential_gap_ms:     u64,
   pub non_residential_gap_ms: u64,
}

impl Default for FilterSyncSettings {
   fn default() -> Self {
      Self {
         residential_gap_ms:     DEFAULT_RESIDENTIAL_GAP_MS,
         non_residential_gap_ms: DEFAULT_NON_RESIDENTIAL_GAP_MS,
      }
   }
}

/// JSON payload accepted by `/admin/stats/pacing/filters/settings`.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct FilterSyncInput {
   pub residential_gap_ms:     u64,
   pub non_residential_gap_ms: u64,
}

impl FilterSyncInput {
   pub fn validate(self) -> std::result::Result<FilterSyncSettings, String> {
      if self.residential_gap_ms > FILTER_SYNC_MAX_GAP_MS {
         return Err(format!(
            "Residential proxy interval must be between 0 and {} seconds.",
            FILTER_SYNC_MAX_GAP_MS / 1_000
         ));
      }
      if self.non_residential_gap_ms > FILTER_SYNC_MAX_GAP_MS {
         return Err(format!(
            "Non-residential proxy interval must be between 0 and {} seconds.",
            FILTER_SYNC_MAX_GAP_MS / 1_000
         ));
      }
      Ok(FilterSyncSettings {
         residential_gap_ms:     self.residential_gap_ms,
         non_residential_gap_ms: self.non_residential_gap_ms,
      })
   }
}

/// Snapshot of NSFW filter sync pacing and queue depth for `/admin/stats/pacing`.
#[derive(Clone, Debug, Serialize)]
pub struct FilterSyncPanel {
   pub settings:    FilterSyncSettings,
   pub pending:     usize,
   pub saved_at:    Option<i64>,
   pub store_error: Option<String>,
}

/// Format a millisecond interval cleanly for UI text (e.g. `1000` -> `"1s"`,
/// `500` -> `"0.5s"`, `0` -> `"0s"`).
#[must_use]
pub fn format_gap_ms(ms: u64) -> String {
   format!("{}s", format_gap_secs_input(ms))
}

/// Format a millisecond interval as decimal seconds for form inputs (`1000` -> `"1"`).
#[must_use]
pub fn format_gap_secs_input(ms: u64) -> String {
   if ms == 0 {
      return "0".to_owned();
   }
   if ms.is_multiple_of(1_000) {
      return (ms / 1_000).to_string();
   }
   let secs = ms as f64 / 1_000.0;
   let formatted = format!("{secs:.2}");
   formatted
      .trim_end_matches('0')
      .trim_end_matches('.')
      .to_owned()
}

/// Human-readable one-liner describing saved NSFW filter sync settings.
#[must_use]
pub fn describe_filter_sync(settings: FilterSyncSettings) -> String {
   format!(
      "Residential proxies every {} · other proxies every {}.",
      format_gap_ms(settings.residential_gap_ms),
      format_gap_ms(settings.non_residential_gap_ms),
   )
}

/// Short badge label for the `/admin/stats/pacing` toolbar.
#[must_use]
pub fn filter_sync_tally(settings: FilterSyncSettings) -> String {
   format!(
      "NSFW sync: {} resi · {} other",
      format_gap_ms(settings.residential_gap_ms),
      format_gap_ms(settings.non_residential_gap_ms),
   )
}

/// Live, Postgres-persisted pacing settings for NSFW filter clearing.
pub struct FilterSync {
   residential_gap_ms:     AtomicU64,
   non_residential_gap_ms: AtomicU64,
   saved_at:               RwLock<Option<i64>>,
   error:                  RwLock<Option<String>>,
   unread:                 AtomicBool,
   in_memory:              bool,
   db:                     tokio::sync::Mutex<Option<Client>>,
}

impl FilterSync {
   /// Build an in-memory instance for tests (defaults: 1s residential, 3s other).
   #[must_use]
   pub fn in_memory() -> Arc<Self> {
      Arc::new(Self {
         residential_gap_ms:     AtomicU64::new(DEFAULT_RESIDENTIAL_GAP_MS),
         non_residential_gap_ms: AtomicU64::new(DEFAULT_NON_RESIDENTIAL_GAP_MS),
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
         residential_gap_ms:     AtomicU64::new(DEFAULT_RESIDENTIAL_GAP_MS),
         non_residential_gap_ms: AtomicU64::new(DEFAULT_NON_RESIDENTIAL_GAP_MS),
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
            tracing::warn!("postgres filter-sync settings connection closed");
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
                FROM filter_sync_settings WHERE id = 1",
               &[],
            )
            .await
         })
         .await;
      match read {
         Ok(Some(row)) => {
            let resi: i64 = row.try_get(0).unwrap_or(DEFAULT_RESIDENTIAL_GAP_MS as i64);
            let other: i64 = row.try_get(1).unwrap_or(DEFAULT_NON_RESIDENTIAL_GAP_MS as i64);
            let updated: i64 = row.try_get(2).unwrap_or(0);
            let resi = u64::try_from(resi.max(0))
               .unwrap_or(DEFAULT_RESIDENTIAL_GAP_MS)
               .min(FILTER_SYNC_MAX_GAP_MS);
            let other = u64::try_from(other.max(0))
               .unwrap_or(DEFAULT_NON_RESIDENTIAL_GAP_MS)
               .min(FILTER_SYNC_MAX_GAP_MS);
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
   pub fn settings(&self) -> FilterSyncSettings {
      FilterSyncSettings {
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
   pub fn panel(&self, pending: usize) -> FilterSyncPanel {
      FilterSyncPanel {
         settings:    self.settings(),
         pending,
         saved_at:    *self.saved_at.read().unwrap_or_else(PoisonError::into_inner),
         store_error: self.error.read().unwrap_or_else(PoisonError::into_inner).clone(),
      }
   }

   pub async fn save(&self, settings: FilterSyncSettings) -> std::result::Result<(), String> {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      if !self.in_memory {
         let resi = i64::try_from(settings.residential_gap_ms).unwrap_or(i64::MAX);
         let other = i64::try_from(settings.non_residential_gap_ms).unwrap_or(i64::MAX);
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO filter_sync_settings \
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
               db.execute("DELETE FROM filter_sync_settings WHERE id = 1", &[])
                  .await
            })
            .await?;
         rows > 0
      };
      self
         .residential_gap_ms
         .store(DEFAULT_RESIDENTIAL_GAP_MS, Ordering::Relaxed);
      self
         .non_residential_gap_ms
         .store(DEFAULT_NON_RESIDENTIAL_GAP_MS, Ordering::Relaxed);
      *self.saved_at.write().unwrap_or_else(PoisonError::into_inner) = None;
      *self.error.write().unwrap_or_else(PoisonError::into_inner) = None;
      self.unread.store(false, Ordering::Relaxed);
      Ok(cleared)
   }
}

/// What one resurrection did. The account holds a csrf token X accepts in
/// every case this is returned for.
pub struct Resurrected {
   /// X issued a token on this call. `false` when the one already stored
   /// turned out to be accepted.
   pub issued:   bool,
   /// The account was in the stale pool and has left it.
   pub was_dead: bool,
   /// What became of the settings that hide posts.
   pub safety:   SafetyWrite,
}

/// How the settings writes after a resurrection went.
///
/// Kept apart from the resurrection because they fail apart from it. X
/// renewed the token of every account in the first sweep of the stale pool
/// and then refused each one the settings write (code 64). Reported as one
/// result, that was 750 lines saying the ct0 could not be resurrected, about
/// 750 accounts that had just left the stale pool.
pub enum SafetyWrite {
   /// Both settings are off.
   Written,
   /// The media setting is off. Search safety waits on the numeric id it is
   /// keyed by, and the filter sync comes back for it.
   AwaitingUserId,
   /// X refused the write, or it could not be sent.
   NotWritten(Error),
}

impl SafetyWrite {
   const fn label(&self) -> &'static str {
      match *self {
         Self::Written => "written",
         Self::AwaitingUserId => "awaiting user id",
         Self::NotWritten(_) => "not written",
      }
   }
}

/// Accounts written per batch. Small enough that a batch finishes in a couple
/// of minutes and logs a line, so a long backlog is visible while it drains
/// and a fresh import is picked up by the next batch rather than after hours.
const BATCH: usize = 25;

/// One operator sweep of the stale-ct0 pool at a time.
static RESURRECTING: AtomicBool = AtomicBool::new(false);

struct ResurrectGuard;

impl Drop for ResurrectGuard {
   fn drop(&mut self) {
      RESURRECTING.store(false, Ordering::Release);
   }
}

/// How often to look for accounts whose settings still need writing.
///
/// The first pass runs at startup. The repeat is what picks up accounts
/// imported through `/import` afterwards: reconciliation adds them to the pool
/// within a minute, and this is what notices them.
const RESCAN_EVERY: Duration = Duration::from_mins(30);

/// How long X's refusal of the settings write is believed on first refusal
/// when it names the account itself (code 64, "not permitted to access this
/// feature"). Kept long enough that thousands of refused view accounts do not
/// flood proxy exits with rejected settings POSTs every day.
pub(super) const REFUSAL_MEMORY: Duration = Duration::from_hours(24 * 7);

/// Backoff after a repeat settings-write refusal on the same account.
pub(super) const REPEAT_REFUSAL_MEMORY: Duration = Duration::from_hours(24 * 30);

/// How long to wait when the write was refused without naming the account: a
/// bodyless 404 with code 34 means X would not take the transaction id, not
/// that the account is bad. That is worth one rescan, not a day.
const UNEXPLAINED_REFUSAL: Duration = Duration::from_hours(1);

/// How long to wait when the numeric id the `searchSafety` write is keyed by
/// could not be resolved. The media toggle already landed; this only retries
/// the second write.
const UNRESOLVED_ID: Duration = Duration::from_hours(6);

/// What one batch of settings writes did.
///
/// The split that matters is between an account X answered about and one that
/// was never asked. A paced account left the pending list and the next batch is
/// a different one, so the queue moved; an account whose own slot was resting
/// or rate-limited is still pending, so the queue did not. Lumping the two
/// together is what made a batch of 25 locked accounts look like no progress at
/// all, and stopped the drain after 25 of them every half hour.
#[derive(Default)]
struct BatchOutcome {
   /// The settings are off.
   ok:          usize,
   /// The media toggle landed but the numeric id is still unknown.
   unresolved:  usize,
   /// X answered about the account and the write is paced.
   refused:     usize,
   /// The account could not be used just now, so it is still pending.
   unusable:    usize,
   /// The first refusal, for the one warning a batch prints.
   first_error: Option<String>,
}

impl BatchOutcome {
   /// Accounts the batch took off the pending list, either fixed or paced.
   const fn settled(&self) -> usize {
      self.ok + self.unresolved + self.refused
   }
}

/// What an account's searches leave out, as X keeps it.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchSafety {
   opt_in_filtering: bool,
   opt_in_blocking:  bool,
}

/// Whether X's answer to a settings write says that sensitive media is shown.
fn sensitive_media_is_on(answer: &[u8]) -> Result<()> {
   #[derive(Deserialize)]
   struct Settings {
      display_sensitive_media: bool,
   }
   if serde_json::from_slice::<Settings>(answer)
      .is_ok_and(|settings| settings.display_sensitive_media)
   {
      return Ok(());
   }
   Err(Error::Internal(
      "account settings did not enable display_sensitive_media".into(),
   ))
}

/// The importer names accounts `x-<id>` when it has a `twid` cookie.
fn imported_user_id(username: &str) -> Option<&str> {
   username
      .strip_prefix("x-")
      .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The account's own id, which the `OAuth` token X gives the app at login
/// starts with: `<id>-<the rest>`.
fn token_user_id(token: &str) -> Option<&str> {
   let (id, _) = token.split_once('-')?;
   (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then_some(id)
}

/// The account's own id from its `twid` cookie, which X sets on every visit.
fn twid_user_id(cookies: &BTreeMap<String, String>) -> Option<String> {
   let twid = cookies.get("twid")?.trim_matches('"');
   let id = twid
      .strip_prefix("u%3D")
      .or_else(|| twid.strip_prefix("u%3d"))
      .or_else(|| twid.strip_prefix("u="))?;
   (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| id.to_owned())
}

#[cfg(test)]
mod tests {
   use std::collections::BTreeMap;

   use super::{
      imported_user_id,
      token_user_id,
      twid_user_id,
   };

   #[test]
   fn an_app_token_names_the_account_id() {
      assert_eq!(
         token_user_id("1234567890123456789-abcDEF0123456789abcDEF0123456"),
         Some("1234567890123456789")
      );
      for token in ["", "-abc", "12/3-abc", "x12-abc", "1234567890"] {
         assert_eq!(token_user_id(token), None, "{token}");
      }
   }

   #[test]
   fn only_imported_numeric_user_ids_are_used_for_search_safety() {
      assert_eq!(
         imported_user_id("x-1989161722440216577"),
         Some("1989161722440216577")
      );
      for username in ["legacy123", "x-", "x-123/4", "x-１２３"] {
         assert_eq!(imported_user_id(username), None);
      }
   }

   #[test]
   fn a_twid_cookie_names_the_account_id() {
      let mut cookies = BTreeMap::new();
      cookies.insert("twid".to_owned(), "u%3D1989161722440216577".to_owned());
      assert_eq!(
         twid_user_id(&cookies).as_deref(),
         Some("1989161722440216577")
      );

      cookies.insert("twid".to_owned(), "\"u%3D42\"".to_owned());
      assert_eq!(twid_user_id(&cookies).as_deref(), Some("42"));

      cookies.insert("twid".to_owned(), "u=7".to_owned());
      assert_eq!(twid_user_id(&cookies).as_deref(), Some("7"));

      for value in ["", "u%3D", "not-an-id", "u%3Dabc", "u%3D1/2"] {
         cookies.insert("twid".to_owned(), value.to_owned());
         assert_eq!(twid_user_id(&cookies), None, "{value}");
      }
      assert_eq!(twid_user_id(&BTreeMap::new()), None);
   }

   #[test]
   fn phone_accounts_always_write_filters_as_the_app() {
      use super::super::methods::SendAs;

      for send_as in [SendAs::Web, SendAs::AndroidSearch, SendAs::Android] {
         for is_search in [false, true] {
            assert!(
               super::writes_as_app_for(true, is_search, send_as),
               "phone signup account must write filters as app under {send_as:?} (search={is_search})"
            );
         }
      }
      assert!(!super::writes_as_app_for(false, true, SendAs::Web));
      assert!(!super::writes_as_app_for(false, false, SendAs::AndroidSearch));
      assert!(super::writes_as_app_for(false, true, SendAs::AndroidSearch));
      assert!(super::writes_as_app_for(false, false, SendAs::Android));
   }

   #[tokio::test]
   async fn filter_sync_defaults_to_1s_residential_3s_other_and_validates() {
      let fs = super::FilterSync::in_memory();
      assert_eq!(fs.gap(true), std::time::Duration::from_secs(1));
      assert_eq!(fs.gap(false), std::time::Duration::from_secs(3));
      assert_eq!(super::format_gap_ms(1_000), "1s");
      assert_eq!(super::format_gap_ms(500), "0.5s");
      assert_eq!(super::format_gap_ms(0), "0s");

      assert!(
         super::FilterSyncInput {
            residential_gap_ms:     super::FILTER_SYNC_MAX_GAP_MS + 1,
            non_residential_gap_ms: 3_000,
         }
         .validate()
         .is_err()
      );
      let valid = super::FilterSyncInput {
         residential_gap_ms:     500,
         non_residential_gap_ms: 2_000,
      }
      .validate()
      .unwrap();
      fs.save(valid).await.unwrap();
      assert_eq!(fs.gap(true), std::time::Duration::from_millis(500));
      assert_eq!(fs.gap(false), std::time::Duration::from_secs(2));
      assert!(fs.panel(12).saved_at.is_some());

      assert!(fs.reset().await.unwrap());
      assert_eq!(fs.gap(true), std::time::Duration::from_secs(1));
      assert_eq!(fs.gap(false), std::time::Duration::from_secs(3));
      assert!(fs.panel(0).saved_at.is_none());
   }

   /// Both settings are turned off through X's Android app on a real account,
   /// and nothing is asked of X as its web client on the way. They are turned
   /// on first, so that finding them off afterwards says who did it.
   ///
   /// `TEAPOT_OAUTH_LINE` is one export line
   /// (`...:oauthToken:oauthSecret:authToken:ct0`), and `TEAPOT_LIVE_ID` the
   /// account's number here, which decides its exit and its phone. With
   /// `TEAPOT_LIVE_COOKIES` set it signs in with its cookies alone, as an
   /// account without the token does. It is run in a directory with a
   /// `proxies.txt`, and nothing leaves by this host's own address.
   #[tokio::test]
   #[ignore = "changes the settings of TEAPOT_OAUTH_LINE at X; requires a fresh isolated \
               PostgreSQL cluster on a /tmp Unix socket"]
   async fn a_real_account_s_settings_are_turned_off_through_the_app() {
      use crate::{
         accounts::AccountStore,
         api::{
            android,
            auth::SessionPool,
            client::ApiClient,
            methods::SendAs,
            proxy_pool::ProxyPool,
         },
         config::Config,
      };

      let line = std::env::var("TEAPOT_OAUTH_LINE").unwrap();
      let id: i64 = std::env::var("TEAPOT_LIVE_ID").unwrap().parse().unwrap();
      let mut parsed = crate::accounts::parse_import_for_tests(line.trim());
      let user_id = token_user_id(&parsed.oauth_token).unwrap().to_owned();
      if std::env::var_os("TEAPOT_LIVE_COOKIES").is_some() {
         parsed.oauth_token.clear();
         parsed.oauth_secret.clear();
         parsed.username = format!("x-{user_id}");
      }
      let store = AccountStore::connect().await.unwrap();
      let fixture = r#"{"id":1,"username":"seed","kind":"cookie","auth_token":"x","ct0":"y"}"#;
      tokio::fs::write("fixture.jsonl", fixture).await.unwrap();
      store.migrate_legacy("fixture.jsonl", "").await.unwrap();
      let pool = SessionPool::empty_for_pacing_tests();
      let account = crate::types::Session {
         id,
         pool: "search".to_owned(),
         ..parsed
      };
      assert_eq!(pool.append_sessions(vec![account]).await, 1);
      let mut config = Config::for_tests();
      config.config.socks_proxies_file = "proxies.txt".to_owned();
      config.config.session_proxies_file = "session-proxies.json".to_owned();
      let exits = ProxyPool::load(&config).await.unwrap();
      assert!(exits.is_some(), "no exits to send through");
      let api = ApiClient::new(
         &config,
         pool.clone(),
         exits,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();
      api.request_methods().set_send_as(SendAs::Android);

      let shown = async || {
         let session = pool.acquire_id(id, android::SETTINGS_KEY).await.unwrap();
         let safety = api.search_safety_as_app(&session, &user_id).await.unwrap();
         let answer = api
            .send_own_as_app(&session, android::SETTINGS_URL, None)
            .await
            .unwrap();
         let settings: serde_json::Value =
            serde_json::from_slice(&answer.bytes().await.unwrap()).unwrap();
         (
            safety.opt_in_filtering,
            safety.opt_in_blocking,
            settings["display_sensitive_media"].as_bool().unwrap(),
         )
      };
      eprintln!(
         "hides sensitive, hides blocked, shows media: {:?}",
         shown().await
      );

      {
         let session = pool.acquire_id(id, android::SETTINGS_KEY).await.unwrap();
         let url = android::safety_url(&user_id);
         for (url, body) in [
            (
               url.as_str(),
               android::Body::Json(r#"{"optInFiltering":true,"optInBlocking":true}"#),
            ),
            (
               android::SETTINGS_URL,
               android::Body::Fields("display_sensitive_media=false"),
            ),
         ] {
            let answer = api
               .send_own_as_app(&session, url, Some(body))
               .await
               .unwrap();
            let (status, text) = (answer.status(), answer.text().await.unwrap());
            eprintln!("{body:?}: {status}, {} bytes", text.len());
            assert!(status.is_success(), "{text}");
         }
      }
      assert_eq!(
         shown().await,
         (true, true, false),
         "as a new account has them"
      );

      // The job as it runs after an import.
      assert!(api.clear_session_filters(id).await.unwrap());
      assert_eq!(shown().await, (false, false, true));

      let asked = pool.account_state(id).await.unwrap().rate_limits;
      assert!(asked.contains_key(android::SETTINGS_KEY));
      for key in asked.keys() {
         assert!(
            crate::types::is_app_call(key),
            "asked as the web client: {key}"
         );
      }
   }

   #[tokio::test]
   #[ignore = "exercises filter clearing and NSFW search on a live sessions.jsonl account"]
   async fn a_phone_signup_account_disables_nsfw_and_search_safety() {
      use crate::{
         accounts::AccountStore,
         api::{
            android,
            auth::SessionPool,
            client::ApiClient,
            endpoints,
            methods::SendAs,
            proxy_pool::ProxyPool,
            schema::SearchTimelineData,
         },
         config::Config,
         types::AccountPool,
      };

      let line = std::env::var("TEAPOT_SIGNUP_LINE").unwrap();
      let store = AccountStore::connect().await.unwrap();
      let none = std::env::temp_dir().join(format!("teapot-phone-filters-{}.jsonl", std::process::id()));
      std::fs::write(&none, "").unwrap();
      store.migrate_legacy(none.to_str().unwrap(), "").await.unwrap();
      std::fs::remove_file(&none).unwrap();

      let imported = store.import_text(line.trim(), AccountPool::Search).await.unwrap();
      assert_eq!(imported.imported, 1, "expected 1 imported signup account: {imported:?}");

      let pool = SessionPool::from_store(store.clone(), 4).await.unwrap();
      let id = pool.session_ids()[0];
      let user_id = pool
         .credentials(id)
         .and_then(|c| token_user_id(&c.oauth_token).map(str::to_owned))
         .unwrap();

      let mut config = Config::for_tests();
      config.config.socks_proxies_file = "proxies.txt".to_owned();
      config.config.session_proxies_file = "session-proxies.json".to_owned();
      let exits = ProxyPool::load(&config).await.unwrap();
      assert!(exits.is_some(), "no exits to send through");
      let api = ApiClient::new(
         &config,
         pool.clone(),
         exits,
         Vec::new(),
         store,
         crate::residential_proxies::ResidentialProxies::for_tests(),
      )
      .await
      .unwrap();
      api.request_methods().set_send_as(SendAs::Android);
      if let (Ok(xml), Ok(brand)) = (
         std::env::var("TEAPOT_KEYBOX_XML"),
         std::env::var("TEAPOT_KEYBOX_BRAND"),
      ) && let Some(brand) = crate::api::attestation::Brand::parse(&brand)
      {
         api.keyboxes().import(&xml, brand).await.unwrap();
      }

      let inspect = async |label: &str| {
         let session = pool.acquire_id(id, android::SETTINGS_KEY).await.unwrap();
         let safety_url = format!("{}Readonly", android::safety_url(&user_id));
         let safety_resp = api.send_own_as_app(&session, &safety_url, None).await.unwrap();
         let safety_status = safety_resp.status();
         let safety_text = safety_resp.text().await.unwrap_or_default();

         let settings_resp = api
            .send_own_as_app(&session, android::SETTINGS_URL, None)
            .await
            .unwrap();
         let settings_status = settings_resp.status();
         let settings_json: serde_json::Value =
            serde_json::from_slice(settings_resp.text().await.unwrap_or_default().as_bytes())
               .unwrap_or_default();
         eprintln!(
            "[{label}] safety=({safety_status}) {safety_text} | settings=({settings_status}) \
             display_sensitive_media={} allow_media_tagging={} nsfw_user={} nsfw_admin={}",
            settings_json["display_sensitive_media"],
            settings_json["allow_media_tagging"],
            settings_json["nsfw_user"],
            settings_json["nsfw_admin"],
         );
      };

      inspect("before").await;
      let cleared = api.clear_session_filters(id).await;
      eprintln!("[clear_session_filters] result = {cleared:?}");
      inspect("after").await;
      assert!(matches!(cleared, Ok(true)), "clear_session_filters failed: {cleared:?}");

      // Verify NSFW search works via Android SearchTimelineQuery after clearing filters.
      let session = pool.probe_lease(id).await.unwrap();
      let (parsed, body) = api
         .graphql_request_inner::<SearchTimelineData>(
            &session,
            android::SEARCH_KEY,
            &endpoints::search_vars("nsfw", None, "Latest"),
            endpoints::SEARCH_FEATURES,
            None,
         )
         .await
         .unwrap();
      eprintln!(
         "[SearchTimeline nsfw] len={} has_timeline={} empty={}",
         body.text().len(),
         parsed.search_by_raw_query.is_some(),
         crate::api::client::search_answer_is_empty(&body.text())
      );
   }
}

const fn writes_as_app_for(has_signup: bool, is_search: bool, send_as: SendAs) -> bool {
   if has_signup {
      return true;
   }
   match send_as {
      SendAs::Web => false,
      SendAs::AndroidSearch => is_search,
      SendAs::Android => true,
   }
}

#[expect(
   clippy::multiple_inherent_impl,
   reason = "settings sync is split from GraphQL endpoint methods"
)]
impl ApiClient {
   /// Walk the cookie sessions in the background and turn those settings off.
   ///
   /// Runs at startup, then whenever accounts are imported, then on a slow
   /// timer for anything a pass could not settle. A pass with nothing pending
   /// returns without a request.
   pub fn spawn_filter_sync(&self) {
      let client = self.clone();
      tokio::spawn(async move {
         let mut every = tokio::time::interval(RESCAN_EVERY);
         every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
         loop {
            tokio::select! {
               _ = every.tick() => {},
               () = client.filter_wakeup.notified() => {},
            }
            client.sync_hiding_settings().await;
         }
      });
   }

   async fn sync_hiding_settings(&self) {
      // Batches, not one pass over everything. A pass paced at one write every
      // five seconds needs hours for a full pool, and a pass that long is
      // invisible while it runs and delays a fresh import until it ends.
      // Each batch is bounded, logged, and re-reads the pending list, so an
      // import that wakes the sync is served by the next batch.
      let mut round = 0_u32;
      loop {
         let pending = self.sessions.pending_filter_sync_ids().await;
         if pending.is_empty() {
            if round == 0 {
               return;
            }
            break;
         }
         round += 1;
         if round == 1 {
            tracing::info!(
               pending = pending.len(),
               "turning off the settings that hide posts"
            );
         }
         let ids: Vec<i64> = pending.into_iter().take(BATCH).collect();
         let outcome = self.run_settings_batch(&ids, round).await;
         // Every account in this batch was unusable for a reason that is not
         // about the account — resting, rate-limited, or the pool was empty.
         // The next batch would be the same 25, so stop and let the rescan
         // timer come back rather than walking a thousand slots that cannot be
         // written right now.
         if outcome.settled() == 0 {
            break;
         }
      }
   }

   /// Per-account pacing interval for filter clearing: shorter on residential
   /// proxies (sticky IP per account), longer on shared/datacenter exits.
   fn filter_sync_gap(&self, session_id: i64) -> Duration {
      let is_residential = self.app_exit_with_kind(session_id).1;
      self.filter_sync().gap(is_residential)
   }

   /// Write the settings for one batch and report how it went.
   async fn run_settings_batch(&self, ids: &[i64], round: u32) -> BatchOutcome {
      let mut outcome = BatchOutcome::default();
      for &id in ids {
         let started = Instant::now();
         let res = self.clear_session_filters(id).await;
         let no_session = matches!(res, Err(Error::NoSessions));
         match res {
            Ok(true) => {
               self.sessions.mark_filters_cleared(id).await;
               outcome.ok += 1;
            },
            Ok(false) => {
               // The media toggle landed; only the numeric id the
               // search-safety write is keyed by is missing.
               outcome.unresolved += 1;
               self
                  .sessions
                  .mark_filters_failed(
                     id,
                     "The account's numeric id could not be resolved for the search-safety write",
                     UNRESOLVED_ID,
                  )
                  .await;
            },
            // Per-account TID unavailable (logged-out, locked, or transient
            // homepage failure): skip this account without aborting the rest of
            // the batch so newly imported accounts behind it still run.
            Err(Error::NoTransactionId | Error::NotAttested) => {
               outcome.unusable += 1;
            },
            // This account could not be used just now — rate-limited, resting,
            // gone from the pool, or on an exit the edge has banned for a
            // minute. X was never asked about it, so it stays pending and the
            // batch moves on. Logged because a batch of nothing but these
            // looks identical to a batch of refusals, and the two need
            // different fixes.
            Err(err @ Error::NoSessions | err @ Error::RateLimited | err @ Error::IpThrottled) => {
               tracing::info!(session_id = id, "settings write skipped: {err}");
               outcome.unusable += 1;
            },
            // X refuses the account itself (403 code 64 or code 63).
            // `account_response_inner` already paced HTTP 403 code 64 through
            // `note_suspended(Settings)`; only record it here when the refusal
            // arrived through another path (e.g. JSON code 63) so the event is
            // not logged twice.
            Err(err @ Error::UserSuspended(_)) => {
               tracing::info!(session_id = id, "X says this account is suspended: {err}");
               let now = time::OffsetDateTime::now_utc().unix_timestamp();
               let state = self.sessions.account_state(id).await;
               let already_paced = state.as_ref().is_some_and(|st| {
                  st.filters_failed
                     && st.filters_retry_at > now
                     && (!self.sessions.is_registered(id) || st.suspended)
               });
               if !already_paced {
                  self
                     .sessions
                     .note_suspended(
                        id,
                        SuspensionProbe::Settings,
                        None,
                        "Settings write refused: account suspended",
                     )
                     .await;
               }
               outcome.refused += 1;
            },
            // 326 is an account lock and 401 is a dead token. Take the account
            // permanently out of rotation and never schedule a 24-hour retry:
            // locked or rejected credentials stay benched across restarts until
            // an operator explicitly reinstates them.
            Err(err @ Error::SessionRejected(_)) => {
               tracing::info!(
                  session_id = id,
                  "X rejected this account's credentials; taking it out of rotation: {err}"
               );
               self.sessions.mark_rejected(id).await;
               outcome.refused += 1;
            },
            Err(err) => {
               // A settings rejection on a cookie account says nothing
               // conclusive about search access, so it is paced rather than
               // written to `search_banned`. Phone-signup OAuth accounts have
               // no web fallback and must not remain in search pools while
               // their NSFW/search-safety filters are refused, so demote them
               // to the public view pool automatically.
               tracing::debug!(session_id = id, "could not change account settings: {err}");
               let wait = if matches!(err, Error::AccountSettingsNotFound | Error::AccountRefused) {
                  UNEXPLAINED_REFUSAL
               } else {
                  REFUSAL_MEMORY
               };
               if self.sessions.is_registered(id)
                  && matches!(err, Error::AccountRefused)
               {
                  self
                     .sessions
                     .demote_to_view(
                        id,
                        Some(crate::stats::Restriction::SettingsRejected),
                        "Settings write refused for phone account; moved to view pool",
                     )
                     .await;
               }
               self
                  .sessions
                  .mark_filters_failed(
                     id,
                     &format!("X refused the account settings write: {err}"),
                     wait,
                  )
                  .await;
               outcome.refused += 1;
               outcome.first_error.get_or_insert_with(|| err.to_string());
            },
         }
         if !no_session
            && let Some(remaining) = self.filter_sync_gap(id).checked_sub(started.elapsed())
         {
            sleep(remaining).await;
         }
      }

      // One line per batch rather than one per account: a batch where X refuses
      // every write is a single fact, and thousands of warnings buried the rest
      // of the log the last time it happened.
      let BatchOutcome {
         ok,
         unresolved,
         refused,
         unusable,
         ..
      } = outcome;
      tracing::info!(
         round,
         ok,
         unresolved,
         refused,
         unusable,
         "account settings done"
      );
      if let Some(err) = outcome.first_error.as_deref() {
         tracing::warn!(refused, "X refused some account settings: {err}");
      }
      outcome
   }

   /// Whether an account's own settings are written as X's Android app:
   /// always true for accounts imported with a phone signup (they carry no web
   /// cookies), and otherwise where searches go out as the app.
   fn writes_as_app(&self, session_id: i64) -> bool {
      let has_signup = self
         .sessions
         .credentials(session_id)
         .is_some_and(|credentials| credentials.signup.is_some());
      writes_as_app_for(
         has_signup,
         self.sessions.is_search_session(session_id),
         self.request_methods().send_as(),
      )
   }

   /// Write both settings for one account.
   ///
   /// `false` means the media toggle landed but `searchSafety` could not be
   /// written because the numeric id it is keyed by was not resolvable — not
   /// that the account is fine.
   async fn clear_session_filters(&self, session_id: i64) -> Result<bool> {
      let as_app = self.writes_as_app(session_id);
      // Resolve the id first. Its fallbacks make their own calls, and holding
      // this account's lease while they run would nest one lease inside
      // another on the same slot.
      let user_id = self.session_user_id(session_id, as_app).await;
      let key = if as_app {
         android::SETTINGS_KEY
      } else {
         endpoints::ACCOUNT_SETTINGS
      };
      let session = self.sessions.acquire_id(session_id, key).await?;
      // An account created as the app writes its settings as the app alone.
      if session.kind != SessionKind::Cookie && !(as_app && session.signup.is_some()) {
         return Ok(user_id.is_some());
      }

      // The media toggle is worth writing without the id too: it is the one
      // that hides NSFW media. `false` records that search safety is
      // outstanding.
      if as_app {
         if !self.account_settings_display_sensitive(&session).await? {
            self.show_sensitive_media_as_app(&session).await?;
         }
         let Some(user_id) = user_id else {
            return Ok(false);
         };
         let safety = self.search_safety_as_app(&session, &user_id).await?;
         if safety.opt_in_filtering || safety.opt_in_blocking {
            self.clear_search_safety_as_app(&session, &user_id).await?;
         }
         return Ok(true);
      }
      // A freshly imported cookie solves the JSD challenge before its first
      // write to x.com, so the settings calls carry cf_clearance.
      self.ensure_search_clearance(&session).await;
      self.set_display_sensitive_media(&session).await?;
      let Some(user_id) = user_id else {
         return Ok(false);
      };
      self.set_search_safety(&session, &user_id).await?;
      Ok(true)
   }

   /// Read whether `display_sensitive_media` is already enabled as X's Android app.
   async fn account_settings_display_sensitive(&self, session: &SessionLease) -> Result<bool> {
      let bytes = self
         .send_minting(session, android::SETTINGS_KEY, || {
            self.send_own_as_app(session, android::SETTINGS_URL, None)
         })
         .await?;
      Self::check_api_errors(&bytes)?;
      Ok(sensitive_media_is_on(&bytes).is_ok())
   }

   /// Turn the media toggle on as X's Android app does.
   async fn show_sensitive_media_as_app(&self, session: &SessionLease) -> Result<()> {
      let body = android::Body::Fields(DISPLAY_SENSITIVE_FIELD);
      let bytes = self
         .send_minting(session, android::SETTINGS_KEY, || {
            self.send_own_as_app(session, android::SETTINGS_URL, Some(body))
         })
         .await?;
      Self::check_api_errors(&bytes)?;
      sensitive_media_is_on(&bytes)
   }

   /// Turn both search settings off as X's Android app would, and see that they
   /// are.
   ///
   /// The app has the call and, in the version these are from, no switch that
   /// makes it, so X's answer to it is not taken for the settings having
   /// changed. They are read back, which the app does before a first search.
   async fn clear_search_safety_as_app(&self, session: &SessionLease, user_id: &str) -> Result<()> {
      let url = android::safety_url(user_id);
      let body = android::Body::Json(SEARCH_SAFETY_BODY);
      self
         .send_minting(session, android::SAFETY_KEY, || {
            self.send_own_as_app(session, &url, Some(body))
         })
         .await?;
      let kept = self.search_safety_as_app(session, user_id).await?;
      if kept.opt_in_filtering || kept.opt_in_blocking {
         return Err(Error::Internal(
            "X took the search settings from its Android app and did not change them".into(),
         ));
      }
      Ok(())
   }

   /// What an account's searches leave out, as X's Android app asks.
   async fn search_safety_as_app(
      &self,
      session: &SessionLease,
      user_id: &str,
   ) -> Result<SearchSafety> {
      let url = format!("{}Readonly", android::safety_url(user_id));
      let bytes = self
         .send_minting(session, android::SAFETY_KEY, || {
            self.send_own_as_app(session, &url, None)
         })
         .await?;
      serde_json::from_slice(&bytes)
         .map_err(|err| Error::Internal(format!("search settings were not readable: {err}")))
   }

   /// The numeric id `searchSafety` is keyed by.
   ///
   /// Only the importer's `twid` cookie and the id cache name it for free. A
   /// handle-named import has neither, so the account's own
   /// `verify_credentials` answer is asked for it: that call names the session
   /// itself, so it works whatever the import was called, and it does not
   /// depend on the profile query X sometimes refuses.
   ///
   /// `as_app` leaves that call out: it is the web client's. An account of the
   /// app's has its id in the token it signs with, and one held as cookies
   /// alone is looked up by its handle.
   pub(super) async fn session_user_id(&self, session_id: i64, as_app: bool) -> Option<String> {
      if let Some(id) = self.known_user_id(session_id).await {
         return Some(id);
      }
      let credentials = self.sessions.credentials(session_id)?;
      let username = credentials.username.as_str();
      if !as_app && let Some(id) = self.own_user_id(session_id).await {
         crate::cache::ids::remember(username, &id);
         return Some(id);
      }
      match self.get_user(username).await {
         Ok(user) => Some(user.id),
         Err(err) => {
            tracing::debug!(
               session_id,
               user = %username,
               "could not resolve the numeric id for search safety: {err}"
            );
            None
         },
      }
   }

   /// An account's numeric id where teapot already holds it.
   ///
   /// X is asked nothing. An `x-attest-token` is minted for this id, and a
   /// lookup as X's Android app would need such a token itself.
   pub(super) async fn known_user_id(&self, session_id: i64) -> Option<String> {
      let credentials = self.sessions.credentials(session_id)?;
      let username = credentials.username.as_str();
      if let Some(id) =
         token_user_id(&credentials.oauth_token).or_else(|| imported_user_id(username))
      {
         return Some(id.to_owned());
      }
      if let Some(id) = crate::cache::ids::find(username).await {
         return Some(id);
      }
      let id = twid_user_id(&self.cookies.snapshot(session_id).await)?;
      crate::cache::ids::remember(username, &id);
      Some(id)
   }

   /// The signed-in account's own id, from the session's own credentials.
   async fn own_user_id(&self, session_id: i64) -> Option<String> {
      let session = self
         .sessions
         .acquire_id(session_id, endpoints::VERIFY_CREDENTIALS)
         .await
         .ok()?;
      let bytes = self
         .send_minting(&session, endpoints::VERIFY_CREDENTIALS, || {
            self.verify_credentials(&session)
         })
         .await
         .ok()?;

      #[derive(Deserialize)]
      struct OwnAccount {
         id_str: String,
      }
      let own: OwnAccount = serde_json::from_slice(&bytes).ok()?;
      (!own.id_str.is_empty() && own.id_str.bytes().all(|byte| byte.is_ascii_digit()))
         .then_some(own.id_str)
   }

   async fn verify_credentials(&self, session: &SessionLease) -> Result<super::http::Response> {
      let path = "/1.1/account/verify_credentials.json";
      let headers = self
         .settings_headers(session, "GET", path, "application/x-www-form-urlencoded")
         .await?;
      self
         .client
         .get_on(
            endpoints::VERIFY_CREDENTIALS_URL,
            &headers,
            Some(&self.egress_for(session)),
         )
         .await
   }

   /// Send a call this account makes about itself, and send it once more when
   /// the first answer was X issuing the csrf token the account lacked.
   ///
   /// A missing ct0 makes X answer 353 and set the cookie on that same
   /// response. The token is stored before the error comes back, so the call
   /// is repeated with it instead of waiting out a refusal. Any other answer,
   /// and the answer to the repeat, is returned as it is.
   async fn send_minting<F, Fut>(
      &self,
      session: &SessionLease,
      endpoint: &str,
      send: F,
   ) -> Result<Bytes>
   where
      F: Fn() -> Fut,
      Fut: Future<Output = Result<super::http::Response>>,
   {
      let before = self.sessions.ct0(session.id);
      let first = send().await?;
      let answer = match self.account_response(session, endpoint, first).await {
         Err(Error::TransientUpstream) if self.ct0_issued(session.id, before.as_deref()) => {
            let repeat = send().await?;
            self.account_response(session, endpoint, repeat).await
         },
         answer => answer,
      };
      answer.map(|(bytes, _)| bytes)
   }

   async fn post_account_settings(
      &self,
      session: &SessionLease,
      form: &'static str,
   ) -> Result<Bytes> {
      let bytes = self
         .send_minting(session, endpoints::ACCOUNT_SETTINGS, || {
            self.post_settings_request(session, form)
         })
         .await?;
      Self::check_api_errors(&bytes)?;
      Ok(bytes)
   }

   async fn post_settings_request(
      &self,
      session: &SessionLease,
      form: &'static str,
   ) -> Result<super::http::Response> {
      let path = "/1.1/account/settings.json";
      let mut headers = self
         .settings_headers(session, "POST", path, "application/x-www-form-urlencoded")
         .await?;
      headers.insert(
         header::REFERER,
         header::HeaderValue::from_static("https://x.com/settings/content_you_see"),
      );
      self
         .client
         .post_on(
            endpoints::ACCOUNT_SETTINGS_URL,
            &headers,
            Bytes::from_static(form.as_bytes()),
            Some(&self.egress_for(session)),
         )
         .await
   }

   /// True when this call stored a csrf token the account did not already hold.
   fn ct0_issued(&self, session_id: i64, before: Option<&str>) -> bool {
      self
         .sessions
         .ct0(session_id)
         .is_some_and(|ct0| !ct0.is_empty() && before != Some(ct0.as_str()))
   }

   /// Ask `account/settings` for a csrf cookie, then turn search safety off.
   ///
   /// This is the operator path for the stale pool. It posts the settings form
   /// the filter sync already uses. It does not request the x.com front page.
   /// A 353 carries the replacement `ct0` in `Set-Cookie`; that token is
   /// stored, the account leaves the stale pool, and the safety writes
   /// continue.
   ///
   /// `Err` means the account holds no token X accepts. What the safety
   /// writes did afterwards is in [`Resurrected::safety`] and never undoes the
   /// resurrection.
   pub async fn resurrect_ct0(&self, session_id: i64) -> Result<Resurrected> {
      let Some(credentials) = self.sessions.credentials(session_id) else {
         return Err(Error::NotFound(format!(
            "Account {session_id} is not loaded"
         )));
      };
      if credentials.kind != SessionKind::Cookie || credentials.auth_token.is_empty() {
         return Err(Error::InvalidConfig(
            "ct0 can only be resurrected for a cookie account with auth_token".into(),
         ));
      }
      let was_dead = self.sessions.is_ct0_dead(session_id);
      let before = self.sessions.ct0(session_id);
      let (status, fresh, body) = {
         let session = self.sessions.probe_lease(session_id).await?;
         let response = self
            .post_settings_request(&session, DISPLAY_SENSITIVE_BODY)
            .await?;
         let status = response.status();
         let fresh = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .find_map(super::client::ct0_cookie);
         let body = response.text().await.unwrap_or_default();
         (status, fresh, body)
      };

      let code = super::client::twitter_error_code(&body);
      if status.as_u16() == 401 || matches!(code, Some(326 | 89)) {
         self.sessions.mark_rejected(session_id).await;
         return Err(Error::SessionRejected(format!(
            "Status {status}: credentials rejected"
         )));
      }

      let issued = fresh.filter(|ct0| !ct0.is_empty() && Some(ct0) != before.as_ref());
      // X checks the token before it looks at the account. Every account of
      // the first sweep was answered 353 while its token was stale and 64
      // once it was not, so a 64 or 63 here was sent a token X accepts.
      let write_refused = matches!(code, Some(63 | 64));
      if issued.is_none() && !status.is_success() && !write_refused {
         let code = code.map_or_else(String::new, |code| format!(" (code {code})"));
         return Err(Error::TwitterApi(format!(
            "Status {status}{code}: account settings did not issue a ct0"
         )));
      }

      let minted = issued.is_some();
      if let Some(ct0) = issued {
         self.sessions.hold_ct0(session_id, ct0);
      }
      if was_dead {
         self.sessions.clear_ct0_dead(session_id).await;
         self.sessions.record_event(
            crate::stats::AccountEvent::new(
               session_id,
               crate::stats::Restriction::Reinstated,
               "account/settings",
               if minted {
                  "Resurrected ct0 from the settings response"
               } else {
                  "Account settings accepted the stored ct0"
               },
            )
            .upstream(status.as_u16(), code),
         );
      }

      let safety = if write_refused {
         // The same write would be refused the same way. Recorded as the
         // filter sync records it, which paces the next attempt.
         self
            .sessions
            .note_suspended(
               session_id,
               SuspensionProbe::Settings,
               None,
               "Settings write refused while resurrecting ct0",
            )
            .await;
         SafetyWrite::NotWritten(Error::UserSuspended(format!(
            "Status {status}: account settings refused the write"
         )))
      } else {
         match self.clear_session_filters(session_id).await {
            Ok(true) => {
               self.sessions.mark_filters_cleared(session_id).await;
               SafetyWrite::Written
            },
            Ok(false) => SafetyWrite::AwaitingUserId,
            Err(err) => SafetyWrite::NotWritten(err),
         }
      };
      match &safety {
         SafetyWrite::NotWritten(err) => {
            tracing::info!(
               session_id,
               was_dead,
               issued = minted,
               "resurrected ct0 from account settings; search safety not written: {err}"
            );
         },
         SafetyWrite::Written | SafetyWrite::AwaitingUserId => {
            tracing::info!(
               session_id,
               was_dead,
               issued = minted,
               safety = safety.label(),
               "resurrected ct0 from account settings"
            );
         },
      }
      Ok(Resurrected {
         issued: minted,
         was_dead,
         safety,
      })
   }

   /// Walk the stale-ct0 pool once. Returns how many accounts were queued.
   ///
   /// A second click while the walk is still going is refused. Each account is
   /// the same settings request as one resurrection, paced like the filter sync
   /// so a full pool is not a burst.
   pub fn start_resurrect_dead_ct0(&self) -> std::result::Result<usize, &'static str> {
      if RESURRECTING.swap(true, Ordering::AcqRel) {
         return Err("A resurrection of dead ct0 cookies is already running.");
      }
      let ids = self.sessions.ct0_dead_ids();
      let started = ids.len();
      if started == 0 {
         RESURRECTING.store(false, Ordering::Release);
         return Ok(0);
      }
      let client = self.clone();
      tokio::spawn(async move {
         let _reset = ResurrectGuard;
         let (mut resurrected, mut safety_written, mut failed) = (0_usize, 0_usize, 0_usize);
         for id in ids {
            if !client.sessions.is_ct0_dead(id) {
               continue;
            }
            let started = Instant::now();
            // Each resurrection writes its own line. Only a failure is added
            // here, and the totals once the walk is over.
            match client.resurrect_ct0(id).await {
               Ok(done) => {
                  resurrected += 1;
                  safety_written += usize::from(matches!(done.safety, SafetyWrite::Written));
               },
               Err(err) => {
                  failed += 1;
                  tracing::info!(session_id = id, "could not resurrect ct0: {err}");
               },
            }
            if let Some(remaining) = client.filter_sync_gap(id).checked_sub(started.elapsed()) {
               sleep(remaining).await;
            }
         }
         tracing::info!(
            resurrected,
            safety_written,
            failed,
            "finished resurrecting dead ct0 cookies"
         );
      });
      Ok(started)
   }

   async fn set_display_sensitive_media(&self, session: &SessionLease) -> Result<()> {
      let bytes = self
         .post_account_settings(session, DISPLAY_SENSITIVE_BODY)
         .await?;

      sensitive_media_is_on(&bytes)
   }

   async fn set_search_safety(&self, session: &SessionLease, user_id: &str) -> Result<()> {
      self
         .send_minting(session, endpoints::SEARCH_SAFETY, || {
            self.search_safety_request(session, user_id)
         })
         .await
         .map(drop)
   }

   async fn search_safety_request(
      &self,
      session: &SessionLease,
      user_id: &str,
   ) -> Result<super::http::Response> {
      let path = format!("/i/api/1.1/strato/column/User/{user_id}/search/searchSafety");
      let url = format!("https://x.com{path}");
      let mut headers = self
         .settings_headers(session, "POST", &path, "application/json")
         .await?;
      headers.insert(
         header::REFERER,
         header::HeaderValue::from_static("https://x.com/settings/search"),
      );
      self
         .client
         .post_on(
            &url,
            &headers,
            Bytes::from_static(SEARCH_SAFETY_BODY.as_bytes()),
            Some(&self.egress_for(session)),
         )
         .await
   }

   /// The headers a cookie session uses for its own settings writes, which go
   /// out as the browser the session is presented as.
   ///
   /// `content_type` describes the body, so a GET, which has none, goes
   /// without it: X's web client sets no content type on a GET to this API.
   pub(super) async fn settings_headers(
      &self,
      session: &SessionLease,
      method: &str,
      api_path: &str,
      content_type: &'static str,
   ) -> Result<header::HeaderMap> {
      super::client::browser_account(session)?;
      let strict_tid = self.sessions.is_search_session(session.id);
      let (bearer, tid) = self
         .bearer_and_tid_for(session.id, strict_tid, method, api_path)
         .await;
      // A cookie session's settings write needs a transaction id: X answers
      // one without it with a bodyless 404 (code 34), which reads exactly like
      // an account that X will not let write settings. Refuse the write here
      // instead, so a bootstrap that is still failing does not cost accounts
      // the hour that refusal is believed for.
      if self.tid_enabled && tid.is_none() {
         return Err(Error::NoTransactionId);
      }
      let ct0 = self
         .sessions
         .ct0(session.id)
         .unwrap_or_else(|| session.ct0.clone());
      let mut headers = header::HeaderMap::new();
      headers.insert(
         header::AUTHORIZATION,
         header::HeaderValue::from_str(bearer)
            .map_err(|_| Error::Internal("invalid bearer token value".into()))?,
      );
      headers.insert(
         "x-twitter-auth-type",
         header::HeaderValue::from_static("OAuth2Session"),
      );
      super::client::install_csrf(&mut headers, &session.auth_token, &ct0)?;
      // Origin stays on every call made with these: each is either a POST or
      // a GET to api.x.com, which is another origin to a page on x.com.
      headers.insert(
         header::ORIGIN,
         header::HeaderValue::from_static("https://x.com"),
      );
      if method != "GET" {
         headers.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(content_type),
         );
      }
      headers.insert(header::ACCEPT, header::HeaderValue::from_static("*/*"));
      headers.insert(
         "x-twitter-client-language",
         header::HeaderValue::from_static("en"),
      );
      headers.insert(
         "x-twitter-active-user",
         header::HeaderValue::from_static("yes"),
      );
      if let Some(tid) = tid
         && let Ok(val) = tid.parse()
      {
         headers.insert("x-client-transaction-id", val);
      }
      // X's web client says its time zone on these as on every call.
      if let Some(zone) = self.timezone_header(session.id).await {
         headers.insert("timezone", zone);
      }
      Ok(headers)
   }
}
