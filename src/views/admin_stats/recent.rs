//! The Recently Imported Accounts page, `/admin/stats/recent`: reverse
//! import-order cohort view with live survival metrics, proxy breakdown,
//! import-batch tracking, and inline repair/probe actions.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   kind_label,
   minute_label,
   pool_badge_class,
};
use crate::{
   routes::{
      AccountHealthBucket,
      BatchSummaryRow,
      CohortSummary,
      ProxyBreakdownRow,
      RECENT_PATH,
      RecentAccountRow,
      RecentAccountsPageData,
      RecentAccountsQuery,
      RecentScope,
   },
   types::SessionKind,
   utils::formatters::format_with_commas,
};

const SCOPES: [(RecentScope, &str); 6] = [
   (RecentScope::Count(50), "Latest 50"),
   (RecentScope::Count(100), "Latest 100"),
   (RecentScope::Count(250), "Latest 250"),
   (RecentScope::Count(500), "Latest 500"),
   (RecentScope::Count(1000), "Latest 1,000"),
   (RecentScope::All, "All"),
];

const STATUS_CHIPS: [(&str, &str); 12] = [
   ("healthy", "Healthy"),
   ("selling", "For sale"),
   ("reserve", "Reserve"),
   ("sold", "Sold"),
   ("awaiting", "Awaiting verify"),
   ("degraded", "Degraded"),
   ("demoted", "Demoted"),
   ("suspended", "Suspended"),
   ("ct0_dead", "Stale ct0"),
   ("dead", "Rejected / retired"),
   ("no_ct0", "No ct0"),
   ("not_loaded", "Not loaded"),
];

const SOURCES: [(&str, &str); 7] = [
   ("autoreg", "Autoreg"),
   ("manual", "Manual (/admin/import)"),
   ("autobuy", "Auto-buy"),
   ("x-login", "X Login"),
   ("cli", "CLI (import-accounts)"),
   ("import", "Other import"),
   ("legacy", "Legacy / pre-tracking"),
];

const POOLS: [(&str, &str); 12] = [
   ("search", "Public search"),
   ("search-pass", "Search-pass"),
   ("view-clean", "Public view-clean"),
   ("view-pass", "View-pass (search-pass only)"),
   ("view", "View (all)"),
   ("reserve", "Reserve (untouched)"),
   ("selling", "For sale (selling)"),
   ("selling-suspended", "For sale (suspended)"),
   ("sold", "Sold"),
   ("demoted", "Demoted from search"),
   ("ct0_dead", "Stale ct0 pool"),
   ("rejected", "Rejected pool"),
];

fn fmt_usize(value: usize) -> String {
   format_with_commas(i64::try_from(value).unwrap_or(i64::MAX))
}

fn fmt_i64(value: i64) -> String {
   format_with_commas(value)
}

fn source_label(source: &str) -> &str {
   match source {
      "autoreg" => "autoreg",
      "manual" => "manual",
      "autobuy" => "auto-buy",
      "x-login" => "x-login",
      "cli" => "cli",
      "import" => "import",
      other => other,
   }
}

fn source_badge_class(source: &str) -> &'static str {
   match source {
      "autoreg" | "autobuy" => "admin-badge admin-badge--search",
      "x-login" => "admin-badge admin-badge--view",
      "manual" => "admin-badge admin-badge--ok",
      _ => "admin-badge admin-badge--neutral",
   }
}

fn status_chip_count(summary: &CohortSummary, key: &str) -> usize {
   match key {
      "healthy" => summary.healthy,
      "selling" => summary.selling,
      "reserve" => summary.reserve,
      "sold" => summary.sold,
      "non_operational" => summary.non_operational(),
      "awaiting" => summary.awaiting_verify,
      "degraded" => summary.degraded,
      "demoted" => summary.flag_demoted,
      "suspended" => summary.flag_suspended,
      "ct0_dead" => summary.flag_ct0_dead,
      "dead" => summary.flag_dead,
      "no_ct0" => summary.flag_no_ct0,
      "not_loaded" => summary.not_loaded,
      _ => summary.cohort_total,
   }
}

fn survival_badge_class(pct: f64) -> &'static str {
   if pct >= 75.0 {
      "admin-badge admin-badge--ok"
   } else if pct >= 40.0 {
      "admin-badge admin-badge--warn"
   } else {
      "admin-badge admin-badge--bad"
   }
}

fn kpi(title: &str, value: String, note: Markup, modifier: &str) -> Markup {
   let class = if modifier.is_empty() {
      "admin-kpi admin-stats-metric".to_owned()
   } else {
      format!("admin-kpi admin-stats-metric admin-kpi--{modifier} admin-stats-metric--{modifier}")
   };
   html! {
      div class=(class) {
         dt { (title) }
         dd { (value) }
         dd class="admin-stats-note" { (note) }
      }
   }
}

pub(crate) fn recent_accounts(
   theme: &str,
   data: &RecentAccountsPageData,
   query: &RecentAccountsQuery,
   canonical_uri: &str,
) -> Markup {
   let title = match query.batch {
      Some(batch_id) => format!("Recently imported · Batch #{batch_id}"),
      None => "Recently imported accounts".to_owned(),
   };
   let heading = match query.batch {
      Some(batch_id) => format!("Recently imported — Batch #{batch_id}"),
      None => "Recently imported accounts".to_owned(),
   };

   frame(theme, &title, "recent", None, html! {
      header class="admin-page-header" {
         div class="admin-page-header-row" {
            div {
               p class="admin-eyebrow" { "Operations / recently imported" }
               h1 { (heading) }
               p {
                  "Newest accounts in PostgreSQL in reverse import order, joined live with \
                   runtime pool status, verification state, pinned residential proxy, and latest \
                   restriction evidence."
               }
            }
            div class="admin-action-buttons" {
               a class="admin-btn admin-btn--primary" href="/admin/import" { "Import accounts" }
               a class="admin-btn" href="/admin/stats/autobuy" { "Account auto-buy" }
            }
         }
      }

      div class="admin-stats-content" {
         (toolbar(data, query, canonical_uri))

         @if let Some(error) = &data.store_error {
            p class="admin-notice admin-notice--error" role="status" {
               "Could not read recently imported accounts from PostgreSQL (" (error) ")."
            }
         }

         @if let Some(batch_id) = query.batch {
            (active_batch_banner(batch_id, data.active_batch.as_ref(), query))
         }

         p id="recent-status" class="admin-notice" role="status" hidden {}

         (cohort_kpis(data, query))
         (cohort_bar(&data.summary, query))
         (filter_panel(data, query))
         (accounts_panel(data, query))

         @if !data.proxy_breakdown.is_empty() {
            (proxy_breakdown_section(&data.proxy_breakdown, query))
         }

         (batches_section(&data.batches, query))
      }
   })
}

