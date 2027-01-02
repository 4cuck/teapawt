use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
   pool_badge_class,
};
use crate::{
   routes::AccountData,
   types::{
      ANDROID_PREFIX,
      POST_PREFIX,
      SHARED_WINDOW_KEY,
      SessionKind,
   },
};

pub(crate) fn account(theme: &str, id: i64, data: Option<&AccountData>) -> Markup {
   let identity = data.and_then(|item| item.identity.as_ref());
   let runtime = data.and_then(|item| item.account.as_ref());
   let raw_name = runtime
      .map(|acct| acct.username.trim())
      .filter(|name| !name.is_empty())
      .or_else(|| {
         identity
            .map(|ident| ident.username.trim())
            .filter(|name| !name.is_empty())
      });
   let heading = match raw_name {
      Some(username) => format!("Account #{id} — @{username}"),
      None => format!("Account #{id} (unnamed)"),
   };

   frame(theme, &heading, "account", Some(id), html! {
      header class="admin-page-header" {
         div class="admin-breadcrumbs" {
            a class="admin-text-link" href="/admin/stats/recent" { "← Recently imported" }
            span class="admin-muted" { "·" }
            a class="admin-text-link" href="/admin/stats/out" { "Out / unverified" }
            span class="admin-muted" { "·" }
            a class="admin-text-link" href="/admin/stats/restrictions" { "Restriction log" }
         }
         p class="admin-eyebrow" { "Operations / session #" (id) }
         h1 { (heading) }
         p { "Live runtime pool flags, authenticated probe & ct0 replacement controls, browser cookie export, and 30-day restriction evidence." }
      }

      @if let Some(acct) = runtime {
         @let quarantined = matches!(acct.pool, "ct0_dead" | "rejected");
         @let in_search = acct.pool == "search";
         @let in_search_pass = acct.pool == "search-pass";
         @let in_view_pass = acct.pool == "view-pass";
         @let in_clean_view = acct.pool == "view" && !acct.demoted_from_search;
         @let is_cookie = acct.kind == SessionKind::Cookie;
         section class="admin-stats-panel admin-actions-card" data-session=(id) {
            h2 { "Operator actions" }
            p class="admin-hint" {
               "Health Probe checks account/settings and falls back to an authenticated GraphQL read over the account's pinned SOCKS5 exit. Search Probe directly tests SearchTimeline and verifies search-pool accounts when posts are returned. Pool moves apply immediately in memory and PostgreSQL."
            }
            div class="admin-action-buttons admin-probe-actions" {
               button
                  id="run-probe"
                  class="admin-btn admin-btn--primary"
                  type="button"
                  data-session=(id)
                  data-probe-mode="health"
               {
                  "Run Health Probe"
               }
               button
                  id="run-search-probe"
                  class="admin-btn"
                  type="button"
                  data-session=(id)
                  data-probe-mode="search"
               {
                  "Run Search Probe"
               }
               button
                  id="move-pool-search"
                  class="admin-btn"
                  type="button"
                  data-session=(id)
                  data-pool="search"
                  disabled[in_search || quarantined]
               {
                  "Move to Search Pool"
               }
               button
                  id="move-pool-search-pass"
                  class="admin-btn"
                  type="button"
                  data-session=(id)
                  data-pool="search-pass"
                  disabled[in_search_pass || quarantined]
               {
                  "Move to Search-Pass Pool"
               }
               button
                  id="move-pool-view-pass"
                  class="admin-btn"
                  type="button"
                  data-session=(id)
                  data-pool="view-pass"
                  disabled[in_view_pass || quarantined]
               {
                  "Move to View-Pass Pool"
               }
               button
                  id="move-pool-view"
                  class="admin-btn"
                  type="button"
                  data-session=(id)
                  data-pool="view"
                  disabled[in_clean_view || quarantined]
               {
                  "Move to View Pool"
               }
               button
                  id="move-pool-reserve"
                  class="admin-btn"
                  type="button"
                  data-session=(id)
                  data-pool="reserve"
                  disabled[quarantined]
               {
                  "Move to Reserve"
               }
               button
                  id="move-pool-selling"
                  class="admin-btn"
                  type="button"
                  data-session=(id)
                  data-pool="selling"
                  disabled[quarantined]
               {
                  "Move to For Sale"
               }
               button
                  id="move-pool-selling-suspended"
                  class="admin-btn"
                  type="button"
                  data-session=(id)
                  data-pool="selling-suspended"
                  disabled[quarantined]
               {
                  "Move to For Sale (Suspended)"
               }
            }
            p id="account-action-status" class="admin-notice" role="status" hidden {}
         }

         @if is_cookie {
            section class="admin-stats-panel admin-ct0-panel" data-session=(id) {
               div class="admin-section-heading" {
                  div {
                     h2 { "Replace ct0 CSRF cookie" }
                     p {
                        "Paste a fresh ct0 cookie copied from your browser to repair a stale CSRF token. Accepts a raw ct0 value, a ct0=... cookie pair, a Cookie header, or Cookie-Editor JSON. Saved immediately in memory and PostgreSQL."
                     }
                  }
                  div class="admin-badge-row" {
                     @if acct.ct0_dead {
                        span class="admin-badge admin-badge--bad" {
                           "ct0 stale / rejected (" (acct.ct0_len) " chars)"
                        }
                     } @else if acct.ct0_present {
                        span class="admin-badge admin-badge--ok" {
                           "ct0 present (" (acct.ct0_len) " chars)"
                        }
                     } @else {
                        span class="admin-badge admin-badge--bad" { "ct0 missing" }
                     }
                  }
               }
               div class="admin-ct0-form-row" {
                  input
                     id="ct0-input"
                     class="admin-ct0-input"
                     type="text"
                     name="ct0"
                     autocomplete="off"
                     spellcheck="false"
                     placeholder="Paste new ct0 value, ct0=..., Cookie header, or Cookie-Editor JSON"
                     aria-label="New ct0 cookie value";
                  button
                     id="save-ct0"
                     class="admin-btn admin-ct0-submit"
                     type="button"
                     data-session=(id)
                     data-probe=""
                  {
                     "Save ct0"
                  }
                  button
                     id="save-ct0-probe"
                     class="admin-btn admin-btn--primary admin-ct0-submit"
                     type="button"
                     data-session=(id)
                     data-probe="health"
                  {
                     "Save ct0 & Health Probe"
                  }
                  button
                     id="save-ct0-search-probe"
                     class="admin-btn admin-ct0-submit"
                     type="button"
                     data-session=(id)
                     data-probe="search"
                  {
                     "Save ct0 & Search Probe"
                  }
                  @if acct.ct0_dead || !acct.ct0_present {
                     button
                        id="resurrect-ct0"
                        class="admin-btn admin-resurrect-ct0"
                        type="button"
                        data-session=(id)
                     {
                        "Resurrect CT0"
                     }
                  }
               }
               p id="ct0-status" class="admin-notice admin-inline-ct0-status" role="status" hidden {}
            }
         }

         section id="account-runtime-panel" class="admin-stats-panel" {
            h2 { "Current runtime state" }
            dl class="admin-account-state" {
               div {
                  dt { "Assigned pool" }
                  dd {
                     @let display_pool = if acct.pool.is_empty() { "view" } else { acct.pool };
                     span class=(pool_badge_class(display_pool)) {
                        (display_pool)
                     }
                     @if quarantined {
                        " "
                        span class="admin-badge admin-badge--neutral" title="Active pool this account returns to if repaired or reinstated" {
                           "home: " (acct.home_pool)
                        }
                     }
                     @if acct.demoted_from_search {
                        " "
                        span class="admin-badge admin-badge--warn" { "demoted from search" }
                     }
                  }
               }
               div { dt { "Authentication" } dd { (format!("{:?}", acct.kind)) } }
               div {
                  dt { "Rotation status" }
                  dd {
                     @if acct.available {
                        span class="admin-badge admin-badge--ok" { "In rotation" }
                     } @else {
                        span class="admin-badge admin-badge--bad" { "Out of rotation" }
                     }
                  }
               }
               div { dt { "Active calls" } dd { (acct.active_calls) } }
               div { dt { "Profile strikes" } dd { (acct.profile_strikes) } }
               div {
                  dt { "Search empty streak" }
                  dd {
                     @if acct.search_empty_streak >= crate::api::auth::SEARCH_EMPTY_STREAK_ALERT {
                        span class="admin-badge admin-badge--bad" { (acct.search_empty_streak) " consecutive" }
                     } @else if acct.search_empty_streak >= 5 {
                        span class="admin-badge admin-badge--warn" { (acct.search_empty_streak) " consecutive" }
                     } @else {
                        (acct.search_empty_streak)
                     }
                  }
               }
               div {
                  dt { "Search since start" }
                  dd {
                     (acct.search_empty_total) " empty · "
                     (acct.search_non_empty_total) " with results · "
                     (acct.search_rate_limited_total) " RL switches"
                  }
               }
               div {
                  dt { "Last upstream activity" }
                  dd {
                     @if let Some(time) = acct.last_active { (minute_label(time)) }
                     @else { "None since start" }
                  }
               }
            }

            div class="admin-flags admin-state-list" {
               (good_flag("Available", acct.available))
               (good_flag("Filters cleared", acct.filters_cleared))
               (warn_flag("Demoted from search", acct.demoted_from_search))
               (bad_flag("Suspended", acct.suspended))
               (bad_flag("Retired", acct.retired))
               (bad_flag("Credentials rejected", acct.credentials_rejected))
               (bad_flag("Stale CSRF (ct0)", acct.ct0_dead))
               (bad_flag("Search banned", acct.search_banned))
               (bad_flag("Profile banned", acct.profile_banned))
               (warn_flag("Settings write refused", acct.filters_failed))
               (warn_flag("Global 15m limit", acct.globally_limited))
            }

            @if acct.filters_retry_at > 0 && acct.filters_retry_at < 4_000_000_000 {
               p class="admin-hint" {
                  "Next settings-write attempt after " (minute_label(acct.filters_retry_at))
               }
            }
         }

         section class="admin-stats-panel" {
            h2 { "Endpoint rate-limit windows & verified operations" }
            @if !acct.verified_operations.is_empty() {
               div class="admin-badge-row" {
                  @for op in acct.verified_operations.keys() {
                     span class="admin-badge admin-badge--ok" { "✓ " (op) }
                  }
               }
            }
            @if acct.rate_limits.is_empty() {
               p class="admin-empty" { "No active endpoint rate-limit windows recorded." }
            } @else {
               div class="admin-table-wrap" {
                  table class="admin-table" {
                     thead {
                        tr {
                           th scope="col" { "Endpoint" }
                           th scope="col" { "Remaining" }
                           th scope="col" { "Limit" }
                           th scope="col" { "Window resets (local)" }
                        }
                     }
                     tbody {
                        @for (endpoint, limit) in &acct.rate_limits {
                           tr {
                              th scope="row" { (window_label(endpoint)) }
                              td { (limit.remaining) }
                              td { (limit.limit) }
                              td class="admin-col-time" { (minute_label(limit.reset)) }
                           }
                        }
                     }
                  }
               }
            }
            @if !acct.refused_operations.is_empty() {
               h3 { "Operation cooldowns" }
               ul {
                  @for (operation, seen) in &acct.refused_operations {
                     li { strong { (operation) } " — refused at " (minute_label(*seen)) }
                  }
               }
            }
         }
      } @else if let Some(ident) = identity {
         @let stored_pool = match ident.pool.as_str() {
            "" => "view",
            "selling_claimed" => "selling",
            "selling_suspended_claimed" => "selling-suspended",
            "selling_dead" => "rejected",
            other => other,
         };
         @let is_sold = stored_pool == "sold";
         @let is_rejected = stored_pool == "rejected";
         @let is_non_op = matches!(stored_pool, "reserve" | "selling" | "selling-suspended" | "sold" | "rejected");
         section class="admin-stats-panel admin-actions-card" data-session=(id) {
            div class="admin-section-heading" {
               div {
                  h2 { "Stored pool state (non-operational)" }
                  p class="admin-hint" {
                     @if stored_pool == "reserve" {
                        "Held untouched in the reserve pool and intentionally excluded from runtime scraping rotation."
                     } @else if stored_pool == "selling" {
                        "Listed in the active for-sale storefront pool (checked right before delivery; excluded from runtime scraping rotation)."
                     } @else if stored_pool == "selling-suspended" {
                        "Listed in the suspended for-sale storefront pool ($0.01; excluded from runtime scraping rotation)."
                     } @else if stored_pool == "sold" {
                        "Sold and delivered to a buyer (retired from storefront inventory and runtime rotation)."
                     } @else if stored_pool == "rejected" {
                        "Retired from the for-sale pool after failing pre-sale credential checks."
                     } @else {
                        "Queued for the next runtime session-pool reconciliation."
                     }
                  }
               }
               span class=(pool_badge_class(stored_pool)) { (stored_pool) }
            }
            @if !is_sold {
               div class="admin-action-buttons admin-probe-actions" {
                  button
                     id="move-pool-search"
                     class="admin-btn"
                     type="button"
                     data-session=(id)
                     data-pool="search"
                     disabled[is_rejected]
                  {
                     "Move to Search Pool"
                  }
                  button
                     id="move-pool-search-pass"
                     class="admin-btn"
                     type="button"
                     data-session=(id)
                     data-pool="search-pass"
                     disabled[is_rejected]
                  {
                     "Move to Search-Pass Pool"
                  }
                  button
                     id="move-pool-view"
                     class="admin-btn"
                     type="button"
                     data-session=(id)
                     data-pool="view"
                     disabled[is_rejected]
                  {
                     "Move to View Pool"
                  }
                  button
                     id="move-pool-reserve"
                     class="admin-btn"
                     type="button"
                     data-session=(id)
                     data-pool="reserve"
                     disabled[stored_pool == "reserve" || is_rejected]
                  {
                     "Move to Reserve"
                  }
                  button
                     id="move-pool-selling"
                     class="admin-btn"
                     type="button"
                     data-session=(id)
                     data-pool="selling"
                     disabled[stored_pool == "selling" || is_rejected]
                  {
                     "Move to For Sale"
                  }
                  button
                     id="move-pool-selling-suspended"
                     class="admin-btn"
                     type="button"
                     data-session=(id)
                     data-pool="selling-suspended"
                     disabled[stored_pool == "selling-suspended" || is_rejected]
                  {
                     "Move to For Sale (Suspended)"
                  }
               }
            }
            p id="account-action-status" class="admin-notice" role="status" hidden {}
         }
         @if !is_non_op {
            p class="admin-notice admin-notice--warn" {
               "This account is not currently loaded in the runtime session pool. Stored restriction history is shown below."
            }
         }
      } @else {
         p class="admin-notice admin-notice--warn" {
            "This account is not currently loaded in the runtime session pool. Stored restriction history is shown below."
         }
      }

      @if let Some(signup) = data.and_then(|item| item.signup.as_ref()) {
         (super::signups::how_it_was_created(signup))
      }

      @if let Some(item) = data {
         section class="admin-stats-panel" {
            h2 { "Search response telemetry (PostgreSQL)" }
            p class="admin-hint" {
               "Aggregated SearchTimeline empty vs non-empty responses and rate-limit switches stored in PostgreSQL."
            }
            @if item.search_24h.is_none() && item.search_7d.is_none() {
               p class="admin-empty" { "No SearchTimeline telemetry recorded for this account in the last 7 days." }
            } @else {
               div class="admin-table-wrap" {
                  table class="admin-table" {
                     thead {
                        tr {
                           th scope="col" { "Window" }
                           th scope="col" { "Empty" }
                           th scope="col" { "With results" }
                           th scope="col" { "Empty %" }
                           th scope="col" { "RL switches" }
                           th scope="col" { "Last empty (local)" }
                           th scope="col" { "Last with results (local)" }
                        }
                     }
                     tbody {
                        @for (label, summary) in [("Last 24 hours", item.search_24h.as_ref()), ("Last 7 days", item.search_7d.as_ref())] {
                           @if let Some(stats) = summary {
                              @let total = stats.empty + stats.non_empty;
                              @let pct = if total > 0 { 100.0 * stats.empty as f64 / total as f64 } else { 0.0 };
                              tr {
                                 th scope="row" { (label) }
                                 td { (stats.empty) }
                                 td { (stats.non_empty) }
                                 td {
                                    @if total > 0 { (format!("{pct:.1}%")) }
                                    @else { "—" }
                                 }
                                 td { (stats.rate_limited) }
                                 td class="admin-col-time" {
                                    @if let Some(ts) = stats.last_empty_unix { (minute_label(ts)) }
                                    @else { "—" }
                                 }
                                 td class="admin-col-time" {
                                    @if let Some(ts) = stats.last_non_empty_unix { (minute_label(ts)) }
                                    @else { "—" }
                                 }
                              }
                           }
                        }
                     }
                  }
               }
            }
         }
      }

      section class="admin-stats-panel admin-cookie-panel" data-session=(id) {
         h2 { "Cookie export" }
         p class="admin-hint" {
            "Exports a Cookie-Editor JSON bundle with the latest in-memory ct0 token for importing into your browser. Keep exported credentials private."
         }
         div class="admin-cookie-actions" {
            button
               id="quick-copy-cookies"
               class="admin-btn admin-btn--primary"
               type="button"
               data-session=(id)
            {
               "Copy Cookie-Editor JSON"
            }
            a
               id="download-cookies"
               class="admin-btn"
               href=(format!("/admin/stats/sessions/{id}/cookies"))
               download=(format!("account-{id}-cookies.json"))
            {
               "Download JSON"
            }
            button id="show-cookies" class="admin-btn" type="button" { "Reveal cookies" }
         }
         div id="cookie-confirmation" hidden {
            p class="admin-hint" { "Confirm revealing raw authentication cookies on screen?" }
            button id="confirm-cookies" type="button" class="admin-btn admin-btn--danger" {
               "Confirm reveal"
            }
         }
         p id="cookie-status" class="admin-notice" role="status" hidden {}
         div id="cookie-export" hidden {
            div class="admin-cookie-actions" {
               button id="copy-cookies" class="admin-btn" type="button" { "Copy JSON" }
            }
            textarea id="cookie-json" readonly rows="10" aria-label="Cookie-Editor JSON" {}
         }
      }

      section class="admin-stats-panel" {
         h2 { "Restriction evidence timeline" }
         p class="admin-hint" { "Retained for 30 days. Historical entries remain visible after an account is reinstated." }
         @if let Some(item) = data {
            @if item.events.is_empty() {
               p class="admin-empty" { "No restriction events recorded for this account." }
            } @else {
               ol class="admin-timeline" {
                  @for event in &item.events {
                     li {
                        (minute_label(event.observed_unix))
                        strong { (event.kind.label()) }
                        p { (event.evidence) }
                        small {
                           (event.endpoint)
                           @if let Some(status) = event.http_status { " · HTTP " (status) }
                           @if let Some(code) = event.upstream_code { " · code " (code) }
                        }
                     }
                  }
               }
            }
         } @else {
            p class="admin-empty" { "Account was not found." }
         }
      }
   })
}

