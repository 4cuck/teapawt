//! The Search pacing page, `/admin/stats/pacing`: live per-account
//! `SearchTimeline` pacing, UTC daily caps, and warm-up ramp settings, changed
//! here without a restart.

use std::fmt::Write as _;

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::{
   api::{
      DEFAULT_NON_RESIDENTIAL_GAP_MS,
      DEFAULT_RESIDENTIAL_GAP_MS,
      DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS,
      DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS,
      FILTER_SYNC_MAX_GAP_MS,
      FilterSyncPanel,
      SEARCH_CHECK_MAX_GAP_MS,
      SearchCheckPanel,
      describe_filter_sync,
      describe_search_check,
      filter_sync_tally,
      format_gap_ms,
      format_gap_secs_input,
      search_check_tally,
      methods::{
         Group,
         OPERATIONS,
         Operation,
         PostWindow,
         RawSearches,
         SHARED_POST_WINDOW,
         SendAs,
         Verb,
      },
   },
   config::{
      SearchGateMode,
      SearchPacingConfig as Settings,
      ViewPacingConfig as ViewSettings,
   },
   graphql_methods::{
      self,
      MethodsPanel,
   },
   refused_accounts::{
      self,
      RefusedPanel,
   },
   search_gate::SearchGateStatus,
   search_pacing::{
      DAILY_CAP_MAX,
      INTERVAL_MAX,
      Panel,
      Tone,
      WARMUP_DAYS_MAX,
      WARMUP_MAX_PERCENT,
      WARMUP_MIN_PERCENT,
      format_count,
      format_interval,
      format_rate,
   },
   view_pacing::ViewPanel,
};

const fn tone_badge(tone: Tone) -> &'static str {
   match tone {
      Tone::Ok => "admin-badge admin-badge--ok",
      Tone::Warn => "admin-badge admin-badge--warn",
      Tone::Idle => "admin-badge admin-badge--neutral",
   }
}

/// The Pacing page (Search pacing + View-clean pacing + refused accounts +
/// request methods + maintenance).
pub(crate) fn pacing(
   theme: &str,
   panel: &Panel,
   view_panel: &ViewPanel,
   methods: &MethodsPanel,
   refused: &RefusedPanel,
   filter_sync: &FilterSyncPanel,
   search_check: &SearchCheckPanel,
   search_gate: &SearchGateStatus,
) -> Markup {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   frame(theme, "Pacing", "pacing", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / Pacing" }
         h1 { "Search & view-clean pacing, request mode & maintenance" }
         p { "Switch SearchTimeline live between GET (50/15m, what X's web client sends), POST (50/15m), or GET with POST as the fallback (100/15m), choose a search/API maintenance mode, configure per-account pacing, UTC daily caps, and warm-up for both search and view-clean accounts, set how fast NSFW / search-safety filters and search verification run on residential vs other proxies, set how long an account X keeps refusing rests and whether it is moved to the other pool, and choose GET, POST or both for every other GraphQL query." }
      }
      (content(panel, view_panel, methods, refused, filter_sync, search_check, search_gate, now))
   })
}

fn maintenance_card(gate: &SearchGateStatus) -> Markup {
   let tone = match gate.mode {
      SearchGateMode::AdminOnly => "bad",
      SearchGateMode::BrowserMaintenance => "warn",
      _ => "ok",
   };
   let btn_class = |mode: SearchGateMode| {
      if gate.mode == mode {
         "admin-btn admin-btn--primary"
      } else {
         "admin-btn"
      }
   };
   html! {
      div id="search-gate-card" class=(format!("admin-gate-card admin-gate-card--{tone}")) {
         div class="admin-gate-header" {
            strong { "Search & API maintenance mode" }
            div class="admin-badge-row" {
               @if gate.api_maintenance {
                  span class="admin-badge admin-badge--bad" { "All APIs: Maintenance" }
               } @else {
                  span class="admin-badge admin-badge--ok" { "API: Active" }
               }
               span class=(format!("admin-badge admin-badge--{tone}")) { (gate.mode.label()) }
            }
         }
         p class="admin-gate-detail" {
            @if gate.api_maintenance {
               strong { "HTTP APIs are restricted to administrators. All WebSockets are disabled. " }
            } @else if gate.mode == SearchGateMode::BrowserMaintenance {
               strong { "HTTP and WebSocket search require an approved account's API key. " }
            }
            @if gate.mode == SearchGateMode::AdminOnly {
               "Search maintenance mode is ON. Only authenticated administrators can search over HTTP. WebSocket search is paused for everyone."
            } @else if gate.mode == SearchGateMode::BrowserMaintenance {
               (gate.browser_maintenance_detail())
            } @else {
               "Use admin-only maintenance to debug in isolation, or configurable maintenance to require browser verification and limit HTTP and WebSocket search to approved customers."
            }
         }
         div class="admin-action-buttons" {
            @if gate.api_maintenance {
               button
                  class="admin-btn admin-btn--primary"
                  type="button"
                  data-api-maintenance="false"
               {
                  "Re-open all APIs"
               }
            } @else {
               button
                  class="admin-btn"
                  type="button"
                  data-api-maintenance="true"
               {
                  "Put all APIs in maintenance"
               }
            }
            button
               class=(btn_class(SearchGateMode::AdminOnly))
               type="button"
               data-search-gate-mode="admin_only"
            {
               "Maintenance (admin only)"
            }
            button
               class=(btn_class(SearchGateMode::BrowserMaintenance))
               type="button"
               data-search-gate-mode=(SearchGateMode::BrowserMaintenance.as_str())
               disabled[!gate.keys]
            {
               (SearchGateMode::BrowserMaintenance.label())
            }
            a class="admin-btn" href=(super::MAINTENANCE_PATH) { "Degraded search & maintenance →" }
            button
               class=(btn_class(SearchGateMode::PassOnly))
               type="button"
               data-search-gate-mode="pass_only"
            {
               "Paid pass only"
            }
            button
               class=(btn_class(SearchGateMode::Turnstile))
               type="button"
               data-search-gate-mode="turnstile"
               disabled[!gate.keys]
            {
               "Turnstile"
            }
            button
               class=(btn_class(SearchGateMode::Off))
               type="button"
               data-search-gate-mode="off"
            {
               "Off (open)"
            }
            @if gate.saved_at.is_some() {
               button id="search-gate-reset" class="admin-btn" type="button" {
                  "Use config file"
               }
            }
         }
      }
   }
}

fn content(
   panel: &Panel,
   view_panel: &ViewPanel,
   methods: &MethodsPanel,
   refused: &RefusedPanel,
   filter_sync: &FilterSyncPanel,
   search_check: &SearchCheckPanel,
   search_gate: &SearchGateStatus,
   now: i64,
) -> Markup {
   let mode = panel.settings.effective_request_mode();
   let mode_badge_class = match mode {
      crate::types::SearchRequestMode::Get => "admin-badge admin-badge--ok",
      crate::types::SearchRequestMode::Post | crate::types::SearchRequestMode::Both => {
         "admin-badge admin-badge--warn"
      },
   };
   html! {
      div id="stats-pacing" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               span class=(mode_badge_class) { (mode.badge()) }
               @if panel.settings.enabled {
                  span class="admin-badge admin-badge--ok" { "Pacing on" }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "Pacing off" }
               }
               span id="pacing-state" class=(tone_badge(panel.tone)) { (panel.state) }
               @if view_panel.settings.enabled {
                  span class="admin-badge admin-badge--ok" { "View-clean pacing on" }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "View-clean pacing off" }
               }
               span class="admin-badge admin-badge--neutral" {
                  (graphql_methods::tally(methods.verbs))
               }
               span class="admin-badge admin-badge--neutral" {
                  (refused_accounts::tally(&refused.settings))
               }
               span class="admin-badge admin-badge--neutral" {
                  (filter_sync_tally(filter_sync.settings))
               }
               span class="admin-badge admin-badge--neutral" {
                  (search_check_tally(search_check.settings))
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
         p id="pacing-status" class="admin-notice" role="status" hidden {}
         @if let Some(error) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The settings saved here could not be read (" (error) "), so the site is running on the configuration file's. Reload this page to try again. Saving now replaces what was saved before."
            }
         }
         (maintenance_card(search_gate))
         (client_card(methods))
         (raw_card(methods))
         section class="admin-section" aria-labelledby="search-pacing-section-title" {
            div class="admin-section-heading" {
               div {
                  h2 id="search-pacing-section-title" { "Search pacing (SearchTimeline)" }
                  p { "HTTP method mode, per-account spacing, UTC daily caps, and warm-up across search and search-pass accounts." }
               }
            }
            @if methods.send_as.covers("SearchTimeline") {
               (not_the_apps(if methods.raw == RawSearches::Web {
                  "Searches go out as X's Android app now, which has one way to send them (50 in 15 minutes per account). The pace set here holds for them. The request method is only for raw API searches, which still go out as the web client."
               } else {
                  "Searches go out as X's Android app now, which has one way to send them (50 in 15 minutes per account). The pace set here holds for them. The request method does not."
               }))
            }
            (status_card(panel, methods.send_as, now))
            (settings_form(panel))
         }
         section class="admin-section" aria-labelledby="view-pacing-section-title" {
            div class="admin-section-heading" {
               div {
                  h2 id="view-pacing-section-title" { "View-clean pacing (view-clean & view-pass)" }
                  p { "Per-account LRU spacing, UTC daily caps, and warm-up for non-suspended clean accounts on timelines, posts, and follows." }
               }
            }
            @if let Some(error) = &view_panel.store_error {
               p class="admin-notice admin-notice--warn" {
                  "Saved view-clean pacing settings could not be read (" (error) "), so the site is running on [viewPacing] from the configuration file."
               }
            }
            (view_status_card(view_panel, now))
            (view_settings_form(view_panel))
         }
         (filter_sync_section(filter_sync))
         (search_check_section(search_check))
         (super::refused::section(refused))
         (methods_section(methods))
      }
   }
}

