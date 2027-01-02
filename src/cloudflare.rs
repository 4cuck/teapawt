//! Live management of Cloudflare edge anti-scraping Turnstile (Managed
//! Challenge) and the `$teapot_pass_ips` IP list across Teapot's zones.
//!
//! Turning the switch on or off on `/admin/stats/antiddos` updates the
//! `http_request_firewall_custom` WAF rule (`ref = "teapot_anti_scrape_turnstile"`)
//! across every configured zone in parallel without restarting the server.
//! Search Pass holders (session cookie, `tpk_` API key, or whitelisted IP in
//! `$teapot_pass_ips`) bypass the edge challenge completely.

use std::{
   collections::BTreeSet,
   net::IpAddr,
   sync::{
      Arc,
      PoisonError,
      RwLock,
   },
   time::Duration,
};

use serde::{
   Deserialize,
   Serialize,
};
use serde_json::{
   Value,
   json,
};
use time::OffsetDateTime;
use tokio::sync::Mutex;

use crate::config::CloudflareConfig;

const API_BASE: &str = "https://api.cloudflare.com/client/v4";
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Stable `ref` identifier for the Cloudflare Custom WAF rule managed here.
pub const RULE_REF: &str = "teapot_anti_scrape_turnstile";
/// Human-readable description shown in the Cloudflare dashboard.
pub const RULE_DESCRIPTION: &str = "teapot: anti-scraping Cloudflare Turnstile (Managed Challenge)";
/// Account-level IP list referenced by `$teapot_pass_ips` in [`RULE_EXPRESSION`].
pub const PASS_IP_LIST_NAME: &str = "teapot_pass_ips";

/// WAF custom rule expression applied to every Teapot zone.
///
/// Exempts:
/// - `checkout.*` payment subdomain
/// - Search Pass browser sessions (`paid_search_pass=` cookie), API keys
///   (`Authorization`/`X-Api-Key` containing `tpk_`, or `?key=tpk_` on RSS),
///   and whitelisted Search Pass IPs (`$teapot_pass_ips`). Forged cookies or
///   keys that slip past edge are caught by the origin guard in `anti_ddos.rs`.
/// - JSON API & WebSocket (`/api`, `/api/*`, excluding `/api/v1/*` and `*/rss`),
///   which enforce Search Pass keys themselves and return structured JSON errors.
/// - Account/payment/admin/import/challenge routes and static assets plus `/`,
///   `/about`, `/contact`, `/robots.txt`, `/sitemap.xml`, `/llms.txt`, etc.
pub const RULE_EXPRESSION: &str = concat!(
   r#"not starts_with(http.host, "checkout.") "#,
   r#"and not http.cookie contains "paid_search_pass=" "#,
   r#"and not any(http.request.headers["authorization"][*] contains "tpk_") "#,
   r#"and not any(http.request.headers["x-api-key"][*] contains "tpk_") "#,
   r#"and not http.request.uri.query contains "key=tpk_" "#,
   r#"and not ip.src in $teapot_pass_ips "#,
   r#"and not http.request.uri.path eq "/api" "#,
   r#"and not (starts_with(http.request.uri.path, "/api/") "#,
   r#"and not starts_with(http.request.uri.path, "/api/v1/") "#,
   r#"and not ends_with(http.request.uri.path, "/rss")) "#,
   r#"and not (http.request.uri.path eq "/search-pass" or starts_with(http.request.uri.path, "/search-pass/")) "#,
   r#"and not (http.request.uri.path eq "/accounts" or starts_with(http.request.uri.path, "/accounts/")) "#,
   r#"and not (http.request.uri.path eq "/donate" or starts_with(http.request.uri.path, "/donate/")) "#,
   r#"and not (http.request.uri.path eq "/admin" or starts_with(http.request.uri.path, "/admin/")) "#,
   r#"and not (http.request.uri.path eq "/import" or starts_with(http.request.uri.path, "/import/")) "#,
   r#"and not starts_with(http.request.uri.path, "/.") "#,
   r#"and not http.request.uri.path in {"/" "/about" "/contact" "/pool-counts" "/robots.txt" "/sitemap.xml" "/logo.svg" "/logo.png" "/favicon.ico" "/apple-touch-icon.png" "/site.webmanifest" "/opensearch.xml" "/llms.txt" "/auth.md" "/openapi.json"} "#,
   r#"and not (starts_with(http.request.uri.path, "/css/") or starts_with(http.request.uri.path, "/js/") or starts_with(http.request.uri.path, "/fonts/") or starts_with(http.request.uri.path, "/public/") or starts_with(http.request.uri.path, "/favicon") or starts_with(http.request.uri.path, "/android-chrome-") or starts_with(http.request.uri.path, "/sitemap"))"#
);

