//! Search-only residential proxy pool with per-provider sticky sessions,
//! automatic kick-out on bad credentials or bandwidth drain, failover
//! rebinding, and per-provider health/latency/suspension telemetry.
//!
//! Only search-pool accounts (`search` and `search-pass`) route through these
//! providers; view accounts, media, and static script fetches stay on the
//! SOCKS5 pool. Each new search account is randomly assigned an active
//! residential provider and a sticky session configured with that provider's
//! maximum retention lifetime, always targeting the United States (New York
//! where the provider supports state/city targeting) for the best response
//! times. Assignments are persisted in Postgres so an account keeps the same
//! exit across restarts. When a provider answers with bad credentials (407)
//! or a drained bandwidth/traffic quota, it is kicked out of rotation and
//! every account bound to it is rebound to another active provider with a
//! fresh max-lifetime session.
//!
//! Session syntaxes (verified against provider documentation):
//! - `Proxyrack`:
//!   `{user};country=US[;city=NewYork];session={id};refreshMinutes=300` on
//!   sticky ports (10000+). Never emits `udp=true`. Max sticky 300 min.
//! - `IPRoyal`: password
//!   `{pass}_country-us[_state-newyork]_session-{8}_lifetime-7d`.
//! - `IPRoyal` reseller: password
//!   `{pass}-country-us[_state-newyork]_session-{8}_lifetime-7d` (first
//!   parameter joined with `-`, the rest with `_`; lifetime is a single unit,
//!   so 7 days is `7d`, never `168h`).
//! - Bright Data: username `{user}-country-us[-state-ny]-session-{id}` last;
//!   the session is held indefinitely while active (5 min idle release).
//! - `GoProxy`: username
//!   `{user}-country-US[-region-NewYork]-session-{id}-time-60` (60 min is the
//!   documented sticky maximum; session ids are <= 16 chars).
//! - `DataImpulse`: username `{login}__cr.us[;state.new_york];sessttl.1440` on
//!   a sticky port in 10000..=20000 (the port itself is the sticky slot).

use std::{
   collections::{
      HashMap,
      HashSet,
      VecDeque,
   },
   env,
   sync::{
      Arc,
      PoisonError,
      RwLock,
   },
   time::Duration,
};

use futures_core::future::BoxFuture;
use ring::rand::{
   SecureRandom as _,
   SystemRandom,
};
use serde::{
   Deserialize,
   Serialize,
};
use serde_json::{
   Value,
   json,
};
use tokio::{
   sync::{
      Mutex,
      mpsc,
   },
   time::{
      MissedTickBehavior,
      interval,
      timeout,
   },
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::{
   api::http::{
      ProxyConfig,
      ProxyKind,
   },
   config::{
      ResidentialProviderKind,
      ResidentialProxiesConfig,
      ResidentialProxyProviderConfig,
   },
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS residential_proxy_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS residential_proxy_assignments (
   account_id bigint PRIMARY KEY,
   provider_id text NOT NULL,
   session_id text NOT NULL,
   assigned_at bigint NOT NULL
);
CREATE TABLE IF NOT EXISTS residential_proxy_state (
   provider_id text PRIMARY KEY,
   kicked boolean NOT NULL DEFAULT false,
   kick_reason text NOT NULL DEFAULT '',
   kicked_at bigint NOT NULL DEFAULT 0,
   suspensions bigint NOT NULL DEFAULT 0
);
";

const START_PATIENCE: Duration = Duration::from_secs(5);
const MAX_PROVIDERS: usize = 32;
const RECENT_LATENCIES: usize = 200;

/// Why a provider was kicked out of rotation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyFault {
   /// HTTP 407 / proxy authentication failure: the provider credentials
   /// (or the account behind them) are no longer accepted.
   BadCredentials,
   /// The provider reports its traffic/bandwidth quota is drained
   /// (e.g. DataImpulse `407 TRAFFIC_EXHAUSTED`, Bright Data
   /// `502 client_10100`, GoProxy `441 Insufficient Traffic`).
   BandwidthDrained,
}

impl ProxyFault {
   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::BadCredentials => "bad credentials (407)",
         Self::BandwidthDrained => "bandwidth / traffic quota drained",
      }
   }
}

/// Classify a proxy fault from an upstream HTTP status and body. Bandwidth
/// signals are checked first because some providers (DataImpulse) report a
/// drained quota with the same 407 they use for bad credentials, told apart
/// only by the body (`TRAFFIC_EXHAUSTED` vs `NO_USER`).
#[must_use]
pub fn classify_http_fault(status: u16, body: &str) -> Option<ProxyFault> {
   let lower = body.to_ascii_lowercase();
   const BANDWIDTH_MARKERS: &[&str] = &[
      "traffic_exhausted",
      "traffic exhausted",
      "bandwidth limit",
      "bandwidth exceeded",
      "out of traffic",
      "traffic limit",
      "insufficient traffic",
      "quota exceeded",
      "quota limit",
      "usage limit",
      "client_10100",
      "data limit exceeded",
      "package traffic",
   ];
   if BANDWIDTH_MARKERS
      .iter()
      .any(|marker| lower.contains(marker))
   {
      return Some(ProxyFault::BandwidthDrained);
   }
   match status {
      407 => Some(ProxyFault::BadCredentials),
      // GoProxy / GloryCloud: 441 is its documented insufficient-traffic code.
      441 => Some(ProxyFault::BandwidthDrained),
      _ => None,
   }
}

/// Classify a proxy fault from a transport (CONNECT / tunnel) error string,
/// which is how a proxy 407 usually surfaces from the HTTP client.
#[must_use]
pub fn classify_transport_fault(message: &str) -> Option<ProxyFault> {
   let lower = message.to_ascii_lowercase();
   if lower.contains("traffic_exhausted") || lower.contains("insufficient traffic") {
      return Some(ProxyFault::BandwidthDrained);
   }
   if lower.contains("407")
      || lower.contains("proxy authentication")
      || lower.contains("proxy-authenticate")
      || lower.contains("authentication required")
   {
      return Some(ProxyFault::BadCredentials);
   }
   None
}

/// Outcome of one search request made through a residential provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchOutcome {
   Success,
   Failure,
   Suspended,
   RateLimited,
}

/// One account's persisted provider binding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Assignment {
   pub account_id:  i64,
   pub provider_id: String,
   pub session_id:  String,
   pub assigned_at: i64,
}

/// Persisted per-provider kick/suspension state.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderState {
   pub kicked:      bool,
   pub kick_reason: String,
   pub kicked_at:   i64,
   pub suspensions: i64,
}

/// Persistence for settings, assignments, and provider state.
pub trait Store: Send + Sync + 'static {
   fn load_settings(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>>;
   fn save_settings<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>>;
   fn clear_settings(&self) -> BoxFuture<'_, Result<bool, String>>;
   fn load_assignments(&self) -> BoxFuture<'_, Result<Vec<Assignment>, String>>;
   fn save_assignment<'a>(
      &'a self,
      assignment: &'a Assignment,
   ) -> BoxFuture<'a, Result<(), String>>;
   fn delete_assignments<'a>(
      &'a self,
      account_ids: &'a [i64],
   ) -> BoxFuture<'a, Result<(), String>>;
   fn load_provider_states(&self) -> BoxFuture<'_, Result<Vec<(String, ProviderState)>, String>>;
   fn save_provider_state<'a>(
      &'a self,
      provider_id: &'a str,
      state: &'a ProviderState,
   ) -> BoxFuture<'a, Result<(), String>>;
}

fn db_error(err: tokio_postgres::Error) -> String {
   match err.as_db_error() {
      Some(db) => format!("postgres: {}", db.message()),
      None => "postgres: connection failed".to_owned(),
   }
}

/// Postgres-backed persistence for the residential proxy pool.
pub struct PgStore {
   db: Mutex<Option<Client>>,
}

impl PgStore {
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
            tracing::warn!("postgres residential-proxy settings connection closed");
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

impl Default for PgStore {
   fn default() -> Self {
      Self::new()
   }
}

impl Store for PgStore {
   fn load_settings(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.query_opt(
                  "SELECT body, updated_at FROM residential_proxy_settings WHERE id = 1",
                  &[],
               )
               .await?
               .map(|row| Ok((row.try_get::<_, Value>(0)?, row.try_get::<_, i64>(1)?)))
               .transpose()
            })
            .await
      })
   }

   fn save_settings<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO residential_proxy_settings (id, body, updated_at) VALUES (1, $1, \
                   $2)
                ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body, updated_at = \
                   EXCLUDED.updated_at",
                  &[body, &now],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn clear_settings(&self) -> BoxFuture<'_, Result<bool, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute("DELETE FROM residential_proxy_settings WHERE id = 1", &[])
                  .await
                  .map(|rows| rows > 0)
            })
            .await
      })
   }

   fn load_assignments(&self) -> BoxFuture<'_, Result<Vec<Assignment>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let rows = db
                  .query(
                     "SELECT account_id, provider_id, session_id, assigned_at FROM \
                      residential_proxy_assignments",
                     &[],
                  )
                  .await?;
               let mut out = Vec::with_capacity(rows.len());
               for row in rows {
                  out.push(Assignment {
                     account_id:  row.try_get(0)?,
                     provider_id: row.try_get(1)?,
                     session_id:  row.try_get(2)?,
                     assigned_at: row.try_get(3)?,
                  });
               }
               Ok(out)
            })
            .await
      })
   }

   fn save_assignment<'a>(
      &'a self,
      assignment: &'a Assignment,
   ) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO residential_proxy_assignments (account_id, provider_id, \
                   session_id, assigned_at)
                VALUES ($1, $2, $3, $4)
                ON CONFLICT (account_id) DO UPDATE SET provider_id = EXCLUDED.provider_id,
                   session_id = EXCLUDED.session_id, assigned_at = EXCLUDED.assigned_at",
                  &[
                     &assignment.account_id,
                     &assignment.provider_id,
                     &assignment.session_id,
                     &assignment.assigned_at,
                  ],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn delete_assignments<'a>(
      &'a self,
      account_ids: &'a [i64],
   ) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         if account_ids.is_empty() {
            return Ok(());
         }
         self
            .with(async |db| {
               db.execute(
                  "DELETE FROM residential_proxy_assignments WHERE account_id = ANY($1)",
                  &[&account_ids],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn load_provider_states(&self) -> BoxFuture<'_, Result<Vec<(String, ProviderState)>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               let rows = db
                  .query(
                     "SELECT provider_id, kicked, kick_reason, kicked_at, suspensions FROM \
                      residential_proxy_state",
                     &[],
                  )
                  .await?;
               let mut out = Vec::with_capacity(rows.len());
               for row in rows {
                  out.push((row.try_get::<_, String>(0)?, ProviderState {
                     kicked:      row.try_get(1)?,
                     kick_reason: row.try_get(2)?,
                     kicked_at:   row.try_get(3)?,
                     suspensions: row.try_get(4)?,
                  }));
               }
               Ok(out)
            })
            .await
      })
   }

   fn save_provider_state<'a>(
      &'a self,
      provider_id: &'a str,
      state: &'a ProviderState,
   ) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO residential_proxy_state (provider_id, kicked, kick_reason, \
                   kicked_at, suspensions)
                VALUES ($1, $2, $3, $4, $5)
                ON CONFLICT (provider_id) DO UPDATE SET kicked = EXCLUDED.kicked,
                   kick_reason = EXCLUDED.kick_reason, kicked_at = EXCLUDED.kicked_at,
                   suspensions = EXCLUDED.suspensions",
                  &[
                     &provider_id,
                     &state.kicked,
                     &state.kick_reason,
                     &state.kicked_at,
                     &state.suspensions,
                  ],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Lowercase alphanumeric token (`New York` -> `newyork`).