fn filter_sync_section(panel: &FilterSyncPanel) -> Markup {
   let settings = panel.settings;
   let max_secs = FILTER_SYNC_MAX_GAP_MS / 1_000;
   let resi_val = format_gap_secs_input(settings.residential_gap_ms);
   let other_val = format_gap_secs_input(settings.non_residential_gap_ms);
   let resi_presets: &[(u64, &str)] = &[
      (0, "0s"),
      (500, "0.5s"),
      (1_000, "1s (default)"),
      (2_000, "2s"),
      (3_000, "3s"),
      (5_000, "5s"),
   ];
   let other_presets: &[(u64, &str)] = &[
      (1_000, "1s"),
      (2_000, "2s"),
      (3_000, "3s (default)"),
      (5_000, "5s"),
      (12_000, "12s"),
   ];
   html! {
      section class="admin-section" aria-labelledby="filter-sync-section-title" {
         div class="admin-section-heading" {
            div {
               h2 id="filter-sync-section-title" { "NSFW filter sync pacing" }
               p { "How fast teapot clears display_sensitive_media and searchSafety on newly imported or pending accounts, and when resurrecting dead ct0 cookies." }
            }
         }
         @if let Some(error) = panel.store_error.as_ref() {
            p class="admin-notice admin-notice--warn" {
               "Saved NSFW filter sync settings could not be read (" (error) "), so the site is running on the defaults (1s residential / 3s other)."
            }
         }
         div class="admin-gate-card admin-gate-card--ok" {
            div class="admin-gate-header" {
               strong { "NSFW & search-safety clearing cadence" }
               div class="admin-badge-row" {
                  span class="admin-badge admin-badge--ok" {
                     (filter_sync_tally(settings))
                  }
               }
            }
            p class="autobuy-headline" { (describe_filter_sync(settings)) }
            dl class="admin-gate-facts" {
               div {
                  dt { "Pending accounts" }
                  dd { (format_count(panel.pending as u64)) }
               }
               div {
                  dt { "Residential proxy interval" }
                  dd { (format_gap_ms(settings.residential_gap_ms)) }
               }
               div {
                  dt { "Non-residential proxy interval" }
                  dd { (format_gap_ms(settings.non_residential_gap_ms)) }
               }
               div {
                  dt { "Settings from" }
                  dd {
                     @if let Some(at) = panel.saved_at {
                        "Saved here, " (minute_label(at))
                     } @else {
                        "Compiled defaults ("
                        (format_gap_ms(DEFAULT_RESIDENTIAL_GAP_MS))
                        " / "
                        (format_gap_ms(DEFAULT_NON_RESIDENTIAL_GAP_MS))
                        ")"
                     }
                  }
               }
            }
            div class="admin-action-buttons" {
               button id="filter-sync-run" class="admin-btn" type="button" {
                  "Run sync now"
               }
            }
         }
         details id="filter-sync-settings" class="admin-details" open {
            summary {
               "Settings — "
               (format_gap_ms(settings.residential_gap_ms))
               " residential · "
               (format_gap_ms(settings.non_residential_gap_ms))
               " other"
            }
            div class="autobuy-form" {
               div class="autobuy-grid" {
                  label class="autobuy-field" for="filter-sync-residential_secs" {
                     span class="autobuy-label" { "Residential proxy interval (seconds)" }
                     input
                        id="filter-sync-residential_secs"
                        type="number"
                        min="0"
                        max=(max_secs)
                        step="0.1"
                        inputmode="decimal"
                        data-filter-sync="residential_secs"
                        value=(resi_val);
                     span class="autobuy-hint" {
                        "Minimum time from one account's NSFW clear to the next when the account routes over a sticky residential proxy. Default: 1s."
                     }
                  }
                  label class="autobuy-field" for="filter-sync-non_residential_secs" {
                     span class="autobuy-label" { "Non-residential proxy interval (seconds)" }
                     input
                        id="filter-sync-non_residential_secs"
                        type="number"
                        min="0"
                        max=(max_secs)
                        step="0.1"
                        inputmode="decimal"
                        data-filter-sync="non_residential_secs"
                        value=(other_val);
                     span class="autobuy-hint" {
                        "Minimum interval when the account uses SOCKS5, proxies.txt, or a view/tapered exit. Default: 3s."
                     }
                  }
               }
               div class="pacing-presets" {
                  span class="pacing-presets-label" { "Residential presets" }
                  div class="pacing-preset-row" {
                     @for &(ms, label) in resi_presets {
                        @let active = settings.residential_gap_ms == ms;
                        button
                           class=(if active { "admin-btn admin-btn--sm admin-btn--primary" } else { "admin-btn admin-btn--sm" })
                           type="button"
                           data-filter-sync-resi=(ms)
                        {
                           (label)
                        }
                     }
                  }
               }
               div class="pacing-presets" {
                  span class="pacing-presets-label" { "Other proxy presets" }
                  div class="pacing-preset-row" {
                     @for &(ms, label) in other_presets {
                        @let active = settings.non_residential_gap_ms == ms;
                        button
                           class=(if active { "admin-btn admin-btn--sm admin-btn--primary" } else { "admin-btn admin-btn--sm" })
                           type="button"
                           data-filter-sync-other=(ms)
                        {
                           (label)
                        }
                     }
                  }
               }
               div class="autobuy-actions" {
                  button id="filter-sync-save" class="admin-btn admin-btn--primary" type="button" {
                     "Save"
                  }
                  button id="filter-sync-discard" class="admin-btn" type="button" {
                     "Discard changes"
                  }
                  button
                     id="filter-sync-reset"
                     class="admin-btn"
                     type="button"
                     disabled[panel.saved_at.is_none()]
                  {
                     "Reset to defaults (1s / 3s)"
                  }
                  span class="admin-hint" {
                     "Saved intervals apply immediately (including to the current pass) and persist in Postgres across restarts."
                  }
               }
            }
         }
      }
   }
}

fn search_check_section(panel: &SearchCheckPanel) -> Markup {
   let settings = panel.settings;
   let max_secs = SEARCH_CHECK_MAX_GAP_MS / 1_000;
   let resi_val = format_gap_secs_input(settings.residential_gap_ms);
   let other_val = format_gap_secs_input(settings.non_residential_gap_ms);
   let resi_presets: &[(u64, &str)] = &[
      (0, "0s"),
      (500, "0.5s"),
      (1_000, "1s (default)"),
      (2_000, "2s"),
      (3_000, "3s"),
      (5_000, "5s"),
   ];
   let other_presets: &[(u64, &str)] = &[
      (1_000, "1s"),
      (2_000, "2s"),
      (3_000, "3s (default)"),
      (5_000, "5s"),
      (15_000, "15s"),
   ];
   html! {
      section class="admin-section" aria-labelledby="search-check-section-title" {
         div class="admin-section-heading" {
            div {
               h2 id="search-check-section-title" { "Search verification pacing (search_check)" }
               p { "How fast teapot runs the admission SearchTimeline probe on unverified search accounts (and recovers demoted ones). Newly created autoreg accounts that passed onboarding first_search enter verified immediately without waiting on this queue." }
            }
         }
         @if let Some(error) = panel.store_error.as_ref() {
            p class="admin-notice admin-notice--warn" {
               "Saved search verification settings could not be read (" (error) "), so the site is running on the defaults (1s residential / 3s other)."
            }
         }
         div class="admin-gate-card admin-gate-card--ok" {
            div class="admin-gate-header" {
               strong { "Search admission probe cadence" }
               div class="admin-badge-row" {
                  span class="admin-badge admin-badge--ok" {
                     (search_check_tally(settings))
                  }
               }
            }
            p class="autobuy-headline" { (describe_search_check(settings)) }
            dl class="admin-gate-facts" {
               div {
                  dt { "Unverified accounts waiting" }
                  dd { (format_count(panel.pending as u64)) }
               }
               div {
                  dt { "Residential proxy interval" }
                  dd { (format_gap_ms(settings.residential_gap_ms)) }
               }
               div {
                  dt { "Non-residential proxy interval" }
                  dd { (format_gap_ms(settings.non_residential_gap_ms)) }
               }
               div {
                  dt { "Settings from" }
                  dd {
                     @if let Some(at) = panel.saved_at {
                        "Saved here, " (minute_label(at))
                     } @else {
                        "Compiled defaults ("
                        (format_gap_ms(DEFAULT_SEARCH_CHECK_RESIDENTIAL_GAP_MS))
                        " / "
                        (format_gap_ms(DEFAULT_SEARCH_CHECK_NON_RESIDENTIAL_GAP_MS))
                        ")"
                     }
                  }
               }
            }
            div class="admin-action-buttons" {
               button id="search-check-run" class="admin-btn" type="button" {
                  "Run check now"
               }
            }
         }
         details id="search-check-settings" class="admin-details" open {
            summary {
               "Settings — "
               (format_gap_ms(settings.residential_gap_ms))
               " residential · "
               (format_gap_ms(settings.non_residential_gap_ms))
               " other"
            }
            div class="autobuy-form" {
               div class="autobuy-grid" {
                  label class="autobuy-field" for="search-check-residential_secs" {
                     span class="autobuy-label" { "Residential proxy interval (seconds)" }
                     input
                        id="search-check-residential_secs"
                        type="number"
                        min="0"
                        max=(max_secs)
                        step="0.1"
                        inputmode="decimal"
                        data-search-check="residential_secs"
                        value=(resi_val);
                     span class="autobuy-hint" {
                        "Minimum interval between SearchTimeline verification probes when the account routes over a sticky residential proxy. Default: 1s."
                     }
                  }
                  label class="autobuy-field" for="search-check-non_residential_secs" {
                     span class="autobuy-label" { "Non-residential proxy interval (seconds)" }
                     input
                        id="search-check-non_residential_secs"
                        type="number"
                        min="0"
                        max=(max_secs)
                        step="0.1"
                        inputmode="decimal"
                        data-search-check="non_residential_secs"
                        value=(other_val);
                     span class="autobuy-hint" {
                        "Minimum interval when the account uses SOCKS5, proxies.txt, or a tapered exit. Default: 3s."
                     }
                  }
               }
               div class="pacing-presets" {
                  span class="pacing-presets-label" { "Residential presets" }
                  div class="pacing-preset-row" {
                     @for &(ms, label) in resi_presets {
                        @let active = settings.residential_gap_ms == ms;
                        button
                           class=(if active { "admin-btn admin-btn--sm admin-btn--primary" } else { "admin-btn admin-btn--sm" })
                           type="button"
                           data-search-check-resi=(ms)
                        {
                           (label)
                        }
                     }
                  }
               }
               div class="pacing-presets" {
                  span class="pacing-presets-label" { "Other proxy presets" }
                  div class="pacing-preset-row" {
                     @for &(ms, label) in other_presets {
                        @let active = settings.non_residential_gap_ms == ms;
                        button
                           class=(if active { "admin-btn admin-btn--sm admin-btn--primary" } else { "admin-btn admin-btn--sm" })
                           type="button"
                           data-search-check-other=(ms)
                        {
                           (label)
                        }
                     }
                  }
               }
               div class="autobuy-actions" {
                  button id="search-check-save" class="admin-btn admin-btn--primary" type="button" {
                     "Save"
                  }
                  button id="search-check-discard" class="admin-btn" type="button" {
                     "Discard changes"
                  }
                  button
                     id="search-check-reset"
                     class="admin-btn"
                     type="button"
                     disabled[panel.saved_at.is_none()]
                  {
                     "Reset to defaults (1s / 3s)"
                  }
                  span class="admin-hint" {
                     "Saved intervals apply immediately (including to the current pass) and persist in Postgres across restarts."
                  }
               }
            }
         }
      }
   }
}

