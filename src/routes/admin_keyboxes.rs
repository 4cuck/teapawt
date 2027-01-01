//! The Android keyboxes page, `/admin/stats/keyboxes`, and the administrator
//! actions on it (submit, enable, disable, delete). The raw keybox XML holds a
//! private key: it is accepted on submit and never rendered or returned.

use std::{
   future::Future,
   io::{
      BufReader,
      Read as _,
      Seek as _,
      SeekFrom,
      Write as _,
   },
   sync::Arc,
};

use axum::{
   Json,
   Router,
   body::to_bytes,
   extract::{
      Request,
      State,
   },
   http::{
      HeaderMap,
      StatusCode,
   },
   response::{
      Html,
      IntoResponse as _,
      Response,
   },
   routing::{
      get,
      post,
   },
};
use axum_extra::extract::CookieJar;
use futures_util::StreamExt as _;
use serde::{
   Deserialize,
   Serialize,
};

use super::import::{
   administrator,
   cross_origin,
};
use crate::{
   AppState,
   api::attestation::Brand,
   keyboxes::{
      BulkImport,
      BulkKeyboxAction,
      Imported,
      KeyboxPool,
      KeyboxQuery,
   },
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats as view,
};

/// A keybox XML with a full certificate chain is a few KiB; leave headroom.
const MAX_JSON_BYTES: usize = 128 * 1024;
/// The bulk upload accepts many keybox files at once (chunked browser uploads
/// or larger JSON batches).
const MAX_BULK_BYTES: usize = 512 * 1024 * 1024;
/// Max streamed archive size (`.tar`, `.tar.gz`, `.tgz`, `.tar.zst`) — spooled
/// directly to a temp file so memory stays minimal.
const MAX_ARCHIVE_BYTES: u64 = 3 * 1024 * 1024 * 1024;
/// Number of extracted XML files imported per batch.
const ARCHIVE_IMPORT_BATCH: usize = 1_500;

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn origin(&self) -> String;
   fn theme(&self, jar: &CookieJar) -> String;
   fn keyboxes(&self) -> &Arc<KeyboxPool>;
}

impl Backend for AppState {
   async fn administrator(&self, jar: &CookieJar) -> bool {
      administrator(self, jar).await
   }

   fn origin(&self) -> String {
      current_origin(self.config.url_prefix())
   }

   fn theme(&self, jar: &CookieJar) -> String {
      Prefs::from_cookies(jar, &self.config).theme
   }

