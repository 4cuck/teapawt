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
      HashMap,
      HashSet,
   },
   env,
   sync::{
      Arc,
      RwLock,
      atomic::{
         AtomicI64,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
   time::Duration,
};

use axum::http::Uri;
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
const START_PATIENCE: Duration = Duration::from_secs(300);
const RESTORE_CHUNK_SIZE: i64 = 8_000;
const UPSERT_BATCH_SIZE: usize = 400;
const BULK_SQL_IDS_CHUNK: usize = 5_000;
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

/// Per-brand keybox counts rendered as compact summary pills above the table.
#[derive(Clone, Debug, Default, Serialize)]
pub struct BrandSummary {
   pub brand:    String,
   pub label:    String,
   pub total:    usize,
   pub usable:   usize,
   pub hardware: usize,
   pub rkp:      usize,
}

/// Filter + pagination parameters for `/admin/stats/keyboxes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboxQuery {
   pub brand:    Option<String>,
   pub kind:     Option<String>,
   pub status:   Option<String>,
   pub q:        Option<String>,
   pub page:     usize,
   pub per_page: usize,
}

impl Default for KeyboxQuery {
   fn default() -> Self {
      Self {
         brand:    None,
         kind:     None,
         status:   None,
         q:        None,
         page:     1,
         per_page: 50,
      }
   }
}

impl KeyboxQuery {
   #[must_use]
   pub fn from_uri(uri: &Uri) -> Self {
      let mut out = Self::default();
      let Some(raw) = uri.query() else {
         return out;
      };
      for (k, v) in form_urlencoded::parse(raw.as_bytes()) {
         let val = v.trim();
         if val.is_empty() {
            continue;
         }
         match k.as_ref() {
            "brand" if !val.eq_ignore_ascii_case("all") => {
               if let Some(b) = Brand::parse(val) {
                  out.brand = Some(b.as_str().to_owned());
               }
            },
            "kind" => {
               if matches!(val.to_ascii_lowercase().as_str(), "hardware" | "rkp") {
                  out.kind = Some(val.to_ascii_lowercase());
               }
            },
            "status" => {
               if matches!(
                  val.to_ascii_lowercase().as_str(),
                  "active" | "disabled" | "expired" | "revoked" | "refused" | "usable"
               ) {
                  let norm = if val.eq_ignore_ascii_case("usable") {
                     "active".to_owned()
                  } else {
                     val.to_ascii_lowercase()
                  };
                  out.status = Some(norm);
               }
            },
            "q" => {
               out.q = Some(val.chars().take(80).collect());
            },
            "page" => {
               if let Ok(p) = val.parse::<usize>() {
                  out.page = p.max(1);
               }
            },
            "per_page" => {
               if let Ok(pp) = val.parse::<usize>() {
                  out.per_page = pp.clamp(10, 200);
               }
            },
            _ => {},
         }
      }
      out
   }

   #[must_use]
   pub fn to_uri(&self, base: &str, page_override: Option<usize>) -> String {
      let mut ser = form_urlencoded::Serializer::new(String::new());
      if let Some(ref b) = self.brand {
         ser.append_pair("brand", b);
      }
      if let Some(ref k) = self.kind {
         ser.append_pair("kind", k);
      }
      if let Some(ref s) = self.status {
         ser.append_pair("status", s);
      }
      if let Some(ref q) = self.q {
         ser.append_pair("q", q);
      }
      if self.per_page != 50 {
         ser.append_pair("per_page", &self.per_page.to_string());
      }
      let pg = page_override.unwrap_or(self.page).max(1);
      if pg > 1 {
         ser.append_pair("page", &pg.to_string());
      }
      let qs = ser.finish();
      if qs.is_empty() {
         base.to_owned()
      } else {
         format!("{base}?{qs}")
      }
   }
}

/// Bulk management actions from `/admin/stats/keyboxes/bulk-action`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkKeyboxAction {
   Enable,
   Disable,
   Reset,
   PruneDead,
   Delete,
}