fn toolbar(
   data: &RecentAccountsPageData,
   query: &RecentAccountsQuery,
   canonical_uri: &str,
) -> Markup {
   html! {
      div class="admin-stats-toolbar" {
         nav class="admin-range-tabs" aria-label="Import cohort size" {
            @for (scope, label) in SCOPES {
               @let active = query.batch.is_none() && query.scope == scope;
               a
                  class=(if active { "admin-range-tab is-active" } else { "admin-range-tab" })
                  href=(query.with_scope(scope))
                  aria-current=[active.then_some("page")]
               {
                  (label)
               }
            }
         }
         div class="admin-stats-toolbar-meta" {
            p class="admin-stats-updated" {
               span id="stats-updated" { (minute_label(data.now)) }
            }
            span class="admin-stats-refresh-badge" title="Auto-refreshes every 30 seconds" {
               span class="admin-stats-live-dot" {}
               span { "Auto " }
               span id="stats-countdown" { "30s" }
            }
            button
               id="stats-refresh-now"
               class="admin-btn"
               type="button"
               data-uri=(canonical_uri)
            {
               "Refresh"
            }
         }
      }
   }
}

fn active_batch_banner(
   batch_id: i64,
   batch: Option<&crate::accounts::ImportBatchRecord>,
   query: &RecentAccountsQuery,
) -> Markup {
   html! {
      div class="admin-notice admin-notice--warn admin-batch-banner" {
         div {
            strong { "Scoped to import batch #" (batch_id) }
            @if let Some(info) = batch {
               " · Imported " (minute_label(info.imported_at))
               @if let Some(source) = info.source.as_deref() {
                  " · source: " (source_label(source))
               }
               @if let Some(pool) = info.pool.as_deref() {
                  " · target pool: " (pool)
               }
               " · " (fmt_usize(info.imported)) " added"
               @if info.duplicates > 0 {
                  ", " (fmt_usize(info.duplicates)) " dupes"
               }
               @if info.invalid > 0 {
                  ", " (fmt_usize(info.invalid)) " invalid"
               }
            }
         }
         a class="admin-btn admin-btn--sm" href=(query.with_batch(None)) {
            "Show latest cohort"
         }
      }
   }
}

fn cohort_kpis(data: &RecentAccountsPageData, query: &RecentAccountsQuery) -> Markup {
   let summary = &data.summary;
   let velocity = &data.velocity;
   let non_op = summary.non_operational();
   let op_total = summary.operational_cohort_total();
   let survival = summary.survival_percent();
   let survival_value = match survival {
      Some(pct) => format!("{pct:.1}% ({}/{})", fmt_usize(summary.healthy), fmt_usize(op_total)),
      None if non_op > 0 => "— (0 operational)".to_owned(),
      None => "—".to_owned(),
   };
   let survival_mod = match survival {
      Some(pct) if pct < 40.0 => "bad",
      Some(pct) if pct < 75.0 => "warn",
      _ => "",
   };
   let waiting_total = summary.awaiting_verify + summary.not_loaded;
   let bad_total = summary.suspended_bucket + summary.dead + summary.stale_ct0;
   let bad_mod = if op_total > 0 && (summary.suspended_bucket + summary.dead) * 3 >= op_total {
      "bad"
   } else if bad_total > 0 {
      "warn"
   } else {
      ""
   };
   let cohort_title = if query.batch.is_some() {
      "Batch accounts"
   } else {
      "Cohort size & volume"
   };
   let grid_class = if non_op > 0 {
      "admin-kpi-grid admin-kpi-grid--5 admin-stats-metrics"
   } else {
      "admin-kpi-grid admin-stats-metrics"
   };

   html! {
      dl class=(grid_class) {
         (kpi(
            cohort_title,
            fmt_usize(summary.cohort_total),
            html! {
               (fmt_i64(velocity.added_24h)) " added in 24h · "
               (fmt_i64(velocity.added_7d)) " in 7d · "
               (fmt_i64(data.total_stored)) " total stored"
            },
            "",
         ))
         (kpi(
            "Healthy & ready",
            survival_value,
            html! {
               (fmt_usize(summary.verified_search)) " search-verified · "
               (fmt_usize(summary.healthy_view)) " view · "
               (fmt_usize(summary.flag_filters_cleared)) " NSFW cleared"
            },
            survival_mod,
         ))
         @if non_op > 0 {
            (kpi(
               "Reserve & for-sale",
               fmt_usize(non_op),
               html! {
                  (fmt_usize(summary.reserve)) " reserve · "
                  (fmt_usize(summary.selling)) " for sale · "
                  (fmt_usize(summary.sold)) " sold"
               },
               "",
            ))
         }
         (kpi(
            "Awaiting verification",
            fmt_usize(waiting_total),
            html! {
               (fmt_usize(summary.awaiting_verify)) " unverified search · "
               (fmt_usize(summary.not_loaded)) " loading · "
               (fmt_usize(summary.flag_no_ct0)) " no ct0 · "
               (fmt_usize(summary.flag_demoted)) " demoted"
            },
            "",
         ))
         (kpi(
            "Suspended, stale & dead",
            fmt_usize(bad_total),
            html! {
               (fmt_usize(summary.suspended_bucket)) " suspended"
               @if summary.selling_suspended > 0 {
                  " (" (fmt_usize(summary.selling_suspended)) " for sale)"
               }
               " · "
               (fmt_usize(summary.stale_ct0)) " stale ct0 · "
               (fmt_usize(summary.dead)) " rejected/retired"
            },
            bad_mod,
         ))
      }
   }
}