   fn keyboxes(&self) -> &Arc<KeyboxPool> {
      self.api.keyboxes()
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route("/admin/stats/keyboxes", get(page::<B>))
      .route("/admin/stats/keyboxes/data", get(data::<B>))
      .route("/admin/stats/keyboxes/submit", post(submit::<B>))
      .route("/admin/stats/keyboxes/submit-bulk", post(submit_bulk::<B>))
      .route("/admin/stats/keyboxes/submit-archive", post(submit_archive::<B>))
      .route("/admin/stats/keyboxes/bulk-action", post(bulk_action::<B>))
      .route("/admin/stats/keyboxes/enable", post(enable::<B>))
      .route("/admin/stats/keyboxes/disable", post(disable::<B>))
      .route("/admin/stats/keyboxes/role", post(role::<B>))
      .route("/admin/stats/keyboxes/reset", post(reset::<B>))
      .route("/admin/stats/keyboxes/delete", post(delete::<B>))
}

#[derive(Serialize)]
struct Done {
   ok:      bool,
   message: String,
   #[serde(skip_serializing_if = "Option::is_none")]
   added:   Option<usize>,
   #[serde(skip_serializing_if = "Option::is_none")]
   duplicate: Option<usize>,
   #[serde(skip_serializing_if = "Option::is_none")]
   invalid: Option<usize>,
}

fn done(message: impl Into<String>) -> Response {
   Json(Done {
      ok:        true,
      message:   message.into(),
      added:     None,
      duplicate: None,
      invalid:   None,
   })
   .into_response()
}

fn done_bulk(message: impl Into<String>, tally: &BulkImport) -> Response {
   Json(Done {
      ok:        true,
      message:   message.into(),
      added:     Some(tally.added),
      duplicate: Some(tally.duplicate),
      invalid:   Some(tally.invalid),
   })
   .into_response()
}

fn refused(status: StatusCode, message: impl Into<String>) -> Response {
   (status, message.into()).into_response()
}

async fn turned_away<B: Backend>(
   state: &B,
   jar: &CookieJar,
   headers: &HeaderMap,
) -> Option<Response> {
   if cross_origin(headers, &state.origin()) {
      return Some(refused(
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      ));
   }
   if !state.administrator(jar).await {
      return Some(StatusCode::FORBIDDEN.into_response());
   }
   None
}

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   let query = KeyboxQuery::from_uri(request.uri());
   let panel = state.keyboxes().panel_query(&query);
   Html(view::keyboxes_page(&theme, &panel, &query).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   let query = KeyboxQuery::from_uri(request.uri());
   Json(state.keyboxes().panel_query(&query)).into_response()
}

#[derive(Deserialize)]
struct Submission {
   #[serde(default)]
   brand: String,
   xml:   String,
}

async fn submit<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(submission) = serde_json::from_slice::<Submission>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with a brand and keybox XML.",
      );
   };
   let xml = submission.xml.trim();
   if xml.is_empty() {
      return refused(
         StatusCode::BAD_REQUEST,
         "Paste an AndroidAttestation keybox XML.",
      );
   }
   let raw_brand = submission.brand.trim();
   let (brand, auto_note) = if raw_brand.is_empty() || raw_brand.eq_ignore_ascii_case("auto") {
      let (detected, explicit) = Brand::detect_from_xml(xml);
      let tag = if explicit { "auto-detected" } else { "assigned from generic chain" };
      (detected, Some(tag))
   } else if let Some(b) = Brand::parse(raw_brand) {
      (b, None)
   } else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Choose a device brand or Auto-detect from the list.",
      );
   };
   match state.keyboxes().import(xml, brand).await {
      Ok(Imported::Added) => {
         let msg = match auto_note {
            Some(note) => format!("{} keybox added ({note}).", brand.label()),
            None => format!("{} keybox added.", brand.label()),
         };
         done(msg)
      },
      Ok(Imported::Duplicate) => {
         refused(
            StatusCode::CONFLICT,
            "That keybox is already submitted (same certificate serial).",
         )
      },
      Err(message) => refused(StatusCode::BAD_REQUEST, message),
   }
}

#[derive(Deserialize)]
struct BulkSubmission {
   #[serde(default)]
   brand: String,
   /// One entry per uploaded file; each may itself pack several `<Keybox>`
   /// blocks (split server-side).
   xmls:  Vec<String>,
}

/// Bulk import: accept many keybox XML files at once. Each is auto-detected (or
/// tagged with one chosen brand), split if it packs several keyboxes, and
/// imported. Returns an added / duplicate / invalid summary.
async fn submit_bulk<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_BULK_BYTES).await else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Could not read the upload (is it over 512 MB?).",
      );
   };
   let Ok(submission) = serde_json::from_slice::<BulkSubmission>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with a brand and an xmls array.",
      );
   };
   if submission.xmls.is_empty() {
      return refused(StatusCode::BAD_REQUEST, "Select one or more keybox XML files.");
   }
   let raw_brand = submission.brand.trim();
   let brand = if raw_brand.is_empty() || raw_brand.eq_ignore_ascii_case("auto") {
      None
   } else if let Some(b) = Brand::parse(raw_brand) {
      Some(b)
   } else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Choose a device brand or Auto-detect from the list.",
      );
   };
   let tally = state.keyboxes().import_bulk(&submission.xmls, brand).await;
   let mut msg = format!(
      "{} added, {} duplicate, {} invalid (from {} file(s)).",
      tally.added,
      tally.duplicate,
      tally.invalid,
      submission.xmls.len()
   );
   if !tally.errors.is_empty() {
      msg.push_str(" e.g. ");
      msg.push_str(&tally.errors.join("; "));
   }
   done_bulk(msg, &tally)
}

