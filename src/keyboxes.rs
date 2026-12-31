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
   collections::{
      BTreeMap,
      HashSet,
   },
   env,
   sync::{
      Arc,
      RwLock,
      atomic::{
         AtomicU64,
         Ordering,
      },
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
   EnrolOutcome,
   Keybox,
   KeyboxHardwareMode,
   KeyboxKind,
   KeyboxMode,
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
   pub id:           i64,
   /// Phone brand the operator tagged it with ([`Brand::as_str`]).
   pub brand:        String,
   /// Keybox chain type (`hardware` vs `rkp`), auto-detected from certs.
   #[serde(default)]
   pub kind:         String,
   /// The submitted `AndroidAttestation` XML (secret).
   pub xml:          String,
   /// Leaf certificate serial, the dedup key.
   pub fingerprint:  String,
   /// Soonest certificate `notAfter`, unix.
   pub expiry:       i64,
   pub enabled:      bool,
   /// Reserve for autoreg & accounts created with it (legacy cookie sessions skip).
   #[serde(default)]
   pub autoreg_only: bool,
   /// Set once a certificate serial is seen on Google's revocation list.
   #[serde(default)]
   pub revoked:      bool,
   #[serde(default)]
   pub note:         String,
   pub added_at:     i64,
   /// When the revocation list was last checked against this keybox.
   #[serde(default)]
   pub checked_at:   i64,
}

/// A redacted keybox row for the admin panel (no XML, no key).
#[derive(Clone, Debug, Serialize)]
pub struct KeyboxRow {
   pub id:                      i64,
   pub brand:                   String,
   pub brand_label:             String,
   pub kind:                    String,
   pub kind_label:              String,
   pub fingerprint:             String,
   pub expiry:                  i64,
   /// Whole days until expiry (negative once expired).
   pub expires_in_days:         i64,
   /// Whether the soonest certificate has already passed its `notAfter`.
   pub expired:                 bool,
   pub enabled:                 bool,
   pub autoreg_only:            bool,
   pub revoked:                 bool,
   /// X has stopped enrolling keys signed with it ([`REFUSALS_MAX`]).
   pub refused:                 bool,
   /// Whether the keybox can be used right now: enabled, and none of the above.
   pub usable:                  bool,
   pub cooldown_secs:           i64,
   pub enrolments_ok:           u64,
   pub enrolments_refused:      u64,
   pub enrolments_rate_limited: u64,
   pub note:                    String,
   pub added_at:                i64,
}

/// Snapshot rendered by the admin panel and its JSON data route.
#[derive(Clone, Debug, Serialize)]
pub struct KeyboxPanel {
   pub store_error:  Option<String>,
   pub total:        usize,
   pub usable:       usize,
   pub hardware:     usize,
   pub rkp:          usize,
   pub autoreg_only: usize,
   pub expired:      usize,
   pub revoked:      usize,
   pub disabled:     usize,
   pub keyboxes:     Vec<KeyboxRow>,
}

/// Autoreg keybox pinning & targeting rules.
#[derive(Clone, Debug, Default)]
pub struct AutoregKeyboxPolicy {
   pub mode:            KeyboxMode,
   pub hardware_mode:   KeyboxHardwareMode,
   pub strict_brand:    bool,
   pub pinned_by_brand: BTreeMap<String, Vec<i64>>,
}

/// Keybox selected for an autoreg attempt.
#[derive(Clone)]
pub struct PickedKeybox {
   pub id:     i64,
   pub brand:  String,
   pub kind:   KeyboxKind,
   pub keybox: Arc<Keybox>,
}

/// What importing a keybox did.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Imported {
   Added,
   Duplicate,
}

/// The tally of a bulk keybox import over many files/blocks.
#[derive(Clone, Debug, Default, Serialize)]
pub struct BulkImport {
   pub added:     usize,
   pub duplicate: usize,
   pub invalid:   usize,
   /// The first few parse errors, for the operator to see what was rejected.
   pub errors:    Vec<String>,
}