fn cohort_bar(summary: &CohortSummary, query: &RecentAccountsQuery) -> Markup {
   if summary.cohort_total == 0 {
      return html! {};
   }
   let total = summary.cohort_total as f64;
   let waiting = summary.awaiting_verify + summary.not_loaded;
   let bad = summary.suspended_bucket + summary.dead;
   let segments = [
      (summary.healthy, "admin-bar-fill--free", "Healthy"),
      (summary.reserve, "admin-bar-fill--held", "Reserve (untouched)"),
      (summary.selling, "admin-bar-fill--pacing", "For sale"),
      (summary.sold, "admin-bar-fill--sold", "Sold"),
      (waiting, "admin-bar-fill--busy", "Awaiting verification / loading"),
      (summary.degraded, "admin-bar-fill--resting", "Degraded / demoted"),
      (summary.stale_ct0, "admin-bar-fill--spent", "Stale ct0"),
      (bad, "admin-bar-fill--out", "Suspended / dead"),
   ];
   let mut cursor_x = 0.0_f64;
   let mut rects = Vec::new();
   for (count, class_name, label) in segments {
      if count == 0 {
         continue;
      }
      let width = (count as f64 * 100.0 / total).clamp(0.0, 100.0 - cursor_x);
      let pct = 100.0 * count as f64 / total;
      rects.push((
         format!("{cursor_x:.2}"),
         format!("{width:.2}"),
         class_name,
         format!("{label}: {count} ({pct:.1}%)"),
      ));
      cursor_x = (cursor_x + width).min(100.0);
   }
   let pct = |count: usize| 100.0 * count as f64 / total;

   html! {
      div class="autobuy-gauge" {
         svg
            class="admin-bar-svg autobuy-gauge-svg"
            viewBox="0 0 100 10"
            preserveAspectRatio="none"
            role="img"
            aria-label="Health distribution of recently imported accounts"
         {
            @for (x, width, class_name, tip) in &rects {
               rect x=(x) y="0" width=(width) height="10" class=(class_name) {
                  title { (tip) }
               }
            }
         }
         div class="admin-bar-legend" {
            a class="admin-recent-legend-link" href=(query.with_status(Some("healthy"))) {
               i class="admin-legend-swatch admin-legend-swatch--free" {}
               "Healthy " (fmt_usize(summary.healthy)) " (" (format!("{:.1}%", pct(summary.healthy))) ")"
            }
            @if summary.reserve > 0 {
               a class="admin-recent-legend-link" href=(query.with_status(Some("reserve"))) {
                  i class="admin-legend-swatch admin-legend-swatch--held" {}
                  "Reserve " (fmt_usize(summary.reserve)) " (" (format!("{:.1}%", pct(summary.reserve))) ")"
               }
            }
            @if summary.selling > 0 {
               a class="admin-recent-legend-link" href=(query.with_status(Some("selling"))) {
                  i class="admin-legend-swatch admin-legend-swatch--pacing" {}
                  "For sale " (fmt_usize(summary.selling)) " (" (format!("{:.1}%", pct(summary.selling))) ")"
               }
            }
            @if summary.sold > 0 {
               a class="admin-recent-legend-link" href=(query.with_status(Some("sold"))) {
                  i class="admin-legend-swatch admin-legend-swatch--sold" {}
                  "Sold " (fmt_usize(summary.sold)) " (" (format!("{:.1}%", pct(summary.sold))) ")"
               }
            }
            a class="admin-recent-legend-link" href=(query.with_status(Some("awaiting"))) {
               i class="admin-legend-swatch admin-legend-swatch--busy" {}
               "Awaiting " (fmt_usize(waiting)) " (" (format!("{:.1}%", pct(waiting))) ")"
            }
            a class="admin-recent-legend-link" href=(query.with_status(Some("degraded"))) {
               i class="admin-legend-swatch admin-legend-swatch--resting" {}
               "Degraded " (fmt_usize(summary.degraded)) " (" (format!("{:.1}%", pct(summary.degraded))) ")"
            }
            a class="admin-recent-legend-link" href=(query.with_status(Some("ct0_dead"))) {
               i class="admin-legend-swatch admin-legend-swatch--spent" {}
               "Stale ct0 " (fmt_usize(summary.stale_ct0)) " (" (format!("{:.1}%", pct(summary.stale_ct0))) ")"
            }
            a class="admin-legend-link" href=(query.with_status(Some("suspended"))) {
               i class="admin-legend-swatch admin-legend-swatch--out" {}
               "Suspended / dead " (fmt_usize(bad)) " (" (format!("{:.1}%", pct(bad))) ")"
            }
         }
      }
   }
}

fn filter_panel(data: &RecentAccountsPageData, query: &RecentAccountsQuery) -> Markup {
   let active_status = query.status.as_deref();
   let active_pool = query.pool.as_deref();
   let active_source = query.source.as_deref();
   let active_proxy = query.proxy.as_deref();
   let show_proxy = !data.proxy_options.is_empty() || active_proxy.is_some();

   html! {
      section class="admin-stats-panel" aria-label="Filter recently imported accounts" {
         div class="admin-reason-chips" role="navigation" aria-label="Filter by health status" {
            @let all_active = active_status.is_none();
            a
               class=(if all_active { "admin-chip is-active" } else { "admin-chip" })
               href=(query.with_status(None))
               aria-current=[all_active.then_some("page")]
            {
               "All"
               span class="admin-chip-count" { (data.summary.cohort_total) }
            }
            @for (key, label) in STATUS_CHIPS {
               @let count = status_chip_count(&data.summary, key);
               @let active = active_status == Some(key);
               @if count > 0 || active {
                  a
                     class=(if active { "admin-chip is-active" } else { "admin-chip" })
                     href=(query.with_status(Some(key)))
                     aria-current=[active.then_some("page")]
                  {
                     (label)
                     span class="admin-chip-count" { (count) }
                  }
               }
            }
         }

         form id="recent-filters" class="admin-filters" action=(RECENT_PATH) method="get" {
            @if query.batch.is_none() && query.scope != RecentScope::default() {
               input type="hidden" name="limit" value=(query.scope.as_str());
            }
            @if let Some(batch) = query.batch {
               input type="hidden" name="batch" value=(batch);
            }
            @if let Some(status) = active_status {
               input type="hidden" name="status" value=(status);
            }
            label class="admin-filter-field admin-filter-field--search" {
               "Account, ID, or ordinal"
               input
                  type="search"
                  name="q"
                  value=(query.q.as_deref().unwrap_or(""))
                  placeholder="@username, #id, or ordinal";
            }
            label class="admin-filter-field" {
               "Pool"
               select name="pool" {
                  option value="" { "All pools" }
                  @for (value, label) in POOLS {
                     option value=(value) selected[active_pool == Some(value)] { (label) }
                  }
               }
            }
            label class="admin-filter-field" {
               "Import source"
               select name="source" {
                  option value="" { "All sources" }
                  @for (value, label) in SOURCES {
                     option value=(value) selected[active_source == Some(value)] { (label) }
                  }
               }
            }
            @if show_proxy {
               label class="admin-filter-field" {
                  "Residential proxy"
                  select name="proxy" {
                     option value="" { "All proxies" }
                     @for provider in &data.proxy_options {
                        option value=(provider) selected[active_proxy == Some(provider.as_str())] {
                           (provider)
                        }
                     }
                     option value="none" selected[active_proxy == Some("none")] {
                        "Direct / unassigned"
                     }
                  }
               }
            }
            div class="admin-filters-actions" {
               button class="admin-btn admin-btn--primary" type="submit" { "Filter" }
               @if query.has_filters() {
                  a class="admin-btn" href=(RECENT_PATH) { "Clear" }
               }
            }
         }
      }
   }
}

