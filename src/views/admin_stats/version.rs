//! The Android app version page, `/admin/stats/version`: the version strings
//! accounts present as X's Android app, editable live when the app updates.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::android_version::{
   IdSuggestion,
   VersionPanel,
};

/// The Android app version page.
pub(crate) fn version(theme: &str, panel: &VersionPanel) -> Markup {
   frame(theme, "App version", "version", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / App version" }
         h1 { "X Android app version" }
         p {
            "Accounts present X's Android app. Its "
            strong { "version" }
            " shows up in the "
            code { "user-agent" }
            ", the "
            code { "x-twitter-client-version" }
            " header, and the attestation "
            code { "versionNumber" }
            " — X ties these together, so an out-of-date set is a way it could tell a stale "
            "client. When the app ships a release, paste the three values here; every call from "
            "the next one on presents them, with no rebuild. Find them in the Play Store listing "
            "or a fresh capture's "
            code { "TwitterAndroid/<version> (<build>) …" }
            " user agent."
         }
      }
      (content(panel))
   })
}

fn content(panel: &VersionPanel) -> Markup {
   html! {
      div id="stats-version" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               @if panel.overridden {
                  span class="admin-badge admin-badge--ok" { "Override in force" }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "Using compiled default" }
               }
               span class="admin-badge admin-badge--neutral" { "v" (panel.version) }
            }
            div class="admin-stats-toolbar-meta" {
               @if panel.updated_at > 0 {
                  p class="admin-stats-updated" { "Saved " (minute_label(panel.updated_at)) }
               }
            }
         }
         p id="version-status" class="admin-notice" role="status" hidden {}
         @if let Some(error) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The saved version could not be read (" (error) "). Reload to try again."
            }
         }
         @if let Some(available) = &panel.available {
            p class="admin-notice admin-notice--warn" {
               "X Android " strong { (available) } " is on the Play Store, newer than the "
               (panel.version) " in force. Check for id updates below to read its query ids (X "
               "retires the old release's ids)."
            }
         }
         @if let Some(error) = &panel.id_error {
            p class="admin-notice admin-notice--warn" {
               "The last query-id check could not read the app (" (error) ")."
            }
         }
         @if let Some(suggestion) = &panel.suggestion {
            (suggestion_banner(panel, suggestion))
         }
         (editor(panel))
         (queries_section(panel))
         (preview(panel))
      }
   }
}

/// What the APK extractor found, above the forms it can fill.
fn suggestion_banner(panel: &VersionPanel, suggestion: &IdSuggestion) -> Markup {
   let names = suggestion.changes.keys().cloned().collect::<Vec<_>>().join(", ");
   html! {
      p class="admin-notice admin-notice--warn" id="version-suggestion" {
         "X Android " strong { (suggestion.version) }
         @if suggestion.newer {
            ", newer than the " (panel.version) " in force,"
         }
         " uses different ids for " strong { (suggestion.changes.len()) } " of the queries below ("
         (names) "), read from its APK " (minute_label(suggestion.seen_at)) ". A changed id means "
         "the query changed, so its variables or feature flags may have too: watch search errors "
         "after applying."
         @if panel.auto_apply_ids {
            " Suggestions are set to apply themselves."
         }
      }
   }
}

