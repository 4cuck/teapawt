use std::{
   collections::BTreeMap,
   fs,
   net::IpAddr,
   path::Path,
   process::Command,
};

use serde::{
   Deserialize,
   Serialize,
};

pub use crate::types::{
   RefusedAccountsConfig,
   SearchPacingConfig,
   ViewPacingConfig,
};
use crate::{
   api::methods::{
      RawSearches,
      SendAs,
      Verb,
      Verbs,
   },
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

#[derive(Debug, Clone, Default, Deserialize)]
pub struct GifTranscodingConfig {
   #[serde(default)]
   pub mode:            GifTranscodingMode,
   #[serde(default, rename = "externalDomain")]
   pub external_domain: String,
}

fn default_timezone() -> String {
   crate::api::timezone::DEFAULT_ZONE.to_owned()
}

fn default_timezone_lookup() -> String {
   crate::api::timezone::DEFAULT_LOOKUP.to_owned()
}

const fn default_client_budget() -> bool {
   true
}

#[derive(Debug, Clone, Deserialize)]
#[expect(
   clippy::struct_field_names,
   reason = "config field in Config mirrors TOML structure"
)]
pub struct Config {
   pub server:              ServerConfig,
   pub cache:               CacheConfig,
   pub config:              AppConfig,
   #[serde(default)]
   pub preferences:         PreferencesConfig,
   #[serde(default, rename = "gifTranscoding")]
   pub gif_transcoding:     GifTranscodingConfig,
   #[serde(default)]
   pub donations:           DonationsConfig,
   /// Cloudflare Turnstile keys. The search checkbox is `turnstile.search`;
   /// Anti-DDoS uses the keys on its own.
   #[serde(default)]
   pub turnstile:           TurnstileConfig,
   /// Controls who may run searches (`pass_only`, `turnstile`, or `off`).
   /// Overridden at runtime from `/admin/stats` (or `/search-pass`) and stored
   /// in Postgres.
   #[serde(default, rename = "searchGate")]
   pub search_gate:         SearchGateConfig,
   /// Per-visitor search quotas. Independent of the access gate and upstream
   /// pacing.
   #[serde(default, rename = "searchLimits")]
   pub search_limits:       crate::passes::limits::SearchLimits,
   /// Per-account pacing, daily caps, and warm-up ramp for `SearchTimeline`.
   #[serde(default, rename = "searchPacing")]
   pub search_pacing:       SearchPacingConfig,
   /// Per-account pacing, daily caps, and warm-up ramp for clean view accounts
   /// (`view-clean` and `view-pass`).
   #[serde(default, rename = "viewPacing")]
   pub view_pacing:         ViewPacingConfig,
   /// The GraphQL queries cookie sessions send as a `POST` rather than a
   /// `GET`. Overridden live on `/admin/stats/pacing` and stored in Postgres.
   #[serde(default, rename = "graphqlMethods")]
   pub graphql_methods:     GraphqlMethodsConfig,
   /// What is done with an account X keeps refusing a query: how long it
   /// rests at most, and whether it is moved to the other kind of work.
   /// Overridden live on `/admin/stats/pacing` and stored in Postgres.
   #[serde(default, rename = "refusedAccounts")]
   pub refused_accounts:    RefusedAccountsConfig,
   /// Search-only residential proxy pool with per-provider sticky sessions,
   /// automatic kick-out on credential/bandwidth faults, and telemetry.
   #[serde(default, rename = "residentialProxies")]
   pub residential_proxies: ResidentialProxiesConfig,
   /// Automatic linking of imported Grok Plus accounts to healthy X search
   /// accounts over their residential exit, using the Chrome browser profile.
   #[serde(default, rename = "grokLink")]
   pub grok_link:           GrokLinkConfig,
   /// Paid pass that unlocks search and the JSON API. Paid through the donation
   /// providers.
   #[serde(default)]
   pub pass:                PassConfig,
   /// Turnstile in front of floods that drain the account pool.
   #[serde(default, rename = "antiDdos", alias = "scrape")]
   pub anti_ddos:           AntiDdosConfig,
   /// Cloudflare API credentials and zone IDs for toggling edge Turnstile
   /// (Managed Challenge) and syncing Search Pass whitelisted IPs.
   #[serde(default)]
   pub cloudflare:          CloudflareConfig,
   /// Where people reach the operator. Shown on `/contact`.
   #[serde(default)]
   pub contact:             ContactConfig,
   /// The account seller the search pools are refilled from. The thresholds
   /// are set on `/admin/stats/autobuy`, not here.
   #[serde(default)]
   pub autobuy:             AutobuyConfig,
   /// Temporary, non-intrusive ad settings. Overridden live
   /// on `/admin/stats/ads` and stored in Postgres until reset.
   #[serde(default)]
   pub ads:                 AdsConfig,
   /// Each profile's first page of posts, kept in a Postgres database of its
   /// own and served from it in place of calls to X.
   #[serde(default, rename = "pageStore")]
   pub page_store:          PageStoreConfig,
   /// Precomputed `{scheme}://{hostname}` value set in `Config::load`.
   #[serde(skip)]
   pub url_prefix:          String,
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
   /// The IANA time zone every account says its browser is in, as X's web
   /// client does on each call in a `timezone` header: the zone the exits
   /// are in. Empty sends no such header.
   #[serde(default = "default_timezone")]
   pub timezone:                String,
   /// Ask each exit where it is, once, through itself, and have the
   /// accounts that leave through it say that zone instead: for exits that
   /// are not all in one place, residential proxies above all. `timezone`
   /// is said until an exit has answered and where it cannot be asked.
   #[serde(default, rename = "timezoneFromExit")]
   pub timezone_from_exit:      bool,
   /// What an exit is asked for the zone of the address it leaves from. It
   /// has to answer an IANA zone as plain text, or JSON with it under
   /// `timezone`.
   #[serde(default = "default_timezone_lookup", rename = "timezoneLookup")]
   pub timezone_lookup:         String,
   #[serde(default, rename = "disableTid")]
   pub disable_tid:             bool,
   /// Send `SearchTimeline` as POST instead of the web client's GET. Default
   /// `false` (GET) matches real desktop browsers; set `true` only if X's edge
   /// stops answering GET search requests.
   #[serde(default, rename = "searchUsePost")]
   pub search_use_post:         bool,
   /// Solve Cloudflare's JSD challenge and attach the resulting `cf_clearance`
   /// cookie to search calls. One solve failure (the challenge changing) trips
   /// a circuit breaker that disables the whole flow until restart; search then
   /// continues without the cookie. Shown on the admin dashboard.
   ///
   /// The cookie goes with searches and settings writes only. On every call
   /// it made X's edge rate-limit all the accounts behind an exit as one
   /// visitor (`api::cookies::takes_clearance`).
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
   pub paygate:       PayGateDonationConfig,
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
   /// Degraded results for free searches, independent of the access mode.
   /// The historical name is retained for existing installations. Toggle on
   /// `/admin/stats/search-gate/maintenance`; saved choices override this file.
   #[serde(default, rename = "maintenanceCacheOnly")]
   pub maintenance_cache_only:    bool,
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

/// `[graphqlMethods]` in the configuration file.
///
/// This is where the verb of each GraphQL query starts.
/// `graphql_methods::GraphqlMethods` holds the choice in force: an operator
/// changes it live on `/admin/stats/pacing` without a restart, and what is
/// saved there is kept in Postgres over this section at every start after.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GraphqlMethodsConfig {
   /// Names of the operations a cookie session sends as a `POST`. Left out,
   /// the list is the one in force before the verb could be chosen:
   /// `ListLatestTweetsTimeline`.
   #[serde(default = "default_graphql_post")]
   pub post: Vec<String>,
   /// Names of the operations it sends both ways, one call as a `POST` and
   /// the next as a `GET`, each against its own window at X. A name on both
   /// lists goes out both ways. Every query on neither goes out as a `GET`.
   #[serde(default)]
   pub both: Vec<String>,
   /// Which of X's clients calls go out as: `web`, `android_search` for its
   /// Android app on searches, or `android` for the app on all it can ask. The
   /// two lists are the web client's.
   #[serde(default, rename = "sendAs")]
   pub send_as: SendAs,
   /// What a raw search (`format=raw` on the API) is given: `web` for X's
   /// answer to its web client, byte for byte, `same` for the answer to the
   /// client `send_as` has searches go out as, or `off` for a refusal.
   #[serde(default, rename = "rawSearches")]
   pub raw_searches: RawSearches,
}

impl Default for GraphqlMethodsConfig {
   fn default() -> Self {
      Self {
         post:         default_graphql_post(),
         both:         Vec::new(),
         send_as:      SendAs::Web,
         raw_searches: RawSearches::Web,
      }
   }
}

impl GraphqlMethodsConfig {
   /// The verb of every operation, as the two lists give it.
   #[must_use]
   pub fn verbs(&self) -> Verbs {
      Verbs::from_names(&self.post, &self.both).0
   }

