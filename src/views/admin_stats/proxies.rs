//! The Residential proxies page, `/admin/stats/proxies`: per-provider
//! health, response times, and account suspension rates for the search-only
//! residential proxy pool, plus the provider editor.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::residential_proxies::{
   Panel,
   ProviderHealth,
};

const KINDS: [(&str, &str); 7] = [
   ("proxyrack", "Proxyrack"),
   ("iproyal", "IPRoyal"),
   ("iproyal_reseller", "IPRoyal Reseller"),
   ("brightdata", "Bright Data"),
   ("goproxy", "GoProxy"),
   ("dataimpulse", "DataImpulse"),
   ("evomi", "Evomi"),
];

const PROXY_COUNTRIES: &[(&str, &str)] = &[
   ("US", "United States (US)"),
   ("CA", "Canada (CA)"),
   ("GB", "United Kingdom (GB)"),
   ("DE", "Germany (DE)"),
   ("FR", "France (FR)"),
   ("NL", "Netherlands (NL)"),
   ("AU", "Australia (AU)"),
   ("JP", "Japan (JP)"),
   ("SG", "Singapore (SG)"),
   ("BR", "Brazil (BR)"),
   ("MX", "Mexico (MX)"),
   ("PL", "Poland (PL)"),
   ("ES", "Spain (ES)"),
   ("IT", "Italy (IT)"),
   ("SE", "Sweden (SE)"),
   ("FI", "Finland (FI)"),
   ("CH", "Switzerland (CH)"),
   ("IE", "Ireland (IE)"),
   ("NO", "Norway (NO)"),
   ("DK", "Denmark (DK)"),
   ("AT", "Austria (AT)"),
   ("BE", "Belgium (BE)"),
   ("IN", "India (IN)"),
   ("HK", "Hong Kong (HK)"),
   ("KR", "South Korea (KR)"),
   ("UA", "Ukraine (UA)"),
];

/// The Residential proxies page.
pub(crate) fn proxies(theme: &str, panel: &Panel) -> Markup {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   frame(theme, "Residential proxies", "proxies", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / Residential proxies" }
         h1 { "Residential proxies (search only)" }
         p { "Search accounts leave through a randomly assigned residential provider on a max-lifetime sticky US session. View accounts, media, and scripts stay on the SOCKS5 pool. A provider that answers with bad credentials or a drained bandwidth quota is kicked out of rotation and its accounts are rebound to another provider." }
      }
      (content(panel, now))
   })
}

fn ms(value: Option<u64>) -> String {
   value.map_or_else(|| "—".to_owned(), |value| format!("{value} ms"))
}

fn percent(value: Option<f64>) -> String {
   value.map_or_else(|| "—".to_owned(), |value| format!("{:.1}%", value * 100.0))
}

fn per_100(value: Option<f64>) -> String {
   value.map_or_else(|| "—".to_owned(), |value| format!("{value:.2}"))
}

fn at(value: Option<i64>) -> Markup {
   match value {
      Some(value) => minute_label(value),
      None => html! { "—" },
   }
}

fn status_badge(status: &str) -> &'static str {
   match status {
      "active" => "admin-badge admin-badge--ok",
      "kicked" => "admin-badge admin-badge--bad",
      "unconfigured" => "admin-badge admin-badge--warn",
      _ => "admin-badge admin-badge--neutral",
   }
}