fn queries_section(panel: &VersionPanel) -> Markup {
   let suggested = panel.suggestion.as_ref();
   html! {
      section class="admin-stats-panel" id="version-queries" {
         h2 { "GraphQL query ids" }
         p class="admin-hint" {
            "X retires an app release's query ids; a stale one is answered as a bad request, and on "
            "search that reads like the account being refused. Every 6 hours the newest app is "
            "looked up on a public APK mirror, and when it is newer than the one in force its ids "
            "are read out and suggested here. The mirror is a third party and the APK's signature "
            "is not checked, so look a suggestion over before applying it. An id can also be pasted "
            "from a capture's "
            code { "/graphql/<id>/<Name>" }
            " path. Blank, or the same as the compiled default, uses the id compiled in. These save "
            "with the version above."
         }
         div class="admin-action-buttons" {
            button class="admin-btn" type="button" data-version-refresh { "Check for id updates" }
            @if let Some(suggestion) = suggested {
               button class="admin-btn admin-btn--primary" type="button" data-version-apply-ids {
                  "Apply " (suggestion.changes.len()) " suggested id(s)"
               }
            }
         }
         @if panel.id_checked_at > 0 {
            p class="admin-hint" { "Last checked " (minute_label(panel.id_checked_at)) "." }
         }
         @if panel.overridden_queries > 0 {
            p class="admin-notice admin-notice--ok" {
               (panel.overridden_queries) " query id(s) overridden."
            }
         }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th { "Operation" }
                     th { "App query" }
                     th { "Id in force" }
                     th { "Compiled default" }
                     th { "Suggested" }
                  }
               }
               tbody {
                  @for row in &panel.queries {
                     tr {
                        td { strong { (row.operation) } }
                        td { span class="admin-hint" { (row.app_query) } }
                        td {
                           input class="admin-id-input" type="text" spellcheck="false"
                              autocapitalize="off" autocomplete="off"
                              data-query-id=(row.operation) value=(row.effective_id);
                        }
                        td {
                           @if row.overridden {
                              code { (row.compiled_id) }
                           } @else {
                              span class="admin-hint" { "—" }
                           }
                        }
                        td {
                           @if let Some(id) = suggested.and_then(|found| found.changes.get(&row.operation)) {
                              code { (id) }
                           } @else {
                              span class="admin-hint" { "—" }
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

fn editor(panel: &VersionPanel) -> Markup {
   html! {
      section class="admin-stats-panel" id="version-editor" {
         h2 { "Version in force" }
         p class="admin-hint" {
            "All three come from one app release. The version code is the build number with no "
            "dots (digits only). Example for 12.54.2: version "
            code { "12.54.2-prod.01" }
            ", build "
            code { "312542001-r-01" }
            ", version code "
            code { "312542001" }
            "."
         }
         div class="admin-field-grid" {
            label class="admin-filter-field" {
               "Marketing version"
               input id="version-version" data-version="version" type="text" spellcheck="false"
                  autocapitalize="off" autocomplete="off" value=(panel.version)
                  placeholder="12.54.2-prod.01";
            }
            label class="admin-filter-field" {
               "Build (versionCode-revision)"
               input id="version-build" data-version="build" type="text" spellcheck="false"
                  autocapitalize="off" autocomplete="off" value=(panel.build)
                  placeholder="312542001-r-01";
            }
            label class="admin-filter-field" {
               "Version code (digits)"
               input id="version-version_code" data-version="version_code" type="text"
                  inputmode="numeric" spellcheck="false" autocapitalize="off" autocomplete="off"
                  value=(panel.version_code) placeholder="312542001";
            }
         }
         div class="admin-action-buttons" {
            button class="admin-btn admin-btn--primary" type="button" data-version-save { "Save version" }
            button class="admin-btn" type="button" data-version-reset
               title="Forget the override and use the version compiled into this build" {
               "Reset to compiled"
            }
         }
         p class="admin-hint" {
            "Compiled default: "
            code { (panel.compiled_version) }
            " · "
            code { (panel.compiled_build) }
            " · "
            code { (panel.compiled_version_code) }
         }
      }
   }
}

fn preview(panel: &VersionPanel) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "What accounts send" }
         p class="admin-hint" { "A sample user agent built with the version in force:" }
         pre class="admin-pre" { code { (panel.user_agent_sample) } }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::android_version::QueryRow;

   fn sample() -> VersionPanel {
      VersionPanel {
         version:               "12.54.2-prod.01".to_owned(),
         build:                 "312542001-r-01".to_owned(),
         version_code:          "312542001".to_owned(),
         compiled_version:      "12.54.2-prod.01".to_owned(),
         compiled_build:        "312542001-r-01".to_owned(),
         compiled_version_code: "312542001".to_owned(),
         overridden:            false,
         overridden_queries:    1,
         updated_at:            0,
         store_error:           None,
         available:             Some("12.55.0-prod.01".to_owned()),
         user_agent_sample:     "TwitterAndroid/12.54.2-prod.01 (312542001-r-01) SM-S928U/17 (…)"
            .to_owned(),
         queries:               vec![
            QueryRow {
               operation:    "SearchTimeline".to_owned(),
               app_query:    "SearchTimelineQuery".to_owned(),
               compiled_id:  "XuhTl7dWex5MKl7SrEotnQ".to_owned(),
               effective_id: "XuhTl7dWex5MKl7SrEotnQ".to_owned(),
               overridden:   false,
            },
            QueryRow {
               operation:    "TweetDetail".to_owned(),
               app_query:    "ConversationTimeline".to_owned(),
               compiled_id:  "n_i36wfmyYTDpaBb0V9dHA".to_owned(),
               effective_id: "aNewConversationId123".to_owned(),
               overridden:   true,
            },
         ],
         suggestion:            Some(IdSuggestion {
            version:      "12.55.0-prod.01".to_owned(),
            build:        "312550001-r-01".to_owned(),
            version_code: "312550001".to_owned(),
            changes:      [("SearchTimeline".to_owned(), "aSuggestedSearchId1234".to_owned())]
               .into_iter()
               .collect(),
            seen_at:      1_798_100_000,
            newer:        true,
         }),
         auto_apply_ids:        false,
         id_error:              None,
         id_checked_at:         1_798_100_000,
      }
   }

   #[test]
   fn version_page_renders_fields_and_sidebar_link() {
      let markup = version("black", &sample()).into_string();
      assert!(markup.contains("data-page=\"version\""));
      assert!(markup.contains("id=\"stats-version\""));
      assert!(markup.contains(
         "<a href=\"/admin/stats/version\" aria-current=\"page\">App version</a>"
      ));
      assert!(markup.contains("data-version=\"version\""));
      assert!(markup.contains("data-version=\"build\""));
      assert!(markup.contains("data-version=\"version_code\""));
      assert!(markup.contains("data-version-save"));
      assert!(markup.contains("data-version-reset"));
      // The current values prefill the inputs.
      assert!(markup.contains("value=\"12.54.2-prod.01\""));
      assert!(markup.contains("TwitterAndroid/12.54.2-prod.01"));
      // The query id table lets each operation's id be edited.
      assert!(markup.contains("data-query-id=\"SearchTimeline\""));
      assert!(markup.contains("value=\"XuhTl7dWex5MKl7SrEotnQ\""));
      // An overridden query shows its compiled default beside the override.
      assert!(markup.contains("data-query-id=\"TweetDetail\""));
      assert!(markup.contains("n_i36wfmyYTDpaBb0V9dHA"));
      assert!(markup.contains("aNewConversationId123"));
      // A newer Play Store version is surfaced as an alert.
      assert!(markup.contains("12.55.0-prod.01"));
      // The APK extractor's suggestion is shown with a check and apply control.
      assert!(markup.contains("id=\"version-suggestion\""));
      assert!(markup.contains("data-version-refresh"));
      assert!(markup.contains("data-version-apply-ids"));
      assert!(markup.contains("aSuggestedSearchId1234"));
   }
}