fn good_flag(label: &str, yes: bool) -> Markup {
   let (class_name, state) = if yes {
      ("admin-state admin-state--ok", "yes")
   } else {
      ("admin-state admin-state--inactive", "no")
   };
   html! { span class=(class_name) { (label) ": " (state) } }
}

fn warn_flag(label: &str, active: bool) -> Markup {
   let (class_name, state) = if active {
      ("admin-state admin-state--warn", "yes")
   } else {
      ("admin-state admin-state--inactive", "no")
   };
   html! { span class=(class_name) { (label) ": " (state) } }
}

fn bad_flag(label: &str, active: bool) -> Markup {
   let (class_name, state) = if active {
      ("admin-state admin-state--active", "active")
   } else {
      ("admin-state admin-state--inactive", "clear")
   };
   html! { span class=(class_name) { (label) ": " (state) } }
}

/// How a window's key reads in the table. X counts a query's `GET` and its
/// `POST` apart, so each has a row: the endpoint as it is for the `GET`, and
/// marked for the `POST`. The query X's Android app sends for the same thing
/// has one too, marked as its. One row is no single call's: the window X keeps
/// for every call that has none of its own.
fn window_label(key: &str) -> Markup {
   html! {
      @if key == SHARED_WINDOW_KEY {
         span class="admin-badge admin-badge--neutral" { "Shared" }
         " window "
         span class="admin-muted" {
            "(every POST without a window of its own, and post translation)"
         }
      } @else if let Some(endpoint) = key.strip_prefix(POST_PREFIX) {
         span class="admin-badge admin-badge--neutral" { "POST" }
         " " (endpoint)
      } @else if let Some(endpoint) = key.strip_prefix(ANDROID_PREFIX) {
         span class="admin-badge admin-badge--neutral" { "Android" }
         " " (endpoint)
      } @else {
         (key)
      }
   }
}