#[derive(Deserialize)]
struct BulkManageBody {
   action: BulkKeyboxAction,
   #[serde(default)]
   brand:  Option<String>,
   #[serde(default)]
   kind:   Option<String>,
   #[serde(default)]
   status: Option<String>,
   #[serde(default)]
   q:      Option<String>,
}

/// Bulk-enable, bulk-disable, reset cooldowns, prune expired/revoked/refused,
/// or delete all keyboxes matching the active filter.
async fn bulk_action<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(req) = serde_json::from_slice::<BulkManageBody>(&body) else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with bulk action and optional filters.",
      );
   };
   let query = KeyboxQuery {
      brand:    req
         .brand
         .as_deref()
         .filter(|b| !b.is_empty() && !b.eq_ignore_ascii_case("all"))
         .and_then(Brand::parse)
         .map(|b| b.as_str().to_owned()),
      kind:     req
         .kind
         .as_deref()
         .map(str::to_ascii_lowercase)
         .filter(|k| matches!(k.as_str(), "hardware" | "rkp")),
      status:   req
         .status
         .as_deref()
         .map(str::to_ascii_lowercase)
         .filter(|s| matches!(s.as_str(), "active" | "disabled" | "expired" | "revoked" | "refused")),
      q:        req
         .q
         .as_deref()
         .map(str::trim)
         .filter(|s| !s.is_empty())
         .map(|s| s.chars().take(80).collect()),
      page:     1,
      per_page: 50,
   };
   let count = state.keyboxes().bulk_action(&query, req.action).await;
   let verb = match req.action {
      BulkKeyboxAction::Enable => "enabled",
      BulkKeyboxAction::Disable => "disabled",
      BulkKeyboxAction::Reset => "reset",
      BulkKeyboxAction::PruneDead => "pruned (expired/revoked/refused deleted)",
      BulkKeyboxAction::Delete => "deleted",
   };
   done(format!("{count} keybox(es) {verb}."))
}

/// Stream a `.tar`, `.tar.gz`/`.tgz`, `.tar.zst`, or packed `.xml` upload directly
/// to a temp file and import all contained `.xml` keyboxes in chunks.
async fn submit_archive<B: Backend>(
   State(state): State<B>,
   jar: CookieJar,
   request: Request,
) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let mut raw_brand = String::new();
   if let Some(qs) = request.uri().query() {
      for (k, v) in form_urlencoded::parse(qs.as_bytes()) {
         if k == "brand" {
            raw_brand = v.trim().to_owned();
         }
      }
   }
   let brand = if raw_brand.is_empty() || raw_brand.eq_ignore_ascii_case("auto") {
      None
   } else if let Some(b) = Brand::parse(&raw_brand) {
      Some(b)
   } else {
      return refused(
         StatusCode::BAD_REQUEST,
         "Choose a device brand or Auto-detect from the list.",
      );
   };

   let Ok(mut tmp) = tempfile::tempfile() else {
      return refused(StatusCode::INTERNAL_SERVER_ERROR, "Could not allocate temp upload file.");
   };

   let mut stream = request.into_body().into_data_stream();
   let mut total_bytes: u64 = 0;
   while let Some(chunk_res) = stream.next().await {
      let Ok(chunk) = chunk_res else {
         return refused(StatusCode::BAD_REQUEST, "Upload stream interrupted.");
      };
      total_bytes = total_bytes.saturating_add(chunk.len() as u64);
      if total_bytes > MAX_ARCHIVE_BYTES {
         return refused(StatusCode::PAYLOAD_TOO_LARGE, "Archive exceeds 3 GB upload limit.");
      }
      if tmp.write_all(&chunk).is_err() {
         return refused(StatusCode::INTERNAL_SERVER_ERROR, "Failed writing archive chunk.");
      }
   }
   if total_bytes == 0 {
      return refused(StatusCode::BAD_REQUEST, "Uploaded archive was empty.");
   }
   if tmp.flush().is_err() || tmp.seek(SeekFrom::Start(0)).is_err() {
      return refused(StatusCode::INTERNAL_SERVER_ERROR, "Failed preparing uploaded archive.");
   }

   let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<String>>(2);
   let extract_task = tokio::task::spawn_blocking(move || extract_archive_batches(tmp, &tx));

   let mut combined = BulkImport::default();
   let mut archive_files = 0usize;
   while let Some(batch) = rx.recv().await {
      archive_files += batch.len();
      let res = state.keyboxes().import_bulk(&batch, brand).await;
      combined.added += res.added;
      combined.duplicate += res.duplicate;
      combined.invalid += res.invalid;
      for err in res.errors {
         if combined.errors.len() < 3 && !combined.errors.contains(&err) {
            combined.errors.push(err);
         }
      }
   }

   if let Ok(Err(err)) = extract_task.await {
      return refused(StatusCode::BAD_REQUEST, err);
   }
   if archive_files == 0 && combined.added == 0 && combined.duplicate == 0 && combined.invalid == 0 {
      return refused(
         StatusCode::BAD_REQUEST,
         "Archive contained no readable keybox .xml entries.",
      );
   }
   let mut msg = format!(
      "{} added, {} duplicate, {} invalid (from {} file(s) in archive).",
      combined.added, combined.duplicate, combined.invalid, archive_files
   );
   if !combined.errors.is_empty() {
      msg.push_str(" e.g. ");
      msg.push_str(&combined.errors.join("; "));
   }
   done_bulk(msg, &combined)
}