   /// Names in the lists that are no operation this build sends. They change
   /// nothing, and are reported rather than refused so that an operation
   /// dropped from a later build does not keep the site from starting.
   #[must_use]
   pub fn unknown(&self) -> Vec<String> {
      Verbs::from_names(&self.post, &self.both).1
   }
}

fn default_graphql_post() -> Vec<String> {
   Verbs::defaults()
      .names(Verb::Post)
      .into_iter()
      .map(str::to_owned)
      .collect()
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
   /// Cloudflare Edge Turnstile (Managed Challenge) across every configured
   /// Teapot domain, stopping scrapers at Cloudflare's edge before they reach
   /// the origin. Search Pass holders and API keys bypass it.
   #[serde(default, rename = "cloudflareTurnstile")]
   pub cloudflare_turnstile: bool,
}

/// Cloudflare edge API settings for managing anti-scraping Turnstile rules and
/// the `$teapot_pass_ips` bypass list across Teapot zones.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct CloudflareConfig {
   #[serde(default)]
   pub email:           String,
   #[serde(default, rename = "apiKey")]
   pub api_key:         String,
   #[serde(default, rename = "accountId")]
   pub account_id:      String,
   #[serde(default, rename = "passIpListId")]
   pub pass_ip_list_id: String,
   #[serde(default)]
   pub zones:           Vec<String>,
}

impl CloudflareConfig {
   #[must_use]
   pub fn configured(&self) -> bool {
      !self.email.trim().is_empty()
         && !self.api_key.trim().is_empty()
         && !self.zones.is_empty()
   }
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
         cloudflare_turnstile: false,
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

/// Supported residential proxy provider session/targeting syntaxes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResidentialProviderKind {
   /// Proxyrack sticky ports (`10000+`). Never emits `udp=true`.
   /// Username: `{user};country={US}[;city={NewYork}];session={id};
   /// refreshMinutes={<=300}`.
   #[default]
   Proxyrack,
   /// Official IPRoyal (`geo.iproyal.com:12321`).
   /// Password: `{pass}_country-{us}[_state-{newyork}|_city-{city}]_session-{8char}_lifetime-{7d}`.
   Iproyal,
   /// IPRoyal reseller (`iproyal.x.proxiess.com:12321`), which uses a leading
   /// `-` before `country-` and `_` between subsequent parameters. Lifetimes
   /// are a single unit, so the maximum is `7d`, never `168h`.
   /// Password: `{pass}-country-{us}[_state-{newyork}|_city-{city}]_session-{8char}_lifetime-{7d}`.
   IproyalReseller,
   /// Bright Data (`brd.superproxy.io:33335`).
   /// Username: `{user}-country-{us}[-state-{ny}|-city-{newyork}]-session-{alnum}` (session last).
   #[serde(alias = "brightdata")]
   BrightData,
   /// GoProxy / GloryCloud (`proxy.goproxy.com:30000`).
   /// Username: `{user}-country-{US}[-region-{NewYork}|-city-{city}]-session-{alnum}-time-{<=60}`.
   #[serde(alias = "goproxy")]
   GoProxy,
   /// DataImpulse (`gw.dataimpulse.com:10000..=20000` sticky ports; the port is
   /// the session). Username: `{user}__cr.{us}[;state.{new_york}|;city.
   /// {newyork}];sessttl.{mins}`.
   #[serde(alias = "dataimpulse")]
   DataImpulse,
   /// Evomi residential SOCKS5 (`rp.evomi.com:1002`, or HTTP `:1000`).
   /// Password: `{pass}_country-{us}[_region-{ny}|_city-{city}][_latency-{ms}]_hardsession-{10char}`
   /// (when `sessionTtlMinutes == 0`), or `_session-{10char}_lifetime-{<=1440}`.
   #[serde(alias = "evomi")]
   Evomi,
}

impl ResidentialProviderKind {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Proxyrack => "proxyrack",
         Self::Iproyal => "iproyal",
         Self::IproyalReseller => "iproyal_reseller",
         Self::BrightData => "brightdata",
         Self::GoProxy => "goproxy",
         Self::DataImpulse => "dataimpulse",
         Self::Evomi => "evomi",
      }
   }

   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Proxyrack => "Proxyrack",
         Self::Iproyal => "IPRoyal",
         Self::IproyalReseller => "IPRoyal Reseller",
         Self::BrightData => "Bright Data",
         Self::GoProxy => "GoProxy",
         Self::DataImpulse => "DataImpulse",
         Self::Evomi => "Evomi",
      }
   }

   #[must_use]
   pub fn parse(raw: &str) -> Option<Self> {
      match raw.trim().to_ascii_lowercase().as_str() {
         "proxyrack" => Some(Self::Proxyrack),
         "iproyal" => Some(Self::Iproyal),
         "iproyal_reseller" | "iproyal-reseller" | "proxiess" => Some(Self::IproyalReseller),
         "brightdata" | "bright_data" | "bright-data" | "brd" => Some(Self::BrightData),
         "goproxy" | "go_proxy" | "go-proxy" | "glorycloud" => Some(Self::GoProxy),
         "dataimpulse" | "data_impulse" | "data-impulse" => Some(Self::DataImpulse),
         "evomi" => Some(Self::Evomi),
         _ => None,
      }
   }

   /// Maximum documented / verified sticky session duration in minutes (`0`
   /// means the provider retains a session indefinitely while active).
   #[must_use]
   pub const fn default_max_ttl_minutes(self) -> u32 {
      match self {
         // Proxyrack FAQ caps sticky sessions at 300 minutes (`refreshMinutes=300`).
         Self::Proxyrack => 300,
         // Official IPRoyal max is 7 days (`_lifetime-7d`).
         Self::Iproyal => 7 * 24 * 60,
         // IPRoyal reseller lifetimes are a single unit: max `_lifetime-7d`.
         Self::IproyalReseller => 7 * 24 * 60,
         // Bright Data holds a session indefinitely while active (5m idle release).
         Self::BrightData => 0,
         // GoProxy / GloryCloud documents `-time-` sticky up to 60 minutes.
         Self::GoProxy => 60,
         // DataImpulse Help Center documents max `sessttl.1440` (24 hours;
         // older parameter docs say 120, so providers may clamp lower).
         Self::DataImpulse => 24 * 60,
         // Evomi `_hardsession-` keeps the IP indefinitely while online; when
         // `sessionTtlMinutes` is explicitly >0 it maps to `_session-..._lifetime-<=1440`.
         Self::Evomi => 0,
      }
   }

   /// Human-readable description of this provider's max session retention.
   #[must_use]
   pub const fn retention_hint(self) -> &'static str {
      match self {
         Self::Proxyrack => "sticky port 10000+, session=<id>, refreshMinutes=300 (5h max)",
         Self::Iproyal => "8-char session ID, max _lifetime-7d (7 days)",
         Self::IproyalReseller => "8-char session ID, leading '-', max _lifetime-7d (7 days)",
         Self::BrightData => "alphanumeric -session-<id> last, unlimited while active (5m idle)",
         Self::GoProxy => "-session-<id>-time-<mins>, up to 60m sticky",
         Self::DataImpulse => "sticky ports 10000-20000 (port = session) + sessttl.1440 (24h max)",
         Self::Evomi => "SOCKS5 rp.evomi.com:1002 _hardsession-<id> (unlimited) or _session-<id>_lifetime-<mins> (24h max)",
      }
   }
}

/// One residential proxy provider entry under
/// `[[residentialProxies.providers]]`.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct ResidentialProxyProviderConfig {
   pub id:                  String,
   pub name:                String,
   pub kind:                ResidentialProviderKind,
   #[serde(default = "default_true")]
   pub enabled:             bool,
   pub host:                String,
   pub port:                u16,
   /// Upper bound of the sticky port range for port-based providers such as
   /// DataImpulse (`10000..=20000`). Ignored for username/password session
   /// providers.
   #[serde(default, rename = "stickyPortMax")]
   pub sticky_port_max:     Option<u16>,
   pub username:            String,
   pub password:            String,
   /// ISO-3166-1 alpha-2 country code (default `"US"` for lowest latency).
   #[serde(default = "default_us_country")]
   pub country:             String,
   /// Optional state/region target (e.g. `"newyork"` / `"NewYork"`).
   #[serde(default)]
   pub state:               String,
   /// Optional city target (e.g. `"NewYork"`).
   #[serde(default)]
   pub city:                String,
   /// Sticky session TTL in minutes (`0` = provider default / unlimited while
   /// active).
   #[serde(default, rename = "sessionTtlMinutes")]
   pub session_ttl_minutes: u32,
   /// Optional Evomi max-latency filter in milliseconds (`_latency-<ms>`,
   /// e.g. `50`). Only used for Core `evomi` providers when `latencyEnabled`
   /// is true; omitted when disabled, `None`, `0`, `_extended-1`, or on
   /// Evomi Premium (`_mode-quality`).
   #[serde(default, rename = "latencyMs", skip_serializing_if = "Option::is_none")]
   pub latency_ms:          Option<u32>,
   /// Whether to append `_latency-<ms>` to Evomi Core credentials.
   /// Keeping `latencyMs` while turning this off toggles `_latency-` cleanly
   /// without erasing the configured millisecond threshold.
   #[serde(default = "default_true", rename = "latencyEnabled")]
   pub latency_enabled:     bool,
}