/// Which of X's clients calls go out as, a button for each. One click changes
/// it for every call from the next on, and can be taken back with another.
fn client_card(methods: &MethodsPanel) -> Markup {
   let chosen = methods.send_as;
   html! {
      div id="client-card" class="admin-gate-card admin-gate-card--ok" {
         div class="admin-gate-header" {
            strong { "Client X sees" }
            div class="admin-badge-row" {
               span class="admin-badge admin-badge--ok" { (chosen.label()) }
            }
         }
         p class="admin-gate-detail" {
            strong { (graphql_methods::describe_client(chosen)) }
            " A choice is in force from the next call on, and is kept across restarts."
         }
         div class="admin-action-buttons" {
            @for choice in SendAs::ALL {
               button
                  class=(if choice == chosen { "admin-btn admin-btn--primary" } else { "admin-btn" })
                  type="button"
                  data-send-as=(choice.as_str())
                  aria-pressed=(choice == chosen)
               {
                  (choice.label())
               }
            }
         }
         p class="autobuy-hint" {
            "As the Android app an account has 50 calls of each query in 15 minutes, and 187 of a post's page. X answers suspended accounts through it too, so those are asked first and the working ones are spared. X does not give the app a profile's number of likes and media, and profile pages leave them out. If X stops answering the app, those calls fail until the web client is chosen again: the accounts it refuses are rested for an hour, and none is taken for dead."
            @if let Some(file) = methods.file_send_as.filter(|&file| file != chosen) {
               " " (file_note(true, file.label()))
            }
         }
      }
   }
}

/// What raw searches are given, a button for each. They are the searches that
/// can go out as another client than the one chosen above.
fn raw_card(methods: &MethodsPanel) -> Markup {
   let chosen = methods.raw;
   html! {
      div id="raw-card" class="admin-gate-card admin-gate-card--ok" {
         div class="admin-gate-header" {
            strong { "Raw API searches" }
            div class="admin-badge-row" {
               span class=(if chosen == RawSearches::Off { "admin-badge admin-badge--neutral" } else { "admin-badge admin-badge--ok" }) {
                  (chosen.label())
               }
            }
         }
         p class="admin-gate-detail" {
            strong { (graphql_methods::describe_raw(chosen, methods.send_as)) }
            " A choice is in force from the next search on, and is kept across restarts."
         }
         div class="admin-action-buttons" {
            @for choice in RawSearches::ALL {
               button
                  class=(if choice == chosen { "admin-btn admin-btn--primary" } else { "admin-btn" })
                  type="button"
                  data-raw-searches=(choice.as_str())
                  aria-pressed=(choice == chosen)
               {
                  (choice.label())
               }
            }
         }
         p class="autobuy-hint" {
            "These are API searches with " code { "format=raw" } ", made by programs that read X's own JSON. As the web client they spend its search window on the same accounts that search as the app, so an account can show both."
            @if let Some(file) = methods.file_raw.filter(|&file| file != chosen) {
               " " (file_note(true, file.label()))
            }
         }
      }
   }
}

/// Said above settings that are the web client's alone, while calls they are
/// for go out as the Android app.
fn not_the_apps(text: &str) -> Markup {
   html! {
      p class="admin-notice" { (text) }
   }
}

/// One query's row: what X allows of it each way, and the verb it is sent
/// with. The `data-method-*` attributes are what `admin-stats.js` reads for
/// the presets and for the body it saves: the query's name, whether its
/// `POST` window is its own or the shared one, and the configuration file's
/// verb for it. The file's verb is not written out on the row. With every
/// query set another way it was the same note thirty-seven times, and one
/// line under the table says it once.
fn method_row(operation: &Operation, verb: Verb, in_file: Verb) -> Markup {
   let (window, post_calls) = match operation.post_window {
      PostWindow::Own(calls) => ("own", calls),
      PostWindow::Shared => ("shared", SHARED_POST_WINDOW),
   };
   html! {
      tr {
         th scope="row" { code { (operation.name) } }
         td { (operation.serves) }
         td class="admin-nowrap" {
            @match operation.get_window {
               Some(calls) => { (calls) },
               None => { "not stated" },
            }
            @if operation.get_refuses_tid {
               " "
               span
                  class="admin-badge admin-badge--warn"
                  title="X answers this GET an empty 404 when it carries a transaction id, so it is sent again without one. Its POST is answered with one."
               {
                  "404 with a transaction id"
               }
            }
         }
         td class="admin-nowrap" {
            (post_calls) " "
            @if window == "own" {
               span class="admin-badge admin-badge--ok" { "own window" }
            } @else {
               span
                  class="admin-badge admin-badge--neutral"
                  title="Every query marked shared draws its POSTs from this one window."
               {
                  "shared window"
               }
            }
         }
         td {
            select
               id=(format!("method-{}", operation.name))
               data-method-op=(operation.name)
               data-method-window=(window)
               data-method-file=(in_file.as_str())
               aria-label=(format!("How {} is sent", operation.name))
            {
               @for choice in Verb::ALL {
                  option value=(choice.as_str()) selected[choice == verb] { (choice.label()) }
               }
            }
            // The degraded search is asked of suspended accounts by a path
            // of its own, which sends a GET whatever is chosen here.
            @if crate::types::is_suspended_only(operation.name) {
               " "
               span
                  class="admin-badge admin-badge--neutral"
                  title="This query is asked of suspended accounts only, and always as a GET. The choice here does not change how it is sent."
               {
                  "always sent as GET"
               }
            }
         }
      }
   }
}

fn methods_form(methods: &MethodsPanel) -> Markup {
   html! {
      details
         id="method-settings"
         class="admin-details"
         data-method-shared-window=(SHARED_POST_WINDOW)
         open
      {
         summary {
            "Settings — " (graphql_methods::tally(methods.verbs))
         }
         div class="autobuy-form" {
            p class="autobuy-hint" {
               "X answers each of these queries either way and keeps a separate 15-minute window per account for each verb. "
               strong { "Both" }
               " uses the two: calls take POST and GET in turn, and all of them go the one way while no account has the other's window left. Each account's GET and POST windows are tracked apart, so a call is not sent on an account whose window for that verb is spent."
            }
            p class="autobuy-hint" {
               "The windows below were read from X's answers on 2026-12-15 and are X's to change. Where a query has its own POST window it is the size of its GET window. Every other query draws its POSTs from one window of "
               (SHARED_POST_WINDOW)
               " calls that all of them share, so those sent as POST spend the same calls, and one sent as POST alone is turned away once every account has spent them. Post translation draws on that window too. A choice saved here applies from the next request; SearchTimeline keeps the request mode above."
            }
            div class="pacing-presets" {
               span class="pacing-presets-label" { "Quick presets" }
               div class="pacing-preset-row" {
                  button class="admin-btn admin-btn--sm" type="button" data-method-preset="get" {
                     "All GET"
                  }
                  button class="admin-btn admin-btn--sm" type="button" data-method-preset="post" {
                     "All POST"
                  }
                  button class="admin-btn admin-btn--sm" type="button" data-method-preset="both" {
                     "All both"
                  }
                  button class="admin-btn admin-btn--sm" type="button" data-method-preset="file" {
                     "As the configuration file"
                  }
               }
            }
            // What the rows come to once one is changed; the card above says
            // what is in force.
            p id="method-summary" class="autobuy-hint" role="status" {
               "No unsaved changes."
            }
            div class="admin-table-wrap method-table-wrap" {
               table class="admin-table method-table" {
                  thead {
                     tr {
                        th scope="col" { "Operation" }
                        th scope="col" { "Serves" }
                        th scope="col" { "GET / 15 min" }
                        th scope="col" { "POST / 15 min" }
                        th scope="col" { "Sent as" }
                     }
                  }
                  @for group in Group::ALL {
                     tbody {
                        tr class="method-group" {
                           th colspan="5" scope="rowgroup" { (group.label()) }
                        }
                        @for operation in OPERATIONS.iter().filter(|operation| operation.group == group) {
                           (method_row(
                              operation,
                              methods.verbs.verb(operation.name),
                              methods.file.verb(operation.name),
                           ))
                        }
                     }
                  }
               }
            }
            div class="autobuy-actions" {
               button id="method-save" class="admin-btn admin-btn--primary" type="button" {
                  "Save request methods"
               }
               button id="method-discard" class="admin-btn" type="button" {
                  "Discard changes"
               }
               button
                  id="method-reset"
                  class="admin-btn"
                  type="button"
                  disabled[methods.saved_at.is_none()]
               {
                  "Use the configuration file"
               }
               span class="admin-hint" {
                  "Saved choices take effect on the next request and persist in Postgres across restarts over [graphqlMethods] in the configuration file."
                  // Said once here, and only while it is not what is in force.
                  @if methods.verbs != methods.file {
                     " The configuration file's choice: " (graphql_methods::tally(methods.file)) "."
                  }
               }
            }
         }
      }
   }
}

