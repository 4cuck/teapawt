//! Temporary ad settings, format pacing, and API helpers.
//!
//! `[ads]` in `config/teapot.toml` sets the starting values. An operator can
//! switch intensity presets, toggle individual formats (In-Page Push,
//! Interstitial, Lightbox, Pop/PopUnder, Anti-AdBlock Pop), tune per-format
//! cooldowns and delays, configure per-domain tag IDs across all 7 domains,
//! manage verification meta/files, or pull live revenue reports on
//! `/admin/stats/ads` without a restart. Saved changes live in Postgres and
//! take precedence over the file until reset.
//!
//! HTML pages never inline third-party ad markup directly: instead, eligible
//! non-exempt pages include `<script src="/.ads/loader.js" defer>`. Because
//! `/.ads/*` bypasses Cloudflare's HTML cache, cached pages keep protecting X
//! account quota while signed-in Search Pass holders, whitelisted IPs, admins,
//! and verified crawlers always receive an empty `/* ad-free */` script.

use std::{
   collections::BTreeSet,
   env,
   future::Future,
   sync::{
      Arc,
      LazyLock,
      PoisonError,
      RwLock,
   },
   time::Duration,
};

use serde::Serialize;
use serde_json::Value;
use time::OffsetDateTime;
use tokio::{
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::config::{
   AdsConfig,
   DomainAdsConfig,
   is_safe_verification_filename,
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const START_PATIENCE: Duration = Duration::from_secs(5);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS ad_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
";

static ADS_HTTP: LazyLock<reqwest::Client> = LazyLock::new(|| {
   reqwest::Client::builder()
      .timeout(Duration::from_secs(12))
      .build()
      .expect("ads http client")
});

/// Per-request ad context read by `PageLayout::render`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PageAdContext {
   /// Whether `<script src="/.ads/loader.js" defer>` should be emitted.
   pub include_loader:    bool,
   /// Meta element name for site-ownership verification, when configured.
   pub verification_meta_name: Option<String>,
   /// Content for that meta element on the current domain.
   pub verification_meta: Option<String>,
}

tokio::task_local! {
   static PAGE_AD_CONTEXT: PageAdContext;
}

/// Run `fut` with `context` visible to [`current_page_context`].
pub async fn scope_page_context<F: Future>(context: PageAdContext, fut: F) -> F::Output {
   PAGE_AD_CONTEXT.scope(context, fut).await
}

/// Ad context for the current request, or disabled defaults outside a request.
#[must_use]
pub fn current_page_context() -> PageAdContext {
   PAGE_AD_CONTEXT
      .try_with(Clone::clone)
      .unwrap_or_default()
}

/// Paths that must never include the ad loader or relaxed ad CSP.
///
/// Search Pass pages (`/search-pass*`), donation checkouts, admin panels,
/// settings, static/about/contact pages, embeds, JSON API, RSS feeds, and
/// internal endpoints stay completely ad-free.
#[must_use]
pub fn is_exempt_path(path: &str) -> bool {
   const EXACT: &[&str] = &[
      "/search-pass",
      "/accounts",
      "/donate",
      "/admin",
      "/import",
      "/import/admin",
      "/settings",
      "/saveprefs",
      "/resetprefs",
      "/enablemp4",
      "/contact",
      "/support",
      "/about",
      "/help",
      "/api",
      "/embed",
      "/mcp",
      "/a2a",
      "/llms.txt",
      "/robots.txt",
      "/sitemap.xml",
      "/opensearch",
      "/opensearch.xml",
      "/site.webmanifest",
      "/pool-counts",
   ];
   const PREFIXES: &[&str] = &[
      "/search-pass/",
      "/accounts/",
      "/donate/",
      "/admin/",
      "/import/",
      "/embed/",
      "/api/",
      "/.ads/",
      "/.",
      "/pic/",
      "/video/",
      "/gif/",
      "/css/",
      "/js/",
      "/fonts/",
      "/public/",
      "/md/",
      "/sitemap-",
      "/favicon",
      "/logo.",
      "/apple-touch-icon",
      "/android-chrome-",
   ];
   EXACT.contains(&path)
      || PREFIXES.iter().any(|prefix| path.starts_with(prefix))
      || path.ends_with("/rss")
      || path.ends_with("/index.md")
}

/// Normalize a host/origin string into its lowercase apex domain (e.g.
/// `"https://www.XITTER.CF:443"` -> `"xitter.cf"`).
#[must_use]
pub fn normalize_apex(host: &str) -> String {
   let trimmed = host
      .trim()
      .trim_start_matches("https://")
      .trim_start_matches("http://")
      .trim_end_matches('/');
   let without_port = trimmed.split(':').next().unwrap_or(trimmed);
   let lower = without_port.to_ascii_lowercase();
   lower.strip_prefix("www.").unwrap_or(&lower).to_owned()
}

/// Effective ad configuration resolved for one of the public domains.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[expect(
   clippy::struct_excessive_bools,
   reason = "mirrors independent format flags from AdsConfig"
)]
pub struct ResolvedDomainAds {
   pub domain:                     String,
   pub enabled:                    bool,
   pub script_base_url:            String,
   pub in_page_push:               bool,
   pub in_page_push_cooldown_mins: u32,
   pub in_page_push_tag_id:        u64,
   pub interstitial:               bool,
   pub interstitial_cooldown_mins: u32,
   pub interstitial_tag_id:        u64,
   pub lightbox:                   bool,
   pub lightbox_cooldown_mins:     u32,
   pub lightbox_tag_id:            u64,
   pub pop:                        bool,
   pub anti_adblock_pop:           bool,
   pub has_anti_adblock_script:    bool,
   pub pop_cooldown_mins:          u32,
   pub pop_tag_id:                 u64,
   pub delay_page_views:           u32,
   pub heavy_delay_secs:           u32,
   pub ads_on_home:                bool,
   pub heavy_on_home:              bool,
   pub script_tag:                 String,
   pub sidebar_left_html:          String,
   pub sidebar_right_html:         String,
   pub footer_html:                String,
   pub smart_link_url:             String,
   pub show_support_rail:          bool,
   pub support_rail_cooldown_mins: u32,
   pub show_mobile_bar:            bool,
   pub mobile_bar_cooldown_mins:   u32,
   pub verification_meta:          String,
   pub has_override:               bool,
}

