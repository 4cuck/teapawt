//! Public import figures and the separate admin form.

use maud::{
   DOCTYPE,
   Markup,
   html,
};
use time::{
   OffsetDateTime,
   format_description::well_known::Rfc3339,
};

use super::layout::{
   CLEAN_CSS,
   STYLE_CSS,
   theme_stylesheet,
};
use crate::{
   accounts::{
      ImportSummary,
      Stats,
   },
   types::AccountPool,
};

const IMPORT_CSS: &str = "/css/import.css?v=5";

pub(crate) const PUBLIC_PATH: &str = "/import";
pub(crate) const ADMIN_PATH: &str = "/admin/import";
pub(crate) const REFRESH_PATH: &str = "/import/summary";

pub(crate) struct Batch {
   pub timestamp: i64,
   pub counts:    ImportSummary,
}

pub(crate) struct Snapshot {
   pub stats:   Stats,
   pub batches: Option<Vec<Batch>>,
   pub updated: OffsetDateTime,
}

fn page(theme: &str, title: &str, dashboard: bool, content: Markup) -> Markup {
   html! {
      (DOCTYPE)
      html lang="en" {
         head {
            meta charset="utf-8";
            meta name="viewport" content="width=device-width, initial-scale=1";
            title { (title) }
            link rel="stylesheet" href=(STYLE_CSS);
            link rel="stylesheet" href=(CLEAN_CSS);
            @if let Some(href) = theme_stylesheet(theme) {
               link rel="stylesheet" href=(href);
            }
            link rel="stylesheet" href=(IMPORT_CSS);
            @if dashboard {
               script src="/js/htmx.min.js" defer="" {}
            } @else {
               meta name="robots" content="noindex, nofollow";
            }
         }
         body {
            main class="import-page" {
               a href="/" { "← Home" }
               h1 { (title) }
               (content)
            }
         }
      }
   }
}

pub(crate) fn dashboard(theme: &str, snapshot: Option<&Snapshot>, is_admin: bool) -> Markup {
   page(theme, "Account inventory", true, html! {
      p class="import-lead" {
         "Pool totals and recent import batches. No individual accounts are shown."
         a href=(PUBLIC_PATH) { "Refresh" }
         @if is_admin {
            a class="import-submit import-action" href=(ADMIN_PATH) { "Import accounts" }
         }
      }
      div hx-get=(REFRESH_PATH) hx-trigger="every 60s" hx-swap="innerHTML" aria-live="polite" {
         (figures(snapshot))
      }
   })
}

fn time_label(instant: OffsetDateTime) -> Markup {
   let datetime = instant.format(&Rfc3339).unwrap_or_default();
   let label = format!(
      "{} {:02}:{:02} UTC",
      instant.date(),
      instant.hour(),
      instant.minute(),
   );
   html! { time datetime=(datetime) { (label) } }
}

