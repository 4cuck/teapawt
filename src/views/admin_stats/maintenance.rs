use std::collections::{
   BTreeMap,
   HashMap,
};

use maud::{
   Markup,
   html,
};

use super::{
   LIMITS_PATH,
   frame,
   minute_label,
};
use crate::{
   api::{
      AccountMark,
      DegradedSearchAudit,
      UsedAccounts,
   },
   config::SearchGateMode,
   passes::{
      self,
      PassCustomer,
   },
   search_gate::SearchGateStatus,
   stats::{
      DegradedAccount,
      DegradedSearchReport,
   },
   utils::formatters::format_with_commas,
};

pub(crate) const MAINTENANCE_PATH: &str = "/admin/stats/search-gate/maintenance";

/// Degraded search as the maintenance page shows it: which accounts the
/// community search was asked of, and how the calls went.
#[derive(Default)]
pub(crate) struct DegradedSearchPanel {
   /// Who X has answered on the two endpoints, by the pool's own record.
   pub audit:  DegradedSearchAudit,
   /// The call log. `None` while the statistics database cannot be read.
   pub report: Option<DegradedSearchReport>,
   /// How the pool marks, now, every account the call log names.
   pub used:   UsedAccounts,
   /// The handle and mark of each account the report lists.
   pub marks:  HashMap<i64, AccountMark>,
}

pub(crate) struct MaintenancePage<'a> {
   pub gate:       &'a SearchGateStatus,
   pub degraded:   &'a DegradedSearchPanel,
   pub customers:  Option<&'a [PassCustomer]>,
   pub filter:     &'a str,
   pub action_url: &'a str,
   pub prev:       Option<&'a str>,
   pub next:       Option<&'a str>,
   pub notice:     Option<&'static str>,
   pub now:        i64,
}