fn extract_archive_batches(
   mut file: std::fs::File,
   tx: &tokio::sync::mpsc::Sender<Vec<String>>,
) -> Result<(), String> {
   let mut magic = [0_u8; 4];
   let n = file.read(&mut magic).map_err(|e| format!("read archive header: {e}"))?;
   file
      .seek(SeekFrom::Start(0))
      .map_err(|e| format!("seek archive start: {e}"))?;

   let reader = BufReader::with_capacity(256 * 1024, file);
   if n >= 2 && magic[0] == 0x1f && magic[1] == 0x8b {
      let mut gz = flate2::read::GzDecoder::new(reader);
      stream_tar_or_xml(&mut gz, tx)
   } else if n >= 4 && magic == [0x28, 0xb5, 0x2f, 0xfd] {
      let mut zst = zstd::stream::read::Decoder::new(reader)
         .map_err(|e| format!("invalid zstd stream: {e}"))?;
      stream_tar_or_xml(&mut zst, tx)
   } else {
      let mut buf = reader;
      stream_tar_or_xml(&mut buf, tx)
   }
}

fn stream_tar_or_xml(
   reader: &mut dyn std::io::Read,
   tx: &tokio::sync::mpsc::Sender<Vec<String>>,
) -> Result<(), String> {
   let mut first_hdr = [0_u8; 512];
   let first_read = read_exact_or_eof(reader, &mut first_hdr)?;
   if first_read == 0 {
      return Ok(());
   }
   // Detect plain XML file uploaded directly to archive endpoint.
   let is_ustar = first_read == 512 && (&first_hdr[257..262] == b"ustar" || tar_checksum_ok(&first_hdr));
   if !is_ustar {
      let mut full = Vec::with_capacity(first_read + 4096);
      full.extend_from_slice(&first_hdr[..first_read]);
      reader
         .read_to_end(&mut full)
         .map_err(|e| format!("read uploaded xml: {e}"))?;
      if let Ok(text) = String::from_utf8(full) {
         let _ = tx.blocking_send(vec![text]);
      }
      return Ok(());
   }

   let mut batch: Vec<String> = Vec::with_capacity(ARCHIVE_IMPORT_BATCH);
   let mut hdr = first_hdr;
   let mut next_long_name: Option<String> = None;

   loop {
      if hdr.iter().all(|&b| b == 0) {
         break;
      }
      let size = parse_tar_octal(&hdr[124..136])?;
      let typeflag = hdr[156];
      let name = if let Some(long_name) = next_long_name.take() {
         long_name
      } else {
         tar_entry_name(&hdr)
      };

      let pad = (512 - (size % 512)) % 512;
      if typeflag == b'L' || typeflag == b'x' {
         // GNU longname (`L`) or PAX extended header (`x`, skipped)
         let cap = usize::try_from(size.min(64 * 1024)).unwrap_or(0);
         let mut meta = vec![0_u8; cap];
         read_exact_len(reader, &mut meta)?;
         skip_exact(reader, size - cap as u64 + pad)?;
         if typeflag == b'L'
            && let Ok(s) = String::from_utf8(meta)
         {
            next_long_name = Some(s.trim_end_matches('\0').to_owned());
         }
      } else if matches!(typeflag, b'0' | b'\0') {
         let lower_name = name.to_ascii_lowercase();
         let want = (lower_name.ends_with(".xml") || lower_name.ends_with(".txt"))
            && !lower_name.contains("/._")
            && !lower_name.starts_with("._")
            && size > 0
            && size <= 8 * 1024 * 1024;
         if want {
            let sz = usize::try_from(size).unwrap_or(0);
            let mut content = vec![0_u8; sz];
            read_exact_len(reader, &mut content)?;
            skip_exact(reader, pad)?;
            if let Ok(text) = String::from_utf8(content)
               && !text.trim().is_empty()
            {
               batch.push(text);
               if batch.len() >= ARCHIVE_IMPORT_BATCH {
                  let to_send = std::mem::replace(&mut batch, Vec::with_capacity(ARCHIVE_IMPORT_BATCH));
                  if tx.blocking_send(to_send).is_err() {
                     return Ok(());
                  }
               }
            }
         } else {
            skip_exact(reader, size + pad)?;
         }
      } else {
         skip_exact(reader, size + pad)?;
      }

      let n = read_exact_or_eof(reader, &mut hdr)?;
      if n == 0 {
         break;
      }
      if n < 512 {
         break;
      }
   }

   if !batch.is_empty() {
      let _ = tx.blocking_send(batch);
   }
   Ok(())
}

