//! The Android keyboxes page, `/admin/stats/keyboxes`: operator-submitted
//! attestation keyboxes that let accounts present X's `x-attest-token` on the
//! Android send path, each tagged with a phone brand the account then spoofs.
//! The raw keybox XML (which carries a private key) is never rendered.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::{
   api::attestation::Brand,
   keyboxes::{
      KeyboxPanel,
      KeyboxRow,
   },
};

/// The Android keyboxes page.
pub(crate) fn keyboxes(theme: &str, panel: &KeyboxPanel) -> Markup {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   frame(theme, "Android keyboxes", "keyboxes", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / Android keyboxes" }
         h1 { "Android attestation keyboxes" }
         p {
            "X's Android app proves it runs on a real phone with an "
            code { "x-attest-token" }
            " header. teapot mints a valid one for every account by forging a leaf off an "
            "operator-submitted "
            strong { "keybox" }
            " — a device attestation key and its Google-rooted certificate chain. Each keybox is "
            "tagged with a phone "
            strong { "brand" }
            "; accounts that attest through it present as a phone of that brand end to end (user "
            "agent, "
            code { "Build.MODEL" }
            ", and the attested "
            code { "deviceModel" }
            "). While at least one keybox is enabled the header is sent on every Android call; with "
            "zero enabled keyboxes it is omitted, which X still answers today."
         }
      }
      (content(panel, now))
   })
}

/// The status badge for one keybox: the first condition that applies.
fn status(row: &KeyboxRow) -> (&'static str, &'static str) {
   if row.revoked {
      ("admin-badge admin-badge--bad", "revoked")
   } else if row.expired {
      ("admin-badge admin-badge--bad", "expired")
   } else if !row.enabled {
      ("admin-badge admin-badge--neutral", "disabled")
   } else if row.refused {
      ("admin-badge admin-badge--bad", "refused by X")
   } else if row.usable {
      ("admin-badge admin-badge--ok", "active")
   } else {
      ("admin-badge admin-badge--warn", "unreadable")
   }
}

/// How soon a keybox expires, in words.
fn expiry_label(row: &KeyboxRow) -> String {
   let days = row.expires_in_days;
   if row.expired {
      match days {
         -1 => "expired yesterday".to_owned(),
         d => format!("expired {} days ago", -d),
      }
   } else {
      match days {
         0 => "expires today".to_owned(),
         1 => "in 1 day".to_owned(),
         d => format!("in {d} days"),
      }
   }
}

fn content(panel: &KeyboxPanel, now: i64) -> Markup {
   html! {
      div id="stats-keyboxes" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               @if panel.usable > 0 {
                  span class="admin-badge admin-badge--ok" { (panel.usable) " usable" }
               } @else {
                  span class="admin-badge admin-badge--warn" { "No usable keybox" }
               }
               span class="admin-badge admin-badge--neutral" { (panel.total) " total" }
               @if panel.disabled > 0 {
                  span class="admin-badge admin-badge--neutral" { (panel.disabled) " disabled" }
               }
               @if panel.expired > 0 {
                  span class="admin-badge admin-badge--bad" { (panel.expired) " expired" }
               }
               @if panel.revoked > 0 {
                  span class="admin-badge admin-badge--bad" { (panel.revoked) " revoked" }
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
         p id="keyboxes-status" class="admin-notice" role="status" hidden {}
         @if let Some(error) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The keybox database could not be read (" (error) "). Reload to try again."
            }
         }
         @if panel.usable == 0 {
            p class="admin-notice admin-notice--warn" {
               "No keybox is usable, so Android calls go out without an "
               code { "x-attest-token" }
               ". X still answers today, but submit a keybox below so every account is fully "
               "attested and ready for when X turns the gate on."
            }
         }
         (submit_card())
         (keyboxes_table(panel))
      }
   }
}

/// The submit form: pick a brand, paste a keybox XML.
fn submit_card() -> Markup {
   html! {
      section class="admin-stats-panel" id="keybox-submit" {
         h2 { "Submit a keybox" }
         p class="admin-hint" {
            "Paste an "
            code { "AndroidAttestation" }
            " keybox XML (an EC private key and its certificate chain). Choose the phone brand the "
            "keybox should present as — accounts that attest through it will spoof a current model "
            "of that brand. The XML holds a private key and is never shown again after submit; the "
            "leaf's expiry and Google revocation status are detected automatically."
         }
         div class="admin-field-grid" {
            label class="admin-filter-field" {
               "Device brand"
               select id="keybox-brand" data-keybox="brand" {
                  @for brand in Brand::ALL {
                     option value=(brand.as_str()) selected[brand == Brand::OnePlus] { (brand.label()) }
                  }
               }
            }
         }
         label class="admin-filter-field" {
            "Keybox XML"
            textarea id="keybox-xml" data-keybox="xml" rows="10" spellcheck="false"
               autocapitalize="off" autocomplete="off"
               placeholder="<?xml version=\"1.0\"?><AndroidAttestation>…</AndroidAttestation>" {}
         }
         div class="admin-action-buttons" {
            button class="admin-btn admin-btn--primary" type="button" data-keybox-submit { "Submit keybox" }
         }
      }
   }
}