pub(crate) fn maintenance(theme: &str, page: &MaintenancePage<'_>) -> Markup {
   let gate = page.gate;
   let active = gate.mode == SearchGateMode::BrowserMaintenance;
   let allow_public = gate.maintenance_public_search;
   let cache_only = gate.maintenance_cache_only;
   frame(theme, "Search maintenance", "maintenance", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / search access" }
         h1 { "Search maintenance" }
         p { "Choose how free searches are answered independently of maintenance and API access." }
      }
      @if let Some(notice) = page.notice {
         p class="admin-notice admin-notice--ok" role="status" { (notice) }
      }
      @if gate.store_error.is_some() {
         p class="admin-notice admin-notice--warn" { "Saved search settings could not be loaded. Reload this page before making changes." }
      }
      section id="degraded-search" class="admin-gate-card" aria-labelledby="degraded-heading" {
         div class="admin-gate-header" {
            strong id="degraded-heading" { "Degraded search" }
            span class=(if cache_only { "admin-badge admin-badge--warn" } else { "admin-badge admin-badge--neutral" }) {
               (if cache_only { "On" } else { "Off" })
            }
         }
         p class="admin-gate-detail" {
            "This setting stays in effect in Turnstile, open mode and configurable maintenance. "
            "It does not change who can search or skip verification."
         }
         p class="admin-gate-detail" {
            "When enabled, free searches use cached results. Post searches can also show limited community results. "
            "Search Pass holders keep live search."
         }
         @if !gate.public_search_enabled() {
            p class="admin-gate-detail" { "Free search is currently blocked. This choice will apply when free search reopens." }
         }
         form class="admin-action-buttons" action=(page.action_url) method="post" {
            button class="admin-btn" type="submit" name="action" value=(if cache_only { "cache_off" } else { "cache_on" }) {
               (if cache_only { "Disable degraded search" } else { "Enable degraded search" })
            }
            a class="admin-btn" href={ (LIMITS_PATH) "#public-limits" } { "Edit public search limits →" }
         }
      }
      section class="admin-gate-card admin-gate-card--warn" aria-labelledby="maintenance-access-heading" {
         div class="admin-gate-header" {
            strong id="maintenance-access-heading" { "Browser access during maintenance" }
            span class=(if active { "admin-badge admin-badge--warn" } else { "admin-badge admin-badge--neutral" }) {
               (if active { "Maintenance active" } else { gate.mode.label() })
            }
         }
         @if active {
            p class="admin-gate-detail" { (gate.browser_maintenance_detail()) }
         } @else {
            p class="admin-gate-detail" { "The access rules below apply only in configurable maintenance." }
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Public browser search" }
               dd { (if allow_public { "Allowed · 5-minute Turnstile" } else { "Blocked" }) }
            }
            div {
               dt { "Paid browser search" }
               dd { "10-minute Turnstile" }
            }
            div {
               dt { "Approved API search accounts" }
               dd { (gate.maintenance_api_accounts.len()) }
            }
         }
         form class="admin-action-buttons" action=(page.action_url) method="post" {
            button class="admin-btn" type="submit" name="action" value=(if allow_public { "public_off" } else { "public_on" }) {
               (if allow_public { "Block public search" } else { "Allow public search" })
            }
            @if !active {
               button class="admin-btn admin-btn--primary" type="submit" name="action" value="activate" disabled[!gate.keys] {
                  "Activate configurable maintenance"
               }
            }
            a class="admin-btn" href="/admin/stats" { "Other search modes" }
         }
      }
      (degraded_search(page.degraded))
      section class="admin-stats-panel" aria-labelledby="maintenance-customers-heading" {
         h2 id="maintenance-customers-heading" { "Customer API search access" }
         p class="admin-gate-detail" {
            "During configurable maintenance, approve an active Search Pass account to allow /api/search and WebSocket search with its API keys. Changes apply to open sockets. A whitelisted IP or a cookie alone is not enough. Community-only search (/api/communities/search and WebSocket community_search) stays open to all active Search Pass holders during search maintenance. Approvals do not override admin-only or global API maintenance, or enable RSS or agent search."
         }
         form class="admin-filters" action=(MAINTENANCE_PATH) method="get" {
            label class="admin-filter-field admin-filter-field--search" {
               "Find a Search Pass account"
               input type="search" name="q" value=(page.filter) maxlength="254" placeholder="Username, email or account ID";
            }
            div class="admin-filters-actions" {
               button class="admin-btn" type="submit" { "Find" }
               @if !page.filter.is_empty() {
                  a class="admin-btn" href=(MAINTENANCE_PATH) { "Clear" }
               }
            }
         }
         @match page.customers {
            Some([]) => p class="admin-gate-detail" { "No matching customers." },
            Some(customers) => (customer_table(page, customers)),
            None => p class="admin-notice admin-notice--warn" { "The customer directory is temporarily unavailable." },
         }
         @if page.prev.is_some() || page.next.is_some() {
            nav class="admin-action-buttons" aria-label="Customer pages" {
               @if let Some(prev) = page.prev {
                  a class="admin-btn" href=(prev) { "Previous" }
               }
               @if let Some(next) = page.next {
                  a class="admin-btn" href=(next) { "Next" }
               }
            }
         }
      }
   })
}

fn count(value: i64) -> String {
   format_with_commas(value)
}

fn count_of(value: usize) -> String {
   format_with_commas(i64::try_from(value).unwrap_or(i64::MAX))
}

fn window_label(minutes: i32) -> String {
   match minutes {
      60 => "Last hour".to_owned(),
      1440 => "Last 24 hours".to_owned(),
      10_080 => "Last 7 days".to_owned(),
      other => format!("Last {other} minutes"),
   }
}

fn account_link(id: i64, username: Option<&str>) -> Markup {
   html! {
      a href=(format!("/admin/stats/sessions/{id}")) { "#" (id) }
      @if let Some(name) = username.filter(|name| !name.is_empty()) {
         " @" (name)
      }
   }
}