impl ResidentialProxyProviderConfig {
   #[must_use]
   pub fn is_evomi_premium(&self) -> bool {
      self.kind == ResidentialProviderKind::Evomi
         && (self.id.eq_ignore_ascii_case("evomi_premium")
            || self.id.eq_ignore_ascii_case("evomi-premium")
            || self.host.to_ascii_lowercase().contains("premium-residential")
            || self.password.contains("_mode-"))
   }
}

fn default_us_country() -> String {
   "US".to_owned()
}

impl std::fmt::Debug for ResidentialProxyProviderConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("ResidentialProxyProviderConfig")
         .field("id", &self.id)
         .field("name", &self.name)
         .field("kind", &self.kind)
         .field("enabled", &self.enabled)
         .field("host", &self.host)
         .field("port", &self.port)
         .field("sticky_port_max", &self.sticky_port_max)
         .field("username", &self.username)
         .field("password", &"[redacted]")
         .field("country", &self.country)
         .field("state", &self.state)
         .field("city", &self.city)
         .field("session_ttl_minutes", &self.session_ttl_minutes)
         .field("latency_ms", &self.latency_ms)
         .field("latency_enabled", &self.latency_enabled)
         .finish()
   }
}

pub const fn default_taper_after_searches() -> u32 {
   100
}

/// `[residentialProxies]` configuration section.
///
/// Used exclusively for search-pool accounts (`search` and `search-pass`).
/// View accounts, media, and scripts continue using the SOCKS5 pool.
/// Changes made on `/admin/stats/proxies` are stored in Postgres and take
/// precedence over the file until reset.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ResidentialProxiesConfig {
   #[serde(default)]
   pub enabled:              bool,
   /// When `enabled` is true, keep each account's creation proxy provider &
   /// sticky session (`signup.proxy` / `proxies.txt` exit) instead of
   /// switching to a random provider.
   #[serde(default = "default_true", rename = "maintainSignupIp")]
   pub maintain_signup_ip:   bool,
   /// Taper search accounts off residential proxies onto the SOCKS5 pool after
   /// completing this many total searches (`0` = disabled). Default is `100`.
   #[serde(default = "default_taper_after_searches", rename = "taperAfterSearches")]
   pub taper_after_searches: u32,
   #[serde(default)]
   pub providers:            Vec<ResidentialProxyProviderConfig>,
}

impl Default for ResidentialProxiesConfig {
   fn default() -> Self {
      Self {
         enabled:              false,
         maintain_signup_ip:   true,
         taper_after_searches: default_taper_after_searches(),
         providers:            Vec::new(),
      }
   }
}

fn default_grok_client_id() -> String {
   "003a0060-e9ce-4916-a44a-040902539af3".to_owned()
}

fn default_grok_authorize_url() -> String {
   "https://auth.x.ai/oauth2/authorize".to_owned()
}

fn default_grok_redirect_uri() -> String {
   "https://x.com/i/premium_sign_up".to_owned()
}

fn default_grok_scope() -> String {
   "openid profile email".to_owned()
}

fn default_grok_link_query_id() -> String {
   "41xngLLE9hOB2vZKJSRjqQ".to_owned()
}

fn default_grok_jwt_query_id() -> String {
   "DIW0leeI6-dvMzdOMJki4w".to_owned()
}

/// `[grokLink]` configuration section.
///
/// Controls the automatic linking of imported Grok Plus / SuperGrok accounts
/// (cookie jars with an `x.ai` `sso` session) to healthy, non-suspended X
/// search accounts. The link is performed over the account's own residential
/// proxy exit using the Google Chrome browser profile, mirroring the OAuth2
/// PKCE flow X's web client runs on `/i/premium_sign_up`. Attaching a paid
/// Grok Plus account raises the X account's rate limits and lowers its chance
/// of a scraping suspension.
///
/// The `clientId`, endpoints, and GraphQL query ids default to the values X
/// currently ships and can be overridden here when X rotates them.
#[derive(Clone, Debug, Deserialize)]
pub struct GrokLinkConfig {
   /// Master switch. When off, imported Grok accounts are stored but never
   /// attached automatically (they can still be attached by hand).
   #[serde(default = "default_true")]
   pub enabled:       bool,
   /// X's OAuth2 client id registered with `auth.x.ai`.
   #[serde(default = "default_grok_client_id", rename = "clientId")]
   pub client_id:     String,
   /// The `auth.x.ai` authorize endpoint the consent is approved against.
   #[serde(default = "default_grok_authorize_url", rename = "authorizeUrl")]
   pub authorize_url: String,
   /// The OAuth2 redirect back to X that carries the authorization code.
   #[serde(default = "default_grok_redirect_uri", rename = "redirectUri")]
   pub redirect_uri:  String,
   /// The requested OAuth2 scope.
   #[serde(default = "default_grok_scope")]
   pub scope:         String,
   /// GraphQL query id for the `LinkGrokAccount` mutation on `x.com`.
   #[serde(default = "default_grok_link_query_id", rename = "linkQueryId")]
   pub link_query_id: String,
   /// GraphQL query id for the `grokAccountJwtQuery` verification query.
   #[serde(default = "default_grok_jwt_query_id", rename = "jwtQueryId")]
   pub jwt_query_id:  String,
}

impl Default for GrokLinkConfig {
   fn default() -> Self {
      Self {
         enabled:       true,
         client_id:     default_grok_client_id(),
         authorize_url: default_grok_authorize_url(),
         redirect_uri:  default_grok_redirect_uri(),
         scope:         default_grok_scope(),
         link_query_id: default_grok_link_query_id(),
         jwt_query_id:  default_grok_jwt_query_id(),
      }
   }
}

impl GrokLinkConfig {
   /// Trim every field and fall back to the shipped default when one is left
   /// blank, so a half-filled `[grokLink]` section can never produce a broken
   /// authorize URL or an empty query id.
   fn settle(&mut self) {
      let fix = |value: &mut String, default: fn() -> String| {
         let trimmed = value.trim().to_owned();
         *value = if trimmed.is_empty() { default() } else { trimmed };
      };
      fix(&mut self.client_id, default_grok_client_id);
      fix(&mut self.authorize_url, default_grok_authorize_url);
      fix(&mut self.redirect_uri, default_grok_redirect_uri);
      fix(&mut self.scope, default_grok_scope);
      fix(&mut self.link_query_id, default_grok_link_query_id);
      fix(&mut self.jwt_query_id, default_grok_jwt_query_id);
   }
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

/// Per-domain ad overrides under `[ads.domains."xitter.cf"]` (keyed by
/// lowercase apex hostname). Any empty/zero field inherits the global `[ads]`
/// value, so one tag works across all domains while still allowing per-domain
/// tag IDs or verification meta tags for individual domain reporting.
#[derive(Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct DomainAdsConfig {
   /// In-Page Push (Native Floater, op=32) tag ID (`0` = inherit).
   #[serde(rename = "inPagePushTagId")]
   pub in_page_push_tag_id: u64,
   /// Interstitial (5s centered floating banner, op=15) tag ID (`0` = inherit).
   #[serde(rename = "interstitialTagId")]
   pub interstitial_tag_id: u64,
   /// Lightbox (75% closable overlay, op=62) tag ID (`0` = inherit).
   #[serde(rename = "lightboxTagId")]
   pub lightbox_tag_id:     u64,
   /// Pop / PopUnder (op=2) tag ID (`0` = inherit).
   #[serde(rename = "popTagId")]
   pub pop_tag_id:          u64,
   /// Extra placement script snippet (`<script ...>`) or one
   /// `https://...` script URL per line.
   #[serde(rename = "scriptTag")]
   pub script_tag:          String,
   /// Optional HTML / script snippet rendered in the left desktop side rail.
   #[serde(rename = "sidebarLeftHtml")]
   pub sidebar_left_html:   String,
   /// Optional HTML / script snippet rendered in the right desktop side rail.
   #[serde(rename = "sidebarRightHtml")]
   pub sidebar_right_html:  String,
   /// Optional HTML / script snippet rendered in a compact footer slot.
   #[serde(rename = "footerHtml")]
   pub footer_html:         String,
   /// Optional smart link / content locker URL used only as a voluntary
   /// non-intrusive sponsor link (never a forced blocking gate).
   #[serde(rename = "smartLinkUrl")]
   pub smart_link_url:      String,
   /// Optional verification meta content for this domain. The meta element's
   /// name comes from `[ads].verificationMetaName`.
   #[serde(rename = "verificationMeta")]
   pub verification_meta:   String,
}

