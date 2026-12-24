//! The first-search experiment page, `/admin/stats/first-search`: a toggle and
//! a `query_source` to force on every app search.

use maud::{
   Markup,
   html,
};

use super::frame;
use crate::api::first_search::{
   FirstSearchPanel,
   SOURCES,
};

/// The first-search experiment page.
pub(crate) fn first_search(theme: &str, panel: &FirstSearchPanel) -> Markup {
   frame(theme, "First search", "first-search", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / Experiments" }
         h1 { "First-search experiment" }
         p {
            "X's Android app tags each search with a "
            code { "query_source" }
            " saying where it came from. teapot sends "
            code { "typed_query" }
            ". Turn this on to send "
            strong { "every" }
            " app search with another one, and watch the search stats for any difference. It only "
            "changes searches that go out as the Android app."
         }
         p {
            "X's own "
            code { "first_search" }
            " endpoint cannot be used for searching: it is the last step of signing up, needs that "
            "signup's tokens, and answers with a redirect to an ordinary "
            code { "typed_query" }
            " search instead of posts."
         }
      }
      (content(panel))
   })
}

fn content(panel: &FirstSearchPanel) -> Markup {
   html! {
      div id="stats-first-search" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               @if panel.enabled {
                  span class="admin-badge admin-badge--ok" { "On" }
                  span class="admin-badge admin-badge--neutral" { "query_source=" (panel.source) }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "Off" }
               }
            }
         }
         p id="first-search-status" class="admin-notice" role="status" hidden {}
         @if let Some(error) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The saved experiment could not be read (" (error) "). Reload to try again."
            }
         }
         section class="admin-stats-panel" id="first-search-settings" {
            h2 { "Experiment" }
            div class="admin-field-grid" {
               label class="admin-filter-field" {
                  "State"
                  select id="first-search-enabled" data-first-search="enabled" {
                     option value="on" selected[panel.enabled] { "On — force one source on every app search" }
                     option value="off" selected[!panel.enabled] { "Off — each search keeps its own source" }
                  }
               }
               label class="admin-filter-field" {
                  "Query source"
                  select id="first-search-source" data-first-search="source" {
                     @for &(source, about) in SOURCES {
                        option value=(source) selected[panel.source == source] { (source) " — " (about) }
                     }
                  }
               }
            }
            div class="admin-action-buttons" {
               button class="admin-btn admin-btn--primary" type="button" data-first-search-save { "Save" }
            }
            p class="admin-hint" {
               "Experimental: this changes what X is told about where a search came from, not the "
               "query or its results. Off by default."
            }
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn the_experiment_page_offers_the_toggle_and_every_source() {
      let markup = first_search("black", &FirstSearchPanel {
         enabled:     true,
         source:      "typeahead_click".to_owned(),
         store_error: None,
      })
      .into_string();
      assert!(markup.contains("data-page=\"first-search\""));
      assert!(markup.contains(
         "<a href=\"/admin/stats/first-search\" aria-current=\"page\">First search</a>"
      ));
      assert!(markup.contains("data-first-search-save"));
      // Every offered source is in the select, and the chosen one is selected.
      for (source, _) in SOURCES {
         assert!(markup.contains(&format!("<option value=\"{source}\"")), "{source}");
      }
      assert!(markup.contains("<option value=\"typeahead_click\" selected"));
      assert!(markup.contains("query_source=typeahead_click"));
   }
}
