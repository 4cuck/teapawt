//! Operator-submitted Android attestation keyboxes, and the device each
//! account presents through them.
//!
//! A keybox is an `AndroidAttestation` XML — a device attestation key and its
//! Google-rooted certificate chain — that teapot uses to forge the leaf X's
//! hardware attestation path requires ([`crate::api::attestation`],
//! [`docs/ANDROID_ATTESTATION.md`]). An operator submits keyboxes on
//! `/admin/stats/keyboxes`, each tagged with a phone **brand**; accounts that
//! attest through a keybox present as a phone of that brand end to end.
//!
//! Keyboxes are stored in Postgres so they survive restarts. The leaf's
//! `notAfter` gives each keybox an expiry, and a background worker marks any
//! whose certificate serial appears on Google's attestation revocation list.
//! A keybox that is disabled, expired, or revoked is never used. The raw XML
//! (which contains a private key) is never rendered or logged.

use std::{
   collections::BTreeMap,
   env,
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
use serde_json::Value;
use tokio::{
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::api::attestation::{
   Brand,
   Device,
   Keybox,
   is_live,
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const START_PATIENCE: Duration = Duration::from_secs(5);
/// How often the revocation worker re-checks Google's attestation CRL.
const REVOCATION_EVERY: Duration = Duration::from_hours(6);
/// Google's attestation certificate revocation list.
const CRL_URL: &str = "https://android.googleapis.com/attestation/status";
/// A keybox X would not enrol for this many accounts in a row counts as dead.
/// The header is required while a keybox is usable, so one X no longer takes
/// would otherwise fail every call made as the Android app.
const REFUSALS_MAX: u32 = 10;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS keyboxes (
   id bigint PRIMARY KEY,
   fingerprint text NOT NULL DEFAULT '',
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS keyboxes_fingerprint_idx
   ON keyboxes (fingerprint) WHERE fingerprint <> '';
";

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

/// One stored keybox. The `xml` holds a private key and never leaves the
/// server.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
   pub id:          i64,
   /// Phone brand the operator tagged it with ([`Brand::as_str`]).
   pub brand:       String,
   /// The submitted `AndroidAttestation` XML (secret).
   pub xml:         String,
   /// Leaf certificate serial, the dedup key.
   pub fingerprint: String,
   /// Soonest certificate `notAfter`, unix.
   pub expiry:      i64,
   pub enabled:     bool,
   /// Set once a certificate serial is seen on Google's revocation list.
   #[serde(default)]
   pub revoked:     bool,
   #[serde(default)]
   pub note:        String,
   pub added_at:    i64,
   /// When the revocation list was last checked against this keybox.
   #[serde(default)]
   pub checked_at:  i64,
}

/// A redacted keybox row for the admin panel (no XML, no key).
#[derive(Clone, Debug, Serialize)]
pub struct KeyboxRow {
   pub id:              i64,
   pub brand:           String,
   pub brand_label:     String,
   pub fingerprint:     String,
   pub expiry:          i64,
   /// Whole days until expiry (negative once expired).
   pub expires_in_days: i64,
   /// Whether the soonest certificate has already passed its `notAfter`.
   pub expired:         bool,
   pub enabled:         bool,
   pub revoked:         bool,
   /// X has stopped enrolling keys signed with it ([`REFUSALS_MAX`]).
   pub refused:         bool,
   /// Whether the keybox can be used right now: enabled, and none of the above.
   pub usable:          bool,
   pub note:            String,
   pub added_at:        i64,
}

/// Snapshot rendered by the admin panel and its JSON data route.
#[derive(Clone, Debug, Serialize)]
pub struct KeyboxPanel {
   pub store_error: Option<String>,
   pub total:       usize,
   pub usable:      usize,
   pub expired:     usize,
   pub revoked:     usize,
   pub disabled:    usize,
   pub keyboxes:    Vec<KeyboxRow>,
}

/// What importing a keybox did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Imported {
   Added,
   Duplicate,
}

// ── persistence ─────────────────────────────────────────────────────────────

fn db_error(err: tokio_postgres::Error) -> String {
   err.as_db_error().map_or_else(
      || "postgres: connection failed".to_owned(),
      |db| format!("postgres: {}", db.message()),
   )
}

/// Persistence for keyboxes (a trait so tests use an in-memory store).
pub trait KeyboxStore: Send + Sync + 'static {
   fn load_all(&self) -> BoxFuture<'_, Result<Vec<Record>, String>>;
   fn upsert<'a>(&'a self, record: &'a Record) -> BoxFuture<'a, Result<(), String>>;
   fn delete(&self, id: i64) -> BoxFuture<'_, Result<(), String>>;
}

/// Postgres-backed persistence.
pub struct PgKeyboxStore {
   db: Mutex<Option<Client>>,
}

impl PgKeyboxStore {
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
            tracing::warn!("postgres keybox connection closed");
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
         *db = Some(Self::connect().await.map_err(db_error)?);
      }
      let Some(client) = db.as_ref() else {
         return Err("postgres: no connection".to_owned());
      };
      work(client).await.map_err(db_error)
   }
}

