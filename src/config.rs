use std::{
   fs,
   net::IpAddr,
   path::Path,
   process::Command,
};

use serde::{
   Deserialize,
   Serialize,
};

use crate::{
   error::{
      Error,
      Result,
   },
   types::Prefs,
};

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum GifTranscodingMode {
   Off,
   #[default]
   Local,
   External,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GifTranscodingConfig {
   #[serde(default)]
   pub mode:            GifTranscodingMode,
   #[serde(default = "default_gif_cache_dir", rename = "cacheDir")]
   pub cache_dir:       String,
   #[serde(default = "default_gif_cache_max_mb", rename = "cacheMaxMb")]
   pub cache_max_mb:    u64,
   #[serde(default, rename = "externalDomain")]
   pub external_domain: String,
}

impl Default for GifTranscodingConfig {
   fn default() -> Self {
      Self {
         mode:            GifTranscodingMode::Local,
         cache_dir:       default_gif_cache_dir(),
         cache_max_mb:    default_gif_cache_max_mb(),
         external_domain: String::new(),
      }
   }
}

const fn default_client_budget() -> bool {
   true
}

fn default_gif_cache_dir() -> String {
   "./cache/gif".to_owned()
}
const fn default_gif_cache_max_mb() -> u64 {
   512
}

#[derive(Debug, Clone, Deserialize)]
#[expect(
   clippy::struct_field_names,
   reason = "config field in Config mirrors TOML structure"
)]
pub struct Config {
   pub server:          ServerConfig,
   pub cache:           CacheConfig,
   pub config:          AppConfig,
   #[serde(default)]
   pub preferences:     PreferencesConfig,
   #[serde(default, rename = "gifTranscoding")]
   pub gif_transcoding: GifTranscodingConfig,
   #[serde(default)]
   pub donations:       DonationsConfig,
   /// Cloudflare Turnstile keys. The search checkbox is `turnstile.search`;
   /// Anti-DDoS uses the keys on its own.
   #[serde(default)]
   pub turnstile:       TurnstileConfig,
   /// Controls who may run searches (`pass_only`, `turnstile`, or `off`).
   /// Overridden at runtime from `/admin/stats` (or `/search-pass`) and stored
   /// in Postgres.
   #[serde(default, rename = "searchGate")]
   pub search_gate:     SearchGateConfig,
   /// Paid pass that unlocks search and the JSON API. Paid through the donation
   /// providers.
   #[serde(default)]
   pub pass:            PassConfig,
   /// Turnstile in front of floods that drain the account pool.
   #[serde(default, rename = "antiDdos", alias = "scrape")]
   pub anti_ddos:       AntiDdosConfig,
   /// Where people reach the operator. Shown on `/contact`.
   #[serde(default)]
   pub contact:         ContactConfig,
   /// The account seller the search pools are refilled from. The thresholds
   /// are set on `/admin/stats/autobuy`, not here.
   #[serde(default)]
   pub autobuy:         AutobuyConfig,
   /// Each profile's first page of posts, kept in a Postgres database of its
   /// own and served from it in place of calls to X.
   #[serde(default, rename = "pageStore")]
   pub page_store:      PageStoreConfig,
   /// Precomputed `{scheme}://{hostname}` value set in `Config::load`.
   #[serde(skip)]
   pub url_prefix:      String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
   #[serde(default = "default_hostname")]
   pub hostname:             String,
   #[serde(default = "default_title")]
   pub title:                String,
   #[serde(default = "default_address")]
   pub address:              String,
   #[serde(default = "default_port")]
   pub port:                 u16,
   #[serde(default, rename = "publicPort")]
   pub public_port:          Option<u16>,
   #[serde(default)]
   pub https:                bool,
   #[serde(
      default = "default_http_max_connections",
      rename = "httpMaxConnections"
   )]
   pub http_max_connections: u32,
   #[serde(default = "default_static_dir", rename = "staticDir")]
   pub static_dir:           String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CacheConfig {
   #[serde(default = "default_list_minutes", rename = "listMinutes")]
   pub list_minutes: u64,
   #[serde(default = "default_rss_minutes", rename = "rssMinutes")]
   pub rss_minutes:  u64,
   #[serde(default = "default_max_entries", rename = "maxEntries")]
   pub max_entries:  usize,
}