impl ResolvedDomainAds {
   /// Whether any third-party ad script/HTML snippet is active on this domain
   /// (used to decide whether content pages need ad-compatible CSP).
   #[must_use]
   pub fn has_external_ads(&self) -> bool {
      self.enabled
         && ((self.in_page_push && self.in_page_push_tag_id > 0)
            || (self.interstitial && self.interstitial_tag_id > 0)
            || (self.lightbox && self.lightbox_tag_id > 0)
            || (self.pop && self.pop_tag_id > 0)
            || !self.script_tag.is_empty()
            || !self.sidebar_left_html.is_empty()
            || !self.sidebar_right_html.is_empty()
            || !self.footer_html.is_empty())
   }

   /// Whether `/.ads/loader.js` has anything to render for free visitors.
   #[must_use]
   pub fn has_any_placement(&self) -> bool {
      self.enabled
         && (self.has_external_ads()
            || self.show_support_rail
            || self.show_mobile_bar
            || !self.smart_link_url.is_empty())
   }

   /// Active format labels for admin / status displays.
   #[must_use]
   pub fn active_format_names(&self) -> Vec<&'static str> {
      if !self.enabled {
         return Vec::new();
      }
      let mut out = Vec::new();
      if self.in_page_push && self.in_page_push_tag_id > 0 {
         out.push("in_page_push");
      }
      if self.interstitial && self.interstitial_tag_id > 0 {
         out.push("interstitial");
      }
      if self.lightbox && self.lightbox_tag_id > 0 {
         out.push("lightbox");
      }
      if self.pop && self.pop_tag_id > 0 {
         out.push("pop");
         if self.anti_adblock_pop && self.has_anti_adblock_script {
            out.push("anti_adblock_pop");
         }
      }
      if !self.script_tag.is_empty() {
         out.push("custom_script");
      }
      out
   }
}

/// Live status snapshot shown on `/admin/stats/ads`.
#[derive(Clone, Debug)]
pub struct AdsStatus {
   pub settings:    AdsConfig,
   pub saved_at:    Option<i64>,
   pub store_error: Option<String>,
}

/// Result returned by the content locker creation API.
#[derive(Clone, Debug, Serialize)]
pub struct ContentLockerResult {
   pub short:   String,
   pub desturl: String,
   pub title:   String,
   pub url:     String,
}

struct Stored {
   settings: AdsConfig,
   saved_at: Option<i64>,
}

struct Inner {
   file:        AdsConfig,
   live:        RwLock<Stored>,
   db:          Mutex<Option<Client>>,
   store_error: RwLock<Option<String>>,
   unread:      RwLock<bool>,
}

/// Live ad settings backed by Postgres with TOML fallback.
#[derive(Clone)]
pub struct AdsStore {
   inner: Arc<Inner>,
}

fn now_unix() -> i64 {
   OffsetDateTime::now_utc().unix_timestamp()
}

async fn connect() -> Result<Client, String> {
   let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
   let (client, connection) = tokio_postgres::connect(&url, NoTls)
      .await
      .map_err(|err| format!("postgres connect: {err}"))?;
   tokio::spawn(async move {
      if let Err(err) = connection.await {
         tracing::warn!("postgres ad_settings connection closed: {err}");
      }
   });
   client
      .batch_execute(SCHEMA)
      .await
      .map_err(|err| format!("postgres schema: {err}"))?;
   Ok(client)
}

fn pick_str(override_val: &str, global_val: &str) -> String {
   if override_val.is_empty() {
      global_val.to_owned()
   } else {
      override_val.to_owned()
   }
}

const fn pick_u64(override_val: u64, global_val: u64) -> u64 {
   if override_val > 0 {
      override_val
   } else {
      global_val
   }
}

impl AdsStore {
   /// Build an in-memory store without touching Postgres (used in tests).
   #[cfg(test)]
   #[must_use]
   pub fn in_memory(mut file: AdsConfig) -> Self {
      file.settle();
      Self {
         inner: Arc::new(Inner {
            live: RwLock::new(Stored {
               settings: file.clone(),
               saved_at: None,
            }),
            file,
            db: Mutex::new(None),
            store_error: RwLock::new(None),
            unread: RwLock::new(false),
         }),
      }
   }

   /// Open the live ad store, loading any Postgres override over `file`.
   pub async fn open(mut file: AdsConfig) -> Self {
      file.settle();
      let store = Self {
         inner: Arc::new(Inner {
            live: RwLock::new(Stored {
               settings: file.clone(),
               saved_at: None,
            }),
            file,
            db: Mutex::new(None),
            store_error: RwLock::new(None),
            unread: RwLock::new(true),
         }),
      };
      let _ = timeout(START_PATIENCE, store.restore()).await;
      store
   }

   async fn with_db<T>(
      &self,
      work: impl AsyncFnOnce(&mut Client) -> Result<T, String>,
   ) -> Result<T, String> {
      let mut guard = self.inner.db.lock().await;
      if guard.as_ref().is_none_or(Client::is_closed) {
         *guard = Some(connect().await?);
      }
      let Some(client) = guard.as_mut() else {
         return Err("no postgres connection".to_owned());
      };
      work(client).await
   }

