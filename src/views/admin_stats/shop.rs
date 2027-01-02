//! Admin management page for the Android Account Shop & Reserve/Selling pools:
//! `/admin/stats/shop`.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::{
   account_shop::{
      ShopOrder,
      format_usd_cents,
   },
   accounts::Stats,
   utils::formatters::format_with_commas,
};

pub const SHOP_ADMIN_PATH: &str = "/admin/stats/shop";

pub struct AdminShopPage<'a> {
   pub unit_cents:           i64,
   pub suspended_unit_cents: i64,
   pub stats:                Stats,
   pub orders:               &'a [ShopOrder],
   pub notice:               Option<(bool, &'a str)>,
}

pub(crate) fn shop_admin(theme: &str, page: &AdminShopPage<'_>) -> Markup {
   let usd_val = format!("{:.2}", page.unit_cents as f64 / 100.0);
   let susp_usd_val = format!("{:.2}", page.suspended_unit_cents as f64 / 100.0);
   frame(theme, "Account shop & reserve", "shop", None, html! {
      header class="admin-page-header" {
         div class="admin-page-header-row" {
            div {
               p class="admin-eyebrow" { "Operations / account shop" }
               h1 { "Android account shop & reserve pools" }
               p class="admin-muted" {
                  "Adjust active & suspended storefront pricing, credit buyer balances, audit stock before delivery, harvest suspended accounts, move pools, and export reserve inventory."
               }
            }
            div class="admin-action-buttons" {
               a class="admin-btn" href="/accounts" target="_blank" { "Open storefront →" }
               a class="admin-btn" href="/admin/stats/workers" { "Autoreg routing →" }
            }
         }
      }

      @if let Some((ok, msg)) = page.notice {
         p class=(if ok { "admin-notice admin-notice--ok" } else { "admin-notice admin-notice--bad" }) role="status" {
            (msg)
         }
      }

      dl class="admin-kpi-grid admin-stats-metrics" {
         div class="admin-kpi admin-stats-metric" {
            dt { "Active price / Suspended price" }
            dd { (format_usd_cents(page.unit_cents)) " / " (format_usd_cents(page.suspended_unit_cents)) }
            dd class="admin-stats-note" { (page.unit_cents) "¢ active · " (page.suspended_unit_cents) "¢ suspended" }
         }
         div class="admin-kpi admin-stats-metric admin-kpi--search admin-stats-metric--search" {
            dt { "For sale (active)" }
            dd { (format_with_commas(page.stats.selling)) }
            dd class="admin-stats-note" { (page.stats.selling_email) " email · " (page.stats.selling_phone) " SMS" }
         }
         div class="admin-kpi admin-stats-metric admin-kpi--warn admin-stats-metric--warn" {
            dt { "For sale (suspended)" }
            dd { (format_with_commas(page.stats.selling_suspended)) }
            dd class="admin-stats-note" { (page.stats.selling_suspended_email) " email · " (page.stats.selling_suspended_phone) " SMS" }
         }
         div class="admin-kpi admin-stats-metric" {
            dt { "Reserve pool (untouched)" }
            dd { (format_with_commas(page.stats.reserve)) }
            dd class="admin-stats-note" { (page.stats.reserve_email) " email · " (page.stats.reserve_phone) " SMS" }
         }
         div class="admin-kpi admin-stats-metric admin-kpi--ok admin-stats-metric--ok" {
            dt { "Sold & delivered" }
            dd { (format_with_commas(page.stats.sold)) }
            dd class="admin-stats-note" { "Checked valid before delivery" }
         }
      }

      div class="admin-grid-2" {
         section class="admin-stats-panel" {
            h2 { "Storefront pricing" }
            p class="admin-hint" { "Defaults: $0.20 active / $0.01 suspended. Updates take effect immediately for new checkouts." }
            form method="post" action="/admin/stats/shop/price" class="admin-filters" {
               label class="admin-filter-field" {
                  span { "Active account price (USD)" }
                  input
                     type="number"
                     name="price_usd"
                     min="0.01"
                     max="1000.00"
                     step="0.01"
                     value=(usd_val)
                     required;
               }
               label class="admin-filter-field" {
                  span { "Suspended account price (USD)" }
                  input
                     type="number"
                     name="suspended_price_usd"
                     min="0.01"
                     max="1000.00"
                     step="0.01"
                     value=(susp_usd_val)
                     required;
               }
               div class="admin-filters-actions" {
                  button type="submit" class="admin-btn admin-btn--primary" { "Save prices" }
               }
            }
         }

         section class="admin-stats-panel" {
            h2 { "Credit buyer account balance" }
            p class="admin-hint" { "Add (or subtract with negative value) USD balance on any 16-digit account number or #account_id." }
            form method="post" action="/admin/stats/shop/balance" class="admin-filters" autocomplete="off" {
               label class="admin-filter-field" {
                  span { "Account number or #id" }
                  input
                     type="text"
                     name="target"
                     placeholder="7982 3307 9384 1901 or #3"
                     required;
               }
               label class="admin-filter-field" {
                  span { "Amount USD (e.g. 1000.00)" }
                  input
                     type="number"
                     name="amount_usd"
                     step="0.01"
                     value="10.00"
                     required;
               }
               div class="admin-filters-actions" {
                  button type="submit" class="admin-btn admin-btn--primary" { "Apply balance" }
               }
            }
         }
      }

      section class="admin-stats-panel" {
         h2 { "Stock audit, harvest & export" }
         p class="admin-hint" {
            "Never touches reserve accounts. Auditing active selling stock re-homes any suspended accounts into selling-suspended and retires dead tokens."
         }
         div class="admin-action-buttons" {
            form method="post" action="/admin/stats/shop/audit" {
               input type="hidden" name="pool" value="selling";
               button type="submit" class="admin-btn admin-btn--primary" { "Check up to 25 active selling" }
            }
            form method="post" action="/admin/stats/shop/audit" {
               input type="hidden" name="pool" value="selling-suspended";
               button type="submit" class="admin-btn" { "Check up to 25 suspended selling" }
            }
            form method="post" action="/admin/stats/shop/harvest-suspended" {
               input type="hidden" name="count" value="200";
               button type="submit" class="admin-btn" { "Harvest 200 operational suspended → selling-suspended" }
            }
            a class="admin-btn" href="/admin/stats/shop/export?pool=reserve&format=txt" download="reserve-accounts.txt" {
               "Export reserve (.txt)"
            }
            a class="admin-btn" href="/admin/stats/shop/export?pool=reserve&format=json" download="reserve-accounts.json" {
               "Export reserve (.json)"
            }
            a class="admin-btn" href="/admin/stats/shop/export?pool=selling&format=txt" download="selling-accounts.txt" {
               "Export active selling (.txt)"
            }
            a class="admin-btn" href="/admin/stats/shop/export?pool=selling-suspended&format=txt" download="selling-suspended-accounts.txt" {
               "Export suspended selling (.txt)"
            }
         }
      }

      section class="admin-stats-panel" {
         h2 { "Move accounts between pools" }
         p class="admin-hint" { "Transfer accounts between reserve, selling (active), selling-suspended, search-pass, search, or view." }
         form method="post" action="/admin/stats/shop/move" class="admin-filters" {
            label class="admin-filter-field" {
               span { "From pool" }
               select name="from" {
                  option value="reserve" { "Reserve (" (page.stats.reserve) ")" }
                  option value="selling" { "For sale active (" (page.stats.selling) ")" }
                  option value="selling-suspended" { "For sale suspended (" (page.stats.selling_suspended) ")" }
                  option value="search-pass" { "Search-pass (" (page.stats.search_pass) ")" }
                  option value="search" { "Public search (" (page.stats.search) ")" }
                  option value="view" { "View (" (page.stats.view) ")" }
               }
            }
            label class="admin-filter-field" {
               span { "To pool" }
               select name="to" {
                  option value="selling" { "For sale active (" (page.stats.selling) ")" }
                  option value="selling-suspended" { "For sale suspended (" (page.stats.selling_suspended) ")" }
                  option value="reserve" { "Reserve (" (page.stats.reserve) ")" }
                  option value="search-pass" { "Search-pass (" (page.stats.search_pass) ")" }
                  option value="search" { "Public search (" (page.stats.search) ")" }
               }
            }
            label class="admin-filter-field" {
               span { "Count" }
               input type="number" name="count" min="1" max="50000" value="10" required;
            }
            div class="admin-filters-actions" {
               button type="submit" class="admin-btn admin-btn--primary" { "Move accounts" }
            }
         }
      }

      section class="admin-stats-panel" {
         h2 { "Recent shop orders & top-ups" }
         @if page.orders.is_empty() {
            p class="admin-empty" { "No Android account shop orders recorded yet." }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Order" }
                        th { "Kind / Pool" }
                        th { "Buyer acct #" }
                        th { "Provider" }
                        th { "Delivered / Qty" }
                        th { "Total" }
                        th { "Status" }
                        th { "Created" }
                     }
                  }
                  tbody {
                     @for o in page.orders {
                        tr {
                           td { code { (o.id) } }
                           td {
                              @if o.is_topup() { "topup" } @else { (o.pool_kind) " (" (o.contact_kind) ")" }
                           }
                           td { "#" (o.account_id) }
                           td { (o.provider) }
                           td { (o.delivered_count) " / " (o.quantity) }
                           td { (format_usd_cents(o.cents)) " (" (format_usd_cents(o.unit_cents)) "/ea)" }
                           td {
                              span class=(if o.status == "paid" { "admin-badge admin-badge--ok" } else if o.status == "partial" { "admin-badge admin-badge--bad" } else { "admin-badge admin-badge--warn" }) {
                                 (o.status)
                              }
                           }
                           td { (minute_label(o.created_at)) }
                        }
                     }
                  }
               }
            }
         }
      }
   })
}