#[derive(Debug, Clone, Deserialize)]
#[expect(
   clippy::struct_excessive_bools,
   reason = "mirrors TOML config booleans"
)]
pub struct AppConfig {
   #[serde(rename = "hmacKey")]
   pub hmac_key:                String,
   /// IndexNow ownership key. Served at `/{key}.txt` when it is 8–128 hex
   /// characters. Empty disables the file. Keep the real value in the
   /// gitignored config, not the public repo.
   #[serde(default, rename = "indexNowKey")]
   pub indexnow_key:            String,
   #[serde(default, rename = "base64Media")]
   pub base64_media:            bool,
   #[serde(default = "default_true", rename = "enableRSS")]
   pub enable_rss:              bool,
   #[serde(default = "default_client_budget", rename = "clientBudget")]
   pub client_budget:           bool,
   #[serde(default, rename = "trustedProxies")]
   pub trusted_proxies:         Vec<String>,
   #[serde(default, rename = "rateLimitedMessage")]
   pub rate_limited_message:    Vec<String>,
   #[serde(default, rename = "clientBudgetMessage")]
   pub client_budget_message:   Vec<String>,
   #[serde(default, rename = "internalErrorMessage")]
   pub internal_error_message:  Vec<String>,
   #[serde(default, rename = "enableDebug")]
   pub enable_debug:            bool,
   #[serde(default, rename = "debugToken")]
   pub debug_token:             String,
   #[serde(default)]
   pub proxy:                   String,
   #[serde(default, rename = "proxyAuth")]
   pub proxy_auth:              String,
   #[serde(default, rename = "apiProxy")]
   pub api_proxy:               String,
   /// `host:port:user:pass` SOCKS5 list used for X API calls.
   #[serde(default, rename = "socksProxiesFile")]
   pub socks_proxies_file:      String,
   /// Exits used in turn, one per request, only after the direct address
   /// gets an HTML 429. Lines are `http://user:pass@host:port`,
   /// `socks5h://user:pass@host:port`, or `host:port:user:pass` (HTTP).
   #[serde(default, rename = "fallbackProxiesFile")]
   pub fallback_proxies_file:   String,
   /// session id → SOCKS5 port pins so each account keeps the same exit IP.
   #[serde(default, rename = "sessionProxiesFile")]
   pub session_proxies_file:    String,
   #[serde(default, rename = "disableTid")]
   pub disable_tid:             bool,
   /// Solve Cloudflare's JSD challenge and attach the resulting `cf_clearance`
   /// cookie to search calls. One solve failure (the challenge changing) trips
   /// a circuit breaker that disables the whole flow until restart; search then
   /// continues without the cookie. Shown on the admin dashboard.
   #[serde(default = "default_true", rename = "searchClearance")]
   pub search_clearance:        bool,
   /// Read about-account data from X-Posed's public cache before asking X.
   #[serde(default, rename = "xPosedCommunityCache")]
   pub x_posed_community_cache: bool,
   #[serde(default = "default_max_concurrent_reqs", rename = "maxConcurrentReqs")]
   pub max_concurrent_reqs:     u32,
   #[serde(default = "default_paid_emoji", rename = "paidEmoji")]
   pub paid_emoji:              String,
   #[serde(default = "default_ai_emoji", rename = "aiEmoji")]
   pub ai_emoji:                String,
   /// Kagi session token for server-side translation (inline value).
   #[serde(default, rename = "kagiToken")]
   pub kagi_token:              String,
   /// Path to a file containing the Kagi session token.
   #[serde(default, rename = "kagiTokenFile")]
   pub kagi_token_file:         String,
}

#[derive(Clone, Deserialize, Default)]
pub struct DonationsConfig {
   #[serde(default = "default_goal_cents", rename = "goalCents")]
   pub goal_cents:    i64,
   /// Kept so older config files still load. The public counter is monthly and
   /// ignores this date.
   #[serde(default = "default_goal_deadline", rename = "goalDeadline")]
   pub goal_deadline: String,
   #[serde(default = "default_ledger_file", rename = "ledgerFile")]
   pub ledger_file:   String,
   #[serde(default)]
   pub stripe:        StripeDonationConfig,
   #[serde(default)]
   pub nowpayments:   NowPaymentsDonationConfig,
   #[serde(default)]
   pub lzt:           LztDonationConfig,
}

#[derive(Clone, Deserialize, Default)]
pub struct TurnstileConfig {
   /// Checkbox in front of search, search RSS, and quote search.
   /// Anti-DDoS still uses the keys when this is false.
   #[serde(default)]
   pub search:     bool,
   #[serde(default, rename = "siteKey")]
   pub site_key:   String,
   #[serde(default, rename = "secretKey")]
   pub secret_key: String,
}

impl TurnstileConfig {
   #[must_use]
   pub fn configured(&self) -> bool {
      !self.site_key.is_empty() && !self.secret_key.is_empty()
   }

   /// Search asks for the checkbox only when this is on and both keys are set.
   #[must_use]
   pub fn guards_search(&self) -> bool {
      self.search && self.configured()
   }
}

/// Who may use search (`/search`, `/hashtag/*`, `/*/search`, quote search,
/// search RSS, and agent search endpoints).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchGateMode {
   /// Only active paid search-pass holders may search; free visitors are
   /// blocked.
   PassOnly,
   /// Free visitors solve a 5-minute Cloudflare Turnstile checkbox; search-pass
   /// holders skip it.
   Turnstile,
   /// Search gate is off; all visitors may search freely.
   #[default]
   Off,
   /// Maintenance mode: only authenticated administrators may run searches
   /// (blocks free users, whitelisted IPs, and non-admin paid pass / API key
   /// callers so search bugs can be debugged in isolation).
   AdminOnly,
   /// Maintenance mode: web search requires Turnstile. Public web search
   /// is optional, and the search API is limited to approved pass accounts.
   /// Search RSS and agent search are disabled.
   BrowserMaintenance,
}