/// Split an `AndroidAttestation` document that may carry several `<Keybox>`
/// blocks into one standalone single-keybox XML per block. A document with no
/// `<Keybox>` wrapper is returned unchanged (it is already a single keybox), so
/// both one-keybox-per-file dumps and packed multi-keybox files import the same
/// way.
#[must_use]
pub fn split_keybox_xml(xml: &str) -> Vec<String> {
   let lower = xml.to_ascii_lowercase();
   if !lower.contains("<keybox") {
      return vec![xml.to_owned()];
   }
   let mut out = Vec::new();
   let mut search = 0_usize;
   while let Some(rel) = lower[search..].find("<keybox") {
      let start = search + rel;
      let Some(end_rel) = lower[start..].find("</keybox>") else {
         break;
      };
      let end = start + end_rel + "</keybox>".len();
      let block = &xml[start..end];
      out.push(format!(
         "<?xml version=\"1.0\"?><AndroidAttestation><NumberOfKeyboxes>1</NumberOfKeyboxes>{block}</AndroidAttestation>"
      ));
      search = end;
   }
   if out.is_empty() {
      vec![xml.to_owned()]
   } else {
      out
   }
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
   record:                  Record,
   parsed:                  Option<Arc<Keybox>>,
   /// Accounts in a row X would not enrol with it. Kept in memory alone, so a
   /// restart tries the keybox again.
   refusals:                u32,
   consec_rate_limits:      u32,
   cooldown_until:          i64,
   enrolments_ok:           u64,
   enrolments_refused:      u64,
   enrolments_rate_limited: u64,
   last_picked_seq:         u64,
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

   fn cooling_down(&self, now: i64) -> bool {
      self.cooldown_until > now
   }

   fn kind(&self) -> KeyboxKind {
      self
         .parsed
         .as_ref()
         .map(|k| k.kind)
         .or_else(|| KeyboxKind::parse(&self.record.kind))
         .unwrap_or(KeyboxKind::Rkp)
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
   pick_seq:    AtomicU64,
}

impl KeyboxPool {
   /// Build the pool and load the stored keyboxes, laying them over nothing.
   pub async fn open() -> Arc<Self> {
      let this = Arc::new(Self {
         store:       Arc::new(PgKeyboxStore::new()),
         live:        RwLock::new(Live::default()),
         store_error: RwLock::new(None),
         pick_seq:    AtomicU64::new(1),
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
         pick_seq: AtomicU64::new(1),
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
               .map(|mut record| {
                  let parsed = Keybox::parse(&record.xml).ok().map(Arc::new);
                  if let Some(ref kb) = parsed
                     && record.kind.is_empty()
                  {
                     record.kind = kb.kind.as_str().to_owned();
                  }
                  (record.id, Entry {
                     record,
                     parsed,
                     refusals: 0,
                     consec_rate_limits: 0,
                     cooldown_until: 0,
                     enrolments_ok: 0,
                     enrolments_refused: 0,
                     enrolments_rate_limited: 0,
                     last_picked_seq: 0,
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
         kind: keybox.kind.as_str().to_owned(),
         xml: xml.to_owned(),
         fingerprint,
         expiry: keybox.expiry,
         enabled: true,
         autoreg_only: false,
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
         consec_rate_limits: 0,
         cooldown_until: 0,
         enrolments_ok: 0,
         enrolments_refused: 0,
         enrolments_rate_limited: 0,
         last_picked_seq: 0,
      });
      Ok(Imported::Added)
   }

   /// Import many keybox XMLs (each possibly packed with several `<Keybox>`
   /// blocks) in one pass, for the bulk upload. `brand` is `None` to auto-detect
   /// each keybox from its own chain, or `Some` to tag them all with one brand.
   pub async fn import_bulk(&self, xmls: &[String], brand: Option<Brand>) -> BulkImport {
      let mut tally = BulkImport::default();
      for raw in xmls {
         for kb in split_keybox_xml(raw.trim()) {
            let kb = kb.trim();
            if kb.is_empty() {
               continue;
            }
            let this_brand = brand.unwrap_or_else(|| Brand::detect_from_xml(kb).0);
            match self.import(kb, this_brand).await {
               Ok(Imported::Added) => tally.added += 1,
               Ok(Imported::Duplicate) => tally.duplicate += 1,
               Err(err) => {
                  tally.invalid += 1;
                  if tally.errors.len() < 3 && !tally.errors.contains(&err) {
                     tally.errors.push(err);
                  }
               },
            }
         }
      }
      tally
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
      self.note_enrolment_outcome(id, EnrolOutcome::Accepted);
      self.update(id, |record| record.enabled = enabled).await
   }

   pub async fn set_autoreg_only(&self, id: i64, autoreg_only: bool) -> bool {
      self.update(id, |record| record.autoreg_only = autoreg_only)
         .await
   }

   /// Reset in-memory refusal and cooldown counters so an operator can retry a keybox immediately.
   pub fn reset_health(&self, id: i64) -> bool {
      let mut live = self
         .live
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let Some(entry) = live.entries.get_mut(&id) else {
         return false;
      };
      entry.refusals = 0;
      entry.consec_rate_limits = 0;
      entry.cooldown_until = 0;
      true
   }

   /// Whether X enrolled an account's key signed with this keybox.
   pub fn note_enrolment(&self, id: i64, accepted: bool) {
      self.note_enrolment_outcome(
         id,
         if accepted {
            EnrolOutcome::Accepted
         } else {
            EnrolOutcome::Refused
         },
      );
   }

   /// Record enrolment outcome, keeping HTTP 429 rate limits out of permanent refusals.
   pub fn note_enrolment_outcome(&self, id: i64, outcome: EnrolOutcome) {
      let mut live = self
         .live
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let Some(entry) = live.entries.get_mut(&id) else {
         return;
      };
      match outcome {
         EnrolOutcome::Accepted => {
            entry.refusals = 0;
            entry.consec_rate_limits = 0;
            entry.cooldown_until = 0;
            entry.enrolments_ok = entry.enrolments_ok.saturating_add(1);
         },
         EnrolOutcome::Refused => {
            entry.refusals = entry.refusals.saturating_add(1);
            entry.enrolments_refused = entry.enrolments_refused.saturating_add(1);
            if entry.refusals == REFUSALS_MAX {
               tracing::warn!(
                  keybox = %entry.record.fingerprint,
                  "X will not enrol this keybox for any account; it is out of use"
               );
            }
         },
         EnrolOutcome::RateLimited => {
            entry.consec_rate_limits = entry.consec_rate_limits.saturating_add(1);
            entry.enrolments_rate_limited = entry.enrolments_rate_limited.saturating_add(1);
            let exp = entry.consec_rate_limits.saturating_sub(1).min(3);
            let wait_secs = 15_i64 << exp; // 15s -> 30s -> 60s -> 120s
            entry.cooldown_until = now_unix() + wait_secs;
            tracing::warn!(
               keybox = %entry.record.fingerprint,
               cooldown_secs = wait_secs,
               "keybox enrolment hit 429/rate-limit; cooling down without counting refusal"
            );
         },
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

   /// Whether any usable keybox is eligible for this account (respecting `autoreg_only`
   /// isolation for unpinned legacy cookie sessions).
   #[must_use]
   pub fn any_usable_for(&self, made_with: Option<Brand>, has_signup: bool) -> bool {
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      live.entries.values().any(|entry| {
         entry.usable()
            && (has_signup || made_with.is_some() || !entry.record.autoreg_only)
      })
   }

   /// The keybox an account attests through: one usable keybox chosen by the
   /// account id, so it is stable across the account's calls. An account that
   /// signed up with `preferred_id` stays pinned to that keybox; otherwise it
   /// stays with its brand & kind (`Hardware` vs `Rkp`) when available.
   fn entry_for(
      &self,
      session_id: i64,
      made_with: Option<Brand>,
      preferred_id: Option<i64>,
      preferred_kind: Option<KeyboxKind>,
   ) -> Option<i64> {
      let now = now_unix();
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);

      if let Some(pid) = preferred_id
         && let Some(entry) = live.entries.get(&pid)
         && entry.usable()
         && !entry.cooling_down(now)
      {
         return Some(pid);
      }

      let allow_autoreg_only = preferred_id.is_some() || made_with.is_some();
      let eligible_all: Vec<i64> = live
         .entries
         .values()
         .filter(|entry| {
            entry.usable()
               && !entry.cooling_down(now)
               && (allow_autoreg_only || !entry.record.autoreg_only)
         })
         .map(|entry| entry.record.id)
         .collect();
      // If everything eligible is temporarily on 429 cooldown, fall back to usable entries
      // rather than dropping attestation silently unless none exist.
      let mut ids = if eligible_all.is_empty() {
         live
            .entries
            .values()
            .filter(|entry| {
               entry.usable() && (allow_autoreg_only || !entry.record.autoreg_only)
            })
            .map(|entry| entry.record.id)
            .collect()
      } else {
         eligible_all
      };

      if let Some(brand) = made_with {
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
            if let Some(kind) = preferred_kind {
               let same_kind: Vec<i64> = same
                  .iter()
                  .copied()
                  .filter(|id| live.entries.get(id).is_some_and(|e| e.kind() == kind))
                  .collect();
               ids = if same_kind.is_empty() { same } else { same_kind };
            } else {
               ids = same;
            }
         } else if brand != Brand::Xiaomi {
            // Avoid leaking an autoreg_only keybox of another brand on cross-brand fallback.
            let non_x: Vec<i64> = ids
               .iter()
               .copied()
               .filter(|id| {
                  live.entries.get(id).is_some_and(|entry| {
                     entry.record.brand != "xiaomi" && !entry.record.autoreg_only
                  })
               })
               .collect();
            if !non_x.is_empty() {
               ids = non_x;
            }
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
      let id = self.entry_for(session_id, made_with, None, None)?;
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
      self.pick_for_account(session_id, made_with, None, None)
   }

   /// Pin-aware keybox selection for an existing account (`preferred_id` / `preferred_kind`).
   #[must_use]
   pub fn pick_for_account(
      &self,
      session_id: i64,
      made_with: Option<Brand>,
      preferred_id: Option<i64>,
      preferred_kind: Option<KeyboxKind>,
   ) -> Option<(i64, Arc<Keybox>, Device)> {
      let id = self.entry_for(session_id, made_with, preferred_id, preferred_kind)?;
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

   /// Pick a keybox for an `autoreg` signup attempt following pinning, hardware
   /// preference, strict brand matching, and least-recently-used load balancing.
   #[must_use]
   pub fn pick_for_autoreg(
      &self,
      target_brand: Option<Brand>,
      policy: &AutoregKeyboxPolicy,
      exclude: &HashSet<i64>,
   ) -> Option<PickedKeybox> {
      if policy.mode == KeyboxMode::Off {
         return None;
      }
      let now = now_unix();
      let mut live = self
         .live
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);

      let matches_hw_mode = |entry: &Entry| match policy.hardware_mode {
         KeyboxHardwareMode::HardwareOnly => entry.kind() == KeyboxKind::Hardware,
         KeyboxHardwareMode::RkpOnly => entry.kind() == KeyboxKind::Rkp,
         KeyboxHardwareMode::PreferHardware | KeyboxHardwareMode::Any => true,
      };

      let usable_ids: Vec<i64> = live
         .entries
         .values()
         .filter(|entry| {
            entry.usable()
               && !exclude.contains(&entry.record.id)
               && !entry.cooling_down(now)
               && matches_hw_mode(entry)
         })
         .map(|entry| entry.record.id)
         .collect();

      if usable_ids.is_empty() {
         return None;
      }

      let prefer_hw = policy.hardware_mode == KeyboxHardwareMode::PreferHardware;
      let select_lru = |pool_ids: &[i64]| -> Option<i64> {
         if pool_ids.is_empty() {
            return None;
         }
         let hw_only: Vec<i64> = if prefer_hw {
            pool_ids
               .iter()
               .copied()
               .filter(|id| {
                  live
                     .entries
                     .get(id)
                     .is_some_and(|e| e.kind() == KeyboxKind::Hardware)
               })
               .collect()
         } else {
            Vec::new()
         };
         let active = if hw_only.is_empty() { pool_ids } else { &hw_only };
         active
            .iter()
            .copied()
            .min_by_key(|id| {
               let seq = live.entries.get(id).map_or(u64::MAX, |e| e.last_picked_seq);
               (seq, *id)
            })
      };

      let filter_pins = |pins: &[i64], require_brand: Option<Brand>| -> Vec<i64> {
         pins
            .iter()
            .copied()
            .filter(|id| {
               usable_ids.contains(id)
                  && require_brand.is_none_or(|b| {
                     live
                        .entries
                        .get(id)
                        .is_some_and(|e| e.record.brand == b.as_str())
                  })
            })
            .collect()
      };

      let brand_pins = target_brand
         .and_then(|b| policy.pinned_by_brand.get(b.as_str()))
         .map(|v| filter_pins(v, None))
         .unwrap_or_default();
      let default_pins = policy
         .pinned_by_brand
         .get("default")
         .map(|v| filter_pins(v, if policy.strict_brand { target_brand } else { None }))
         .unwrap_or_default();

      let brand_matches: Vec<i64> = target_brand
         .map(|b| {
            usable_ids
               .iter()
               .copied()
               .filter(|id| {
                  live
                     .entries
                     .get(id)
                     .is_some_and(|e| e.record.brand == b.as_str())
               })
               .collect()
         })
         .unwrap_or_default();

      let chosen_id = match policy.mode {
         KeyboxMode::Off => None,
         KeyboxMode::Pinned => select_lru(&brand_pins).or_else(|| select_lru(&default_pins)),
         KeyboxMode::TargetBrand => select_lru(&brand_pins)
            .or_else(|| select_lru(&brand_matches))
            .or_else(|| {
               if policy.strict_brand {
                  None
               } else {
                  select_lru(&default_pins)
                     .or_else(|| {
                        if target_brand != Some(Brand::Xiaomi) {
                           let non_x: Vec<i64> = usable_ids
                              .iter()
                              .copied()
                              .filter(|id| {
                                 live
                                    .entries
                                    .get(id)
                                    .is_some_and(|e| e.record.brand != "xiaomi")
                              })
                              .collect();
                           select_lru(&non_x)
                        } else {
                           None
                        }
                     })
                     .or_else(|| select_lru(&usable_ids))
               }
            }),
         KeyboxMode::Any => select_lru(&brand_pins)
            .or_else(|| select_lru(&default_pins))
            .or_else(|| select_lru(&brand_matches))
            .or_else(|| {
               if policy.strict_brand {
                  None
               } else {
                  select_lru(&usable_ids)
               }
            }),
         // Brand-agnostic: best usable keybox from the whole pool, ignoring its
         // tagged brand entirely (the forged attestation's brand/model come from
         // the device profile, not the keybox).
         KeyboxMode::Universal => select_lru(&usable_ids),
      }?;

      let seq = self.pick_seq.fetch_add(1, Ordering::Relaxed);
      let entry = live.entries.get_mut(&chosen_id)?;
      entry.last_picked_seq = seq;
      let kind = entry.kind();
      let brand = entry.record.brand.clone();
      let keybox = Arc::clone(entry.parsed.as_ref()?);
      Some(PickedKeybox {
         id: chosen_id,
         brand,
         kind,
         keybox,
      })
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
         store_error:  self
            .store_error
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone(),
         total:        live.entries.len(),
         usable:       0,
         hardware:     0,
         rkp:          0,
         autoreg_only: 0,
         expired:      0,
         revoked:      0,
         disabled:     0,
         keyboxes:     Vec::with_capacity(live.entries.len()),
      };
      for entry in live.entries.values() {
         let record = &entry.record;
         let usable = entry.usable();
         let expired = !is_live(record.expiry);
         let kind = entry.kind();
         if usable {
            panel.usable += 1;
         }
         match kind {
            KeyboxKind::Hardware => panel.hardware += 1,
            KeyboxKind::Rkp => panel.rkp += 1,
         }
         if record.autoreg_only {
            panel.autoreg_only += 1;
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
            id:                      record.id,
            brand:                   record.brand.clone(),
            brand_label:             brand_label.to_owned(),
            kind:                    kind.as_str().to_owned(),
            kind_label:              kind.label().to_owned(),
            fingerprint:             record.fingerprint.clone(),
            expiry:                  record.expiry,
            expires_in_days:         (record.expiry - now).div_euclid(86_400),
            expired,
            enabled:                 record.enabled,
            autoreg_only:            record.autoreg_only,
            revoked:                 record.revoked,
            refused:                 entry.refused(),
            usable,
            cooldown_secs:           (entry.cooldown_until - now).max(0),
            enrolments_ok:           entry.enrolments_ok,
            enrolments_refused:      entry.enrolments_refused,
            enrolments_rate_limited: entry.enrolments_rate_limited,
            note:                    record.note.clone(),
            added_at:                record.added_at,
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

   #[tokio::test]
   async fn pinning_hardware_isolation_and_rate_limit_cooldown_work() {
      let hw_sam = crate::api::attestation::sample_keybox_xml_kind(
         0x11,
         "OEM Attestation CA",
         "OEM Root",
         b"220101000000Z",
         b"350101000000Z",
      );
      let rkp_sam = crate::api::attestation::sample_keybox_xml_kind(
         0x22,
         "Droid CA3",
         "Key Attestation CA1",
         b"261215000000Z",
         b"350101000000Z",
      );
      let rkp_op = crate::api::attestation::sample_keybox_xml_kind(
         0x33,
         "Droid CA3",
         "Key Attestation CA1",
         b"261215000000Z",
         b"350101000000Z",
      );
      let pool = KeyboxPool::with_store(Arc::new(MemStore::default()));
      assert_eq!(pool.import(&hw_sam, Brand::Samsung).await.unwrap(), Imported::Added);
      tokio::time::sleep(Duration::from_millis(2)).await;
      assert_eq!(pool.import(&rkp_sam, Brand::Samsung).await.unwrap(), Imported::Added);
      tokio::time::sleep(Duration::from_millis(2)).await;
      assert_eq!(pool.import(&rkp_op, Brand::OnePlus).await.unwrap(), Imported::Added);

      let panel = pool.panel();
      assert_eq!(panel.hardware, 1);
      assert_eq!(panel.rkp, 2);
      let id_hw_sam = panel.keyboxes.iter().find(|k| k.fingerprint == "11").unwrap().id;
      let id_rkp_sam = panel.keyboxes.iter().find(|k| k.fingerprint == "22").unwrap().id;
      let id_rkp_op = panel.keyboxes.iter().find(|k| k.fingerprint == "33").unwrap().id;
      assert_ne!(id_hw_sam, id_rkp_sam);

      // Reserve Samsung Hardware keybox for autoreg & its own accounts.
      assert!(pool.set_autoreg_only(id_hw_sam, true).await);
      // Legacy cookie search account (made_with=None) never receives autoreg_only keybox.
      for sid in 1..20 {
         let (picked_id, _, _) = pool.pick(sid, None).unwrap();
         assert_ne!(picked_id, id_hw_sam);
      }
      // An account created on id_hw_sam stays pinned to id_hw_sam.
      let (acct_kb, _, _) = pool
         .pick_for_account(42, Some(Brand::Samsung), Some(id_hw_sam), Some(KeyboxKind::Hardware))
         .unwrap();
      assert_eq!(acct_kb, id_hw_sam);

      // Autoreg with PreferHardware targets Samsung Hardware for Samsung, and OnePlus RKP for OnePlus.
      let policy = AutoregKeyboxPolicy {
         mode:            KeyboxMode::TargetBrand,
         hardware_mode:   KeyboxHardwareMode::PreferHardware,
         strict_brand:    true,
         pinned_by_brand: BTreeMap::new(),
      };
      let ex = HashSet::new();
      let p_sam = pool.pick_for_autoreg(Some(Brand::Samsung), &policy, &ex).unwrap();
      assert_eq!(p_sam.id, id_hw_sam);
      assert_eq!(p_sam.kind, KeyboxKind::Hardware);
      let p_op = pool.pick_for_autoreg(Some(Brand::OnePlus), &policy, &ex).unwrap();
      assert_eq!(p_op.id, id_rkp_op);

      // Strict brand rejects Xiaomi when no Xiaomi keybox exists.
      assert!(pool.pick_for_autoreg(Some(Brand::Xiaomi), &policy, &ex).is_none());

      // HardwareOnly rejects OnePlus when only OnePlus RKP exists.
      let hw_only_policy = AutoregKeyboxPolicy {
         hardware_mode: KeyboxHardwareMode::HardwareOnly,
         ..policy.clone()
      };
      assert!(pool.pick_for_autoreg(Some(Brand::OnePlus), &hw_only_policy, &ex).is_none());
      assert_eq!(
         pool.pick_for_autoreg(Some(Brand::Samsung), &hw_only_policy, &ex).unwrap().id,
         id_hw_sam
      );

      // Explicit pin overrides default hardware preference if operator pinned RKP.
      let mut pinned_map = BTreeMap::new();
      pinned_map.insert("samsung".to_owned(), vec![id_rkp_sam]);
      let pin_policy = AutoregKeyboxPolicy {
         mode:            KeyboxMode::Pinned,
         hardware_mode:   KeyboxHardwareMode::Any,
         strict_brand:    true,
         pinned_by_brand: pinned_map,
      };
      assert_eq!(
         pool.pick_for_autoreg(Some(Brand::Samsung), &pin_policy, &ex).unwrap().id,
         id_rkp_sam
      );

      // 429 rate-limit cools down without incrementing permanent refusals!
      for _ in 0..15 {
         pool.note_enrolment_outcome(id_hw_sam, EnrolOutcome::RateLimited);
      }
      let hw_row = pool.panel().keyboxes.into_iter().find(|k| k.id == id_hw_sam).unwrap();
      assert!(!hw_row.refused);
      assert!(hw_row.usable);
      assert!(hw_row.cooldown_secs > 0);
      assert_eq!(hw_row.enrolments_rate_limited, 15);
      // While cooling down, PreferHardware automatically routes Samsung to id_rkp_sam!
      assert_eq!(
         pool.pick_for_autoreg(Some(Brand::Samsung), &policy, &ex).unwrap().id,
         id_rkp_sam
      );
      // Resetting health clears cooldown immediately.
      assert!(pool.reset_health(id_hw_sam));
      assert_eq!(
         pool.pick_for_autoreg(Some(Brand::Samsung), &policy, &ex).unwrap().id,
         id_hw_sam
      );
   }
}