fn pagination_bar(data: &RecentAccountsPageData, query: &RecentAccountsQuery) -> Markup {
   let shown = data.accounts.len();
   let start = if shown == 0 {
      0
   } else {
      (data.page - 1) * data.page_size + 1
   };
   let end = if shown == 0 { 0 } else { start + shown - 1 };

   html! {
      div class="admin-pagination-bar" {
         div class="admin-result-summary" {
            @if data.total_filtered == 0 {
               span { "0 matching accounts" }
            } @else {
               span {
                  "Showing " (fmt_usize(start)) "–" (fmt_usize(end)) " of "
                  (fmt_usize(data.total_filtered)) " account"
                  @if data.total_filtered != 1 { "s" }
               }
               span class="admin-cursor-tag" {
                  "Page " (data.page) " / " (data.total_pages)
               }
            }
         }
         @if data.total_pages > 1 {
            div class="admin-pagination-links" {
               @if data.page > 1 {
                  a class="admin-pagination" href=(query.to_uri(RECENT_PATH, Some(1))) {
                     "« First"
                  }
                  a class="admin-pagination" href=(query.to_uri(RECENT_PATH, Some(data.page - 1))) {
                     "← Previous"
                  }
               }
               @if data.page < data.total_pages {
                  a class="admin-pagination" href=(query.to_uri(RECENT_PATH, Some(data.page + 1))) {
                     "Next →"
                  }
                  a class="admin-pagination" href=(query.to_uri(RECENT_PATH, Some(data.total_pages))) {
                     "Last »"
                  }
               }
            }
         }
      }
   }
}

fn accounts_panel(data: &RecentAccountsPageData, query: &RecentAccountsQuery) -> Markup {
   html! {
      section class="admin-stats-panel" aria-labelledby="recent-accounts-title" {
         div class="admin-section-heading" {
            div {
               h2 id="recent-accounts-title" { "Imported accounts (newest first)" }
               p {
                  "Inspect live standing, copy Cookie-Editor JSON, replace a stale ct0, move pools, \
                   or run a live Search/Health probe directly from each row."
               }
            }
         }

         (pagination_bar(data, query))

         @if data.accounts.is_empty() {
            p class="admin-empty" {
               @if query.has_filters() {
                  "No recently imported accounts match the active filters."
               } @else {
                  "No accounts have been imported yet."
               }
            }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table admin-recent-table" {
                  thead {
                     tr {
                        th scope="col" { "Account & import" }
                        th scope="col" { "Pool & proxy" }
                        th scope="col" { "Health & flags" }
                        th scope="col" class="admin-col-evidence" { "Activity & latest evidence" }
                        th scope="col" { "Actions" }
                     }
                  }
                  tbody {
                     @for row in &data.accounts {
                        (account_row(row, query))
                     }
                  }
               }
            }
         }

         (pagination_bar(data, query))
      }
   }
}

fn health_standing_badge(row: &RecentAccountRow) -> (&'static str, &'static str) {
   match row.pool {
      "reserve" => return ("admin-badge admin-badge--neutral", "Reserve · untouched"),
      "selling" => return ("admin-badge admin-badge--search", "For sale"),
      "selling-suspended" => return ("admin-badge admin-badge--warn", "For sale · suspended"),
      "sold" => return ("admin-badge admin-badge--ok", "Sold"),
      _ => {},
   }
   match row.health {
      AccountHealthBucket::Healthy => {
         if row.verified_search {
            ("admin-badge admin-badge--ok", "Healthy · verified")
         } else {
            ("admin-badge admin-badge--ok", "Healthy")
         }
      },
      AccountHealthBucket::Reserve => ("admin-badge admin-badge--neutral", "Reserve · untouched"),
      AccountHealthBucket::Selling => ("admin-badge admin-badge--search", "For sale"),
      AccountHealthBucket::Sold => ("admin-badge admin-badge--ok", "Sold"),
      AccountHealthBucket::AwaitingVerify => ("admin-badge admin-badge--search", "Awaiting verify"),
      AccountHealthBucket::NotLoaded => ("admin-badge admin-badge--neutral", "Loading…"),
      AccountHealthBucket::Degraded => ("admin-badge admin-badge--warn", "Degraded"),
      AccountHealthBucket::StaleCt0 => ("admin-badge admin-badge--warn", "Stale ct0"),
      AccountHealthBucket::Suspended => {
         if row.suspended {
            ("admin-badge admin-badge--bad", "Suspended")
         } else if row.search_banned {
            ("admin-badge admin-badge--bad", "Search banned")
         } else {
            ("admin-badge admin-badge--bad", "Profile banned")
         }
      },
      AccountHealthBucket::Dead => {
         if row.credentials_rejected {
            ("admin-badge admin-badge--bad", "Creds rejected")
         } else {
            ("admin-badge admin-badge--bad", "Retired")
         }
      },
   }
}