impl SearchGateMode {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::PassOnly => "pass_only",
         Self::Turnstile => "turnstile",
         Self::Off => "off",
         Self::AdminOnly => "admin_only",
         Self::BrowserMaintenance => "browser_maintenance",
      }
   }

   #[must_use]
   pub fn parse(raw: &str) -> Option<Self> {
      match raw.trim().to_ascii_lowercase().as_str() {
         "pass_only" | "pass-only" | "paid_only" | "paid-only" | "paid" => Some(Self::PassOnly),
         "turnstile" | "checkbox" => Some(Self::Turnstile),
         "off" | "open" | "disabled" => Some(Self::Off),
         "admin_only" | "admin-only" | "maintenance" | "admin" => Some(Self::AdminOnly),
         "browser_maintenance" | "browser-maintenance" => Some(Self::BrowserMaintenance),
         _ => None,
      }
   }

   #[must_use]
   pub const fn requires_turnstile(self) -> bool {
      matches!(self, Self::Turnstile | Self::BrowserMaintenance)
   }

   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::PassOnly => "Paid pass only",
         Self::Turnstile => "Turnstile checkbox",
         Self::Off => "Off (open)",
         Self::AdminOnly => "Maintenance (admin only)",
         Self::BrowserMaintenance => "Maintenance (configurable)",
      }
   }
}

/// `[searchGate]` in the configuration file.
///
/// This is where the search gate starts. `search_gate::SearchGate` holds the
/// setting in force: an operator can change it live from the admin panel
/// without a restart, and what is saved there is kept in Postgres over this
/// section at every start after.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct SearchGateConfig {
   #[serde(default)]
   pub mode:                      Option<SearchGateMode>,
   /// Whether free visitors may use browser search during maintenance.
   #[serde(default, rename = "maintenancePublicSearch")]
   pub maintenance_public_search: Option<bool>,
   /// Whether all JSON API (`/api/*`) and agent tool (`/mcp`, `/a2a`) access is
   /// in maintenance mode (administrators only).
   #[serde(default, rename = "apiMaintenance")]
   pub api_maintenance:           Option<bool>,
}

impl SearchGateConfig {
   /// The starting mode from the configuration file. When `[searchGate] mode`
   /// is omitted, falls back to `[turnstile] search`.
   #[must_use]
   pub fn resolve(&self, turnstile: &TurnstileConfig) -> SearchGateMode {
      self.mode.unwrap_or_else(|| {
         if turnstile.guards_search() {
            SearchGateMode::Turnstile
         } else {
            SearchGateMode::Off
         }
      })
   }
}

#[derive(Clone, Debug, Deserialize)]
pub struct PassConfig {
   #[serde(default = "default_pass_cents", rename = "priceCents")]
   pub price_cents:   i64,
   /// Node module that mails a buyer their login. Empty leaves email off.
   #[serde(default)]
   pub mailer:        String,
   /// The module's export, called as `send(mailAccounts, message, log)`.
   #[serde(default = "default_mailer_export", rename = "mailerExport")]
   pub mailer_export: String,
   /// Handed to that export as its first argument.
   #[serde(default, rename = "mailAccounts")]
   pub mail_accounts: String,
}

impl Default for PassConfig {
   fn default() -> Self {
      Self {
         price_cents:   default_pass_cents(),
         mailer:        String::new(),
         mailer_export: default_mailer_export(),
         mail_accounts: String::new(),
      }
   }
}

const fn default_pass_cents() -> i64 {
   670
}

/// The Anti-DDoS gate: a Turnstile in front of visitors whose traffic is
/// draining the account pool. Read from headers Cloudflare sets, and only
/// when the request came through a trusted proxy.
///
/// This is where the gate's settings start. `gate` holds the ones in force:
/// an operator changes them on `/admin/stats/antiddos` without a restart,
/// and what is saved there is written to Postgres under these same names
/// and read back over the file at the next start.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct AntiDdosConfig {
   #[serde(default = "default_true")]
   pub enabled:              bool,
   /// Networks challenged on every page, from the `asn-num` header.
   #[serde(default = "default_blocked_asns", rename = "blockedAsns")]
   pub blocked_asns:         Vec<u32>,
   /// Countries challenged while their page rate is above
   /// `surgePerMinute`, from `cf-ipcountry`.
   #[serde(default = "default_watched_countries", rename = "watchedCountries")]
   pub watched_countries:    Vec<String>,
   #[serde(default = "default_surge_per_minute", rename = "surgePerMinute")]
   pub surge_per_minute:     u32,
   /// How long one solved check lets a visitor's address through.
   #[serde(default = "default_gate_pass_minutes", rename = "passMinutes")]
   pub pass_minutes:         i64,
   /// Challenge every visitor while the pool is being drained. Raised and
   /// lifted by `pressure`, not by hand.
   #[serde(default = "default_true")]
   pub automatic:            bool,
   /// Fallback share, in percent, that counts as a flood.
   #[serde(default = "default_flood_percent", rename = "floodPercent")]
   pub flood_percent:        u32,
   /// Minutes of reports that share is taken over. One X rate-limit window
   /// by default: a spent pool refills on that beat, and the minute before
   /// it does reads 99% whether or not anything is flooding the site. `1`
   /// judges every minute on its own.
   #[serde(
      default = "default_flood_window_minutes",
      rename = "floodWindowMinutes"
   )]
   pub flood_window_minutes: u32,
   /// Sustained fallback share, in percent, that counts as a flood once held
   /// for `sustainedMinutes` (`0` disables it).
   #[serde(default = "default_sustained_percent", rename = "sustainedPercent")]
   pub sustained_percent:    u32,
   /// Consecutive minutes at or above `sustainedPercent` before raising the
   /// gate.
   #[serde(default = "default_sustained_minutes", rename = "sustainedMinutes")]
   pub sustained_minutes:    u32,
   /// How long the verdict outlives the last report at or above
   /// `floodPercent`.
   #[serde(default = "default_flood_hold_minutes", rename = "floodHoldMinutes")]
   pub flood_hold_minutes:   i64,
   /// Every visitor is checked, wherever they come from, until the operator
   /// turns it off.
   #[serde(default)]
   pub everyone:             bool,
}