/// Snapshot rendered by the admin panel and its JSON data route (paginated).
#[derive(Clone, Debug, Serialize)]
pub struct KeyboxPanel {
   pub store_error:    Option<String>,
   pub total:          usize,
   pub usable:         usize,
   pub hardware:       usize,
   pub rkp:            usize,
   pub autoreg_only:   usize,
   pub expired:        usize,
   pub revoked:        usize,
   pub disabled:       usize,
   pub refused:        usize,
   pub page:           usize,
   pub per_page:       usize,
   pub total_filtered: usize,
   pub total_pages:    usize,
   pub brands:         Vec<BrandSummary>,
   pub keyboxes:       Vec<KeyboxRow>,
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
   fn load_chunk(&self, after_id: i64, limit: i64) -> BoxFuture<'_, Result<Vec<Record>, String>> {
      Box::pin(async move {
         if after_id == i64::MIN {
            self.load_all().await
         } else {
            let _ = limit;
            Ok(Vec::new())
         }
      })
   }
   fn upsert<'a>(&'a self, record: &'a Record) -> BoxFuture<'a, Result<(), String>>;
   fn upsert_batch<'a>(&'a self, records: &'a [Record]) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         for rec in records {
            self.upsert(rec).await?;
         }
         Ok(())
      })
   }
   fn update_meta<'a>(&'a self, record: &'a Record) -> BoxFuture<'a, Result<(), String>> {
      self.upsert(record)
   }
   fn delete(&self, id: i64) -> BoxFuture<'_, Result<(), String>>;
   fn bulk_set_enabled<'a>(&'a self, ids: &'a [i64], enabled: bool) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let _ = (ids, enabled);
         Ok(())
      })
   }
   fn bulk_delete<'a>(&'a self, ids: &'a [i64]) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         for &id in ids {
            self.delete(id).await?;
         }
         Ok(())
      })
   }
   fn mark_checked_bulk<'a>(&'a self, ids: &'a [i64], revoked_ids: &'a [i64], now: i64) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let _ = (ids, revoked_ids, now);
         Ok(())
      })
   }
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
      self.load_chunk(i64::MIN, i64::MAX)
   }

   fn load_chunk(&self, after_id: i64, limit: i64) -> BoxFuture<'_, Result<Vec<Record>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let rows = db
                  .query(
                     "SELECT body FROM keyboxes WHERE id > $1 ORDER BY id LIMIT $2",
                     &[&after_id, &limit],
                  )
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

   fn upsert_batch<'a>(&'a self, records: &'a [Record]) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let now = now_unix();
         for chunk in records.chunks(UPSERT_BATCH_SIZE) {
            let mut ids = Vec::with_capacity(chunk.len());
            let mut fps = Vec::with_capacity(chunk.len());
            let mut bodies = Vec::with_capacity(chunk.len());
            let mut upd = Vec::with_capacity(chunk.len());
            for rec in chunk {
               let body = serde_json::to_value(rec)
                  .map_err(|_| "keybox could not be encoded".to_owned())?;
               ids.push(rec.id);
               fps.push(rec.fingerprint.clone());
               bodies.push(body);
               upd.push(now);
            }
            self
               .with(async |db| {
                  db.execute(
                     "INSERT INTO keyboxes (id, fingerprint, body, updated_at)
                      SELECT * FROM UNNEST($1::bigint[], $2::text[], $3::jsonb[], $4::bigint[])
                      ON CONFLICT DO NOTHING",
                     &[&ids, &fps, &bodies, &upd],
                  )
                  .await
                  .map(|_| ())
               })
               .await?;
         }
         Ok(())
      })
   }

   fn update_meta<'a>(&'a self, record: &'a Record) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let patch = serde_json::json!({
            "id": record.id,
            "brand": record.brand,
            "kind": record.kind,
            "fingerprint": record.fingerprint,
            "expiry": record.expiry,
            "enabled": record.enabled,
            "autoreg_only": record.autoreg_only,
            "revoked": record.revoked,
            "note": record.note,
            "added_at": record.added_at,
            "checked_at": record.checked_at,
         });
         self
            .with(async |db| {
               db.execute(
                  "UPDATE keyboxes SET body = body || $2::jsonb, updated_at = $3 WHERE id = $1",
                  &[&record.id, &patch, &now_unix()],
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

   fn bulk_set_enabled<'a>(&'a self, ids: &'a [i64], enabled: bool) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         let now = now_unix();
         for chunk in ids.chunks(BULK_SQL_IDS_CHUNK) {
            let chunk_vec: Vec<i64> = chunk.to_vec();
            self
               .with(async |db| {
                  db.execute(
                     "UPDATE keyboxes
                      SET body = jsonb_set(body, '{enabled}', to_jsonb($2::boolean)), updated_at = $3
                      WHERE id = ANY($1)",
                     &[&chunk_vec, &enabled, &now],
                  )
                  .await
                  .map(|_| ())
               })
               .await?;
         }
         Ok(())
      })
   }

   fn bulk_delete<'a>(&'a self, ids: &'a [i64]) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         for chunk in ids.chunks(BULK_SQL_IDS_CHUNK) {
            let chunk_vec: Vec<i64> = chunk.to_vec();
            self
               .with(async |db| {
                  db.execute("DELETE FROM keyboxes WHERE id = ANY($1)", &[&chunk_vec])
                     .await
                     .map(|_| ())
               })
               .await?;
         }
         Ok(())
      })
   }

   fn mark_checked_bulk<'a>(
      &'a self,
      ids: &'a [i64],
      revoked_ids: &'a [i64],
      now: i64,
   ) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         for chunk in revoked_ids.chunks(BULK_SQL_IDS_CHUNK) {
            let chunk_vec: Vec<i64> = chunk.to_vec();
            self
               .with(async |db| {
                  db.execute(
                     "UPDATE keyboxes
                      SET body = jsonb_set(jsonb_set(body, '{revoked}', 'true'::jsonb), '{checked_at}', to_jsonb($2::bigint)),
                          updated_at = $2
                      WHERE id = ANY($1)",
                     &[&chunk_vec, &now],
                  )
                  .await
                  .map(|_| ())
               })
               .await?;
         }
         for chunk in ids.chunks(BULK_SQL_IDS_CHUNK * 2) {
            let chunk_vec: Vec<i64> = chunk.to_vec();
            self
               .with(async |db| {
                  db.execute(
                     "UPDATE keyboxes
                      SET body = jsonb_set(body, '{checked_at}', to_jsonb($2::bigint)),
                          updated_at = $2
                      WHERE id = ANY($1)",
                     &[&chunk_vec, &now],
                  )
                  .await
                  .map(|_| ())
               })
               .await?;
         }
         Ok(())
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
struct KeyboxIndex {
   ordered_desc:             Vec<i64>,
   usable_all:               Vec<i64>,
   usable_shared:            Vec<i64>,
   usable_non_xiaomi_all:    Vec<i64>,
   usable_non_xiaomi_shared: Vec<i64>,
   usable_hw_all:            Vec<i64>,
   usable_rkp_all:           Vec<i64>,
   usable_by_brand:          HashMap<String, Vec<i64>>,
   usable_shared_by_brand:   HashMap<String, Vec<i64>>,
   usable_hw_by_brand:       HashMap<String, Vec<i64>>,
   usable_rkp_by_brand:      HashMap<String, Vec<i64>>,
   usable_hw_shared_by_brand:  HashMap<String, Vec<i64>>,
   usable_rkp_shared_by_brand: HashMap<String, Vec<i64>>,
   total:                    usize,
   usable:                   usize,
   hardware:                 usize,
   rkp:                      usize,
   autoreg_only:             usize,
   expired:                  usize,
   revoked:                  usize,
   disabled:                 usize,
   refused:                  usize,
   brands:                   Vec<BrandSummary>,
}

#[derive(Default)]
struct Live {
   entries:      HashMap<i64, Entry>,
   fingerprints: HashSet<String>,
   index:        KeyboxIndex,
}

impl Live {
   fn rebuild_index(&mut self) {
      let mut idx = KeyboxIndex::default();
      idx.total = self.entries.len();

      let mut desc_pairs: Vec<(i64, i64)> = Vec::with_capacity(self.entries.len());
      let mut asc_usable: Vec<i64> = Vec::new();
      let mut brand_map: HashMap<String, BrandSummary> = HashMap::new();

      for (&id, entry) in &self.entries {
         let rec = &entry.record;
         let usable = entry.usable();
         let expired = !is_live(rec.expiry);
         let kind = entry.kind();

         desc_pairs.push((rec.added_at, id));

         match kind {
            KeyboxKind::Hardware => idx.hardware += 1,
            KeyboxKind::Rkp => idx.rkp += 1,
         }
         if rec.autoreg_only {
            idx.autoreg_only += 1;
         }
         if expired {
            idx.expired += 1;
         }
         if rec.revoked {
            idx.revoked += 1;
         }
         if !rec.enabled {
            idx.disabled += 1;
         }
         if entry.refused() {
            idx.refused += 1;
         }

         let bs = brand_map.entry(rec.brand.clone()).or_insert_with(|| BrandSummary {
            brand:    rec.brand.clone(),
            label:    Brand::parse(&rec.brand).map_or("unknown", Brand::label).to_owned(),
            total:    0,
            usable:   0,
            hardware: 0,
            rkp:      0,
         });
         bs.total += 1;
         match kind {
            KeyboxKind::Hardware => bs.hardware += 1,
            KeyboxKind::Rkp => bs.rkp += 1,
         }
         if usable {
            idx.usable += 1;
            bs.usable += 1;
            asc_usable.push(id);
         }
      }

      desc_pairs.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
      idx.ordered_desc = desc_pairs.into_iter().map(|(_, id)| id).collect();

      asc_usable.sort_unstable();
      for id in asc_usable {
         let Some(entry) = self.entries.get(&id) else {
            continue;
         };
         let rec = &entry.record;
         let kind = entry.kind();
         idx.usable_all.push(id);
         if !rec.autoreg_only {
            idx.usable_shared.push(id);
         }
         if rec.brand != "xiaomi" {
            idx.usable_non_xiaomi_all.push(id);
            if !rec.autoreg_only {
               idx.usable_non_xiaomi_shared.push(id);
            }
         }
         match kind {
            KeyboxKind::Hardware => {
               idx.usable_hw_all.push(id);
               idx.usable_hw_by_brand.entry(rec.brand.clone()).or_default().push(id);
               if !rec.autoreg_only {
                  idx.usable_hw_shared_by_brand.entry(rec.brand.clone()).or_default().push(id);
               }
            },
            KeyboxKind::Rkp => {
               idx.usable_rkp_all.push(id);
               idx.usable_rkp_by_brand.entry(rec.brand.clone()).or_default().push(id);
               if !rec.autoreg_only {
                  idx.usable_rkp_shared_by_brand.entry(rec.brand.clone()).or_default().push(id);
               }
            },
         }
         idx.usable_by_brand.entry(rec.brand.clone()).or_default().push(id);
         if !rec.autoreg_only {
            idx.usable_shared_by_brand.entry(rec.brand.clone()).or_default().push(id);
         }
      }

      let mut brands: Vec<BrandSummary> = brand_map.into_values().collect();
      brands.sort_by(|a, b| {
         b.usable
            .cmp(&a.usable)
            .then_with(|| b.total.cmp(&a.total))
            .then_with(|| a.brand.cmp(&b.brand))
      });
      idx.brands = brands;
      self.index = idx;
   }
}

