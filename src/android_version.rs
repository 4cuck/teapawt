//! The X Android app version accounts present, live-editable on
//! `/admin/stats/version`.
//!
//! X ties the app's marketing version, its `(versionCode-revision)` build, and
//! the bare version code together; a stale set shows up in the user agent, the
//! `x-twitter-client-version` header, and the attestation client-data's
//! `versionNumber`, and is a way X could tell an out-of-date client. When the
//! app ships a release an operator pastes the three here and
//! [`crate::api::android::set_identity`] presents them from the next call on,
//! with no rebuild. The choice is stored in Postgres and re-applied at the next
//! start, in force over the compiled default until it is reset.

use std::{
   collections::BTreeMap,
   env,
   process::Stdio,
   sync::{
      Arc,
      RwLock,
   },
   time::Duration,
};

use futures_core::future::BoxFuture;
use serde::{
   Deserialize,
   Serialize,
};
use tokio::{
   process::Command,
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::api::android::{
   self,
   Identity,
};

/// A query id string is short; a longer one is a paste mistake.
const MAX_ID_LEN: usize = 48;

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const START_PATIENCE: Duration = Duration::from_secs(5);
/// No app version string is anywhere near this long; a longer one is a mistake.
const MAX_LEN: usize = 64;

/// The X Android app on the Google Play Store, whose page embeds the current
/// version with no login. apkmirror and APKPure are behind a bot wall, and the
/// APK itself needs a Google account to download; the store page does not.
const PLAY_URL: &str =
   "https://play.google.com/store/apps/details?id=com.twitter.android&hl=en&gl=US";
/// How often the watcher checks the store for a newer release.
const WATCH_EVERY: Duration = Duration::from_hours(6);
/// A desktop Chrome user agent, so the store serves the full page.
const WATCH_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
                        (KHTML, like Gecko) Chrome/159.0.0.0 Safari/537.36";

/// How often the query-id watcher asks the extractor for the current app's ids.
/// The extractor only downloads the ~170 MB APK when a build newer than the one
/// in force is on the mirror, so an idle check costs one small HTTP request.
const ID_WATCH_EVERY: Duration = Duration::from_hours(6);
/// The standalone extractor the id watcher runs. Reads the operation→queryId map
/// straight out of the APK's dex, no device or Google account needed. Override
/// with `TEAPOT_ANDROID_ID_EXTRACTOR`.
const DEFAULT_EXTRACTOR: &str = "ops/fetch_android_query_ids.py";
/// The most the extractor is given to download the APK and read its ids.
const EXTRACT_PATIENCE: Duration = Duration::from_secs(600);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS android_app_version (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
";

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

/// The three version strings an operator edits, saved as one row.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AndroidVersion {
   /// The marketing version in the user agent, e.g. `12.54.1-prod.01`.
   pub version:      String,
   /// The `(versionCode-revision)` build, e.g. `312541001-r-01`.
   pub build:        String,
   /// The bare version code, the attestation `versionNumber`, e.g. `312541001`.
   pub version_code: String,
   /// Operator overrides of app GraphQL query ids, by operation name (e.g.
   /// `SearchTimeline`). Empty means every query uses the compiled id.
   #[serde(default)]
   pub query_ids:    BTreeMap<String, String>,
}

impl AndroidVersion {
   /// The versions compiled into the binary.
   #[must_use]
   pub fn compiled() -> Self {
      let compiled = Identity::compiled();
      Self {
         version:      compiled.version.to_string(),
         build:        compiled.build.to_string(),
         version_code: compiled.version_code.to_string(),
         query_ids:    BTreeMap::new(),
      }
   }

   /// Trim each field and check it is a plausible, header-safe version string,
   /// and that each query override names a real operation with a sane id.
   fn validated(&self) -> Result<Self, String> {
      let version = clean("version", &self.version)?;
      let build = clean("build", &self.build)?;
      let version_code = clean("version code", &self.version_code)?;
      if !version_code.bytes().all(|byte| byte.is_ascii_digit()) {
         return Err("The version code must be digits only, e.g. 312541001.".to_owned());
      }
      let catalog = android::query_catalog();
      let mut query_ids = BTreeMap::new();
      for (operation, id) in &self.query_ids {
         let operation = operation.trim();
         let id = id.trim();
         let Some(entry) = catalog.iter().find(|entry| entry.operation == operation) else {
            return Err(format!("Unknown query operation \"{operation}\"."));
         };
         // A blank id, or one equal to the compiled default, is no override.
         if id.is_empty() || id == entry.compiled_id {
            continue;
         }
         if id.len() > MAX_ID_LEN
            || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
         {
            return Err(format!("The id for {operation} is not a valid query id."));
         }
         query_ids.insert(operation.to_owned(), id.to_owned());
      }
      Ok(Self {
         version,
         build,
         version_code,
         query_ids,
      })
   }

   /// The live identity these strings make.
   fn identity(&self) -> Identity {
      Identity {
         version:      self.version.as_str().into(),
         build:        self.build.as_str().into(),
         version_code: self.version_code.as_str().into(),
      }
   }

   /// Present this version and these query ids on every app call from now.
   fn apply(&self) {
      android::set_identity(self.identity());
      android::set_query_ids(self.query_ids.clone());
   }
}

/// Trim a field and reject an empty, over-long, or non-visible-ASCII value (a
/// user agent and the `x-twitter-client-version` header must be header-safe).
fn clean(field: &str, value: &str) -> Result<String, String> {
   let value = value.trim();
   if value.is_empty() {
      return Err(format!("The {field} cannot be empty."));
   }
   if value.len() > MAX_LEN {
      return Err(format!("The {field} is too long (max {MAX_LEN} characters)."));
   }
   if !value.bytes().all(|byte| byte.is_ascii_graphic()) {
      return Err(format!("The {field} has characters that are not allowed."));
   }
   Ok(value.to_owned())
}

/// One app query in the admin panel: its operation name, the app's query name,
/// the id compiled in, and the id in force.
#[derive(Clone, Debug, Serialize)]
pub struct QueryRow {
   pub operation:    String,
   pub app_query:    String,
   pub compiled_id:  String,
   pub effective_id: String,
   /// Whether the id in force is an operator override, not the compiled one.
   pub overridden:   bool,
}

/// Query ids read from the current APK that differ from the ones in force, with
/// the release they came from. The id watcher stores one for the operator to
/// review (or apply) on `/admin/stats/version`, so a new release's retired ids
/// are refreshed without a device capture ([`AppVersion::spawn_id_watch`]).
#[derive(Clone, Debug, Serialize)]
pub struct IdSuggestion {
   /// The APK's marketing version, e.g. `12.54.2-prod.01`.
   pub version:      String,
   /// The `(versionCode-revision)` build the version code makes.
   pub build:        String,
   /// The APK's bare version code.
   pub version_code: String,
   /// Operation name → the id the APK uses, for each that differs from the id
   /// in force.
   pub changes:      BTreeMap<String, String>,
   /// When the APK was read, unix.
   pub seen_at:      i64,
   /// Whether the APK's version is newer than the one in force (so applying it
   /// is a version bump, not just an id refresh of the same release).
   pub newer:        bool,
}

/// What the admin panel renders and its data route returns.
#[derive(Clone, Debug, Serialize)]
pub struct VersionPanel {
   pub version:               String,
   pub build:                 String,
   pub version_code:          String,
   pub compiled_version:      String,
   pub compiled_build:        String,
   pub compiled_version_code: String,
   /// Whether what is in force differs from the compiled default.
   pub overridden:            bool,
   /// How many query ids are overridden.
   pub overridden_queries:    usize,
   /// When the override was saved, unix; `0` when none is.
   pub updated_at:            i64,
   pub store_error:           Option<String>,
   /// A newer version the watcher saw on the Play Store, if any.
   pub available:             Option<String>,
   /// A user agent built with the version in force, for the operator to see.
   pub user_agent_sample:     String,
   /// Every app query, with its compiled and in-force id.
   pub queries:               Vec<QueryRow>,
   /// Query ids the APK extractor found that differ from those in force.
   pub suggestion:            Option<IdSuggestion>,
   /// Whether suggestions apply themselves (`TEAPOT_ANDROID_AUTO_APPLY_IDS`).
   pub auto_apply_ids:        bool,
   /// The last id-watcher failure, if the last run could not read the APK.
   pub id_error:              Option<String>,
   /// When the id watcher last ran, unix; `0` before the first run.
   pub id_checked_at:         i64,
}

fn db_error(err: &tokio_postgres::Error) -> String {
   err.as_db_error().map_or_else(
      || "postgres: connection failed".to_owned(),
      |db| format!("postgres: {}", db.message()),
   )
}

/// Persistence for the chosen version (a trait so tests use an in-memory store).
pub trait VersionStore: Send + Sync + 'static {
   fn load(&self) -> BoxFuture<'_, Result<Option<(AndroidVersion, i64)>, String>>;
   fn save<'a>(&'a self, version: &'a AndroidVersion) -> BoxFuture<'a, Result<(), String>>;
   fn clear(&self) -> BoxFuture<'_, Result<(), String>>;
}