impl DomainAdsConfig {
   fn settle(&mut self) {
      self.script_tag = self.script_tag.trim().to_owned();
      self.sidebar_left_html = self.sidebar_left_html.trim().to_owned();
      self.sidebar_right_html = self.sidebar_right_html.trim().to_owned();
      self.footer_html = self.footer_html.trim().to_owned();
      self.smart_link_url = normalize_http_url(&self.smart_link_url);
      self.verification_meta = normalize_meta_token(&self.verification_meta);
   }

   #[must_use]
   pub fn is_empty(&self) -> bool {
      self.in_page_push_tag_id == 0
         && self.interstitial_tag_id == 0
         && self.lightbox_tag_id == 0
         && self.pop_tag_id == 0
         && self.script_tag.is_empty()
         && self.sidebar_left_html.is_empty()
         && self.sidebar_right_html.is_empty()
         && self.footer_html.is_empty()
         && self.smart_link_url.is_empty()
         && self.verification_meta.is_empty()
   }
}

impl std::fmt::Debug for DomainAdsConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("DomainAdsConfig")
         .field("in_page_push_tag_id", &self.in_page_push_tag_id)
         .field("interstitial_tag_id", &self.interstitial_tag_id)
         .field("lightbox_tag_id", &self.lightbox_tag_id)
         .field("pop_tag_id", &self.pop_tag_id)
         .field("has_script_tag", &!self.script_tag.is_empty())
         .field("has_sidebar_left", &!self.sidebar_left_html.is_empty())
         .field("has_sidebar_right", &!self.sidebar_right_html.is_empty())
         .field("has_footer", &!self.footer_html.is_empty())
         .field("has_smart_link", &!self.smart_link_url.is_empty())
         .field("has_verification_meta", &!self.verification_meta.is_empty())
         .finish()
   }
}

fn normalize_http_url(raw: &str) -> String {
   let trimmed = raw.trim();
   if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
      trimmed.to_owned()
   } else {
      String::new()
   }
}

fn normalize_meta_name(raw: &str) -> String {
   let trimmed = raw.trim();
   if (1..=64).contains(&trimmed.len())
      && trimmed
         .bytes()
         .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
   {
      trimmed.to_owned()
   } else {
      String::new()
   }
}

fn normalize_meta_token(raw: &str) -> String {
   let trimmed = raw.trim();
   if trimmed.len() <= 256
      && trimmed.bytes().all(|byte| {
         byte.is_ascii_graphic() && !matches!(byte, b'<' | b'>' | b'"' | b'\'')
      })
   {
      trimmed.to_owned()
   } else {
      String::new()
   }
}

/// `[ads]` configuration section for temporary ads.
///
/// Ads are loaded via the non-cached `/.ads/loader.js` endpoint so Cloudflare's
/// HTML page cache stays active while signed-in Search Pass holders (and
/// whitelisted IPs / admins / bots) never load or see any ads. `/search-pass*`,
/// `/donate*`, `/admin*`, `/settings*`, `/contact`, `/about`, embeds, RSS, and
/// JSON API pages never include the ad loader at all.
///
/// Live settings can be edited on `/admin/stats/ads` without a restart and are
/// stored in Postgres over this file until reset.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
#[expect(
   clippy::struct_excessive_bools,
   reason = "mirrors independent TOML and admin panel ad format switches"
)]
pub struct AdsConfig {
   /// Master switch for temporary/experimental ads.
   pub enabled:                    bool,
   /// Ad network API key (kept in gitignored `config/teapot.toml` or
   /// `ADS_API_KEY`; never printed or committed). Used for the content locker,
   /// URL encryptor, and revenue report APIs.
   #[serde(rename = "apiKey")]
   pub api_key:                    String,
   /// Optional `sub_id` (max 7 chars, pre-configured in the ad network panel)
   /// passed to content locker API calls.
   #[serde(rename = "subId")]
   pub sub_id:                     String,
   /// Tag loader URL prefix (`{scriptBaseUrl}{tagId}`). Empty until set in the
   /// gitignored config.
   #[serde(rename = "scriptBaseUrl")]
   pub script_base_url:            String,
   /// Content locker API URL. Empty until set in the gitignored config.
   #[serde(rename = "contentLockerUrl")]
   pub content_locker_url:         String,
   /// URL encryptor API URL. Empty until set in the gitignored config.
   #[serde(rename = "urlEncryptorUrl")]
   pub url_encryptor_url:          String,
   /// Revenue report API URL. Empty until set in the gitignored config.
   #[serde(rename = "reportsUrl")]
   pub reports_url:                String,
   /// Enable In-Page Push (Native Floater, op=32).
   #[serde(rename = "inPagePush")]
   pub in_page_push:               bool,
   /// Cooldown in minutes between In-Page Push script loads per browser (`0` = every page).
   #[serde(rename = "inPagePushCooldownMins")]
   pub in_page_push_cooldown_mins: u32,
   /// Fallback In-Page Push tag ID when a domain has no override.
   #[serde(rename = "inPagePushTagId")]
   pub in_page_push_tag_id:        u64,
   /// Enable Interstitial (5-second centered floating banner, op=15).
   pub interstitial:               bool,
   /// Cooldown in minutes between Interstitial triggers per browser (`0` = the network's capping).
   #[serde(rename = "interstitialCooldownMins")]
   pub interstitial_cooldown_mins: u32,
   /// Fallback Interstitial tag ID when a domain has no override.
   #[serde(rename = "interstitialTagId")]
   pub interstitial_tag_id:        u64,
   /// Enable Lightbox (75% closable overlay, op=62).
   pub lightbox:                   bool,
   /// Cooldown in minutes between Lightbox triggers per browser (`0` = the network's capping).
   #[serde(rename = "lightboxCooldownMins")]
   pub lightbox_cooldown_mins:     u32,
   /// Fallback Lightbox tag ID when a domain has no override.
   #[serde(rename = "lightboxTagId")]
   pub lightbox_tag_id:            u64,
   /// Enable Pop / PopUnder (op=2, highest eCPM format).
   pub pop:                        bool,
   /// Enable the inline Anti-AdBlock Pop fallback script (recovers Pop
   /// impressions from ad blockers when `pop` and `antiAdblockScript` are set).
   #[serde(rename = "antiAdblockPop")]
   pub anti_adblock_pop:           bool,
   /// Inline Anti-AdBlock Pop JS template containing `{TAG_ID}`
   /// (replaced with the current domain's `popTagId` when `antiAdblockPop` is on).
   #[serde(rename = "antiAdblockScript")]
   pub anti_adblock_script:        String,
   /// Cooldown in minutes between Pop triggers per browser (`0` = the network's capping).
   #[serde(rename = "popCooldownMins")]
   pub pop_cooldown_mins:          u32,
   /// Fallback Pop tag ID when a domain has no override.
   #[serde(rename = "popTagId")]
   pub pop_tag_id:                 u64,
   /// Skip heavy formats (Interstitial, Lightbox, Pop) on a new visitor's first
   /// N page views (`0` = eligible immediately).
   #[serde(rename = "delayPageViews")]
   pub delay_page_views:           u32,
   /// Delay in seconds after page load before injecting Interstitial / Lightbox.
   #[serde(rename = "heavyDelaySecs")]
   pub heavy_delay_secs:           u32,
   /// Whether the homepage `/` loads ads at all.
   #[serde(rename = "adsOnHome")]
   pub ads_on_home:                bool,
   /// Whether heavy formats (Interstitial, Lightbox, Pop) may run on `/`.
   #[serde(rename = "heavyOnHome")]
   pub heavy_on_home:              bool,
   /// Optional extra global script snippet (`<script ...>`) or one
   /// `https://...` script URL per line.
   #[serde(rename = "scriptTag")]
   pub script_tag:                 String,
   /// Optional HTML / script snippet for the left desktop side rail (wide
   /// viewports only, never overlapping tweets).
   #[serde(rename = "sidebarLeftHtml")]
   pub sidebar_left_html:          String,
   /// Optional HTML / script snippet for the right desktop side rail (wide
   /// viewports only, never overlapping tweets).
   #[serde(rename = "sidebarRightHtml")]
   pub sidebar_right_html:         String,
   /// Optional HTML / script snippet for a compact footer slot.
   #[serde(rename = "footerHtml")]
   pub footer_html:                String,
   /// Optional smart link / content locker URL displayed only as a
   /// voluntary, non-intrusive sponsor link in the side rail / mobile bar.
   #[serde(rename = "smartLinkUrl")]
   pub smart_link_url:             String,
   /// Show a quiet, dismissible desktop side-rail card for free visitors
   /// explaining temporary ads and linking to Search Pass / Donate when no
   /// external right-rail ad HTML is set.
   #[serde(rename = "showSupportRail")]
   pub show_support_rail:          bool,
   /// Cooldown in minutes after dismissing the desktop support rail.
   #[serde(rename = "supportRailCooldownMins")]
   pub support_rail_cooldown_mins: u32,
   /// Show a compact, dismissible bottom sticky bar on mobile & narrower
   /// viewports (`< 1340px`) promoting ad-free Search Pass / sponsor link.
   #[serde(rename = "showMobileBar")]
   pub show_mobile_bar:            bool,
   /// Cooldown in minutes after dismissing the mobile bottom bar.
   #[serde(rename = "mobileBarCooldownMins")]
   pub mobile_bar_cooldown_mins:   u32,
   /// HTML meta element name for site-ownership verification. Empty until set
   /// in the gitignored config. The content is `verificationMeta`.
   #[serde(rename = "verificationMetaName")]
   pub verification_meta_name:     String,
   /// Content of the verification meta element named by `verificationMetaName`.
   #[serde(rename = "verificationMeta")]
   pub verification_meta:          String,
   /// Optional per-domain overrides keyed by lowercase apex domain (e.g.
   /// `xitter.cf`, `nitter.cf`, `teapawt.org`).
   pub domains:                    std::collections::BTreeMap<String, DomainAdsConfig>,
   /// Optional root verification or service-worker files served at `/{name}`
   /// (e.g. `verify.html` or `sw.js`).
   #[serde(rename = "verificationFiles")]
   pub verification_files:         std::collections::BTreeMap<String, String>,
}