/// Snapshot of Cloudflare edge synchronization shown on `/admin/stats/antiddos`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct EdgeStatus {
   pub configured:      bool,
   pub enabled:         bool,
   pub zones_total:     usize,
   pub zones_synced:    usize,
   pub synced_at:       Option<i64>,
   pub last_error:      Option<String>,
   pub pass_ips_synced: usize,
}

#[derive(Clone)]
pub struct CloudflareEdge {
   config:  Arc<CloudflareConfig>,
   client:  reqwest::Client,
   status:  Arc<RwLock<EdgeStatus>>,
   list_id: Arc<Mutex<Option<String>>>,
}

#[derive(Deserialize)]
struct CfEnvelope {
   #[serde(default)]
   success: bool,
   #[serde(default)]
   errors:  Vec<CfError>,
   #[serde(default)]
   result:  Value,
}

#[derive(Deserialize)]
struct CfError {
   #[serde(default)]
   code:    i64,
   #[serde(default)]
   message: String,
}

impl CloudflareEdge {
   #[must_use]
   pub fn new(config: CloudflareConfig, initial_enabled: bool) -> Self {
      let configured = config.configured();
      let zones_total = config.zones.len();
      let initial_list_id = (!config.pass_ip_list_id.trim().is_empty())
         .then(|| config.pass_ip_list_id.trim().to_owned());
      let client = reqwest::Client::builder()
         .timeout(HTTP_TIMEOUT)
         .user_agent("teapawt-cf-edge/1")
         .build()
         .unwrap_or_else(|_| reqwest::Client::new());
      Self {
         config:  Arc::new(config),
         client,
         status:  Arc::new(RwLock::new(EdgeStatus {
            configured,
            enabled: initial_enabled,
            zones_total,
            zones_synced: if configured { zones_total } else { 0 },
            synced_at: None,
            last_error: None,
            pass_ips_synced: 0,
         })),
         list_id: Arc::new(Mutex::new(initial_list_id)),
      }
   }

   #[must_use]
   pub fn disabled() -> Self {
      Self::new(CloudflareConfig::default(), false)
   }

   #[must_use]
   pub fn configured(&self) -> bool {
      self.config.configured()
   }

   #[must_use]
   pub fn status(&self) -> EdgeStatus {
      self
         .status
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .clone()
   }