fn account_row(row: &RecentAccountRow, query: &RecentAccountsQuery) -> Markup {
   let id = row.id;
   let is_cookie = row.kind == SessionKind::Cookie;
   let can_export = is_cookie && row.loaded && row.has_auth_token;
   let quarantined = matches!(row.pool, "ct0_dead" | "rejected");
   let quick_probe_mode = if matches!(row.pool, "search" | "search-pass")
      || matches!(row.home_pool, "search" | "search-pass")
      || row.demoted_from_search
   {
      "search"
   } else {
      "health"
   };
   let quick_probe_label = if quick_probe_mode == "search" {
      "Search Probe"
   } else {
      "Health Probe"
   };
   let (standing_class, standing_label) = health_standing_badge(row);
   let in_search = row.pool == "search";
   let in_search_pass = row.pool == "search-pass";
   let in_view_pass = row.pool == "view-pass";
   let in_clean_view = row.pool == "view" && !row.demoted_from_search;
   let in_reserve = row.pool == "reserve";
   let in_selling = row.pool == "selling";
   let is_sold = row.pool == "sold";

   html! {
      tr data-account-row=(id) {
         th scope="row" class="admin-nowrap" {
            a href=(format!("/admin/stats/sessions/{id}")) {
               @if row.username.is_empty() {
                  strong { "Account #" (id) }
               } @else {
                  strong { "@" (row.username) }
               }
            }
            small class="autobuy-sub" {
               "#" (id) " · ord #" (row.ordinal)
            }
            div class="admin-badge-row admin-recent-meta" {
               @if let Some(source) = row.import_source.as_deref() {
                  span class=(source_badge_class(source)) { (source_label(source)) }
               }
               @if let Some(batch_id) = row.import_batch_id {
                  a
                     class="admin-badge admin-badge--neutral admin-recent-batch-link"
                     href=(query.with_batch(Some(batch_id)))
                     title=(format!("Filter to import batch #{batch_id}"))
                  {
                     "batch #" (batch_id)
                  }
               }
            }
            @if let Some(imported_at) = row.imported_at {
               small class="autobuy-sub" { (minute_label(imported_at)) }
            }
            @if let Some(made_with) = row.made_with.as_deref() {
               small class="autobuy-sub" { "Created with " (made_with) }
            }
         }
         td class="admin-nowrap" {
            div class="admin-badge-row" {
               span class=(pool_badge_class(row.pool)) { (row.pool) }
               @if quarantined {
                  span
                     class="admin-badge admin-badge--neutral"
                     title="Active pool this account returns to if repaired or reinstated"
                  {
                     "home: " (row.home_pool)
                  }
               }
               @if row.demoted_from_search {
                  span
                     class="admin-badge admin-badge--warn"
                     title="Originally imported for search; demoted to view"
                  {
                     "demoted"
                  }
               }
            }
            @if let Some(provider) = row.proxy_provider.as_deref() {
               small class="admin-muted" {
                  "proxy: "
                  a
                     class="admin-recent-proxy-link"
                     href=(query.with_proxy(Some(provider)))
                     title=(format!("Filter cohort to proxy provider {provider}"))
                  {
                     (provider)
                  }
               }
            }
            small class="admin-muted" {
               @if !is_cookie {
                  "OAuth session"
               } @else if row.ct0_dead {
                  @if let Some(len) = row.ct0_len {
                     "ct0: stale (" (len) " chars)"
                  } @else {
                     "ct0: stale"
                  }
               } @else if row.ct0_present {
                  @if let Some(len) = row.ct0_len {
                     "ct0: " (len) " chars"
                  } @else {
                     "ct0: present"
                  }
               } @else {
                  "ct0: missing"
               }
            }
         }
         td {
            div class="admin-badge-row" {
               span class=(standing_class) { (standing_label) }
               @if row.loaded {
                  @if row.filters_cleared {
                     span class="admin-badge admin-badge--ok" { "NSFW cleared" }
                  } @else if row.filters_failed {
                     span class="admin-badge admin-badge--warn" { "filters refused" }
                  } @else {
                     span class="admin-badge admin-badge--neutral" { "filters pending" }
                  }
                  @if row.suspended && row.health != AccountHealthBucket::Suspended {
                     span class="admin-badge admin-badge--bad" { "suspended" }
                  }
                  @if row.search_banned && row.health != AccountHealthBucket::Suspended {
                     span class="admin-badge admin-badge--warn" { "search banned" }
                  }
                  @if row.profile_banned && row.health != AccountHealthBucket::Suspended {
                     span class="admin-badge admin-badge--warn" { "profile banned" }
                  }
                  @if row.globally_limited {
                     span class="admin-badge admin-badge--neutral" { "global 429" }
                  }
                  @for op_name in &row.refused_operations {
                     span class="admin-badge admin-badge--warn" { "refused: " (op_name) }
                  }
                  @if row.search_empty_streak >= 5 {
                     span class="admin-badge admin-badge--warn" {
                        (row.search_empty_streak) " empty streak"
                     }
                  }
               }
            }
         }
         td class="admin-col-evidence" {
            @if row.search_non_empty_total > 0 || row.search_empty_total > 0 || row.search_limit.is_some() {
               div class="admin-recent-telemetry" {
                  @if row.search_non_empty_total > 0 || row.search_empty_total > 0 {
                     span {
                        strong { (row.search_non_empty_total) } " results · "
                        (row.search_empty_total) " empty"
                        @if row.search_rate_limited_total > 0 {
                           " · " (row.search_rate_limited_total) " RL"
                        }
                     }
                  }
                  @if let (Some(rem), Some(lim)) = (row.search_remaining, row.search_limit) {
                     span class="admin-badge admin-badge--neutral" {
                        "quota " (rem) "/" (lim)
                     }
                  }
               }
            }
            @if let Some(event) = &row.latest_event {
               div {
                  strong { (kind_label(event.kind)) }
                  " · "
                  (event.endpoint)
                  @if let Some(status) = event.http_status {
                     " · HTTP " (status)
                  }
                  @if let Some(code) = event.upstream_code {
                     " · code " (code)
                  }
               }
               div class="admin-muted" { (event.evidence) }
               small class="admin-muted" {
                  "Observed " (minute_label(event.observed_unix))
                  @if let Some(last) = row.last_active {
                     " · Active " (minute_label(last))
                  }
               }
            } @else {
               span class="admin-muted" {
                  @if let Some(last) = row.last_active {
                     "Last active " (minute_label(last))
                  } @else if row.pool == "reserve" {
                     "Held untouched in reserve pool"
                  } @else if row.pool == "selling" {
                     "In for-sale pool (checked at purchase)"
                  } @else if row.pool == "selling-suspended" {
                     "In suspended for-sale pool ($0.01)"
                  } @else if row.pool == "sold" {
                     "Sold and delivered to buyer"
                  } @else if row.pool == "rejected" {
                     "Retired / credentials rejected"
                  } @else if row.pool == "ct0_dead" {
                     "In stale ct0 quarantine pool"
                  } @else if !row.loaded {
                     "Queued for next runtime pool reconcile"
                  } @else {
                     "No upstream activity or restriction events recorded yet"
                  }
               }
            }
         }
         td class="admin-nowrap" {
            div class="admin-row-actions" {
               a class="admin-btn admin-btn--sm" href=(format!("/admin/stats/sessions/{id}")) {
                  "Inspect"
               }
               @if can_export {
                  button
                     class="admin-btn admin-btn--sm admin-out-copy-cookies"
                     type="button"
                     data-session=(id)
                     data-username=(row.username)
                     title="Fetch and copy Cookie-Editor JSON to clipboard"
                  {
                     "Copy cookies"
                  }
                  a
                     class="admin-btn admin-btn--sm"
                     href=(format!("/admin/stats/sessions/{id}/cookies"))
                     download=(format!("account-{id}-cookies.json"))
                     title="Download Cookie-Editor JSON file"
                  {
                     "JSON"
                  }
               }
               @if is_cookie && row.loaded && (row.ct0_dead || !row.ct0_present) {
                  button
                     class="admin-btn admin-btn--sm admin-resurrect-ct0"
                     type="button"
                     data-session=(id)
                  {
                     "Resurrect CT0"
                  }
               }
               @if is_cookie && row.loaded {
                  button
                     class="admin-btn admin-btn--sm admin-out-toggle-ct0"
                     type="button"
                     data-session=(id)
                     aria-expanded="false"
                  {
                     "Manage"
                  }
               }
               @if row.loaded {
                  button
                     class="admin-btn admin-btn--sm admin-out-probe"
                     type="button"
                     data-session=(id)
                     data-probe-mode=(quick_probe_mode)
                  {
                     (quick_probe_label)
                  }
               }
            }
         }
      }
      @if is_cookie && row.loaded {
         tr class="admin-inline-editor" data-ct0-row=(id) hidden {
            td colspan="5" {
               div class="admin-inline-ct0-box" data-session=(id) {
                  div class="admin-inline-ct0-head" {
                     strong {
                        "Manage "
                        @if row.username.is_empty() {
                           "Account #" (id)
                        } @else {
                           "@" (row.username) " (#" (id) ")"
                        }
                     }
                     span class="admin-muted" {
                        "Replace ct0 (raw token, ct0=..., Cookie header, or Cookie-Editor JSON), \
                         run probes, or reassign active pool."
                     }
                  }
                  div class="admin-ct0-form-row" {
                     input
                        class="admin-ct0-input"
                        type="text"
                        name="ct0"
                        autocomplete="off"
                        spellcheck="false"
                        placeholder="Paste new ct0 value (e.g. 160-char hex token or Cookie-Editor JSON)"
                        aria-label=(format!("New ct0 cookie for account {id}"));
                     button
                        class="admin-btn admin-btn--sm admin-ct0-submit"
                        type="button"
                        data-session=(id)
                        data-probe=""
                     {
                        "Save ct0"
                     }
                     button
                        class="admin-btn admin-btn--sm admin-btn--primary admin-ct0-submit"
                        type="button"
                        data-session=(id)
                        data-probe="health"
                     {
                        "Save & Health Probe"
                     }
                     button
                        class="admin-btn admin-btn--sm admin-ct0-submit"
                        type="button"
                        data-session=(id)
                        data-probe="search"
                     {
                        "Save & Search Probe"
                     }
                     button
                        class="admin-btn admin-btn--sm admin-out-probe"
                        type="button"
                        data-session=(id)
                        data-probe-mode="health"
                     {
                        "Health Probe"
                     }
                     button
                        class="admin-btn admin-btn--sm admin-out-probe"
                        type="button"
                        data-session=(id)
                        data-probe-mode="search"
                     {
                        "Search Probe"
                     }
                     button
                        class="admin-btn admin-btn--sm admin-out-close-ct0"
                        type="button"
                        data-session=(id)
                     {
                        "Close"
                     }
                  }
                  div class="admin-action-buttons" {
                     span class="admin-muted" { "Move pool:" }
                     button
                        class="admin-btn admin-btn--sm"
                        type="button"
                        data-session=(id)
                        data-pool="search"
                        disabled[in_search || quarantined]
                     {
                        "→ Public search"
                     }
                     button
                        class="admin-btn admin-btn--sm"
                        type="button"
                        data-session=(id)
                        data-pool="search-pass"
                        disabled[in_search_pass || quarantined]
                     {
                        "→ Search-pass"
                     }
                     button
                        class="admin-btn admin-btn--sm"
                        type="button"
                        data-session=(id)
                        data-pool="view-pass"
                        disabled[in_view_pass || quarantined]
                     {
                        "→ View-pass"
                     }
                     button
                        class="admin-btn admin-btn--sm"
                        type="button"
                        data-session=(id)
                        data-pool="view"
                        disabled[in_clean_view || quarantined || is_sold]
                     {
                        "→ View"
                     }
                     button
                        class="admin-btn admin-btn--sm"
                        type="button"
                        data-session=(id)
                        data-pool="reserve"
                        disabled[in_reserve || quarantined || is_sold]
                     {
                        "→ Reserve"
                     }
                     button
                        class="admin-btn admin-btn--sm"
                        type="button"
                        data-session=(id)
                        data-pool="selling"
                        disabled[in_selling || quarantined || is_sold]
                     {
                        "→ For sale"
                     }
                  }
                  p class="admin-notice admin-inline-ct0-status" role="status" hidden {}
               }
            }
         }
      }
   }
}