   /// Whether Postgres was not reached yet when startup ran.
   #[must_use]
   pub fn unread(&self) -> bool {
      *self
         .inner
         .unread
         .read()
         .unwrap_or_else(PoisonError::into_inner)
   }

   /// Reload saved settings from Postgres, if present.
   pub async fn restore(&self) {
      let result = self
         .with_db(async |db| {
            let row = db
               .query_opt("SELECT body, updated_at FROM ad_settings WHERE id = 1", &[])
               .await
               .map_err(|err| format!("read ad_settings: {err}"))?;
            let Some(row) = row else {
               return Ok(None);
            };
            let body: Value = row.get(0);
            let updated_at: i64 = row.get(1);
            let mut parsed: AdsConfig = serde_json::from_value(body)
               .map_err(|err| format!("parse ad_settings: {err}"))?;
            // Keep file secrets/templates if Postgres row left them blank.
            if parsed.api_key.trim().is_empty() && !self.inner.file.api_key.is_empty() {
               parsed.api_key.clone_from(&self.inner.file.api_key);
            }
            if parsed.anti_adblock_script.trim().is_empty()
               && !self.inner.file.anti_adblock_script.is_empty()
            {
               parsed
                  .anti_adblock_script
                  .clone_from(&self.inner.file.anti_adblock_script);
            }
            // Addresses and the verification meta name live in the gitignored
            // file. A saved row from before those fields existed leaves them
            // blank; keep the file's values instead of dropping the calls.
            for (parsed_value, file_value) in [
               (&mut parsed.script_base_url, &self.inner.file.script_base_url),
               (
                  &mut parsed.content_locker_url,
                  &self.inner.file.content_locker_url,
               ),
               (
                  &mut parsed.url_encryptor_url,
                  &self.inner.file.url_encryptor_url,
               ),
               (&mut parsed.reports_url, &self.inner.file.reports_url),
               (
                  &mut parsed.verification_meta_name,
                  &self.inner.file.verification_meta_name,
               ),
            ] {
               if parsed_value.trim().is_empty() && !file_value.is_empty() {
                  parsed_value.clone_from(file_value);
               }
            }
            parsed.settle();
            Ok(Some((parsed, updated_at)))
         })
         .await;

      match result {
         Ok(Some((settings, updated_at))) => {
            *self
               .inner
               .live
               .write()
               .unwrap_or_else(PoisonError::into_inner) = Stored {
               settings,
               saved_at: Some(updated_at),
            };
            *self
               .inner
               .store_error
               .write()
               .unwrap_or_else(PoisonError::into_inner) = None;
            *self
               .inner
               .unread
               .write()
               .unwrap_or_else(PoisonError::into_inner) = false;
            tracing::info!("Ad settings saved on /admin/stats/ads are in force over the file");
         },
         Ok(None) => {
            *self
               .inner
               .store_error
               .write()
               .unwrap_or_else(PoisonError::into_inner) = None;
            *self
               .inner
               .unread
               .write()
               .unwrap_or_else(PoisonError::into_inner) = false;
         },
         Err(err) => {
            tracing::warn!("ad settings not loaded from Postgres: {err}");
            *self
               .inner
               .store_error
               .write()
               .unwrap_or_else(PoisonError::into_inner) = Some(err);
         },
      }
   }