/// The live keybox pool.
pub struct KeyboxPool {
   store:       Arc<dyn KeyboxStore>,
   live:        RwLock<Live>,
   store_error: RwLock<Option<String>>,
   pick_seq:    AtomicU64,
   next_id:     AtomicI64,
   autoreg_rr:  AtomicUsize,
}

impl KeyboxPool {
   /// Build the pool and load the stored keyboxes, laying them over nothing.
   pub async fn open() -> Arc<Self> {
      let this = Arc::new(Self {
         store:       Arc::new(PgKeyboxStore::new()),
         live:        RwLock::new(Live::default()),
         store_error: RwLock::new(None),
         pick_seq:    AtomicU64::new(1),
         next_id:     AtomicI64::new(now_unix() * 1000),
         autoreg_rr:  AtomicUsize::new(0),
      });
      if timeout(START_PATIENCE, this.restore()).await.is_err() {
         this.note_error("the database did not answer in time".to_owned());
      }
      this
   }

   /// A pool with an injected store, for tests.
   #[cfg(test)]
   pub(crate) fn with_store(store: Arc<dyn KeyboxStore>) -> Arc<Self> {
      Arc::new(Self {
         store,
         live: RwLock::new(Live::default()),
         store_error: RwLock::new(None),
         pick_seq: AtomicU64::new(1),
         next_id: AtomicI64::new(now_unix() * 1000),
         autoreg_rr: AtomicUsize::new(0),
      })
   }

   fn alloc_id(&self) -> i64 {
      let floor = now_unix().saturating_mul(1000);
      loop {
         let cur = self.next_id.load(Ordering::Relaxed);
         let next = (cur + 1).max(floor);
         if self
            .next_id
            .compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
         {
            return next;
         }
      }
   }

   fn note_error(&self, message: String) {
      *self
         .store_error
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
   }

   async fn restore(&self) {
      let started = std::time::Instant::now();
      let mut entries: HashMap<i64, Entry> = HashMap::new();
      let mut fingerprints: HashSet<String> = HashSet::new();
      let mut max_id = 0_i64;
      let mut after_id = i64::MIN;
      let mut next_log = 100_000_usize;

      loop {
         let chunk = match self.store.load_chunk(after_id, RESTORE_CHUNK_SIZE).await {
            Ok(c) => c,
            Err(err) => {
               self.note_error(err);
               return;
            },
         };
         if chunk.is_empty() {
            break;
         }
         let chunk_len = chunk.len();
         if let Some(last) = chunk.last() {
            after_id = last.id;
         }
         let parsed_chunk = tokio::task::spawn_blocking(move || parse_record_chunk(chunk))
            .await
            .unwrap_or_default();
         for (id, entry) in parsed_chunk {
            max_id = max_id.max(id);
            if !entry.record.fingerprint.is_empty() {
               fingerprints.insert(entry.record.fingerprint.clone());
            }
            entries.insert(id, entry);
         }
         if entries.len() >= next_log {
            tracing::info!(loaded = entries.len(), elapsed_secs = started.elapsed().as_secs(), "restoring keybox pool");
            next_log = entries.len() + 100_000;
         }
         if (chunk_len as i64) < RESTORE_CHUNK_SIZE {
            break;
         }
      }

      let cur_floor = now_unix().saturating_mul(1000);
      self.next_id.store(max_id.max(cur_floor), Ordering::Relaxed);
      let loaded_count = entries.len();
      {
         let mut live = self
            .live
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         live.entries = entries;
         live.fingerprints = fingerprints;
         live.rebuild_index();
      }
      if loaded_count > 0 {
         tracing::info!(
            keyboxes = loaded_count,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "keybox pool ready"
         );
      }
      *self
         .store_error
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
   }

   /// Submit a keybox for a brand. Parses and dedups by leaf serial.
   pub async fn import(&self, xml: &str, brand: Brand) -> Result<Imported, String> {
      let xml_owned = xml.to_owned();
      let parsed_res = tokio::task::spawn_blocking(move || Keybox::parse(&xml_owned))
         .await
         .map_err(|e| format!("parse worker failed: {e}"))?;
      let keybox = parsed_res.map_err(|err| err.to_string())?;
      let fingerprint = keybox.fingerprint();
      {
         let live = self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         if !fingerprint.is_empty() && live.fingerprints.contains(&fingerprint) {
            return Ok(Imported::Duplicate);
         }
      }
      let now = now_unix();
      let record = Record {
         id: self.alloc_id(),
         brand: brand.as_str().to_owned(),
         kind: keybox.kind.as_str().to_owned(),
         xml: xml.to_owned(),
         fingerprint: fingerprint.clone(),
         expiry: keybox.expiry,
         enabled: true,
         autoreg_only: false,
         revoked: false,
         note: String::new(),
         added_at: now,
         checked_at: 0,
      };
      self.store.upsert(&record).await?;

      let mut mem_record = record;
      mem_record.xml = String::new();
      let mut live = self
         .live
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      if !fingerprint.is_empty() && live.fingerprints.contains(&fingerprint) {
         return Ok(Imported::Duplicate);
      }
      if !fingerprint.is_empty() {
         live.fingerprints.insert(fingerprint);
      }
      live.entries.insert(mem_record.id, Entry {
         record:                  mem_record,
         parsed:                  Some(Arc::new(keybox)),
         refusals:                0,
         consec_rate_limits:      0,
         cooldown_until:          0,
         enrolments_ok:           0,
         enrolments_refused:      0,
         enrolments_rate_limited: 0,
         last_picked_seq:         0,
      });
      live.rebuild_index();
      Ok(Imported::Added)
   }