fn content(panel: &Panel, now: i64) -> Markup {
   html! {
      div id="stats-proxies" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               @if panel.enabled {
                  span class="admin-badge admin-badge--ok" { "Residential proxies on" }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "Residential proxies off" }
               }
               @if panel.enabled && panel.maintain_signup_ip {
                  span class="admin-badge admin-badge--ok" { "Keep signup IP on" }
               }
               @if panel.enabled && panel.taper_after_searches > 0 {
                  span class="admin-badge admin-badge--neutral" {
                     "Taper off after " (panel.taper_after_searches) " searches"
                  }
               } @else if panel.enabled {
                  span class="admin-badge admin-badge--neutral" { "Taper off: disabled" }
               }
               span class="admin-badge admin-badge--neutral" {
                  (panel.active_providers) " active provider(s)"
               }
               span class="admin-badge admin-badge--neutral" {
                  (panel.assigned_accounts) " account(s) assigned"
               }
               @if panel.tapered_accounts > 0 {
                  span class="admin-badge admin-badge--neutral" {
                     (panel.tapered_accounts) " tapered (SOCKS5)"
                  }
               }
               @if panel.total_suspensions > 0 {
                  span class="admin-badge admin-badge--warn" {
                     (panel.total_suspensions) " suspension(s) total"
                  }
               }
            }
            div class="admin-stats-toolbar-meta" {
               p class="admin-stats-updated" {
                  span id="stats-updated" { (minute_label(now)) }
               }
               span class="admin-stats-refresh-badge" title="Auto-refreshes every 30 seconds" {
                  span class="admin-stats-live-dot" {}
                  span { "Auto " }
                  span id="stats-countdown" { "30s" }
               }
            }
         }
         p id="proxies-status" class="admin-notice" role="status" hidden {}
         @if let Some(error) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The settings saved here could not be read (" (error) "), so the site is running on the configuration file's. Reload this page to try again. Saving now replaces what was saved before."
            }
         }
         (summary_card(panel))
         (health_table(panel))
         (settings_form(panel))
      }
   }
}

fn summary_card(panel: &Panel) -> Markup {
   html! {
      div class="admin-gate-card" {
         dl class="admin-gate-facts" {
            div {
               dt { "Search routing" }
               dd {
                  @if panel.enabled {
                     @if panel.maintain_signup_ip {
                        "Accounts keep their creation IP & sticky session (when matching), else a random active residential provider; everything else uses SOCKS5"
                     } @else {
                        "Search accounts use a randomly assigned residential provider; everything else uses SOCKS5"
                     }
                  } @else {
                     "Off — search uses the SOCKS5 pool"
                  }
               }
            }
            div {
               dt { "Active providers" }
               dd { (panel.active_providers) " of " (panel.providers.len()) }
            }
            div {
               dt { "Accounts assigned" }
               dd { (panel.assigned_accounts) }
            }
            div {
               dt { "Taper off to SOCKS5" }
               dd {
                  @if panel.taper_after_searches > 0 {
                     "After " (panel.taper_after_searches) " searches (" (panel.tapered_accounts) " tapered)"
                  } @else {
                     "Off — keep on residential"
                  }
               }
            }
            div {
               dt { "Searches via residential" }
               dd { (panel.total_requests) }
            }
            div {
               dt { "Account suspensions" }
               dd { (panel.total_suspensions) }
            }
            div {
               dt { "Settings from" }
               dd {
                  @if let Some(saved_at) = panel.saved_at {
                     "Saved here, " (minute_label(saved_at))
                  } @else {
                     "Configuration file"
                  }
               }
            }
         }
      }
   }
}