/// Postgres-backed persistence.
pub struct PgVersionStore {
   db: Mutex<Option<Client>>,
}

impl PgVersionStore {
   #[must_use]
   pub fn new() -> Self {
      Self {
         db: Mutex::new(None),
      }
   }

   async fn connect() -> Result<Client, tokio_postgres::Error> {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
      tokio::spawn(async move {
         if connection.await.is_err() {
            tracing::warn!("postgres android version connection closed");
         }
      });
      client.batch_execute(SCHEMA).await?;
      Ok(client)
   }

   async fn with<T>(
      &self,
      work: impl AsyncFnOnce(&Client) -> Result<T, tokio_postgres::Error>,
   ) -> Result<T, String> {
      let mut db = self.db.lock().await;
      if db.as_ref().is_none_or(Client::is_closed) {
         *db = Some(Self::connect().await.map_err(|err| db_error(&err))?);
      }
      let Some(client) = db.as_ref() else {
         return Err("postgres: no connection".to_owned());
      };
      work(client).await.map_err(|err| db_error(&err))
   }
}

impl Default for PgVersionStore {
   fn default() -> Self {
      Self::new()
   }
}

impl VersionStore for PgVersionStore {
   fn load(&self) -> BoxFuture<'_, Result<Option<(AndroidVersion, i64)>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let rows = db
                  .query("SELECT body, updated_at FROM android_app_version WHERE id = 1", &[])
                  .await?;
               Ok(rows.first().and_then(|row| {
                  let body: serde_json::Value = row.try_get(0).ok()?;
                  let version: AndroidVersion = serde_json::from_value(body).ok()?;
                  Some((version, row.try_get::<_, i64>(1).unwrap_or(0)))
               }))
            })
            .await
      })
   }

   fn save<'a>(&'a self, version: &'a AndroidVersion) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let body =
            serde_json::to_value(version).map_err(|_| "the version could not be encoded".to_owned())?;
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO android_app_version (id, body, updated_at) VALUES (1, $1, $2)
                   ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body, updated_at = EXCLUDED.updated_at",
                  &[&body, &now_unix()],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn clear(&self) -> BoxFuture<'_, Result<(), String>> {
      Box::pin(async move {
         self
            .with(async |db| db.execute("DELETE FROM android_app_version WHERE id = 1", &[]).await.map(|_| ()))
            .await
      })
   }
}

