//! The part of `/admin/stats/pacing` for accounts X keeps refusing: how long
//! they rest, and whether they are moved to the other pool.

use maud::{
   Markup,
   html,
};

use super::{
   minute_label,
   pacing::file_note,
};
use crate::{
   api::auth::RefusedPool,
   config::RefusedAccountsConfig as Settings,
   refused_accounts::{
      self,
      RefusedPanel,
      span,
   },
   stats::Restriction,
   types::{
      AccountPool,
      MoveTo,
   },
};

/// The rests the page offers at a click, in minutes.
const REST_PRESETS: [u32; 6] = [15, 60, 120, 360, 720, 1_440];

/// Minutes an account has sat out, at the least, when it is refused for
/// the `move_after`th time in a row: its rests before that one, each twice
/// the last from two minutes up to the longest.
fn rested_before_a_move(settings: &Settings) -> u32 {
   (0..settings.move_after.saturating_sub(1))
      .map(|refusal| {
         2_u32
            .saturating_mul(1 << refusal.min(10))
            .min(settings.max_rest_mins)
      })
      .sum()
}

/// What becomes of a pool's accounts once X has refused them often enough.
fn fate(row: &RefusedPool, settings: &Settings) -> String {
   let from = match row.pool {
      "view-clean" => AccountPool::View,
      "search-pass" => AccountPool::SearchPass,
      "search" => AccountPool::Search,
      "suspended" => return "Stay: X does not let a suspended account search".to_owned(),
      _ => return "Stay: this pool is filled by hand".to_owned(),
   };
   match settings.destination(from) {
      Some(AccountPool::View) => "Moved to view-clean".to_owned(),
      Some(to) => format!("Moved to {}", to.as_str()),
      None => "Stay".to_owned(),
   }
}

fn status_card(panel: &RefusedPanel) -> Markup {
   let settings = &panel.settings;
   let census = &panel.census;
   let moving = refused_accounts::moves(settings);
   let tone = if moving { "ok" } else { "idle" };
   html! {
      div class=(format!("admin-gate-card admin-gate-card--{tone}")) {
         div class="admin-gate-header" {
            strong { "Accounts X is refusing" }
            @if moving {
               span id="refused-state" class="admin-badge admin-badge--ok" { "Moving on" }
            } @else {
               span id="refused-state" class="admin-badge admin-badge--neutral" { "Moving off" }
            }
         }
         p id="refused-headline" class="autobuy-headline" {
            (refused_accounts::describe(settings))
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Longest rest" }
               dd { (span(settings.max_rest_mins)) }
            }
            div {
               dt { "Refused before a move" }
               dd {
                  @if moving {
                     (settings.move_after) " times in a row, over at least "
                     (span(rested_before_a_move(settings)))
                  } @else {
                     "Not moved"
                  }
               }
            }
            div {
               dt { "Moved in the last hour" }
               dd {
                  (census.moved_this_hour)
                  @if moving {
                     " of " (settings.max_per_hour) " allowed"
                  }
               }
            }
            div {
               dt { "Moved since this start" }
               dd {
                  (census.moved_to_search) " to search · "
                  (census.moved_to_view) " to view-clean"
               }
            }
            div {
               dt { "Settings from" }
               dd {
                  @if let Some(at) = panel.saved_at {
                     "Saved here, " (minute_label(at))
                  } @else {
                     "Configuration file"
                  }
               }
            }
         }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th scope="col" { "Pool" }
                     th scope="col" { "Accounts" }
                     th scope="col" { "Sitting a query out" }
                     th scope="col" {
                        "Refused " (settings.move_after) " times in a row or more"
                     }
                     th scope="col" { "Those" }
                  }
               }
               tbody {
                  @for row in &census.pools {
                     tr {
                        th scope="row" { (row.pool) }
                        td { (row.accounts) }
                        td { (row.resting) }
                        td { (row.often) }
                        td { (fate(row, settings)) }
                     }
                  }
               }
            }
         }
      }
   }
}

fn number(
   name: &str,
   label: &str,
   (value, file): (u32, u32),
   (min, max): (u32, u32),
   hint: &str,
) -> Markup {
   let id = format!("refused-{name}");
   html! {
      label class="autobuy-field" for=(id) {
         span class="autobuy-label" { (label) }
         input
            id=(id)
            type="number"
            data-refused=(name)
            value=(value)
            min=(min)
            max=(max)
            step="1"
            inputmode="numeric"
            required;
         span class="autobuy-hint" { (hint) }
         (file_note(value != file, &file.to_string()))
      }
   }
}