fn health_table(panel: &Panel) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "Provider health & response times" }
         p class="admin-hint" {
            "Response times are measured on real SearchTimeline calls through each provider. Suspensions count X account suspensions seen on searches through that provider; the rate is suspensions per 100 searches. A provider is kicked automatically on bad credentials (407) or a drained bandwidth/traffic quota, and its accounts move to another provider with a fresh max-lifetime session."
         }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th { "Provider" }
                     th { "Status" }
                     th { "Accounts" }
                     th { "Searches" }
                     th { "Success" }
                     th { "Avg" }
                     th { "p95" }
                     th { "Last" }
                     th { "Suspensions" }
                     th { "Per 100" }
                     th { "Last seen" }
                     th { "Action" }
                  }
               }
               tbody {
                  @for provider in &panel.providers {
                     tr {
                        td {
                           strong { (provider.name) }
                           br;
                           span class="admin-hint" {
                              (provider.kind_label) " · " (provider.host) ":" (provider.port)
                              @if let Some(latency_ms) = provider.latency_ms {
                                 @if provider.latency_enabled {
                                    " · latency ≤" (latency_ms) "ms"
                                 } @else {
                                    " · latency " (latency_ms) "ms (off)"
                                 }
                              }
                           }
                           @if provider.kicked {
                              br;
                              span class="admin-hint" {
                                 "Kicked " (at(provider.kicked_at)) ": " (provider.kick_reason)
                              }
                           } @else if let Some(error) = &provider.last_error {
                              br;
                              span class="admin-hint" { "Last error: " (error) }
                           }
                        }
                        td { span class=(status_badge(&provider.status)) { (provider.status) } }
                        td { (provider.accounts) }
                        td { (provider.requests) }
                        td { (percent(provider.success_rate)) }
                        td { (ms(provider.avg_ms)) }
                        td { (ms(provider.p95_ms)) }
                        td { (ms(provider.last_latency_ms)) }
                        td { (provider.suspensions) }
                        td { (per_100(provider.suspensions_per_100_searches)) }
                        td { (at(provider.last_ok_at.or(provider.last_fail_at))) }
                        td {
                           @if provider.kicked {
                              button class="admin-btn" type="button" data-provider-restore=(provider.id) {
                                 "Restore"
                              }
                           } @else {
                              button class="admin-btn" type="button" data-provider-kick=(provider.id) {
                                 "Kick out"
                              }
                           }
                        }
                     }
                  }
                  @if panel.providers.is_empty() {
                     tr {
                        td colspan="12" {
                           "No providers configured. Add one in the provider editor below; search keeps the SOCKS5 pool until then."
                        }
                     }
                  }
               }
            }
         }
      }
   }
}

fn text_field(field: &str, label: &str, value: &str, hint: &str) -> Markup {
   html! {
      label class="autobuy-field" {
         span class="autobuy-label" { (label) }
         input type="text" data-field=(field) value=(value) autocomplete="off" spellcheck="false";
         span class="autobuy-hint" { (hint) }
      }
   }
}

fn number_field(field: &str, label: &str, value: &str, hint: &str) -> Markup {
   html! {
      label class="autobuy-field" {
         span class="autobuy-label" { (label) }
         input type="number" data-field=(field) value=(value) step="1" inputmode="numeric";
         span class="autobuy-hint" { (hint) }
      }
   }
}