pub(crate) fn figures(snapshot: Option<&Snapshot>) -> Markup {
   html! {
      @if let Some(snapshot) = snapshot {
         dl class="import-stats" {
            div class="import-stat-card" { dt { "Total" } dd { (snapshot.stats.total) } }
            div class="import-stat-card" { dt { "Search" } dd { (snapshot.stats.search) } }
            div class="import-stat-card" { dt { "search-pass" } dd { (snapshot.stats.search_pass) } }
            div class="import-stat-card" { dt { "View-clean" } dd { (snapshot.stats.view_clean) } }
            div class="import-stat-card" { dt { "View-pass" } dd { (snapshot.stats.view_pass) } }
            div class="import-stat-card" { dt { "View" } dd { (snapshot.stats.view) } }
            div class="import-stat-card" { dt { "Reserve" } dd { (snapshot.stats.reserve) } }
            div class="import-stat-card" { dt { "For sale" } dd { (snapshot.stats.selling) } }
            div class="import-stat-card" { dt { "For sale (suspended)" } dd { (snapshot.stats.selling_suspended) } }
            @if snapshot.stats.sold > 0 {
               div class="import-stat-card" { dt { "Sold" } dd { (snapshot.stats.sold) } }
            }
            @if snapshot.stats.ct0_dead > 0 {
               div class="import-stat-card" { dt { "Stale ct0" } dd { (snapshot.stats.ct0_dead) } }
            }
            @if snapshot.stats.rejected > 0 {
               div class="import-stat-card" { dt { "Rejected" } dd { (snapshot.stats.rejected) } }
            }
         }
         @if let Some(batches) = &snapshot.batches {
            @if !batches.is_empty() {
               section class="import-batches-section" {
                  h2 { "Recent imports" }
                  ol class="import-batches" {
                     @for batch in batches {
                        li {
                           @if let Ok(instant) = OffsetDateTime::from_unix_timestamp(batch.timestamp) {
                              (time_label(instant))
                           }
                           span class="import-batch-num" { (batch.counts.imported) }
                           span class="import-batch-label" { "added" }
                           @if batch.counts.duplicates > 0 {
                              span class="import-batch-num" { (batch.counts.duplicates) }
                              span class="import-batch-label" { "dupes" }
                           }
                           @if batch.counts.invalid > 0 {
                              span class="import-batch-num" { (batch.counts.invalid) }
                              span class="import-batch-label" { "invalid" }
                           }
                        }
                     }
                  }
               }
            }
         }
         p class="import-updated" {
            "Updated " (time_label(snapshot.updated))
         }
      } @else {
         p role="status" { "Statistics are temporarily unavailable." }
      }
   }
}