fn read_exact_or_eof(reader: &mut dyn std::io::Read, buf: &mut [u8]) -> Result<usize, String> {
   let mut pos = 0;
   while pos < buf.len() {
      match reader.read(&mut buf[pos..]) {
         Ok(0) => break,
         Ok(n) => pos += n,
         Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
         Err(e) => return Err(format!("archive read failed: {e}")),
      }
   }
   Ok(pos)
}

fn read_exact_len(reader: &mut dyn std::io::Read, buf: &mut [u8]) -> Result<(), String> {
   let n = read_exact_or_eof(reader, buf)?;
   if n < buf.len() {
      return Err("unexpected end of tar archive".to_owned());
   }
   Ok(())
}

fn skip_exact(reader: &mut dyn std::io::Read, mut n: u64) -> Result<(), String> {
   let mut sink = [0_u8; 8192];
   while n > 0 {
      let take = usize::try_from(n.min(sink.len() as u64)).unwrap_or(sink.len());
      let got = reader
         .read(&mut sink[..take])
         .map_err(|e| format!("archive skip failed: {e}"))?;
      if got == 0 {
         break;
      }
      n -= got as u64;
   }
   Ok(())
}

fn tar_checksum_ok(hdr: &[u8; 512]) -> bool {
   let Ok(expected) = parse_tar_octal(&hdr[148..156]) else {
      return false;
   };
   let mut sum: u64 = 0;
   for (i, &b) in hdr.iter().enumerate() {
      sum += if (148..156).contains(&i) { 32 } else { u64::from(b) };
   }
   sum == expected
}

fn parse_tar_octal(bytes: &[u8]) -> Result<u64, String> {
   if !bytes.is_empty() && (bytes[0] & 0x80) != 0 {
      // GNU base-256 size extension
      let mut v = u64::from(bytes[0] & 0x7f);
      for &b in &bytes[1..] {
         v = (v << 8) | u64::from(b);
      }
      return Ok(v);
   }
   let s = std::str::from_utf8(bytes)
      .unwrap_or("")
      .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace());
   if s.is_empty() {
      return Ok(0);
   }
   u64::from_str_radix(s, 8).map_err(|_| "corrupt tar header size".to_owned())
}

fn tar_entry_name(hdr: &[u8; 512]) -> String {
   fn cstr(slice: &[u8]) -> &str {
      let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
      std::str::from_utf8(&slice[..end]).unwrap_or("")
   }
   let name = cstr(&hdr[0..100]);
   let prefix = cstr(&hdr[345..500]);
   if prefix.is_empty() {
      name.to_owned()
   } else {
      format!("{prefix}/{name}")
   }
}