impl AntiDdosConfig {
   #[must_use]
   pub const fn gates_everyone(&self) -> bool {
      self.enabled && self.everyone
   }
}

impl Default for AntiDdosConfig {
   fn default() -> Self {
      Self {
         enabled:              true,
         blocked_asns:         default_blocked_asns(),
         watched_countries:    default_watched_countries(),
         surge_per_minute:     default_surge_per_minute(),
         pass_minutes:         default_gate_pass_minutes(),
         automatic:            true,
         flood_percent:        crate::pressure::DEFAULT_PERCENT,
         flood_window_minutes: crate::pressure::DEFAULT_WINDOW_MINUTES,
         sustained_percent:    crate::pressure::DEFAULT_SUSTAINED_PERCENT,
         sustained_minutes:    crate::pressure::DEFAULT_SUSTAINED_MINUTES,
         flood_hold_minutes:   crate::pressure::DEFAULT_HOLD_MINUTES,
         everyone:             false,
      }
   }
}

const fn default_flood_percent() -> u32 {
   crate::pressure::DEFAULT_PERCENT
}

const fn default_flood_window_minutes() -> u32 {
   crate::pressure::DEFAULT_WINDOW_MINUTES
}

const fn default_sustained_percent() -> u32 {
   crate::pressure::DEFAULT_SUSTAINED_PERCENT
}

const fn default_sustained_minutes() -> u32 {
   crate::pressure::DEFAULT_SUSTAINED_MINUTES
}

const fn default_flood_hold_minutes() -> i64 {
   crate::pressure::DEFAULT_HOLD_MINUTES
}

/// Tencent Cloud's international network, where the Singapore scraper runs.
fn default_blocked_asns() -> Vec<u32> {
   vec![132_203]
}

fn default_watched_countries() -> Vec<String> {
   vec!["SG".to_owned()]
}

/// Singapore readers outside Tencent ask for well under this.
const fn default_surge_per_minute() -> u32 {
   300
}

const fn default_gate_pass_minutes() -> i64 {
   60
}

/// Operator contacts. Each one left empty is left off the page.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ContactConfig {
   /// `https://t.me/...`
   #[serde(default)]
   pub telegram: String,
   /// `@user:server`
   #[serde(default)]
   pub matrix:   String,
   /// Session account ID, 66 hex characters.
   #[serde(default)]
   pub session:  String,
   #[serde(default)]
   pub email:    String,
}

impl ContactConfig {
   #[must_use]
   pub fn any(&self) -> bool {
      [&self.telegram, &self.matrix, &self.session, &self.email]
         .iter()
         .any(|value| !value.is_empty())
   }
}

/// The page store: each profile's first page of posts, kept in the Postgres
/// database `TEAPOT_STORE_DATABASE_URL` names. Off unless enabled: it needs a
/// database of its own, and that database grows by tens of gigabytes a day on
/// a busy instance.
#[derive(Clone, Debug, Deserialize)]
pub struct PageStoreConfig {
   #[serde(default)]
   pub enabled:      bool,
   /// Whether stored pages are served. Off, the store only keeps what X
   /// answers, and every page still comes from X.
   #[serde(default = "default_page_store_serve")]
   pub serve:        bool,
   /// The most disk the store's database may take, in GiB. Past it, the
   /// oldest day of pages is dropped.
   #[serde(default = "default_page_store_max_gb", rename = "maxGb")]
   pub max_gb:       u64,
   /// Per-process budget in MiB for compressed public snapshots, headers
   /// and short-lived cache hints. Zero disables the memory tier.
   #[serde(default, rename = "memoryMb")]
   pub memory_mb:    u32,
   /// Maximum no-check window in hours for profiles quiet for at least a
   /// week. Zero leaves the normal three-minute freshness window in place.
   #[serde(default, rename = "quietHours")]
   pub quiet_hours:  u64,
   /// Rolling age limit for other answers, including stale fallbacks, in
   /// hours (maximum 24). Routes may set shorter freshness windows. Zero
   /// disables this part of the store.
   #[serde(default, rename = "answerHours")]
   pub answer_hours: u64,
   /// Whether to run 1-in-50 background accuracy audits against X for served
   /// first pages and reply-less posts. Off by default to conserve X quota.
   #[serde(default)]
   pub audit:        bool,
}