/// Where one pool's accounts go: the pools of the other kind of work, and
/// staying.
fn destination(
   name: &str,
   label: &str,
   (chosen, file): (MoveTo, MoveTo),
   choices: &[(MoveTo, &str)],
   hint: &str,
) -> Markup {
   let id = format!("refused-{name}");
   html! {
      label class="autobuy-field" for=(id) {
         span class="autobuy-label" { (label) }
         select id=(id) data-refused=(name) {
            @for &(choice, text) in choices {
               option value=(choice.as_str()) selected[choice == chosen] { (text) }
            }
         }
         span class="autobuy-hint" { (hint) }
         (file_note(chosen != file, file.label()))
      }
   }
}

fn settings_form(panel: &RefusedPanel) -> Markup {
   let settings = &panel.settings;
   let file = &panel.file;
   html! {
      details id="refused-settings" class="admin-details" open {
         summary { "Settings — " (refused_accounts::tally(settings)) }
         div class="autobuy-form" {
            h3 class="autobuy-group" { "How long a refused account rests" }
            div class="autobuy-grid pacing-grid-2" {
               (number(
                  "max_rest_mins",
                  "Longest rest (minutes)",
                  (settings.max_rest_mins, file.max_rest_mins),
                  (Settings::MAX_REST_MINS_MIN, Settings::MAX_REST_MINS_MAX),
                  "X refuses with a bare 429: no rate-limit window, no body. The account sits that query out 2 minutes, then twice as long for each refusal in a row, up to this. One answer from X and the next refusal is the first again. 15 is X's own window, and while X is refusing a query to half or more of a pool none of its accounts rests longer than that for it.",
               ))
            }
            div class="pacing-presets" {
               span class="pacing-presets-label" { "Quick presets" }
               div class="pacing-preset-row" {
                  @for mins in REST_PRESETS {
                     @let active = settings.max_rest_mins == mins;
                     button
                        class=(if active { "admin-btn admin-btn--sm admin-btn--primary" } else { "admin-btn admin-btn--sm" })
                        type="button"
                        data-refused-rest=(mins)
                     {
                        (span(mins))
                     }
                  }
               }
            }

            h3 class="autobuy-group" { "Moving it to the other pool" }
            label class="autobuy-check autobuy-check--main" for="refused-move_enabled" {
               input
                  id="refused-move_enabled"
                  type="checkbox"
                  data-refused="move_enabled"
                  checked[settings.move_enabled];
               span {
                  strong { "Move accounts X keeps refusing" }
                  " — when ticked, an account refused often enough in a row leaves its pool for the one chosen below and is tried at the other kind of work. Unticked, it only rests. Suspended accounts and the view-pass pool always stay."
                  (file_note(
                     settings.move_enabled != file.move_enabled,
                     if file.move_enabled { "on" } else { "off" },
                  ))
               }
            }
            div class="autobuy-grid pacing-grid-3" {
               (destination(
                  "view_clean_to",
                  "view-clean accounts go to",
                  (settings.view_clean_to, file.view_clean_to),
                  &[
                     (MoveTo::SearchPass, "search-pass"),
                     (MoveTo::Search, "search (the public search pool)"),
                     (MoveTo::Off, "Stay in view-clean"),
                  ],
                  "Moved for a query only a working account is asked (TweetDetail, the profile timelines, lists, communities), and never one X has already refused search. It has to pass the search check before a visitor's search is handed to it.",
               ))
               (destination(
                  "search_pass_to",
                  "search-pass accounts go to",
                  (settings.search_pass_to, file.search_pass_to),
                  &[
                     (MoveTo::ViewClean, "view-clean"),
                     (MoveTo::Off, "Stay in search-pass"),
                  ],
                  "Moved when X keeps refusing it SearchTimeline.",
               ))
               (destination(
                  "search_to",
                  "search accounts go to",
                  (settings.search_to, file.search_to),
                  &[
                     (MoveTo::ViewClean, "view-clean"),
                     (MoveTo::Off, "Stay in search"),
                  ],
                  "The public search pool, moved when X keeps refusing it SearchTimeline.",
               ))
            }
            div class="autobuy-grid pacing-grid-3" {
               (number(
                  "move_after",
                  "Refusals in a row before a move",
                  (settings.move_after, file.move_after),
                  (Settings::MOVE_AFTER_MIN, Settings::MOVE_AFTER_MAX),
                  "With no answer from X for that query in between. The rests double, so at 6 an account has been refused over at least 62 minutes.",
               ))
               (number(
                  "min_stay_hours",
                  "Hours an account stays after a move",
                  (settings.min_stay_hours, file.min_stay_hours),
                  (Settings::MIN_STAY_HOURS_MIN, Settings::MIN_STAY_HOURS_MAX),
                  "Before it can be moved again, so an account X refuses everywhere is not passed back and forth.",
               ))
               (number(
                  "max_per_hour",
                  "Most accounts moved in an hour",
                  (settings.max_per_hour, file.max_per_hour),
                  (Settings::MAX_PER_HOUR_MIN, Settings::MAX_PER_HOUR_MAX),
                  "Both ways together. Nothing is moved either while X is refusing a query to half or more of a pool: that is X or the query, not the account.",
               ))
            }

            div class="autobuy-actions" {
               button id="refused-save" class="admin-btn admin-btn--primary" type="button" {
                  "Save"
               }
               button id="refused-discard" class="admin-btn" type="button" {
                  "Discard changes"
               }
               button
                  id="refused-reset"
                  class="admin-btn"
                  type="button"
                  disabled[panel.saved_at.is_none()]
               {
                  "Use the configuration file"
               }
               span class="admin-hint" {
                  "Saved settings apply from the next refusal and persist in Postgres across restarts over [refusedAccounts] in the configuration file. A rest already begun runs its length. Each move is listed, with the account and the query it was refused, under "
                  a href=(format!("/admin/stats/restrictions?kind={}", Restriction::Moved as i16)) {
                     "Restrictions"
                  }
                  " as \"" (Restriction::Moved.label()) "\"."
               }
            }
         }
      }
   }
}