impl Default for PgKeyboxStore {
   fn default() -> Self {
      Self::new()
   }
}

impl KeyboxStore for PgKeyboxStore {
   fn load_all(&self) -> BoxFuture<'_, Result<Vec<Record>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let rows = db
                  .query("SELECT body FROM keyboxes ORDER BY id", &[])
                  .await?;
               Ok(rows
                  .into_iter()
                  .filter_map(|row| serde_json::from_value::<Record>(row.try_get(0).ok()?).ok())
                  .collect())
            })
            .await
      })
   }

   fn upsert<'a>(&'a self, record: &'a Record) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let body =
            serde_json::to_value(record).map_err(|_| "keybox could not be encoded".to_owned())?;
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO keyboxes (id, fingerprint, body, updated_at) VALUES ($1, $2, $3, \
                   $4)
                   ON CONFLICT (id) DO UPDATE SET fingerprint = EXCLUDED.fingerprint,
                      body = EXCLUDED.body, updated_at = EXCLUDED.updated_at",
                  &[&record.id, &record.fingerprint, &body, &now_unix()],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn delete(&self, id: i64) -> BoxFuture<'_, Result<(), String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute("DELETE FROM keyboxes WHERE id = $1", &[&id])
                  .await
                  .map(|_| ())
            })
            .await
      })
   }
}

// ── live pool ───────────────────────────────────────────────────────────────

/// A loaded keybox: its record and, when the XML parsed, the attestation key
/// used to forge leaves.
struct Entry {
   record:   Record,
   parsed:   Option<Arc<Keybox>>,
   /// Accounts in a row X would not enrol with it. Kept in memory alone, so a
   /// restart tries the keybox again.
   refusals: u32,
}

impl Entry {
   const fn refused(&self) -> bool {
      self.refusals >= REFUSALS_MAX
   }

   fn usable(&self) -> bool {
      self.record.enabled
         && !self.record.revoked
         && !self.refused()
         && is_live(self.record.expiry)
         && self.parsed.is_some()
   }
}

#[derive(Default)]
struct Live {
   entries: BTreeMap<i64, Entry>,
}

/// The live keybox pool.
pub struct KeyboxPool {
   store:       Arc<dyn KeyboxStore>,
   live:        RwLock<Live>,
   store_error: RwLock<Option<String>>,
}

impl KeyboxPool {
   /// Build the pool and load the stored keyboxes, laying them over nothing.
   pub async fn open() -> Arc<Self> {
      let this = Arc::new(Self {
         store:       Arc::new(PgKeyboxStore::new()),
         live:        RwLock::new(Live::default()),
         store_error: RwLock::new(None),
      });
      if timeout(START_PATIENCE, this.restore()).await.is_err() {
         this.note_error("the database did not answer in time".to_owned());
      }
      this
   }

   /// A pool with an injected store, for tests.
   #[cfg(test)]
   fn with_store(store: Arc<dyn KeyboxStore>) -> Arc<Self> {
      Arc::new(Self {
         store,
         live: RwLock::new(Live::default()),
         store_error: RwLock::new(None),
      })
   }

   fn note_error(&self, message: String) {
      *self
         .store_error
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
   }