   /// Save updated settings to Postgres and apply immediately in memory.
   pub async fn save(&self, mut updated: AdsConfig) -> Result<(), String> {
      updated.settle();
      let now = now_unix();
      let body =
         serde_json::to_value(&updated).map_err(|err| format!("serialize ad_settings: {err}"))?;
      self
         .with_db(async |db| {
            db.execute(
               "INSERT INTO ad_settings (id, body, updated_at) VALUES (1, $1, $2)
                ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body, updated_at = \
                EXCLUDED.updated_at",
               &[&body, &now],
            )
            .await
            .map_err(|err| format!("save ad_settings: {err}"))?;
            Ok(())
         })
         .await?;
      *self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner) = Stored {
         settings: updated,
         saved_at: Some(now),
      };
      *self
         .inner
         .store_error
         .write()
         .unwrap_or_else(PoisonError::into_inner) = None;
      *self
         .inner
         .unread
         .write()
         .unwrap_or_else(PoisonError::into_inner) = false;
      Ok(())
   }

   /// Drop any Postgres override and return to `config/teapot.toml`.
   pub async fn reset(&self) -> Result<(), String> {
      self
         .with_db(async |db| {
            db.execute("DELETE FROM ad_settings WHERE id = 1", &[])
               .await
               .map_err(|err| format!("reset ad_settings: {err}"))?;
            Ok(())
         })
         .await?;
      *self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner) = Stored {
         settings: self.inner.file.clone(),
         saved_at: None,
      };
      *self
         .inner
         .store_error
         .write()
         .unwrap_or_else(PoisonError::into_inner) = None;
      *self
         .inner
         .unread
         .write()
         .unwrap_or_else(PoisonError::into_inner) = false;
      Ok(())
   }

   /// Current settings in force.
   #[must_use]
   pub fn settings(&self) -> AdsConfig {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .settings
         .clone()
   }

   /// Status snapshot for `/admin/stats/ads`.
   #[must_use]
   pub fn status(&self) -> AdsStatus {
      let guard = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let store_error = self
         .inner
         .store_error
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .clone();
      AdsStatus {
         settings: guard.settings.clone(),
         saved_at: guard.saved_at,
         store_error,
      }
   }

   /// All unique non-zero tag IDs configured across global settings and
   /// per-domain overrides (sorted), for one-click revenue reporting.
   #[must_use]
   pub fn all_tag_ids(&self) -> Vec<u64> {
      let guard = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let cfg = &guard.settings;
      let mut ids = BTreeSet::new();
      for id in [
         cfg.in_page_push_tag_id,
         cfg.interstitial_tag_id,
         cfg.lightbox_tag_id,
         cfg.pop_tag_id,
      ] {
         if id > 0 {
            ids.insert(id);
         }
      }
      for domain in cfg.domains.values() {
         for id in [
            domain.in_page_push_tag_id,
            domain.interstitial_tag_id,
            domain.lightbox_tag_id,
            domain.pop_tag_id,
         ] {
            if id > 0 {
               ids.insert(id);
            }
         }
      }
      ids.into_iter().collect()
   }

   /// Resolve effective ad settings for a requested hostname/origin.
   #[must_use]
   pub fn resolve_for_host(&self, host: &str) -> ResolvedDomainAds {
      let apex = normalize_apex(host);
      let guard = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let cfg = &guard.settings;
      let domain = cfg.domains.get(&apex);
      let empty = DomainAdsConfig::default();
      let ov = domain.unwrap_or(&empty);
      ResolvedDomainAds {
         domain:                     apex,
         enabled:                    cfg.enabled,
         script_base_url:            cfg.script_base_url.clone(),
         in_page_push:               cfg.in_page_push,
         in_page_push_cooldown_mins: cfg.in_page_push_cooldown_mins,
         in_page_push_tag_id:        pick_u64(ov.in_page_push_tag_id, cfg.in_page_push_tag_id),
         interstitial:               cfg.interstitial,
         interstitial_cooldown_mins: cfg.interstitial_cooldown_mins,
         interstitial_tag_id:        pick_u64(ov.interstitial_tag_id, cfg.interstitial_tag_id),
         lightbox:                   cfg.lightbox,
         lightbox_cooldown_mins:     cfg.lightbox_cooldown_mins,
         lightbox_tag_id:            pick_u64(ov.lightbox_tag_id, cfg.lightbox_tag_id),
         pop:                        cfg.pop,
         anti_adblock_pop:           cfg.anti_adblock_pop,
         has_anti_adblock_script:    !cfg.anti_adblock_script.is_empty(),
         pop_cooldown_mins:          cfg.pop_cooldown_mins,
         pop_tag_id:                 pick_u64(ov.pop_tag_id, cfg.pop_tag_id),
         delay_page_views:           cfg.delay_page_views,
         heavy_delay_secs:           cfg.heavy_delay_secs,
         ads_on_home:                cfg.ads_on_home,
         heavy_on_home:              cfg.heavy_on_home,
         script_tag:                 pick_str(&ov.script_tag, &cfg.script_tag),
         sidebar_left_html:          pick_str(&ov.sidebar_left_html, &cfg.sidebar_left_html),
         sidebar_right_html:         pick_str(&ov.sidebar_right_html, &cfg.sidebar_right_html),
         footer_html:                pick_str(&ov.footer_html, &cfg.footer_html),
         smart_link_url:             pick_str(&ov.smart_link_url, &cfg.smart_link_url),
         show_support_rail:          cfg.show_support_rail,
         support_rail_cooldown_mins: cfg.support_rail_cooldown_mins,
         show_mobile_bar:            cfg.show_mobile_bar,
         mobile_bar_cooldown_mins:   cfg.mobile_bar_cooldown_mins,
         verification_meta:          pick_str(&ov.verification_meta, &cfg.verification_meta),
         has_override:               domain.is_some(),
      }
   }

   /// Build the per-request [`PageAdContext`] for `path` on `host`.
   #[must_use]
   pub fn page_context(&self, path: &str, host: &str) -> PageAdContext {
      let resolved = self.resolve_for_host(host);
      let exempt = is_exempt_path(path) || (path == "/" && !resolved.ads_on_home);
      let is_admin = path == "/admin"
         || path.starts_with("/admin/")
         || path == "/import/admin"
         || path.starts_with("/import/admin/");
      let meta_name = self.settings().verification_meta_name;
      let show_meta = !is_admin && !meta_name.is_empty() && !resolved.verification_meta.is_empty();
      PageAdContext {
         include_loader:         !exempt && resolved.has_any_placement(),
         verification_meta_name: show_meta.then_some(meta_name),
         verification_meta:      show_meta.then_some(resolved.verification_meta),
      }
   }

   /// Whether `host` has active external third-party ad tags configured.
   #[must_use]
   pub fn has_external_ads(&self, host: &str) -> bool {
      self.resolve_for_host(host).has_external_ads()
   }

   /// Look up a configured root verification / service-worker file for `path`.
   #[must_use]
   pub fn verification_file(&self, path: &str) -> Option<(String, &'static str)> {
      let name = path.strip_prefix('/')?;
      if name.contains('/') || !is_safe_verification_filename(name) {
         return None;
      }
      let guard = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let body = guard.settings.verification_files.get(name)?.clone();
      let content_type = if name.ends_with(".html") || name.ends_with(".htm") {
         "text/html; charset=utf-8"
      } else if name.ends_with(".js") {
         "application/javascript; charset=utf-8"
      } else if name.ends_with(".json") {
         "application/json; charset=utf-8"
      } else {
         "text/plain; charset=utf-8"
      };
      Some((body, content_type))
   }

   /// Render the first-party Anti-AdBlock Pop script served on demand at
   /// `GET /.ads/aab.js` (only when `enabled && pop && anti_adblock_pop`).
   #[must_use]
   pub fn render_anti_adblock_js(&self, host: &str) -> String {
      let resolved = self.resolve_for_host(host);
      if !resolved.enabled
         || !resolved.pop
         || !resolved.anti_adblock_pop
         || resolved.pop_tag_id == 0
      {
         return "/* ad-free: anti-adblock disabled */\n".to_owned();
      }
      let guard = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let tpl = guard.settings.anti_adblock_script.trim();
      if tpl.is_empty() {
         return "/* ad-free: no anti-adblock script */\n".to_owned();
      }
      tpl.replace("{TAG_ID}", &resolved.pop_tag_id.to_string())
   }

   /// Render the dynamic, non-cached JS loader served by `GET /.ads/loader.js`
   /// to free browser visitors (never served to Search Pass holders).
   #[must_use]
   pub fn render_loader_js(&self, host: &str, price: &str) -> String {
      let resolved = self.resolve_for_host(host);
      if !resolved.has_any_placement() {
         return "/* ad-free: inactive */\n".to_owned();
      }
      let payload = serde_json::json!({
         "domain": resolved.domain,
         "baseUrl": resolved.script_base_url,
         "formats": {
            "ipp": {
               "on": resolved.in_page_push && resolved.in_page_push_tag_id > 0,
               "id": resolved.in_page_push_tag_id,
               "cd": resolved.in_page_push_cooldown_mins,
            },
            "int": {
               "on": resolved.interstitial && resolved.interstitial_tag_id > 0,
               "id": resolved.interstitial_tag_id,
               "cd": resolved.interstitial_cooldown_mins,
            },
            "lb": {
               "on": resolved.lightbox && resolved.lightbox_tag_id > 0,
               "id": resolved.lightbox_tag_id,
               "cd": resolved.lightbox_cooldown_mins,
            },
            "pop": {
               "on": resolved.pop && resolved.pop_tag_id > 0,
               "id": resolved.pop_tag_id,
               "cd": resolved.pop_cooldown_mins,
               "aab": resolved.anti_adblock_pop && resolved.has_anti_adblock_script,
            },
         },
         "delayPageViews": resolved.delay_page_views,
         "heavyDelaySecs": resolved.heavy_delay_secs,
         "adsOnHome": resolved.ads_on_home,
         "heavyOnHome": resolved.heavy_on_home,
         "scriptTag": resolved.script_tag,
         "sidebarLeftHtml": resolved.sidebar_left_html,
         "sidebarRightHtml": resolved.sidebar_right_html,
         "footerHtml": resolved.footer_html,
         "smartLinkUrl": resolved.smart_link_url,
         "showSupportRail": resolved.show_support_rail,
         "supportRailCooldownMins": resolved.support_rail_cooldown_mins,
         "showMobileBar": resolved.show_mobile_bar,
         "mobileBarCooldownMins": resolved.mobile_bar_cooldown_mins,
         "price": price,
      });
      let json = payload.to_string().replace("</", "<\\/");
      format!(
         r#"(function(){{
"use strict";
if(window.__teapawtAdsLoaded)return;
var p=location.pathname||"/";
var exempt=["/search-pass","/accounts","/donate","/admin","/import","/settings","/saveprefs","/resetprefs","/enablemp4","/contact","/support","/about","/help","/embed","/api","/.ads"];
for(var i=0;i<exempt.length;i++){{if(p===exempt[i]||p.indexOf(exempt[i]+"/")===0)return;}}
var cfg={json};
var isHome=(p==="/"||p==="");
if(isHome&&!cfg.adsOnHome)return;
window.__teapawtAdsLoaded=true;

function readNum(k){{try{{return parseInt(localStorage.getItem(k)||"0",10)||0;}}catch(e){{return 0;}}}}
function writeNum(k,v){{try{{localStorage.setItem(k,String(v));}}catch(e){{}}}}
function cooledDown(k,mins){{
  if(!mins||mins<=0)return true;
  var last=readNum(k);
  var now=Date.now();
  if(last&&now-last<mins*60000)return false;
  return true;
}}
function markFired(k){{writeNum(k,Date.now());}}
function loadTagScript(src){{
  var s=document.createElement("script");
  s.src=src;
  s.async=true;
  s.referrerPolicy="strict-origin-when-cross-origin";
  s.setAttribute("data-cfasync","false");
  (document.head||document.body).appendChild(s);
}}

function runSnippet(raw,target){{
  if(!raw||!target)return;
  var trimmed=raw.trim();
  if(!trimmed)return;
  if(trimmed.indexOf("<")===-1){{
    var lines=trimmed.split(/\r?\n/);
    for(var i=0;i<lines.length;i++){{
      var u=lines[i].trim();
      if(/^https?:\/\//i.test(u))loadTagScript(u);
    }}
    return;
  }}
  var tpl=document.createElement("template");
  tpl.innerHTML=trimmed;
  var nodes=Array.prototype.slice.call(tpl.content.childNodes);
  for(var j=0;j<nodes.length;j++){{
    var n=nodes[j];
    if(n.nodeType===1&&n.tagName==="SCRIPT"){{
      var sc=document.createElement("script");
      for(var k=0;k<n.attributes.length;k++){{
        var a=n.attributes[k];
        sc.setAttribute(a.name,a.value);
      }}
      if(!sc.hasAttribute("data-cfasync"))sc.setAttribute("data-cfasync","false");
      if(n.textContent)sc.textContent=n.textContent;
      target.appendChild(sc);
    }}else{{
      target.appendChild(n);
    }}
  }}
}}

function makeCaption(){{
  var cap=document.createElement("div");
  cap.className="tp-ad-caption";
  var sp=document.createElement("span");
  sp.textContent="Temporary ad";
  var sep=document.createTextNode(" \u00b7 ");
  var a=document.createElement("a");
  a.href="/search-pass";
  a.textContent="Go ad-free";
  cap.appendChild(sp);
  cap.appendChild(sep);
  cap.appendChild(a);
  return cap;
}}

function mountRail(side,html){{
  var aside=document.createElement("aside");
  aside.className="tp-ad-rail tp-ad-rail--"+side;
  aside.setAttribute("aria-label","Sponsored");
  var slot=document.createElement("div");
  slot.className="tp-ad-slot";
  aside.appendChild(slot);
  aside.appendChild(makeCaption());
  document.body.appendChild(aside);
  runSnippet(html,slot);
}}

function mountSupportRail(){{
  if(!cooledDown("tp_ad_rail_dismissed",cfg.supportRailCooldownMins||60))return;
  var aside=document.createElement("aside");
  aside.className="tp-ad-rail tp-ad-rail--right";
  aside.setAttribute("aria-label","Support teapawt");
  var card=document.createElement("div");
  card.className="tp-ad-card";

  var head=document.createElement("div");
  head.className="tp-ad-card-head";
  var tag=document.createElement("span");
  tag.className="tp-ad-eyebrow";
  tag.textContent="Temporary ad trial";
  var close=document.createElement("button");
  close.type="button";
  close.className="tp-ad-close";
  close.setAttribute("aria-label","Dismiss");
  close.textContent="\u00d7";
  close.addEventListener("click",function(){{
    aside.remove();
    markFired("tp_ad_rail_dismissed");
  }});
  head.appendChild(tag);
  head.appendChild(close);
  card.appendChild(head);

  var copy=document.createElement("p");
  copy.className="tp-ad-copy";
  copy.textContent="Donations aren't covering server and X account costs yet, so we're testing ads temporarily.";
  card.appendChild(copy);

  if(cfg.smartLinkUrl){{
    var sl=document.createElement("a");
    sl.className="tp-ad-btn tp-ad-btn--sponsor";
    sl.href=cfg.smartLinkUrl;
    sl.target="_blank";
    sl.rel="noopener noreferrer sponsored";
    sl.textContent="Support via sponsor";
    card.appendChild(sl);
  }}

  var pass=document.createElement("a");
  pass.className="tp-ad-btn tp-ad-btn--primary";
  pass.href="/search-pass";
  pass.textContent="Ad-free Search Pass ("+cfg.price+"/mo)";
  card.appendChild(pass);

  var donate=document.createElement("a");
  donate.className="tp-ad-link";
  donate.href="/donate";
  donate.textContent="Or donate directly \u2192";
  card.appendChild(donate);

  aside.appendChild(card);
  document.body.appendChild(aside);
}}

function mountMobileBar(){{
  if(!cfg.showMobileBar)return;
  if(!cooledDown("tp_ad_bar_dismissed",cfg.mobileBarCooldownMins||60))return;
  var bar=document.createElement("aside");
  bar.className="tp-ad-mobile-bar";
  bar.setAttribute("aria-label","Support teapawt");

  var txt=document.createElement("span");
  txt.className="tp-ad-mobile-text";
  txt.textContent="Temporary ads help keep this site online.";
  bar.appendChild(txt);

  var actions=document.createElement("span");
  actions.className="tp-ad-mobile-actions";
  if(cfg.smartLinkUrl){{
    var sp=document.createElement("a");
    sp.className="tp-ad-mobile-btn";
    sp.href=cfg.smartLinkUrl;
    sp.target="_blank";
    sp.rel="noopener noreferrer sponsored";
    sp.textContent="Sponsor";
    actions.appendChild(sp);
  }}
  var pass=document.createElement("a");
  pass.className="tp-ad-mobile-btn is-primary";
  pass.href="/search-pass";
  pass.textContent="Go ad-free";
  actions.appendChild(pass);

  var close=document.createElement("button");
  close.type="button";
  close.className="tp-ad-close";
  close.setAttribute("aria-label","Dismiss");
  close.textContent="\u00d7";
  close.addEventListener("click",function(){{
    bar.remove();
    markFired("tp_ad_bar_dismissed");
  }});
  actions.appendChild(close);
  bar.appendChild(actions);
  document.body.appendChild(bar);
}}

function mountFooter(html){{
  var main=document.querySelector("main .container")||document.querySelector("main")||document.body;
  var wrap=document.createElement("aside");
  wrap.className="tp-ad-footer";
  wrap.setAttribute("aria-label","Sponsored");
  var slot=document.createElement("div");
  slot.className="tp-ad-slot";
  wrap.appendChild(slot);
  wrap.appendChild(makeCaption());
  main.appendChild(wrap);
  runSnippet(html,slot);
}}

function boot(){{
  if(!document.body)return;
  var views=readNum("tp_ad_views")+1;
  writeNum("tp_ad_views",views);
  var allowHeavy=(!isHome||cfg.heavyOnHome)&&(views>cfg.delayPageViews);

  var f=cfg.formats||{{}};
  if(f.ipp&&f.ipp.on&&cooledDown("tp_ad_cd_ipp",f.ipp.cd)){{
    markFired("tp_ad_cd_ipp");
    loadTagScript(cfg.baseUrl+f.ipp.id);
  }}
  if(allowHeavy&&f.pop&&f.pop.on&&cooledDown("tp_ad_cd_pop",f.pop.cd)){{
    markFired("tp_ad_cd_pop");
    loadTagScript(cfg.baseUrl+f.pop.id);
    if(f.pop.aab)loadTagScript("/.ads/aab.js");
  }}
  if(allowHeavy){{
    var delayMs=(cfg.heavyDelaySecs||0)*1000;
    var runHeavy=function(){{
      if(f.int&&f.int.on&&cooledDown("tp_ad_cd_int",f.int.cd)){{
        markFired("tp_ad_cd_int");
        loadTagScript(cfg.baseUrl+f.int.id);
      }}
      if(f.lb&&f.lb.on&&cooledDown("tp_ad_cd_lb",f.lb.cd)){{
        markFired("tp_ad_cd_lb");
        loadTagScript(cfg.baseUrl+f.lb.id);
      }}
    }};
    if(delayMs>0){{setTimeout(runHeavy,delayMs);}}else{{runHeavy();}}
  }}

  if(cfg.scriptTag)runSnippet(cfg.scriptTag,document.head||document.body);
  if(cfg.sidebarLeftHtml)mountRail("left",cfg.sidebarLeftHtml);
  if(cfg.sidebarRightHtml){{
    mountRail("right",cfg.sidebarRightHtml);
  }}else if(cfg.showSupportRail||cfg.smartLinkUrl){{
    mountSupportRail();
  }}
  mountMobileBar();
  if(cfg.footerHtml)mountFooter(cfg.footerHtml);
}}

if(document.readyState==="loading"){{
  document.addEventListener("DOMContentLoaded",boot,{{once:true}});
}}else{{
  boot();
}}
}})();
"#
      )
   }

   /// Call the configured content locker API.
   pub async fn create_content_locker(
      &self,
      title: &str,
      url: &str,
      background: &str,
      sub_id: &str,
   ) -> Result<ContentLockerResult, String> {
      let settings = self.settings();
      let api_key = settings.api_key;
      if api_key.is_empty() {
         return Err("Ads apiKey is not configured.".to_owned());
      }
      let endpoint = settings.content_locker_url;
      if endpoint.is_empty() {
         return Err("Ads content locker URL is not configured.".to_owned());
      }
      let title: String = title.trim().chars().take(30).collect();
      let url = url.trim();
      if title.is_empty() || url.is_empty() {
         return Err("Both title and destination URL are required.".to_owned());
      }
      let mut payload = serde_json::json!({
         "title": title,
         "url": url,
      });
      if !background.trim().is_empty() {
         payload["background"] = Value::String(background.trim().to_owned());
      }
      if !sub_id.trim().is_empty() {
         let clean: String = sub_id.trim().chars().take(7).collect();
         payload["sub_id"] = Value::String(clean);
      }
      let response = ADS_HTTP
         .post(&endpoint)
         .bearer_auth(&api_key)
         .json(&payload)
         .send()
         .await
         .map_err(|err| format!("Ads request failed: {err}"))?;
      let body: Value = response
         .json()
         .await
         .map_err(|err| format!("Ads response was not JSON: {err}"))?;
      if body["type"].as_str() == Some("error") {
         let msg = body["message"].as_str().unwrap_or("Unknown ads error");
         return Err(format!("Ads error: {msg}"));
      }
      let msg = if body["message"].is_array() {
         &body["message"][0]
      } else {
         &body["message"]
      };
      let desturl = msg["desturl"].as_str().unwrap_or("").trim().to_owned();
      if desturl.is_empty() {
         return Err(format!("Ads API did not return a desturl: {body}"));
      }
      Ok(ContentLockerResult {
         short: msg["short"].as_str().unwrap_or("").to_owned(),
         desturl,
         title: msg["title"].as_str().unwrap_or(&title).to_owned(),
         url: msg["url"].as_str().unwrap_or(url).to_owned(),
      })
   }

   /// Call the configured URL encryptor API.
   #[allow(dead_code)]
   pub async fn encrypt_url(&self, destination_url: &str) -> Result<String, String> {
      let settings = self.settings();
      let api_key = settings.api_key;
      if api_key.is_empty() {
         return Err("Ads apiKey is not configured.".to_owned());
      }
      let endpoint = settings.url_encryptor_url;
      if endpoint.is_empty() {
         return Err("Ads URL encryptor URL is not configured.".to_owned());
      }
      let destination_url = destination_url.trim();
      if destination_url.is_empty() {
         return Err("Destination URL is required.".to_owned());
      }
      let response = ADS_HTTP
         .post(&endpoint)
         .bearer_auth(&api_key)
         .json(&serde_json::json!({ "destination_url": destination_url }))
         .send()
         .await
         .map_err(|err| format!("Ads encrypt request failed: {err}"))?;
      let body: Value = response
         .json()
         .await
         .map_err(|err| format!("Ads encrypt response was not JSON: {err}"))?;
      if body["type"].as_str() == Some("error") {
         let msg = body["message"].as_str().unwrap_or("Unknown ads error");
         return Err(format!("Ads error: {msg}"));
      }
      let encrypted = body["message"].as_str().unwrap_or("").trim().to_owned();
      if encrypted.is_empty() {
         return Err(format!("Ads API did not return an encrypted string: {body}"));
      }
      Ok(encrypted)
   }

   /// Pull revenue and impression metrics from the configured reports API.
   pub async fn fetch_reports(
      &self,
      from_date: &str,
      to_date: &str,
      tags: &str,
      group_by: &str,
   ) -> Result<String, String> {
      let settings = self.settings();
      let api_key = settings.api_key;
      if api_key.is_empty() {
         return Err("Ads apiKey is not configured.".to_owned());
      }
      let endpoint = settings.reports_url;
      if endpoint.is_empty() {
         return Err("Ads reports URL is not configured.".to_owned());
      }
      let from_date = from_date.trim();
      let to_date = to_date.trim();
      let tags = tags.trim();
      if from_date.is_empty() || to_date.is_empty() || tags.is_empty() {
         return Err("from_date, to_date, and tag IDs are required.".to_owned());
      }
      let group_by = match group_by.trim() {
         "country_code" | "subid" | "tags" => group_by.trim(),
         _ => "report_date",
      };
      let response = ADS_HTTP
         .get(&endpoint)
         .query(&[
            ("api_token", api_key.as_str()),
            ("from_date", from_date),
            ("to_date", to_date),
            ("tags", tags),
            (
               "columns",
               "net_requests,gross_requests,total_impressions,total_revenue",
            ),
            ("group_by", group_by),
         ])
         .send()
         .await
         .map_err(|err| format!("Ads reports request failed: {err}"))?;
      let text = response
         .text()
         .await
         .map_err(|err| format!("Ads reports read failed: {err}"))?;
      if let Ok(json) = serde_json::from_str::<Value>(&text) {
         Ok(serde_json::to_string_pretty(&json).unwrap_or(text))
      } else {
         Ok(text)
      }
   }
}