impl Default for AdsConfig {
   fn default() -> Self {
      Self {
         enabled:                    false,
         api_key:                    String::new(),
         sub_id:                     String::new(),
         script_base_url:            String::new(),
         content_locker_url:         String::new(),
         url_encryptor_url:          String::new(),
         reports_url:                String::new(),
         in_page_push:               true,
         in_page_push_cooldown_mins: 0,
         in_page_push_tag_id:        0,
         interstitial:               false,
         interstitial_cooldown_mins: 10,
         interstitial_tag_id:        0,
         lightbox:                   false,
         lightbox_cooldown_mins:     15,
         lightbox_tag_id:            0,
         pop:                        true,
         anti_adblock_pop:           true,
         anti_adblock_script:        String::new(),
         pop_cooldown_mins:          0,
         pop_tag_id:                 0,
         delay_page_views:           0,
         heavy_delay_secs:           2,
         ads_on_home:                true,
         heavy_on_home:              true,
         script_tag:                 String::new(),
         sidebar_left_html:          String::new(),
         sidebar_right_html:         String::new(),
         footer_html:                String::new(),
         smart_link_url:             String::new(),
         show_support_rail:          true,
         support_rail_cooldown_mins: 60,
         show_mobile_bar:            true,
         mobile_bar_cooldown_mins:   60,
         verification_meta_name:     String::new(),
         verification_meta:          String::new(),
         domains:                    std::collections::BTreeMap::new(),
         verification_files:         std::collections::BTreeMap::new(),
      }
   }
}

impl AdsConfig {
   #[must_use]
   pub fn configured(&self) -> bool {
      !self.api_key.trim().is_empty()
   }

   /// Normalize fields into safe bounds after loading from TOML or Postgres.
   pub fn settle(&mut self) {
      self.api_key = self.api_key.trim().to_owned();
      self.sub_id = self.sub_id.trim().chars().take(7).collect();
      self.script_base_url = normalize_http_url(&self.script_base_url);
      self.content_locker_url = normalize_http_url(&self.content_locker_url);
      self.url_encryptor_url = normalize_http_url(&self.url_encryptor_url);
      self.reports_url = normalize_http_url(&self.reports_url);
      self.verification_meta_name = normalize_meta_name(&self.verification_meta_name);
      self.in_page_push_cooldown_mins = self.in_page_push_cooldown_mins.min(24 * 60);
      self.interstitial_cooldown_mins = self.interstitial_cooldown_mins.min(24 * 60);
      self.lightbox_cooldown_mins = self.lightbox_cooldown_mins.min(24 * 60);
      self.pop_cooldown_mins = self.pop_cooldown_mins.min(24 * 60);
      self.delay_page_views = self.delay_page_views.min(50);
      self.heavy_delay_secs = self.heavy_delay_secs.min(60);
      self.support_rail_cooldown_mins = self.support_rail_cooldown_mins.min(7 * 24 * 60);
      self.mobile_bar_cooldown_mins = self.mobile_bar_cooldown_mins.min(7 * 24 * 60);
      self.anti_adblock_script = self.anti_adblock_script.trim().to_owned();
      self.script_tag = self.script_tag.trim().to_owned();
      self.sidebar_left_html = self.sidebar_left_html.trim().to_owned();
      self.sidebar_right_html = self.sidebar_right_html.trim().to_owned();
      self.footer_html = self.footer_html.trim().to_owned();
      self.smart_link_url = normalize_http_url(&self.smart_link_url);
      self.verification_meta = normalize_meta_token(&self.verification_meta);

      let mut clean_domains = std::collections::BTreeMap::new();
      for (host, mut cfg) in std::mem::take(&mut self.domains) {
         let key = host
            .trim()
            .to_ascii_lowercase()
            .trim_start_matches("www.")
            .to_owned();
         if key.is_empty() {
            continue;
         }
         cfg.settle();
         if !cfg.is_empty() {
            clean_domains.insert(key, cfg);
         }
      }
      self.domains = clean_domains;

      let mut clean_files = std::collections::BTreeMap::new();
      for (name, body) in std::mem::take(&mut self.verification_files) {
         let clean = name.trim().trim_start_matches('/').to_owned();
         if is_safe_verification_filename(&clean) && !body.is_empty() {
            clean_files.insert(clean, body);
         }
      }
      self.verification_files = clean_files;
   }
}