/// The accounts either record names that the pool does not mark suspended
/// now, with the record that names each.
fn unmarked_accounts(panel: &DegradedSearchPanel) -> BTreeMap<i64, (&str, bool, bool)> {
   let mut accounts = BTreeMap::new();
   for mark in &panel.audit.not_suspended {
      accounts.insert(mark.id, (mark.username.as_str(), true, false));
   }
   for mark in &panel.used.named {
      accounts
         .entry(mark.id)
         .or_insert((mark.username.as_str(), false, false))
         .2 = true;
   }
   accounts
}

/// Which accounts the degraded search endpoints were asked of, and how the
/// calls went. The first half is the pool's record and needs no statistics.
fn degraded_search(panel: &DegradedSearchPanel) -> Markup {
   let audit = &panel.audit;
   let used = &panel.used;
   // Each record can name accounts the other does not, so neither count is
   // the sum. The larger is the least that are not marked suspended now.
   let unmarked = audit.answered_not_suspended().max(used.not_suspended);
   let listed = unmarked_accounts(panel);
   let held_back = panel
      .report
      .as_ref()
      .and_then(|report| report.windows.last())
      .map_or(0, |week| week.counts.refused);
   html! {
      section class="admin-stats-panel" aria-labelledby="degraded-search-heading" {
         h2 id="degraded-search-heading" { "Degraded search endpoints" }
         p class="admin-gate-detail" {
            "A free search that misses the cache is answered by X's community post search: "
            code { "GlobalCommunitiesPostSearchTimeline" }
            " (Top) and "
            code { "GlobalCommunitiesLatestPostSearchTimeline" }
            " (Latest). The pool leases these two calls to suspended view accounts only, and the mark is read again on the account in hand before anything is sent. "
            "Search Pass holders get these results only when they request "
            a href="/api#community-search" { "community-only search" }
            ". Those calls are included in endpoint statistics, not in free search totals."
         }
         div class="admin-badge-row" role="status" {
            @if unmarked == 0 {
               span class="admin-badge admin-badge--ok" { "Only suspended accounts used" }
            } @else {
               span class="admin-badge admin-badge--bad" {
                  (count_of(unmarked)) " used account" (if unmarked == 1 { "" } else { "s" }) " not marked suspended now"
               }
            }
            @if held_back > 0 {
               span class="admin-badge admin-badge--warn" {
                  (count(held_back)) " call" (if held_back == 1 { "" } else { "s" }) " held back from working accounts (7 days)"
               }
            } @else if panel.report.is_some() {
               span class="admin-badge admin-badge--ok" { "0 calls leased to a working account (7 days)" }
            }
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Suspended accounts able to serve" }
               dd { (count_of(audit.able)) }
            }
            div {
               dt { "Accounts X has answered" }
               dd { (count_of(audit.answered)) }
            }
            div {
               dt { "Of those, suspended" }
               dd { (count_of(audit.answered_suspended)) }
            }
            div {
               dt { "Of those, not suspended" }
               dd { (count_of(audit.answered_not_suspended())) }
            }
         }
         p class="admin-gate-detail" {
            "“Accounts X has answered” is read from the rate-limit window X reports to each account for these two calls. It is kept with the account, it survives a restart, and it does not depend on the call counts below."
         }
         @if !listed.is_empty() {
            p class="admin-notice admin-notice--warn" {
               "A call is only sent on an account marked suspended at that moment, so each account below was restored, or moved to another pool, after it was last used. Open one to see when."
            }
            div class="admin-table-wrap" {
               table class="admin-table" {
                  caption {
                     "Used accounts not marked suspended now"
                     @if listed.len() < unmarked { " (first " (count_of(listed.len())) " of " (count_of(unmarked)) ")" }
                  }
                  thead {
                     tr {
                        th scope="col" { "Account" }
                        th scope="col" { "Named by" }
                     }
                  }
                  tbody {
                     @for (&id, &(username, answered, logged)) in &listed {
                        tr {
                           th scope="row" { (account_link(id, Some(username))) }
                           td {
                              @match (answered, logged) {
                                 (true, true) => "X's rate-limit window and the call log",
                                 (true, false) => "X's rate-limit window",
                                 _ => "The call log",
                              }
                           }
                        }
                     }
                  }
               }
            }
         }
         @match &panel.report {
            Some(report) => (degraded_report(panel, report)),
            None => p class="admin-notice admin-notice--warn" {
               "Call statistics are unavailable: the statistics database could not be read. The account record above is current."
            },
         }
      }
   }
}