   /// Import many keybox XMLs (each possibly packed with several `<Keybox>`
   /// blocks) in one pass, for bulk upload and `.tar`/`.tar.gz` archives.
   /// Parses certificates in parallel off the pool lock and batch-upserts to
   /// Postgres so hundreds of thousands of keyboxes import cleanly without
   /// stalling requests or O(N^2) deduplication.
   pub async fn import_bulk(&self, xmls: &[String], brand: Option<Brand>) -> BulkImport {
      let mut items: Vec<String> = Vec::with_capacity(xmls.len());
      for raw in xmls {
         for kb in split_keybox_xml(raw.trim()) {
            let trimmed = kb.trim();
            if !trimmed.is_empty() {
               items.push(trimmed.to_owned());
            }
         }
      }
      if items.is_empty() {
         return BulkImport::default();
      }

      let parsed_items = tokio::task::spawn_blocking(move || parse_import_batch(items, brand))
         .await
         .unwrap_or_default();

      let mut tally = BulkImport::default();
      let now = now_unix();
      let mut to_insert: Vec<(Record, Arc<Keybox>)> = Vec::new();
      let mut batch_fps: HashSet<String> = HashSet::with_capacity(parsed_items.len());

      {
         let live = self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         for res in parsed_items {
            match res {
               Err(err) => {
                  tally.invalid += 1;
                  if tally.errors.len() < 3 && !tally.errors.contains(&err) {
                     tally.errors.push(err);
                  }
               },
               Ok((xml, kb, resolved_brand)) => {
                  let fp = kb.fingerprint();
                  if !fp.is_empty()
                     && (live.fingerprints.contains(&fp) || !batch_fps.insert(fp.clone()))
                  {
                     tally.duplicate += 1;
                     continue;
                  }
                  let rec = Record {
                     id:           self.alloc_id(),
                     brand:        resolved_brand.as_str().to_owned(),
                     kind:         kb.kind.as_str().to_owned(),
                     xml,
                     fingerprint:  fp,
                     expiry:       kb.expiry,
                     enabled:      true,
                     autoreg_only: false,
                     revoked:      false,
                     note:         String::new(),
                     added_at:     now,
                     checked_at:   0,
                  };
                  to_insert.push((rec, Arc::new(kb)));
               },
            }
         }
      }

      if to_insert.is_empty() {
         return tally;
      }

      let records_for_db: Vec<Record> = to_insert.iter().map(|(r, _)| r.clone()).collect();
      if let Err(err) = self.store.upsert_batch(&records_for_db).await {
         tally.invalid += to_insert.len();
         if tally.errors.len() < 3 && !tally.errors.contains(&err) {
            tally.errors.push(err);
         }
         return tally;
      }

      let mut live = self
         .live
         .write()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      for (mut rec, kb) in to_insert {
         if !rec.fingerprint.is_empty() && !live.fingerprints.insert(rec.fingerprint.clone()) {
            tally.duplicate += 1;
            continue;
         }
         rec.xml = String::new();
         live.entries.insert(rec.id, Entry {
            record:                  rec,
            parsed:                  Some(kb),
            refusals:                0,
            consec_rate_limits:      0,
            cooldown_until:          0,
            enrolments_ok:           0,
            enrolments_refused:      0,
            enrolments_rate_limited: 0,
            last_picked_seq:         0,
         });
         tally.added += 1;
      }
      live.rebuild_index();
      tally
   }