fn methods_section(methods: &MethodsPanel) -> Markup {
   let verbs = methods.verbs;
   // Two or more queries posted and nothing else, on the shared window, are
   // spending the same calls and have no other way out when they are gone.
   let tone = if verbs.only_on_the_shared_window() > 1 {
      "warn"
   } else {
      "ok"
   };
   html! {
      section class="admin-section" aria-labelledby="graphql-methods-section-title" {
         div class="admin-section-heading" {
            div {
               h2 id="graphql-methods-section-title" { "GraphQL request method (GET, POST or both)" }
               p { "The verb each query other than SearchTimeline goes out as from a cookie account. X's own web client sends them all as GET. X counts the two verbs against separate windows, and a query sent both ways has both." }
            }
         }
         @if let Some(error) = methods.store_error.as_ref() {
            p class="admin-notice admin-notice--warn" {
               "The request methods saved here could not be read (" (error) "), so the site is running on [graphqlMethods] from the configuration file. Reload this page to try again. Saving now replaces what was saved before."
            }
         }
         @if methods.send_as == SendAs::Android {
            (not_the_apps(
               "Most of these queries go out as X's Android app now, which has one way to send each. The verbs are kept for when they go out as the web client again, and still hold for the ones that do."
            ))
         }
         @if !methods.file_unknown.is_empty() {
            p class="admin-notice admin-notice--warn" {
               "[graphqlMethods] in the configuration file names operations this site does not send, and they are ignored: "
               (methods.file_unknown.join(", ")) "."
            }
         }
         div class=(format!("admin-gate-card admin-gate-card--{tone}")) {
            p id="method-headline" class="autobuy-headline" {
               (graphql_methods::describe(verbs))
            }
            dl class="admin-gate-facts" {
               div {
                  dt { "Sent as GET" }
                  dd { (verbs.count(Verb::Get)) " of " (OPERATIONS.len()) }
               }
               div {
                  dt { "Sent as POST" }
                  dd { (verbs.count(Verb::Post)) " of " (OPERATIONS.len()) }
               }
               div {
                  dt { "Sent both ways" }
                  dd { (verbs.count(Verb::Both)) " of " (OPERATIONS.len()) }
               }
               div {
                  dt { "Posting into the shared window" }
                  dd {
                     (verbs.sharing_a_window())
                     @if verbs.only_on_the_shared_window() > 0 {
                        " (" (verbs.only_on_the_shared_window()) " as POST alone)"
                     }
                  }
               }
               div {
                  dt { "Settings from" }
                  dd {
                     @if let Some(at) = methods.saved_at {
                        "Saved here, " (minute_label(at))
                     } @else {
                        "Configuration file"
                     }
                  }
               }
            }
         }
         (methods_form(methods))
      }
   }
}

fn format_minutes_input(secs: u64) -> String {
   if secs == 0 {
      return "0".to_owned();
   }
   if secs % 60 == 0 {
      return (secs / 60).to_string();
   }
   let mins = secs as f64 / 60.0;
   let formatted = format!("{mins:.2}");
   formatted
      .trim_end_matches('0')
      .trim_end_matches('.')
      .to_owned()
}

fn day0_preview(settings: &Settings, now: i64) -> String {
   if !settings.enabled {
      return "Off".to_owned();
   }
   let interval = settings.effective_min_interval_secs(now, now);
   let cap = settings.effective_daily_cap(now, now);
   match (interval > 0, cap) {
      (true, Some(cap)) => format!("≥{} · {cap}/day", format_interval(interval)),
      (true, None) => format!("≥{} · unlimited/day", format_interval(interval)),
      (false, Some(cap)) => format!("no interval · {cap}/day"),
      (false, None) => "No limits".to_owned(),
   }
}

fn mature_preview(settings: &Settings) -> String {
   if !settings.enabled {
      return "Off".to_owned();
   }
   match (settings.min_interval_secs > 0, settings.daily_cap > 0) {
      (true, true) => {
         format!(
            "≥{} · {}/day",
            format_interval(settings.min_interval_secs),
            settings.daily_cap
         )
      },
      (true, false) => format!(
         "≥{} · unlimited/day",
         format_interval(settings.min_interval_secs)
      ),
      (false, true) => format!("no interval · {}/day", settings.daily_cap),
      (false, false) => "No limits".to_owned(),
   }
}

fn live_throughput_summary(panel: &Panel) -> String {
   let est = &panel.throughput;
   if est.accounts == 0 {
      return "0 / min (no ready search accounts)".to_owned();
   }
   if !panel.settings.enabled {
      return format!(
         "{} / min (unpaced {})",
         format_rate(est.unpaced_per_min),
         panel.settings.effective_request_mode().label()
      );
   }
   format!(
      "{} / min avg · {} / min max",
      format_rate(est.active_avg_per_min),
      format_rate(est.active_max_per_min)
   )
}