pub(crate) enum AdminNotice {
   Error(&'static str),
   Saved(ImportSummary),
}

fn summary_line(values: &ImportSummary) -> Markup {
   html! {
      (values.imported) " added"
      @if values.duplicates > 0 { ", " (values.duplicates) " duplicates" }
      @if values.invalid > 0 { ", " (values.invalid) " skipped (incomplete or invalid)" }
   }
}

pub(crate) fn admin(
   theme: &str,
   csrf: &str,
   selected_pool: &str,
   notice: Option<&AdminNotice>,
) -> Markup {
   let is_grok = selected_pool.trim() == "grok";
   let is_view_clean = selected_pool.trim() == "view-clean";
   let selected = (!is_grok && !is_view_clean)
      .then(|| AccountPool::parse(selected_pool))
      .flatten()
      .unwrap_or(AccountPool::View);
   page(theme, "Import accounts", false, html! {
      section class="import-form-section" {
         h2 { "New batch" }
         @if let Some(notice) = notice {
            @match notice {
               AdminNotice::Saved(values) => {
                  div class="import-notice" role="status" {
                     "Saved: " (summary_line(values)) "."
                  }
               }
               AdminNotice::Error(message) => {
                  div class="import-notice" role="alert" { (message) }
               }
            }
         }
         form method="post" action=(ADMIN_PATH) enctype="multipart/form-data" autocomplete="off" {
            input type="hidden" name="csrf" value=(csrf);
            div class="import-field" {
               label for="import-pool" { "Pool" }
               select id="import-pool" name="pool" required {
                  option value="view-clean" selected[is_view_clean] { "View-clean (non-suspended)" }
                  option value="view-pass" selected[!is_grok && !is_view_clean && selected == AccountPool::ViewPass] { "View-pass (search-pass only)" }
                  option value="view" selected[!is_grok && !is_view_clean && selected == AccountPool::View] { "View" }
                  option value="search" selected[!is_grok && !is_view_clean && selected == AccountPool::Search] { "Search" }
                  option value="search-pass" selected[!is_grok && !is_view_clean && selected == AccountPool::SearchPass] { "Search-pass" }
                  option value="reserve" selected[!is_grok && !is_view_clean && selected == AccountPool::Reserve] { "Reserve (untouched)" }
                  option value="selling" selected[!is_grok && !is_view_clean && selected == AccountPool::Selling] { "For sale (selling)" }
                  option value="selling-suspended" selected[!is_grok && !is_view_clean && selected == AccountPool::SellingSuspended] { "For sale (suspended)" }
                  option value="grok" selected[is_grok] { "Grok (premium link)" }
               }
            }
            div class="import-field" {
               label for="import-file" { "Upload file (optional)" }
               input id="import-file" name="file" type="file" accept=".jsonl,.json,.txt,text/plain";
            }
            div class="import-field" {
               label for="import-accounts" { "Account data" }
               p class="import-help" id="import-help" {
                  "Paste or upload a colon-, pipe-, or dash-delimited account export, a Netscape cookie file, "
                  "a JSON cookie export, or one Cookie header per line. Records missing "
                  code { "auth_token" } " are skipped. A record with no "
                  code { "ct0" } " is kept; the settings write collects one from X. Lines of the "
                  "register tool's " code { "sessions.jsonl" } " are taken as they are: each account "
                  "keeps the phone and device ids it was created with, and its guest token until that "
                  "is two hours old. One missing its "
                  code { "oauth_secret" } ", " code { "device" } " or " code { "guest_token" }
                  " is skipped. The proxy, ISP and the rest of the record are kept too, and a line "
                  "pasted again fills in what its account lacks. For the "
                  strong { "Grok" }
                  " pool, paste a Grok cookie export (the "
                  code { "grok.json" }
                  " from a logged-in Grok Plus browser, with its "
                  code { "x.ai" }
                  " " code { "sso" } " cookie); it is attached to a healthy X account automatically. Up to "
                  "512 MiB per upload (file or paste). Not shown after submit."
               }
               textarea id="import-accounts" name="accounts" rows="12"
                  aria-describedby="import-help" spellcheck="false" autocapitalize="off" {}
            }
            button type="submit" class="import-submit" { "Import" }
         }
      }
      nav class="import-nav-row" aria-label="Import navigation" {
         a href=(PUBLIC_PATH) { "← Public inventory" }
         a href="/admin/stats/recent" { "Recently imported →" }
         a href="/admin/stats/signups" { "Registered accounts →" }
         a href="/admin/stats" { "Admin stats →" }
      }
   })
}

pub(crate) fn forbidden(theme: &str) -> Markup {
   page(theme, "Import accounts", false, html! {
      div class="import-signin" {
         p { "An administrator session is required." }
         p { a href="/search-pass/login" { "Sign in" } " and return to this page." }
      }
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn admin_form_preserves_selected_pool_and_dashboard_gates_admin_link() {
      let default_form = admin("Teapot", "token", "view", None).into_string();
      assert!(default_form.contains("<option value=\"view-clean\">View-clean (non-suspended)</option>"));
      assert!(default_form.contains("<option value=\"view\" selected>View</option>"));
      assert!(default_form.contains("<option value=\"search\">Search</option>"));
      assert!(default_form.contains("<option value=\"search-pass\">Search-pass</option>"));

      let clean_form = admin("Teapot", "token", "view-clean", None).into_string();
      assert!(clean_form.contains("<option value=\"view-clean\" selected>View-clean (non-suspended)</option>"));
      assert!(clean_form.contains("<option value=\"view\">View</option>"));

      let search_form = admin("Teapot", "token", "search", None).into_string();
      assert!(search_form.contains("<option value=\"view\">View</option>"));
      assert!(search_form.contains("<option value=\"search\" selected>Search</option>"));
      assert!(search_form.contains("<option value=\"search-pass\">Search-pass</option>"));

      let pass_form = admin("Teapot", "token", "search-pass", None).into_string();
      assert!(pass_form.contains("<option value=\"view\">View</option>"));
      assert!(pass_form.contains("<option value=\"search\">Search</option>"));
      assert!(pass_form.contains("<option value=\"search-pass\" selected>Search-pass</option>"));

      let visitor_page = dashboard("Teapot", None, false).into_string();
      assert!(!visitor_page.contains(ADMIN_PATH));

      let admin_page = dashboard("Teapot", None, true).into_string();
      assert!(admin_page.contains(ADMIN_PATH));
   }
}