fn token(value: &str) -> String {
   value
      .chars()
      .filter(|ch| ch.is_ascii_alphanumeric())
      .flat_map(char::to_lowercase)
      .collect()
}

/// DataImpulse multi-word state token (`New York` -> `new_york`).
fn dataimpulse_token(value: &str) -> String {
   value
      .trim()
      .to_ascii_lowercase()
      .split(|ch: char| !ch.is_ascii_alphanumeric())
      .filter(|part| !part.is_empty())
      .collect::<Vec<_>>()
      .join("_")
}

/// Effective sticky lifetime in minutes: the provider's documented maximum
/// unless the operator configured a shorter one. `0` means the provider
/// holds the session indefinitely while it stays active (Bright Data).
#[must_use]
pub fn effective_ttl_minutes(provider: &ResidentialProxyProviderConfig) -> u32 {
   let max = provider.kind.default_max_ttl_minutes();
   match provider.session_ttl_minutes {
      0 => max,
      configured if max == 0 => configured,
      configured => configured.min(max),
   }
}

fn random_index(len: usize) -> usize {
   if len <= 1 {
      return 0;
   }
   let mut bytes = [0_u8; 8];
   if SystemRandom::new().fill(&mut bytes).is_err() {
      return 0;
   }
   (u64::from_le_bytes(bytes) % len as u64) as usize
}

const SESSION_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

fn random_session_id(len: usize) -> String {
   let mut bytes = vec![0_u8; len.max(1)];
   let _ = SystemRandom::new().fill(&mut bytes);
   bytes
      .iter()
      .map(|byte| SESSION_CHARS[usize::from(*byte) % SESSION_CHARS.len()] as char)
      .collect()
}

/// Generate a fresh sticky session identifier in the shape `kind` expects.
#[must_use]
pub fn new_session_id(provider: &ResidentialProxyProviderConfig) -> String {
   match provider.kind {
      // IPRoyal (both gateways) requires exactly 8 alphanumeric characters.
      ResidentialProviderKind::Iproyal | ResidentialProviderKind::IproyalReseller => {
         random_session_id(8)
      },
      // GoProxy session ids are at most 16 alphanumeric characters.
      ResidentialProviderKind::GoProxy => random_session_id(12),
      // DataImpulse sticky sessions are the port itself (10000..=20000).
      ResidentialProviderKind::DataImpulse => {
         let low = u32::from(provider.port.max(1));
         let high = u32::from(
            provider
               .sticky_port_max
               .unwrap_or(20_000)
               .max(provider.port),
         );
         let span = high.saturating_sub(low).saturating_add(1).max(1);
         let mut bytes = [0_u8; 4];
         let _ = SystemRandom::new().fill(&mut bytes);
         (low + u32::from_le_bytes(bytes) % span).to_string()
      },
      ResidentialProviderKind::Proxyrack | ResidentialProviderKind::BrightData => {
         random_session_id(16)
      },
      ResidentialProviderKind::Evomi => random_session_id(10),
   }
}

fn country_upper(provider: &ResidentialProxyProviderConfig) -> String {
   let cleaned = token(&provider.country);
   if cleaned.is_empty() {
      "US".to_owned()
   } else {
      cleaned.to_ascii_uppercase()
   }
}

fn country_lower(provider: &ResidentialProxyProviderConfig) -> String {
   country_upper(provider).to_ascii_lowercase()
}

/// Build the HTTP proxy for one account's sticky session on `provider`.
/// Credentials are never logged by callers; `ProxyConfig::url` percent-encodes
/// them into the proxy URL the HTTP client dials.
#[must_use]
pub fn build_proxy(provider: &ResidentialProxyProviderConfig, session_id: &str) -> ProxyConfig {
   let ttl = effective_ttl_minutes(provider);
   let mut username = provider.username.clone();
   let mut password = provider.password.clone();
   let mut port = provider.port;
   match provider.kind {
      ResidentialProviderKind::Proxyrack => {
         // Sticky-port session; `refreshMinutes` at the documented 300 min
         // maximum keeps the peer pinned as long as Proxyrack allows.
         // Deliberately no `udp=true` and no `timeoutSeconds` (that is a
         // connection timeout, not a session lifetime).
         username = format!("{};country={}", provider.username, country_upper(provider));
         let city = token(&provider.city);
         if !city.is_empty() {
            username.push_str(&format!(";city={}", provider.city.trim().replace(' ', "")));
         }
         username.push_str(&format!(
            ";session={session_id};refreshMinutes={}",
            ttl.max(1)
         ));
      },
      ResidentialProviderKind::Iproyal => {
         password = format!("{}_country-{}", provider.password, country_lower(provider));
         append_iproyal_targeting(&mut password, provider);
         password.push_str(&format!(
            "_session-{session_id}_lifetime-{}",
            iproyal_lifetime(ttl, false)
         ));
      },
      ResidentialProviderKind::IproyalReseller => {
         // Reseller gateways join the first parameter with `-`.
         password = format!("{}-country-{}", provider.password, country_lower(provider));
         append_iproyal_targeting(&mut password, provider);
         password.push_str(&format!(
            "_session-{session_id}_lifetime-{}",
            iproyal_lifetime(ttl, false)
         ));
      },
      ResidentialProviderKind::BrightData => {
         username = format!("{}-country-{}", provider.username, country_lower(provider));
         let state = token(&provider.state);
         let city = token(&provider.city);
         if !state.is_empty() {
            // Bright Data takes the ISO 3166-2 subdivision code (`ny`).
            let code = if state == "newyork" {
               "ny".to_owned()
            } else {
               state
            };
            username.push_str(&format!("-state-{code}"));
         } else if !city.is_empty() {
            username.push_str(&format!("-city-{city}"));
         }
         // The session parameter must come last in the username.
         username.push_str(&format!("-session-{session_id}"));
      },
      ResidentialProviderKind::GoProxy => {
         username = format!("{}-country-{}", provider.username, country_upper(provider));
         let region = provider.state.trim().replace(' ', "");
         let city = provider.city.trim().replace(' ', "");
         if !region.is_empty() {
            username.push_str(&format!("-region-{region}"));
         } else if !city.is_empty() {
            username.push_str(&format!("-city-{city}"));
         }
         username.push_str(&format!("-session-{session_id}-time-{}", ttl.max(1)));
      },
      ResidentialProviderKind::DataImpulse => {
         username = format!("{}__cr.{}", provider.username, country_lower(provider));
         let state = dataimpulse_token(&provider.state);
         let city = token(&provider.city);
         if !state.is_empty() {
            username.push_str(&format!(";state.{state}"));
         } else if !city.is_empty() {
            username.push_str(&format!(";city.{city}"));
         }
         username.push_str(&format!(";sessttl.{}", ttl.max(1)));
         // The sticky port is the session: a stored numeric session id in
         // range selects the port, anything else keeps the configured port.
         if let Ok(sticky) = session_id.parse::<u16>()
            && sticky >= provider.port
            && sticky
               <= provider
                  .sticky_port_max
                  .unwrap_or(20_000)
                  .max(provider.port)
         {
            port = sticky;
         }
      },
      ResidentialProviderKind::Evomi => {
         let is_premium = provider.is_evomi_premium();
         let base_pass = if provider.latency_enabled && !is_premium {
            provider.password.clone()
         } else {
            strip_evomi_latency(&provider.password)
         };
         password = format!("{base_pass}_country-{}", country_lower(provider));
         let region = provider.state.trim().replace(' ', "");
         let city = provider.city.trim().replace(' ', "");
         if !region.is_empty() {
            password.push_str(&format!("_region-{region}"));
         } else if !city.is_empty() {
            password.push_str(&format!("_city-{city}"));
         }
         if !is_premium
            && provider.latency_enabled
            && let Some(latency_ms) = provider.latency_ms.filter(|&ms| ms > 0)
            && !provider.password.contains("_extended-1")
            && !password.contains("_latency-")
         {
            password.push_str(&format!("_latency-{latency_ms}"));
         }
         if ttl == 0 {
            password.push_str(&format!("_hardsession-{session_id}"));
         } else {
            password.push_str(&format!("_session-{session_id}_lifetime-{}", ttl.clamp(1, 1_440)));
         }
      },
   }
   let kind = if provider.kind == ResidentialProviderKind::Evomi && port == 1002 {
      ProxyKind::Socks5
   } else {
      ProxyKind::Http
   };
   ProxyConfig {
      host: provider.host.clone(),
      port,
      kind,
      username: Some(username),
      password: Some(password),
   }
}