#[derive(Default)]
struct Live {
   updated_at:    i64,
   store_error:   Option<String>,
   /// A newer version seen on the Play Store than the one in force, if any.
   available:     Option<String>,
   /// Query ids the APK extractor found that differ from those in force.
   suggestion:    Option<IdSuggestion>,
   /// The last id-watcher error, if its last run could not read the APK.
   id_error:      Option<String>,
   /// When the id watcher last ran, unix; `0` before the first run.
   id_checked_at: i64,
}

/// Whether query-id suggestions apply themselves rather than waiting for the
/// operator. Off unless `TEAPOT_ANDROID_AUTO_APPLY_IDS` is a truthy value.
fn auto_apply_ids() -> bool {
   env::var("TEAPOT_ANDROID_AUTO_APPLY_IDS")
      .ok()
      .is_some_and(|value| matches!(value.trim(), "1" | "true" | "yes" | "on"))
}

/// The live app-version setting: a store, and the small state the panel shows.
/// The version in force lives in [`crate::api::android`]; this applies the saved
/// override onto it and persists operator changes.
pub struct AppVersion {
   store:      Arc<dyn VersionStore>,
   live:       RwLock<Live>,
   adopt_lock: tokio::sync::Mutex<()>,
}

impl AppVersion {
   /// Build it and lay any saved override over the compiled default.
   pub async fn open() -> Arc<Self> {
      let this = Arc::new(Self {
         store:      Arc::new(PgVersionStore::new()),
         live:       RwLock::new(Live::default()),
         adopt_lock: tokio::sync::Mutex::new(()),
      });
      if timeout(START_PATIENCE, this.restore()).await.is_err() {
         this.note_error("the database did not answer in time".to_owned());
      }
      this
   }

   #[cfg(test)]
   fn with_store(store: Arc<dyn VersionStore>) -> Arc<Self> {
      Arc::new(Self {
         store,
         live: RwLock::new(Live::default()),
         adopt_lock: tokio::sync::Mutex::new(()),
      })
   }