   fn auth_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
      req.header("X-Auth-Email", self.config.email.trim())
         .header("X-Auth-Key", self.config.api_key.trim())
   }

   async fn cf_json(&self, req: reqwest::RequestBuilder) -> Result<Value, String> {
      let response = self
         .auth_headers(req)
         .send()
         .await
         .map_err(|err| format!("Cloudflare request failed: {err}"))?;
      let status = response.status();
      let text = response
         .text()
         .await
         .map_err(|err| format!("Cloudflare response unreadable: {err}"))?;
      let parsed: CfEnvelope = serde_json::from_str(&text)
         .map_err(|err| format!("Cloudflare HTTP {status} non-JSON response: {err}"))?;
      if !status.is_success() || !parsed.success {
         let detail = parsed
            .errors
            .iter()
            .map(|item| format!("{} ({})", item.message, item.code))
            .collect::<Vec<_>>()
            .join("; ");
         let detail = if detail.is_empty() {
            format!("HTTP {status}")
         } else {
            detail
         };
         return Err(detail);
      }
      Ok(parsed.result)
   }

   async fn update_zone_rule(&self, zone_id: &str, enabled: bool) -> Result<(), String> {
      let url = format!(
         "{API_BASE}/zones/{zone_id}/rulesets/phases/http_request_firewall_custom/entrypoint"
      );
      let existing_rules = match self.cf_json(self.client.get(&url)).await {
         Ok(result) => {
            result
               .get("rules")
               .and_then(Value::as_array)
               .cloned()
               .unwrap_or_default()
         },
         Err(err) if err.contains("10003") || err.contains("404") || err.contains("not found") => {
            Vec::new()
         },
         Err(err) => return Err(format!("zone {zone_id} read failed: {err}")),
      };

      let mut new_rules = Vec::with_capacity(existing_rules.len() + 1);
      let mut replaced = false;
      let managed_rule = json!({
         "ref": RULE_REF,
         "description": RULE_DESCRIPTION,
         "expression": RULE_EXPRESSION,
         "action": "managed_challenge",
         "enabled": enabled,
      });

      for rule in existing_rules {
         let is_ours = rule.get("ref").and_then(Value::as_str) == Some(RULE_REF);
         if is_ours {
            if !replaced {
               new_rules.push(managed_rule.clone());
               replaced = true;
            }
         } else {
            new_rules.push(clean_existing_rule(rule));
         }
      }
      if !replaced {
         new_rules.push(managed_rule);
      }

      self
         .cf_json(self.client.put(&url).json(&json!({ "rules": new_rules })))
         .await
         .map_err(|err| format!("zone {zone_id} update failed: {err}"))?;
      Ok(())
   }

   /// Enable or disable the Cloudflare Edge Turnstile (Managed Challenge) rule
   /// across every configured Teapot zone in parallel.
   pub async fn set_turnstile_enabled(&self, enabled: bool) -> Result<usize, String> {
      if !self.configured() {
         return Err(
            "Cloudflare credentials are not configured under [cloudflare] in teapot.toml."
               .to_owned(),
         );
      }
      let zones = self.config.zones.clone();
      let total = zones.len();
      let mut set = tokio::task::JoinSet::new();
      for zone_id in zones {
         let edge = self.clone();
         set.spawn(async move { edge.update_zone_rule(&zone_id, enabled).await });
      }
      let mut synced = 0usize;
      let mut errors = Vec::new();
      while let Some(joined) = set.join_next().await {
         match joined {
            Ok(Ok(())) => synced += 1,
            Ok(Err(err)) => errors.push(err),
            Err(err) => errors.push(format!("zone task panicked: {err}")),
         }
      }
      let now = OffsetDateTime::now_utc().unix_timestamp();
      let error_text = (!errors.is_empty()).then(|| errors.join("; "));
      {
         let mut guard = self.status.write().unwrap_or_else(PoisonError::into_inner);
         guard.configured = true;
         guard.zones_total = total;
         guard.zones_synced = synced;
         guard.synced_at = Some(now);
         guard.last_error.clone_from(&error_text);
         if error_text.is_none() {
            guard.enabled = enabled;
         }
      }
      if let Some(err) = error_text {
         tracing::warn!(
            enabled,
            synced,
            total,
            error = %err,
            "Cloudflare Edge Turnstile sync completed with errors"
         );
         return Err(format!("Synced {synced}/{total} Cloudflare zones: {err}"));
      }
      tracing::info!(
         enabled,
         synced,
         total,
         "Cloudflare Edge Turnstile updated across all zones"
      );
      Ok(synced)
   }

   async fn resolve_pass_ip_list_id(&self) -> Result<String, String> {
      if self.config.account_id.trim().is_empty() {
         return Err("cloudflare.accountId is not configured.".to_owned());
      }
      {
         let guard = self.list_id.lock().await;
         if let Some(id) = guard.as_ref() {
            return Ok(id.clone());
         }
      }
      let account = self.config.account_id.trim();
      let url = format!("{API_BASE}/accounts/{account}/rules/lists");
      let lists = self.cf_json(self.client.get(&url)).await?;
      if let Some(arr) = lists.as_array() {
         for item in arr {
            if item.get("name").and_then(Value::as_str) == Some(PASS_IP_LIST_NAME)
               && let Some(id) = item.get("id").and_then(Value::as_str)
            {
               let id = id.to_owned();
               *self.list_id.lock().await = Some(id.clone());
               return Ok(id);
            }
         }
      }
      let created = self
         .cf_json(self.client.post(&url).json(&json!({
            "name": PASS_IP_LIST_NAME,
            "kind": "ip",
            "description": "Active Teapot Search Pass whitelisted IPs (exempt from CF Turnstile)"
         })))
         .await?;
      let id = created
         .get("id")
         .and_then(Value::as_str)
         .ok_or_else(|| "Cloudflare list creation returned no id.".to_owned())?
         .to_owned();
      *self.list_id.lock().await = Some(id.clone());
      Ok(id)
   }

   /// Replace the contents of `$teapot_pass_ips` in Cloudflare with the active
   /// Search Pass whitelisted IPs so they bypass Cloudflare Edge Turnstile.
   pub async fn sync_pass_ips(&self, raw_keys: &[String]) -> Result<usize, String> {
      if !self.configured() || self.config.account_id.trim().is_empty() {
         return Ok(0);
      }
      let list_id = self.resolve_pass_ip_list_id().await?;
      let items: Vec<Value> = normalize_ip_list(raw_keys)
         .into_iter()
         .map(|ip| json!({ "ip": ip, "comment": "teapot search pass" }))
         .collect();
      let count = items.len();
      let account = self.config.account_id.trim();
      let url = format!("{API_BASE}/accounts/{account}/rules/lists/{list_id}/items");
      self
         .cf_json(self.client.put(&url).json(&items))
         .await
         .map_err(|err| format!("Cloudflare pass IP list sync failed: {err}"))?;
      {
         let mut guard = self.status.write().unwrap_or_else(PoisonError::into_inner);
         guard.pass_ips_synced = count;
         guard.synced_at = Some(OffsetDateTime::now_utc().unix_timestamp());
      }
      tracing::info!(
         count,
         list = PASS_IP_LIST_NAME,
         "Synced active Search Pass IPs to Cloudflare edge"
      );
      Ok(count)
   }
}

