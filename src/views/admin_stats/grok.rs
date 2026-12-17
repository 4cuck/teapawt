//! The Grok Plus accounts page, `/admin/stats/grok`: imported Grok
//! subscriptions and the X accounts they have been attached to, with per-row
//! retry and remove actions. Cookie values are never rendered.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::grok_pool::{
   GrokPanel,
   GrokRow,
};

/// The Grok Plus accounts page.
pub(crate) fn grok(theme: &str, panel: &GrokPanel) -> Markup {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   frame(theme, "Grok Plus accounts", "grok", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / Grok Plus accounts" }
         h1 { "Grok Plus accounts (premium link)" }
         p {
            "Imported Grok Plus / SuperGrok accounts are each linked to a healthy, non-suspended X "
            "search account over that account's residential exit, using the Google Chrome browser "
            "profile. A linked X account is recognised as a paid Grok subscriber, which raises its "
            "rate limits and lowers its chance of a scraping suspension. The "
            strong { "X account status" }
            " column shows whether each attached account is currently suspended, as the scraping "
            "pool sees it during normal operation (no extra checks are made). Import Grok cookie "
            "exports on the "
            a href="/admin/import" { "account import page" }
            " with the "
            strong { "Grok" }
            " pool selected."
         }
      }
      (content(panel, now))
   })
}

fn at(value: Option<i64>) -> Markup {
   match value {
      Some(value) => minute_label(value),
      None => html! { "—" },
   }
}

fn status_badge(status: &str) -> &'static str {
   match status {
      "attached" => "admin-badge admin-badge--ok",
      "failed" | "blocked" => "admin-badge admin-badge--bad",
      "attaching" => "admin-badge admin-badge--warn",
      _ => "admin-badge admin-badge--neutral",
   }
}

fn health_badge(health: &str) -> &'static str {
   match health {
      "healthy" => "admin-badge admin-badge--ok",
      "suspended" | "retired" => "admin-badge admin-badge--bad",
      "rejected" | "stale ct0" => "admin-badge admin-badge--warn",
      _ => "admin-badge admin-badge--neutral",
   }
}

fn content(panel: &GrokPanel, now: i64) -> Markup {
   html! {
      div id="stats-grok" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               @if panel.enabled {
                  span class="admin-badge admin-badge--ok" { "Grok linking on" }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "Grok linking off" }
               }
               span class="admin-badge admin-badge--neutral" { (panel.total) " imported" }
               @if panel.attached > 0 {
                  span class="admin-badge admin-badge--ok" { (panel.attached) " attached" }
               }
               @if panel.pending + panel.attaching > 0 {
                  span class="admin-badge admin-badge--warn" {
                     (panel.pending + panel.attaching) " in progress"
                  }
               }
               @if panel.failed > 0 {
                  span class="admin-badge admin-badge--bad" { (panel.failed) " failed" }
               }
               @if panel.blocked > 0 {
                  span class="admin-badge admin-badge--bad" { (panel.blocked) " blocked" }
               }
               @if panel.attached_suspended > 0 {
                  span class="admin-badge admin-badge--bad" {
                     (panel.attached_suspended) " attached account(s) suspended"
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
         p id="grok-status" class="admin-notice" role="status" hidden {}
         @if !panel.enabled {
            p class="admin-notice admin-notice--warn" {
               "Grok linking is off in the configuration ([grokLink] enabled = false). Imported "
               "accounts are stored but will not be attached until it is turned on and the server "
               "restarted."
            }
         }
         @if let Some(error) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The Grok pool database could not be read (" (error) "). Reload to try again."
            }
         }
         (summary_card(panel))
         (accounts_table(panel))
      }
   }
}

fn summary_card(panel: &GrokPanel) -> Markup {
   html! {
      div class="admin-gate-card" {
         dl class="admin-gate-facts" {
            div { dt { "Imported" } dd { (panel.total) } }
            div { dt { "Attached" } dd { (panel.attached) } }
            div { dt { "Attached suspended" } dd { (panel.attached_suspended) } }
            div { dt { "Pending" } dd { (panel.pending) } }
            div { dt { "Attaching" } dd { (panel.attaching) } }
            div { dt { "Failed" } dd { (panel.failed) } }
            div { dt { "Blocked" } dd { (panel.blocked) } }
         }
      }
   }
}