#[derive(Deserialize)]
struct KeyboxAction {
   id: i64,
}

async fn keybox_action<B: Backend>(
   state: &B,
   jar: &CookieJar,
   request: Request,
) -> Result<i64, Response> {
   if let Some(response) = turned_away(state, jar, request.headers()).await {
      return Err(response);
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return Err(refused(
         StatusCode::BAD_REQUEST,
         "Could not read request body.",
      ));
   };
   let Ok(action) = serde_json::from_slice::<KeyboxAction>(&body) else {
      return Err(refused(
         StatusCode::BAD_REQUEST,
         "Expected JSON with a keybox id.",
      ));
   };
   Ok(action.id)
}

async fn enable<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match keybox_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.keyboxes().set_enabled(id, true).await {
      done("Keybox enabled.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such keybox.")
   }
}

async fn disable<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match keybox_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.keyboxes().set_enabled(id, false).await {
      done("Keybox disabled. Accounts using it now attest through another, or omit the header.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such keybox.")
   }
}

#[derive(Deserialize)]
struct KeyboxRoleAction {
   id:           i64,
   autoreg_only: bool,
}

async fn role<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   if let Some(response) = turned_away(&state, &jar, request.headers()).await {
      return response;
   }
   let Ok(body) = to_bytes(request.into_body(), MAX_JSON_BYTES).await else {
      return refused(StatusCode::BAD_REQUEST, "Could not read request body.");
   };
   let Ok(action) = serde_json::from_slice::<KeyboxRoleAction>(&body) else {
      return refused(StatusCode::BAD_REQUEST, "Expected JSON with id and autoreg_only.");
   };
   if state.keyboxes().set_autoreg_only(action.id, action.autoreg_only).await {
      if action.autoreg_only {
         done("Keybox reserved for autoreg and accounts created with it.")
      } else {
         done("Keybox shared with all Android calls.")
      }
   } else {
      refused(StatusCode::NOT_FOUND, "No such keybox.")
   }
}

async fn reset<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match keybox_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.keyboxes().reset_health(id) {
      done("Keybox refusal and 429 cooldown counters reset.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such keybox.")
   }
}

async fn delete<B: Backend>(State(state): State<B>, jar: CookieJar, request: Request) -> Response {
   let id = match keybox_action(&state, &jar, request).await {
      Ok(id) => id,
      Err(response) => return response,
   };
   if state.keyboxes().remove(id).await {
      done("Keybox deleted.")
   } else {
      refused(StatusCode::NOT_FOUND, "No such keybox.")
   }
}

#[cfg(test)]
mod tests {
   use std::sync::Mutex as StdMutex;

   use axum::body::Body;
   use flate2::{
      Compression,
      write::GzEncoder,
   };
   use futures_core::future::BoxFuture;
   use tower::ServiceExt as _;

   use super::*;
   use crate::keyboxes::{
      KeyboxStore,
      Record,
   };

   #[derive(Default)]
   struct RouteMemStore(StdMutex<Vec<Record>>);
   impl KeyboxStore for RouteMemStore {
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

   #[derive(Clone)]
   struct TestBackend {
      pool: Arc<KeyboxPool>,
   }

   impl Backend for TestBackend {
      async fn administrator(&self, _jar: &CookieJar) -> bool {
         true
      }
      fn origin(&self) -> String {
         "http://127.0.0.1:8080".to_owned()
      }
      fn theme(&self, _jar: &CookieJar) -> String {
         "black".to_owned()
      }
      fn keyboxes(&self) -> &Arc<KeyboxPool> {
         &self.pool
      }
   }