impl Default for PageStoreConfig {
   fn default() -> Self {
      Self {
         enabled:      false,
         serve:        default_page_store_serve(),
         max_gb:       default_page_store_max_gb(),
         memory_mb:    0,
         quiet_hours:  0,
         answer_hours: 0,
         audit:        false,
      }
   }
}

const fn default_page_store_serve() -> bool {
   true
}

const fn default_page_store_max_gb() -> u64 {
   100
}

fn default_mailer_export() -> String {
   "sendMail".to_owned()
}

/// Where X accounts are bought when the search pools run low, and the key
/// that spends the wallet there. Both are needed before anything is bought.
#[derive(Clone, Default, Deserialize)]
pub struct AutobuyConfig {
   /// The seller's address without a path, as in `http://203.0.113.7:5000`.
   #[serde(default, rename = "baseUrl")]
   pub base_url: String,
   /// The `tsa_live_…` key, sent as `X-Api-Key`.
   #[serde(default, rename = "apiKey")]
   pub api_key:  String,
}

impl AutobuyConfig {
   #[must_use]
   pub fn configured(&self) -> bool {
      !self.base_url.is_empty() && !self.api_key.is_empty()
   }

   /// Trim both values, and keep them only if they can be used: an address
   /// that is `http://` or `https://`, and a key that fits in a header. `Err`
   /// names what is wrong, and leaves the section unconfigured.
   fn settle(&mut self) -> std::result::Result<(), &'static str> {
      let base_url = self.base_url.trim().trim_end_matches('/').to_owned();
      let api_key = self.api_key.trim().to_owned();
      self.base_url.clear();
      self.api_key.clear();
      if base_url.is_empty() && api_key.is_empty() {
         return Ok(());
      }
      if base_url.is_empty() {
         return Err("autobuy.apiKey is set without autobuy.baseUrl");
      }
      if api_key.is_empty() {
         return Err("autobuy.baseUrl is set without autobuy.apiKey");
      }
      if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
         return Err("autobuy.baseUrl must start with http:// or https://");
      }
      if !api_key.bytes().all(|byte| byte.is_ascii_graphic()) {
         return Err("autobuy.apiKey has characters a header cannot carry");
      }
      self.base_url = base_url;
      self.api_key = api_key;
      Ok(())
   }
}

impl std::fmt::Debug for AutobuyConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("AutobuyConfig")
         .field("base_url", &self.base_url)
         .field("configured", &self.configured())
         .finish()
   }
}

impl std::fmt::Debug for TurnstileConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("TurnstileConfig")
         .field("search", &self.search)
         .field("configured", &self.configured())
         .finish()
   }
}

impl std::fmt::Debug for DonationsConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("DonationsConfig")
         .field("goal_cents", &self.goal_cents)
         .field("goal_deadline", &self.goal_deadline)
         .field("ledger_file", &self.ledger_file)
         .field("stripe", &self.stripe.configured())
         .field("nowpayments", &self.nowpayments.configured())
         .field("lzt", &self.lzt.configured())
         .finish()
   }
}

#[derive(Clone, Deserialize, Default)]
pub struct StripeDonationConfig {
   #[serde(default, rename = "secretKey")]
   pub secret_key:     String,
   #[serde(default, rename = "webhookSecret")]
   pub webhook_secret: String,
}

impl StripeDonationConfig {
   pub fn configured(&self) -> bool {
      !self.secret_key.is_empty()
   }
}

impl std::fmt::Debug for StripeDonationConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("StripeDonationConfig")
         .field("configured", &self.configured())
         .finish()
   }
}

#[derive(Clone, Deserialize, Default)]
pub struct NowPaymentsDonationConfig {
   #[serde(default, rename = "apiKey")]
   pub api_key:    String,
   #[serde(default, rename = "ipnSecret")]
   pub ipn_secret: String,
}

impl NowPaymentsDonationConfig {
   pub fn configured(&self) -> bool {
      !self.api_key.is_empty()
   }
}

impl std::fmt::Debug for NowPaymentsDonationConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("NowPaymentsDonationConfig")
         .field("configured", &self.configured())
         .field("ipn", &!self.ipn_secret.is_empty())
         .finish()
   }
}

#[derive(Clone, Deserialize)]
pub struct LztDonationConfig {
   #[serde(default, rename = "accessToken")]
   pub access_token: String,
   #[serde(default, rename = "merchantId")]
   pub merchant_id:  u64,
   #[serde(default, rename = "secretKey")]
   pub secret_key:   String,
   #[serde(default = "default_lzt_currency")]
   pub currency:     String,
}

impl Default for LztDonationConfig {
   fn default() -> Self {
      Self {
         access_token: String::new(),
         merchant_id:  0,
         secret_key:   String::new(),
         currency:     default_lzt_currency(),
      }
   }
}

impl LztDonationConfig {
   pub fn configured(&self) -> bool {
      !self.access_token.is_empty() && self.merchant_id > 0
   }
}