   async fn restore(&self) {
      match self.store.load_all().await {
         Ok(records) => {
            let mut live = self
               .live
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner);
            live.entries = records
               .into_iter()
               .map(|record| {
                  let parsed = Keybox::parse(&record.xml).ok().map(Arc::new);
                  (record.id, Entry {
                     record,
                     parsed,
                     refusals: 0,
                  })
               })
               .collect();
            *self
               .store_error
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
         },
         Err(err) => self.note_error(err),
      }
   }

   /// Submit a keybox for a brand. Parses and dedups by leaf serial.
   pub async fn import(&self, xml: &str, brand: Brand) -> Result<Imported, String> {
      let keybox = Keybox::parse(xml).map_err(|err| err.to_string())?;
      let fingerprint = keybox.fingerprint();
      let duplicate = {
         let live = self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         live
            .entries
            .values()
            .any(|entry| entry.record.fingerprint == fingerprint)
      };
      if duplicate {
         return Ok(Imported::Duplicate);
      }
      let now = now_unix();
      let record = Record {
         id: now
            .wrapping_mul(1000)
            .wrapping_add(i64::from(fastrand_u16())),
         brand: brand.as_str().to_owned(),
         xml: xml.to_owned(),
         fingerprint,
         expiry: keybox.expiry,
         enabled: true,
         revoked: false,
         note: String::new(),
         added_at: now,
         checked_at: 0,
      };
      self.store.upsert(&record).await?;
      let mut live = self
         .live
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      live.entries.insert(record.id, Entry {
         record,
         parsed: Some(Arc::new(keybox)),
         refusals: 0,
      });
      Ok(Imported::Added)
   }

   /// Mutate one keybox's record in place and persist it.
   async fn update(&self, id: i64, change: impl FnOnce(&mut Record)) -> bool {
      let record = {
         let mut live = self
            .live
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         let Some(entry) = live.entries.get_mut(&id) else {
            return false;
         };
         change(&mut entry.record);
         entry.record.clone()
      };
      let _ = self.store.upsert(&record).await;
      true
   }

   pub async fn set_enabled(&self, id: i64, enabled: bool) -> bool {
      // An operator who turns one back on wants it tried again.
      self.note_enrolment(id, true);
      self.update(id, |record| record.enabled = enabled).await
   }

   /// Whether X enrolled an account's key signed with this keybox.
   pub fn note_enrolment(&self, id: i64, accepted: bool) {
      let mut live = self
         .live
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let Some(entry) = live.entries.get_mut(&id) else {
         return;
      };
      if accepted {
         entry.refusals = 0;
         return;
      }
      entry.refusals = entry.refusals.saturating_add(1);
      if entry.refusals == REFUSALS_MAX {
         tracing::warn!(
            keybox = %entry.record.fingerprint,
            "X will not enrol this keybox for any account; it is out of use"
         );
      }
   }

   pub async fn remove(&self, id: i64) -> bool {
      let existed = self
         .live
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .entries
         .remove(&id)
         .is_some();
      if existed {
         let _ = self.store.delete(id).await;
      }
      existed
   }

   /// Usable keyboxes (enabled, parsed, not expired or revoked), by id.
   fn usable_ids(&self) -> Vec<i64> {
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      live
         .entries
         .values()
         .filter(|entry| entry.usable())
         .map(|entry| entry.record.id)
         .collect()
   }

   /// Whether at least one keybox can be used right now. When false, the
   /// Android send path omits `x-attest-token` entirely.
   #[must_use]
   pub fn any_usable(&self) -> bool {
      self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .entries
         .values()
         .any(Entry::usable)
   }

   /// The keybox an account attests through: one usable keybox chosen by the
   /// account id, so it is stable across the account's calls. An account that
   /// signed up through a keybox of the brand `made_with` keeps to that brand
   /// while one is usable.
   fn entry_for(&self, session_id: i64, made_with: Option<Brand>) -> Option<i64> {
      let mut ids = self.usable_ids();
      if let Some(brand) = made_with {
         let live = self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         let same: Vec<i64> = ids
            .iter()
            .copied()
            .filter(|id| {
               live
                  .entries
                  .get(id)
                  .is_some_and(|entry| entry.record.brand == brand.as_str())
            })
            .collect();
         if !same.is_empty() {
            ids = same;
         }
      }
      if ids.is_empty() {
         return None;
      }
      let turn = session_id.unsigned_abs() % ids.len() as u64;
      ids.get(usize::try_from(turn).unwrap_or_default()).copied()
   }

   /// The device an account presents: a model of its keybox's brand. `None`
   /// when no keybox is usable (the caller falls back to a default phone).
   #[must_use]
   pub fn device_for(&self, session_id: i64, made_with: Option<Brand>) -> Option<Device> {
      let id = self.entry_for(session_id, made_with)?;
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let brand = Brand::parse(&live.entries.get(&id)?.record.brand)?;
      Some(Device::of(brand, session_id))
   }

   /// The keybox, by id, and the device for minting an account's token.
   #[must_use]
   pub fn pick(
      &self,
      session_id: i64,
      made_with: Option<Brand>,
   ) -> Option<(i64, Arc<Keybox>, Device)> {
      let id = self.entry_for(session_id, made_with)?;
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let entry = live.entries.get(&id)?;
      let brand = Brand::parse(&entry.record.brand)?;
      Some((
         id,
         Arc::clone(entry.parsed.as_ref()?),
         Device::of(brand, session_id),
      ))
   }

   /// A redacted snapshot for the admin panel.
   #[must_use]
   pub fn panel(&self) -> KeyboxPanel {
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let now = now_unix();
      let mut panel = KeyboxPanel {
         store_error: self
            .store_error
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
         total:       live.entries.len(),
         usable:      0,
         expired:     0,
         revoked:     0,
         disabled:    0,
         keyboxes:    Vec::with_capacity(live.entries.len()),
      };
      for entry in live.entries.values() {
         let record = &entry.record;
         let usable = entry.usable();
         let expired = !is_live(record.expiry);
         if usable {
            panel.usable += 1;
         }
         if expired {
            panel.expired += 1;
         }
         if record.revoked {
            panel.revoked += 1;
         }
         if !record.enabled {
            panel.disabled += 1;
         }
         let brand_label = Brand::parse(&record.brand).map_or("unknown", Brand::label);
         panel.keyboxes.push(KeyboxRow {
            id: record.id,
            brand: record.brand.clone(),
            brand_label: brand_label.to_owned(),
            fingerprint: record.fingerprint.clone(),
            expiry: record.expiry,
            expires_in_days: (record.expiry - now).div_euclid(86_400),
            expired,
            enabled: record.enabled,
            revoked: record.revoked,
            refused: entry.refused(),
            usable,
            note: record.note.clone(),
            added_at: record.added_at,
         });
      }
      panel.keyboxes.sort_by(|a, b| b.added_at.cmp(&a.added_at));
      panel
   }

   /// Serials of every loaded keybox, for the revocation check.
   fn all_serials(&self) -> Vec<(i64, Vec<String>)> {
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      live
         .entries
         .values()
         .filter_map(|entry| Some((entry.record.id, entry.parsed.as_ref()?.serials.clone())))
         .collect()
   }

   /// Fetch Google's revocation list and mark any keybox whose certificate is
   /// on it. Spawned on startup and every [`REVOCATION_EVERY`].
   pub fn spawn_revocation_worker(self: &Arc<Self>) {
      let pool = Arc::clone(self);
      tokio::spawn(async move {
         loop {
            if let Some(revoked) = fetch_revoked_serials().await {
               for (id, serials) in pool.all_serials() {
                  let hit = serials.iter().any(|serial| revoked.contains(serial));
                  if hit {
                     pool
                        .update(id, |record| {
                           record.revoked = true;
                           record.checked_at = now_unix();
                        })
                        .await;
                  } else {
                     pool
                        .update(id, |record| record.checked_at = now_unix())
                        .await;
                  }
               }
            }
            tokio::time::sleep(REVOCATION_EVERY).await;
         }
      });
   }
}

