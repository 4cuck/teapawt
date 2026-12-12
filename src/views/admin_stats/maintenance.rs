use maud::{
   Markup,
   html,
};

use super::frame;
use crate::{
   config::SearchGateMode,
   passes::{
      self,
      MaintenanceCustomer,
   },
   search_gate::SearchGateStatus,
};

pub(crate) const MAINTENANCE_PATH: &str = "/admin/stats/search-gate/maintenance";

pub(crate) struct MaintenancePage<'a> {
   pub gate:       &'a SearchGateStatus,
   pub customers:  Option<&'a [MaintenanceCustomer]>,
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
   frame(theme, "Search maintenance", "maintenance", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / search access" }
         h1 { "Search maintenance" }
         p { "Control browser search and approved /api/search access independently during maintenance. All other /api endpoints (profiles, posts, lists, communities, follows) stay open for every active Search Pass." }
      }
      @if let Some(notice) = page.notice {
         p class="admin-notice admin-notice--ok" role="status" { (notice) }
      }
      @if gate.store_error.is_some() {
         p class="admin-notice admin-notice--warn" { "Saved search settings could not be loaded. Reload this page before making changes." }
      }
      section class="admin-gate-card admin-gate-card--warn" aria-labelledby="maintenance-access-heading" {
         div class="admin-gate-header" {
            strong id="maintenance-access-heading" { "Browser search access" }
            span class=(if active { "admin-badge admin-badge--warn" } else { "admin-badge admin-badge--neutral" }) {
               (if active { "Maintenance active" } else { gate.mode.label() })
            }
         }
         p class="admin-gate-detail" { (gate.browser_maintenance_detail()) }
         @if !active {
            p class="admin-gate-detail" { "These choices take effect when configurable maintenance is active." }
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
               dt { "Approved /api/search accounts" }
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
      section class="admin-stats-panel" aria-labelledby="maintenance-customers-heading" {
         h2 id="maintenance-customers-heading" { "Customer /api/search access" }
         p class="admin-gate-detail" {
            "Only /api/search is blocked by default in this mode. Approved customers may use /api/search with one of their own API keys while their Search Pass is active. Search RSS and agent search stay paused. All other /api endpoints (profiles, posts, lists, communities, follows) stay open for every active Search Pass."
         }
         form class="admin-filters" action=(MAINTENANCE_PATH) method="get" {
            label class="admin-filter-field admin-filter-field--search" {
               "Find a Search Pass account"
               input type="search" name="q" value=(page.filter) maxlength="254" placeholder="Username or email";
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

fn customer_table(page: &MaintenancePage<'_>, customers: &[MaintenanceCustomer]) -> Markup {
   html! {
      div class="admin-table-wrap" {
         table class="admin-table" {
            thead {
               tr {
                  th scope="col" { "Customer" }
                  th scope="col" { "Email" }
                  th scope="col" { "Search Pass" }
                  th scope="col" { "/api/search" }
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
                                 aria-label={ "Revoke /api/search access for " (customer.username) } { "Revoke" }
                           } @else if active {
                              button class="admin-btn" type="submit" name="action" value="approve"
                                 aria-label={ "Approve /api/search access for " (customer.username) } { "Approve" }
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