fn strip_evomi_latency(password: &str) -> String {
   let mut out = password.to_owned();
   while let Some(idx) = out.find("_latency-") {
      let after = idx + "_latency-".len();
      let digits_len = out[after..].bytes().take_while(u8::is_ascii_digit).count();
      out.replace_range(idx..after + digits_len, "");
   }
   while out.contains("__") {
      out = out.replace("__", "_");
   }
   out.trim_end_matches('_').to_owned()
}

fn append_iproyal_targeting(password: &mut String, provider: &ResidentialProxyProviderConfig) {
   let state = token(&provider.state);
   let city = token(&provider.city);
   if !state.is_empty() {
      password.push_str(&format!("_state-{state}"));
   } else if !city.is_empty() {
      password.push_str(&format!("_city-{city}"));
   }
}

/// IPRoyal lifetimes are a single unit (`7d`, `24h`, ...), never `168h`.
fn iproyal_lifetime(ttl_minutes: u32, _hours: bool) -> String {
   if ttl_minutes == 0 || ttl_minutes >= 7 * 24 * 60 {
      "7d".to_owned()
   } else if ttl_minutes % (24 * 60) == 0 {
      format!("{}d", ttl_minutes / (24 * 60))
   } else if ttl_minutes % 60 == 0 {
      format!("{}h", ttl_minutes / 60)
   } else {
      format!("{}m", ttl_minutes)
   }
}

/// Whether `provider` itself is usable (enabled, fully configured, not kicked),
/// independent of the pool-wide search `enabled` toggle. This is what Grok
/// attaching uses, so it keeps a residential exit even when residential search
/// routing is turned off.
fn provider_active(
   provider: &ResidentialProxyProviderConfig,
   states: &HashMap<String, ProviderState>,
) -> bool {
   provider.enabled
      && !provider.host.trim().is_empty()
      && !provider.username.trim().is_empty()
      && !provider.password.trim().is_empty()
      && !states.get(&provider.id).is_some_and(|state| state.kicked)
}

/// Whether `provider` can take search traffic right now under `settings`: the
/// search `enabled` toggle plus the provider being active.
fn provider_usable(
   settings: &ResidentialProxiesConfig,
   provider: &ResidentialProxyProviderConfig,
   states: &HashMap<String, ProviderState>,
) -> bool {
   settings.enabled && provider_active(provider, states)
}

#[derive(Clone, Default)]
struct Telemetry {
   requests:      u64,
   successes:     u64,
   failures:      u64,
   rate_limited:  u64,
   suspensions:   u64,
   latency_count: u64,
   latency_total: u64,
   latency_max:   u64,
   recent:        VecDeque<u64>,
   last_latency:  Option<u64>,
   last_ok_at:    Option<i64>,
   last_fail_at:  Option<i64>,
   last_error:    Option<String>,
}

impl Telemetry {
   fn record(&mut self, outcome: SearchOutcome, latency_ms: u64, at: i64, error: Option<String>) {
      self.requests = self.requests.saturating_add(1);
      self.latency_count = self.latency_count.saturating_add(1);
      self.latency_total = self.latency_total.saturating_add(latency_ms);
      self.latency_max = self.latency_max.max(latency_ms);
      self.last_latency = Some(latency_ms);
      if self.recent.len() >= RECENT_LATENCIES {
         self.recent.pop_front();
      }
      self.recent.push_back(latency_ms);
      match outcome {
         SearchOutcome::Success => {
            self.successes = self.successes.saturating_add(1);
            self.last_ok_at = Some(at);
         },
         SearchOutcome::Suspended => {
            self.suspensions = self.suspensions.saturating_add(1);
            self.failures = self.failures.saturating_add(1);
            self.last_fail_at = Some(at);
            if let Some(error) = error {
               self.last_error = Some(error);
            }
         },
         SearchOutcome::RateLimited => {
            self.rate_limited = self.rate_limited.saturating_add(1);
            self.last_ok_at = Some(at);
         },
         SearchOutcome::Failure => {
            self.failures = self.failures.saturating_add(1);
            self.last_fail_at = Some(at);
            if let Some(error) = error {
               self.last_error = Some(error);
            }
         },
      }
   }

   fn avg_ms(&self) -> Option<u64> {
      (self.latency_count > 0).then(|| self.latency_total / self.latency_count.max(1))
   }

   fn p95_ms(&self) -> Option<u64> {
      if self.recent.is_empty() {
         return None;
      }
      let mut sorted: Vec<u64> = self.recent.iter().copied().collect();
      sorted.sort_unstable();
      let index = ((sorted.len() as f64 * 0.95).ceil() as usize)
         .saturating_sub(1)
         .min(sorted.len() - 1);
      sorted.get(index).copied()
   }
}

/// Per-provider snapshot rendered by `/admin/stats/proxies` and its JSON data.
#[derive(Clone, Debug, Serialize)]
pub struct ProviderHealth {
   pub id:                           String,
   pub name:                         String,
   pub kind:                         String,
   pub kind_label:                   String,
   pub enabled:                      bool,
   pub host:                         String,
   pub port:                         u16,
   pub sticky_port_max:              Option<u16>,
   pub username:                     String,
   pub has_password:                 bool,
   pub country:                      String,
   pub state:                        String,
   pub city:                         String,
   pub session_ttl_minutes:          u32,
   pub latency_ms:                   Option<u32>,
   pub latency_enabled:              bool,
   pub effective_ttl_minutes:        u32,
   pub retention:                    String,
   /// `active`, `kicked`, `disabled`, or `unconfigured`.
   pub status:                       String,
   pub kicked:                       bool,
   pub kick_reason:                  String,
   pub kicked_at:                    Option<i64>,
   pub accounts:                     u64,
   pub requests:                     u64,
   pub successes:                    u64,
   pub failures:                     u64,
   pub rate_limited:                 u64,
   pub success_rate:                 Option<f64>,
   pub suspensions:                  i64,
   /// Suspensions per 100 searches served by this provider.
   pub suspensions_per_100_searches: Option<f64>,
   pub avg_ms:                       Option<u64>,
   pub p95_ms:                       Option<u64>,
   pub max_ms:                       Option<u64>,
   pub last_latency_ms:              Option<u64>,
   pub last_ok_at:                   Option<i64>,
   pub last_fail_at:                 Option<i64>,
   pub last_error:                   Option<String>,
}

/// Snapshot rendered by `/admin/stats/proxies` and `/admin/stats/proxies/data`.
#[derive(Clone, Debug, Serialize)]
pub struct Panel {
   pub enabled:              bool,
   pub maintain_signup_ip:   bool,
   pub taper_after_searches: u32,
   pub tapered_accounts:     usize,
   pub file_enabled:         bool,
   pub saved_at:             Option<i64>,
   pub store_error:          Option<String>,
   pub providers:            Vec<ProviderHealth>,
   pub active_providers:     usize,
   pub assigned_accounts:    usize,
   pub total_requests:       u64,
   pub total_suspensions:    i64,
}

struct Live {
   settings:    ResidentialProxiesConfig,
   saved_at:    Option<i64>,
   store_error: Option<String>,
   assignments: HashMap<i64, Assignment>,
   states:      HashMap<String, ProviderState>,
   telemetry:   HashMap<String, Telemetry>,
}

struct Inner {
   file:     ResidentialProxiesConfig,
   store:    Arc<dyn Store>,
   live:     RwLock<Live>,
   changing: Mutex<()>,
   persist:  std::sync::OnceLock<mpsc::Sender<PersistJob>>,
}

enum PersistJob {
   Assignment(Assignment),
   DeleteAssignments(Vec<i64>),
   ProviderState(String, ProviderState),
}

/// Live residential-proxy handle shared across the API client and routes.
#[derive(Clone)]
pub struct ResidentialProxies {
   inner: Arc<Inner>,
}

impl ResidentialProxies {
   /// Open the live pool: file settings apply immediately, then any saved
   /// Postgres override, assignments, and provider state are restored.
   pub async fn open(file: ResidentialProxiesConfig) -> Self {
      let pool = Self::assemble(file, Arc::new(PgStore::new()));
      pool.spawn_persist_writer();
      pool.spawn_health_log();
      if timeout(START_PATIENCE, pool.restore()).await.is_err() {
         pool.note_store_error("the database did not answer in time".to_owned());
      }
      pool
   }

   /// A disabled, in-memory pool for tests outside this module.
   #[cfg(test)]
   pub(crate) fn for_tests() -> Self {
      Self::assemble(
         ResidentialProxiesConfig::default(),
         Arc::new(tests::MemStore::default()),
      )
   }

   fn assemble(file: ResidentialProxiesConfig, store: Arc<dyn Store>) -> Self {
      Self {
         inner: Arc::new(Inner {
            file: file.clone(),
            store,
            live: RwLock::new(Live {
               settings:    file,
               saved_at:    None,
               store_error: None,
               assignments: HashMap::new(),
               states:      HashMap::new(),
               telemetry:   HashMap::new(),
            }),
            changing: Mutex::new(()),
            persist: std::sync::OnceLock::new(),
         }),
      }
   }

   fn spawn_persist_writer(&self) {
      let Ok(handle) = tokio::runtime::Handle::try_current() else {
         return;
      };
      let (tx, mut rx) = mpsc::channel::<PersistJob>(512);
      if self.inner.persist.set(tx).is_err() {
         return;
      }
      let store = Arc::clone(&self.inner.store);
      handle.spawn(async move {
         while let Some(job) = rx.recv().await {
            match job {
               PersistJob::Assignment(assignment) => {
                  if let Err(err) = store.save_assignment(&assignment).await {
                     tracing::warn!("residential proxy assignment was not saved: {err}");
                  }
               },
               PersistJob::DeleteAssignments(account_ids) => {
                  if let Err(err) = store.delete_assignments(&account_ids).await {
                     tracing::warn!("residential proxy assignments were not deleted: {err}");
                  }
               },
               PersistJob::ProviderState(provider_id, state) => {
                  if let Err(err) = store.save_provider_state(&provider_id, &state).await {
                     tracing::warn!("residential proxy provider state was not saved: {err}");
                  }
               },
            }
         }
      });
   }