fn degraded_report(panel: &DegradedSearchPanel, report: &DegradedSearchReport) -> Markup {
   let used = &panel.used;
   let used_total = used.suspended + used.not_suspended + used.gone;
   html! {
      div class="admin-table-wrap" {
         table class="admin-table" {
            caption { "Calls sent to the two endpoints. Every one was sent on an account marked suspended at the time." }
            thead {
               tr {
                  th scope="col" { "Window" }
                  th scope="col" { "Calls sent" }
                  th scope="col" { "Top" }
                  th scope="col" { "Latest" }
                  th scope="col" { "With posts" }
                  th scope="col" { "Empty" }
                  th scope="col" { "Failed" }
                  th scope="col" { "Accounts used" }
                  th scope="col" title="A lease dropped unsent because the account in hand was not marked suspended" { "Held back" }
                  th scope="col" title="No suspended account could be leased" { "No account" }
               }
            }
            tbody {
               @for window in &report.windows {
                  @let counts = &window.counts;
                  tr {
                     th scope="row" { (window_label(window.minutes)) }
                     td { (count(counts.calls())) }
                     td { (count(counts.top())) }
                     td { (count(counts.latest())) }
                     td { (count(counts.results())) }
                     td { (count(counts.empty())) }
                     td { (count(counts.failed())) }
                     td { (count(window.accounts)) }
                     td { (count(counts.refused)) }
                     td { (count(counts.no_account)) }
                  }
               }
            }
         }
      }
      div class="admin-table-wrap" {
         table class="admin-table" {
            caption { "How free searches were answered while degraded search was on." }
            thead {
               tr {
                  th scope="col" { "Window" }
                  th scope="col" { "Free searches" }
                  th scope="col" title="A page an earlier live search stored, such as a Search Pass holder's" { "From the live-search cache" }
                  th scope="col" { "From the community search" }
                  th scope="col" title="Neither had results, so the visitor was shown the maintenance notice" { "Unavailable" }
               }
            }
            tbody {
               @for window in &report.windows {
                  @let counts = &window.counts;
                  tr {
                     th scope="row" { (window_label(window.minutes)) }
                     td { (count(counts.free_searches())) }
                     td { (count(counts.live_cache)) }
                     td { (count(counts.fallback)) }
                     td { (count(counts.unavailable)) }
                  }
               }
            }
         }
      }
      p class="admin-gate-detail" {
         "Of " (count_of(used_total)) " account" (if used_total == 1 { "" } else { "s" })
         " a call has been sent on in the last 30 days, the pool marks "
         (count_of(used.suspended)) " suspended now, "
         (count_of(used.not_suspended)) " not suspended, and "
         (count_of(used.gone)) " " (if used.gone == 1 { "is" } else { "are" }) " no longer in the pool."
      }
      @if !report.accounts.is_empty() {
         div class="admin-table-wrap" {
            table class="admin-table" {
               caption {
                  "Accounts the calls were sent on: any a call was held back from first, then the latest used"
                  @if report.accounts.len() < used_total { " (" (count_of(report.accounts.len())) " of " (count_of(used_total)) ")" }
                  "."
               }
               thead {
                  tr {
                     th scope="col" { "Account" }
                     th scope="col" { "Marked now" }
                     th scope="col" { "Calls sent" }
                     th scope="col" { "With posts" }
                     th scope="col" { "Empty" }
                     th scope="col" { "Failed" }
                     th scope="col" { "Held back" }
                     th scope="col" { "Last call" }
                  }
               }
               tbody {
                  @for account in &report.accounts {
                     (degraded_account_row(account, panel.marks.get(&account.session_id)))
                  }
               }
            }
         }
      }
   }
}