fn provider_row(provider: &ProviderHealth) -> Markup {
   html! {
      fieldset class="provider-row" data-provider-row {
         legend { (provider.name) " (" (provider.id) ")" }
         div class="autobuy-grid" {
            (text_field("id", "Provider id", &provider.id, "Lowercase slug, e.g. iproyal."))
            (text_field("name", "Display name", &provider.name, "Shown in this table."))
            label class="autobuy-field" {
               span class="autobuy-label" { "Provider kind" }
               select data-field="kind" {
                  @for (value, label) in KINDS {
                     option value=(value) selected[provider.kind == value] { (label) }
                  }
               }
               span class="autobuy-hint" { "Selects the sticky-session syntax. " (provider.retention) }
            }
            label class="autobuy-check" {
               input type="checkbox" data-field="enabled" checked[provider.enabled];
               span { strong { "Provider enabled" } " — disabled providers take no new accounts." }
            }
            (text_field("host", "Host", &provider.host, "Hostname only, no scheme."))
            (number_field("port", "Port", &provider.port.to_string(), "Gateway port."))
            (number_field(
               "sticky_port_max",
               "Sticky port max (DataImpulse)",
               &provider.sticky_port_max.map_or(String::new(), |port| port.to_string()),
               "Top of the sticky port range; blank for other kinds.",
            ))
            (text_field("username", "Username / login", &provider.username, "Base username before session parameters are appended."))
            label class="autobuy-field" {
               span class="autobuy-label" { "Password / API key" }
               input
                  type="password"
                  data-field="password"
                  value=""
                  placeholder=[provider.has_password.then_some("Stored — leave blank to keep")]
                  autocomplete="new-password";
               span class="autobuy-hint" { "Never shown. Leave blank to keep the stored password." }
            }
            label class="autobuy-field" {
               span class="autobuy-label" { "Target country" }
               @let cur_cc = provider.country.trim().to_ascii_uppercase();
               select data-field="country" {
                  @for (code, label) in PROXY_COUNTRIES {
                     option value=(code) selected[cur_cc == *code || (cur_cc.is_empty() && *code == "US")] {
                        (label)
                     }
                  }
                  @if !cur_cc.is_empty() && !PROXY_COUNTRIES.iter().any(|(c, _)| *c == cur_cc) {
                     option value=(cur_cc) selected { (cur_cc) }
                  }
               }
               span class="autobuy-hint" { "Target exit country for this residential provider (e.g. US, CA, GB). Leave state/city blank when switching away from US." }
            }
            (text_field("state", "State / region", &provider.state, "e.g. newyork (US only)."))
            (text_field("city", "City", &provider.city, "Used when no state is set, e.g. NewYork."))
            (number_field(
               "session_ttl_minutes",
               "Session TTL minutes (0 = provider max)",
               &provider.session_ttl_minutes.to_string(),
               "Sessions are generated at the provider maximum unless shortened here.",
            ))
            (number_field(
               "latency_ms",
               "Max latency ms (Evomi Core)",
               &provider.latency_ms.map_or(String::new(), |ms| ms.to_string()),
               "Evomi Core Residential _latency-<ms> threshold (e.g. 50). Ignored when the checkbox below is off; cannot combine with _extended-1 or Premium (_mode-quality).",
            ))
            label class="autobuy-check" {
               input type="checkbox" data-field="latency_enabled" checked[provider.latency_enabled];
               span { strong { "Enable _latency- filter" } " — uncheck to turn off _latency- without erasing the ms value." }
            }
         }
         div class="autobuy-actions" {
            button class="admin-btn" type="button" data-provider-remove { "Remove provider" }
         }
      }
   }
}

fn blank_row() -> ProviderHealth {
   ProviderHealth {
      id:                           String::new(),
      name:                         String::new(),
      kind:                         "iproyal".to_owned(),
      kind_label:                   "IPRoyal".to_owned(),
      enabled:                      true,
      host:                         String::new(),
      port:                         12_321,
      sticky_port_max:              None,
      username:                     String::new(),
      has_password:                 false,
      country:                      "US".to_owned(),
      state:                        "newyork".to_owned(),
      city:                         String::new(),
      session_ttl_minutes:          0,
      latency_ms:                   None,
      latency_enabled:              false,
      effective_ttl_minutes:        0,
      retention:                    String::new(),
      status:                       "disabled".to_owned(),
      kicked:                       false,
      kick_reason:                  String::new(),
      kicked_at:                    None,
      accounts:                     0,
      requests:                     0,
      successes:                    0,
      failures:                     0,
      rate_limited:                 0,
      success_rate:                 None,
      suspensions:                  0,
      suspensions_per_100_searches: None,
      avg_ms:                       None,
      p95_ms:                       None,
      max_ms:                       None,
      last_latency_ms:              None,
      last_ok_at:                   None,
      last_fail_at:                 None,
      last_error:                   None,
   }
}