   /// Periodically log per-provider health so response-time drift and
   /// suspension clusters are visible even between admin page visits.
   fn spawn_health_log(&self) {
      let Ok(handle) = tokio::runtime::Handle::try_current() else {
         return;
      };
      let pool = self.clone();
      handle.spawn(async move {
         let mut every = interval(Duration::from_secs(10 * 60));
         every.set_missed_tick_behavior(MissedTickBehavior::Skip);
         every.tick().await;
         loop {
            every.tick().await;
            let panel = pool.panel();
            if !panel.enabled {
               continue;
            }
            for provider in &panel.providers {
               tracing::info!(
                  provider = %provider.id,
                  status = %provider.status,
                  accounts = provider.accounts,
                  requests = provider.requests,
                  avg_ms = provider.avg_ms.unwrap_or(0),
                  p95_ms = provider.p95_ms.unwrap_or(0),
                  suspensions = provider.suspensions,
                  "residential proxy provider health"
               );
            }
         }
      });
   }

   fn queue(&self, job: PersistJob) {
      if let Some(tx) = self.inner.persist.get() {
         let _ = tx.try_send(job);
      }
   }

   fn note_store_error(&self, error: String) {
      tracing::warn!(
         "the saved residential proxy settings were not read ({error}); running on the \
          configuration file's"
      );
      self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error = Some(error);
   }

   /// Reload saved settings, assignments, and provider state from Postgres.
   pub async fn restore(&self) {
      let _changing = self.inner.changing.lock().await;
      match self.inner.store.load_settings().await {
         Ok(Some((body, saved_at))) => {
            match serde_json::from_value::<ResidentialProxiesConfig>(body) {
               Ok(parsed) => {
                  let mut live = self
                     .inner
                     .live
                     .write()
                     .unwrap_or_else(PoisonError::into_inner);
                  live.settings = parsed;
                  live.saved_at = Some(saved_at);
                  live.store_error = None;
               },
               Err(_) => {
                  return self.note_store_error(
                     "the saved residential proxy settings cannot be read".to_owned(),
                  );
               },
            }
         },
         Ok(None) => {},
         Err(err) => return self.note_store_error(err),
      }
      match self.inner.store.load_assignments().await {
         Ok(assignments) => {
            let mut live = self
               .inner
               .live
               .write()
               .unwrap_or_else(PoisonError::into_inner);
            live.assignments = assignments.into_iter().map(|a| (a.account_id, a)).collect();
         },
         Err(err) => return self.note_store_error(err),
      }
      match self.inner.store.load_provider_states().await {
         Ok(states) => {
            let mut live = self
               .inner
               .live
               .write()
               .unwrap_or_else(PoisonError::into_inner);
            for (provider_id, state) in states {
               live
                  .telemetry
                  .entry(provider_id.clone())
                  .or_default()
                  .suspensions = u64::try_from(state.suspensions).unwrap_or(0);
               live.states.insert(provider_id, state);
            }
         },
         Err(err) => return self.note_store_error(err),
      }
   }

   /// Whether startup failed to read Postgres and a retry is worth attempting.
   #[must_use]
   pub fn unread(&self) -> bool {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error
         .is_some()
   }

   /// Live settings currently in force (credentials included; never render).
   #[must_use]
   pub fn settings(&self) -> ResidentialProxiesConfig {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .settings
         .clone()
   }

   #[must_use]
   pub fn enabled(&self) -> bool {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .settings
         .enabled
   }

   #[must_use]
   pub fn maintain_signup_ip(&self) -> bool {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .settings
         .maintain_signup_ip
   }

   #[must_use]
   pub fn taper_after_searches(&self) -> u32 {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .settings
         .taper_after_searches
   }

   /// Remove residential assignments for accounts that have tapered off onto
   /// SOCKS5 so `assigned_accounts` and provider health counts stay accurate.
   pub fn release_accounts(&self, account_ids: impl IntoIterator<Item = i64>) {
      let mut removed = Vec::new();
      {
         let mut live = self
            .inner
            .live
            .write()
            .unwrap_or_else(PoisonError::into_inner);
         for id in account_ids {
            if live.assignments.remove(&id).is_some() {
               removed.push(id);
            }
         }
      }
      if !removed.is_empty() {
         self.queue(PersistJob::DeleteAssignments(removed));
      }
   }

   fn active_providers(live: &Live) -> Vec<ResidentialProxyProviderConfig> {
      live
         .settings
         .providers
         .iter()
         .filter(|provider| provider_usable(&live.settings, provider, &live.states))
         .cloned()
         .collect()
   }

   /// The residential proxy this search account leaves through, assigning a
   /// random active provider with a fresh max-lifetime sticky session when
   /// the account has none (a newly added account) or when its provider has
   /// left rotation. `None` when residential proxies are off or no provider
   /// is usable, in which case search keeps the SOCKS5 exit.
   #[must_use]
   pub fn proxy_for_account(&self, account_id: i64) -> Option<ProxyConfig> {
      {
         let live = self
            .inner
            .live
            .read()
            .unwrap_or_else(PoisonError::into_inner);
         if !live.settings.enabled {
            return None;
         }
         if let Some(assignment) = live.assignments.get(&account_id)
            && let Some(provider) = live
               .settings
               .providers
               .iter()
               .find(|p| p.id == assignment.provider_id)
            && provider_usable(&live.settings, provider, &live.states)
         {
            return Some(build_proxy(provider, &assignment.session_id));
         }
      }
      self.assign(account_id, None)
   }

   /// Assign (or reassign) `account_id` to a random active provider other
   /// than `exclude`, generating a fresh sticky session. Persists the new
   /// binding through the writer queue.
   fn assign(&self, account_id: i64, exclude: Option<&str>) -> Option<ProxyConfig> {
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      let active: Vec<ResidentialProxyProviderConfig> = Self::active_providers(&live)
         .into_iter()
         .filter(|provider| Some(provider.id.as_str()) != exclude)
         .collect();
      if active.is_empty() {
         return None;
      }
      let provider = active[random_index(active.len())].clone();
      let assignment = Assignment {
         account_id,
         provider_id: provider.id.clone(),
         session_id: new_session_id(&provider),
         assigned_at: now_unix(),
      };
      let proxy = build_proxy(&provider, &assignment.session_id);
      live.assignments.insert(account_id, assignment.clone());
      drop(live);
      self.queue(PersistJob::Assignment(assignment));
      Some(proxy)
   }

   /// The residential proxy an account uses for *attaching* a Grok Plus
   /// subscription, independent of the search-only `enabled` toggle.
   ///
   /// Grok linking always leaves through a residential exit whenever any
   /// provider is configured and active — even when residential search routing
   /// is turned off on `/admin/stats/proxies` — so attaching a paid account
   /// stays on a residential IP as intended. The account's existing sticky
   /// binding is reused when its provider is still active, so attach and search
   /// share one exit per account. Returns `None` only when no provider is
   /// active at all (every provider disabled, unconfigured, or kicked), in
   /// which case the caller leaves through its ordinary exit.
   #[must_use]
   pub fn attach_proxy_for_account(&self, account_id: i64) -> Option<ProxyConfig> {
      {
         let live = self
            .inner
            .live
            .read()
            .unwrap_or_else(PoisonError::into_inner);
         if let Some(assignment) = live.assignments.get(&account_id)
            && let Some(provider) = live
               .settings
               .providers
               .iter()
               .find(|provider| provider.id == assignment.provider_id)
            && provider_active(provider, &live.states)
         {
            return Some(build_proxy(provider, &assignment.session_id));
         }
      }
      self.assign_active(account_id, None)
   }

   /// Assign `account_id` to a random active provider, ignoring the search
   /// `enabled` toggle (used by [`Self::attach_proxy_for_account`]). Persists
   /// the binding through the writer queue so attach and search reuse one exit.
   fn assign_active(&self, account_id: i64, exclude: Option<&str>) -> Option<ProxyConfig> {
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      let active: Vec<ResidentialProxyProviderConfig> = live
         .settings
         .providers
         .iter()
         .filter(|provider| provider_active(provider, &live.states))
         .filter(|provider| Some(provider.id.as_str()) != exclude)
         .cloned()
         .collect();
      if active.is_empty() {
         return None;
      }
      let provider = active[random_index(active.len())].clone();
      let assignment = Assignment {
         account_id,
         provider_id: provider.id.clone(),
         session_id: new_session_id(&provider),
         assigned_at: now_unix(),
      };
      let proxy = build_proxy(&provider, &assignment.session_id);
      live.assignments.insert(account_id, assignment.clone());
      drop(live);
      self.queue(PersistJob::Assignment(assignment));
      Some(proxy)
   }