fn keybox_row(row: &KeyboxRow) -> Markup {
   let (badge_class, badge_text) = status(row);
   html! {
      tr {
         td {
            strong { (row.brand_label) }
            br;
            span class="admin-hint" { "serial " (row.fingerprint) }
         }
         td {
            span class=(badge_class) { (badge_text) }
         }
         td {
            (expiry_label(row))
            br;
            span class="admin-hint" { (minute_label(row.expiry)) }
         }
         td { (minute_label(row.added_at)) }
         td {
            div class="admin-action-buttons" {
               @if row.enabled {
                  button class="admin-btn" type="button" data-keybox-disable=(row.id) { "Disable" }
               } @else {
                  button class="admin-btn admin-btn--primary" type="button" data-keybox-enable=(row.id) { "Enable" }
               }
               button class="admin-btn admin-btn--danger" type="button" data-keybox-delete=(row.id) { "Delete" }
            }
         }
      }
   }
}

fn keyboxes_table(panel: &KeyboxPanel) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "Submitted keyboxes" }
         p class="admin-hint" {
            "A keybox is used only while it is enabled, unexpired, and not on Google's attestation "
            "revocation list. Accounts are spread across the usable keyboxes by id, so each account "
            "attests through a stable one. Disable takes a keybox out of use without forgetting it; "
            "Delete removes it and its key."
         }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th { "Device (brand)" }
                     th { "Status" }
                     th { "Expiry" }
                     th { "Added" }
                     th { "Action" }
                  }
               }
               tbody {
                  @for row in &panel.keyboxes {
                     (keybox_row(row))
                  }
                  @if panel.keyboxes.is_empty() {
                     tr {
                        td colspan="5" {
                           "No keyboxes submitted yet. Paste one above to give every Android account "
                           "a valid "
                           code { "x-attest-token" }
                           "."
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

   fn sample_panel() -> KeyboxPanel {
      KeyboxPanel {
         store_error: None,
         total:       2,
         usable:      1,
         expired:     1,
         revoked:     0,
         disabled:    0,
         keyboxes:    vec![
            KeyboxRow {
               id:              11,
               brand:           "oneplus".to_owned(),
               brand_label:     "OnePlus".to_owned(),
               fingerprint:     "8a39be66f74c4f23ab1698bb719c8a5e".to_owned(),
               expiry:          1_798_000_000,
               expires_in_days: 42,
               expired:         false,
               enabled:         true,
               revoked:         false,
               refused:         false,
               usable:          true,
               note:            String::new(),
               added_at:        1_700_000_050,
            },
            KeyboxRow {
               id:              12,
               brand:           "xiaomi".to_owned(),
               brand_label:     "Xiaomi".to_owned(),
               fingerprint:     "deadbeef".to_owned(),
               expiry:          1_600_000_000,
               expires_in_days: -5,
               expired:         true,
               enabled:         true,
               revoked:         false,
               refused:         false,
               usable:          false,
               note:            String::new(),
               added_at:        1_600_000_000,
            },
         ],
      }
   }

   #[test]
   fn keyboxes_page_renders_form_rows_and_sidebar_link() {
      let markup = keyboxes("black", &sample_panel()).into_string();
      assert!(markup.contains("data-page=\"keyboxes\""));
      assert!(markup.contains("id=\"stats-keyboxes\""));
      assert!(
         markup.contains(
            "<a href=\"/admin/stats/keyboxes\" aria-current=\"page\">Android keyboxes</a>"
         )
      );
      // The submit form offers every brand and defaults to OnePlus.
      assert!(markup.contains("data-keybox=\"brand\""));
      assert!(markup.contains("<option value=\"oneplus\" selected>OnePlus</option>"));
      assert!(markup.contains("value=\"xiaomi\""));
      assert!(markup.contains("value=\"motorola\""));
      assert!(markup.contains("data-keybox-submit"));
      // The rows carry enable/disable and delete controls.
      assert!(markup.contains("data-keybox-disable=\"11\""));
      assert!(markup.contains("data-keybox-delete=\"11\""));
      assert!(markup.contains("serial 8a39be66f74c4f23ab1698bb719c8a5e"));
      // The expired row shows an expired badge.
      assert!(markup.contains("expired"));
      // The raw keybox XML is never rendered.
      assert!(!markup.contains("PRIVATE KEY"));
   }

   #[test]
   fn an_empty_panel_recommends_submitting_a_keybox() {
      let panel = KeyboxPanel {
         store_error: None,
         total:       0,
         usable:      0,
         expired:     0,
         revoked:     0,
         disabled:    0,
         keyboxes:    Vec::new(),
      };
      let markup = keyboxes("black", &panel).into_string();
      assert!(markup.contains("No usable keybox"));
      assert!(markup.contains("submit a keybox"));
      assert!(markup.contains("No keyboxes submitted yet"));
   }
}