   fn note_error(&self, message: String) {
      self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner).store_error = Some(message);
   }

   async fn restore(&self) {
      match self.store.load().await {
         Ok(Some((saved, at))) => {
            // A stored value that no longer validates is left for the operator
            // to fix; the compiled default stays in force meanwhile.
            if let Ok(valid) = saved.validated() {
               valid.apply();
               let mut live = self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner);
               live.updated_at = at;
               live.store_error = None;
            } else {
               self.note_error("the saved app version is invalid and was ignored".to_owned());
            }
         },
         Ok(None) => {
            let mut live = self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner);
            live.store_error = None;
         },
         Err(err) => self.note_error(err),
      }
   }

   /// Whether the last store read failed, so the panel can offer a reload.
   #[must_use]
   pub fn unread(&self) -> bool {
      self.live.read().unwrap_or_else(std::sync::PoisonError::into_inner).store_error.is_some()
   }

   /// Save and apply a new version. Returns the cleaned values.
   pub async fn save(&self, version: AndroidVersion) -> Result<AndroidVersion, String> {
      let version = version.validated()?;
      self.store.save(&version).await?;
      version.apply();
      let mut live = self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner);
      live.updated_at = now_unix();
      live.store_error = None;
      Ok(version)
   }

   /// Forget any override and go back to the compiled version.
   pub async fn reset(&self) -> Result<(), String> {
      self.store.clear().await?;
      AndroidVersion::compiled().apply();
      let mut live = self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner);
      live.updated_at = 0;
      live.store_error = None;
      Ok(())
   }

   /// If `signups` carries an Android app release strictly newer than the one
   /// currently in force on `/admin/stats/version`, adopt the newest such release
   /// (keeping any saved GraphQL query-id overrides intact). Never downgrades.
   pub async fn adopt_from_signups(&self, signups: &[crate::types::Signup]) -> bool {
      let mut best: Option<AndroidVersion> = None;
      for signup in signups {
         let Some((version, build, version_code)) = signup.app_release() else {
            continue;
         };
         let Ok(candidate) = (AndroidVersion {
            version,
            build,
            version_code,
            query_ids: BTreeMap::new(),
         })
         .validated() else {
            continue;
         };
         if semver(&candidate.version).is_none() {
            continue;
         }
         let beats = best.as_ref().is_none_or(|held| {
            release_is_newer(
               &candidate.version,
               &candidate.version_code,
               &held.version,
               &held.version_code,
            )
         });
         if beats {
            best = Some(candidate);
         }
      }
      let Some(best) = best else {
         return false;
      };
      self.adopt_if_newer(&best.version, &best.build, &best.version_code).await
   }

   /// Adopt `(version, build, version_code)` if it is strictly newer than the
   /// app release currently in force. Preserves existing query-id overrides.
   pub async fn adopt_if_newer(&self, version: &str, build: &str, version_code: &str) -> bool {
      let _guard = self.adopt_lock.lock().await;
      let in_force = android::identity();
      if !release_is_newer(version, version_code, &in_force.version, &in_force.version_code) {
         return false;
      }
      let query_ids = (*android::query_ids()).clone();
      let candidate = AndroidVersion {
         version: version.to_owned(),
         build: build.to_owned(),
         version_code: version_code.to_owned(),
         query_ids,
      };
      match self.save(candidate).await {
         Ok(saved) => {
            {
               let mut live = self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner);
               if live
                  .available
                  .as_deref()
                  .is_some_and(|avail| !is_newer(avail, &saved.version))
               {
                  live.available = None;
               }
            }
            tracing::info!(
               from = %in_force.version,
               to = %saved.version,
               version_code = %saved.version_code,
               "updated X Android app version from imported sessions.jsonl"
            );
            true
         },
         Err(err) => {
            tracing::warn!(%err, "could not adopt newer app version from imported sessions.jsonl");
            false
         },
      }
   }

   /// Inspect the APK mirror once in the background after an imported account
   /// bumps the active app release, so changed query ids surface on
   /// `/admin/stats/version`.
   pub fn spawn_id_refresh(self: &Arc<Self>) {
      let this = Arc::clone(self);
      tokio::spawn(async move {
         if let Err(error) = this.refresh_ids(true).await {
            tracing::debug!(%error, "could not refresh query ids after app-version bump");
         }
      });
   }

   /// A redacted snapshot for the admin panel.
   #[must_use]
   pub fn panel(&self) -> VersionPanel {
      let live = self.live.read().unwrap_or_else(std::sync::PoisonError::into_inner);
      let app = android::identity();
      let compiled = Identity::compiled();
      let queries = query_rows();
      VersionPanel {
         version:               app.version.to_string(),
         build:                 app.build.to_string(),
         version_code:          app.version_code.to_string(),
         compiled_version:      compiled.version.to_string(),
         compiled_build:        compiled.build.to_string(),
         compiled_version_code: compiled.version_code.to_string(),
         overridden:            app.version != compiled.version
            || app.build != compiled.build
            || app.version_code != compiled.version_code,
         overridden_queries:    queries.iter().filter(|row| row.overridden).count(),
         updated_at:            live.updated_at,
         store_error:           live.store_error.clone(),
         available:             live.available.clone(),
         user_agent_sample:     android::user_agent(1),
         suggestion:            still_pending(live.suggestion.clone(), &queries),
         queries,
         auto_apply_ids:        auto_apply_ids(),
         id_error:              live.id_error.clone(),
         id_checked_at:         live.id_checked_at,
      }
   }
}

// ── Play Store version watch ─────────────────────────────────────────────────

impl AppVersion {
   /// Check the Play Store every [`WATCH_EVERY`] and note a newer version than
   /// the one in force, so the admin panel can alert the operator. Nothing is
   /// applied: X retires the old release's query ids, so a new version needs a
   /// capture to refresh the ids, not just a version bump.
   pub fn spawn_version_watch(self: &Arc<Self>) {
      let this = Arc::clone(self);
      tokio::spawn(async move {
         loop {
            this.check_play_store().await;
            tokio::time::sleep(WATCH_EVERY).await;
         }
      });
   }

   async fn check_play_store(&self) {
      let Some(latest) = latest_play_version().await else {
         return;
      };
      let in_force = android::identity().version.to_string();
      let newer = is_newer(&latest, &in_force);
      {
         let mut live = self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner);
         live.available = newer.then(|| latest.clone());
      }
      if newer {
         tracing::warn!(
            current = %in_force,
            available = %latest,
            "X Android {latest} is on the Play Store (running {in_force}); capture it to refresh \
             the query ids on /admin/stats/version"
         );
      }
   }
}

/// Fetch the X app's Play Store page and read the current version it embeds.
async fn latest_play_version() -> Option<String> {
   let body = reqwest::Client::builder()
      .user_agent(WATCH_UA)
      .timeout(Duration::from_secs(30))
      .build()
      .ok()?
      .get(PLAY_URL)
      .send()
      .await
      .ok()?
      .text()
      .await
      .ok()?;
   parse_play_version(&body)
}

/// The current version in a Play Store page: the first `[[["<version>"` of its
/// embedded data, which is the app's own `softwareVersion`.
fn parse_play_version(html: &str) -> Option<String> {
   let marker = "[[[\"";
   for (idx, _) in html.match_indices(marker) {
      let rest = html.get(idx + marker.len()..)?;
      let end = rest.find('"')?;
      let candidate = rest.get(..end)?;
      if semver(candidate).is_some() {
         return Some(candidate.to_owned());
      }
   }
   None
}