/// A root filename that cannot collide with X usernames (which have no `.`) or
/// traverse directories.
#[must_use]
pub fn is_safe_verification_filename(name: &str) -> bool {
   (3..=128).contains(&name.len())
      && name.contains('.')
      && !name.starts_with('.')
      && !name.ends_with('.')
      && !name.contains("..")
      && name
         .bytes()
         .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

impl std::fmt::Debug for AdsConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("AdsConfig")
         .field("enabled", &self.enabled)
         .field("api_key_configured", &self.configured())
         .field("sub_id", &self.sub_id)
         .field("in_page_push", &self.in_page_push)
         .field("interstitial", &self.interstitial)
         .field("lightbox", &self.lightbox)
         .field("pop", &self.pop)
         .field("anti_adblock_pop", &self.anti_adblock_pop)
         .field("has_anti_adblock_script", &!self.anti_adblock_script.is_empty())
         .field("delay_page_views", &self.delay_page_views)
         .field("heavy_delay_secs", &self.heavy_delay_secs)
         .field("ads_on_home", &self.ads_on_home)
         .field("heavy_on_home", &self.heavy_on_home)
         .field("has_script_tag", &!self.script_tag.is_empty())
         .field("has_sidebar_left", &!self.sidebar_left_html.is_empty())
         .field("has_sidebar_right", &!self.sidebar_right_html.is_empty())
         .field("has_footer", &!self.footer_html.is_empty())
         .field("has_smart_link", &!self.smart_link_url.is_empty())
         .field("show_support_rail", &self.show_support_rail)
         .field("show_mobile_bar", &self.show_mobile_bar)
         .field("has_verification_meta", &!self.verification_meta.is_empty())
         .field("domain_overrides", &self.domains.len())
         .field("verification_files", &self.verification_files.len())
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
         .field("paygate_crypto", &self.paygate.crypto_configured())
         .field("paygate_card", &self.paygate.card_configured())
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

#[derive(Clone, Deserialize)]
pub struct PayGateDonationConfig {
   /// Default dedicated PayGate API endpoint host
   /// (`api-[<label>-]<24 hex>.paygate.to`) or your own custom API domain.
   /// Shared `api.paygate.to` / `api.paygate.sbs` no longer accept requests.
   #[serde(default, rename = "apiEndpoint")]
   pub api_endpoint:        String,
   /// Optional per-checkout-domain dedicated API endpoints, keyed by checkout
   /// hostname (for example `"checkout.nitter.cf" = "api-....paygate.to"`).
   /// Falls back to `apiEndpoint` when a checkout host is not listed here.
   #[serde(default)]
   pub endpoints:           BTreeMap<String, String>,
   /// Your own checkout domain (custom subdomain or free `*.workers.dev`
   /// worker) serving PayGate's hosted pages (`crypto/hosted.php`, `pay.php`).
   /// Cannot be your `api-*.paygate.to` dedicated endpoint.
   #[serde(default, rename = "checkoutDomain")]
   pub checkout_domain:     String,
   /// Enable PayGate Card Gateway (`pay.php`: cards, Apple Pay, Google Pay,
   /// bank transfer) in addition to PayGate Crypto. Requires `evm`.
   #[serde(default = "default_true")]
   pub cards:               bool,
   /// Pass `add_fees=1` on `crypto/hosted.php` so the payer covers blockchain
   /// forwarding fees.
   #[serde(default = "default_true", rename = "addFees")]
   pub add_fees:            bool,
   /// Fallback email passed to `pay.php` when checking out anonymously.
   #[serde(default, rename = "cardEmail")]
   pub card_email:          String,
   /// Optional PEM override for PayGate's RSA-2048 callback signing public key.
   #[serde(default, rename = "callbackPublicKey")]
   pub callback_public_key: String,
   /// Optional hosted checkout page branding (`logo` URL and CSS/HEX colors).
   #[serde(default)]
   pub logo:                String,
   #[serde(default)]
   pub background:          String,
   #[serde(default)]
   pub theme:               String,
   #[serde(default)]
   pub button:              String,
   /// Self-custodial EVM (`0x...`) wallet. Covers Polygon, Ethereum (ERC-20),
   /// BSC (BEP-20), Arbitrum, Optimism, Base, Avalanche C-Chain, Linea, and
   /// Monad in Crypto Hosted Multi-Coin mode, and receives Polygon USDC payouts
   /// for PayGate Card payments.
   #[serde(default)]
   pub evm:                 String,
   /// Optional non-EVM crypto payout wallets enabled in Hosted Multi-Coin mode.
   #[serde(default)]
   pub btc:                 String,
   #[serde(default)]
   pub bitcoincash:         String,
   #[serde(default)]
   pub xmr:                 String,
   #[serde(default)]
   pub ltc:                 String,
   #[serde(default)]
   pub doge:                String,
   #[serde(default)]
   pub solana:              String,
   #[serde(default)]
   pub zec:                 String,
   #[serde(default)]
   pub trc20:               String,
   #[serde(default)]
   pub ton:                 String,
   /// XRP Ledger address (`r...`, `r...?dt=<tag>`, or X-address).
   #[serde(default)]
   pub xrp:                 String,
}

impl Default for PayGateDonationConfig {
   fn default() -> Self {
      Self {
         api_endpoint:        String::new(),
         endpoints:           BTreeMap::new(),
         checkout_domain:     String::new(),
         cards:               true,
         add_fees:            true,
         card_email:          String::new(),
         callback_public_key: String::new(),
         logo:                String::new(),
         background:          String::new(),
         theme:               String::new(),
         button:              String::new(),
         evm:                 String::new(),
         btc:                 String::new(),
         bitcoincash:         String::new(),
         xmr:                 String::new(),
         ltc:                 String::new(),
         doge:                String::new(),
         solana:              String::new(),
         zec:                 String::new(),
         trc20:               String::new(),
         ton:                 String::new(),
         xrp:                 String::new(),
      }
   }
}

impl PayGateDonationConfig {
   pub fn normalized_api_endpoint(&self) -> Option<String> {
      validate_paygate_api_endpoint(&self.api_endpoint)
   }

   /// Dedicated API endpoint for a specific checkout domain (such as
   /// `checkout.nitter.cf`), falling back to `apiEndpoint`.
   pub fn normalized_api_endpoint_for_checkout(&self, checkout_host: &str) -> Option<String> {
      let target = normalize_paygate_host(checkout_host);
      if let Some(target) = target {
         for (host, endpoint) in &self.endpoints {
            if normalize_paygate_host(host).as_deref() == Some(target.as_str())
               && let Some(valid) = validate_paygate_api_endpoint(endpoint)
            {
               return Some(valid);
            }
         }
      }
      self.normalized_api_endpoint()
   }

   /// Any configured dedicated API endpoint (preferring `apiEndpoint`, then
   /// the first valid entry in `endpoints`).
   pub fn any_api_endpoint(&self) -> Option<String> {
      self.normalized_api_endpoint().or_else(|| {
         self
            .endpoints
            .values()
            .find_map(|endpoint| validate_paygate_api_endpoint(endpoint))
      })
   }

   pub fn normalized_checkout_domain(&self) -> Option<String> {
      let host = normalize_paygate_host(&self.checkout_domain)?;
      if matches!(
         host.as_str(),
         "checkout.paygate.to" | "api.paygate.to" | "api.paygate.sbs"
      ) || (host.starts_with("api-") && host.ends_with(".paygate.to"))
      {
         return None;
      }
      Some(host)
   }

   pub fn crypto_wallets(&self) -> Vec<(&'static str, &str)> {
      [
         ("evm", self.evm.trim()),
         ("btc", self.btc.trim()),
         ("bitcoincash", self.bitcoincash.trim()),
         ("xmr", self.xmr.trim()),
         ("ltc", self.ltc.trim()),
         ("doge", self.doge.trim()),
         ("solana", self.solana.trim()),
         ("zec", self.zec.trim()),
         ("trc20", self.trc20.trim()),
         ("ton", self.ton.trim()),
         ("xrp", self.xrp.trim()),
      ]
      .into_iter()
      .filter(|(_, address)| !address.is_empty())
      .collect()
   }

   pub fn crypto_configured(&self) -> bool {
      self.any_api_endpoint().is_some()
         && self.normalized_checkout_domain().is_some()
         && !self.crypto_wallets().is_empty()
   }

   pub fn card_configured(&self) -> bool {
      self.cards
         && self.any_api_endpoint().is_some()
         && self.normalized_checkout_domain().is_some()
         && !self.evm.trim().is_empty()
   }

   pub fn configured(&self) -> bool {
      self.crypto_configured() || self.card_configured()
   }
}

fn validate_paygate_api_endpoint(raw: &str) -> Option<String> {
   let host = normalize_paygate_host(raw)?;
   if matches!(
      host.as_str(),
      "api.paygate.to" | "api.paygate.sbs" | "checkout.paygate.to"
   ) {
      return None;
   }
   Some(host)
}

fn normalize_paygate_host(raw: &str) -> Option<String> {
   let trimmed = raw.trim();
   let host = trimmed
      .strip_prefix("https://")
      .or_else(|| trimmed.strip_prefix("http://"))
      .unwrap_or(trimmed)
      .trim_end_matches('/')
      .to_ascii_lowercase();
   if host.is_empty()
      || !host.contains('.')
      || host.contains('/')
      || host.contains('?')
      || host.contains('#')
      || host.contains('@')
      || host
         .bytes()
         .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
   {
      return None;
   }
   Some(host)
}

impl std::fmt::Debug for PayGateDonationConfig {
   fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
      formatter
         .debug_struct("PayGateDonationConfig")
         .field("crypto", &self.crypto_configured())
         .field("card", &self.card_configured())
         .field("wallets", &self.crypto_wallets().len())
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

fn env_bool(name: &str) -> Option<bool> {
   match env_nonempty(name)?.to_ascii_lowercase().as_str() {
      "1" | "true" | "yes" | "on" => Some(true),
      "0" | "false" | "no" | "off" => Some(false),
      _ => None,
   }
}

fn apply_donation_env(donations: &mut DonationsConfig) {
   if let Some(value) = env_nonempty("STRIPE_SECRET_KEY") {
      donations.stripe.secret_key = value;
   }
   if let Some(value) = env_nonempty("STRIPE_WEBHOOK_SECRET") {
      donations.stripe.webhook_secret = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_API_ENDPOINT") {
      donations.paygate.api_endpoint = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_CHECKOUT_DOMAIN") {
      donations.paygate.checkout_domain = value;
   }
   if let Some(value) = env_bool("PAYGATE_CARDS") {
      donations.paygate.cards = value;
   }
   if let Some(value) = env_bool("PAYGATE_ADD_FEES") {
      donations.paygate.add_fees = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_CARD_EMAIL") {
      donations.paygate.card_email = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_CALLBACK_PUBLIC_KEY") {
      donations.paygate.callback_public_key = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_EVM") {
      donations.paygate.evm = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_BTC") {
      donations.paygate.btc = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_BITCOINCASH") {
      donations.paygate.bitcoincash = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_XMR") {
      donations.paygate.xmr = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_LTC") {
      donations.paygate.ltc = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_DOGE") {
      donations.paygate.doge = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_SOLANA") {
      donations.paygate.solana = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_ZEC") {
      donations.paygate.zec = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_TRC20") {
      donations.paygate.trc20 = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_TON") {
      donations.paygate.ton = value;
   }
   if let Some(value) = env_nonempty("PAYGATE_WALLET_XRP") {
      donations.paygate.xrp = value;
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
      if let Err(why) = config.search_limits.validate() {
         return Err(Error::InvalidConfig(format!("searchLimits: {why}")));
      }
      if !config.search_pacing.warmup_start_fraction.is_finite()
         || !(0.05..=1.0).contains(&config.search_pacing.warmup_start_fraction)
      {
         return Err(Error::InvalidConfig(
            "searchPacing.warmupStartFraction must be between 0.05 and 1.0".into(),
         ));
      }
      if !config.view_pacing.warmup_start_fraction.is_finite()
         || !(0.05..=1.0).contains(&config.view_pacing.warmup_start_fraction)
      {
         return Err(Error::InvalidConfig(
            "viewPacing.warmupStartFraction must be between 0.05 and 1.0".into(),
         ));
      }
      if let Err(why) = config.refused_accounts.check() {
         return Err(Error::InvalidConfig(format!("refusedAccounts: {why}")));
      }
      if let Err(why) = crate::api::timezone::Timezones::new(
         &config.config.timezone,
         config.config.timezone_from_exit,
         &config.config.timezone_lookup,
      ) {
         return Err(Error::InvalidConfig(format!("config: {why}")));
      }
      if config.config.search_use_post && config.search_pacing.request_mode.is_none() {
         config.search_pacing = config
            .search_pacing
            .with_request_mode(crate::types::SearchRequestMode::Post);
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
         paygate_crypto = config.donations.paygate.crypto_configured(),
         paygate_card = config.donations.paygate.card_configured(),
         lzt = config.donations.lzt.configured(),
         "donation providers"
      );

      // A seller that cannot be used leaves account buying off. The site
      // does not need it to run, so this is not a reason to refuse to start.
      if let Err(problem) = config.autobuy.settle() {
         tracing::error!("{problem} — account auto-buy stays off");
      }

      if let Some(value) = env_nonempty("ADS_API_KEY") {
         config.ads.api_key = value;
      }
      config.ads.settle();

      // Blank Grok-link fields fall back to the values X currently ships.
      config.grok_link.settle();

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

   #[test]
   fn residential_providers_have_documented_max_lifetimes() {
      // The example ships the search-only pool off, with Proxyrack disabled.
      let example: Config = toml::from_str(include_str!("../config/teapot.example.toml")).unwrap();
      assert!(!example.residential_proxies.enabled);
      assert_eq!(example.residential_proxies.taper_after_searches, 100);
      assert!(example.residential_proxies.providers.is_empty());

      let omitted: ResidentialProxiesConfig = toml::from_str("enabled = true\n").unwrap();
      assert_eq!(omitted.taper_after_searches, 100);
      let off: ResidentialProxiesConfig =
         toml::from_str("enabled = true\ntaperAfterSearches = 0\n").unwrap();
      assert_eq!(off.taper_after_searches, 0);

      assert_eq!(
         ResidentialProviderKind::Proxyrack.default_max_ttl_minutes(),
         300
      );
      assert_eq!(
         ResidentialProviderKind::Iproyal.default_max_ttl_minutes(),
         7 * 24 * 60
      );
      assert_eq!(
         ResidentialProviderKind::IproyalReseller.default_max_ttl_minutes(),
         7 * 24 * 60
      );
      assert_eq!(
         ResidentialProviderKind::BrightData.default_max_ttl_minutes(),
         0
      );
      assert_eq!(
         ResidentialProviderKind::GoProxy.default_max_ttl_minutes(),
         60
      );
      assert_eq!(
         ResidentialProviderKind::DataImpulse.default_max_ttl_minutes(),
         24 * 60
      );
      assert_eq!(
         ResidentialProviderKind::Evomi.default_max_ttl_minutes(),
         0
      );
      assert_eq!(
         ResidentialProviderKind::parse("iproyal_reseller"),
         Some(ResidentialProviderKind::IproyalReseller)
      );
      assert_eq!(
         ResidentialProviderKind::parse("brd"),
         Some(ResidentialProviderKind::BrightData)
      );
      assert_eq!(
         ResidentialProviderKind::parse("evomi"),
         Some(ResidentialProviderKind::Evomi)
      );

      // The kind strings used in config files and the admin editor all parse.
      for (raw, kind) in [
         ("proxyrack", ResidentialProviderKind::Proxyrack),
         ("iproyal", ResidentialProviderKind::Iproyal),
         ("iproyal_reseller", ResidentialProviderKind::IproyalReseller),
         ("brightdata", ResidentialProviderKind::BrightData),
         ("goproxy", ResidentialProviderKind::GoProxy),
         ("dataimpulse", ResidentialProviderKind::DataImpulse),
         ("evomi", ResidentialProviderKind::Evomi),
      ] {
         let parsed: ResidentialProxiesConfig = toml::from_str(&format!(
            "enabled = true\n[[providers]]\nid = \"x\"\nname = \"x\"\nkind = \"{raw}\"\nhost = \
             \"h\"\nport = 1\nusername = \"u\"\npassword = \"p\"\n"
         ))
         .unwrap();
         assert_eq!(parsed.providers[0].kind, kind, "{raw}");
      }
   }

   #[test]
   fn graphql_methods_start_as_they_were_and_take_the_list_they_are_given() {
      let text = include_str!("../config/teapot.example.toml");
      let example: Config = toml::from_str(text).unwrap();
      // The example spells out what is in force when the section is left out.
      assert_eq!(example.graphql_methods, GraphqlMethodsConfig::default());
      assert_eq!(example.graphql_methods.verbs(), Verbs::defaults());
      assert_eq!(example.graphql_methods.post, vec![
         "ListLatestTweetsTimeline"
      ]);
      assert_eq!(example.graphql_methods.verbs().count(Verb::Both), 0);
      assert_eq!(example.graphql_methods.unknown(), Vec::<String>::new());

      // A configuration file written before the section existed has none.
      let section = "[graphqlMethods]\nsendAs = \"web\"\nrawSearches = \"web\"\npost = [ \
                     \"ListLatestTweetsTimeline\" ]\nboth = []\n";
      assert!(text.contains(section), "the example's section moved");
      let older: Config = toml::from_str(&text.replace(section, "")).unwrap();
      assert_eq!(older.graphql_methods, GraphqlMethodsConfig::default());
      // One written before a query could go out both ways has only `post`.
      let post_only: GraphqlMethodsConfig = toml::from_str("post = [\"TweetDetail\"]").unwrap();
      assert_eq!(post_only.verbs().count(Verb::Both), 0);
      assert_eq!(post_only.verbs().names(Verb::Post), vec!["TweetDetail"]);

      let chosen: GraphqlMethodsConfig = toml::from_str(
         "post = [\"TweetDetail\", \"TweetDetails\", \"Followers\"]\nboth = [\"Retweeters\", \
          \"Followers\", \"Retweeter\"]",
      )
      .unwrap();
      let verbs = chosen.verbs();
      assert_eq!(verbs.names(Verb::Post), vec!["TweetDetail"]);
      // On both lists, a query goes out both ways.
      assert_eq!(verbs.names(Verb::Both), vec!["Followers", "Retweeters"]);
      assert_eq!(verbs.verb("Following"), Verb::Get);
      // A name that is no operation is reported, and stops nothing.
      assert_eq!(chosen.unknown(), vec!["TweetDetails", "Retweeter"]);

      // Empty lists are a choice: every query a GET, the list timeline too.
      let none: GraphqlMethodsConfig = toml::from_str("post = []").unwrap();
      assert_eq!(none.verbs(), Verbs::all(Verb::Get));
      // Only `both` given, `post` is still what it is when left out.
      let both_only: GraphqlMethodsConfig = toml::from_str("both = [\"TweetDetail\"]").unwrap();
      assert_eq!(both_only.verbs().names(Verb::Both), vec!["TweetDetail"]);
      assert_eq!(both_only.verbs().names(Verb::Post), vec![
         "ListLatestTweetsTimeline"
      ]);
      let omitted: GraphqlMethodsConfig = toml::from_str("").unwrap();
      assert_eq!(omitted, GraphqlMethodsConfig::default());
      assert_eq!(omitted.send_as, SendAs::Web);
      assert_eq!(omitted.raw_searches, RawSearches::Web);

      // The client calls go out as is written the way the form saves it, and
      // leaves the verbs alone. One there is not is a mistake to hear about.
      for send_as in SendAs::ALL {
         let text = format!("sendAs = \"{}\"", send_as.as_str());
         let read: GraphqlMethodsConfig = toml::from_str(&text).unwrap();
         assert_eq!(read.send_as, send_as);
         assert_eq!(read.verbs(), Verbs::defaults());
      }
      assert!(toml::from_str::<GraphqlMethodsConfig>("sendAs = \"iphone\"").is_err());

      // So is what raw searches are given.
      for raw in RawSearches::ALL {
         let text = format!("rawSearches = \"{}\"", raw.as_str());
         let read: GraphqlMethodsConfig = toml::from_str(&text).unwrap();
         assert_eq!(read.raw_searches, raw);
         assert_eq!(read.send_as, SendAs::Web);
      }
      assert!(toml::from_str::<GraphqlMethodsConfig>("rawSearches = \"on\"").is_err());
   }

   #[test]
   fn refused_accounts_are_as_the_example_says_when_the_section_is_left_out() {
      use crate::types::MoveTo;
      let text = include_str!("../config/teapot.example.toml");
      let example: Config = toml::from_str(text).unwrap();
      // The example spells out what is in force when the section is left out.
      let defaults = RefusedAccountsConfig::default();
      assert_eq!(example.refused_accounts, defaults);
      defaults.check().unwrap();
      assert_eq!(
         (
            defaults.max_rest_mins,
            defaults.move_enabled,
            defaults.move_after
         ),
         (120, true, 6)
      );
      assert_eq!(
         (
            defaults.view_clean_to,
            defaults.search_pass_to,
            defaults.search_to
         ),
         (MoveTo::SearchPass, MoveTo::ViewClean, MoveTo::ViewClean)
      );
      assert_eq!((defaults.min_stay_hours, defaults.max_per_hour), (12, 30));

      // A configuration file written before the section existed has none.
      let start = text.find("[refusedAccounts]\n").unwrap();
      let end = start + text[start..].find("\n\n").unwrap();
      let older: Config = toml::from_str(&format!("{}{}", &text[..start], &text[end..])).unwrap();
      assert_eq!(older.refused_accounts, defaults);

      // Part of it given, the rest is as it is when left out.
      let partial: RefusedAccountsConfig =
         toml::from_str("moveEnabled = false\nmaxRestMins = 45").unwrap();
      assert_eq!(partial, RefusedAccountsConfig {
         move_enabled: false,
         max_rest_mins: 45,
         ..defaults
      });
      // The public search pool, as it is spelled.
      let public: RefusedAccountsConfig =
         toml::from_str("viewCleanTo = \"search\"\nsearchPassTo = \"off\"").unwrap();
      assert_eq!(
         (public.view_clean_to, public.search_pass_to),
         (MoveTo::Search, MoveTo::Off)
      );
      public.check().unwrap();
      // A pool that is not one, and a number out of its range, are refused.
      assert!(toml::from_str::<RefusedAccountsConfig>("viewCleanTo = \"view\"").is_err());
      for wrong in [
         "maxRestMins = 5",
         "moveAfter = 1",
         "searchTo = \"search-pass\"",
      ] {
         let read: RefusedAccountsConfig = toml::from_str(wrong).unwrap();
         assert!(read.check().is_err(), "{wrong}");
      }
   }

   #[test]
   fn search_pacing_defaults_and_whole_day_warmup() {
      let example: Config = toml::from_str(include_str!("../config/teapot.example.toml")).unwrap();
      assert!(!example.config.search_use_post);
      // Disabled by default (with dailyCap = 0) so small pools are never throttled
      // unexpectedly.
      assert!(!example.search_pacing.enabled);
      assert!(!example.search_pacing.active());
      assert_eq!(example.search_pacing.min_interval_secs, 15);
      assert_eq!(example.search_pacing.daily_cap, 0);
      assert_eq!(example.search_pacing.warmup_days, 7);
      assert!((example.search_pacing.warmup_start_fraction - 0.15).abs() < 1.0e-9);

      let pacing = SearchPacingConfig {
         enabled:               true,
         use_post:              false,
         request_mode:          Some(crate::types::SearchRequestMode::Get),
         min_interval_secs:     15,
         daily_cap:             400,
         warmup_days:           7,
         warmup_start_fraction: 0.15,
      };
      assert!(pacing.active());

      let day0_morning = 20_000 * 86_400 + 3600;
      let day0_evening = 20_000 * 86_400 + 80_000;
      // Whole UTC day boundaries: cap and min interval stay flat all day.
      assert_eq!(
         pacing.effective_daily_cap(day0_morning, day0_morning),
         Some(60)
      );
      assert_eq!(
         pacing.effective_daily_cap(day0_morning, day0_evening),
         Some(60)
      );
      assert_eq!(
         pacing.effective_min_interval_secs(day0_morning, day0_evening),
         100
      );

      // Jitter stays in [base, ceil(base * 1.4)].
      for _ in 0..32 {
         let wait = pacing.jittered_interval_secs(day0_morning, day0_evening);
         assert!((100..=140).contains(&wait), "wait={wait}");
      }

      // Day 7+ reaches full daily cap and full min interval.
      let day7 = 20_007 * 86_400 + 100;
      assert_eq!(pacing.effective_daily_cap(day0_morning, day7), Some(400));
      assert_eq!(pacing.effective_min_interval_secs(day0_morning, day7), 15);
   }

   #[test]
   fn ads_config_parses_example_and_never_prints_api_key() {
      let example: Config = toml::from_str(include_str!("../config/teapot.example.toml")).unwrap();
      assert!(!example.ads.enabled);
      assert!(!example.ads.configured());
      assert!(example.ads.show_support_rail);

      let mut parsed: Config = toml::from_str(concat!(
         "[server]\n[cache]\n[config]\n",
         "hmacKey = \"0123456789abcdef0123456789abcdef\"\n",
         "[ads]\n",
         "enabled = true\n",
         "apiKey = \"secret_ads_key_0123456789abcdef\"\n",
         "smartLinkUrl = \"https://example.com/ad\"\n",
         "verificationMeta = \"BrHg7\"\n",
         "[ads.domains.\"www.XITTER.CF\"]\n",
         "verificationMeta = \"XitterToken\"\n",
      ))
      .unwrap();
      parsed.ads.settle();
      assert!(parsed.ads.enabled);
      assert!(parsed.ads.configured());
      assert_eq!(
         parsed
            .ads
            .domains
            .get("xitter.cf")
            .map(|domain| domain.verification_meta.as_str()),
         Some("XitterToken")
      );
      let printed = format!("{:?} {parsed:?}", parsed.ads);
      assert!(printed.contains("api_key_configured: true"));
      assert!(!printed.contains("secret_ads_key"));
      assert!(example.ads.script_base_url.is_empty());
      assert!(example.ads.content_locker_url.is_empty());
      assert!(example.ads.url_encryptor_url.is_empty());
      assert!(example.ads.reports_url.is_empty());
      assert!(example.ads.verification_meta_name.is_empty());
   }

   #[test]
   fn paygate_config_validates_hosts_and_wallets() {
      let mut cfg = PayGateDonationConfig::default();
      assert!(cfg.cards);
      assert!(cfg.add_fees);
      assert!(!cfg.configured());

      // Retired shared hosts are rejected.
      cfg.api_endpoint = "https://api.paygate.to/".into();
      cfg.checkout_domain = "checkout.paygate.to".into();
      cfg.evm = "0x6abA18D203520c8F90ca63eE7426a7bC345D98e6".into();
      assert_eq!(cfg.normalized_api_endpoint(), None);
      assert_eq!(cfg.normalized_checkout_domain(), None);
      assert!(!cfg.configured());

      // Dedicated endpoint cannot be used as checkoutDomain.
      cfg.api_endpoint = "https://api-xitter-1a2b3c4d5e6f7a8b9c0d1e2f.paygate.to/".into();
      cfg.checkout_domain = "api-xitter-1a2b3c4d5e6f7a8b9c0d1e2f.paygate.to".into();
      assert_eq!(
         cfg.normalized_api_endpoint().as_deref(),
         Some("api-xitter-1a2b3c4d5e6f7a8b9c0d1e2f.paygate.to")
      );
      assert_eq!(cfg.normalized_checkout_domain(), None);
      assert!(!cfg.configured());

      // Valid dedicated endpoint + checkout domain enables both crypto & cards.
      cfg.checkout_domain = "https://checkout.xitter.cf/".into();
      assert_eq!(
         cfg.normalized_checkout_domain().as_deref(),
         Some("checkout.xitter.cf")
      );
      assert!(cfg.crypto_configured());
      assert!(cfg.card_configured());

      // Non-EVM wallet only: crypto enabled, card disabled (cards require EVM).
      cfg.evm.clear();
      cfg.btc = "bc1q3fpa39wmztes85sxr4v7rjufd0eec7jpnxdmzl".into();
      assert!(cfg.crypto_configured());
      assert!(!cfg.card_configured());
      assert_eq!(
         cfg.crypto_wallets(),
         vec![("btc", "bc1q3fpa39wmztes85sxr4v7rjufd0eec7jpnxdmzl")]
      );

      // Per-domain endpoints override apiEndpoint and fall back cleanly.
      cfg.endpoints.insert(
         "checkout.nitter.cf".into(),
         "https://api-checkoutnittercf-c7a3e44f942d227b65be212a.paygate.to/".into(),
      );
      assert_eq!(
         cfg.normalized_api_endpoint_for_checkout("checkout.nitter.cf")
            .as_deref(),
         Some("api-checkoutnittercf-c7a3e44f942d227b65be212a.paygate.to")
      );
      assert_eq!(
         cfg.normalized_api_endpoint_for_checkout("checkout.xitter.cf")
            .as_deref(),
         Some("api-xitter-1a2b3c4d5e6f7a8b9c0d1e2f.paygate.to")
      );
   }
}