fn settings_form(panel: &Panel) -> Markup {
   html! {
      details id="proxies-settings" class="admin-details" open {
         summary { "Residential proxy providers — search only" }
         div class="autobuy-form" {
            label class="autobuy-check autobuy-check--main" for="proxies-enabled" {
               input id="proxies-enabled" type="checkbox" data-proxies="enabled" checked[panel.enabled];
               span {
                  strong { "Residential proxies on" }
                  " — when off, search accounts use the SOCKS5 pool and no provider is assigned."
               }
            }
            label class="autobuy-check" for="proxies-maintain-signup" {
               input id="proxies-maintain-signup" type="checkbox" data-proxies="maintain_signup_ip" checked[panel.maintain_signup_ip];
               span {
                  strong { "Maintain signup IP & session" }
                  " — when enabled, accounts keep the exact proxy provider + sticky session (or proxies.txt exit) used to create them instead of switching to a random provider."
               }
            }
            label class="autobuy-field" for="proxies-taper" {
               span class="autobuy-label" { "Taper off to SOCKS5 after searches (0 = off)" }
               input
                  id="proxies-taper"
                  type="number"
                  min="0"
                  max="100000"
                  step="1"
                  inputmode="numeric"
                  data-proxies="taper_after_searches"
                  value=(panel.taper_after_searches);
               span class="autobuy-hint" {
                  "Once a search account finishes this many total searches, it tapers off residential proxies onto the SOCKS5 pool so residential bandwidth is saved for newer accounts (default 100, 0 = disabled)."
               }
            }
            p class="autobuy-hint" {
               "Proxyrack stays disabled unless you enable it here (its sessions never include udp=true). New search accounts pick a matching signup provider or a random enabled provider and get a sticky session at that provider's maximum lifetime (Evomi SOCKS5 hardsession unlimited / 24h TTL, IPRoyal 7d, IPRoyal Reseller 7d, Proxyrack 300m, GoProxy 60m, DataImpulse 24h, Bright Data unlimited while active), always targeting the US."
            }
            div id="provider-rows" {
               @for provider in &panel.providers {
                  (provider_row(provider))
               }
            }
            template id="provider-row-template" {
               (provider_row(&blank_row()))
            }
            div class="autobuy-actions" {
               button id="provider-add" class="admin-btn" type="button" { "Add provider" }
               button id="proxies-save" class="admin-btn admin-btn--primary" type="button" { "Save providers" }
               button id="proxies-discard" class="admin-btn" type="button" { "Discard changes" }
               button
                  id="proxies-reset"
                  class="admin-btn"
                  type="button"
                  disabled[panel.saved_at.is_none()]
               {
                  "Use the configuration file"
               }
               span class="admin-hint" {
                  "Saved providers take effect immediately and persist in Postgres across restarts over [residentialProxies] in the configuration file. Passwords are never displayed."
               }
            }
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::residential_proxies::tests::{
      MemStore,
      rig,
   };

   #[tokio::test]
   async fn proxies_page_renders_health_editor_and_links_in_sidebar() {
      let (pool, _store) = rig(MemStore::default());
      let _ = pool.proxy_for_account(3);
      let markup = proxies("black", &pool.panel()).into_string();
      assert!(!markup.contains("style=\""), "inline style: {markup}");
      assert!(!markup.contains("<script>"), "inline script");
      assert!(markup.contains("data-page=\"proxies\""));
      assert!(markup.contains("id=\"stats-proxies\""));
      assert!(
         markup.contains(
            "<a href=\"/admin/stats/proxies\" aria-current=\"page\">Residential proxies</a>"
         ),
         "sidebar: {markup}"
      );
      assert!(markup.contains("Provider health &amp; response times"));
      assert!(markup.contains("data-provider-kick=\"iproyal\""));
      assert!(markup.contains("data-field=\"password\""));
      assert!(markup.contains("data-field=\"latency_ms\""));
      assert!(markup.contains("data-field=\"latency_enabled\""));
      assert!(markup.contains("data-proxies=\"maintain_signup_ip\""));
      assert!(markup.contains("data-proxies=\"taper_after_searches\""));
      assert!(markup.contains("Taper off after 100 searches"));
      // The stored password is never rendered.
      assert!(!markup.contains("basepass"));
   }
}