/// The `major.minor.patch` of a version string (ignoring any `-flavor.NN`).
fn semver(version: &str) -> Option<[u32; 3]> {
   let core = version.split('-').next()?;
   let mut parts = core.split('.');
   let triple = [
      parts.next()?.parse().ok()?,
      parts.next()?.parse().ok()?,
      parts.next()?.parse().ok()?,
   ];
   parts.next().is_none().then_some(triple)
}

/// Whether `candidate` is a strictly newer release than `in_force`.
fn is_newer(candidate: &str, in_force: &str) -> bool {
   match (semver(candidate), semver(in_force)) {
      (Some(new), Some(old)) => new > old,
      _ => false,
   }
}

/// Whether `(version, version_code)` is strictly newer than `(current_version,
/// current_code)`. Compares numeric `version_code` first and falls back to
/// semantic version when codes match or cannot be compared.
fn release_is_newer(
   version: &str,
   version_code: &str,
   current_version: &str,
   current_code: &str,
) -> bool {
   match (code_of(version_code), code_of(current_code)) {
      (Some(new), Some(old)) if new != old => new > old,
      _ => is_newer(version, current_version),
   }
}

// ── Query-id watch (APK extraction) ──────────────────────────────────────────

/// One build of the app as the extractor read it.
#[derive(Debug, PartialEq, Eq)]
struct ExtractedBuild {
   version:      String,
   version_code: String,
   /// The app's query name (e.g. `SearchTimelineQuery`) → its query id.
   ids:          BTreeMap<String, String>,
}

/// Run the extractor and read what it printed. `floor` makes it skip the
/// download unless the mirror has a build newer than that version code;
/// `Ok(None)` means it has nothing newer.
async fn run_extractor(floor: Option<&str>) -> Result<Option<ExtractedBuild>, String> {
   let script =
      env::var("TEAPOT_ANDROID_ID_EXTRACTOR").unwrap_or_else(|_| DEFAULT_EXTRACTOR.to_owned());
   let mut command = Command::new("python3");
   command.arg("-B").arg(&script);
   if let Some(floor) = floor {
      command.arg("--newer-than").arg(floor);
   }
   let child = command
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .kill_on_drop(true)
      .spawn()
      .map_err(|err| format!("could not start the extractor: {err}"))?;
   // Dropping the wait on a timeout drops the child, which kills it.
   let output = timeout(EXTRACT_PATIENCE, child.wait_with_output())
      .await
      .map_err(|_| "the extractor did not finish in time".to_owned())?
      .map_err(|err| format!("the extractor failed: {err}"))?;
   let stderr = String::from_utf8_lossy(&output.stderr);
   match output.status.code() {
      Some(0) => {
         parse_extracted(&String::from_utf8_lossy(&output.stdout), &stderr)
            .map(Some)
            .ok_or_else(|| "the extractor's output could not be read".to_owned())
      },
      // Its exit code for "nothing newer than the floor".
      Some(4) => Ok(None),
      _ => {
         Err(stderr
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .map_or_else(|| "the extractor failed".to_owned(), str::to_owned))
      },
   }
}

/// The build and ids in the extractor's output. It names the build on stderr,
/// `12.54.2-prod.01 (versionCode 312542001): 616 operations`, and prints the
/// ids on stdout, one `SearchTimelineQuery=XuhTl7dWex5MKl7SrEotnQ` a line.
fn parse_extracted(stdout: &str, stderr: &str) -> Option<ExtractedBuild> {
   let (version, version_code) = stderr.lines().find_map(|line| {
      let (version, rest) = line.split_once(" (versionCode ")?;
      let (code, _) = rest.split_once(')')?;
      (semver(version).is_some() && !code.is_empty() && code.bytes().all(|byte| byte.is_ascii_digit()))
         .then(|| (version.trim().to_owned(), code.to_owned()))
   })?;
   let ids: BTreeMap<String, String> = stdout
      .lines()
      .filter_map(|line| {
         let (name, id) = line.split_once('=')?;
         let sound = !name.is_empty()
            && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
            && (15..=MAX_ID_LEN).contains(&id.len())
            && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
         sound.then(|| (name.to_owned(), id.to_owned()))
      })
      .collect();
   (!ids.is_empty()).then_some(ExtractedBuild {
      version,
      version_code,
      ids,
   })
}

/// Operation → the build's id, for every query of ours whose id in force
/// differs. One app query can serve two operations (`GetUserByScreenNameQuery`),
/// and each is listed.
fn id_changes(rows: &[QueryRow], ids: &BTreeMap<String, String>) -> BTreeMap<String, String> {
   rows
      .iter()
      .filter_map(|row| {
         let id = ids.get(&row.app_query)?;
         (*id != row.effective_id).then(|| (row.operation.clone(), id.clone()))
      })
      .collect()
}

/// A suggestion with the changes already in force taken out, so it goes away
/// once applied, by whichever way.
fn still_pending(suggestion: Option<IdSuggestion>, rows: &[QueryRow]) -> Option<IdSuggestion> {
   let mut suggestion = suggestion?;
   suggestion.changes.retain(|operation, id| {
      rows
         .iter()
         .any(|row| row.operation == *operation && row.effective_id != *id)
   });
   (!suggestion.changes.is_empty()).then_some(suggestion)
}