   fn build_ustar_entry(name: &str, data: &[u8]) -> Vec<u8> {
      let mut hdr = [0_u8; 512];
      let nb = name.as_bytes();
      let nlen = nb.len().min(100);
      hdr[..nlen].copy_from_slice(&nb[..nlen]);
      hdr[100..108].copy_from_slice(b"0000644\0");
      hdr[108..116].copy_from_slice(b"0000000\0");
      hdr[116..124].copy_from_slice(b"0000000\0");
      let sz = format!("{:011o}\0", data.len());
      hdr[124..136].copy_from_slice(sz.as_bytes());
      hdr[136..148].copy_from_slice(b"00000000000\0");
      hdr[148..156].fill(b' ');
      hdr[156] = b'0';
      hdr[257..263].copy_from_slice(b"ustar\0");
      hdr[263..265].copy_from_slice(b"00");
      let sum: u32 = hdr.iter().map(|&b| u32::from(b)).sum();
      let chk = format!("{:06o}\0 ", sum);
      hdr[148..156].copy_from_slice(chk.as_bytes());

      let mut out = Vec::with_capacity(512 + data.len() + 512);
      out.extend_from_slice(&hdr);
      out.extend_from_slice(data);
      let rem = data.len() % 512;
      if rem != 0 {
         out.resize(out.len() + (512 - rem), 0);
      }
      out
   }

   #[tokio::test]
   async fn archive_upload_pagination_and_bulk_action_routes_work() {
      let pool = KeyboxPool::with_store(Arc::new(RouteMemStore::default()));
      let app = routes::<TestBackend>().with_state(TestBackend { pool: pool.clone() });

      // Build a gzipped tar archive containing two distinct XML keyboxes + a non-XML file.
      let xml1 = crate::api::attestation::sample_keybox_xml_kind(
         0x41,
         "Droid CA3",
         "Key Attestation CA1",
         b"261215000000Z",
         b"350101000000Z",
      );
      let xml2 = crate::api::attestation::sample_keybox_xml_kind(
         0x42,
         "Droid CA3",
         "Key Attestation CA1",
         b"261215000000Z",
         b"350101000000Z",
      );
      let mut tar = Vec::new();
      tar.extend_from_slice(&build_ustar_entry("Xiaomi-RKP/keybox_0001.xml", xml1.as_bytes()));
      tar.extend_from_slice(&build_ustar_entry("Xiaomi-RKP/keybox_0002.xml", xml2.as_bytes()));
      tar.extend_from_slice(&build_ustar_entry("Xiaomi-RKP/README.md", b"ignored"));
      tar.resize(tar.len() + 1024, 0);

      let mut enc = GzEncoder::new(Vec::new(), Compression::default());
      std::io::Write::write_all(&mut enc, &tar).unwrap();
      let tgz = enc.finish().unwrap();

      let resp = app
         .clone()
         .oneshot(
            Request::builder()
               .method("POST")
               .uri("/admin/stats/keyboxes/submit-archive?brand=xiaomi")
               .header("origin", "http://127.0.0.1:8080")
               .body(Body::from(tgz))
               .unwrap(),
         )
         .await
         .unwrap();
      assert_eq!(resp.status(), StatusCode::OK);
      let body = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
      let val: serde_json::Value = serde_json::from_slice(&body).unwrap();
      assert_eq!(val["added"], 2);

      // Query filtered page.
      let page_resp = app
         .clone()
         .oneshot(
            Request::builder()
               .method("GET")
               .uri("/admin/stats/keyboxes/data?brand=xiaomi&per_page=10&page=1")
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();
      assert_eq!(page_resp.status(), StatusCode::OK);
      let page_val: serde_json::Value =
         serde_json::from_slice(&to_bytes(page_resp.into_body(), 1024 * 1024).await.unwrap()).unwrap();
      assert_eq!(page_val["total"], 2);
      assert_eq!(page_val["total_filtered"], 2);

      // Bulk disable xiaomi keyboxes via JSON endpoint.
      let bulk_resp = app
         .oneshot(
            Request::builder()
               .method("POST")
               .uri("/admin/stats/keyboxes/bulk-action")
               .header("origin", "http://127.0.0.1:8080")
               .header("content-type", "application/json")
               .body(Body::from(r#"{"action":"disable","brand":"xiaomi"}"#))
               .unwrap(),
         )
         .await
         .unwrap();
      assert_eq!(bulk_resp.status(), StatusCode::OK);
      assert_eq!(pool.panel().usable, 0);
      assert_eq!(pool.panel().disabled, 2);
   }
}