fn degraded_account_row(account: &DegradedAccount, mark: Option<&AccountMark>) -> Markup {
   html! {
      tr {
         th scope="row" {
            (account_link(account.session_id, mark.map(|mark| mark.username.as_str())))
         }
         td {
            @match mark {
               Some(mark) if mark.suspended => span class="admin-badge admin-badge--ok" { "Suspended" },
               Some(_) => span class="admin-badge admin-badge--bad" { "Not suspended" },
               None => span class="admin-badge admin-badge--neutral" { "Not in the pool" },
            }
         }
         td { (count(account.calls)) }
         td { (count(account.results)) }
         td { (count(account.empty)) }
         td { (count(account.failed)) }
         td { (count(account.refused)) }
         td {
            @match account.last_call_unix {
               Some(unix) => (minute_label(unix)),
               None => "—",
            }
         }
      }
   }
}

fn customer_table(page: &MaintenancePage<'_>, customers: &[PassCustomer]) -> Markup {
   html! {
      div class="admin-table-wrap" {
         table class="admin-table" {
            thead {
               tr {
                  th scope="col" { "Customer" }
                  th scope="col" { "Email" }
                  th scope="col" { "Search Pass" }
                  th scope="col" { "API search" }
                  th scope="col" { "Action" }
               }
            }
            tbody {
               @for customer in customers {
                  @let active = customer.paid_until > page.now;
                  @let approved = page.gate.maintenance_api_accounts.contains(&customer.id);
                  tr {
                     th scope="row" {
                        (customer.username)
                        @if customer.username == passes::ADMIN_USERNAME {
                           " (admin)"
                        }
                     }
                     td { (if customer.email.is_empty() { "—" } else { customer.email.as_str() }) }
                     td {
                        (if active { "Active until " } else { "Expired " })
                        (passes::date(customer.paid_until))
                     }
                     td {
                        @if approved {
                           @if !active {
                              "Approved · pass expired"
                           } @else if !customer.has_api_key {
                              "Approved · no key yet"
                           } @else {
                              "Approved"
                           }
                        } @else {
                           "Search blocked"
                        }
                     }
                     td {
                        form action=(page.action_url) method="post" {
                           input type="hidden" name="account_id" value=(customer.id);
                           @if approved {
                              button class="admin-btn admin-btn--danger" type="submit" name="action" value="revoke"
                                 aria-label={ "Revoke HTTP and WebSocket search access for " (customer.username) } { "Revoke" }
                           } @else if active {
                              button class="admin-btn" type="submit" name="action" value="approve"
                                 aria-label={ "Approve HTTP and WebSocket search access for " (customer.username) } { "Approve" }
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

#[cfg(test)]
mod tests {
   use super::*;
   use crate::stats::{
      DegradedCounts,
      DegradedWindow,
   };

   #[tokio::test]
   async fn degraded_search_has_its_own_control_outside_maintenance() {
      let gate = crate::search_gate::SearchGate::for_tests(SearchGateMode::Turnstile);
      let render = || {
         maintenance("dark", &MaintenancePage {
            gate:       &gate.status(),
            degraded:   &DegradedSearchPanel::default(),
            customers:  Some(&[]),
            filter:     "",
            action_url: MAINTENANCE_PATH,
            prev:       None,
            next:       None,
            notice:     None,
            now:        0,
         })
         .into_string()
      };
      assert!(render().contains("value=\"cache_on\""));
      gate.set_maintenance_cache_only(true).await.unwrap();
      let html = render();
      assert!(html.contains("value=\"cache_off\""));
      assert!(html.contains("/admin/stats/search-limits#public-limits"));
      assert!(html.contains("Turnstile, open mode and configurable maintenance"));
      assert!(!html.contains("Maintenance active"));
      assert!(!html.contains("Free search is currently blocked"));
      gate.save(SearchGateMode::PassOnly).await.unwrap();
      let closed = render();
      assert!(closed.contains("Free search is currently blocked"));
      assert!(closed.contains("value=\"cache_off\""));
   }

   fn window(minutes: i32, scale: i64) -> DegradedWindow {
      DegradedWindow {
         minutes,
         counts: DegradedCounts {
            top_results: scale,
            latest_results: 1_200 * scale,
            latest_empty: 30 * scale,
            latest_failed: 4 * scale,
            live_cache: 900 * scale,
            fallback: 1_100 * scale,
            unavailable: 60 * scale,
            ..DegradedCounts::default()
         },
         accounts: 1_150 * scale,
         refused_accounts: 0,
      }
   }

   /// What the page had to show on the day the fallback went live: every
   /// account suspended, and nothing held back.
   fn panel() -> DegradedSearchPanel {
      DegradedSearchPanel {
         audit:  DegradedSearchAudit {
            able:               8_196,
            answered:           93,
            answered_suspended: 93,
            not_suspended:      Vec::new(),
         },
         report: Some(DegradedSearchReport {
            windows:  vec![window(60, 1), window(1440, 3), window(10_080, 5)],
            accounts: vec![DegradedAccount {
               session_id: 7181,
               calls: 3,
               results: 3,
               first_unix: 1_797_400_000,
               last_call_unix: Some(1_797_403_000),
               ..DegradedAccount::default()
            }],
            used_ids: vec![7181],
         }),
         used:   UsedAccounts {
            suspended: 1,
            ..UsedAccounts::default()
         },
         marks:  HashMap::from([(7181, AccountMark {
            id:        7181,
            username:  "ghost".to_owned(),
            suspended: true,
         })]),
      }
   }

   #[test]
   fn a_clean_record_says_only_suspended_accounts_were_used() {
      let html = degraded_search(&panel()).into_string();
      assert!(html.contains("Only suspended accounts used"), "{html}");
      assert!(html.contains("0 calls leased to a working account (7 days)"));
      assert!(!html.contains("admin-badge--bad"));
      assert!(!html.contains("admin-badge--warn"));
      assert!(!html.contains("not marked suspended now"));
      assert!(html.contains("GlobalCommunitiesPostSearchTimeline"));
      assert!(html.contains("GlobalCommunitiesLatestPostSearchTimeline"));
      assert!(html.contains("Search Pass holders get these results only when they request"));
      assert!(html.contains("/api#community-search"));

      // The pool's own record.
      assert!(html.contains("<dt>Suspended accounts able to serve</dt><dd>8,196</dd>"));
      assert!(html.contains("<dt>Accounts X has answered</dt><dd>93</dd>"));
      assert!(html.contains("<dt>Of those, suspended</dt><dd>93</dd>"));
      assert!(html.contains("<dt>Of those, not suspended</dt><dd>0</dd>"));

      // The call log, one row per window: 1 Top and 1,234 Latest in the hour.
      for label in ["Last hour", "Last 24 hours", "Last 7 days"] {
         assert!(html.contains(&format!("<th scope=\"row\">{label}</th>")), "{label}");
      }
      assert!(html.contains("<td>1,235</td><td>1</td><td>1,234</td><td>1,201</td><td>30</td><td>4</td><td>1,150</td><td>0</td><td>0</td>"));
      // And how the free searches of that hour were answered.
      assert!(html.contains("<td>2,060</td><td>900</td><td>1,100</td><td>60</td>"));

      assert!(html.contains(
         "Of 1 account a call has been sent on in the last 30 days, the pool marks 1 suspended \
          now, 0 not suspended, and 0 are no longer in the pool."
      ));
      assert!(html.contains(r#"<a href="/admin/stats/sessions/7181">#7181</a> @ghost"#));
      assert!(html.contains(r#"<span class="admin-badge admin-badge--ok">Suspended</span>"#));
      assert!(html.contains("<td>3</td><td>3</td><td>0</td><td>0</td><td>0</td>"));
   }

   #[test]
   fn an_account_not_marked_suspended_is_named_and_the_badge_turns() {
      let mut panel = panel();
      let restored = AccountMark {
         id:        42,
         username:  "restored".to_owned(),
         suspended: false,
      };
      panel.audit.answered = 94;
      panel.audit.not_suspended = vec![restored.clone()];
      panel.used = UsedAccounts {
         suspended:     1,
         not_suspended: 1,
         named:         vec![restored.clone()],
         gone:          2,
      };
      panel.marks.insert(42, restored);
      let report = panel.report.as_mut().unwrap();
      report.windows[2].counts.refused = 3;
      report.accounts.insert(0, DegradedAccount {
         session_id: 42,
         calls: 5,
         refused: 3,
         ..DegradedAccount::default()
      });
      report.accounts.push(DegradedAccount {
         session_id: 9,
         calls: 1,
         ..DegradedAccount::default()
      });

      let html = degraded_search(&panel).into_string();
      assert!(!html.contains("Only suspended accounts used"), "{html}");
      assert!(html.contains("1 used account not marked suspended now"));
      assert!(html.contains("3 calls held back from working accounts (7 days)"));
      assert!(html.contains("<dt>Of those, not suspended</dt><dd>1</dd>"));
      // Named once, with both records that name it.
      assert!(html.contains("Used accounts not marked suspended now"));
      assert!(html.contains("rate-limit window and the call log"));
      assert_eq!(html.matches("@restored").count(), 2);
      assert!(html.contains(r#"<a href="/admin/stats/sessions/42">#42</a> @restored"#));
      assert!(html.contains(r#"<span class="admin-badge admin-badge--bad">Not suspended</span>"#));
      // An account that has left the pool has no handle and no mark.
      assert!(html.contains(r#"<a href="/admin/stats/sessions/9">#9</a></th>"#));
      assert!(html.contains(r#"<span class="admin-badge admin-badge--neutral">Not in the pool</span>"#));
      assert!(html.contains(
         "Of 4 accounts a call has been sent on in the last 30 days, the pool marks 1 suspended \
          now, 1 not suspended, and 2 are no longer in the pool."
      ));
   }

   #[test]
   fn the_pool_record_is_shown_without_the_statistics_database() {
      let mut panel = panel();
      panel.report = None;
      panel.used = UsedAccounts::default();
      panel.marks.clear();
      let html = degraded_search(&panel).into_string();
      assert!(html.contains("Only suspended accounts used"), "{html}");
      assert!(html.contains("<dt>Suspended accounts able to serve</dt><dd>8,196</dd>"));
      assert!(html.contains("Call statistics are unavailable"));
      assert!(!html.contains("Last 24 hours"));
      // Nothing is claimed of a call log that could not be read.
      assert!(!html.contains("0 calls leased to a working account"));
   }

   #[test]
   fn one_account_named_by_only_one_record_says_which() {
      let mut panel = panel();
      panel.audit.answered = 95;
      panel.audit.not_suspended = vec![AccountMark {
         id:        5,
         username:  "moved".to_owned(),
         suspended: false,
      }];
      panel.used.not_suspended = 2;
      panel.used.named = vec![AccountMark {
         id:        6,
         username:  "logged".to_owned(),
         suspended: false,
      }];
      let listed = unmarked_accounts(&panel);
      assert_eq!(listed[&5], ("moved", true, false));
      assert_eq!(listed[&6], ("logged", false, true));
      let html = degraded_search(&panel).into_string();
      // Two by either record, though each names another: no fewer than two.
      assert!(html.contains("2 used accounts not marked suspended now"), "{html}");
      assert!(html.contains("The call log"));
   }
}