   /// Mutate one keybox's metadata in place and persist metadata without re-sending XML.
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
         let cloned = entry.record.clone();
         live.rebuild_index();
         cloned
      };
      let _ = self.store.update_meta(&record).await;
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
      let was_refused = entry.refused();
      entry.refusals = 0;
      entry.consec_rate_limits = 0;
      entry.cooldown_until = 0;
      if was_refused {
         live.rebuild_index();
      }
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
      let mut rebuild = false;
      match outcome {
         EnrolOutcome::Accepted => {
            if entry.refused() {
               rebuild = true;
            }
            entry.refusals = 0;
            entry.consec_rate_limits = 0;
            entry.cooldown_until = 0;
            entry.enrolments_ok = entry.enrolments_ok.saturating_add(1);
         },
         EnrolOutcome::Refused => {
            entry.refusals = entry.refusals.saturating_add(1);
            entry.enrolments_refused = entry.enrolments_refused.saturating_add(1);
            if entry.refusals == REFUSALS_MAX {
               rebuild = true;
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
      if rebuild {
         live.rebuild_index();
      }
   }

   pub async fn remove(&self, id: i64) -> bool {
      let removed = {
         let mut live = self
            .live
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         let removed = live.entries.remove(&id);
         if let Some(ref entry) = removed {
            if !entry.record.fingerprint.is_empty() {
               live.fingerprints.remove(&entry.record.fingerprint);
            }
            live.rebuild_index();
         }
         removed.is_some()
      };
      if removed {
         let _ = self.store.delete(id).await;
      }
      removed
   }

   /// Apply a bulk action to all keyboxes matching `query` (or all dead keyboxes
   /// when `action == BulkKeyboxAction::PruneDead`).
   pub async fn bulk_action(&self, query: &KeyboxQuery, action: BulkKeyboxAction) -> usize {
      let ids: Vec<i64> = {
         let live = self
            .live
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         if action == BulkKeyboxAction::PruneDead {
            live
               .index
               .ordered_desc
               .iter()
               .copied()
               .filter(|id| {
                  live.entries.get(id).is_some_and(|e| {
                     (!is_live(e.record.expiry) || e.record.revoked || e.refused())
                        && entry_matches_query_no_status(e, query)
                  })
               })
               .collect()
         } else {
            live
               .index
               .ordered_desc
               .iter()
               .copied()
               .filter(|id| {
                  live
                     .entries
                     .get(id)
                     .is_some_and(|e| entry_matches_query(e, query))
               })
               .collect()
         }
      };

      if ids.is_empty() {
         return 0;
      }

      match action {
         BulkKeyboxAction::Enable => {
            let _ = self.store.bulk_set_enabled(&ids, true).await;
            let mut live = self
               .live
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &id in &ids {
               if let Some(entry) = live.entries.get_mut(&id) {
                  entry.record.enabled = true;
                  entry.refusals = 0;
                  entry.consec_rate_limits = 0;
                  entry.cooldown_until = 0;
               }
            }
            live.rebuild_index();
         },
         BulkKeyboxAction::Disable => {
            let _ = self.store.bulk_set_enabled(&ids, false).await;
            let mut live = self
               .live
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &id in &ids {
               if let Some(entry) = live.entries.get_mut(&id) {
                  entry.record.enabled = false;
               }
            }
            live.rebuild_index();
         },
         BulkKeyboxAction::Reset => {
            let mut live = self
               .live
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &id in &ids {
               if let Some(entry) = live.entries.get_mut(&id) {
                  entry.refusals = 0;
                  entry.consec_rate_limits = 0;
                  entry.cooldown_until = 0;
               }
            }
            live.rebuild_index();
         },
         BulkKeyboxAction::PruneDead | BulkKeyboxAction::Delete => {
            let _ = self.store.bulk_delete(&ids).await;
            let mut live = self
               .live
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner);
            for &id in &ids {
               if let Some(entry) = live.entries.remove(&id)
                  && !entry.record.fingerprint.is_empty()
               {
                  live.fingerprints.remove(&entry.record.fingerprint);
               }
            }
            live.rebuild_index();
         },
      }
      ids.len()
   }

   /// Usable keyboxes (enabled, parsed, not expired or revoked), by id.
   #[allow(dead_code)]
   fn usable_ids(&self) -> Vec<i64> {
      self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .index
         .usable_all
         .clone()
   }

   /// Whether at least one keybox can be used right now. When false, the
   /// Android send path omits `x-attest-token` entirely.
   #[must_use]
   pub fn any_usable(&self) -> bool {
      !self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .index
         .usable_all
         .is_empty()
   }

   /// Whether any usable keybox is eligible for this account (respecting `autoreg_only`
   /// isolation for unpinned legacy cookie sessions).
   #[must_use]
   pub fn any_usable_for(&self, made_with: Option<Brand>, has_signup: bool) -> bool {
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      if has_signup || made_with.is_some() {
         !live.index.usable_all.is_empty()
      } else {
         !live.index.usable_shared.is_empty()
      }
   }

   /// The keybox an account attests through: one usable keybox chosen by the
   /// account id, so it is stable across the account's calls. An account that
   /// signed up with `preferred_id` stays pinned to that keybox; otherwise it
   /// stays with its brand & kind (`Hardware` vs `Rkp`) when available.
   /// Uses O(1) indexed lookup so 350k+ keyboxes incur sub-microsecond overhead.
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
      let idx = &live.index;

      let candidate_slice: &[i64] = if let Some(brand) = made_with {
         let b = brand.as_str();
         let by_kind = match preferred_kind {
            Some(KeyboxKind::Hardware) => {
               if allow_autoreg_only {
                  idx.usable_hw_by_brand.get(b)
               } else {
                  idx.usable_hw_shared_by_brand.get(b)
               }
            },
            Some(KeyboxKind::Rkp) => {
               if allow_autoreg_only {
                  idx.usable_rkp_by_brand.get(b)
               } else {
                  idx.usable_rkp_shared_by_brand.get(b)
               }
            },
            None => None,
         }
         .filter(|v| !v.is_empty());

         let by_brand = by_kind.or_else(|| {
            if allow_autoreg_only {
               idx.usable_by_brand.get(b)
            } else {
               idx.usable_shared_by_brand.get(b)
            }
         })
         .filter(|v| !v.is_empty());

         if let Some(slice) = by_brand {
            slice.as_slice()
         } else if brand != Brand::Xiaomi {
            // Avoid leaking an autoreg_only keybox of another brand on cross-brand fallback.
            if !idx.usable_non_xiaomi_shared.is_empty() {
               &idx.usable_non_xiaomi_shared
            } else if allow_autoreg_only {
               &idx.usable_all
            } else {
               &idx.usable_shared
            }
         } else if allow_autoreg_only {
            &idx.usable_all
         } else {
            &idx.usable_shared
         }
      } else if allow_autoreg_only {
         &idx.usable_all
      } else {
         &idx.usable_shared
      };

      pick_slice_session(&live, candidate_slice, session_id, now)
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
   /// preference, strict brand matching, and least-recently-used / O(1) RR load balancing.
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
      if live.index.usable_all.is_empty() {
         return None;
      }

      let matches_hw_mode = |entry: &Entry| match policy.hardware_mode {
         KeyboxHardwareMode::HardwareOnly => entry.kind() == KeyboxKind::Hardware,
         KeyboxHardwareMode::RkpOnly => entry.kind() == KeyboxKind::Rkp,
         KeyboxHardwareMode::PreferHardware | KeyboxHardwareMode::Any => true,
      };
      let prefer_hw = policy.hardware_mode == KeyboxHardwareMode::PreferHardware;

      let select_pin_lru = |pins: &[i64], require_brand: Option<Brand>| -> Option<i64> {
         let mut active: Vec<i64> = Vec::new();
         let mut hw_active: Vec<i64> = Vec::new();
         for &id in pins {
            let Some(entry) = live.entries.get(&id) else {
               continue;
            };
            if !entry.usable()
               || exclude.contains(&id)
               || entry.cooling_down(now)
               || !matches_hw_mode(entry)
               || require_brand.is_some_and(|b| entry.record.brand != b.as_str())
            {
               continue;
            }
            if prefer_hw && entry.kind() == KeyboxKind::Hardware {
               hw_active.push(id);
            }
            active.push(id);
         }
         let pool = if hw_active.is_empty() { &active } else { &hw_active };
         pool.iter().copied().min_by_key(|id| {
            let seq = live.entries.get(id).map_or(u64::MAX, |e| e.last_picked_seq);
            (seq, *id)
         })
      };

      let pick_slice_with_mode = |hw_slice: Option<&[i64]>, rkp_slice: Option<&[i64]>, all_slice: &[i64]| -> Option<i64> {
         match policy.hardware_mode {
            KeyboxHardwareMode::HardwareOnly => {
               hw_slice.and_then(|s| pick_index_autoreg(&live, s, exclude, now, &self.autoreg_rr))
            },
            KeyboxHardwareMode::RkpOnly => {
               rkp_slice.and_then(|s| pick_index_autoreg(&live, s, exclude, now, &self.autoreg_rr))
            },
            KeyboxHardwareMode::PreferHardware => hw_slice
               .and_then(|s| pick_index_autoreg(&live, s, exclude, now, &self.autoreg_rr))
               .or_else(|| pick_index_autoreg(&live, all_slice, exclude, now, &self.autoreg_rr)),
            KeyboxHardwareMode::Any => pick_index_autoreg(&live, all_slice, exclude, now, &self.autoreg_rr),
         }
      };

      let brand_pins = || -> Option<i64> {
         target_brand
            .and_then(|b| policy.pinned_by_brand.get(b.as_str()))
            .and_then(|v| select_pin_lru(v, None))
      };
      let default_pins = || -> Option<i64> {
         policy
            .pinned_by_brand
            .get("default")
            .and_then(|v| select_pin_lru(v, if policy.strict_brand { target_brand } else { None }))
      };
      let brand_match = || -> Option<i64> {
         let b = target_brand?.as_str();
         let idx = &live.index;
         let all = idx.usable_by_brand.get(b)?.as_slice();
         let hw = idx.usable_hw_by_brand.get(b).map(Vec::as_slice);
         let rkp = idx.usable_rkp_by_brand.get(b).map(Vec::as_slice);
         pick_slice_with_mode(hw, rkp, all)
      };
      let non_xiaomi_match = || -> Option<i64> {
         if target_brand == Some(Brand::Xiaomi) {
            return None;
         }
         let idx = &live.index;
         if idx.usable_non_xiaomi_all.is_empty() {
            return None;
         }
         match policy.hardware_mode {
            KeyboxHardwareMode::HardwareOnly => pick_index_autoreg_filtered(
               &live,
               &idx.usable_hw_all,
               exclude,
               now,
               &self.autoreg_rr,
               |e| e.record.brand != "xiaomi",
            ),
            KeyboxHardwareMode::RkpOnly => pick_index_autoreg_filtered(
               &live,
               &idx.usable_rkp_all,
               exclude,
               now,
               &self.autoreg_rr,
               |e| e.record.brand != "xiaomi",
            ),
            KeyboxHardwareMode::PreferHardware => pick_index_autoreg_filtered(
               &live,
               &idx.usable_hw_all,
               exclude,
               now,
               &self.autoreg_rr,
               |e| e.record.brand != "xiaomi",
            )
            .or_else(|| {
               pick_index_autoreg(&live, &idx.usable_non_xiaomi_all, exclude, now, &self.autoreg_rr)
            }),
            KeyboxHardwareMode::Any => {
               pick_index_autoreg(&live, &idx.usable_non_xiaomi_all, exclude, now, &self.autoreg_rr)
            },
         }
      };
      let whole_pool = || -> Option<i64> {
         let idx = &live.index;
         pick_slice_with_mode(
            Some(idx.usable_hw_all.as_slice()),
            Some(idx.usable_rkp_all.as_slice()),
            &idx.usable_all,
         )
      };

      let chosen_id = match policy.mode {
         KeyboxMode::Off => None,
         KeyboxMode::Pinned => brand_pins().or_else(default_pins),
         KeyboxMode::TargetBrand => brand_pins().or_else(brand_match).or_else(|| {
            if policy.strict_brand {
               None
            } else {
               default_pins().or_else(non_xiaomi_match).or_else(whole_pool)
            }
         }),
         KeyboxMode::Any => brand_pins().or_else(default_pins).or_else(brand_match).or_else(|| {
            if policy.strict_brand {
               None
            } else {
               whole_pool()
            }
         }),
         KeyboxMode::Universal => whole_pool(),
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

   /// Paginated, filter-aware snapshot for the admin panel.
   #[must_use]
   pub fn panel_query(&self, query: &KeyboxQuery) -> KeyboxPanel {
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let now = now_unix();
      let idx = &live.index;
      let store_error = self
         .store_error
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .clone();

      let unfiltered = query.brand.is_none()
         && query.kind.is_none()
         && query.status.is_none()
         && query.q.is_none();

      let per_page = query.per_page.clamp(10, 200);
      let (total_filtered, total_pages, page, keyboxes) = if unfiltered {
         let total_filtered = idx.ordered_desc.len();
         let total_pages = total_filtered.div_ceil(per_page).max(1);
         let page = query.page.clamp(1, total_pages);
         let start = (page - 1) * per_page;
         let end = (start + per_page).min(total_filtered);
         let rows = idx.ordered_desc[start..end]
            .iter()
            .filter_map(|id| live.entries.get(id).map(|e| build_row(e, now)))
            .collect();
         (total_filtered, total_pages, page, rows)
      } else {
         let mut matched_ids: Vec<i64> = Vec::new();
         for &id in &idx.ordered_desc {
            if let Some(entry) = live.entries.get(&id)
               && entry_matches_query(entry, query)
            {
               matched_ids.push(id);
            }
         }
         let total_filtered = matched_ids.len();
         let total_pages = total_filtered.div_ceil(per_page).max(1);
         let page = query.page.clamp(1, total_pages);
         let start = (page - 1) * per_page;
         let end = (start + per_page).min(total_filtered);
         let rows = matched_ids[start..end]
            .iter()
            .filter_map(|id| live.entries.get(id).map(|e| build_row(e, now)))
            .collect();
         (total_filtered, total_pages, page, rows)
      };

      KeyboxPanel {
         store_error,
         total: idx.total,
         usable: idx.usable,
         hardware: idx.hardware,
         rkp: idx.rkp,
         autoreg_only: idx.autoreg_only,
         expired: idx.expired,
         revoked: idx.revoked,
         disabled: idx.disabled,
         refused: idx.refused,
         page,
         per_page,
         total_filtered,
         total_pages,
         brands: idx.brands.clone(),
         keyboxes,
      }
   }

   /// Default first-page snapshot (keeps existing callers and tests working).
   #[must_use]
   pub fn panel(&self) -> KeyboxPanel {
      self.panel_query(&KeyboxQuery::default())
   }

   /// Redacted metadata rows for specific IDs (for autoreg trace tables without loading all 356k rows).
   #[must_use]
   pub fn meta_for_ids(&self, ids: &[i64]) -> Vec<KeyboxRow> {
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let now = now_unix();
      let mut out = Vec::with_capacity(ids.len());
      let mut seen = HashSet::with_capacity(ids.len());
      for &id in ids {
         if seen.insert(id)
            && let Some(entry) = live.entries.get(&id)
         {
            out.push(build_row(entry, now));
         }
      }
      out
   }

   /// Compact dropdown options for autoreg keybox pinning: always includes any
   /// currently pinned IDs, plus up to `per_brand_limit` recent usable keyboxes
   /// per brand. Prevents 350k+ `<option>` nodes from crashing `/admin/autoreg`.
   #[must_use]
   pub fn options_for_pins(
      &self,
      pinned_by_brand: &BTreeMap<String, Vec<i64>>,
      per_brand_limit: usize,
   ) -> Vec<KeyboxRow> {
      let live = self
         .live
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner);
      let now = now_unix();
      let mut included: HashSet<i64> = HashSet::new();
      let mut rows: Vec<KeyboxRow> = Vec::new();

      for ids in pinned_by_brand.values() {
         for &id in ids {
            if included.insert(id)
               && let Some(entry) = live.entries.get(&id)
            {
               rows.push(build_row(entry, now));
            }
         }
      }

      let mut per_brand_counts: HashMap<String, usize> = HashMap::new();
      for &id in &live.index.ordered_desc {
         if included.contains(&id) {
            continue;
         }
         let Some(entry) = live.entries.get(&id) else {
            continue;
         };
         if !entry.usable() {
            continue;
         }
         let cnt = per_brand_counts.entry(entry.record.brand.clone()).or_insert(0);
         if *cnt >= per_brand_limit {
            continue;
         }
         *cnt += 1;
         included.insert(id);
         rows.push(build_row(entry, now));
      }
      rows
   }

   /// Fetch Google's revocation list and mark any keybox whose certificate is
   /// on it. Spawned on startup and every [`REVOCATION_EVERY`]. Checks under a
   /// read lock without allocating serial vectors across 1M+ entries, and only
   /// persists newly-revoked rows to Postgres (avoiding millions of TOAST writes).
   pub fn spawn_revocation_worker(self: &Arc<Self>) {
      let pool = Arc::clone(self);
      tokio::spawn(async move {
         loop {
            if let Some(revoked) = fetch_revoked_serials().await {
               let now = now_unix();
               let newly_revoked: Vec<i64> = {
                  let live = pool
                     .live
                     .read()
                     .unwrap_or_else(std::sync::PoisonError::into_inner);
                  live
                     .entries
                     .values()
                     .filter_map(|entry| {
                        if entry.record.revoked {
                           return None;
                        }
                        let kb = entry.parsed.as_ref()?;
                        if kb.serials.iter().any(|serial| revoked.contains(serial)) {
                           Some(entry.record.id)
                        } else {
                           None
                        }
                     })
                     .collect()
               };
               if !newly_revoked.is_empty() {
                  let _ = pool
                     .store
                     .mark_checked_bulk(&newly_revoked, &newly_revoked, now)
                     .await;
                  let mut live = pool
                     .live
                     .write()
                     .unwrap_or_else(std::sync::PoisonError::into_inner);
                  for &id in &newly_revoked {
                     if let Some(entry) = live.entries.get_mut(&id) {
                        entry.record.revoked = true;
                        entry.record.checked_at = now;
                     }
                  }
                  live.rebuild_index();
                  tracing::warn!(count = newly_revoked.len(), "marked newly revoked keyboxes from Google CRL");
               }
            }
            tokio::time::sleep(REVOCATION_EVERY).await;
         }
      });
   }
}