/// The set of revoked certificate serials from Google's attestation CRL.
async fn fetch_revoked_serials() -> Option<std::collections::HashSet<String>> {
   let body = reqwest::Client::new()
      .get(CRL_URL)
      .timeout(Duration::from_secs(20))
      .send()
      .await
      .ok()?
      .text()
      .await
      .ok()?;
   let value: Value = serde_json::from_str(&body).ok()?;
   Some(
      value
         .get("entries")?
         .as_object()?
         .keys()
         .map(|serial| serial.trim_start_matches('0').to_owned())
         .collect(),
   )
}

/// A small non-cryptographic random, to spread keybox ids within a second.
fn fastrand_u16() -> u16 {
   use std::hash::{
      BuildHasher as _,
      Hasher as _,
   };
   std::collections::hash_map::RandomState::new()
      .build_hasher()
      .finish() as u16
}

#[cfg(test)]
mod tests {
   use std::sync::Mutex as StdMutex;

   use super::*;

   #[derive(Default)]
   struct MemStore(StdMutex<Vec<Record>>);
   impl KeyboxStore for MemStore {
      fn load_all(&self) -> BoxFuture<'_, Result<Vec<Record>, String>> {
         Box::pin(async move { Ok(self.0.lock().unwrap().clone()) })
      }
      fn upsert<'a>(&'a self, record: &'a Record) -> BoxFuture<'a, Result<(), String>> {
         Box::pin(async move {
            let mut rows = self.0.lock().unwrap();
            rows.retain(|r| r.id != record.id);
            rows.push(record.clone());
            Ok(())
         })
      }
      fn delete(&self, id: i64) -> BoxFuture<'_, Result<(), String>> {
         Box::pin(async move {
            self.0.lock().unwrap().retain(|r| r.id != id);
            Ok(())
         })
      }
   }

   #[tokio::test]
   async fn a_submitted_keybox_drives_the_device_and_dedups() {
      // The same XML submitted twice is one keybox, told by its leaf serial.
      let xml = crate::api::attestation::sample_keybox_xml();
      let pool = KeyboxPool::with_store(Arc::new(MemStore::default()));
      assert!(!pool.any_usable());
      assert_eq!(pool.device_for(7, None), None);

      assert_eq!(
         pool.import(&xml, Brand::OnePlus).await.unwrap(),
         Imported::Added
      );
      assert_eq!(
         pool.import(&xml, Brand::OnePlus).await.unwrap(),
         Imported::Duplicate
      );
      assert!(pool.any_usable());

      // The account now presents as a OnePlus device, and a keybox is pickable.
      let device = pool.device_for(7, None).unwrap();
      assert_eq!(device.brand, Brand::OnePlus);
      assert!(device.user_agent().contains("OnePlus"));
      assert!(pool.pick(7, None).is_some());
      // An account made with another brand attests through what there is.
      assert!(pool.pick(7, Some(Brand::OnePlus)).is_some());
      assert!(pool.pick(7, Some(Brand::Xiaomi)).is_some());

      // Disabling it removes it from use and omits the header path.
      let id = pool.panel().keyboxes[0].id;
      assert!(pool.set_enabled(id, false).await);
      assert!(!pool.any_usable());
      assert_eq!(pool.device_for(7, None), None);
      assert!(pool.set_enabled(id, true).await);

      // One X will not enrol for anyone is out of use until it is turned on
      // again. A single account it does enrol starts the count over.
      for _ in 1..REFUSALS_MAX {
         pool.note_enrolment(id, false);
      }
      pool.note_enrolment(id, true);
      pool.note_enrolment(id, false);
      assert!(pool.any_usable());
      for _ in 1..REFUSALS_MAX {
         pool.note_enrolment(id, false);
      }
      assert!(!pool.any_usable() && pool.panel().keyboxes[0].refused);
      assert!(pool.set_enabled(id, true).await);

      let panel = pool.panel();
      assert_eq!(panel.total, 1);
      assert_eq!(panel.usable, 1);
      assert_eq!(panel.keyboxes[0].brand, "oneplus");
      // The panel never carries the raw XML.
      let json = serde_json::to_string(&panel).unwrap();
      assert!(!json.contains("PRIVATE KEY"), "panel leaked the keybox");

      assert!(pool.remove(id).await);
      assert_eq!(pool.panel().total, 0);
   }
}