   /// Make sure every account in `account_ids` holds a provider binding.
   /// Called at startup and when new accounts join the pool, so a new search
   /// account uses a residential proxy from its first search.
   pub fn ensure_assignments<'a>(&self, account_ids: impl IntoIterator<Item = &'a i64>) {
      for account_id in account_ids {
         let _ = self.proxy_for_account(*account_id);
      }
   }

   /// Ensure each `(account_id, optional (provider, sticky_session))` holds an
   /// active residential provider binding. When `maintain_signup_ip` is enabled
   /// (default), accounts carrying a matching active signup proxy hint are bound
   /// (or rebound if previously assigned a different provider) to that exact
   /// provider and sticky session so post-signup searches keep the creation IP.
   pub fn ensure_assignments_with_hints<'a>(
      &self,
      accounts: impl IntoIterator<Item = (i64, Option<(&'a str, &'a str)>)>,
   ) {
      let (enabled, maintain_signup) = {
         let live = self
            .inner
            .live
            .read()
            .unwrap_or_else(PoisonError::into_inner);
         (live.settings.enabled, live.settings.maintain_signup_ip)
      };
      if !enabled {
         return;
      }
      for (account_id, hint) in accounts {
         if maintain_signup
            && let Some((hint_provider, hint_session)) = hint
            && self.assign_hinted(account_id, hint_provider, hint_session).is_some()
         {
            continue;
         }
         let already_usable = {
            let live = self
               .inner
               .live
               .read()
               .unwrap_or_else(PoisonError::into_inner);
            live
               .assignments
               .get(&account_id)
               .and_then(|assignment| {
                  live
                     .settings
                     .providers
                     .iter()
                     .find(|p| p.id == assignment.provider_id)
               })
               .is_some_and(|provider| provider_usable(&live.settings, provider, &live.states))
         };
         if already_usable {
            continue;
         }
         let _ = self.assign(account_id, None);
      }
   }

   fn assign_hinted(
      &self,
      account_id: i64,
      hint_provider: &str,
      hint_session: &str,
   ) -> Option<ProxyConfig> {
      let clean_session = hint_session.trim();
      if !(4..=48).contains(&clean_session.len())
         || !clean_session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
      {
         return None;
      }
      let norm_hint = normalize_provider_slug(hint_provider);
      let is_premium_hint = norm_hint == "evomi_premium";
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      let active = Self::active_providers(&live);
      let provider = active
         .iter()
         .find(|p| normalize_provider_slug(&p.id) == norm_hint)
         .or_else(|| {
            active.iter().find(|p| {
               if is_premium_hint {
                  p.is_evomi_premium()
               } else if norm_hint == "evomi" {
                  p.kind == ResidentialProviderKind::Evomi && !p.is_evomi_premium()
               } else {
                  p.kind.as_str() == norm_hint
               }
            })
         })?
         .clone();
      if let Some(existing) = live.assignments.get(&account_id)
         && existing.provider_id == provider.id
         && existing.session_id == clean_session
      {
         return Some(build_proxy(&provider, &existing.session_id));
      }
      let assignment = Assignment {
         account_id,
         provider_id: provider.id.clone(),
         session_id: clean_session.to_owned(),
         assigned_at: now_unix(),
      };
      let proxy = build_proxy(&provider, &assignment.session_id);
      live.assignments.insert(account_id, assignment.clone());
      drop(live);
      self.queue(PersistJob::Assignment(assignment));
      Some(proxy)
   }

   /// Provider currently bound to `account_id`, if any.
   #[must_use]
   pub fn provider_for_account(&self, account_id: i64) -> Option<String> {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .assignments
         .get(&account_id)
         .map(|assignment| assignment.provider_id.clone())
   }

   /// Record one search made through the account's residential provider.
   pub fn record_result(
      &self,
      account_id: i64,
      latency: Duration,
      outcome: SearchOutcome,
      error: Option<String>,
   ) {
      let latency_ms = u64::try_from(latency.as_millis()).unwrap_or(u64::MAX);
      let at = now_unix();
      let mut persisted_state: Option<(String, ProviderState)> = None;
      {
         let mut live = self
            .inner
            .live
            .write()
            .unwrap_or_else(PoisonError::into_inner);
         let Some(provider_id) = live
            .assignments
            .get(&account_id)
            .map(|a| a.provider_id.clone())
         else {
            return;
         };
         live
            .telemetry
            .entry(provider_id.clone())
            .or_default()
            .record(outcome, latency_ms, at, error);
         if outcome == SearchOutcome::Suspended {
            let state = live.states.entry(provider_id.clone()).or_default();
            state.suspensions = state.suspensions.saturating_add(1);
            persisted_state = Some((provider_id, state.clone()));
         }
      }
      if let Some((provider_id, state)) = persisted_state {
         self.queue(PersistJob::ProviderState(provider_id, state));
      }
   }

   /// Note a proxy fault seen on `account_id`'s provider. The provider is
   /// kicked out of rotation and every account bound to it is rebound to a
   /// random other active provider with a fresh session. Returns the kicked
   /// provider id when this call kicked it.
   pub fn note_fault(&self, account_id: i64, fault: ProxyFault) -> Option<String> {
      let provider_id = self.provider_for_account(account_id)?;
      Some(self.kick_provider(&provider_id, fault.label()))
   }

   /// Kick `provider_id` out of rotation (bad credentials / bandwidth drain,
   /// or an operator pressing the button) and rebind its accounts.
   pub fn kick_provider(&self, provider_id: &str, reason: &str) -> String {
      let (state, affected): (ProviderState, Vec<i64>) = {
         let mut live = self
            .inner
            .live
            .write()
            .unwrap_or_else(PoisonError::into_inner);
         let state = live.states.entry(provider_id.to_owned()).or_default();
         if !state.kicked {
            state.kicked = true;
            state.kick_reason = reason.chars().take(240).collect();
            state.kicked_at = now_unix();
         }
         let state = state.clone();
         let affected = live
            .assignments
            .values()
            .filter(|assignment| assignment.provider_id == provider_id)
            .map(|assignment| assignment.account_id)
            .collect();
         (state, affected)
      };
      tracing::warn!(
         provider = provider_id,
         reason,
         accounts = affected.len(),
         "residential proxy provider kicked out of rotation; rebinding its accounts"
      );
      self.queue(PersistJob::ProviderState(provider_id.to_owned(), state));
      for account_id in affected {
         let _ = self.assign(account_id, Some(provider_id));
      }
      provider_id.to_owned()
   }

   /// Return a kicked provider to rotation.
   pub fn restore_provider(&self, provider_id: &str) {
      let state = {
         let mut live = self
            .inner
            .live
            .write()
            .unwrap_or_else(PoisonError::into_inner);
         let state = live.states.entry(provider_id.to_owned()).or_default();
         state.kicked = false;
         state.kick_reason.clear();
         state.kicked_at = 0;
         state.clone()
      };
      tracing::info!(
         provider = provider_id,
         "residential proxy provider returned to rotation"
      );
      self.queue(PersistJob::ProviderState(provider_id.to_owned(), state));
   }

   /// Persist new settings to Postgres and apply them live. Accounts bound
   /// to providers that are gone or disabled are rebound lazily on their
   /// next search by [`Self::proxy_for_account`].
   pub async fn save(&self, settings: ResidentialProxiesConfig) -> Result<(), String> {
      let _changing = self.inner.changing.lock().await;
      let now = now_unix();
      let body = json!(settings);
      self
         .inner
         .store
         .save_settings(&body, now)
         .await
         .map_err(|err| {
            format!("Could not save residential proxy settings ({err}). Nothing was changed.")
         })?;
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.settings = settings;
      live.saved_at = Some(now);
      live.store_error = None;
      tracing::info!("residential proxy settings updated live");
      Ok(())
   }

   /// Forget the Postgres override and revert to `[residentialProxies]`.
   pub async fn use_file(&self) -> Result<bool, String> {
      let _changing = self.inner.changing.lock().await;
      let existed = self
         .inner
         .store
         .clear_settings()
         .await
         .map_err(|err| format!("Could not clear saved residential proxy settings ({err})."))?;
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.settings = self.inner.file.clone();
      live.saved_at = None;
      live.store_error = None;
      tracing::info!("residential proxies reset to configuration file");
      Ok(existed)
   }

   /// Snapshot for `/admin/stats/proxies` and `/admin/stats/proxies/data`.
   #[must_use]
   pub fn panel(&self) -> Panel {
      let live = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let mut accounts_by_provider: HashMap<&str, u64> = HashMap::new();
      for assignment in live.assignments.values() {
         *accounts_by_provider
            .entry(assignment.provider_id.as_str())
            .or_default() += 1;
      }
      let providers = live
         .settings
         .providers
         .iter()
         .map(|provider| {
            let telemetry = live
               .telemetry
               .get(&provider.id)
               .cloned()
               .unwrap_or_default();
            let state = live.states.get(&provider.id).cloned().unwrap_or_default();
            let usable = provider_usable(&live.settings, provider, &live.states);
            let status = if state.kicked {
               "kicked"
            } else if !live.settings.enabled || !provider.enabled {
               "disabled"
            } else if provider.host.trim().is_empty()
               || provider.username.trim().is_empty()
               || provider.password.trim().is_empty()
            {
               "unconfigured"
            } else {
               "active"
            };
            let _ = usable;
            let requests = telemetry.requests;
            ProviderHealth {
               id: provider.id.clone(),
               name: provider.name.clone(),
               kind: provider.kind.as_str().to_owned(),
               kind_label: provider.kind.label().to_owned(),
               enabled: provider.enabled,
               host: provider.host.clone(),
               port: provider.port,
               sticky_port_max: provider.sticky_port_max,
               username: provider.username.clone(),
               has_password: !provider.password.is_empty(),
               country: country_upper(provider),
               state: provider.state.clone(),
               city: provider.city.clone(),
               session_ttl_minutes: provider.session_ttl_minutes,
               latency_ms: provider.latency_ms,
               latency_enabled: provider.latency_enabled,
               effective_ttl_minutes: effective_ttl_minutes(provider),
               retention: provider.kind.retention_hint().to_owned(),
               status: status.to_owned(),
               kicked: state.kicked,
               kick_reason: state.kick_reason.clone(),
               kicked_at: (state.kicked_at > 0).then_some(state.kicked_at),
               accounts: accounts_by_provider
                  .get(provider.id.as_str())
                  .copied()
                  .unwrap_or(0),
               requests,
               successes: telemetry.successes,
               failures: telemetry.failures,
               rate_limited: telemetry.rate_limited,
               success_rate: (requests > 0).then(|| telemetry.successes as f64 / requests as f64),
               suspensions: state.suspensions,
               suspensions_per_100_searches: (requests > 0)
                  .then(|| state.suspensions as f64 * 100.0 / requests as f64),
               avg_ms: telemetry.avg_ms(),
               p95_ms: telemetry.p95_ms(),
               max_ms: (telemetry.latency_count > 0).then_some(telemetry.latency_max),
               last_latency_ms: telemetry.last_latency,
               last_ok_at: telemetry.last_ok_at,
               last_fail_at: telemetry.last_fail_at,
               last_error: telemetry.last_error.clone(),
            }
         })
         .collect::<Vec<_>>();
      Panel {
         enabled: live.settings.enabled,
         maintain_signup_ip: live.settings.maintain_signup_ip,
         taper_after_searches: live.settings.taper_after_searches,
         tapered_accounts: 0,
         file_enabled: self.inner.file.enabled,
         saved_at: live.saved_at,
         store_error: live.store_error.clone(),
         active_providers: providers
            .iter()
            .filter(|provider| provider.status == "active")
            .count(),
         assigned_accounts: live.assignments.len(),
         total_requests: providers.iter().map(|provider| provider.requests).sum(),
         total_suspensions: providers.iter().map(|provider| provider.suspensions).sum(),
         providers,
      }
   }
}