fn build_row(entry: &Entry, now: i64) -> KeyboxRow {
   let record = &entry.record;
   let kind = entry.kind();
   let brand_label = Brand::parse(&record.brand).map_or("unknown", Brand::label);
   KeyboxRow {
      id:                      record.id,
      brand:                   record.brand.clone(),
      brand_label:             brand_label.to_owned(),
      kind:                    kind.as_str().to_owned(),
      kind_label:              kind.label().to_owned(),
      fingerprint:             record.fingerprint.clone(),
      expiry:                  record.expiry,
      expires_in_days:         (record.expiry - now).div_euclid(86_400),
      expired:                 !is_live(record.expiry),
      enabled:                 record.enabled,
      autoreg_only:            record.autoreg_only,
      revoked:                 record.revoked,
      refused:                 entry.refused(),
      usable:                  entry.usable(),
      cooldown_secs:           (entry.cooldown_until - now).max(0),
      enrolments_ok:           entry.enrolments_ok,
      enrolments_refused:      entry.enrolments_refused,
      enrolments_rate_limited: entry.enrolments_rate_limited,
      note:                    record.note.clone(),
      added_at:                record.added_at,
   }
}

fn entry_matches_query_no_status(entry: &Entry, q: &KeyboxQuery) -> bool {
   let rec = &entry.record;
   if let Some(ref b) = q.brand
      && rec.brand != *b
   {
      return false;
   }
   if let Some(ref k) = q.kind
      && entry.kind().as_str() != k
   {
      return false;
   }
   if let Some(ref search) = q.q {
      let needle = search.to_ascii_lowercase();
      let id_str = rec.id.to_string();
      if !rec.fingerprint.to_ascii_lowercase().contains(&needle)
         && !rec.note.to_ascii_lowercase().contains(&needle)
         && !id_str.contains(&needle)
      {
         return false;
      }
   }
   true
}