/// Strip read-only fields Cloudflare rejects on `PUT` while keeping every
/// operator-configured field intact.
fn clean_existing_rule(rule: Value) -> Value {
   let Some(obj) = rule.as_object() else {
      return rule;
   };
   let mut kept = serde_json::Map::new();
   for key in [
      "action",
      "action_parameters",
      "description",
      "enabled",
      "expression",
      "logging",
      "ratelimit",
      "ref",
   ] {
      if let Some(val) = obj.get(key) {
         kept.insert(key.to_owned(), val.clone());
      }
   }
   Value::Object(kept)
}

/// Normalize Teapot `pass_ips.client_key` values to entries Cloudflare IP lists
/// accept (IPv4 address or CIDR; IPv6 `/64` CIDR).
#[must_use]
pub fn normalize_ip_list(raw_keys: &[String]) -> Vec<String> {
   let mut out = BTreeSet::new();
   for raw in raw_keys {
      let trimmed = raw.trim();
      if trimmed.is_empty() {
         continue;
      }
      if let Some(formatted) = normalize_entry(trimmed) {
         out.insert(formatted);
      }
   }
   out.into_iter().collect()
}

fn normalize_entry(entry: &str) -> Option<String> {
   if let Some((addr_part, prefix_part)) = entry.split_once('/') {
      let ip: IpAddr = addr_part.parse().ok()?;
      let prefix: u8 = prefix_part.parse().ok()?;
      return match ip {
         IpAddr::V4(v4) if (8..=32).contains(&prefix) => {
            if prefix == 32 {
               Some(v4.to_string())
            } else {
               let mask = !0u32 << (32 - prefix);
               let net = std::net::Ipv4Addr::from(u32::from(v4) & mask);
               Some(format!("{net}/{prefix}"))
            }
         },
         IpAddr::V6(v6) if prefix <= 64 && prefix >= 12 => {
            let mask = !0u128 << (128 - prefix);
            let net = std::net::Ipv6Addr::from(u128::from(v6) & mask);
            Some(format!("{net}/{prefix}"))
         },
         IpAddr::V6(v6) => {
            // Cloudflare IP lists only support IPv6 up to /64.
            let segs = v6.segments();
            let net = std::net::Ipv6Addr::new(segs[0], segs[1], segs[2], segs[3], 0, 0, 0, 0);
            Some(format!("{net}/64"))
         },
         IpAddr::V4(_) => None,
      };
   }
   match entry.parse::<IpAddr>().ok()? {
      IpAddr::V4(v4) => Some(v4.to_string()),
      IpAddr::V6(v6) => {
         let segs = v6.segments();
         let net = std::net::Ipv6Addr::new(segs[0], segs[1], segs[2], segs[3], 0, 0, 0, 0);
         Some(format!("{net}/64"))
      },
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn normalize_ip_list_handles_ipv4_ipv6_and_dedupes() {
      let input = vec![
         "1.2.3.4".to_owned(),
         "1.2.3.4/32".to_owned(),
         "2001:db8:abcd:1234::1".to_owned(),
         "2001:db8:abcd:1234:ffff::9".to_owned(),
         "not-an-ip".to_owned(),
      ];
      let got = normalize_ip_list(&input);
      assert_eq!(got, vec!["1.2.3.4", "2001:db8:abcd:1234::/64"]);
   }

   #[test]
   fn rule_expression_exempts_pass_keys_cookies_and_ip_list() {
      assert!(RULE_EXPRESSION.contains("paid_search_pass="));
      assert!(RULE_EXPRESSION.contains("tpk_"));
      assert!(RULE_EXPRESSION.contains("$teapot_pass_ips"));
      assert!(RULE_EXPRESSION.contains("/search-pass"));
      assert!(RULE_EXPRESSION.contains("/admin"));
   }
}