#[cfg(test)]
mod tests {
   use std::collections::BTreeMap;

   use super::*;

   #[test]
   fn search_pass_admin_donate_and_api_paths_are_exempt_from_ads() {
      for exempt in [
         "/search-pass",
         "/search-pass/login",
         "/search-pass/buy",
         "/search-pass/return",
         "/donate",
         "/donate/thanks",
         "/admin",
         "/admin/stats",
         "/admin/stats/ads",
         "/import",
         "/import/admin",
         "/settings",
         "/contact",
         "/about",
         "/embed/jack/status/20",
         "/api",
         "/api/search",
         "/.ads/loader.js",
         "/.ads/aab.js",
         "/elonmusk/rss",
         "/search/rss",
         "/robots.txt",
         "/sitemap.xml",
         "/css/clean.css",
      ] {
         assert!(is_exempt_path(exempt), "expected exempt: {exempt}");
      }
      for eligible in [
         "/",
         "/elonmusk",
         "/elonmusk/status/20",
         "/elonmusk/with_replies",
         "/explore",
         "/explore/news",
         "/search",
         "/hashtag/rust",
         "/i/lists/123",
      ] {
         assert!(!is_exempt_path(eligible), "expected eligible: {eligible}");
      }
   }

   #[test]
   fn domain_resolution_merges_tag_ids_and_falls_back_across_all_domains() {
      let mut domains = BTreeMap::new();
      domains.insert("xitter.cf".to_owned(), DomainAdsConfig {
         in_page_push_tag_id: 1_738_881,
         interstitial_tag_id: 1_738_882,
         lightbox_tag_id:     1_738_884,
         pop_tag_id:          1_738_827,
         verification_meta:   "XitterMeta".to_owned(),
         ..DomainAdsConfig::default()
      });
      let store = AdsStore::in_memory(AdsConfig {
         enabled:             true,
         in_page_push_tag_id: 1_000_001,
         interstitial_tag_id: 1_000_002,
         pop_tag_id:          1_000_003,
         anti_adblock_pop:    true,
         anti_adblock_script: "boot({TAG_ID});".to_owned(),
         verification_meta:   "GlobalMeta".to_owned(),
         domains,
         ..AdsConfig::default()
      });

      let xitter = store.resolve_for_host("https://www.XITTER.CF:443");
      assert_eq!(xitter.domain, "xitter.cf");
      assert!(xitter.has_override);
      assert_eq!(xitter.in_page_push_tag_id, 1_738_881);
      assert_eq!(xitter.interstitial_tag_id, 1_738_882);
      assert_eq!(xitter.lightbox_tag_id, 1_738_884);
      assert_eq!(xitter.pop_tag_id, 1_738_827);
      assert_eq!(xitter.verification_meta, "XitterMeta");
      assert_eq!(
         store.render_anti_adblock_js("xitter.cf"),
         "boot(1738827);"
      );
      assert!(store.all_tag_ids().contains(&1_738_881));
      assert!(store.all_tag_ids().contains(&1_000_001));

      for host in crate::utils::host::APEX_HOSTS {
         if *host == "xitter.cf" {
            continue;
         }
         let resolved = store.resolve_for_host(host);
         assert_eq!(resolved.domain, *host);
         assert!(!resolved.has_override);
         assert_eq!(resolved.in_page_push_tag_id, 1_000_001);
         assert_eq!(resolved.verification_meta, "GlobalMeta");
         assert!(resolved.has_external_ads());
      }
   }