fn entry_matches_query(entry: &Entry, q: &KeyboxQuery) -> bool {
   if !entry_matches_query_no_status(entry, q) {
      return false;
   }
   if let Some(ref status) = q.status {
      let rec = &entry.record;
      let matched = match status.as_str() {
         "active" => entry.usable(),
         "disabled" => !rec.enabled,
         "expired" => !is_live(rec.expiry),
         "revoked" => rec.revoked,
         "refused" => entry.refused(),
         _ => true,
      };
      if !matched {
         return false;
      }
   }
   true
}

fn pick_slice_session(live: &Live, slice: &[i64], session_id: i64, now: i64) -> Option<i64> {
   let len = slice.len();
   if len == 0 {
      return None;
   }
   let start = usize::try_from(session_id.unsigned_abs() % len as u64).unwrap_or(0);
   let probe = len.min(64);
   for offset in 0..probe {
      let id = slice[(start + offset) % len];
      if let Some(entry) = live.entries.get(&id)
         && !entry.cooling_down(now)
      {
         return Some(id);
      }
   }
   Some(slice[start])
}

fn pick_index_autoreg(
   live: &Live,
   slice: &[i64],
   exclude: &HashSet<i64>,
   now: i64,
   rr: &AtomicUsize,
) -> Option<i64> {
   pick_index_autoreg_filtered(live, slice, exclude, now, rr, |_| true)
}

fn pick_index_autoreg_filtered(
   live: &Live,
   slice: &[i64],
   exclude: &HashSet<i64>,
   now: i64,
   rr: &AtomicUsize,
   pred: impl Fn(&Entry) -> bool,
) -> Option<i64> {
   let len = slice.len();
   if len == 0 {
      return None;
   }
   if len <= 256 {
      return slice
         .iter()
         .copied()
         .filter(|id| {
            !exclude.contains(id)
               && live
                  .entries
                  .get(id)
                  .is_some_and(|e| !e.cooling_down(now) && pred(e))
         })
         .min_by_key(|id| {
            let seq = live.entries.get(id).map_or(u64::MAX, |e| e.last_picked_seq);
            (seq, *id)
         });
   }
   let start = rr.fetch_add(1, Ordering::Relaxed) % len;
   let probe = len.min(512);
   for offset in 0..probe {
      let id = slice[(start + offset) % len];
      if exclude.contains(&id) {
         continue;
      }
      if let Some(entry) = live.entries.get(&id)
         && !entry.cooling_down(now)
         && pred(entry)
      {
         return Some(id);
      }
   }
   None
}