/// JSON payload submitted by the `/admin/stats/proxies` provider editor.
#[derive(Clone, Debug, Deserialize)]
pub struct ProvidersInput {
   pub enabled:              bool,
   #[serde(default = "default_true")]
   pub maintain_signup_ip:   bool,
   #[serde(default)]
   pub taper_after_searches: Option<f64>,
   #[serde(default)]
   pub providers:            Vec<ProviderInput>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProviderInput {
   pub id:                  String,
   #[serde(default)]
   pub name:                String,
   pub kind:                String,
   #[serde(default = "default_true")]
   pub enabled:             bool,
   pub host:                String,
   pub port:                f64,
   #[serde(default)]
   pub sticky_port_max:     Option<f64>,
   #[serde(default)]
   pub username:            String,
   /// Empty keeps the stored password for an existing provider id.
   #[serde(default)]
   pub password:            String,
   #[serde(default)]
   pub country:             String,
   #[serde(default)]
   pub state:               String,
   #[serde(default)]
   pub city:                String,
   #[serde(default)]
   pub session_ttl_minutes: f64,
   #[serde(default)]
   pub latency_ms:          Option<f64>,
   #[serde(default)]
   pub latency_enabled:     Option<bool>,
}

const fn default_true() -> bool {
   true
}

fn normalize_provider_slug(raw: &str) -> String {
   raw.trim().to_ascii_lowercase().replace(['-', ' '], "_")
}

fn whole(value: f64, min: u64, max: u64, label: &str) -> Result<u64, String> {
   if !value.is_finite() || value.fract() != 0.0 || value < min as f64 || value > max as f64 {
      return Err(format!(
         "{label} must be a whole number between {min} and {max}."
      ));
   }
   Ok(value as u64)
}

fn clean_field(value: &str, label: &str, max: usize) -> Result<String, String> {
   let cleaned = value.trim().to_owned();
   if cleaned.chars().any(char::is_control) || cleaned.len() > max {
      return Err(format!("{label} is invalid."));
   }
   Ok(cleaned)
}

impl ProvidersInput {
   /// Validate the admin form payload into a [`ResidentialProxiesConfig`],
   /// keeping stored passwords where the form left the field blank.
   pub fn validate(
      self,
      current: &ResidentialProxiesConfig,
   ) -> Result<ResidentialProxiesConfig, String> {
      if self.providers.len() > MAX_PROVIDERS {
         return Err(format!(
            "At most {MAX_PROVIDERS} providers can be configured."
         ));
      }
      let mut seen: HashSet<String> = HashSet::new();
      let mut providers = Vec::with_capacity(self.providers.len());
      for input in self.providers {
         let id = clean_field(&input.id, "Provider id", 48)?;
         if id.is_empty()
            || !id.bytes().all(|byte| {
               byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
            })
         {
            return Err(format!(
               "Provider id {id:?} must be lowercase letters, digits, '-' or '_'."
            ));
         }
         if !seen.insert(id.clone()) {
            return Err(format!("Provider id {id:?} is used twice."));
         }
         let kind = ResidentialProviderKind::parse(&input.kind)
            .ok_or_else(|| format!("Provider {id}: unknown kind {:?}.", input.kind))?;
         let name = {
            let cleaned = clean_field(&input.name, "Provider name", 80)?;
            if cleaned.is_empty() {
               id.clone()
            } else {
               cleaned
            }
         };
         let host = clean_field(&input.host, "Provider host", 253)?;
         if host.contains("://")
            || host
               .chars()
               .any(|ch| ch.is_whitespace() || matches!(ch, '@' | '/' | ':'))
         {
            return Err(format!(
               "Provider {id}: host must be a hostname without scheme or port."
            ));
         }
         let port = u16::try_from(whole(input.port, 1, 0xFFFF, "Provider port")?)
            .map_err(|_| "Provider port is out of range.".to_owned())?;
         let sticky_port_max = match input.sticky_port_max {
            Some(raw) => {
               Some(
                  u16::try_from(whole(raw, 1, 0xFFFF, "Sticky port max")?)
                     .map_err(|_| "Sticky port max is out of range.".to_owned())?,
               )
            },
            None => None,
         };
         if let Some(max) = sticky_port_max
            && max < port
         {
            return Err(format!("Provider {id}: sticky port max is below its port."));
         }
         let username = clean_field(&input.username, "Provider username", 300)?;
         let mut password = clean_field(&input.password, "Provider password", 300)?;
         if password.is_empty()
            && let Some(existing) = current.providers.iter().find(|provider| provider.id == id)
         {
            password = existing.password.clone();
         }
         if input.enabled && (host.is_empty() || username.is_empty() || password.is_empty()) {
            return Err(format!(
               "Provider {id}: an enabled provider needs a host, username, and password (leave \
                the password blank to keep the stored one)."
            ));
         }
         let country = {
            let cleaned = token(&input.country);
            if cleaned.is_empty() {
               "US".to_owned()
            } else if cleaned.len() == 2 {
               cleaned.to_ascii_uppercase()
            } else {
               return Err(format!(
                  "Provider {id}: country must be a 2-letter code such as US."
               ));
            }
         };
         let latency_ms = match input.latency_ms {
            Some(raw) => {
               let parsed = u32::try_from(whole(raw, 0, 10_000, "Max latency ms")?)
                  .map_err(|_| "Max latency ms is out of range.".to_owned())?;
               (parsed > 0).then_some(parsed)
            },
            None => None,
         };
         let is_evomi_premium = kind == ResidentialProviderKind::Evomi
            && (id.eq_ignore_ascii_case("evomi_premium")
               || id.eq_ignore_ascii_case("evomi-premium")
               || host.to_ascii_lowercase().contains("premium-residential")
               || password.contains("_mode-"));
         let latency_enabled = input.latency_enabled.unwrap_or(latency_ms.is_some());
         if latency_enabled && latency_ms.is_some() && kind != ResidentialProviderKind::Evomi {
            return Err(format!(
               "Provider {id}: max latency ms is only supported for Evomi Core Residential providers."
            ));
         }
         if latency_enabled && latency_ms.is_some() && is_evomi_premium {
            return Err(format!(
               "Provider {id}: Evomi _latency-<ms> is only supported on Core Residential, not Premium Residential (_mode-quality)."
            ));
         }
         if latency_enabled
            && latency_ms.is_some()
            && kind == ResidentialProviderKind::Evomi
            && password.contains("_extended-1")
         {
            return Err(format!(
               "Provider {id}: Evomi _latency-<ms> cannot be combined with _extended-1."
            ));
         }
         providers.push(ResidentialProxyProviderConfig {
            id,
            name,
            kind,
            enabled: input.enabled,
            host,
            port,
            sticky_port_max,
            username,
            password,
            country,
            state: clean_field(&input.state, "Provider state", 40)?,
            city: clean_field(&input.city, "Provider city", 40)?,
            session_ttl_minutes: u32::try_from(whole(
               input.session_ttl_minutes,
               0,
               10_080,
               "Session TTL minutes",
            )?)
            .map_err(|_| "Session TTL minutes is out of range.".to_owned())?,
            latency_ms,
            latency_enabled,
         });
      }
      let taper_after_searches = match self.taper_after_searches {
         Some(raw) => {
            u32::try_from(whole(raw, 0, 100_000, "Taper off after searches")?)
               .map_err(|_| "Taper off after searches is out of range.".to_owned())?
         },
         None => current.taper_after_searches,
      };
      Ok(ResidentialProxiesConfig {
         enabled: self.enabled,
         maintain_signup_ip: self.maintain_signup_ip,
         taper_after_searches,
         providers,
      })
   }
}

#[cfg(test)]
pub(crate) mod tests {
   use std::sync::Mutex as StdMutex;

   use super::*;

   #[derive(Default)]
   pub(crate) struct MemStore {
      settings:    StdMutex<Option<(Value, i64)>>,
      assignments: StdMutex<HashMap<i64, Assignment>>,
      states:      StdMutex<HashMap<String, ProviderState>>,
      fail:        StdMutex<bool>,
   }

   impl MemStore {
      pub(crate) fn fail(&self, yes: bool) {
         *self.fail.lock().unwrap() = yes;
      }

      fn guard(&self) -> Result<(), String> {
         if *self.fail.lock().unwrap() {
            Err("postgres: connection failed".to_owned())
         } else {
            Ok(())
         }
      }
   }

   impl Store for MemStore {
      fn load_settings(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>> {
         let result = self.guard().map(|()| self.settings.lock().unwrap().clone());
         Box::pin(async move { result })
      }

      fn save_settings<'a>(
         &'a self,
         body: &'a Value,
         now: i64,
      ) -> BoxFuture<'a, Result<(), String>> {
         let body = body.clone();
         Box::pin(async move {
            self.guard()?;
            *self.settings.lock().unwrap() = Some((body, now));
            Ok(())
         })
      }

      fn clear_settings(&self) -> BoxFuture<'_, Result<bool, String>> {
         Box::pin(async move {
            self.guard()?;
            Ok(self.settings.lock().unwrap().take().is_some())
         })
      }