fn code_of(version_code: &str) -> Option<u64> {
   version_code.parse().ok()
}

impl AppVersion {
   /// Every [`ID_WATCH_EVERY`], ask the extractor for the newest app's query ids
   /// and keep the ones that differ from those in force as a suggestion on
   /// `/admin/stats/version`, or apply them at once under
   /// `TEAPOT_ANDROID_AUTO_APPLY_IDS`. Applying is opt-in because a wrong search
   /// id is answered as a bad request, which reads as the account being refused.
   pub fn spawn_id_watch(self: &Arc<Self>) {
      let this = Arc::clone(self);
      tokio::spawn(async move {
         // Let the server settle before what may be a large download.
         tokio::time::sleep(Duration::from_secs(60)).await;
         loop {
            if let Err(error) = this.refresh_ids(false).await {
               tracing::warn!(%error, "could not read the X Android app's query ids");
            }
            tokio::time::sleep(ID_WATCH_EVERY).await;
         }
      });
   }

   /// Read the newest app's query ids and update the suggestion. `force` reads
   /// it even when it is no newer than the release in force, to re-check the
   /// ids of that same release (a full download); an older one is never used.
   /// Returns a line for the operator.
   pub async fn refresh_ids(&self, force: bool) -> Result<String, String> {
      let in_force = android::identity();
      let floor = (!force).then(|| in_force.version_code.to_string());
      let result = run_extractor(floor.as_deref()).await;
      let note = |suggestion: Option<Option<IdSuggestion>>, error: Option<String>| {
         let mut live = self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner);
         live.id_checked_at = now_unix();
         live.id_error = error;
         if let Some(suggestion) = suggestion {
            live.suggestion = suggestion;
         }
      };
      let build = match result {
         Ok(Some(build)) => build,
         Ok(None) => {
            note(None, None);
            return Ok(format!(
               "No X Android build newer than {} is on the mirror.",
               in_force.version
            ));
         },
         Err(error) => {
            note(None, Some(error.clone()));
            return Err(error);
         },
      };
      let ours = code_of(&in_force.version_code);
      let theirs = code_of(&build.version_code);
      if theirs < ours {
         note(None, None);
         return Ok(format!(
            "The mirror's newest build, {}, is older than the {} in force, so its ids were not \
             used.",
            build.version, in_force.version
         ));
      }
      let changes = id_changes(&query_rows(), &build.ids);
      if changes.is_empty() {
         note(Some(None), None);
         return Ok(format!("Every query id in force matches X Android {}.", build.version));
      }
      let names = changes.keys().cloned().collect::<Vec<_>>().join(", ");
      let suggestion = IdSuggestion {
         // `312542001-r-01`: the revision is `-r-01` on every release recorded.
         build:        format!("{}-r-01", build.version_code),
         version:      build.version.clone(),
         version_code: build.version_code,
         seen_at:      now_unix(),
         newer:        theirs > ours,
         changes,
      };
      let count = suggestion.changes.len();
      tracing::warn!(
         version = %suggestion.version,
         changed = count,
         operations = %names,
         "X Android's query ids changed; review them on /admin/stats/version"
      );
      note(Some(Some(suggestion)), None);
      if auto_apply_ids() {
         let applied = self.apply_suggestion().await?;
         tracing::warn!(version = %applied.version, changed = count, "applied X Android's new query ids");
         return Ok(format!("Applied {count} new query id(s) from X Android {}.", build.version));
      }
      Ok(format!(
         "{count} query id(s) differ in X Android {}: {names}.",
         build.version
      ))
   }

   /// Put the suggested ids in force, and the release they came from where it
   /// is newer, through the same checks and storage as a save by hand.
   pub async fn apply_suggestion(&self) -> Result<AndroidVersion, String> {
      let suggestion = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .suggestion
         .clone();
      let Some(suggestion) = still_pending(suggestion, &query_rows()) else {
         return Err("There are no suggested query ids to apply.".to_owned());
      };
      let mut query_ids = (*android::query_ids()).clone();
      query_ids.extend(suggestion.changes);
      let in_force = android::identity();
      let saved = self
         .save(if suggestion.newer {
            AndroidVersion {
               version: suggestion.version,
               build: suggestion.build,
               version_code: suggestion.version_code,
               query_ids,
            }
         } else {
            AndroidVersion {
               version: in_force.version.to_string(),
               build: in_force.build.to_string(),
               version_code: in_force.version_code.to_string(),
               query_ids,
            }
         })
         .await?;
      self.live.write().unwrap_or_else(std::sync::PoisonError::into_inner).suggestion = None;
      Ok(saved)
   }
}

/// Every app query, as rows for the admin panel.
fn query_rows() -> Vec<QueryRow> {
   android::query_catalog()
      .into_iter()
      .map(|entry| QueryRow {
         operation:    entry.operation.to_owned(),
         app_query:    entry.app_query.to_owned(),
         overridden:   entry.effective_id != entry.compiled_id,
         compiled_id:  entry.compiled_id.to_owned(),
         effective_id: entry.effective_id,
      })
      .collect()
}

#[cfg(test)]
mod tests {
   use std::sync::Mutex as StdMutex;