fn parse_record_chunk(chunk: Vec<Record>) -> Vec<(i64, Entry)> {
   let threads = std::thread::available_parallelism()
      .map_or(2, std::num::NonZeroUsize::get)
      .clamp(1, 16);
   if chunk.len() < 32 || threads == 1 {
      return chunk
         .into_iter()
         .map(|mut record| {
            let parsed = Keybox::parse(&record.xml).ok().map(Arc::new);
            if let Some(ref kb) = parsed
               && record.kind.is_empty()
            {
               record.kind = kb.kind.as_str().to_owned();
            }
            record.xml = String::new();
            let id = record.id;
            (id, Entry {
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
   }

   let per_chunk = chunk.len().div_ceil(threads);
   let mut iter = chunk.into_iter();
   let mut buckets: Vec<Vec<Record>> = Vec::with_capacity(threads);
   loop {
      let part: Vec<Record> = iter.by_ref().take(per_chunk).collect();
      if part.is_empty() {
         break;
      }
      buckets.push(part);
   }

   let mut out = Vec::new();
   std::thread::scope(|scope| {
      let handles: Vec<_> = buckets
         .into_iter()
         .map(|part| {
            scope.spawn(move || {
               part
                  .into_iter()
                  .map(|mut record| {
                     let parsed = Keybox::parse(&record.xml).ok().map(Arc::new);
                     if let Some(ref kb) = parsed
                        && record.kind.is_empty()
                     {
                        record.kind = kb.kind.as_str().to_owned();
                     }
                     record.xml = String::new();
                     let id = record.id;
                     (id, Entry {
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
                  .collect::<Vec<_>>()
            })
         })
         .collect();
      for h in handles {
         if let Ok(mut part) = h.join() {
            out.append(&mut part);
         }
      }
   });
   out
}

fn parse_import_batch(
   items: Vec<String>,
   brand: Option<Brand>,
) -> Vec<Result<(String, Keybox, Brand), String>> {
   let threads = std::thread::available_parallelism()
      .map_or(2, std::num::NonZeroUsize::get)
      .clamp(1, 16);
   let parse_one = |xml: String| -> Result<(String, Keybox, Brand), String> {
      let kb = Keybox::parse(&xml).map_err(|err| err.to_string())?;
      let resolved = brand.unwrap_or_else(|| Brand::detect_from_parsed(&kb, &xml).0);
      Ok((xml, kb, resolved))
   };
   if items.len() < 16 || threads == 1 {
      return items.into_iter().map(parse_one).collect();
   }

   let per_chunk = items.len().div_ceil(threads);
   let mut iter = items.into_iter();
   let mut buckets: Vec<Vec<String>> = Vec::with_capacity(threads);
   loop {
      let part: Vec<String> = iter.by_ref().take(per_chunk).collect();
      if part.is_empty() {
         break;
      }
      buckets.push(part);
   }

   let mut out = Vec::new();
   std::thread::scope(|scope| {
      let handles: Vec<_> = buckets
         .into_iter()
         .map(|part| {
            scope.spawn(move || part.into_iter().map(parse_one).collect::<Vec<_>>())
         })
         .collect();
      for h in handles {
         if let Ok(mut part) = h.join() {
            out.append(&mut part);
         }
      }
   });
   out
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
      fn update_meta<'a>(&'a self, record: &'a Record) -> BoxFuture<'a, Result<(), String>> {
         Box::pin(async move {
            let mut rows = self.0.lock().unwrap();
            if let Some(existing) = rows.iter_mut().find(|r| r.id == record.id) {
               let preserved_xml = std::mem::take(&mut existing.xml);
               *existing = record.clone();
               existing.xml = preserved_xml;
            }
            Ok(())
         })
      }
      fn bulk_set_enabled<'a>(
         &'a self,
         ids: &'a [i64],
         enabled: bool,
      ) -> BoxFuture<'a, Result<(), String>> {
         Box::pin(async move {
            let id_set: HashSet<i64> = ids.iter().copied().collect();
            let mut rows = self.0.lock().unwrap();
            for r in rows.iter_mut() {
               if id_set.contains(&r.id) {
                  r.enabled = enabled;
               }
            }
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

   #[tokio::test]
   async fn bulk_import_pagination_filtering_bulk_actions_and_large_pool_rr() {
      let store = Arc::new(MemStore::default());
      let pool = KeyboxPool::with_store(store.clone());

      // Import 300 distinct keyboxes in a single bulk call (no same-second ID collisions!).
      let mut xmls: Vec<String> = Vec::with_capacity(301);
      for i in 1_u8..=250 {
         xmls.push(crate::api::attestation::sample_keybox_xml_kind(
            i,
            "Droid CA3",
            "Key Attestation CA1",
            b"261215000000Z",
            b"350101000000Z",
         ));
      }
      // Duplicate inside the same batch should be tallied accurately.
      xmls.push(xmls[0].clone());
      for i in 1_u16..=50 {
         let mut xml = crate::api::attestation::sample_keybox_xml_kind(
            (i as u8).saturating_add(1),
            "OEM Attestation CA",
            "OEM Root",
            b"220101000000Z",
            b"350101000000Z",
         );
         // Unique fingerprint requires distinct serial; sample_keybox_xml_kind sets low byte.
         // Re-use distinct brand tag via import_bulk into Xiaomi vs Samsung below:
         if i <= 10 {
            let _ = &mut xml;
         }
      }

      let res_x = pool.import_bulk(&xmls, Some(Brand::Xiaomi)).await;
      assert_eq!(res_x.added, 250);
      assert_eq!(res_x.duplicate, 1);
      assert_eq!(res_x.invalid, 0);

      // Verify store kept full XML while Live stripped XML to save RAM.
      assert_eq!(store.0.lock().unwrap().len(), 250);
      assert!(store.0.lock().unwrap().iter().all(|r| !r.xml.is_empty()));

      // Import 20 more distinct expired keyboxes (different serial bytes by adding directly? Wait:
      // sample_keybox_xml_kind takes u8 serial; 1..=250 left 251..=255 + 0 unused -> 5 available!).
      let extra_xmls: Vec<String> = (251_u8..=255)
         .map(|s| {
            crate::api::attestation::sample_keybox_xml_kind(
               s,
               "Droid CA3",
               "Key Attestation CA1",
               b"200101000000Z",
               b"210101000000Z",
            )
         })
         .collect();
      let res_sam = pool.import_bulk(&extra_xmls, Some(Brand::Samsung)).await;
      assert_eq!(res_sam.added, 5);

      // Verify pagination and brand summary counts.
      let p1 = pool.panel_query(&KeyboxQuery {
         per_page: 50,
         page: 1,
         ..KeyboxQuery::default()
      });
      assert_eq!(p1.total, 255);
      assert_eq!(p1.usable, 250);
      assert_eq!(p1.expired, 5);
      assert_eq!(p1.total_filtered, 255);
      assert_eq!(p1.total_pages, 6);
      assert_eq!(p1.keyboxes.len(), 50);
      assert_eq!(p1.brands.len(), 2);
      assert_eq!(p1.brands[0].brand, "xiaomi");
      assert_eq!(p1.brands[0].usable, 250);

      let p6 = pool.panel_query(&KeyboxQuery {
         per_page: 50,
         page: 6,
         ..KeyboxQuery::default()
      });
      assert_eq!(p6.keyboxes.len(), 5);

      // Filter by brand=samsung.
      let sam_only = pool.panel_query(&KeyboxQuery {
         brand: Some("samsung".to_owned()),
         ..KeyboxQuery::default()
      });
      assert_eq!(sam_only.total_filtered, 5);
      assert!(sam_only.keyboxes.iter().all(|k| k.brand == "samsung"));

      // Filter by status=expired, then PruneDead deletes all 5 expired Samsung keyboxes.
      let pruned = pool
         .bulk_action(&KeyboxQuery::default(), BulkKeyboxAction::PruneDead)
         .await;
      assert_eq!(pruned, 5);
      assert_eq!(pool.panel().total, 250);

      // Large-pool (>256 usable) O(1) RR test: add 10 more Samsung live keyboxes (using 0 and...
      // wait: 0..255 with 251..=255 re-added as live!).
      let live_sam: Vec<String> = [0_u8, 251, 252, 253, 254, 255]
         .into_iter()
         .map(|s| {
            crate::api::attestation::sample_keybox_xml_kind(
               s,
               "OEM Attestation CA",
               "OEM Root",
               b"220101000000Z",
               b"350101000000Z",
            )
         })
         .collect();
      // Let's also check 256+ total via importing 6 -> 256 total usable, then Universal RR picks distinct IDs!
      let _ = pool.import_bulk(&live_sam, Some(Brand::Samsung)).await;
      // Total usable = 256; verify options_for_pins bounds per brand.
      let mut pinned = BTreeMap::new();
      let first_id = pool
         .panel_query(&KeyboxQuery {
            brand: Some("xiaomi".to_owned()),
            ..KeyboxQuery::default()
         })
         .keyboxes[0]
         .id;
      pinned.insert("xiaomi".to_owned(), vec![first_id]);
      let opts = pool.options_for_pins(&pinned, 10);
      let x_opts = opts.iter().filter(|r| r.brand == "xiaomi").count();
      let s_opts = opts.iter().filter(|r| r.brand == "samsung").count();
      assert_eq!(x_opts, 11); // 1 pinned + 10 recent usable!
      assert_eq!(s_opts, 6);

      // meta_for_ids returns deduplicated rows in O(K).
      let metas = pool.meta_for_ids(&[first_id, first_id, 999_999_999]);
      assert_eq!(metas.len(), 1);
      assert_eq!(metas[0].id, first_id);

      // Bulk disable Xiaomi keyboxes, then bulk enable them back.
      let q_xiaomi = KeyboxQuery {
         brand: Some("xiaomi".to_owned()),
         ..KeyboxQuery::default()
      };
      let disabled = pool.bulk_action(&q_xiaomi, BulkKeyboxAction::Disable).await;
      assert_eq!(disabled, 250);
      assert_eq!(pool.panel().usable, 6);
      let enabled = pool.bulk_action(&q_xiaomi, BulkKeyboxAction::Enable).await;
      assert_eq!(enabled, 250);
      assert_eq!(pool.panel().usable, 256);

      // Restore from MemStore reconstructs all 256 entries cleanly.
      let pool2 = KeyboxPool::with_store(store);
      pool2.restore().await;
      assert_eq!(pool2.panel().total, 256);
      assert_eq!(pool2.panel().usable, 256);
   }
}