fn account_row(row: &GrokRow) -> Markup {
   html! {
      tr {
         td {
            strong { (row.handle) }
            @if !row.session_short.is_empty() {
               br;
               span class="admin-hint" { "session " (row.session_short) "…" }
            }
            @if !row.grok_user_id.is_empty() {
               br;
               span class="admin-hint" { "grok user " (row.grok_user_id) }
            }
         }
         td { span class=(status_badge(&row.status)) { (row.status) } }
         td {
            @if let Some(account_id) = row.attached_account_id {
               a href=(format!("/admin/stats/sessions/{account_id}")) {
                  @if row.attached_username.is_empty() {
                     "#" (account_id)
                  } @else {
                     "@" (row.attached_username)
                  }
               }
            } @else {
               "—"
            }
         }
         td {
            @if let Some(health) = &row.account_health {
               span class=(health_badge(health)) { (health) }
            } @else {
               "—"
            }
         }
         td { (row.attempts) }
         td {
            @if row.last_error.is_empty() {
               @if row.last_status.is_empty() { "—" } @else { (row.last_status) }
            } @else {
               span class="admin-hint" { (row.last_error) }
            }
         }
         td { (at(row.attached_at.or(Some(row.updated_at)))) }
         td class="admin-cookie-count" { (row.cookie_count) }
         td {
            div class="admin-action-buttons" {
               @if let Some(url) = &row.profile_url {
                  a class="admin-btn admin-btn--primary" href=(url) target="_blank"
                     rel="noopener noreferrer" title="Open this account's profile on X" {
                     "X ↗"
                  }
               }
               @if row.cookie_count > 0 {
                  button class="admin-btn" type="button" data-grok-export=(row.id)
                     title="Download these cookies to test in a browser" { "Export cookies" }
               }
               button class="admin-btn" type="button" data-grok-retry=(row.id) { "Retry" }
               button class="admin-btn admin-btn--danger" type="button" data-grok-remove=(row.id) { "Remove" }
            }
         }
      }
   }
}

fn accounts_table(panel: &GrokPanel) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "Imported Grok accounts" }
         p class="admin-hint" {
            "An account is attached once, to a confirmed-alive X search account that presents the "
            "Chrome profile. Retry re-queues a failed or attached account for another attempt "
            "(picking a fresh X account); Remove forgets it and its cookies."
         }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th { "Grok account" }
                     th { "Status" }
                     th { "Attached X account" }
                     th { "X account status" }
                     th { "Attempts" }
                     th { "Last result" }
                     th { "Updated" }
                     th { "Cookies" }
                     th { "Action" }
                  }
               }
               tbody {
                  @for row in &panel.accounts {
                     (account_row(row))
                  }
                  @if panel.accounts.is_empty() {
                     tr {
                        td colspan="9" {
                           "No Grok accounts imported yet. Import a Grok cookie export on the "
                           a href="/admin/import" { "account import page" }
                           " with the Grok pool selected."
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
   use crate::grok_pool::GrokRow;

   fn sample_panel() -> GrokPanel {
      GrokPanel {
         enabled:            true,
         store_error:        None,
         total:              2,
         pending:            0,
         attaching:          0,
         attached:           1,
         failed:             1,
         blocked:            0,
         attached_suspended: 1,
         accounts:           vec![
            GrokRow {
               id:                  1,
               handle:              "35be794f".to_owned(),
               session_short:       "35be794f".to_owned(),
               grok_user_id:        "bea7381d".to_owned(),
               status:              "attached".to_owned(),
               attached_account_id: Some(4242),
               attached_username:   "scraper1".to_owned(),
               profile_url:         Some("https://x.com/scraper1".to_owned()),
               account_health:      Some("suspended".to_owned()),
               account_suspended:   true,
               last_status:         "OK".to_owned(),
               last_error:          String::new(),
               attempts:            1,
               created_at:          1_700_000_000,
               updated_at:          1_700_000_050,
               attached_at:         Some(1_700_000_050),
               cookie_count:        4,
            },
            GrokRow {
               id:                  2,
               handle:              "aa11bb22".to_owned(),
               session_short:       "aa11bb22".to_owned(),
               grok_user_id:        String::new(),
               status:              "failed".to_owned(),
               attached_account_id: None,
               attached_username:   String::new(),
               profile_url:         None,
               account_health:      None,
               account_suspended:   false,
               last_status:         "consent_failed".to_owned(),
               last_error:          "the Grok account is not signed in".to_owned(),
               attempts:            2,
               created_at:          1_700_000_000,
               updated_at:          1_700_000_060,
               attached_at:         None,
               cookie_count:        3,
            },
         ],
      }
   }

   #[test]
   fn grok_page_renders_rows_actions_and_sidebar_link() {
      let markup = grok("black", &sample_panel()).into_string();
      assert!(markup.contains("data-page=\"grok\""));
      assert!(markup.contains("id=\"stats-grok\""));
      assert!(markup.contains(
         "<a href=\"/admin/stats/grok\" aria-current=\"page\">Grok Plus accounts</a>"
      ));
      assert!(markup.contains("data-grok-retry=\"1\""));
      assert!(markup.contains("data-grok-remove=\"2\""));
      assert!(markup.contains("@scraper1"));
      // Every row with stored cookies offers a cookie export, including the
      // attached one.
      assert!(markup.contains("data-grok-export=\"1\""));
      assert!(markup.contains("data-grok-export=\"2\""));
      // The attached row (id 1) has a direct X profile button.
      assert!(markup.contains("href=\"https://x.com/scraper1\""));
      assert!(markup.contains("X ↗"));
      // The attached account's live suspension status is shown.
      assert!(markup.contains("X account status"));
      assert!(markup.contains("suspended"));
      // No cookie values are ever rendered.
      assert!(!markup.contains("sso"));
   }
}