   use super::*;

   #[derive(Default)]
   struct MemStore(StdMutex<Option<(AndroidVersion, i64)>>);
   impl VersionStore for MemStore {
      fn load(&self) -> BoxFuture<'_, Result<Option<(AndroidVersion, i64)>, String>> {
         Box::pin(async move { Ok(self.0.lock().unwrap().clone()) })
      }
      fn save<'a>(&'a self, version: &'a AndroidVersion) -> BoxFuture<'a, Result<(), String>> {
         Box::pin(async move {
            *self.0.lock().unwrap() = Some((version.clone(), now_unix()));
            Ok(())
         })
      }
      fn clear(&self) -> BoxFuture<'_, Result<(), String>> {
         Box::pin(async move {
            *self.0.lock().unwrap() = None;
            Ok(())
         })
      }
   }

   #[test]
   fn the_play_store_version_is_read_and_compared() {
      // A fragment in the shape the store embeds the current version in.
      let page = r#"…,[[["12.55.0-prod.01"]]],"X",…"#;
      assert_eq!(parse_play_version(page).as_deref(), Some("12.55.0-prod.01"));
      assert_eq!(parse_play_version("no version here").as_deref(), None);

      assert!(is_newer("12.55.0-prod.01", "12.54.1-prod.01"));
      assert!(is_newer("13.0.0-prod.01", "12.54.1-prod.01"));
      assert!(is_newer("12.54.2", "12.54.1-prod.01"));
      assert!(!is_newer("12.54.1-prod.02", "12.54.1-prod.01")); // same release
      assert!(!is_newer("12.53.0-prod.01", "12.54.1-prod.01")); // older
      assert!(!is_newer("garbage", "12.54.1-prod.01"));

      assert!(release_is_newer("12.54.3-prod.01", "312543001", "12.54.2-prod.01", "312542001"));
      assert!(!release_is_newer("12.54.2-prod.01", "312542001", "12.54.3-prod.01", "312543001"));
      assert!(!release_is_newer("12.54.2-prod.01", "312542001", "12.54.2-prod.01", "312542001"));
   }

   #[tokio::test]
   async fn a_saved_version_is_applied_and_reset_restores_the_compiled_one() {
      let compiled = AndroidVersion::compiled();
      let app = AppVersion::with_store(Arc::new(MemStore::default()));

      // A new release is pasted in, with a query id override. Both apply to the
      // live app at once.
      let mut query_ids = BTreeMap::new();
      query_ids.insert("SearchTimeline".to_owned(), " newSearchId123 ".to_owned());
      let saved = app
         .save(AndroidVersion {
            version:      "  12.55.0-prod.01 ".to_owned(),
            build:        "312550001-r-01".to_owned(),
            version_code: "312550001".to_owned(),
            query_ids,
         })
         .await
         .unwrap();
      assert_eq!(saved.version, "12.55.0-prod.01"); // trimmed
      assert_eq!(saved.query_ids.get("SearchTimeline").unwrap(), "newSearchId123"); // trimmed
      assert_eq!(android::identity().version.as_ref(), "12.55.0-prod.01");
      assert!(android::user_agent(1).contains("12.55.0-prod.01"));
      assert_eq!(android::query_ids().get("SearchTimeline").unwrap(), "newSearchId123");
      let panel = app.panel();
      assert!(panel.overridden && panel.updated_at > 0);
      assert_eq!(panel.version_code, "312550001");
      assert_eq!(panel.overridden_queries, 1);
      assert!(
         panel
            .queries
            .iter()
            .any(|row| row.operation == "SearchTimeline" && row.effective_id == "newSearchId123")
      );

      // Bad input is refused: non-digit version code, and an unknown operation.
      assert!(
         app.save(AndroidVersion {
            version:      "ok".to_owned(),
            build:        "ok".to_owned(),
            version_code: "not-digits".to_owned(),
            query_ids:    BTreeMap::new(),
         })
         .await
         .is_err()
      );
      let mut bad_query = BTreeMap::new();
      bad_query.insert("NoSuchQuery".to_owned(), "x".to_owned());
      assert!(
         app.save(AndroidVersion {
            query_ids: bad_query,
            ..AndroidVersion::compiled()
         })
         .await
         .is_err()
      );

      // Reset forgets the override and the compiled version/ids are back.
      app.reset().await.unwrap();
      assert_eq!(android::identity().version.as_ref(), compiled.version);
      assert!(android::query_ids().is_empty());
      let panel = app.panel();
      assert!(!panel.overridden && panel.updated_at == 0 && panel.overridden_queries == 0);

      // Adopting from imported `sessions.jsonl` accounts favors the newest
      // release in the batch, keeps query-id overrides, clears an outdated Play
      // Store alert, and refuses older imports.
      let mut older = crate::types::Signup::default();
      older.device.app.version = "12.54.1-prod.01".to_owned();
      older.device.app.version_code = "312541001".to_owned();
      older
         .device
         .app
         .rest
         .insert("build".to_owned(), serde_json::json!("312541001-r-01"));

      let mut newer = crate::types::Signup::default();
      newer.device.app.version = "12.99.0-prod.01".to_owned();
      newer.device.app.version_code = "312990001".to_owned();
      newer
         .device
         .app
         .rest
         .insert("build".to_owned(), serde_json::json!("312990001-r-01"));

      app.save(AndroidVersion {
         query_ids: [("SearchTimeline".to_owned(), "keepThisId123456".to_owned())]
            .into_iter()
            .collect(),
         ..AndroidVersion::compiled()
      })
      .await
      .unwrap();
      app.live.write().unwrap().available = Some("12.99.0-prod.01".to_owned());

      assert!(app.adopt_from_signups(&[older.clone(), newer]).await);
      assert_eq!(android::identity().version.as_ref(), "12.99.0-prod.01");
      assert_eq!(android::identity().version_code.as_ref(), "312990001");
      assert_eq!(android::query_ids().get("SearchTimeline").unwrap(), "keepThisId123456");
      assert!(app.panel().available.is_none());

      // Importing an older release later never downgrades `/admin/stats/version`.
      assert!(!app.adopt_from_signups(&[older]).await);
      assert_eq!(android::identity().version.as_ref(), "12.99.0-prod.01");

      app.reset().await.unwrap();
   }

   fn row(operation: &str, app_query: &str, effective: &str) -> QueryRow {
      QueryRow {
         operation:    operation.to_owned(),
         app_query:    app_query.to_owned(),
         compiled_id:  effective.to_owned(),
         effective_id: effective.to_owned(),
         overridden:   false,
      }
   }

   #[test]
   fn the_extractor_output_is_read_into_a_build() {
      let stdout = "SearchTimelineQuery=XuhTl7dWex5MKl7SrEotnQ\nConversationTimeline=n_i36wfmyYTDpaBb0V9dHA\nnot a pair\nBad=has space\n";
      let stderr = "d.apkpure.net: downloading\n12.54.2-prod.01 (versionCode 312542001): 616 operations\n";
      let build = parse_extracted(stdout, stderr).expect("a build");
      assert_eq!(build.version, "12.54.2-prod.01");
      assert_eq!(build.version_code, "312542001");
      // Only the two well-formed `Name=id` lines are kept.
      assert_eq!(build.ids.len(), 2);
      assert_eq!(build.ids.get("SearchTimelineQuery").unwrap(), "XuhTl7dWex5MKl7SrEotnQ");
      // No build line, or no ids, is not a build.
      assert!(parse_extracted(stdout, "nothing here").is_none());
      assert!(parse_extracted("", stderr).is_none());
   }

   #[test]
   fn only_the_ids_that_differ_are_a_change_and_one_query_can_serve_two() {
      let rows = vec![
         row("SearchTimeline", "SearchTimelineQuery", "oldSearchId0000000000"),
         // Two operations share one app query, as the spotlights pair does.
         row("UserByScreenName", "GetUserByScreenNameQuery", "sameHandleId000000000"),
         row("ProfileSpotlightsQuery", "GetUserByScreenNameQuery", "sameHandleId000000000"),
         row("TweetDetail", "ConversationTimeline", "convId00000000000000z"),
      ];
      let mut ids = BTreeMap::new();
      ids.insert("SearchTimelineQuery".to_owned(), "newSearchId0000000000".to_owned());
      ids.insert("GetUserByScreenNameQuery".to_owned(), "newHandleId0000000000".to_owned());
      ids.insert("ConversationTimeline".to_owned(), "convId00000000000000z".to_owned()); // unchanged
      ids.insert("SomethingElse".to_owned(), "irrelevant00000000000".to_owned());

      let changes = id_changes(&rows, &ids);
      // Search and both spotlight operations changed; the conversation did not.
      assert_eq!(changes.len(), 3);
      assert_eq!(changes.get("SearchTimeline").unwrap(), "newSearchId0000000000");
      assert_eq!(changes.get("UserByScreenName").unwrap(), "newHandleId0000000000");
      assert_eq!(changes.get("ProfileSpotlightsQuery").unwrap(), "newHandleId0000000000");
      assert!(!changes.contains_key("TweetDetail"));
   }

   #[test]
   fn a_suggestion_clears_itself_once_its_ids_are_in_force() {
      let suggestion = IdSuggestion {
         version:      "12.55.0-prod.01".to_owned(),
         build:        "312550001-r-01".to_owned(),
         version_code: "312550001".to_owned(),
         changes:      [
            ("SearchTimeline".to_owned(), "newSearchId0000000000".to_owned()),
            ("TweetDetail".to_owned(), "newConvId000000000000".to_owned()),
         ]
         .into_iter()
         .collect(),
         seen_at:      1,
         newer:        true,
      };
      // Search is already on the suggested id; the conversation is not.
      let rows = vec![
         row("SearchTimeline", "SearchTimelineQuery", "newSearchId0000000000"),
         row("TweetDetail", "ConversationTimeline", "oldConvId000000000000"),
      ];
      let pending = still_pending(Some(suggestion.clone()), &rows).expect("still one left");
      assert_eq!(pending.changes.len(), 1);
      assert!(pending.changes.contains_key("TweetDetail"));
      // With both already in force, the suggestion is gone.
      let done = vec![
         row("SearchTimeline", "SearchTimelineQuery", "newSearchId0000000000"),
         row("TweetDetail", "ConversationTimeline", "newConvId000000000000"),
      ];
      assert!(still_pending(Some(suggestion), &done).is_none());
   }
}
