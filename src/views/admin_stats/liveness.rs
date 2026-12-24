//! The liveness page, `/admin/stats/liveness`: a toggle and mode for the app
//! idle traffic search accounts send so they look like a real foregrounded app.

use maud::{
   Markup,
   html,
};

use super::frame;
use crate::api::liveness::{
   LivenessPanel,
   Mode,
};

/// The liveness page.
pub(crate) fn liveness(theme: &str, panel: &LivenessPanel) -> Markup {
   frame(theme, "Liveness", "liveness", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / Liveness" }
         h1 { "App liveness footprint" }
         p {
            "The real X Android app, while open, sends far more background traffic than searches: a "
            code { "badge_count" }
            " poll every ~30s, frequent "
            code { "HomeTimeline" }
            " refreshes, and a steady stream of "
            code { "/1.1/jot" }
            " telemetry. A search account that only ever searches is the opposite — a strong bot "
            "signal. This interleaves that footprint for each active search account, over the same "
            "residential exit its searches use and carrying its "
            code { "x-attest-token" }
            ", so it presents one coherent app session."
         }
      }
      (content(panel))
   })
}

fn content(panel: &LivenessPanel) -> Markup {
   let selected = panel.mode;
   html! {
      div id="stats-liveness" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               @if panel.enabled {
                  span class="admin-badge admin-badge--ok" { "On" }
                  span class="admin-badge admin-badge--neutral" { (panel.mode.label()) }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "Off" }
               }
            }
         }
         p id="liveness-status" class="admin-notice" role="status" hidden {}
         @if let Some(error) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The saved setting could not be read (" (error) "). Reload to try again."
            }
         }
         section class="admin-stats-panel" id="liveness-settings" {
            h2 { "Cover traffic" }
            div class="admin-field-grid" {
               label class="admin-filter-field" {
                  "State"
                  select id="liveness-enabled" data-liveness="enabled" {
                     option value="on" selected[panel.enabled] { "On — interleave app traffic" }
                     option value="off" selected[!panel.enabled] { "Off — search accounts only search" }
                  }
               }
               label class="admin-filter-field" {
                  "Pacing"
                  select id="liveness-mode" data-liveness="mode" {
                     option value="light" selected[selected == Mode::Light] {
                        "Light (recommended) — a poll per account every ~10 min, home/telemetry sometimes"
                     }
                     option value="match" selected[selected == Mode::Match] {
                        "Match the app — more frequent polls, home and telemetry most times"
                     }
                  }
               }
            }
            div class="admin-action-buttons" {
               button class="admin-btn admin-btn--primary" type="button" data-liveness-save { "Save" }
            }
            p class="admin-hint" {
               "Light minimises residential bandwidth and the little home-timeline quota it uses, "
               "while breaking the search-only pattern. Match leans toward the capture's ratio, "
               "where searches are a minority of calls. Badge polls and telemetry are unmetered; "
               "home refreshes use a small amount of the account's own quota."
            }
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn liveness_page_offers_the_toggle_and_modes() {
      let markup = liveness("black", &LivenessPanel {
         enabled:     true,
         mode:        Mode::Light,
         store_error: None,
      })
      .into_string();
      assert!(markup.contains("data-page=\"liveness\""));
      assert!(markup.contains(
         "<a href=\"/admin/stats/liveness\" aria-current=\"page\">Liveness</a>"
      ));
      assert!(markup.contains("data-liveness=\"enabled\""));
      assert!(markup.contains("data-liveness=\"mode\""));
      assert!(markup.contains("data-liveness-save"));
      // Light is the default and selected.
      assert!(markup.contains("<option value=\"light\" selected"));
   }
}