/// The section: where the refused accounts stand, and the settings.
pub(super) fn section(panel: &RefusedPanel) -> Markup {
   html! {
      section class="admin-section" aria-labelledby="refused-section-title" {
         div class="admin-section-heading" {
            div {
               h2 id="refused-section-title" { "Accounts X keeps refusing" }
               p { "How long an account sits a query out after X refuses it, and whether one refused again and again is taken out of its pool and tried at the other kind of work: a working view account at search, a search account at views." }
            }
         }
         @if let Some(error) = panel.store_error.as_ref() {
            p class="admin-notice admin-notice--warn" {
               "The settings saved here could not be read (" (error) "), so the site is running on [refusedAccounts] from the configuration file. Reload this page to try again. Saving now replaces what was saved before."
            }
         }
         (status_card(panel))
         (settings_form(panel))
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::api::auth::RefusedCensus;

   fn panel(settings: Settings) -> RefusedPanel {
      let pools = [
         ("view-clean", 2_531, 540, 420),
         ("suspended", 8_217, 1_300, 1_186),
         ("view-pass", 275, 3, 0),
         ("search-pass", 841, 2, 1),
         ("search", 3, 0, 0),
      ]
      .map(|(pool, accounts, resting, often)| {
         RefusedPool {
            pool,
            accounts,
            resting,
            often,
         }
      })
      .to_vec();
      RefusedPanel {
         settings,
         file: Settings::default(),
         saved_at: None,
         store_error: None,
         census: RefusedCensus {
            pools,
            moved_to_search: 12,
            moved_to_view: 1,
            moved_this_hour: 7,
         },
      }
   }

   #[test]
   fn an_account_has_rested_an_hour_before_the_sixth_refusal() {
      let defaults = Settings::default();
      assert_eq!(rested_before_a_move(&defaults), 62);
      // The rests stop doubling at the longest.
      assert_eq!(
         rested_before_a_move(&Settings {
            max_rest_mins: 15,
            ..defaults
         }),
         2 + 4 + 8 + 15 + 15
      );
      assert_eq!(
         rested_before_a_move(&Settings {
            move_after: 2,
            ..defaults
         }),
         2
      );
      assert_eq!(
         rested_before_a_move(&Settings {
            move_after: 20,
            max_rest_mins: 1_440,
            ..defaults
         }),
         2 + 4 + 8 + 16 + 32 + 64 + 128 + 256 + 512 + 1_024 + 9 * 1_440
      );
   }

   #[test]
   fn the_section_shows_where_each_pool_stands_and_goes() {
      let html = section(&panel(Settings::default())).into_string();
      assert!(html.contains("id=\"refused-settings\""));
      assert!(html.contains("Moving on"));
      // What the settings come to, in the controller's words.
      assert!(html.contains(&refused_accounts::describe(&Settings::default())));
      assert!(html.contains("6 times in a row, over at least 1 hour 2 minutes"));
      assert!(html.contains("7 of 30 allowed"));
      assert!(html.contains("12 to search · 1 to view-clean"));
      assert!(html.contains("Refused 6 times in a row or more"));
      for row in [
         "<th scope=\"row\">view-clean</th><td>2531</td><td>540</td><td>420</td><td>Moved to \
          search-pass</td>",
         "<th scope=\"row\">suspended</th><td>8217</td><td>1300</td><td>1186</td><td>Stay: X does \
          not let a suspended account search</td>",
         "<th scope=\"row\">view-pass</th><td>275</td><td>3</td><td>0</td><td>Stay: this pool is \
          filled by hand</td>",
         "<th scope=\"row\">search-pass</th><td>841</td><td>2</td><td>1</td><td>Moved to \
          view-clean</td>",
         "<th scope=\"row\">search</th><td>3</td><td>0</td><td>0</td><td>Moved to view-clean</td>",
      ] {
         assert!(html.contains(row), "{row}");
      }
      // Every setting the form saves is on it once, by the name it is
      // saved under.
      for name in [
         "max_rest_mins",
         "move_enabled",
         "move_after",
         "view_clean_to",
         "search_pass_to",
         "search_to",
         "min_stay_hours",
         "max_per_hour",
      ] {
         assert_eq!(
            html.matches(&format!("data-refused=\"{name}\"")).count(),
            1,
            "{name}"
         );
      }
      assert!(html.contains(
         "id=\"refused-move_enabled\" type=\"checkbox\" data-refused=\"move_enabled\" checked"
      ));
      // Where each move can be looked up.
      assert!(html.contains("<a href=\"/admin/stats/restrictions?kind=13\">Restrictions</a>"));
      assert!(html.contains("Moved to the other pool"));
      assert!(html.contains("<option value=\"search-pass\" selected>search-pass</option>"));
      // In force from the file: nothing saved to forget, and no file notes.
      assert!(html.contains("id=\"refused-reset\" class=\"admin-btn\" type=\"button\" disabled"));
      assert!(html.contains("Configuration file"));
      assert!(!html.contains("gate-file"));
   }

   #[test]
   fn the_section_says_what_differs_from_the_file_and_what_is_off() {
      let mut shown = panel(Settings {
         max_rest_mins: 360,
         move_enabled: false,
         view_clean_to: MoveTo::Search,
         ..Settings::default()
      });
      shown.saved_at = Some(1_800_000_000);
      shown.store_error = Some("postgres: connection failed".to_owned());
      let html = section(&shown).into_string();
      assert!(html.contains("Moving off"));
      assert!(html.contains("No account is moved."));
      assert!(html.contains("<dd>Not moved</dd>"));
      assert!(html.contains("<dd>7</dd>"));
      // Nothing is moved, so every pool stays.
      assert!(!html.contains("<td>Moved to"));
      assert!(html.contains("<td>Stay</td>"));
      // The file's values, where they differ.
      for note in [
         "Configuration file: 120",
         "Configuration file: on",
         "Configuration file: search-pass",
      ] {
         assert!(html.contains(note), "{note}");
      }
      assert_eq!(html.matches("gate-file").count(), 3);
      assert!(html.contains("Saved here, "));
      assert!(!html.contains("id=\"refused-reset\" class=\"admin-btn\" type=\"button\" disabled"));
      assert!(html.contains("could not be read (postgres: connection failed)"));
      assert!(
         html
            .contains("<option value=\"search\" selected>search (the public search pool)</option>")
      );
      // The preset in force is the one marked.
      assert!(html.contains(
         "class=\"admin-btn admin-btn--sm admin-btn--primary\" type=\"button\" \
          data-refused-rest=\"360\""
      ));
   }
}