      fn load_assignments(&self) -> BoxFuture<'_, Result<Vec<Assignment>, String>> {
         Box::pin(async move {
            self.guard()?;
            Ok(self.assignments.lock().unwrap().values().cloned().collect())
         })
      }

      fn save_assignment<'a>(
         &'a self,
         assignment: &'a Assignment,
      ) -> BoxFuture<'a, Result<(), String>> {
         let assignment = assignment.clone();
         Box::pin(async move {
            self.guard()?;
            self
               .assignments
               .lock()
               .unwrap()
               .insert(assignment.account_id, assignment);
            Ok(())
         })
      }

      fn delete_assignments<'a>(
         &'a self,
         account_ids: &'a [i64],
      ) -> BoxFuture<'a, Result<(), String>> {
         let account_ids = account_ids.to_vec();
         Box::pin(async move {
            self.guard()?;
            let mut assignments = self.assignments.lock().unwrap();
            for id in account_ids {
               assignments.remove(&id);
            }
            Ok(())
         })
      }

      fn load_provider_states(
         &self,
      ) -> BoxFuture<'_, Result<Vec<(String, ProviderState)>, String>> {
         Box::pin(async move {
            self.guard()?;
            Ok(self
               .states
               .lock()
               .unwrap()
               .iter()
               .map(|(k, v)| (k.clone(), v.clone()))
               .collect())
         })
      }

      fn save_provider_state<'a>(
         &'a self,
         provider_id: &'a str,
         state: &'a ProviderState,
      ) -> BoxFuture<'a, Result<(), String>> {
         let provider_id = provider_id.to_owned();
         let state = state.clone();
         Box::pin(async move {
            self.guard()?;
            self.states.lock().unwrap().insert(provider_id, state);
            Ok(())
         })
      }
   }

   pub(crate) fn provider(
      id: &str,
      kind: ResidentialProviderKind,
   ) -> ResidentialProxyProviderConfig {
      let (host, port) = match kind {
         ResidentialProviderKind::Proxyrack => ("unmetered.residential.proxyrack.net", 10_001),
         ResidentialProviderKind::Iproyal => ("geo.iproyal.com", 12_321),
         ResidentialProviderKind::IproyalReseller => ("iproyal.x.proxiess.com", 12_321),
         ResidentialProviderKind::BrightData => ("brd.superproxy.io", 33_335),
         ResidentialProviderKind::GoProxy => ("proxy.goproxy.com", 30_000),
         ResidentialProviderKind::DataImpulse => ("gw.dataimpulse.com", 10_000),
         ResidentialProviderKind::Evomi => ("rp.evomi.com", 1002),
      };
      ResidentialProxyProviderConfig {
         id: id.to_owned(),
         name: id.to_owned(),
         kind,
         enabled: true,
         host: host.to_owned(),
         port,
         sticky_port_max: (kind == ResidentialProviderKind::DataImpulse).then_some(20_000),
         username: "baseuser".to_owned(),
         password: "basepass".to_owned(),
         country: "US".to_owned(),
         state: "newyork".to_owned(),
         city: String::new(),
         session_ttl_minutes: 0,
         latency_ms: None,
         latency_enabled: true,
      }
   }

   pub(crate) fn file() -> ResidentialProxiesConfig {
      ResidentialProxiesConfig {
         enabled:              true,
         maintain_signup_ip:   true,
         taper_after_searches: crate::config::default_taper_after_searches(),
         providers:            vec![
            provider("iproyal", ResidentialProviderKind::Iproyal),
            provider("brightdata", ResidentialProviderKind::BrightData),
         ],
      }
   }

   pub(crate) fn rig(store: MemStore) -> (ResidentialProxies, Arc<MemStore>) {
      let store = Arc::new(store);
      let pool = ResidentialProxies::assemble(file(), store.clone() as Arc<dyn Store>);
      (pool, store)
   }

   #[test]
   fn builds_max_lifetime_us_sessions_for_every_provider() {
      let proxyrack = provider("proxyrack", ResidentialProviderKind::Proxyrack);
      let built = build_proxy(&proxyrack, "sess123");
      assert_eq!(
         built.username.as_deref(),
         Some("baseuser;country=US;session=sess123;refreshMinutes=300")
      );
      assert!(
         !built
            .username
            .as_deref()
            .unwrap_or_default()
            .contains("udp")
      );

      let iproyal = provider("iproyal", ResidentialProviderKind::Iproyal);
      let built = build_proxy(&iproyal, "abcd1234");
      assert_eq!(
         built.password.as_deref(),
         Some("basepass_country-us_state-newyork_session-abcd1234_lifetime-7d")
      );

      let reseller = provider("reseller", ResidentialProviderKind::IproyalReseller);
      let built = build_proxy(&reseller, "abcd1234");
      assert_eq!(
         built.password.as_deref(),
         Some("basepass-country-us_state-newyork_session-abcd1234_lifetime-7d")
      );

      let bright = provider("brightdata", ResidentialProviderKind::BrightData);
      let built = build_proxy(&bright, "sess99");
      assert_eq!(
         built.username.as_deref(),
         Some("baseuser-country-us-state-ny-session-sess99")
      );
      assert_eq!(built.password.as_deref(), Some("basepass"));

      let goproxy = provider("goproxy", ResidentialProviderKind::GoProxy);
      let built = build_proxy(&goproxy, "sess77");
      assert_eq!(
         built.username.as_deref(),
         Some("baseuser-country-US-region-newyork-session-sess77-time-60")
      );

      let impulse = provider("dataimpulse", ResidentialProviderKind::DataImpulse);
      let built = build_proxy(&impulse, "12345");
      assert_eq!(
         built.username.as_deref(),
         Some("baseuser__cr.us;state.newyork;sessttl.1440")
      );
      assert_eq!(built.port, 12_345);

      let mut evomi = provider("evomi", ResidentialProviderKind::Evomi);
      evomi.state = String::new();
      let built = build_proxy(&evomi, "abc123def9");
      assert_eq!(built.kind, ProxyKind::Socks5);
      assert_eq!(built.port, 1002);
      assert_eq!(built.username.as_deref(), Some("baseuser"));
      assert_eq!(
         built.password.as_deref(),
         Some("basepass_country-us_hardsession-abc123def9")
      );

      evomi.session_ttl_minutes = 1440;
      evomi.port = 1000;
      let built_ttl = build_proxy(&evomi, "abc123def9");
      assert_eq!(built_ttl.kind, ProxyKind::Http);
      assert_eq!(
         built_ttl.password.as_deref(),
         Some("basepass_country-us_session-abc123def9_lifetime-1440")
      );

      evomi.port = 1002;
      evomi.session_ttl_minutes = 0;
      evomi.latency_ms = Some(50);
      let built_lat = build_proxy(&evomi, "abc123def9");
      assert_eq!(built_lat.kind, ProxyKind::Socks5);
      assert_eq!(
         built_lat.password.as_deref(),
         Some("basepass_country-us_latency-50_hardsession-abc123def9")
      );

      evomi.session_ttl_minutes = 1440;
      let built_lat_ttl = build_proxy(&evomi, "abc123def9");
      assert_eq!(
         built_lat_ttl.password.as_deref(),
         Some("basepass_country-us_latency-50_session-abc123def9_lifetime-1440")
      );

      // Turning latency_enabled = false disables _latency- while keeping latency_ms = Some(50).
      evomi.latency_enabled = false;
      let built_lat_off = build_proxy(&evomi, "abc123def9");
      assert_eq!(
         built_lat_off.password.as_deref(),
         Some("basepass_country-us_session-abc123def9_lifetime-1440")
      );
      evomi.latency_enabled = true;

      // Evomi Premium (_mode-quality) never emits _latency- and preserves _mode-quality.
      let mut evomi_prem = provider("evomi_premium", ResidentialProviderKind::Evomi);
      evomi_prem.host = "premium-residential.evomi.com".to_owned();
      evomi_prem.password = "pass_mode-quality".to_owned();
      evomi_prem.state = String::new();
      evomi_prem.latency_ms = Some(50);
      evomi_prem.latency_enabled = false;
      let built_prem = build_proxy(&evomi_prem, "abcd1234ef");
      assert_eq!(built_prem.kind, ProxyKind::Socks5);
      assert_eq!(built_prem.host, "premium-residential.evomi.com");
      assert_eq!(
         built_prem.password.as_deref(),
         Some("pass_mode-quality_country-us_hardsession-abcd1234ef")
      );

      // Evomi docs: _latency-<ms> cannot be combined with _extended-1.
      evomi.password = "basepass_extended-1".to_owned();
      let built_ext = build_proxy(&evomi, "abc123def9");
      assert!(
         !built_ext.password.as_deref().unwrap_or_default().contains("_latency-"),
         "latency must not combine with _extended-1: {:?}",
         built_ext.password
      );
   }

   #[test]
   fn classifies_bad_credentials_and_drained_bandwidth() {
      assert_eq!(
         classify_http_fault(407, ""),
         Some(ProxyFault::BadCredentials)
      );
      assert_eq!(
         classify_http_fault(407, "407 TRAFFIC_EXHAUSTED"),
         Some(ProxyFault::BandwidthDrained)
      );
      assert_eq!(
         classify_http_fault(502, "client_10100 zone has reached usage limit"),
         Some(ProxyFault::BandwidthDrained)
      );
      assert_eq!(
         classify_http_fault(441, "Insufficient Traffic"),
         Some(ProxyFault::BandwidthDrained)
      );
      assert_eq!(classify_http_fault(403, "forbidden"), None);
      assert_eq!(
         classify_transport_fault("proxy authentication required"),
         Some(ProxyFault::BadCredentials)
      );
      assert_eq!(classify_transport_fault("connection reset"), None);
   }

   #[tokio::test]
   async fn assigns_random_provider_and_rebinds_on_kick() {
      let (pool, _store) = rig(MemStore::default());
      let proxy = pool.proxy_for_account(42).expect("a provider is assigned");
      assert_eq!(proxy.kind, ProxyKind::Http);
      let first_provider = pool.provider_for_account(42).unwrap();
      // The binding is sticky: the same proxy comes back for the account.
      let again = pool.proxy_for_account(42).unwrap();
      assert_eq!(proxy.username, again.username);
      assert_eq!(proxy.password, again.password);
      assert_eq!(proxy.port, again.port);

      pool.record_result(42, Duration::from_millis(250), SearchOutcome::Success, None);
      pool.record_result(
         42,
         Duration::from_millis(900),
         SearchOutcome::Suspended,
         None,
      );
      let panel = pool.panel();
      let health = panel
         .providers
         .iter()
         .find(|p| p.id == first_provider)
         .unwrap();
      assert_eq!(health.accounts, 1);
      assert_eq!(health.requests, 2);
      assert_eq!(health.suspensions, 1);
      assert_eq!(health.avg_ms, Some(575));

      // A 407 kicks the provider and rebinds the account to the other one.
      let kicked = pool.note_fault(42, ProxyFault::BadCredentials).unwrap();
      assert_eq!(kicked, first_provider);
      let rebound = pool.provider_for_account(42).unwrap();
      assert_ne!(rebound, first_provider);
      let panel = pool.panel();
      assert_eq!(
         panel
            .providers
            .iter()
            .find(|p| p.id == first_provider)
            .unwrap()
            .status,
         "kicked"
      );

      pool.restore_provider(&first_provider);
      assert_eq!(
         pool
            .panel()
            .providers
            .iter()
            .find(|p| p.id == first_provider)
            .unwrap()
            .status,
         "active"
      );
   }

   #[tokio::test]
   async fn saves_resets_and_restores_settings_and_assignments() {
      let (pool, store) = rig(MemStore::default());
      let _ = pool.proxy_for_account(7);
      // Persist what the lazy assignment queued by writing it directly, as
      // the writer task would.
      let assignment = Assignment {
         account_id:  7,
         provider_id: pool.provider_for_account(7).unwrap(),
         session_id:  "persisted1".to_owned(),
         assigned_at: 5,
      };
      store.save_assignment(&assignment).await.unwrap();

      let mut changed = file();
      changed.providers[0].enabled = false;
      pool.save(changed.clone()).await.unwrap();
      assert!(!pool.settings().providers[0].enabled);

      // A restart restores saved settings and the persisted assignment.
      let restarted = ResidentialProxies::assemble(file(), store.clone() as Arc<dyn Store>);
      restarted.restore().await;
      assert!(!restarted.settings().providers[0].enabled);
      // The persisted binding may name iproyal, but that provider is
      // disabled in the saved settings, so the next search rebinds the
      // account to the active one.
      let _ = restarted.proxy_for_account(7);
      assert_eq!(
         restarted.provider_for_account(7).as_deref(),
         Some("brightdata")
      );

      assert!(restarted.use_file().await.unwrap());
      assert!(restarted.settings().providers[0].enabled);

      store.fail(true);
      assert!(restarted.save(changed).await.is_err());
   }

   #[tokio::test]
   async fn hinted_assignments_keep_matching_signup_provider_and_session() {
      let mut cfg = file();
      let mut evomi = provider("evomi", ResidentialProviderKind::Evomi);
      evomi.state = String::new();
      let mut evomi_prem = provider("evomi-premium", ResidentialProviderKind::Evomi);
      evomi_prem.host = "premium-residential.evomi.com".to_owned();
      evomi_prem.password = "prempass_mode-quality".to_owned();
      evomi_prem.state = String::new();
      cfg.providers.push(evomi);
      cfg.providers.push(evomi_prem);
      let store = Arc::new(MemStore::default());
      let pool = ResidentialProxies::assemble(cfg, store);

      // Pre-assign 101 to iproyal (simulating an account created before evomi was added).
      assert_eq!(pool.provider_for_account(101), None);
      let _ = pool.proxy_for_account(101);

      pool.ensure_assignments_with_hints([
         (101, Some(("evomi", "3e34bd9b9d3a"))),
         (102, Some(("unknown", "abcdef123456"))),
         (103, None),
         (104, Some(("evomi_premium", "abcd1234ef"))),
      ]);

      // maintain_signup_ip = true rebinds 101 back onto evomi + its signup session.
      assert_eq!(pool.provider_for_account(101).as_deref(), Some("evomi"));
      let p101 = pool.proxy_for_account(101).unwrap();
      assert_eq!(p101.kind, ProxyKind::Socks5);
      assert_eq!(
         p101.password.as_deref(),
         Some("basepass_country-us_hardsession-3e34bd9b9d3a")
      );
      assert!(pool.provider_for_account(102).is_some());
      assert!(pool.provider_for_account(103).is_some());

      // evomi_premium hint binds specifically to evomi-premium, not Core evomi.
      assert_eq!(pool.provider_for_account(104).as_deref(), Some("evomi-premium"));
      let p104 = pool.proxy_for_account(104).unwrap();
      assert_eq!(p104.host, "premium-residential.evomi.com");
      assert_eq!(
         p104.password.as_deref(),
         Some("prempass_mode-quality_country-us_hardsession-abcd1234ef")
      );
   }

   #[tokio::test]
   async fn attach_uses_residential_even_when_search_routing_is_off() {
      let (pool, _store) = rig(MemStore::default());
      // With residential search routing on, both search and attach get an exit.
      assert!(pool.proxy_for_account(5).is_some());
      assert!(pool.attach_proxy_for_account(5).is_some());

      // Turn the search-only residential toggle off.
      let mut off = pool.settings();
      off.enabled = false;
      pool.save(off).await.unwrap();

      // Search no longer routes through residential...
      assert!(pool.proxy_for_account(9).is_none());
      // ...but attaching a Grok account still does.
      assert!(pool.attach_proxy_for_account(9).is_some());

      // Disable every provider too: now there is no residential exit at all,
      // so attaching falls back to the caller's ordinary exit.
      let mut none = pool.settings();
      for provider in &mut none.providers {
         provider.enabled = false;
      }
      pool.save(none).await.unwrap();
      assert!(pool.attach_proxy_for_account(11).is_none());
   }

   #[test]
   fn validates_provider_editor_payloads() {
      let current = file();
      let valid = ProvidersInput {
         enabled:              true,
         maintain_signup_ip:   true,
         taper_after_searches: None,
         providers:            vec![ProviderInput {
            id:                  "iproyal".to_owned(),
            name:                "IPRoyal".to_owned(),
            kind:                "iproyal".to_owned(),
            enabled:             true,
            host:                "geo.iproyal.com".to_owned(),
            port:                12_321.0,
            sticky_port_max:     None,
            username:            "user".to_owned(),
            password:            String::new(),
            country:             "us".to_owned(),
            state:               "newyork".to_owned(),
            city:                String::new(),
            session_ttl_minutes: 0.0,
            latency_ms:          None,
            latency_enabled:     None,
         }],
      }
      .validate(&current)
      .unwrap();
      // Blank password keeps the stored one, and omitted taper keeps current (100).
      assert_eq!(valid.providers[0].password, "basepass");
      assert_eq!(valid.providers[0].country, "US");
      assert_eq!(valid.taper_after_searches, 100);

      let evomi_valid = ProvidersInput {
         enabled:              true,
         maintain_signup_ip:   true,
         taper_after_searches: Some(0.0),
         providers:            vec![ProviderInput {
            id:                  "evomi".to_owned(),
            name:                "Evomi".to_owned(),
            kind:                "evomi".to_owned(),
            enabled:             true,
            host:                "rp.evomi.com".to_owned(),
            port:                1002.0,
            sticky_port_max:     None,
            username:            "user".to_owned(),
            password:            "pass".to_owned(),
            country:             "US".to_owned(),
            state:               String::new(),
            city:                String::new(),
            session_ttl_minutes: 0.0,
            latency_ms:          Some(50.0),
            latency_enabled:     Some(true),
         }],
      }
      .validate(&current)
      .unwrap();
      assert_eq!(evomi_valid.taper_after_searches, 0);
      assert_eq!(evomi_valid.providers[0].latency_ms, Some(50));
      assert!(evomi_valid.providers[0].latency_enabled);

      // Disabling latency_enabled preserves latency_ms without failing validation.
      let evomi_lat_off = ProvidersInput {
         enabled:              true,
         maintain_signup_ip:   true,
         taper_after_searches: Some(250.0),
         providers:            vec![ProviderInput {
            id:                  "evomi".to_owned(),
            name:                "Evomi".to_owned(),
            kind:                "evomi".to_owned(),
            enabled:             true,
            host:                "rp.evomi.com".to_owned(),
            port:                1002.0,
            sticky_port_max:     None,
            username:            "user".to_owned(),
            password:            "pass".to_owned(),
            country:             "US".to_owned(),
            state:               String::new(),
            city:                String::new(),
            session_ttl_minutes: 0.0,
            latency_ms:          Some(50.0),
            latency_enabled:     Some(false),
         }],
      }
      .validate(&current)
      .unwrap();
      assert_eq!(evomi_lat_off.taper_after_searches, 250);
      assert_eq!(evomi_lat_off.providers[0].latency_ms, Some(50));
      assert!(!evomi_lat_off.providers[0].latency_enabled);

      let taper_bad = ProvidersInput {
         enabled:              true,
         maintain_signup_ip:   true,
         taper_after_searches: Some(-1.0),
         providers:            Vec::new(),
      };
      assert!(taper_bad.validate(&current).is_err());

      let evomi_ext_bad = ProvidersInput {
         enabled:              true,
         maintain_signup_ip:   true,
         taper_after_searches: None,
         providers:            vec![ProviderInput {
            id:                  "evomi".to_owned(),
            name:                "Evomi".to_owned(),
            kind:                "evomi".to_owned(),
            enabled:             true,
            host:                "rp.evomi.com".to_owned(),
            port:                1002.0,
            sticky_port_max:     None,
            username:            "user".to_owned(),
            password:            "pass_extended-1".to_owned(),
            country:             "US".to_owned(),
            state:               String::new(),
            city:                String::new(),
            session_ttl_minutes: 0.0,
            latency_ms:          Some(50.0),
            latency_enabled:     Some(true),
         }],
      };
      assert!(evomi_ext_bad.validate(&current).is_err());

      let bad = ProvidersInput {
         enabled:              true,
         maintain_signup_ip:   true,
         taper_after_searches: None,
         providers:            vec![ProviderInput {
            id:                  "Bad Id".to_owned(),
            name:                String::new(),
            kind:                "iproyal".to_owned(),
            enabled:             true,
            host:                "geo.iproyal.com".to_owned(),
            port:                12_321.0,
            sticky_port_max:     None,
            username:            "user".to_owned(),
            password:            "pass".to_owned(),
            country:             "US".to_owned(),
            state:               String::new(),
            city:                String::new(),
            session_ttl_minutes: 0.0,
            latency_ms:          None,
            latency_enabled:     None,
         }],
      };
      assert!(bad.validate(&current).is_err());
   }

   #[test]
   fn release_accounts_unbinds_tapered_accounts_from_panel() {
      let (pool, _store) = rig(MemStore::default());
      assert!(pool.proxy_for_account(1).is_some());
      assert!(pool.proxy_for_account(2).is_some());
      assert_eq!(pool.panel().assigned_accounts, 2);

      pool.release_accounts([1]);
      assert_eq!(pool.provider_for_account(1), None);
      assert!(pool.provider_for_account(2).is_some());
      assert_eq!(pool.panel().assigned_accounts, 1);
   }
}