#[cfg(test)]
mod tests {
   use std::collections::BTreeMap;

   use super::*;
   use crate::api::auth::AccountState;

   #[test]
   fn account_page_renders_ct0_editor_search_probe_and_is_csp_clean() {
      let data = AccountData {
         account:    Some(AccountState {
            id:                        77,
            username:                  "stale_acct".to_owned(),
            kind:                      SessionKind::Cookie,
            pool:                      "ct0_dead",
            home_pool:                 "search",
            demoted_from_search:       false,
            available:                 false,
            has_auth_token:            true,
            ct0_present:               true,
            ct0_len:                   160,
            credentials_rejected:      false,
            search_banned:             false,
            profile_banned:            false,
            ct0_dead:                  true,
            suspended:                 false,
            retired:                   false,
            filters_cleared:           false,
            filters_retry_at:          0,
            filters_failed:            false,
            globally_limited:          false,
            limited_at:                None,
            profile_strikes:           0,
            active_calls:              0,
            last_active:               None,
            search_empty_streak:       0,
            search_empty_total:        0,
            search_non_empty_total:    0,
            search_rate_limited_total: 0,
            last_search_empty:         None,
            rate_limits:               BTreeMap::new(),
            refused_operations:        BTreeMap::new(),
            verified_operations:       BTreeMap::new(),
         }),
         identity:   None,
         events:     Vec::new(),
         search_24h: None,
         search_7d:  None,
         signup:     Some(crate::signups::tests::row(77, "evomi", 3, true)),
      };
      let markup = account("dark", 77, Some(&data)).into_string();
      assert!(!markup.contains("style=\""));
      assert!(!markup.contains("<script>"));
      assert!(markup.contains("Replace ct0 CSRF cookie"));
      assert!(markup.contains("Save ct0 &amp; Health Probe"));
      assert!(markup.contains("Save ct0 &amp; Search Probe"));
      assert!(markup.contains("Run Search Probe"));
      assert!(markup.contains("Resurrect CT0"));
      assert!(markup.contains("Copy Cookie-Editor JSON"));
      assert!(markup.contains("href=\"/admin/stats/out\""));
      assert!(markup.contains("How this account was created"));
      assert!(markup.contains("/admin/stats/signups?by=provider&amp;is=evomi"));
   }