fn status_card(panel: &Panel, send_as: SendAs, now: i64) -> Markup {
   let stats = panel.stats;
   let settings = &panel.settings;
   html! {
      div class=(format!("admin-gate-card admin-gate-card--{}", panel.tone.as_str())) {
         p id="pacing-headline" class="autobuy-headline" { (panel.headline) }
         dl class="admin-gate-facts" {
            div {
               dt { "Search request mode" }
               dd {
                  @if send_as.covers("SearchTimeline") {
                     "Android app"
                  } @else {
                     (settings.effective_request_mode().label())
                  }
               }
            }
            div {
               dt { "Ready search accounts" }
               dd { (format_count(stats.ready_accounts as u64)) }
            }
            div {
               dt { "Live searches / min" }
               dd { (live_throughput_summary(panel)) }
            }
            div {
               dt { "Waiting on interval" }
               dd { (stats.pacing_waiting) }
            }
            div {
               dt { "At UTC daily cap" }
               dd { (stats.daily_capped) }
            }
            div {
               dt { "In warm-up" }
               dd { (stats.warming_up) }
            }
            div {
               dt { "Searches today (UTC)" }
               dd { (format_count(stats.today_calls)) }
            }
            div {
               dt { "Day-0 effective limit" }
               dd { (day0_preview(settings, now)) }
            }
            div {
               dt { "Mature effective limit" }
               dd { (mature_preview(settings)) }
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
      }
   }
}

fn summary(settings: &Settings) -> String {
   let mode = settings.effective_request_mode().label();
   if !settings.enabled {
      return format!("Settings — {mode}, search pacing off");
   }
   let mut line = format!("Settings — {mode}, ");
   if settings.min_interval_secs > 0 {
      let _ = write!(
         line,
         "≥{} interval",
         format_interval(settings.min_interval_secs)
      );
   } else {
      line.push_str("no interval");
   }
   if settings.daily_cap > 0 {
      let _ = write!(line, ", {}/day cap", settings.daily_cap);
   } else {
      line.push_str(", no daily cap");
   }
   if settings.warmup_days > 0 {
      let pct = (settings.warmup_start_fraction * 100.0).round() as u32;
      let _ = write!(line, ", {}d warm-up from {}%", settings.warmup_days, pct);
   }
   line
}

pub(super) fn file_note(differs: bool, file: &str) -> Markup {
   html! {
      @if differs {
         span class="gate-file" { "Configuration file: " (file) }
      }
   }
}

fn switch(name: &str, (on, file): (bool, bool), title: &str, text: &str) -> Markup {
   let id = format!("pacing-{name}");
   html! {
      label class="autobuy-check autobuy-check--main" for=(id) {
         input id=(id) type="checkbox" data-pacing=(name) checked[on];
         span {
            strong { (title) }
            " — " (text)
            (file_note(on != file, if file { "on" } else { "off" }))
         }
      }
   }
}

fn number(
   name: &str,
   label: &str,
   (value, file): (u64, u64),
   (min, max): (u64, u64),
   hint: &str,
) -> Markup {
   let id = format!("pacing-{name}");
   html! {
      label class="autobuy-field" for=(id) {
         span class="autobuy-label" { (label) }
         input
            id=(id)
            type="number"
            data-pacing=(name)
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

fn estimator_card(panel: &Panel) -> Markup {
   let settings = &panel.settings;
   let est = &panel.throughput;
   let mode = settings.effective_request_mode();
   let live_accounts = panel.stats.ready_accounts;
   let calc_headline = if settings.enabled {
      format!(
         "{} / min max · {} / min avg (with 1.0x–1.4x jitter) across {} search accounts",
         format_rate(est.mature_max_per_min),
         format_rate(est.mature_sustained_per_min),
         format_count(est.accounts as u64),
      )
   } else {
      format!(
         "Pacing is OFF (unpaced ceiling: {} / min). With these settings enabled: {} / min max · {} / min avg across {} accounts.",
         format_rate(est.unpaced_per_min),
         format_rate(est.mature_max_per_min),
         format_rate(est.mature_sustained_per_min),
         format_count(est.accounts as u64),
      )
   };
   let pace_label = if settings.min_interval_secs > 0 {
      let avg_secs = (settings.min_interval_secs as f64 * 1.2).round() as u64;
      format!(
         "1 search / {} min · {} avg",
         format_interval(settings.min_interval_secs),
         format_interval(avg_secs)
      )
   } else {
      format!("No artificial wait ({})", mode.label())
   };
   let day0_label = if settings.warmup_days > 0 {
      let pct = (settings.warmup_start_fraction * 100.0).round() as u32;
      format!(
         "{} / min avg ({} max · {}% start)",
         format_rate(est.day0_avg_per_min),
         format_rate(est.day0_max_per_min),
         pct
      )
   } else {
      "Same as mature (warm-up off)".to_owned()
   };
   let day_label = format!(
      "{} / hr · {} / UTC day",
      format_rate(est.mature_per_hour),
      format_rate(est.mature_per_day)
   );
   let unpaced_label = format!("{} / min ({})", format_rate(est.unpaced_per_min), mode.label());
   let mode_badge_class = if settings.enabled {
      "admin-badge admin-badge--ok"
   } else {
      "admin-badge admin-badge--neutral"
   };
   let mode_badge_text = if settings.enabled {
      "Pacing ON"
   } else {
      "Preview · pacing OFF"
   };

   let estimator_class = if settings.enabled {
      "pacing-estimator pacing-estimator--active"
   } else {
      "pacing-estimator"
   };

   html! {
      div
         id="pacing-estimator"
         class=(estimator_class)
         data-live-accounts=(live_accounts)
      {
         div class="pacing-estimator-head" {
            div class="pacing-estimator-lead" {
               div class="pacing-estimator-title" {
                  strong { "Dynamic search capacity" }
                  span id="pacing-calc-mode-badge" class=(mode_badge_class) { (mode_badge_text) }
               }
               p id="pacing-calc-headline" class="pacing-estimator-headline" { (calc_headline) }
            }
            div class="pacing-estimator-controls" {
               label class="pacing-estimator-input" for="pacing-calc-accounts" {
                  span { "Accounts" }
                  input
                     id="pacing-calc-accounts"
                     type="number"
                     min="0"
                     max="1000000"
                     step="1"
                     inputmode="numeric"
                     value=(live_accounts)
                     data-pacing-calc="accounts";
               }
               div class="pacing-preset-row" {
                  button
                     class="admin-btn admin-btn--sm admin-btn--primary"
                     type="button"
                     data-pacing-accounts="live"
                  {
                     "Live (" (format_count(live_accounts as u64)) ")"
                  }
                  button class="admin-btn admin-btn--sm" type="button" data-pacing-accounts="5000" { "5k" }
                  button class="admin-btn admin-btn--sm" type="button" data-pacing-accounts="10000" { "10k" }
                  button class="admin-btn admin-btn--sm" type="button" data-pacing-accounts="20000" { "20k" }
               }
            }
         }
         div class="pacing-kpi-grid" {
            div class="pacing-kpi pacing-kpi--primary" {
               span class="pacing-kpi-label" { "Searches / min (max)" }
               strong id="pacing-calc-max-min" class="pacing-kpi-value" {
                  (format_rate(est.mature_max_per_min)) " / min"
               }
               span class="pacing-kpi-sub" { "At 1.0x min interval (capped by X quota)" }
            }
            div class="pacing-kpi" {
               span class="pacing-kpi-label" { "Searches / min (avg w/ jitter)" }
               strong id="pacing-calc-avg-min" class="pacing-kpi-value" {
                  (format_rate(est.mature_sustained_per_min)) " / min"
               }
               span class="pacing-kpi-sub" { "1.0x–1.4x anti-detection jitter · sustained" }
            }
            div class="pacing-kpi" {
               span class="pacing-kpi-label" { "Expected volume" }
               strong id="pacing-calc-day" class="pacing-kpi-value pacing-kpi-value--compact" {
                  (day_label)
               }
               span class="pacing-kpi-sub" { "Mature throughput across modeled accounts" }
            }
         }
         dl class="pacing-meta-grid" {
            div {
               dt { "Day-0 warm-up rate" }
               dd id="pacing-calc-day0" { (day0_label) }
            }
            div {
               dt { "Per-account pace" }
               dd id="pacing-calc-pace" { (pace_label) }
            }
            div {
               dt { "Limiting factor" }
               dd id="pacing-calc-bottleneck" { (est.bottleneck) }
            }
            div {
               dt { "Unpaced X quota ceiling" }
               dd id="pacing-calc-unpaced" { (unpaced_label) }
            }
         }
         p class="pacing-safety-note" {
            "Updates live as you edit any setting or account count above (before saving). Search accounts take turns, with pacing on or off: a search goes to the ready account that searched longest ago, so no account is asked again until every other ready account in its pool has been. Failed searches (network errors, timeouts, 4xx/5xx, or upstream faults) never reuse the same account: single-attempt HTTP, zero same-account retries, and automatic cross-bucket rest."
         }
      }
   }
}

fn settings_form(panel: &Panel) -> Markup {
   let settings = &panel.settings;
   let file = &panel.file;
   let mode = settings.effective_request_mode();
   let file_mode = file.effective_request_mode();
   let start_pct = (settings.warmup_start_fraction * 100.0).round() as u64;
   let file_start_pct = (file.warmup_start_fraction * 100.0).round() as u64;
   let mins_value = format_minutes_input(settings.min_interval_secs);
   let interval_presets: &[(u64, &str)] = &[
      (0, "Off (0 s)"),
      (15, "1 / 15 s"),
      (60, "1 / 1 min"),
      (180, "1 / 3 min"),
      (300, "1 / 5 min"),
      (600, "1 / 10 min"),
      (900, "1 / 15 min"),
   ];
   html! {
      details id="pacing-settings" class="admin-details" open {
         summary { (summary(settings)) }
         div class="autobuy-form" {
            h3 class="autobuy-group" { "SearchTimeline HTTP request mode" }
            div class="autobuy-grid" {
               label class="autobuy-field autobuy-field--wide" for="pacing-request_mode" {
                  span class="autobuy-label" { "Request method" }
                  select id="pacing-request_mode" data-pacing="request_mode" {
                     option value="get" selected[mode == crate::types::SearchRequestMode::Get] {
                        "GET — 50 calls / 15 min per account (matches desktop browser)"
                     }
                     option value="post" selected[mode == crate::types::SearchRequestMode::Post] {
                        "POST — 50 calls / 15 min per account (better responses)"
                     }
                     option value="both" selected[mode == crate::types::SearchRequestMode::Both] {
                        "GET first, POST as the fallback — 100 calls / 15 min per account (two separate rate-limit buckets: 50 GET + 50 POST)"
                     }
                  }
                  span class="autobuy-hint" {
                     "Switches SearchTimeline live between GET (50/15m, the verb X's web client sends), POST (50/15m), or GET with POST as the fallback (a search goes out as a GET, and as a POST on another account when the GET is refused, comes back empty, or no account has a GET left; the two are counted in independent per-account buckets)."
                  }
                  (file_note(mode != file_mode, file_mode.label()))
               }
            }

            (switch(
               "enabled",
               (settings.enabled, file.enabled),
               "Search pacing on",
               "off by default; when unticked, SearchTimeline uses per-account concurrency=1, strict round-robin rotation, and zero same-account failure reuse with no artificial interval or daily cap.",
            ))

            h3 class="autobuy-group" { "Per-account pace and daily cap" }
            div class="autobuy-grid pacing-grid-3" {
               label class="autobuy-field" for="pacing-min_interval_mins" {
                  span class="autobuy-label" { "Interval (minutes)" }
                  input
                     id="pacing-min_interval_mins"
                     type="number"
                     data-pacing-helper="min_interval_mins"
                     value=(mins_value)
                     min="0"
                     max="1440"
                     step="0.25"
                     inputmode="decimal";
                  span class="autobuy-hint" {
                     "Synced with seconds. Set 3 for 1/3 min (180 s) or 5 for 1/5 min (300 s)."
                  }
               }
               (number(
                  "min_interval_secs",
                  "Interval (seconds)",
                  (settings.min_interval_secs, file.min_interval_secs),
                  (0, INTERVAL_MAX),
                  "Jittered in [1.0x, 1.4x] per send. 180 s = 3m–4m 12s, 300 s = 5m–7m. 0 disables spacing.",
               ))
               (number(
                  "daily_cap",
                  "UTC daily cap (calls/day)",
                  (u64::from(settings.daily_cap), u64::from(file.daily_cap)),
                  (0, u64::from(DAILY_CAP_MAX)),
                  "Hard per-account cap per UTC day. Leave at 0 to disable daily caps.",
               ))
            }

            div class="pacing-presets" {
               span class="pacing-presets-label" { "Quick presets" }
               div class="pacing-preset-row" {
                  @for &(secs, label) in interval_presets {
                     @let active = settings.min_interval_secs == secs;
                     button
                        class=(if active { "admin-btn admin-btn--sm admin-btn--primary" } else { "admin-btn admin-btn--sm" })
                        type="button"
                        data-pacing-interval=(secs)
                     {
                        (label)
                     }
                  }
               }
            }

            h3 class="autobuy-group" { "Warm-up ramp for fresh search accounts" }
            div class="autobuy-grid pacing-grid-2" {
               (number(
                  "warmup_days",
                  "Warm-up duration (UTC days)",
                  (u64::from(settings.warmup_days), u64::from(file.warmup_days)),
                  (0, u64::from(WARMUP_DAYS_MAX)),
                  "Whole UTC days from an account's first search until it reaches full pace and daily cap. Set 0 to start at full interval.",
               ))
               (number(
                  "warmup_start_percent",
                  "Day-0 warm-up share (%)",
                  (start_pct, file_start_pct),
                  (u64::from(WARMUP_MIN_PERCENT), u64::from(WARMUP_MAX_PERCENT)),
                  "Fraction of full capacity allowed on day 0 (e.g. 15% stretches 180 s to 20 min on day 0 and scales daily cap to 15%).",
               ))
            }

            (estimator_card(panel))

            div class="autobuy-actions" {
               button id="pacing-save" class="admin-btn admin-btn--primary" type="button" { "Save settings" }
               button id="pacing-discard" class="admin-btn" type="button" { "Discard changes" }
               button
                  id="pacing-reset"
                  class="admin-btn"
                  type="button"
                  disabled[panel.saved_at.is_none()]
               {
                  "Use the configuration file"
               }
               span class="admin-hint" {
                  "Saved settings take effect immediately and persist in Postgres across restarts over [searchPacing] in the configuration file."
               }
            }
         }
      }
   }
}

fn view_summary(settings: &ViewSettings) -> String {
   if !settings.enabled {
      return "View-clean pacing — off".to_owned();
   }
   let mut line = String::from("View-clean pacing — ");
   if settings.min_interval_secs > 0 {
      let _ = write!(
         line,
         "≥{} interval",
         format_interval(settings.min_interval_secs)
      );
   } else {
      line.push_str("no interval");
   }
   if settings.daily_cap > 0 {
      let _ = write!(line, ", {}/day cap", settings.daily_cap);
   } else {
      line.push_str(", no daily cap");
   }
   if settings.warmup_days > 0 {
      let pct = (settings.warmup_start_fraction * 100.0).round() as u32;
      let _ = write!(line, ", {}d warm-up from {}%", settings.warmup_days, pct);
   }
   line
}

fn view_live_throughput_summary(panel: &ViewPanel) -> String {
   let est = &panel.throughput;
   if est.accounts == 0 {
      return "0 / min (no ready clean view accounts)".to_owned();
   }
   if !panel.settings.enabled {
      return format!("{} / min (unpaced 500/15m)", format_rate(est.unpaced_per_min));
   }
   format!(
      "{} / min avg · {} / min max",
      format_rate(est.active_avg_per_min),
      format_rate(est.active_max_per_min)
   )
}

fn view_switch(name: &str, (on, file): (bool, bool), title: &str, text: &str) -> Markup {
   let id = format!("view-pacing-{name}");
   html! {
      label class="autobuy-check autobuy-check--main" for=(id) {
         input id=(id) type="checkbox" data-view-pacing=(name) checked[on];
         span {
            strong { (title) }
            " — " (text)
            (file_note(on != file, if file { "on" } else { "off" }))
         }
      }
   }
}

fn view_number(
   name: &str,
   label: &str,
   (value, file): (u64, u64),
   (min, max): (u64, u64),
   hint: &str,
) -> Markup {
   let id = format!("view-pacing-{name}");
   html! {
      label class="autobuy-field" for=(id) {
         span class="autobuy-label" { (label) }
         input
            id=(id)
            type="number"
            data-view-pacing=(name)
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

fn view_mature_preview(settings: &ViewSettings) -> String {
   if !settings.enabled {
      return "Off".to_owned();
   }
   match (settings.min_interval_secs > 0, settings.daily_cap > 0) {
      (true, true) => {
         format!(
            "≥{} · {}/day",
            format_interval(settings.min_interval_secs),
            settings.daily_cap
         )
      },
      (true, false) => format!(
         "≥{} · unlimited/day",
         format_interval(settings.min_interval_secs)
      ),
      (false, true) => format!("no interval · {}/day", settings.daily_cap),
      (false, false) => "No limits".to_owned(),
   }
}

fn view_status_card(panel: &ViewPanel, now: i64) -> Markup {
   let stats = panel.stats;
   let settings = &panel.settings;
   let day0 = if !settings.enabled {
      "Off".to_owned()
   } else {
      let interval = settings.effective_min_interval_secs(now, now);
      let cap = settings.effective_daily_cap(now, now);
      match (interval > 0, cap) {
         (true, Some(cap)) => format!("≥{} · {cap}/day", format_interval(interval)),
         (true, None) => format!("≥{} · unlimited/day", format_interval(interval)),
         (false, Some(cap)) => format!("no interval · {cap}/day"),
         (false, None) => "No limits".to_owned(),
      }
   };
   html! {
      div class=(format!("admin-gate-card admin-gate-card--{}", panel.tone.as_str())) {
         div class="admin-gate-header" {
            strong { "View-clean pacing status" }
            span id="view-pacing-state" class=(tone_badge(panel.tone)) { (panel.state) }
         }
         p id="view-pacing-headline" class="autobuy-headline" { (panel.headline) }
         dl class="admin-gate-facts" {
            div {
               dt { "Ready clean view accounts" }
               dd {
                  (format_count(stats.ready_accounts as u64))
                  " (" (stats.public_clean) " view-clean · " (stats.view_pass) " view-pass)"
               }
            }
            div {
               dt { "Live view-clean calls / min" }
               dd { (view_live_throughput_summary(panel)) }
            }
            div {
               dt { "Waiting on interval" }
               dd { (stats.pacing_waiting) }
            }
            div {
               dt { "At UTC daily cap" }
               dd { (stats.daily_capped) }
            }
            div {
               dt { "In warm-up" }
               dd { (stats.warming_up) }
            }
            div {
               dt { "View-clean calls today (UTC)" }
               dd { (format_count(stats.today_calls)) }
            }
            div {
               dt { "Day-0 effective limit" }
               dd { (day0) }
            }
            div {
               dt { "Mature effective limit" }
               dd { (view_mature_preview(settings)) }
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
      }
   }
}

fn view_estimator_card(panel: &ViewPanel) -> Markup {
   let settings = &panel.settings;
   let est = &panel.throughput;
   let live_accounts = panel.stats.ready_accounts;
   let calc_headline = if settings.enabled {
      format!(
         "{} / min max · {} / min avg (with 1.0x–1.4x jitter) across {} clean view accounts",
         format_rate(est.mature_max_per_min),
         format_rate(est.mature_sustained_per_min),
         format_count(est.accounts as u64),
      )
   } else {
      format!(
         "View-clean pacing is OFF (unpaced ceiling: {} / min). With these settings enabled: {} / min max · {} / min avg across {} accounts.",
         format_rate(est.unpaced_per_min),
         format_rate(est.mature_max_per_min),
         format_rate(est.mature_sustained_per_min),
         format_count(est.accounts as u64),
      )
   };
   let pace_label = if settings.min_interval_secs > 0 {
      let avg_secs = (settings.min_interval_secs as f64 * 1.2).round() as u64;
      format!(
         "1 call / {} min · {} avg",
         format_interval(settings.min_interval_secs),
         format_interval(avg_secs)
      )
   } else {
      "No artificial wait (500/15m)".to_owned()
   };
   let day0_label = if settings.warmup_days > 0 {
      let pct = (settings.warmup_start_fraction * 100.0).round() as u32;
      format!(
         "{} / min avg ({} max · {}% start)",
         format_rate(est.day0_avg_per_min),
         format_rate(est.day0_max_per_min),
         pct
      )
   } else {
      "Same as mature (warm-up off)".to_owned()
   };
   let day_label = format!(
      "{} / hr · {} / UTC day",
      format_rate(est.mature_per_hour),
      format_rate(est.mature_per_day)
   );
   let unpaced_label = format!("{} / min (500/15m)", format_rate(est.unpaced_per_min));
   let mode_badge_class = if settings.enabled {
      "admin-badge admin-badge--ok"
   } else {
      "admin-badge admin-badge--neutral"
   };
   let mode_badge_text = if settings.enabled {
      "Pacing ON"
   } else {
      "Preview · pacing OFF"
   };
   let estimator_class = if settings.enabled {
      "pacing-estimator pacing-estimator--active"
   } else {
      "pacing-estimator"
   };

   html! {
      div
         id="view-pacing-estimator"
         class=(estimator_class)
         data-live-accounts=(live_accounts)
      {
         div class="pacing-estimator-head" {
            div class="pacing-estimator-lead" {
               div class="pacing-estimator-title" {
                  strong { "Dynamic view-clean capacity" }
                  span id="view-pacing-calc-mode-badge" class=(mode_badge_class) { (mode_badge_text) }
               }
               p id="view-pacing-calc-headline" class="pacing-estimator-headline" { (calc_headline) }
            }
            div class="pacing-estimator-controls" {
               label class="pacing-estimator-input" for="view-pacing-calc-accounts" {
                  span { "Accounts" }
                  input
                     id="view-pacing-calc-accounts"
                     type="number"
                     min="0"
                     max="1000000"
                     step="1"
                     inputmode="numeric"
                     value=(live_accounts)
                     data-view-pacing-calc="accounts";
               }
               div class="pacing-preset-row" {
                  button
                     class="admin-btn admin-btn--sm admin-btn--primary"
                     type="button"
                     data-view-pacing-accounts="live"
                  {
                     "Live (" (format_count(live_accounts as u64)) ")"
                  }
                  button class="admin-btn admin-btn--sm" type="button" data-view-pacing-accounts="1000" { "1k" }
                  button class="admin-btn admin-btn--sm" type="button" data-view-pacing-accounts="5000" { "5k" }
                  button class="admin-btn admin-btn--sm" type="button" data-view-pacing-accounts="10000" { "10k" }
                  button class="admin-btn admin-btn--sm" type="button" data-view-pacing-accounts="20000" { "20k" }
               }
            }
         }
         div class="pacing-kpi-grid" {
            div class="pacing-kpi pacing-kpi--primary" {
               span class="pacing-kpi-label" { "View-clean calls / min (max)" }
               strong id="view-pacing-calc-max-min" class="pacing-kpi-value" {
                  (format_rate(est.mature_max_per_min)) " / min"
               }
               span class="pacing-kpi-sub" { "At 1.0x min interval (capped by 500/15m X quota)" }
            }
            div class="pacing-kpi" {
               span class="pacing-kpi-label" { "View-clean calls / min (avg w/ jitter)" }
               strong id="view-pacing-calc-avg-min" class="pacing-kpi-value" {
                  (format_rate(est.mature_sustained_per_min)) " / min"
               }
               span class="pacing-kpi-sub" { "1.0x–1.4x anti-detection jitter · sustained" }
            }
            div class="pacing-kpi" {
               span class="pacing-kpi-label" { "Expected volume" }
               strong id="view-pacing-calc-day" class="pacing-kpi-value pacing-kpi-value--compact" {
                  (day_label)
               }
               span class="pacing-kpi-sub" { "Mature throughput across modeled clean accounts" }
            }
         }
         dl class="pacing-meta-grid" {
            div {
               dt { "Day-0 warm-up rate" }
               dd id="view-pacing-calc-day0" { (day0_label) }
            }
            div {
               dt { "Per-account pace" }
               dd id="view-pacing-calc-pace" { (pace_label) }
            }
            div {
               dt { "Limiting factor" }
               dd id="view-pacing-calc-bottleneck" { (est.bottleneck) }
            }
            div {
               dt { "Unpaced X quota ceiling" }
               dd id="view-pacing-calc-unpaced" { (unpaced_label) }
            }
         }
         p class="pacing-safety-note" {
            "Updates live as you edit any setting or account count above (before saving). Only applies to closed-to-suspended endpoints (timelines, TweetDetail, follows) across view-clean and view-pass; suspended accounts keep serving UserResultByIdQuery, MediaTimelineV2, and Retweeters unthrottled."
         }
      }
   }
}

fn view_settings_form(panel: &ViewPanel) -> Markup {
   let settings = &panel.settings;
   let file = &panel.file;
   let start_pct = (settings.warmup_start_fraction * 100.0).round() as u64;
   let file_start_pct = (file.warmup_start_fraction * 100.0).round() as u64;
   let mins_value = format_minutes_input(settings.min_interval_secs);
   let interval_presets: &[(u64, &str)] = &[
      (0, "Off (0 s)"),
      (5, "1 / 5 s"),
      (15, "1 / 15 s"),
      (30, "1 / 30 s"),
      (60, "1 / 1 min"),
      (180, "1 / 3 min"),
      (300, "1 / 5 min"),
      (600, "1 / 10 min"),
   ];
   html! {
      details id="view-pacing-settings" class="admin-details" open {
         summary { (view_summary(settings)) }
         div class="autobuy-form" {
            (view_switch(
               "enabled",
               (settings.enabled, file.enabled),
               "View-clean pacing on",
               "off by default; when ticked, view-clean and view-pass accounts use LRU spread, jittered spacing, UTC daily caps, and warm-up ramps on endpoints closed to suspended accounts.",
            ))

            h3 class="autobuy-group" { "Per-account pace and daily cap" }
            div class="autobuy-grid pacing-grid-3" {
               label class="autobuy-field" for="view-pacing-min_interval_mins" {
                  span class="autobuy-label" { "Interval (minutes)" }
                  input
                     id="view-pacing-min_interval_mins"
                     type="number"
                     data-view-pacing-helper="min_interval_mins"
                     value=(mins_value)
                     min="0"
                     max="1440"
                     step="0.25"
                     inputmode="decimal";
                  span class="autobuy-hint" {
                     "Synced with seconds. Set 0.5 for 30 s, 1 for 60 s, or 3 for 180 s."
                  }
               }
               (view_number(
                  "min_interval_secs",
                  "Interval (seconds)",
                  (settings.min_interval_secs, file.min_interval_secs),
                  (0, INTERVAL_MAX),
                  "Jittered in [1.0x, 1.4x] per call so accounts never emit a fixed cadence. 0 disables spacing.",
               ))
               (view_number(
                  "daily_cap",
                  "UTC daily cap (calls/day)",
                  (u64::from(settings.daily_cap), u64::from(file.daily_cap)),
                  (0, u64::from(DAILY_CAP_MAX)),
                  "Hard per-account view-clean call cap per UTC day. Leave at 0 to disable daily caps.",
               ))
            }

            div class="pacing-presets" {
               span class="pacing-presets-label" { "Quick presets" }
               div class="pacing-preset-row" {
                  @for &(secs, label) in interval_presets {
                     @let active = settings.min_interval_secs == secs;
                     button
                        class=(if active { "admin-btn admin-btn--sm admin-btn--primary" } else { "admin-btn admin-btn--sm" })
                        type="button"
                        data-view-pacing-interval=(secs)
                     {
                        (label)
                     }
                  }
               }
            }

            h3 class="autobuy-group" { "Warm-up ramp for fresh clean view accounts" }
            div class="autobuy-grid pacing-grid-2" {
               (view_number(
                  "warmup_days",
                  "Warm-up duration (UTC days)",
                  (u64::from(settings.warmup_days), u64::from(file.warmup_days)),
                  (0, u64::from(WARMUP_DAYS_MAX)),
                  "Whole UTC days from an account's first paced view-clean call until it reaches full pace and daily cap. Set 0 to start at full speed.",
               ))
               (view_number(
                  "warmup_start_percent",
                  "Day-0 warm-up share (%)",
                  (start_pct, file_start_pct),
                  (u64::from(WARMUP_MIN_PERCENT), u64::from(WARMUP_MAX_PERCENT)),
                  "Fraction of full capacity allowed on day 0 (e.g. 15% stretches 30 s to 3m 20s on day 0 and scales daily cap to 15%).",
               ))
            }

            (view_estimator_card(panel))

            div class="autobuy-actions" {
               button id="view-pacing-save" class="admin-btn admin-btn--primary" type="button" {
                  "Save view-clean pacing"
               }
               button id="view-pacing-discard" class="admin-btn" type="button" {
                  "Discard changes"
               }
               button
                  id="view-pacing-reset"
                  class="admin-btn"
                  type="button"
                  disabled[panel.saved_at.is_none()]
               {
                  "Use the configuration file"
               }
               span class="admin-hint" {
                  "Saved settings take effect immediately and persist in Postgres across restarts over [viewPacing] in the configuration file."
               }
            }
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::{
      api::methods::Verbs,
      config::GraphqlMethodsConfig,
      graphql_methods::tests::{
         file as methods_file,
         rig as methods_rig,
         verbs,
      },
      search_pacing::tests::{
         MemStore,
         rig,
      },
      view_pacing::ViewPacing,
   };

   const NOW: i64 = 1_800_000_090;

   /// The request methods as they stand with nothing saved.
   fn default_methods() -> MethodsPanel {
      methods_rig(MemStore::default(), &GraphqlMethodsConfig::default())
         .0
         .panel()
   }

   /// What is done with refused accounts, with nothing saved.
   fn default_refused() -> RefusedPanel {
      crate::refused_accounts::tests::rig(MemStore::default(), Default::default())
         .0
         .panel()
   }

   fn sample_gate(mode: SearchGateMode) -> SearchGateStatus {
      SearchGateStatus {
         mode,
         configured_mode: mode,
         file_mode: SearchGateMode::PassOnly,
         saved_at: None,
         store_error: None,
         keys: false,
         maintenance_public_search: true,
         maintenance_cache_only: false,
         api_maintenance: false,
         maintenance_api_accounts: Default::default(),
      }
   }

   #[tokio::test]
   async fn pacing_page_renders_disabled_by_default_and_links_in_sidebar() {
      let (controller, _, pool) = rig(MemStore::default());
      let view_controller = ViewPacing::for_tests(ViewSettings::default(), pool);
      let filter_sync = crate::api::FilterSync::in_memory().panel(4);
      let search_check = crate::api::SearchCheck::in_memory().panel(12);
      let gate = sample_gate(SearchGateMode::PassOnly);
      let markup = pacing(
         "black",
         &controller.panel(NOW),
         &view_controller.panel(NOW),
         &default_methods(),
         &default_refused(),
         &filter_sync,
         &search_check,
         &gate,
      )
      .into_string();
      assert!(!markup.contains("style=\""), "inline style");
      assert!(!markup.contains("<script>"), "inline script");
      assert!(markup.contains("data-page=\"pacing\""));
      assert!(markup.contains("id=\"stats-pacing\""));
      // The refused accounts have their section, between view-clean pacing
      // and the request methods, and their badge in the toolbar.
      let refused = markup.find("id=\"refused-settings\"").unwrap();
      assert!(markup.find("id=\"view-pacing-settings\"").unwrap() < refused);
      assert!(refused < markup.find("id=\"method-settings\"").unwrap());
      assert!(markup.contains(
         "<span class=\"admin-badge admin-badge--neutral\">Rests up to 2 hours · moves after \
          6</span>"
      ));
      assert!(markup.contains("id=\"view-pacing-settings\""));
      assert!(markup.contains("id=\"view-pacing-estimator\""));
      assert!(markup.contains("id=\"view-pacing-min_interval_mins\""));
      assert!(markup.contains("data-view-pacing-interval=\"180\""));
      assert!(markup.contains("data-view-pacing-accounts=\"20000\""));
      assert!(markup.contains("data-search-gate-mode=\"admin_only\""));
      assert!(markup.contains("<a href=\"/admin/stats/pacing\" aria-current=\"page\">Pacing</a>"));
      assert!(
         markup.contains("<span class=\"admin-badge admin-badge--neutral\">Pacing off</span>")
      );
      assert!(markup.contains("data-pacing=\"daily_cap\" value=\"0\""));
      assert!(markup.contains("id=\"pacing-estimator\""));
      assert!(markup.contains("id=\"pacing-min_interval_mins\""));
      assert!(markup.contains("data-pacing-interval=\"180\""));
      assert!(markup.contains("data-pacing-interval=\"300\""));
      assert!(markup.contains("data-pacing-accounts=\"20000\""));
      assert!(
         markup
            .contains("<button id=\"pacing-reset\" class=\"admin-btn\" type=\"button\" disabled>")
      );
   }

   #[tokio::test]
   async fn saved_override_shows_file_diff_and_enables_reset() {
      let (controller, _, pool) = rig(MemStore::default());
      let view_controller = ViewPacing::for_tests(ViewSettings::default(), pool);
      controller
         .save(Settings {
            enabled:               true,
            use_post:              false,
            request_mode:          Some(crate::types::SearchRequestMode::Both),
            min_interval_secs:     20,
            daily_cap:             300,
            warmup_days:           5,
            warmup_start_fraction: 0.2,
         })
         .await
         .unwrap();
      let filter_sync = crate::api::FilterSync::in_memory().panel(0);
      let search_check = crate::api::SearchCheck::in_memory().panel(0);
      let gate = sample_gate(SearchGateMode::AdminOnly);
      let markup = content(
         &controller.panel(NOW),
         &view_controller.panel(NOW),
         &default_methods(),
         &default_refused(),
         &filter_sync,
         &search_check,
         &gate,
         NOW,
      )
      .into_string();
      assert!(markup.contains("Search maintenance mode is ON"));
      assert!(markup.contains(
         "<span class=\"admin-badge admin-badge--warn\">GET, then POST · 100/15m</span>"
      ));
      assert!(markup.contains("<span class=\"admin-badge admin-badge--ok\">Pacing on</span>"));
      assert!(markup.contains("<span class=\"gate-file\">Configuration file: GET (50/15m)</span>"));
      assert!(markup.contains("<span class=\"gate-file\">Configuration file: off</span>"));
      assert!(markup.contains("<span class=\"gate-file\">Configuration file: 0</span>"));
      assert!(markup.contains("<button id=\"pacing-reset\" class=\"admin-btn\" type=\"button\">"));
   }

   /// The `<select>` of one operation, from its opening tag to its closing.
   fn method_select<'a>(markup: &'a str, name: &str) -> &'a str {
      let open = format!("<select id=\"method-{name}\"");
      let start = markup
         .find(&open)
         .unwrap_or_else(|| panic!("no select for {name}"));
      let end = markup[start..].find("</select>").unwrap();
      &markup[start..start + end]
   }

   /// The verb selected for one operation. Exactly one of the three is.
   fn sent_as(markup: &str, name: &str) -> Verb {
      let select = method_select(markup, name);
      let selected: Vec<Verb> = Verb::ALL
         .into_iter()
         .filter(|verb| {
            select.contains(&format!(
               "<option value=\"{}\" selected>{}</option>",
               verb.as_str(),
               verb.label()
            ))
         })
         .collect();
      assert_eq!(selected.len(), 1, "{name} has {selected:?} selected");
      assert_eq!(select.matches("<option ").count(), 3, "{name}");
      selected[0]
   }

   #[test]
   fn request_methods_list_every_query_with_its_windows_and_verb() {
      let markup = methods_section(&default_methods()).into_string();
      assert!(!markup.contains("style=\""), "inline style");
      assert!(markup.contains("id=\"method-settings\""));
      // Every query the client sends has one row, under its group.
      for operation in OPERATIONS {
         let select = method_select(&markup, operation.name);
         assert!(
            select.contains(&format!("data-method-op=\"{}\"", operation.name)),
            "{}",
            operation.name
         );
         assert!(markup.contains(&format!("<code>{}</code>", operation.name)));
      }
      assert_eq!(markup.matches("data-method-op=").count(), OPERATIONS.len());
      for group in Group::ALL {
         assert!(markup.contains(group.label()), "{}", group.label());
      }
      // Nothing saved: the list timeline alone is a POST, as before.
      assert_eq!(sent_as(&markup, "ListLatestTweetsTimeline"), Verb::Post);
      assert_eq!(sent_as(&markup, "TweetDetail"), Verb::Get);
      assert_eq!(sent_as(&markup, "UserResultByIdQuery"), Verb::Get);
      assert!(markup.contains(&format!(
         "{} queries: 1 as POST, {} as GET. POST: ListLatestTweetsTimeline.",
         OPERATIONS.len(),
         OPERATIONS.len() - 1
      )));
      assert!(markup.contains("admin-gate-card--ok"));
      // A query can be set to go out both ways, and all of them at once.
      assert!(markup.contains("data-method-preset=\"both\""));
      for preset in ["get", "post", "both", "file"] {
         assert!(
            markup.contains(&format!("data-method-preset=\"{preset}\"")),
            "{preset}"
         );
      }
      // The windows a preset reads, and the file's choice per row.
      assert!(method_select(&markup, "TweetDetail").contains("data-method-window=\"own\""));
      assert!(method_select(&markup, "Retweeters").contains("data-method-window=\"shared\""));
      assert!(
         method_select(&markup, "ListLatestTweetsTimeline").contains("data-method-file=\"post\"")
      );
      assert!(method_select(&markup, "TweetDetail").contains("data-method-file=\"get\""));
      // The two queries X refuses as a GET with a transaction id say so, and
      // each row says whether its POST window is its own.
      assert_eq!(markup.matches(">404 with a transaction id<").count(), 2);
      assert_eq!(
         markup.matches(">own window<").count() + markup.matches(">shared window<").count(),
         OPERATIONS.len()
      );
      assert_eq!(
         markup.matches(">shared window<").count(),
         OPERATIONS
            .iter()
            .filter(|operation| operation.post_window == PostWindow::Shared)
            .count()
      );
      // Nothing is saved, so there is nothing to go back from, and the file's
      // choice is the one in force: it is not said a second time.
      assert!(
         markup
            .contains("<button id=\"method-reset\" class=\"admin-btn\" type=\"button\" disabled>")
      );
      assert!(!markup.contains("The configuration file's choice"));
      assert!(!markup.contains("class=\"gate-file\""));
      // The search query is not here: its verb is the request mode.
      assert!(!markup.contains("data-method-op=\"SearchTimeline\""));
      // The degraded search goes out as a GET whatever is chosen, and its
      // two rows say so, and no other row does.
      let always = OPERATIONS
         .iter()
         .filter(|operation| crate::types::is_suspended_only(operation.name))
         .count();
      assert_eq!(always, 4);
      assert_eq!(markup.matches(">always sent as GET<").count(), always);
      for name in [
         "GlobalCommunitiesPostSearchTimeline",
         "GlobalCommunitiesLatestPostSearchTimeline",
         "ListSearch",
         "PeopleSearch",
      ] {
         let row = &markup[markup.find(&format!("<code>{name}</code>")).unwrap()..];
         let row = &row[..row.find("</tr>").unwrap()];
         assert!(row.contains(">always sent as GET<"), "{name}");
      }
   }

   #[tokio::test]
   async fn saved_request_methods_show_each_verb_and_what_shares_a_window() {
      let (controller, ..) = methods_rig(
         MemStore::default(),
         &methods_file(&["ListLatestTweetsTimeline", "NoSuchQuery"]),
      );
      controller
         .save(verbs(&["TweetDetail", "Retweeters", "MediaTimelineV2"], &[
            "Followers",
            "AudioSpaceById",
         ]))
         .await
         .unwrap();
      let markup = methods_section(&controller.panel()).into_string();

      assert_eq!(sent_as(&markup, "TweetDetail"), Verb::Post);
      assert_eq!(sent_as(&markup, "Retweeters"), Verb::Post);
      assert_eq!(sent_as(&markup, "Followers"), Verb::Both);
      assert_eq!(sent_as(&markup, "AudioSpaceById"), Verb::Both);
      assert_eq!(sent_as(&markup, "ListLatestTweetsTimeline"), Verb::Get);
      // The file's verb is kept on each row for the preset that goes back
      // to it, and is not written out on any of them.
      assert!(
         method_select(&markup, "ListLatestTweetsTimeline").contains("data-method-file=\"post\"")
      );
      assert!(method_select(&markup, "TweetDetail").contains("data-method-file=\"get\""));
      assert!(!markup.contains("Configuration file:"));
      assert!(!markup.contains("class=\"gate-file\""));
      // It is said once, under the table, while it is not what is in force.
      assert_eq!(markup.matches("The configuration file's choice").count(), 1);
      assert!(markup.contains(&format!(
         "The configuration file's choice: 1 POST · {} GET.",
         OPERATIONS.len() - 1
      )));
      // Two queries posted and nothing else spend the shared window between
      // them, with no other way out: worth a warning.
      assert!(markup.contains("admin-gate-card--warn"));
      assert!(markup.contains(
         "3 queries draw their POSTs from the one window of 187 per account per 15 minutes; 2 of \
          them have no other way out once it is spent."
      ));
      assert!(markup.contains("Saved here, "));
      assert!(markup.contains("<button id=\"method-reset\" class=\"admin-btn\" type=\"button\">"));
      // A name in the file that is no operation is pointed out.
      assert!(markup.contains("names operations this site does not send"));
      assert!(markup.contains("NoSuchQuery"));
   }

   /// Every query posted: one sentence, and no note on any of the rows. The
   /// queries on the shared window have nothing else to go on with, which
   /// is a warning. The same queries sent both ways do, and it is not.
   #[tokio::test]
   async fn every_query_one_way_is_said_once_and_both_ways_is_not_a_warning() {
      let (controller, ..) = methods_rig(MemStore::default(), &GraphqlMethodsConfig::default());
      controller.save(Verbs::all(Verb::Post)).await.unwrap();
      let markup = methods_section(&controller.panel()).into_string();
      for operation in OPERATIONS {
         assert_eq!(sent_as(&markup, operation.name), Verb::Post);
      }
      assert!(markup.contains(&format!("All {} queries go out as POST.", OPERATIONS.len())));
      assert!(markup.contains("Settings — All queries POST"));
      assert!(markup.contains("admin-gate-card--warn"));
      assert!(!markup.contains("Configuration file:"));
      assert_eq!(markup.matches("The configuration file's choice").count(), 1);

      controller.save(Verbs::all(Verb::Both)).await.unwrap();
      let markup = methods_section(&controller.panel()).into_string();
      for operation in OPERATIONS {
         assert_eq!(sent_as(&markup, operation.name), Verb::Both);
      }
      assert!(markup.contains("go out both ways, as POST and as GET in turn."));
      assert!(markup.contains("and go on as GET once it is spent."));
      assert!(markup.contains("Settings — All queries both ways"));
      assert!(markup.contains("admin-gate-card--ok"));
      assert!(!markup.contains("admin-gate-card--warn"));
   }
}