   #[test]
   fn loader_js_includes_per_format_cooldowns_and_protects_search_pass_paths() {
      let store = AdsStore::in_memory(AdsConfig {
         enabled:                    true,
         in_page_push:               true,
         in_page_push_tag_id:        1_738_897,
         interstitial:               true,
         interstitial_cooldown_mins: 10,
         interstitial_tag_id:        1_738_898,
         pop:                        true,
         anti_adblock_pop:           true,
         anti_adblock_script:        "aab({TAG_ID})".to_owned(),
         pop_cooldown_mins:          15,
         pop_tag_id:                 1_738_825,
         ..AdsConfig::default()
      });
      let js = store.render_loader_js("teapawt.org", "$6.70");
      assert!(js.contains("\"/search-pass\""));
      assert!(js.contains("1738897"));
      assert!(js.contains("1738898"));
      assert!(js.contains("1738825"));
      assert!(js.contains("/.ads/aab.js"));
      assert!(!js.contains("__tpNetGuarded"));
      assert!(!js.contains("</script>"));
      assert!(js.contains("$6.70"));
   }

   #[test]
   fn verification_files_serve_safe_root_files_and_reject_traversal() {
      let mut files = BTreeMap::new();
      files.insert("ads-verify.html".to_owned(), "<html>ok</html>".to_owned());
      files.insert("sw.js".to_owned(), "self.addEventListener('push',()=>{});".to_owned());
      files.insert("../etc/passwd".to_owned(), "bad".to_owned());
      let store = AdsStore::in_memory(AdsConfig {
         verification_files: files,
         ..AdsConfig::default()
      });
      assert_eq!(
         store.verification_file("/ads-verify.html"),
         Some(("<html>ok</html>".to_owned(), "text/html; charset=utf-8"))
      );
      assert_eq!(
         store.verification_file("/sw.js"),
         Some((
            "self.addEventListener('push',()=>{});".to_owned(),
            "application/javascript; charset=utf-8"
         ))
      );
      assert_eq!(store.verification_file("/../etc/passwd"), None);
      assert_eq!(store.verification_file("/elonmusk"), None);
   }
}