   #[test]
   fn a_window_is_labelled_by_its_verb_and_the_shared_one_as_no_single_calls() {
      // A GET's window reads as its endpoint, as it always has.
      assert_eq!(window_label("x/TweetDetail").into_string(), "x/TweetDetail");
      let post = window_label("post:x/TweetDetail").into_string();
      assert!(post.ends_with(">POST</span> x/TweetDetail"), "{post}");
      let app = window_label("android:x/SearchTimeline").into_string();
      assert!(app.ends_with(">Android</span> x/SearchTimeline"), "{app}");
      // The shared window is named for what it is, not by its key.
      let shared = window_label(SHARED_WINDOW_KEY).into_string();
      assert!(shared.contains(">Shared</span> window"), "{shared}");
      assert!(shared.contains("post translation"), "{shared}");
      assert!(!shared.contains(SHARED_WINDOW_KEY), "{shared}");
   }

   #[test]
   fn account_page_explains_non_operational_selling_pool_without_loading_warning() {
      let data = AccountData {
         account:    None,
         identity:   Some(crate::accounts::AccountIdentity {
            id:       88,
            username: "shop_88".to_owned(),
            kind:     SessionKind::OAuth,
            pool:     "selling".to_owned(),
         }),
         events:     Vec::new(),
         search_24h: None,
         search_7d:  None,
         signup:     None,
      };
      let markup = account("dark", 88, Some(&data)).into_string();
      assert!(!markup.contains("style=\""));
      assert!(markup.contains("Stored pool state (non-operational)"));
      assert!(markup.contains("active for-sale storefront pool"));
      assert!(!markup.contains("This account is not currently loaded in the runtime session pool."));
   }
}