impl std::fmt::Debug for LztDonationConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("LztDonationConfig")
         .field("configured", &self.configured())
         .field("merchant_id", &self.merchant_id)
         .field("currency", &self.currency)
         .field("webhook", &!self.secret_key.is_empty())
         .finish()
   }
}

fn default_goal_cents() -> i64 {
   45_000
}

fn default_goal_deadline() -> String {
   "2026-10-23".to_owned()
}

fn default_ledger_file() -> String {
   "donations.json".to_owned()
}

fn default_lzt_currency() -> String {
   "usd".to_owned()
}

fn env_nonempty(name: &str) -> Option<String> {
   std::env::var(name)
      .ok()
      .map(|value| value.trim().to_owned())
      .filter(|value| !value.is_empty())
}

fn apply_donation_env(donations: &mut DonationsConfig) {
   if let Some(value) = env_nonempty("STRIPE_SECRET_KEY") {
      donations.stripe.secret_key = value;
   }
   if let Some(value) = env_nonempty("STRIPE_WEBHOOK_SECRET") {
      donations.stripe.webhook_secret = value;
   }
   if let Some(value) = env_nonempty("NOWPAYMENTS_API_KEY") {
      donations.nowpayments.api_key = value;
   }
   if let Some(value) = env_nonempty("NOWPAYMENTS_IPN_SECRET") {
      donations.nowpayments.ipn_secret = value;
   }
   if let Some(value) = env_nonempty("LZT_ACCESS_TOKEN") {
      donations.lzt.access_token = value;
   }
   if let Some(value) = env_nonempty("LZT_SECRET_KEY") {
      donations.lzt.secret_key = value;
   }
   if let Some(value) = env_nonempty("LZT_MERCHANT_ID")
      && let Ok(id) = value.parse::<u64>()
   {
      donations.lzt.merchant_id = id;
   }
   if let Some(value) = env_nonempty("LZT_CURRENCY") {
      donations.lzt.currency = value.to_ascii_lowercase();
   }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PreferencesConfig {
   #[serde(default = "default_theme")]
   pub theme:           String,
   #[serde(default, rename = "replaceTwitter")]
   pub replace_twitter: String,
   #[serde(default, rename = "replaceYouTube")]
   pub replace_youtube: String,
   #[serde(default, rename = "replaceReddit")]
   pub replace_reddit:  String,
   #[serde(default, rename = "infiniteScroll")]
   pub infinite_scroll: bool,
   /// Reply order on a post's page for a visitor who has not picked one:
   /// `relevance`, `likes` or `recency`. Empty is `relevance`, X's own
   /// ranking, which X takes about half as long again over as the other two.
   /// Set to `likes`, thread feeds are asked for in that order as well.
   #[serde(default, rename = "replySort")]
   pub reply_sort:      String,
}

// Default value functions
fn default_hostname() -> String {
   "localhost".to_owned()
}
fn default_title() -> String {
   "teapawt".to_owned()
}
fn default_address() -> String {
   "0.0.0.0".to_owned()
}
const fn default_port() -> u16 {
   8080
}
const fn default_http_max_connections() -> u32 {
   100
}
fn default_static_dir() -> String {
   "./public".to_owned()
}
const fn default_list_minutes() -> u64 {
   120
}
const fn default_rss_minutes() -> u64 {
   10
}
const fn default_max_entries() -> usize {
   50_000
}
const fn default_max_concurrent_reqs() -> u32 {
   2
}
fn default_theme() -> String {
   "black".to_owned()
}
fn default_paid_emoji() -> String {
   "🤝".to_owned()
}
fn default_ai_emoji() -> String {
   "🤖".to_owned()
}
const fn default_true() -> bool {
   true
}

impl Config {
   #[expect(clippy::cognitive_complexity, reason = "validation is straightforward")]
   pub fn load<P>(path: P) -> Result<Self>
   where
      P: AsRef<Path>,
   {
      let content = fs::read_to_string(path)?;
      let mut config = toml::from_str::<Self>(&content)?;
      let hmac_key = config.config.hmac_key.trim();
      if hmac_key.is_empty() || hmac_key == "secretkey" || hmac_key.len() < 32 {
         return Err(Error::InvalidConfig(
            "config.hmacKey must be a non-default secret with at least 32 characters".into(),
         ));
      }
      if config.config.enable_debug && config.config.debug_token.len() < 32 {
         return Err(Error::InvalidConfig(
            "config.debugToken must be set to at least 32 characters when enableDebug is true"
               .into(),
         ));
      }
      // A typo here is invisible at runtime and silently collapses every
      // visitor behind the proxy into one shared budget, so refuse to start.
      for proxy in &config.config.trusted_proxies {
         if proxy.parse::<IpAddr>().is_err() {
            return Err(Error::InvalidConfig(format!(
               "config.trustedProxies entry {proxy:?} is not an IP address"
            )));
         }
      }
      if config.server.http_max_connections == 0 {
         return Err(Error::InvalidConfig(
            "server.httpMaxConnections must be greater than zero".into(),
         ));
      }
      if config.config.max_concurrent_reqs == 0 {
         return Err(Error::InvalidConfig(
            "config.maxConcurrentReqs must be greater than zero".into(),
         ));
      }
      if config.cache.max_entries == 0 {
         return Err(Error::InvalidConfig(
            "cache.maxEntries must be greater than zero".into(),
         ));
      }
      if config.cache.list_minutes == 0 || config.cache.rss_minutes == 0 {
         return Err(Error::InvalidConfig(
            "cache listMinutes and rssMinutes must be greater than zero".into(),
         ));
      }
      if config.pass.price_cents < crate::donations::MIN_CENTS {
         return Err(Error::InvalidConfig(
            "pass.priceCents must be at least 100".into(),
         ));
      }
      // Validate GIF transcoding config
      match config.gif_transcoding.mode {
         GifTranscodingMode::Local => {
            if Command::new("ffmpeg").arg("-version").output().is_err() {
               tracing::error!(
                  "gifTranscoding.mode is 'local' but ffmpeg was not found on PATH — falling back \
                   to 'off'"
               );
               config.gif_transcoding.mode = GifTranscodingMode::Off;
            }
         },
         GifTranscodingMode::External => {
            if config.gif_transcoding.external_domain.is_empty() {
               tracing::error!(
                  "gifTranscoding.mode is 'external' but externalDomain is empty — falling back \
                   to 'off'"
               );
               config.gif_transcoding.mode = GifTranscodingMode::Off;
            }
         },
         GifTranscodingMode::Off => {},
      }

      // A misspelt order would otherwise read as relevance without a word.
      let reply_sort = config.preferences.reply_sort.trim();
      let known = Prefs::normalize_reply_sort(Some(reply_sort));
      if known.is_none() && !reply_sort.is_empty() {
         tracing::error!(
            "preferences.replySort {reply_sort:?} is not relevance, likes or recency — falling \
             back to relevance"
         );
      }
      known
         .unwrap_or("relevance")
         .clone_into(&mut config.preferences.reply_sort);

      // The Kagi token file takes precedence over the inline value
      if !config.config.kagi_token_file.is_empty() {
         match fs::read_to_string(&config.config.kagi_token_file) {
            Ok(token) => {
               token.trim().clone_into(&mut config.config.kagi_token);
               tracing::info!("Loaded Kagi token from {}", config.config.kagi_token_file);
            },
            Err(err) => {
               tracing::error!(
                  "Failed to read kagiTokenFile '{}': {err}",
                  config.config.kagi_token_file
               );
            },
         }
      }
      if !config.config.kagi_token.is_empty() {
         tracing::info!("Kagi Translate enabled for server-side translations");
      }

      apply_donation_env(&mut config.donations);
      tracing::info!(
         stripe = config.donations.stripe.configured(),
         nowpayments = config.donations.nowpayments.configured(),
         lzt = config.donations.lzt.configured(),
         "donation providers"
      );

      // A seller that cannot be used leaves account buying off. The site
      // does not need it to run, so this is not a reason to refuse to start.
      if let Err(problem) = config.autobuy.settle() {
         tracing::error!("{problem} — account auto-buy stays off");
      }

      let scheme = if config.server.https { "https" } else { "http" };
      let default_port = if config.server.https { 443 } else { 80 };
      let url_port = config.server.public_port.unwrap_or(config.server.port);
      if url_port == default_port || config.server.hostname.contains(':') {
         config.url_prefix = format!("{scheme}://{}", config.server.hostname);
      } else {
         config.url_prefix = format!("{scheme}://{}:{}", config.server.hostname, url_port);
      }
      Ok(config)
   }

   /// Get the full URL prefix for generating links.
   pub fn url_prefix(&self) -> &str {
      &self.url_prefix
   }

   /// An HTTPS instance at `teapot.test` with every optional setting at its
   /// default, for view and route tests.
   #[cfg(test)]
   pub(crate) fn for_tests() -> Self {
      let mut config: Self = toml::from_str(concat!(
         "[server]\n",
         "hostname = \"teapot.test\"\n",
         "title = \"teapot\"\n",
         "https = true\n",
         "port = 443\n",
         "[cache]\n",
         "[config]\n",
         "hmacKey = \"0123456789abcdef0123456789abcdef\"\n",
      ))
      .expect("the test config parses");
      "https://teapot.test".clone_into(&mut config.url_prefix);
      config
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn seller(
      base_url: &str,
      api_key: &str,
   ) -> (AutobuyConfig, std::result::Result<(), &'static str>) {
      let mut config = AutobuyConfig {
         base_url: base_url.to_owned(),
         api_key:  api_key.to_owned(),
      };
      let settled = config.settle();
      (config, settled)
   }

   #[test]
   fn a_seller_is_configured_only_by_an_address_and_a_key_that_can_be_used() {
      let (config, settled) = seller(" http://203.0.113.7:5000/ ", " tsa_live_abc_def\n");
      assert_eq!(settled, Ok(()));
      assert!(config.configured());
      assert_eq!(config.base_url, "http://203.0.113.7:5000");
      assert_eq!(config.api_key, "tsa_live_abc_def");

      // Left empty, account buying is simply off.
      let (config, settled) = seller("", "  ");
      assert_eq!(settled, Ok(()));
      assert!(!config.configured());
      let unset: Config = toml::from_str(concat!(
         "[server]\n[cache]\n[config]\n",
         "hmacKey = \"0123456789abcdef0123456789abcdef\"\n",
      ))
      .unwrap();
      assert!(!unset.autobuy.configured());

      // Half of it, or something that cannot be sent, is reported and off.
      for (base_url, api_key) in [
         ("http://203.0.113.7:5000", ""),
         ("", "tsa_live_abc_def"),
         ("203.0.113.7:5000", "tsa_live_abc_def"),
         ("ftp://203.0.113.7", "tsa_live_abc_def"),
         ("http://203.0.113.7:5000", "tsa live abc"),
         ("http://203.0.113.7:5000", "tsa_live_\u{e9}"),
      ] {
         let (config, settled) = seller(base_url, api_key);
         assert!(settled.is_err(), "{base_url:?} {api_key:?}");
         assert!(!config.configured(), "{base_url:?} {api_key:?}");
         assert!(config.api_key.is_empty());
      }
   }

   #[test]
   fn the_sellers_key_is_read_from_the_file_and_never_printed() {
      let parsed: Config = toml::from_str(concat!(
         "[server]\n[cache]\n[config]\n",
         "hmacKey = \"0123456789abcdef0123456789abcdef\"\n",
         "[autobuy]\n",
         "apiKey = \"tsa_live_0123456789abcdef_secret\"\n",
         "baseUrl = \"http://203.0.113.7:5000\"\n",
      ))
      .unwrap();
      assert!(parsed.autobuy.configured());
      let printed = format!("{:?} {parsed:?}", parsed.autobuy);
      assert!(printed.contains("203.0.113.7"));
      assert!(printed.contains("configured: true"));
      assert!(!printed.contains("tsa_live"));
      assert!(!printed.contains("secret"));
   }

   #[test]
   fn the_example_config_sets_the_gate_as_documented() {
      let example: Config = toml::from_str(include_str!("../config/teapot.example.toml")).unwrap();
      let gate = &example.anti_ddos;
      assert!(gate.enabled && gate.automatic && !gate.everyone);
      assert_eq!(gate.flood_percent, 50);
      assert_eq!(gate.flood_window_minutes, 15);
      assert_eq!((gate.sustained_percent, gate.sustained_minutes), (3, 5));
      assert_eq!(gate.flood_hold_minutes, 15);

      // Left out, the flood share is still taken over X's rate-limit window
      // and not over a single minute.
      let unset: Config = toml::from_str(concat!(
         "[server]\n[cache]\n[config]\n",
         "hmacKey = \"0123456789abcdef0123456789abcdef\"\n",
      ))
      .unwrap();
      assert_eq!(unset.anti_ddos.flood_window_minutes, 15);

      // One minute at a time is how it was judged before, and can be again.
      let by_the_minute: Config = toml::from_str(concat!(
         "[server]\n[cache]\n[config]\n",
         "hmacKey = \"0123456789abcdef0123456789abcdef\"\n",
         "[antiDdos]\n",
         "floodPercent = 99\n",
         "floodWindowMinutes = 1\n",
      ))
      .unwrap();
      assert_eq!(by_the_minute.anti_ddos.flood_percent, 99);
      assert_eq!(by_the_minute.anti_ddos.flood_window_minutes, 1);
   }

   #[test]
   fn the_page_store_is_off_until_a_configuration_turns_it_on() {
      // A deployment that says nothing gets no store: it needs a database of
      // its own. The example ships it off as well.
      let silent: Config = toml::from_str(concat!(
         "[server]\n",
         "[cache]\n",
         "[config]\n",
         "hmacKey = \"0123456789abcdef0123456789abcdef\"\n",
      ))
      .unwrap();
      assert!(!silent.page_store.enabled);
      assert!(silent.page_store.serve);
      assert_eq!(silent.page_store.max_gb, 100);
      assert_eq!(silent.page_store.memory_mb, 0);
      // Asking X about an account every time is the default. Not asking is
      // a choice.
      assert_eq!(silent.page_store.quiet_hours, 0);
      assert_eq!(silent.page_store.answer_hours, 0);
      let example: Config = toml::from_str(include_str!("../config/teapot.example.toml")).unwrap();
      assert!(!example.page_store.enabled);
      assert_eq!(example.page_store.quiet_hours, 0);
      assert_eq!(example.page_store.answer_hours, 0);

      let on: Config = toml::from_str(concat!(
         "[server]\n",
         "[cache]\n",
         "[config]\n",
         "hmacKey = \"0123456789abcdef0123456789abcdef\"\n",
         "[pageStore]\n",
         "enabled = true\n",
         "serve = false\n",
         "maxGb = 1000\n",
         "memoryMb = 1024\n",
         "quietHours = 24\n",
         "answerHours = 12\n",
      ))
      .unwrap();
      assert!(on.page_store.enabled);
      assert!(!on.page_store.serve);
      assert_eq!(on.page_store.max_gb, 1000);
      assert_eq!(on.page_store.memory_mb, 1024);
      assert_eq!(on.page_store.quiet_hours, 24);
      assert_eq!(on.page_store.answer_hours, 12);
   }
}
