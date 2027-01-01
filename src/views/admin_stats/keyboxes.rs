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
   minute_label_text,
};
use crate::{
   api::attestation::Brand,
   keyboxes::{
      KeyboxPanel,
      KeyboxQuery,
      KeyboxRow,
   },
};

/// The Android keyboxes page.
pub(crate) fn keyboxes(theme: &str, panel: &KeyboxPanel, query: &KeyboxQuery) -> Markup {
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
      (content(panel, query, now))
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

fn content(panel: &KeyboxPanel, query: &KeyboxQuery, now: i64) -> Markup {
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
               @if panel.hardware > 0 {
                  span class="admin-badge admin-badge--ok" { (panel.hardware) " hardware" }
               }
               @if panel.rkp > 0 {
                  span class="admin-badge admin-badge--neutral" { (panel.rkp) " RKP" }
               }
               @if panel.autoreg_only > 0 {
                  span class="admin-badge admin-badge--warn" { (panel.autoreg_only) " autoreg-only" }
               }
               @if panel.disabled > 0 {
                  span class="admin-badge admin-badge--neutral" { (panel.disabled) " disabled" }
               }
               @if panel.refused > 0 {
                  span class="admin-badge admin-badge--bad" { (panel.refused) " refused" }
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
         @if !panel.brands.is_empty() {
            div class="admin-badge-row" {
               @let all_q = KeyboxQuery { brand: None, page: 1, ..query.clone() };
               a class=(if query.brand.is_none() { "admin-badge admin-badge--ok" } else { "admin-badge admin-badge--neutral" })
                 href=(all_q.to_uri("/admin/stats/keyboxes", Some(1))) {
                  "All brands (" (panel.total) ")"
               }
               @for bs in &panel.brands {
                  @let active = query.brand.as_deref() == Some(bs.brand.as_str());
                  @let bq = KeyboxQuery { brand: Some(bs.brand.clone()), page: 1, ..query.clone() };
                  @let cls = if active {
                     "admin-badge admin-badge--ok"
                  } else if bs.usable > 0 {
                     "admin-badge admin-badge--neutral"
                  } else {
                     "admin-badge admin-badge--warn"
                  };
                  a class=(cls) href=(bq.to_uri("/admin/stats/keyboxes", Some(1)))
                    title=(format!("{} hardware · {} RKP", bs.hardware, bs.rkp)) {
                     (bs.label) ": " (bs.usable) "/" (bs.total)
                  }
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
         (keyboxes_table(panel, query))
      }
   }
}

/// The submit form: pick a brand, paste a keybox XML, or upload files/folder/archive in chunks.
fn submit_card() -> Markup {
   html! {
      section class="admin-stats-panel" id="keybox-submit" {
         h2 { "Submit a keybox" }
         p class="admin-hint" {
            "Paste an "
            code { "AndroidAttestation" }
            " keybox XML (an EC private key and its certificate chain). Leave the brand on "
            strong { "Auto-detect" }
            " to inspect the XML and certificate DER automatically, or pick a specific brand override. "
            "The XML holds a private key and is never shown again after submit; the leaf's expiry "
            "and Google revocation status are detected automatically."
         }
         div class="admin-field-grid" {
            label class="admin-filter-field" {
               "Device brand"
               select id="keybox-brand" data-keybox="brand" {
                  option value="auto" selected { "Auto-detect (recommended)" }
                  @for brand in Brand::ALL {
                     option value=(brand.as_str()) { (brand.label()) }
                  }
               }
            }
         }
         label class="admin-filter-field" {
            "Keybox XML"
            textarea id="keybox-xml" data-keybox="xml" rows="6" spellcheck="false"
               autocapitalize="off" autocomplete="off"
               placeholder="<?xml version=\"1.0\"?><AndroidAttestation>…</AndroidAttestation>" {}
         }
         div class="admin-action-buttons" {
            button class="admin-btn admin-btn--primary" type="button" data-keybox-submit { "Submit keybox" }
         }
         hr style="border:none;border-top:1px solid var(--admin-border);margin:16px 0 12px;";
         h3 style="margin:0 0 4px;" { "Bulk upload (files, folder, or archive)" }
         p class="admin-hint" {
            "Supports multi-file selection, an entire folder (even 100k+ files — streamed in safe "
            "400-file batches with live progress), or a single compressed archive ("
            code { ".tar" } ", " code { ".tar.gz" } ", " code { ".tgz" } ", " code { ".tar.zst" }
            " up to 3 GB). Tip: for 150k+ keyboxes, packing with "
            code { "tar -czf keyboxes.tar.gz Folder/" }
            " uploads in one fast request."
         }
         div class="admin-field-grid" {
            label class="admin-filter-field" {
               "Keybox files (.xml)"
               input id="keybox-files" type="file" multiple
                  accept=".xml,.txt,text/xml,application/xml" {}
            }
            label class="admin-filter-field" {
               "Or entire keybox folder"
               input id="keybox-folder" type="file" webkitdirectory directory multiple {}
            }
            label class="admin-filter-field" {
               "Or compressed archive (.tar / .tar.gz / .tar.zst)"
               input id="keybox-archive" type="file"
                  accept=".tar,.gz,.tgz,.zst,.xml,application/x-tar,application/gzip,application/zstd" {}
            }
         }
         div class="admin-action-buttons" {
            button class="admin-btn admin-btn--primary" type="button" data-keybox-bulk {
               "Upload selected files / folder"
            }
            button class="admin-btn admin-btn--primary" type="button" data-keybox-archive {
               "Upload archive"
            }
            button class="admin-btn admin-btn--danger" type="button" data-keybox-cancel hidden {
               "Cancel upload"
            }
            span id="keybox-files-count" class="admin-hint" {}
         }
      }
   }
}

fn keybox_row(row: &KeyboxRow) -> Markup {
   let (badge_class, badge_text) = status(row);
   let kind_cls = if row.kind == "hardware" {
      "admin-badge admin-badge--ok"
   } else {
      "admin-badge admin-badge--neutral"
   };
   // Detail that used to take a second line now lives in a hover title, so each
   // keybox is a single dense row (operators run 40+ at a time).
   let id_serial = format!("id {} · serial {}", row.id, row.fingerprint);
   let enrol = format!(
      "enrol ok {} · 429 {} · refused {}",
      row.enrolments_ok, row.enrolments_rate_limited, row.enrolments_refused
   );
   html! {
      tr {
         td title=(id_serial) {
            strong { (row.brand_label) }
            " "
            span class=(kind_cls) { (row.kind_label) }
            @if row.autoreg_only {
               " "
               span class="admin-badge admin-badge--warn" { "autoreg" }
            }
         }
         td title=(enrol) {
            span class=(badge_class) { (badge_text) }
            @if row.cooldown_secs > 0 {
               " "
               span class="admin-badge admin-badge--warn" { (row.cooldown_secs) "s" }
            }
         }
         td title=(minute_label_text(row.expiry)) { (expiry_label(row)) }
         td { (minute_label(row.added_at)) }
         td {
            div class="admin-action-buttons" {
               @if row.enabled {
                  button class="admin-btn" type="button" data-keybox-disable=(row.id) { "Disable" }
               } @else {
                  button class="admin-btn admin-btn--primary" type="button" data-keybox-enable=(row.id) { "Enable" }
               }
               @if row.autoreg_only {
                  button class="admin-btn" type="button" data-keybox-role=(row.id) data-autoreg-only="false" { "Share" }
               } @else {
                  button class="admin-btn" type="button" data-keybox-role=(row.id) data-autoreg-only="true" { "Reserve" }
               }
               @if row.refused || row.cooldown_secs > 0 {
                  button class="admin-btn admin-btn--primary" type="button" data-keybox-reset=(row.id) { "Retry" }
               }
               button class="admin-btn admin-btn--danger" type="button" data-keybox-delete=(row.id) { "Delete" }
            }
         }
      }
   }
}

fn pagination_bar(panel: &KeyboxPanel, query: &KeyboxQuery) -> Markup {
   let shown = panel.keyboxes.len();
   let start = if shown == 0 {
      0
   } else {
      (panel.page - 1) * panel.per_page + 1
   };
   let end = if shown == 0 { 0 } else { start + shown - 1 };

   html! {
      div class="admin-pagination-bar" {
         div class="admin-result-summary" {
            @if panel.total_filtered == 0 {
               span { "0 matching keyboxes" }
            } @else {
               span {
                  "Showing " (start) "–" (end) " of " (panel.total_filtered) " keybox"
                  @if panel.total_filtered != 1 { "es" }
               }
               span class="admin-cursor-tag" {
                  "Page " (panel.page) " / " (panel.total_pages)
               }
            }
         }
         @if panel.total_pages > 1 {
            div class="admin-pagination-links" {
               @if panel.page > 1 {
                  a class="admin-pagination" href=(query.to_uri("/admin/stats/keyboxes", Some(1))) {
                     "« First"
                  }
                  a class="admin-pagination" href=(query.to_uri("/admin/stats/keyboxes", Some(panel.page - 1))) {
                     "← Previous"
                  }
               }
               @if panel.page < panel.total_pages {
                  a class="admin-pagination" href=(query.to_uri("/admin/stats/keyboxes", Some(panel.page + 1))) {
                     "Next →"
                  }
                  a class="admin-pagination" href=(query.to_uri("/admin/stats/keyboxes", Some(panel.total_pages))) {
                     "Last »"
                  }
               }
            }
         }
      }
   }
}

fn keyboxes_table(panel: &KeyboxPanel, query: &KeyboxQuery) -> Markup {
   let sel_brand = query.brand.as_deref().unwrap_or("");
   let sel_kind = query.kind.as_deref().unwrap_or("");
   let sel_status = query.status.as_deref().unwrap_or("");
   let sel_q = query.q.as_deref().unwrap_or("");

   html! {
      section class="admin-stats-panel" {
         h2 { "Submitted keyboxes" }
         p class="admin-hint" {
            "A keybox is used only while it is enabled, unexpired, and not on Google's attestation "
            "revocation list. Accounts are spread across the usable keyboxes, so each account "
            "attests cleanly without scanning or rendering the whole pool."
         }
         form id="keybox-filters" class="admin-filter-form" method="get" action="/admin/stats/keyboxes" {
            label class="admin-filter-field" {
               "Brand"
               select name="brand" id="keybox-filter-brand" {
                  option value="" selected[sel_brand.is_empty()] { "All brands" }
                  @for b in Brand::ALL {
                     option value=(b.as_str()) selected[sel_brand == b.as_str()] { (b.label()) }
                  }
               }
            }
            label class="admin-filter-field" {
               "Kind"
               select name="kind" id="keybox-filter-kind" {
                  option value="" selected[sel_kind.is_empty()] { "All kinds" }
                  option value="hardware" selected[sel_kind == "hardware"] { "Hardware" }
                  option value="rkp" selected[sel_kind == "rkp"] { "RKP" }
               }
            }
            label class="admin-filter-field" {
               "Status"
               select name="status" id="keybox-filter-status" {
                  option value="" selected[sel_status.is_empty()] { "All statuses" }
                  option value="active" selected[sel_status == "active"] { "Active (usable)" }
                  option value="disabled" selected[sel_status == "disabled"] { "Disabled" }
                  option value="expired" selected[sel_status == "expired"] { "Expired" }
                  option value="revoked" selected[sel_status == "revoked"] { "Revoked" }
                  option value="refused" selected[sel_status == "refused"] { "Refused by X" }
               }
            }
            label class="admin-filter-field" {
               "Serial / ID"
               input type="search" name="q" id="keybox-filter-q" value=(sel_q)
                  placeholder="hex serial or id" {}
            }
            label class="admin-filter-field" {
               "Per page"
               select name="per_page" id="keybox-filter-per-page" {
                  @for pp in [50_usize, 100, 200] {
                     option value=(pp) selected[panel.per_page == pp] { (pp) }
                  }
               }
            }
            div class="admin-action-buttons" {
               button class="admin-btn admin-btn--primary" type="submit" { "Filter" }
               a class="admin-btn" href="/admin/stats/keyboxes" { "Reset" }
            }
         }
         div class="admin-action-buttons"
             data-keybox-filtered-count=(panel.total_filtered)
             data-keybox-brand=(sel_brand)
             data-keybox-kind=(sel_kind)
             data-keybox-status=(sel_status)
             data-keybox-q=(sel_q) {
            button class="admin-btn" type="button" data-keybox-bulk-action="enable" {
               "Enable matching (" (panel.total_filtered) ")"
            }
            button class="admin-btn" type="button" data-keybox-bulk-action="disable" {
               "Disable matching (" (panel.total_filtered) ")"
            }
            button class="admin-btn" type="button" data-keybox-bulk-action="reset" {
               "Reset cooldowns"
            }
            button class="admin-btn admin-btn--danger" type="button" data-keybox-bulk-action="prune_dead" {
               "Prune expired/revoked/refused"
            }
            button class="admin-btn admin-btn--danger" type="button" data-keybox-bulk-action="delete" {
               "Delete matching (" (panel.total_filtered) ")"
            }
         }
         (pagination_bar(panel, query))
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
                           @if panel.total == 0 {
                              "No keyboxes submitted yet. Paste one above to give every Android account "
                              "a valid "
                              code { "x-attest-token" }
                              "."
                           } @else {
                              "No keyboxes match the current filter."
                           }
                        }
                     }
                  }
               }
            }
         }
         (pagination_bar(panel, query))
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn sample_panel() -> KeyboxPanel {
      KeyboxPanel {
         store_error:    None,
         total:          2,
         usable:         1,
         hardware:       0,
         rkp:            2,
         autoreg_only:   0,
         expired:        1,
         revoked:        0,
         disabled:       0,
         refused:        0,
         page:           1,
         per_page:       50,
         total_filtered: 2,
         total_pages:    1,
         brands:         vec![],
         keyboxes:       vec![
            KeyboxRow {
               id:                      11,
               brand:                   "oneplus".to_owned(),
               brand_label:             "OnePlus".to_owned(),
               kind:                    "rkp".to_owned(),
               kind_label:              "RKP".to_owned(),
               fingerprint:             "8a39be66f74c4f23ab1698bb719c8a5e".to_owned(),
               expiry:                  1_798_000_000,
               expires_in_days:         42,
               expired:                 false,
               enabled:                 true,
               autoreg_only:            false,
               revoked:                 false,
               refused:                 false,
               usable:                  true,
               cooldown_secs:           0,
               enrolments_ok:           0,
               enrolments_refused:      0,
               enrolments_rate_limited: 0,
               note:                    String::new(),
               added_at:                1_700_000_050,
            },
            KeyboxRow {
               id:                      12,
               brand:                   "xiaomi".to_owned(),
               brand_label:             "Xiaomi".to_owned(),
               kind:                    "rkp".to_owned(),
               kind_label:              "RKP".to_owned(),
               fingerprint:             "deadbeef".to_owned(),
               expiry:                  1_600_000_000,
               expires_in_days:         -5,
               expired:                 true,
               enabled:                 true,
               autoreg_only:            false,
               revoked:                 false,
               refused:                 false,
               usable:                  false,
               cooldown_secs:           0,
               enrolments_ok:           0,
               enrolments_refused:      0,
               enrolments_rate_limited: 0,
               note:                    String::new(),
               added_at:                1_600_000_000,
            },
         ],
      }
   }

   #[test]
   fn keyboxes_page_renders_form_rows_and_sidebar_link() {
      let markup = keyboxes("black", &sample_panel(), &KeyboxQuery::default()).into_string();
      assert!(markup.contains("data-page=\"keyboxes\""));
      assert!(markup.contains("id=\"stats-keyboxes\""));
      assert!(
         markup.contains(
            "<a href=\"/admin/stats/keyboxes\" aria-current=\"page\">Android keyboxes</a>"
         )
      );
      // The submit form defaults to Auto-detect and offers every brand.
      assert!(markup.contains("data-keybox=\"brand\""));
      assert!(markup.contains("<option value=\"auto\" selected>Auto-detect (recommended)</option>"));
      assert!(markup.contains("value=\"oneplus\""));
      assert!(markup.contains("value=\"xiaomi\""));
      assert!(markup.contains("value=\"motorola\""));
      assert!(markup.contains("data-keybox-submit"));
      assert!(markup.contains("id=\"keybox-folder\""));
      assert!(markup.contains("id=\"keybox-archive\""));
      assert!(markup.contains("data-keybox-bulk-action=\"prune_dead\""));
      // The rows carry enable/disable and delete controls.
      assert!(markup.contains("data-keybox-disable=\"11\""));
      assert!(markup.contains("data-keybox-delete=\"11\""));
      assert!(markup.contains("serial 8a39be66f74c4f23ab1698bb719c8a5e"));
      // The expired row shows an expired badge and plain-text title (no nested <time> HTML).
      assert!(markup.contains("expired"));
      assert!(!markup.contains("title=\"<time"));
      assert!(markup.contains("\">in 42 days</td>"));
      // The raw keybox XML is never rendered.
      assert!(!markup.contains("PRIVATE KEY"));
   }

   #[test]
   fn an_empty_panel_recommends_submitting_a_keybox() {
      let panel = KeyboxPanel {
         store_error:    None,
         total:          0,
         usable:         0,
         hardware:       0,
         rkp:            0,
         autoreg_only:   0,
         expired:        0,
         revoked:        0,
         disabled:       0,
         refused:        0,
         page:           1,
         per_page:       50,
         total_filtered: 0,
         total_pages:    1,
         brands:         vec![],
         keyboxes:       Vec::new(),
      };
      let markup = keyboxes("black", &panel, &KeyboxQuery::default()).into_string();
      assert!(markup.contains("No usable keybox"));
      assert!(markup.contains("submit a keybox"));
      assert!(markup.contains("No keyboxes submitted yet"));
   }
}