fn proxy_breakdown_section(rows: &[ProxyBreakdownRow], query: &RecentAccountsQuery) -> Markup {
   let has_non_op = rows.iter().any(|row| row.non_operational > 0);
   html! {
      details id="recent-proxies" class="admin-details" open {
         summary {
            "Residential proxy survival in this cohort (" (rows.len()) " group"
            @if rows.len() != 1 { "s" } ")"
         }
         div class="admin-table-wrap admin-stats-table-scroll" role="region"
            aria-label="Residential proxy survival breakdown" tabindex="0"
         {
            table class="admin-table" {
               thead {
                  tr {
                     th scope="col" { "Proxy provider" }
                     th scope="col" { "Accounts" }
                     th scope="col" { "Healthy" }
                     @if has_non_op {
                        th scope="col" { "Reserve / sale" }
                     }
                     th scope="col" { "Awaiting" }
                     th scope="col" { "Degraded / ct0" }
                     th scope="col" { "Suspended / dead" }
                     th scope="col" { "Survival" }
                  }
               }
               tbody {
                  @for row in rows {
                     @let op_total = row.total.saturating_sub(row.non_operational);
                     @let pct = if op_total > 0 { Some(100.0 * row.healthy as f64 / op_total as f64) } else { None };
                     tr {
                        th scope="row" {
                           a href=(query.with_proxy(Some(&row.key))) { (row.label) }
                        }
                        td { (fmt_usize(row.total)) }
                        td { (fmt_usize(row.healthy)) }
                        @if has_non_op {
                           td { (fmt_usize(row.non_operational)) }
                        }
                        td { (fmt_usize(row.awaiting)) }
                        td { (fmt_usize(row.degraded_ct0)) }
                        td { (fmt_usize(row.suspended_dead)) }
                        td class="admin-nowrap" {
                           @if let Some(pct) = pct {
                              span class=(survival_badge_class(pct)) {
                                 (format!("{pct:.1}%"))
                              }
                           } @else {
                              span class="admin-badge admin-badge--neutral" { "Held" }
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

fn batches_section(rows: &[BatchSummaryRow], query: &RecentAccountsQuery) -> Markup {
   html! {
      details id="recent-batches" class="admin-details" open[!rows.is_empty()] {
         summary {
            "Recent import batches ("
            @if rows.is_empty() { "none yet" } @else { "latest " (rows.len()) }
            ")"
         }
         @if rows.is_empty() {
            p class="admin-empty" { "No import batches have been recorded yet." }
         } @else {
            div class="admin-table-wrap admin-stats-table-scroll" role="region"
               aria-label="Recent import batches" tabindex="0"
            {
               table class="admin-table" {
                  thead {
                     tr {
                        th scope="col" { "Imported (local)" }
                        th scope="col" { "Batch" }
                        th scope="col" { "Source" }
                        th scope="col" { "Target pool" }
                        th scope="col" { "Added" }
                        th scope="col" { "Dupes" }
                        th scope="col" { "Invalid" }
                        th scope="col" { "Live batch health" }
                     }
                  }
                  tbody {
                     @for item in rows {
                        @let batch = &item.batch;
                        @let active = query.batch == Some(batch.id);
                        @let op_tracked = item.tracked_accounts.saturating_sub(item.non_operational);
                        tr class=[active.then_some("is-highlighted")] {
                           th scope="row" class="admin-col-time" {
                              (minute_label(batch.imported_at))
                           }
                           td class="admin-nowrap" {
                              @if item.tracked_accounts > 0 {
                                 a href=(query.with_batch(Some(batch.id))) {
                                    strong { "Batch #" (batch.id) }
                                 }
                              } @else {
                                 "#" (batch.id)
                              }
                           }
                           td class="admin-nowrap" {
                              @if let Some(source) = batch.source.as_deref() {
                                 span class=(source_badge_class(source)) { (source_label(source)) }
                              } @else {
                                 span class="admin-muted" { "—" }
                              }
                           }
                           td class="admin-nowrap" {
                              @if let Some(pool) = batch.pool.as_deref() {
                                 span class=(pool_badge_class(pool)) { (pool) }
                              } @else {
                                 span class="admin-muted" { "—" }
                              }
                           }
                           td { (fmt_usize(batch.imported)) }
                           td { (fmt_usize(batch.duplicates)) }
                           td { (fmt_usize(batch.invalid)) }
                           td class="admin-nowrap" {
                              @if item.tracked_accounts > 0 {
                                 div class="admin-badge-row" {
                                    @if op_tracked > 0 {
                                       @let pct = 100.0 * item.healthy as f64 / op_tracked as f64;
                                       span class=(survival_badge_class(pct)) {
                                          (format!("{pct:.0}%")) " (" (item.healthy) "/" (op_tracked) ")"
                                       }
                                    }
                                    @if item.non_operational > 0 {
                                       span class="admin-badge admin-badge--neutral" {
                                          (item.non_operational) " reserve/sale"
                                       }
                                    }
                                    @if item.awaiting > 0 {
                                       span class="admin-badge admin-badge--search" {
                                          (item.awaiting) " awaiting"
                                       }
                                    }
                                    @if item.degraded_ct0 > 0 {
                                       span class="admin-badge admin-badge--warn" {
                                          (item.degraded_ct0) " degraded"
                                       }
                                    }
                                    @if item.suspended_dead > 0 {
                                       span class="admin-badge admin-badge--bad" {
                                          (item.suspended_dead) " dead/susp"
                                       }
                                    }
                                 }
                              } @else if batch.imported == 0 {
                                 span class="admin-muted" { "No new accounts" }
                              } @else {
                                 span class="admin-muted" { "Pre-tracking" }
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
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::accounts::{
      ImportBatchRecord,
      ImportVelocity,
   };

   #[test]
   fn recent_page_is_csp_clean_and_renders_cohort_proxies_and_batches() {
      let row = RecentAccountRow {
         id:                        9234,
         ordinal:                   8957,
         username:                  "bekirerka46m".to_owned(),
         kind:                      SessionKind::Cookie,
         pool:                      "search-pass",
         home_pool:                 "search-pass",
         loaded:                    true,
         imported_at:               Some(1_796_637_800),
         import_source:             Some("autobuy".to_owned()),
         import_batch_id:           Some(218),
         proxy_provider:            Some("brightdata".to_owned()),
         health:                    AccountHealthBucket::Healthy,
         demoted_from_search:       false,
         available:                 true,
         has_auth_token:            true,
         ct0_present:               true,
         ct0_len:                   Some(160),
         credentials_rejected:      false,
         ct0_dead:                  false,
         suspended:                 false,
         retired:                   false,
         search_banned:             false,
         profile_banned:            false,
         filters_cleared:           true,
         filters_failed:            false,
         globally_limited:          false,
         verified_search:           true,
         refused_operations:        Vec::new(),
         last_active:               Some(1_796_637_850),
         search_empty_streak:       0,
         search_empty_total:        0,
         search_non_empty_total:    12,
         search_rate_limited_total: 0,
         search_remaining:          Some(175),
         search_limit:              Some(187),
         latest_event:              None,
         made_with:                 Some("evomi · Pixel 10 Pro".to_owned()),
      };
      let data = RecentAccountsPageData {
         total_stored:    8959,
         velocity:        ImportVelocity {
            added_24h:   36,
            added_7d:    210,
            added_30d:   1400,
            batches_24h: 5,
            batches_7d:  18,
         },
         active_batch:    None,
         summary:         CohortSummary {
            cohort_total:         1,
            healthy:              1,
            verified_search:      1,
            flag_filters_cleared: 1,
            ..CohortSummary::default()
         },
         proxy_options:   vec!["brightdata".to_owned()],
         proxy_breakdown: vec![ProxyBreakdownRow {
            key:             "brightdata".to_owned(),
            label:           "brightdata".to_owned(),
            total:           1,
            healthy:         1,
            non_operational: 0,
            awaiting:        0,
            degraded_ct0:    0,
            suspended_dead:  0,
         }],
         batches:         vec![BatchSummaryRow {
            batch:            ImportBatchRecord {
               id:          218,
               imported_at: 1_796_637_800,
               imported:    1,
               duplicates:  0,
               invalid:     0,
               pool:        Some("search-pass".to_owned()),
               source:      Some("autobuy".to_owned()),
            },
            tracked_accounts: 1,
            healthy:          1,
            non_operational:  0,
            awaiting:         0,
            degraded_ct0:     0,
            suspended_dead:   0,
         }],
         total_filtered:  1,
         page:            1,
         total_pages:     1,
         page_size:       50,
         accounts:        vec![row],
         now:             1_796_637_900,
         store_error:     None,
      };
      let query = RecentAccountsQuery::default();
      let markup = recent_accounts("dark", &data, &query, RECENT_PATH).into_string();
      assert!(!markup.contains("style=\""));
      assert!(!markup.contains("<script>"));
      assert!(markup.contains("data-page=\"recent\""));
      assert!(markup.contains("@bekirerka46m"));
      assert!(markup.contains("Healthy · verified"));
      assert!(markup.contains("NSFW cleared"));
      assert!(markup.contains("brightdata"));
      assert!(markup.contains("Batch #218"));
      assert!(markup.contains("quota 175/187"));
      assert!(markup.contains("Created with evomi · Pixel 10 Pro"));
      assert!(markup.contains("Copy cookies"));
      assert!(markup.contains("Search Probe"));
      assert!(markup.contains("→ Public search"));
   }

   #[test]
   fn recent_page_renders_reserve_and_selling_kpis_without_awaiting() {
      let selling_row = RecentAccountRow {
         id:                        9300,
         ordinal:                   9000,
         username:                  "shop_acct".to_owned(),
         kind:                      SessionKind::OAuth,
         pool:                      "selling",
         home_pool:                 "selling",
         loaded:                    false,
         imported_at:               Some(1_796_637_800),
         import_source:             Some("autoreg".to_owned()),
         import_batch_id:           Some(219),
         proxy_provider:            Some("evomi".to_owned()),
         health:                    AccountHealthBucket::Selling,
         demoted_from_search:       false,
         available:                 false,
         has_auth_token:            false,
         ct0_present:               false,
         ct0_len:                   None,
         credentials_rejected:      false,
         ct0_dead:                  false,
         suspended:                 false,
         retired:                   false,
         search_banned:             false,
         profile_banned:            false,
         filters_cleared:           false,
         filters_failed:            false,
         globally_limited:          false,
         verified_search:           false,
         refused_operations:        Vec::new(),
         last_active:               None,
         search_empty_streak:       0,
         search_empty_total:        0,
         search_non_empty_total:    0,
         search_rate_limited_total: 0,
         search_remaining:          None,
         search_limit:              None,
         latest_event:              None,
         made_with:                 Some("evomi · Pixel 10 Pro".to_owned()),
      };
      let data = RecentAccountsPageData {
         total_stored:    9000,
         velocity:        ImportVelocity::default(),
         active_batch:    None,
         summary:         CohortSummary {
            cohort_total:      3,
            reserve:           1,
            selling:           1,
            selling_suspended: 1,
            suspended_bucket:  1,
            flag_suspended:    1,
            ..CohortSummary::default()
         },
         proxy_options:   vec!["evomi".to_owned()],
         proxy_breakdown: vec![ProxyBreakdownRow {
            key:             "evomi".to_owned(),
            label:           "evomi".to_owned(),
            total:           3,
            healthy:         0,
            non_operational: 2,
            awaiting:        0,
            degraded_ct0:    0,
            suspended_dead:  1,
         }],
         batches:         vec![BatchSummaryRow {
            batch:            ImportBatchRecord {
               id:          219,
               imported_at: 1_796_637_800,
               imported:    3,
               duplicates:  0,
               invalid:     0,
               pool:        Some("selling".to_owned()),
               source:      Some("autoreg".to_owned()),
            },
            tracked_accounts: 3,
            healthy:          0,
            non_operational:  2,
            awaiting:         0,
            degraded_ct0:     0,
            suspended_dead:   1,
         }],
         total_filtered:  1,
         page:            1,
         total_pages:     1,
         page_size:       50,
         accounts:        vec![selling_row],
         now:             1_796_637_900,
         store_error:     None,
      };
      let query = RecentAccountsQuery::default();
      let markup = recent_accounts("dark", &data, &query, RECENT_PATH).into_string();
      assert!(!markup.contains("style=\""));
      assert!(!markup.contains("<script>"));
      assert!(markup.contains("Reserve &amp; for-sale"));
      assert!(markup.contains("1 reserve · 1 for sale · 0 sold"));
      assert!(markup.contains("1 suspended (1 for sale)"));
      assert!(markup.contains("2 reserve/sale"));
      assert!(!markup.contains("Not loaded"));
   }
}
