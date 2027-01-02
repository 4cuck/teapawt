//! The account auto-buy page, `/admin/stats/autobuy`: what the buyer sees,
//! what it has spent, and the settings it follows.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::{
   accounts::RecentAccount,
   autobuy::{
      Destination,
      LoginJob,
      LoginStage,
      Order,
      Panel,
      ProductPanel,
      Stage,
      Tone,
      Trigger,
      Verdict,
      X_PLATFORMS,
      accounts_for,
      money,
      price,
      span,
      whole,
   },
   types::SessionKind,
   utils::formatters::format_with_commas,
};

fn count(value: u64) -> String {
   format_with_commas(i64::try_from(value).unwrap_or(i64::MAX))
}

/// `1 order`, `2 orders`.
fn counted(value: u64, one: &str, many: &str) -> String {
   format!("{} {}", count(value), if value == 1 { one } else { many })
}

const fn tone_badge(tone: Tone) -> &'static str {
   match tone {
      Tone::Ok => "admin-badge admin-badge--ok",
      Tone::Warn => "admin-badge admin-badge--warn",
      Tone::Bad => "admin-badge admin-badge--bad",
      Tone::Idle => "admin-badge admin-badge--neutral",
   }
}

fn kpi(title: &str, value: &str, note: Markup, modifier: &str) -> Markup {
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

/// The account auto-buy page.
pub(crate) fn autobuy(theme: &str, panel: &Panel, recent: &[RecentAccount]) -> Markup {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   frame(theme, "Account auto-buy", "autobuy", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / account auto-buy" }
         h1 { "Account auto-buy" }
         p { "Buys X accounts from the seller when the search budget ceiling stays under the threshold, and splits each delivery between the public search pool and the search-pass pool." }
      }
      (content(panel, recent, now))
   })
}

fn content(panel: &Panel, recent: &[RecentAccount], now: i64) -> Markup {
   html! {
      div id="stats-autobuy" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               @if panel.configured {
                  @if panel.settings.enabled {
                     span class="admin-badge admin-badge--ok" { "Auto-buy on" }
                  } @else {
                     span class="admin-badge admin-badge--neutral" { "Auto-buy off" }
                  }
                  span class=(if panel.settings.destination == Destination::View { "admin-badge admin-badge--ok" } else { "admin-badge admin-badge--search" }) {
                     (panel.settings.destination.label())
                  }
                  span id="autobuy-state" class=(tone_badge(panel.tone)) { (panel.state) }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "Not configured" }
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
               @if panel.configured {
                  button id="autobuy-check" class="admin-btn" type="button" { "Check now" }
               }
            }
         }
         p id="autobuy-status" class="admin-notice" role="status" hidden {}
         @if panel.configured {
            (status_card(panel, now))
            (figures(panel))
            (gauge(panel))
            (products(&panel.products))
            (manual(panel))
            (logins(panel))
            (recent_imports(recent))
            (settings_form(panel))
            (orders(&panel.orders))
         } @else {
            p class="admin-notice admin-notice--warn" { (panel.headline) }
         }
      }
   }
}

fn status_card(panel: &Panel, now: i64) -> Markup {
   let settings = &panel.settings;
   html! {
      div class=(format!("admin-gate-card admin-gate-card--{}", panel.tone.as_str())) {
         p id="autobuy-headline" class="autobuy-headline" { (panel.headline) }
         @if let Some(order) = panel.review() {
            div class="admin-action-buttons" {
               button
                  class="admin-btn admin-btn--danger autobuy-dismiss"
                  type="button"
                  data-order=(order.id)
               {
                  "Dismiss order #" (order.id) " and resume buying"
               }
            }
         }
         @if let Some((at, summary)) = &panel.last_round {
            // Straight after a round the headline is this same sentence.
            @if *summary != panel.headline {
               p class="admin-gate-detail" {
                  "Last round, " (minute_label(*at)) ": " (summary)
               }
            }
         }
         @if let Some(error) = &panel.ledger_error {
            p class="admin-gate-detail" { "Ledger: " (error) }
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Last look" }
               dd {
                  @if let Some(at) = panel.checked_at {
                     (span((now - at).max(0))) " ago"
                  } @else {
                     "Not yet"
                  }
               }
            }
            div {
               dt { "Looks every" }
               dd { (span(i64::from(settings.check_seconds))) }
            }
            div {
               dt { "Under threshold for" }
               dd {
                  @if let Some(since) = panel.below_since {
                     (span((now - since).max(0)))
                  } @else {
                     "—"
                  }
               }
            }
            div {
               dt { "Seller account" }
               dd {
                  @if panel.seller.username.is_empty() {
                     "—"
                  } @else {
                     "@" (panel.seller.username)
                  }
               }
            }
            @if !panel.seller.key_id.is_empty() {
               div {
                  dt { "API key" }
                  dd { (panel.seller.key_id) }
               }
            }
         }
      }
   }
}

fn figures(panel: &Panel) -> Markup {
   let settings = &panel.settings;
   let seller = &panel.seller;
   let totals = &panel.totals;
   let capacity = panel.capacity;
   let stale = seller.error.is_some();

   let balance = seller
      .balance_usd
      .map_or_else(|| "Unknown".to_owned(), money);
   let low = seller
      .balance_usd
      .is_some_and(|balance| balance < settings.low_balance_usd);
   // What the wallet buys, at the cheapest product an order could go to.
   let buyable = panel
      .products
      .iter()
      .filter(|row| row.available > 0 && matches!(row.standing.as_str(), "buyable" | "untested"))
      .filter_map(|row| row.unit_price)
      .filter(|each| *each > 0.0)
      .min_by(f64::total_cmp);
   let affords = seller.balance_usd.zip(buyable).map(|(balance, each)| {
      // The epsilon keeps $27.44 at two cents from reading as 1,371.
      (
         ((balance - settings.reserve_usd).max(0.0) / each + 1.0e-6).floor(),
         each,
      )
   });

   let stock = seller
      .x_in_stock
      .map_or_else(|| "Unknown".to_owned(), count);
   let held = capacity.owned() as u64;
   let wanted = accounts_for(settings.target_per_minute);
   let waiting = (capacity.public.unverified + capacity.pass.unverified) as u64;
   let resting = (capacity.public.recovering + capacity.pass.recovering) as u64;
   let overdue = (capacity.public.overdue + capacity.pass.overdue) as u64;
   let under = panel.below_since.is_some();
   let spent_modifier = if totals.committed_day_usd + 0.000_01 >= settings.daily_budget_usd {
      "warn"
   } else {
      ""
   };

   html! {
      dl class="admin-kpi-grid admin-stats-metrics" {
         (kpi(
            "Wallet balance",
            &balance,
            html! {
               @if let Some(error) = &seller.error {
                  "Seller did not answer: " (error)
               } @else if low {
                  "Under the " (money(settings.low_balance_usd)) " warning line — top up"
               } @else if let Some((accounts, each)) = affords {
                  "Buys about " (whole(accounts)) " accounts at " (price(each))
               } @else if settings.reserve_usd > 0.0 {
                  (money(settings.reserve_usd)) " of it is kept back"
               } @else {
                  "Read from the seller at every look"
               }
            },
            if stale { "bad" } else if low { "warn" } else { "" },
         ))
         (kpi(
            "X accounts in stock",
            &stock,
            html! {
               @if let Some(each) = seller.cheapest_usd {
                  "From " (price(each)) " each · cap " (price(settings.max_unit_price_usd))
               } @else if seller.x_in_stock == Some(0) {
                  "Sold out"
                  @if seller.other_lines == 1 {
                     " · 1 mailbox line is never bought"
                  } @else if seller.other_lines > 1 {
                     " · " (seller.other_lines) " mailbox lines are never bought"
                  }
               } @else {
                  "Not read yet"
               }
            },
            "",
         ))
         (kpi(
            "Search budget ceiling",
            &format!("{}/min", whole(panel.per_minute())),
            html! {
               "Buys under " (format_with_commas(i64::from(settings.threshold_per_minute)))
               " · refills to " (format_with_commas(i64::from(settings.target_per_minute)))
            },
            if under { "warn" } else { "" },
         ))
         (kpi(
            "Search accounts held",
            &count(held),
            html! {
               (count(waiting)) " awaiting verification · " (count(resting)) " cooling down · "
               @if panel.shortfall > 0 {
                  (count(u64::from(panel.shortfall))) " short of the " (count(wanted)) " the target needs"
               } @else {
                  "enough for the " (count(wanted)) " the target needs"
               }
               @if overdue > 0 {
                  " · " (count(overdue)) " more unverified for over 3 h, not counted"
               }
            },
            "",
         ))
         (kpi(
            "View-clean / view-pass held",
            &count(panel.view_capacity.total() as u64),
            html! {
               (count(panel.view_capacity.public_ready as u64)) " view-clean · "
               (count(panel.view_capacity.pass_ready as u64)) " view-pass"
               @if settings.destination == Destination::View {
                  " · buys under " (format_with_commas(i64::from(settings.view_threshold_accounts)))
                  ", refills to " (format_with_commas(i64::from(settings.view_target_accounts)))
               }
            },
            if settings.destination == Destination::View && under { "warn" } else { "" },
         ))
         (kpi(
            "Spent, last 24 h",
            &money(totals.day.spent_usd),
            html! {
               "of " (money(settings.daily_budget_usd)) " a day"
               @if totals.committed_day_usd > totals.day.spent_usd + 0.000_01 {
                  " · " (money(totals.committed_day_usd - totals.day.spent_usd)) " more may have been charged"
               }
            },
            spent_modifier,
         ))
         (kpi(
            "Accounts bought, last 24 h",
            &count(totals.day.accounts),
            html! {
               "7 d " (count(totals.week.accounts)) " · 30 d " (count(totals.month.accounts))
               " · all " (count(totals.all.accounts))
            },
            "",
         ))
         (kpi(
            "Public / search-pass",
            &format!("{} / {}", count(totals.public_accounts), count(totals.pass_accounts)),
            html! {
               "Bought accounts by pool · " (trim_percent(settings.public_share_percent))
               "% public, " (trim_percent(100.0 - settings.public_share_percent)) "% search-pass"
            },
            "",
         ))
         (kpi(
            "Spent in total",
            &money(totals.all.spent_usd),
            html! {
               "7 d " (money(totals.week.spent_usd)) " · 30 d " (money(totals.month.spent_usd))
               " · " (counted(totals.all.orders, "order", "orders"))
            },
            "",
         ))
      }
   }
}

/// `3` for 3.0, `2.5` for 2.5.
fn trim_percent(value: f64) -> String {
   let text = format!("{value:.2}");
   text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

/// The search pools against the threshold and the target, in accounts.
fn gauge(panel: &Panel) -> Markup {
   let settings = &panel.settings;
   if settings.destination == Destination::View {
      let vc = panel.view_capacity;
      let pub_clean = vc.public_ready as f64;
      let pass_clean = vc.pass_ready as f64;
      let threshold = f64::from(settings.view_threshold_accounts);
      let target = f64::from(settings.view_target_accounts);
      let scale = ((pub_clean + pass_clean).max(target) * 1.06).max(1.0);
      let at = |accounts: f64| (accounts * 100.0 / scale).clamp(0.0, 100.0);
      let bar = |from: f64, width: f64| (format!("{:.2}", at(from)), format!("{:.2}", at(width)));
      let (pub_x, pub_w) = bar(0.0, pub_clean);
      let (pass_x, pass_w) = bar(pub_clean, pass_clean);
      let mark = |accounts: f64| format!("{:.2}", (at(accounts) - 0.3).max(0.0));
      return html! {
         div class="autobuy-gauge" {
            svg
               class="admin-bar-svg autobuy-gauge-svg"
               viewBox="0 0 100 10"
               preserveAspectRatio="none"
               role="img"
               aria-label="Clean view accounts held against the threshold and the target"
            {
               rect x=(pub_x) y="0" width=(pub_w) height="10" class="admin-bar-fill--free" {}
               rect x=(pass_x) y="0" width=(pass_w) height="10" class="admin-bar-fill--busy" {}
               rect x=(mark(threshold)) y="0" width="0.6" height="10" class="autobuy-mark autobuy-mark--threshold" {
                  title { "Buys under " (count(threshold as u64)) " clean view accounts" }
               }
               rect x=(mark(target)) y="0" width="0.6" height="10" class="autobuy-mark autobuy-mark--target" {
                  title { "Refills to " (count(target as u64)) " clean view accounts" }
               }
            }
            div class="admin-bar-legend" {
               span { i class="admin-legend-swatch admin-legend-swatch--free" {} (count(vc.public_ready as u64)) " public view-clean" }
               span { i class="admin-legend-swatch admin-legend-swatch--busy" {} (count(vc.pass_ready as u64)) " view-pass" }
               span { i class="admin-legend-swatch autobuy-swatch--threshold" {} "threshold " (count(threshold as u64)) }
               span { i class="admin-legend-swatch autobuy-swatch--target" {} "target " (count(target as u64)) }
            }
         }
      };
   }
   let capacity = panel.capacity;
   let ready = capacity.ready() as f64;
   let resting = (capacity.public.recovering + capacity.pass.recovering) as f64;
   let waiting = (capacity.public.unverified + capacity.pass.unverified) as f64;
   let threshold = accounts_for(settings.threshold_per_minute) as f64;
   let target = accounts_for(settings.target_per_minute) as f64;
   // Room past whichever is larger, so the last mark is not on the edge.
   let scale = ((ready + resting + waiting).max(target) * 1.06).max(1.0);
   let at = |accounts: f64| (accounts * 100.0 / scale).clamp(0.0, 100.0);
   let bar = |from: f64, width: f64| (format!("{:.2}", at(from)), format!("{:.2}", at(width)));
   let (ready_x, ready_w) = bar(0.0, ready);
   let (resting_x, resting_w) = bar(ready, resting);
   let (waiting_x, waiting_w) = bar(ready + resting, waiting);
   let mark = |accounts: f64| format!("{:.2}", (at(accounts) - 0.3).max(0.0));

   html! {
      div class="autobuy-gauge" {
         svg
            class="admin-bar-svg autobuy-gauge-svg"
            viewBox="0 0 100 10"
            preserveAspectRatio="none"
            role="img"
            aria-label="Search accounts held against the threshold and the target"
         {
            rect x=(ready_x) y="0" width=(ready_w) height="10" class="admin-bar-fill--free" {}
            rect x=(resting_x) y="0" width=(resting_w) height="10" class="admin-bar-fill--resting" {}
            rect x=(waiting_x) y="0" width=(waiting_w) height="10" class="admin-bar-fill--busy" {}
            rect x=(mark(threshold)) y="0" width="0.6" height="10" class="autobuy-mark autobuy-mark--threshold" {
               title { "Buys under " (count(threshold as u64)) " verified accounts" }
            }
            rect x=(mark(target)) y="0" width="0.6" height="10" class="autobuy-mark autobuy-mark--target" {
               title { "Refills to " (count(target as u64)) " accounts held" }
            }
         }
         div class="admin-bar-legend" {
            span { i class="admin-legend-swatch admin-legend-swatch--free" {} (count(ready as u64)) " verified (the ceiling)" }
            span { i class="admin-legend-swatch admin-legend-swatch--resting" {} (count(resting as u64)) " cooling down" }
            span { i class="admin-legend-swatch admin-legend-swatch--busy" {} (count(waiting as u64)) " awaiting verification" }
            span { i class="admin-legend-swatch autobuy-swatch--threshold" {} "threshold " (count(threshold as u64)) }
            span { i class="admin-legend-swatch autobuy-swatch--target" {} "target " (count(target as u64)) }
            span {
               "held: " (count(capacity.public.owned() as u64)) " public · "
               (count(capacity.pass.owned() as u64)) " search-pass"
            }
         }
      }
   }
}

fn standing_badge(standing: &str) -> &'static str {
   match standing {
      "buyable" => "admin-badge admin-badge--ok",
      "untested" => "admin-badge admin-badge--search",
      "blocked" => "admin-badge admin-badge--bad",
      _ => "admin-badge admin-badge--neutral",
   }
}

fn products(rows: &[ProductPanel]) -> Markup {
   if rows.is_empty() {
      return html! {};
   }
   html! {
      div class="admin-table-wrap" {
         table class="admin-table" {
            caption {
               "X accounts the seller lists. A product never bought before gets a small first order; one whose delivery does not import is blocked until it is allowed again."
            }
            thead {
               tr {
                  th scope="col" { "Product" }
                  th scope="col" { "Each" }
                  th scope="col" { "In stock" }
                  th scope="col" { "Standing" }
                  th scope="col" { "Last delivery" }
                  th scope="col" { "" }
               }
            }
            tbody {
               @for row in rows {
                  tr {
                     th scope="row" {
                        (row.line.platform) " / " (row.line.format_label)
                        small class="autobuy-sub" { (row.line.parse_type) }
                     }
                     td class="admin-nowrap" {
                        @if let Some(each) = row.unit_price { (price(each)) } @else { "—" }
                     }
                     td { (count(u64::from(row.available))) }
                     td { span class=(standing_badge(&row.standing)) { (row.standing) } }
                     td class="admin-col-evidence autobuy-note" {
                        @if row.note.is_empty() { "—" } @else { (row.note) }
                     }
                     td {
                        @if row.verdict == Some(Verdict::Blocked) {
                           button
                              class="admin-btn admin-btn--sm autobuy-allow"
                              type="button"
                              data-platform=(row.line.platform)
                              data-format=(row.line.format_label)
                              data-parse=(row.line.parse_type)
                           {
                              "Allow again"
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

fn manual(panel: &Panel) -> Markup {
   let settings = &panel.settings;
   let dest = settings.destination;
   html! {
      div id="autobuy-manual" class="autobuy-manual" {
         label for="autobuy-quantity" { "Buy now" }
         input
            id="autobuy-quantity"
            type="number"
            min="1"
            max=(crate::autobuy::MANUAL_MAX)
            step="1"
            inputmode="numeric"
            placeholder="accounts"
            aria-describedby="autobuy-manual-hint";
         select id="autobuy-buy-destination" aria-label="Destination pools for manual order" {
            option value="view" selected[dest == Destination::View] {
               "View pools (view-clean / view-pass)"
            }
            option value="search" selected[dest == Destination::Search] {
               "Search pools (search / search-pass)"
            }
         }
         button id="autobuy-buy" class="admin-btn" type="button" { "Buy" }
         p id="autobuy-manual-hint" class="admin-hint" {
            "Orders this many accounts now, whatever the ceiling. The price cap, the daily budget and the wallet reserve still hold, and the delivery is split "
            (trim_percent(settings.public_share_percent)) "% " (dest.public_label()) ", "
            (trim_percent(100.0 - settings.public_share_percent)) "% " (dest.pass_label()) "."
            @if !settings.coupon_code.is_empty() {
               " Attaches coupon "
               strong { (settings.coupon_code) }
               " (retries without it if refused)."
            }
         }
      }
   }
}

fn number(
   name: &str,
   label: &str,
   value: String,
   (min, max, step): (&str, &str, &str),
   hint: &str,
) -> Markup {
   let id = format!("autobuy-{name}");
   html! {
      label class="autobuy-field" for=(id) {
         span class="autobuy-label" { (label) }
         input
            id=(id)
            type="number"
            data-autobuy=(name)
            value=(value)
            min=(min)
            max=(max)
            step=(step)
            required;
         span class="autobuy-hint" { (hint) }
      }
   }
}

fn settings_form(panel: &Panel) -> Markup {
   let settings = &panel.settings;
   html! {
      details id="autobuy-settings" class="admin-details" {
         summary {
            @if settings.destination == Destination::View {
               "Settings — View pools, buy under "
               (format_with_commas(i64::from(settings.view_threshold_accounts)))
               " clean accounts, refill to "
               (format_with_commas(i64::from(settings.view_target_accounts)))
               ", " (money(settings.daily_budget_usd)) " a day, "
               (trim_percent(settings.public_share_percent)) "% view-clean / "
               (trim_percent(100.0 - settings.public_share_percent)) "% view-pass"
            } @else {
               "Settings — buy under " (format_with_commas(i64::from(settings.threshold_per_minute)))
               "/min, refill to " (format_with_commas(i64::from(settings.target_per_minute)))
               "/min, " (money(settings.daily_budget_usd)) " a day, "
               (trim_percent(settings.public_share_percent)) "% public"
            }
            @if !settings.coupon_code.is_empty() {
               ", coupon " (settings.coupon_code)
            }
         }
         div class="autobuy-form" {
            label class="autobuy-check autobuy-check--main" for="autobuy-enabled" {
               input id="autobuy-enabled" type="checkbox" data-autobuy="enabled" checked[settings.enabled];
               span {
                  strong { "Buy automatically" }
                  " — off, it keeps watching and says what it would buy, and places no order."
               }
            }

            h3 class="autobuy-group" { "Where accounts go" }
            div class="autobuy-grid" {
               label class="autobuy-field autobuy-field--wide" for="autobuy-destination" {
                  span class="autobuy-label" { "Destination pools" }
                  select id="autobuy-destination" data-autobuy="destination" {
                     option value="view" selected[settings.destination == Destination::View] {
                        "View-clean pools — public view-clean + search-pass view-pass"
                     }
                     option value="search" selected[settings.destination == Destination::Search] {
                        "Search pools — public search + search-pass"
                     }
                  }
                  span class="autobuy-hint" {
                     "Controls which pools auto-buy monitors and imports deliveries into. Public pool share (%) splits each delivery between public view-clean and view-pass (in View mode), or between public search and search-pass (in Search mode)."
                  }
               }
            }

            h3 class="autobuy-group" { "When to buy" }
            div class="autobuy-grid" {
               (number(
                  "threshold_per_minute",
                  "Buy under (searches/min)",
                  settings.threshold_per_minute.to_string(),
                  ("1", "1000000", "1"),
                  "The search budget ceiling that triggers an order (Search mode).",
               ))
               (number(
                  "target_per_minute",
                  "Refill to (searches/min)",
                  settings.target_per_minute.to_string(),
                  ("1", "1000000", "1"),
                  "Accounts are bought until the search pools hold enough for this (Search mode).",
               ))
               (number(
                  "view_threshold_accounts",
                  "View-clean buy under (accounts)",
                  settings.view_threshold_accounts.to_string(),
                  ("1", "1000000", "1"),
                  "Clean view account count (view-clean + view-pass) that triggers an order (View mode).",
               ))
               (number(
                  "view_target_accounts",
                  "View-clean refill to (accounts)",
                  settings.view_target_accounts.to_string(),
                  ("1", "1000000", "1"),
                  "Accounts are bought until view-clean + view-pass hold this many clean accounts (View mode).",
               ))
               (number(
                  "sustain_minutes",
                  "Stay under for (min)",
                  settings.sustain_minutes.to_string(),
                  ("0", "1440", "1"),
                  "A dip shorter than this is ignored.",
               ))
               (number(
                  "cooldown_minutes",
                  "Between rounds (min)",
                  settings.cooldown_minutes.to_string(),
                  ("1", "1440", "1"),
                  "Doubles after each order the seller refuses.",
               ))
               (number(
                  "check_seconds",
                  "Look every (s)",
                  settings.check_seconds.to_string(),
                  ("15", "3600", "1"),
                  "How often the pools, the wallet and the stock are read.",
               ))
            }

            h3 class="autobuy-group" { "How much" }
            div class="autobuy-grid" {
               (number(
                  "min_order",
                  "Smallest order",
                  settings.min_order.to_string(),
                  ("1", "5000", "1"),
                  "A smaller shortfall is rounded up to this.",
               ))
               (number(
                  "max_order",
                  "Largest order",
                  settings.max_order.to_string(),
                  ("1", "5000", "1"),
                  "Accounts in one order.",
               ))
               (number(
                  "trial_order",
                  "Trial order",
                  settings.trial_order.to_string(),
                  ("1", "1000", "1"),
                  "First order of a product never bought before.",
               ))
               (number(
                  "public_share_percent",
                  "Public pool share (%)",
                  trim_percent(settings.public_share_percent),
                  ("0", "100", "0.1"),
                  "Of each delivery: % to public search (or public view-clean in View mode); the rest goes to search-pass (or view-pass).",
               ))
            }

            h3 class="autobuy-group" { "Money" }
            div class="autobuy-grid" {
               (number(
                  "max_unit_price_usd",
                  "Highest price each ($)",
                  trim_money(settings.max_unit_price_usd),
                  ("0.0001", "100", "0.0001"),
                  "Dearer stock is left alone.",
               ))
               (number(
                  "daily_budget_usd",
                  "Daily budget ($)",
                  trim_money(settings.daily_budget_usd),
                  ("0", "1000000", "0.01"),
                  "The most spent in any 24 hours.",
               ))
               (number(
                  "reserve_usd",
                  "Keep in wallet ($)",
                  trim_money(settings.reserve_usd),
                  ("0", "1000000", "0.01"),
                  "No order takes the balance under this.",
               ))
               (number(
                  "low_balance_usd",
                  "Warn under ($)",
                  trim_money(settings.low_balance_usd),
                  ("0", "1000000", "0.01"),
                  "The balance is flagged here once it is lower.",
               ))
               label class="autobuy-field" for="autobuy-coupon_code" {
                  span class="autobuy-label" { "Coupon code" }
                  input
                     id="autobuy-coupon_code"
                     type="text"
                     data-autobuy="coupon_code"
                     value=(settings.coupon_code)
                     maxlength="64"
                     autocomplete="off"
                     spellcheck="false"
                     placeholder="none";
                  span class="autobuy-hint" { "Attached to each order. If rejected, the order is retried without it." }
               }
            }

            h3 class="autobuy-group" { "What to buy" }
            div class="autobuy-grid" {
               fieldset class="autobuy-field autobuy-platforms" {
                  legend class="autobuy-label" { "Platforms" }
                  @for platform in X_PLATFORMS {
                     label class="autobuy-check" {
                        input
                           type="checkbox"
                           data-autobuy-platform=(platform)
                           checked[settings.buys_platform(platform)];
                        span { (platform) }
                     }
                  }
                  span class="autobuy-hint" { "Microsoft mailboxes are never bought." }
               }
               label class="autobuy-field autobuy-field--wide" for="autobuy-product_filter" {
                  span class="autobuy-label" { "Only products containing" }
                  input
                     id="autobuy-product_filter"
                     type="text"
                     data-autobuy="product_filter"
                     value=(settings.product_filter)
                     maxlength="120"
                     autocomplete="off"
                     spellcheck="false"
                     placeholder="any X product";
                  span class="autobuy-hint" { "Matched against the format and the parse type. Empty buys the cheapest." }
               }
            }

            div class="autobuy-actions" {
               button id="autobuy-save" class="admin-btn admin-btn--primary" type="button" { "Save settings" }
               button id="autobuy-discard" class="admin-btn" type="button" { "Discard changes" }
               span class="admin-hint" { "The page stops refreshing while a field is being changed." }
            }
         }
      }
   }
}

/// A dollar amount for a number input: `20`, `0.05`, `0.0048`.
fn trim_money(value: f64) -> String {
   let text = format!("{value:.4}");
   text.trim_end_matches('0').trim_end_matches('.').to_owned()
}

fn stage_badge(stage: Stage) -> (&'static str, &'static str) {
   match stage {
      Stage::Placing => ("admin-badge admin-badge--warn", "placing"),
      Stage::Paid => ("admin-badge admin-badge--warn", "paid, not delivered"),
      Stage::Delivered => ("admin-badge admin-badge--warn", "importing"),
      Stage::Imported => ("admin-badge admin-badge--ok", "imported"),
      Stage::Failed => ("admin-badge admin-badge--neutral", "refused"),
      Stage::Review => ("admin-badge admin-badge--bad", "needs a look"),
      Stage::Dismissed => ("admin-badge admin-badge--neutral", "dismissed"),
   }
}

fn pool_label(pool: &str) -> &str {
   match pool {
      "search" => "public search",
      "search-pass" => "search-pass",
      "view" | "" => "view",
      "reserve" => "reserve",
      "selling" | "selling_claimed" => "for sale",
      "selling-suspended" | "selling_suspended_claimed" => "for sale (suspended)",
      "selling_dead" => "rejected",
      "sold" => "sold",
      other => other,
   }
}

/// The newest accounts in the store, with a link to inspect each, so an
/// operator does not have to hunt for a just-imported account in the other
/// panels.
fn recent_imports(rows: &[RecentAccount]) -> Markup {
   html! {
      details id="autobuy-recent" class="admin-details" open[!rows.is_empty()] {
         summary {
            "Recently imported accounts ("
            @if rows.is_empty() { "none yet" } @else { "latest " (rows.len()) }
            ")"
         }
         p class="admin-hint" {
            "The newest accounts in the store — from auto-buy orders, X Login jobs and manual \
             imports. Inspect one to see its status, cookies and search history without searching \
             the other panels. "
            a class="admin-text-link" href="/admin/stats/recent" {
               "Open full Recently imported page →"
            }
         }
         @if rows.is_empty() {
            p class="admin-empty" { "No account has been imported yet." }
         } @else {
            div class="admin-table-wrap admin-stats-table-scroll" role="region"
               aria-label="Recently imported accounts" tabindex="0"
            {
               table class="admin-table" {
                  thead {
                     tr {
                        th scope="col" { "Account" }
                        th scope="col" { "Pool" }
                        th scope="col" { "Cookies" }
                        th scope="col" { "Inspect" }
                     }
                  }
                  tbody {
                     @for account in rows {
                        (recent_row(account))
                     }
                  }
               }
            }
         }
      }
   }
}

fn recent_row(account: &RecentAccount) -> Markup {
   let inspect = format!("/admin/stats/sessions/{}", account.id);
   let exportable = account.kind == SessionKind::Cookie && account.has_ct0;
   html! {
      tr {
         th scope="row" {
            a href=(inspect) { "@" (account.username) }
            small class="autobuy-sub" { "#" (account.id) }
         }
         td class="admin-nowrap" {
            span class="admin-badge admin-badge--neutral" { (pool_label(&account.pool)) }
         }
         td class="admin-nowrap" {
            @if account.kind != SessionKind::Cookie {
               span class="admin-muted" { "oauth" }
            } @else if account.has_ct0 {
               span class="admin-badge admin-badge--ok" { "ct0 ✓" }
            } @else {
               span class="admin-badge admin-badge--warn" { "no ct0" }
            }
         }
         td class="admin-nowrap" {
            div class="admin-row-actions" {
               a class="admin-btn admin-btn--sm" href=(inspect) { "Inspect" }
               @if exportable {
                  button
                     class="admin-btn admin-btn--sm admin-out-copy-cookies"
                     type="button"
                     data-session=(account.id)
                     data-username=(account.username)
                     title="Fetch and copy Cookie-Editor JSON to clipboard"
                  {
                     "Copy cookies"
                  }
                  a
                     class="admin-btn admin-btn--sm"
                     href=(format!("/admin/stats/sessions/{}/cookies", account.id))
                     download=(format!("account-{}-cookies.json", account.id))
                     title="Download Cookie-Editor JSON"
                  {
                     "JSON"
                  }
               }
            }
         }
      }
   }
}

const fn login_stage_badge(stage: LoginStage) -> (&'static str, &'static str) {
   match stage {
      LoginStage::Creating => ("admin-badge admin-badge--warn", "submitting"),
      LoginStage::Running => ("admin-badge admin-badge--warn", "signing in"),
      LoginStage::Cancelling => ("admin-badge admin-badge--warn", "cancelling"),
      LoginStage::Delivered => ("admin-badge admin-badge--warn", "importing"),
      LoginStage::Imported => ("admin-badge admin-badge--ok", "imported"),
      LoginStage::Failed => ("admin-badge admin-badge--bad", "failed"),
      LoginStage::Cancelled => ("admin-badge admin-badge--neutral", "cancelled"),
   }
}

/// The X Login tool: paste account lines, sign them in for `auth_token` and
/// `ct0`, and watch the jobs run.
fn logins(panel: &Panel) -> Markup {
   let login = &panel.login;
   let settings = &panel.settings;
   let max_lines = login
      .max_job_lines
      .unwrap_or(crate::autobuy::LOGIN_MAX_LINES);
   let unit = login.unit_price_usd.unwrap_or(0.0);
   let per_thousand = login.price_per_1000_usd.unwrap_or(unit * 1000.0);
   html! {
      section id="autobuy-login" class="admin-gate-card autobuy-login" {
         div class="autobuy-login-head" {
            h2 { "X Login — sign accounts in" }
            div class="admin-badge-row" {
               @if !login.available {
                  span class="admin-badge admin-badge--warn" { "price unknown" }
               } @else if !login.enabled {
                  span class="admin-badge admin-badge--neutral" { "off at the seller" }
               } @else {
                  span class="admin-badge admin-badge--ok" { "ready" }
               }
               @if login.active > 0 {
                  span class="admin-badge admin-badge--warn" {
                     (counted(u64::from(login.active), "job running", "jobs running"))
                  }
               }
            }
         }
         p class="admin-hint" {
            "Paste " strong { "username:password:2fa_secret" } " lines. The seller signs each into \
             X and returns its " strong { "auth_token" } " and " strong { "ct0" } ", which are \
             imported into the pools, split "
            (trim_percent(settings.public_share_percent)) "% public, "
            (trim_percent(100.0 - settings.public_share_percent)) "% search-pass. You are charged \
             only for logins that succeed or definitely fail (wrong password, suspended, locked, \
             2FA failed); our-side and invalid-2FA lines are free."
         }
         @if let Some(error) = &login.meta_error {
            p class="admin-notice admin-notice--warn" {
               "The X Login price could not be read just now (" (error) "). You can still queue a \
                job; it starts once the seller answers."
            }
         }
         @if login.available && !login.enabled {
            p class="admin-notice admin-notice--warn" {
               "The seller has the X Login tool switched off right now."
            }
         }

         div class="admin-kpi-row autobuy-login-figures" {
            (kpi(
               "Price",
               &format!("{} / 1,000", money(per_thousand)),
               html! {
                  (price(unit)) " each · up to "
                  (format_with_commas(i64::from(max_lines))) " a job"
               },
               "",
            ))
            (kpi(
               "Wallet balance",
               &panel.seller.balance_usd.map_or_else(|| "—".to_owned(), money),
               html! { "On logins, last 24 h: " (money(login.totals.captured_day_usd)) },
               "",
            ))
            (kpi(
               "Signed in",
               &count(login.totals.accounts),
               html! {
                  (count(login.totals.public_accounts)) " public · "
                  (count(login.totals.pass_accounts)) " search-pass"
               },
               "",
            ))
            (kpi(
               "Captured",
               &money(login.totals.captured_usd),
               html! {
                  (money(login.totals.refunded_usd)) " refunded · "
                  (counted(login.totals.jobs, "job", "jobs"))
               },
               "",
            ))
         }

         div id="autobuy-login-form" class="autobuy-login-form" {
            label class="autobuy-label" for="autobuy-login-lines" {
               "Accounts — one username:password:2fa_secret per line"
            }
            textarea
               id="autobuy-login-lines"
               class="autobuy-login-lines"
               rows="6"
               placeholder="username:password:2fa_secret"
               spellcheck="false"
               autocomplete="off"
               autocapitalize="off"
               data-login-unit=(unit)
               data-login-max=(max_lines) {}
            div class="autobuy-actions" {
               select id="autobuy-login-destination" aria-label="Destination pools for X Login job" {
                  option value="view" selected[panel.settings.destination == Destination::View] {
                     "View pools (view-clean / view-pass)"
                  }
                  option value="search" selected[panel.settings.destination == Destination::Search] {
                     "Search pools (search / search-pass)"
                  }
               }
               button id="autobuy-login-start" class="admin-btn admin-btn--primary" type="button" {
                  "Sign in"
               }
               span id="autobuy-login-estimate" class="admin-hint" {
                  "Up to " (format_with_commas(i64::from(max_lines))) " lines a job."
               }
            }
         }

         @if let Some(error) = &login.error {
            p class="admin-notice admin-notice--warn" {
               "The login jobs could not be read (" (error) ")."
            }
         }
         (login_jobs(&login.jobs))
      }
   }
}

fn login_jobs(rows: &[LoginJob]) -> Markup {
   html! {
      details id="autobuy-login-jobs" class="admin-details"
         open[rows.iter().any(|job| job.stage.in_flight())]
      {
         summary {
            "Login jobs ("
            @if rows.is_empty() { "none yet" } @else { "latest " (rows.len()) }
            ")"
         }
         @if rows.is_empty() {
            p class="admin-empty" { "No login job has been run." }
         } @else {
            div class="admin-table-wrap admin-stats-table-scroll" role="region"
               aria-label="X Login jobs" tabindex="0"
            {
               table class="admin-table" {
                  thead {
                     tr {
                        th scope="col" { "Started (local)" }
                        th scope="col" { "Lines" }
                        th scope="col" { "State" }
                        th scope="col" { "Signed in" }
                        th scope="col" { "Failed" }
                        th scope="col" { "Captured" }
                        th scope="col" { "Public" }
                        th scope="col" { "Search-pass" }
                        th scope="col" { "Note" }
                     }
                  }
                  tbody {
                     @for job in rows {
                        (login_job_row(job))
                     }
                  }
               }
            }
         }
      }
   }
}

fn login_job_row(job: &LoginJob) -> Markup {
   let (badge, state) = login_stage_badge(job.stage);
   html! {
      tr {
         th scope="row" class="admin-col-time" {
            (minute_label(job.created_at))
            small class="autobuy-sub" { "Job #" (job.id) }
         }
         td class="admin-nowrap" { (job.line_count) }
         td class="admin-nowrap" {
            span class=(badge) { (state) }
            @if job.stage.in_flight() {
               " "
               button
                  class="admin-btn admin-btn--sm autobuy-login-cancel"
                  type="button"
                  data-job=(job.id)
               {
                  "Cancel"
               }
            }
         }
         td { (job.success) }
         td class="admin-nowrap" {
            (job.failed)
            @if job.errors > 0 {
               small class="admin-muted" { (job.errors) " free" }
            }
         }
         td class="admin-nowrap" {
            (money(job.captured_usd))
            @if job.refunded_usd > 0.0 {
               small class="admin-muted" { (money(job.refunded_usd)) " back" }
            }
         }
         td {
            @if let Some(part) = job.public { (part.imported) } @else { "—" }
         }
         td {
            @if let Some(part) = job.pass { (part.imported) } @else { "—" }
         }
         td class="admin-col-evidence autobuy-note" {
            @if job.note.is_empty() { "—" } @else { (job.note) }
         }
      }
   }
}

fn orders(rows: &[Order]) -> Markup {
   html! {
      details id="autobuy-orders" class="admin-details" open[!rows.is_empty()] {
         summary {
            "Orders ("
            @if rows.is_empty() { "none yet" } @else { "latest " (rows.len()) }
            ")"
         }
         @if rows.is_empty() {
            p class="admin-empty" { "No order has been placed." }
         } @else {
            div class="admin-table-wrap admin-stats-table-scroll" role="region" aria-label="Account orders" tabindex="0" {
               table class="admin-table" {
                  thead {
                     tr {
                        th scope="col" { "Placed (local)" }
                        th scope="col" { "By" }
                        th scope="col" { "Product" }
                        th scope="col" { "Accounts" }
                        th scope="col" { "Cost" }
                        th scope="col" { "State" }
                        th scope="col" { "Public" }
                        th scope="col" { "Search-pass" }
                        th scope="col" { "Not added" }
                        th scope="col" { "Seller order" }
                        th scope="col" { "Note" }
                     }
                  }
                  tbody {
                     @for order in rows {
                        (order_row(order))
                     }
                  }
               }
            }
         }
      }
   }
}

fn order_row(order: &Order) -> Markup {
   let (badge, state) = stage_badge(order.stage);
   let duplicates =
      order.public.map_or(0, |part| part.duplicates) + order.pass.map_or(0, |part| part.duplicates);
   let invalid =
      order.public.map_or(0, |part| part.invalid) + order.pass.map_or(0, |part| part.invalid);
   html! {
      tr {
         th scope="row" class="admin-col-time" {
            (minute_label(order.created_at))
            small class="autobuy-sub" { "Order #" (order.id) }
         }
         td class="admin-nowrap" {
            (match order.trigger { Trigger::Auto => "auto", Trigger::Manual => "manual" })
            " "
            span class=(if order.destination == Destination::View { "admin-badge admin-badge--ok" } else { "admin-badge admin-badge--neutral" }) {
               (order.destination.as_str())
            }
            @if order.trial {
               " "
               span class="admin-badge admin-badge--search" { "trial" }
            }
         }
         td {
            (order.line.platform) " / " (order.line.format_label)
            small class="admin-muted" { (price(order.unit_price_usd)) " each" }
         }
         td class="admin-nowrap" {
            (order.quantity)
            @if order.charged() && order.paid_quantity != order.quantity {
               small class="admin-muted" { (order.paid_quantity) " charged" }
            }
         }
         td class="admin-nowrap" {
            @if order.charged() {
               (money(order.total_usd))
            } @else if order.in_doubt() {
               "≤ " (money(f64::from(order.quantity) * order.unit_price_usd))
            } @else {
               "—"
            }
         }
         td class="admin-nowrap" {
            span class=(badge) { (state) }
            @if order.stage == Stage::Review {
               " "
               button
                  class="admin-btn admin-btn--sm autobuy-dismiss"
                  type="button"
                  data-order=(order.id)
               {
                  "Dismiss"
               }
            }
         }
         td {
            @if let Some(part) = order.public { (part.imported) } @else { "—" }
         }
         td {
            @if let Some(part) = order.pass { (part.imported) } @else { "—" }
         }
         td class="admin-nowrap" {
            @if order.public.is_some() || order.pass.is_some() {
               @if duplicates == 0 && invalid == 0 {
                  "0"
               } @else {
                  (duplicates) " held · " (invalid) " invalid"
               }
            } @else {
               "—"
            }
         }
         td class="admin-nowrap" {
            @if order.seller_order_code.is_empty() {
               "—"
            } @else {
               (order.seller_order_code)
               @if !order.seller_status.is_empty() {
                  small class="admin-muted" { (order.seller_status) }
               }
            }
         }
         td class="admin-col-evidence autobuy-note" {
            @if order.note.is_empty() { "—" } @else { (order.note) }
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::autobuy::tests::panels;

   fn rendered(panel: &Panel) -> String {
      let markup = content(panel, &[], 1_800_000_090).into_string();
      // The admin pages are served with a policy that allows neither.
      assert!(!markup.contains("style=\""), "inline style");
      assert!(!markup.contains("<script"), "inline script");
      markup
   }

   #[tokio::test]
   async fn sold_out_shows_the_balance_the_stock_and_why_nothing_is_bought() {
      let markup = rendered(&panels::sold_out().await);
      assert!(markup.contains("id=\"stats-autobuy\""));
      assert!(markup.contains("Auto-buy on"));
      assert!(markup.contains(
         "<span id=\"autobuy-state\" class=\"admin-badge admin-badge--warn\">Waiting for \
          stock</span>"
      ));
      assert!(markup.contains("admin-gate-card admin-gate-card--warn"));
      assert!(
         markup.contains("The search budget ceiling is 800/min, under the 2,000/min threshold.")
      );
      assert!(markup.contains("268 accounts short of the 2,300/min target"));
      // The figures the operator asked for.
      assert!(markup.contains("<dt>Wallet balance</dt><dd>$32.80</dd>"));
      assert!(markup.contains("<dt>X accounts in stock</dt><dd>0</dd>"));
      assert!(markup.contains("Sold out · 1 mailbox line is never bought"));
      assert!(markup.contains("<dt>Search budget ceiling</dt><dd>800/min</dd>"));
      assert!(markup.contains("Buys under 2,000 · refills to 2,300"));
      assert!(markup.contains("<dt>Search accounts held</dt><dd>422</dd>"));
      assert!(markup.contains("182 awaiting verification"));
      assert!(markup.contains("268 short of the 690 the target needs"));
      assert!(markup.contains("<dt>Spent, last 24 h</dt><dd>$0.00</dd>"));
      assert!(markup.contains("of $20.00 a day"));
      assert!(markup.contains("3% public, 97% search-pass"));
      assert!(markup.contains("@tester"));
      assert!(markup.contains("0000...ffff"));
      assert!(markup.contains("No order has been placed."));
      // The ceiling is under the threshold, so that figure is flagged.
      assert!(
         markup
            .contains("admin-kpi--warn admin-stats-metric--warn\"><dt>Search budget ceiling</dt>")
      );
      // No X product is listed, so there is no product table.
      assert!(!markup.contains("X accounts the seller lists"));
   }

   #[tokio::test]
   async fn every_setting_is_on_the_form_with_its_value() {
      let markup = rendered(&panels::sold_out().await);
      assert!(markup.contains("<details id=\"autobuy-settings\" class=\"admin-details\">"));
      assert!(
         markup.contains(
            "Settings — buy under 2,000/min, refill to 2,300/min, $20.00 a day, 3% public"
         )
      );
      assert!(markup.contains(
         "<input id=\"autobuy-enabled\" type=\"checkbox\" data-autobuy=\"enabled\" checked>"
      ));
      for (name, value) in [
         ("threshold_per_minute", "2000"),
         ("target_per_minute", "2300"),
         ("sustain_minutes", "0"),
         ("cooldown_minutes", "5"),
         ("check_seconds", "60"),
         ("min_order", "25"),
         ("max_order", "500"),
         ("trial_order", "10"),
         ("public_share_percent", "3"),
         ("max_unit_price_usd", "0.05"),
         ("daily_budget_usd", "20"),
         ("reserve_usd", "0"),
         ("low_balance_usd", "5"),
      ] {
         let field = format!("type=\"number\" data-autobuy=\"{name}\" value=\"{value}\"");
         assert!(markup.contains(&field), "{field}");
      }
      for platform in ["web", "android", "ios"] {
         let field =
            format!("<input type=\"checkbox\" data-autobuy-platform=\"{platform}\" checked>");
         assert!(markup.contains(&field), "{field}");
      }
      assert!(!markup.contains("data-autobuy-platform=\"email\""));
      assert!(markup.contains("data-autobuy=\"product_filter\" value=\"\""));
      assert!(markup.contains("data-autobuy=\"coupon_code\" value=\"\""));
      for control in [
         "id=\"autobuy-save\"",
         "id=\"autobuy-discard\"",
         "id=\"autobuy-check\"",
         "id=\"autobuy-buy\"",
         "id=\"autobuy-quantity\"",
         "id=\"autobuy-status\"",
      ] {
         assert!(markup.contains(control), "{control}");
      }

      // Switched off, with one platform, a filter, and a coupon: the form says so.
      let mut panel = panels::sold_out().await;
      panel.settings.enabled = false;
      panel.settings.platforms = vec!["ios".to_owned()];
      panel.settings.product_filter = "auth\"token".to_owned();
      panel.settings.coupon_code = "SAVE10".to_owned();
      panel.settings.public_share_percent = 2.5;
      let markup = rendered(&panel);
      assert!(markup.contains("Auto-buy off"));
      assert!(
         markup
            .contains("<input id=\"autobuy-enabled\" type=\"checkbox\" data-autobuy=\"enabled\">")
      );
      assert!(markup.contains("<input type=\"checkbox\" data-autobuy-platform=\"web\">"));
      assert!(markup.contains("<input type=\"checkbox\" data-autobuy-platform=\"ios\" checked>"));
      assert!(markup.contains("value=\"auth&quot;token\""));
      assert!(markup.contains("data-autobuy=\"coupon_code\" value=\"SAVE10\""));
      assert!(markup.contains(", coupon SAVE10"));
      assert!(markup.contains("Attaches coupon <strong>SAVE10</strong>"));
      assert!(markup.contains("2.5% public, 97.5% search-pass"));
   }

   #[tokio::test]
   async fn a_round_shows_its_orders_and_where_the_accounts_went() {
      let markup = rendered(&panels::bought().await);
      assert!(markup.contains("Bought</span>"));
      assert!(markup.contains(
         "Auto-buy: 268 new accounts for $5.36 in 2 orders (8 public, 260 search-pass)."
      ));
      assert!(markup.contains("<dt>Wallet balance</dt><dd>$27.44</dd>"));
      assert!(markup.contains("Buys about 1,372 accounts at $0.02"));
      assert!(markup.contains("<dt>X accounts in stock</dt><dd>232</dd>"));
      assert!(markup.contains("From $0.02 each · cap $0.05"));
      assert!(markup.contains("<dt>Spent, last 24 h</dt><dd>$5.36</dd>"));
      assert!(markup.contains("<dt>Accounts bought, last 24 h</dt><dd>268</dd>"));
      assert!(markup.contains("<dt>Public / search-pass</dt><dd>8 / 260</dd>"));
      assert!(markup.contains("<dt>Search accounts held</dt><dd>690</dd>"));
      assert!(markup.contains("enough for the 690 the target needs"));
      // The product is listed, proven by its trial.
      assert!(markup.contains("X accounts the seller lists"));
      assert!(markup.contains("<span class=\"admin-badge admin-badge--ok\">buyable</span>"));
      assert!(
         markup.contains("10 of 10 lines imported") || markup.contains("258 of 258 lines imported")
      );
      assert!(!markup.contains("Allow again"));
      // Both orders, newest first, open by default.
      assert!(markup.contains("<details id=\"autobuy-orders\" class=\"admin-details\" open>"));
      assert!(markup.contains("Orders (latest 2)"));
      assert!(markup.contains("TS-0001") && markup.contains("TS-0002"));
      assert!(markup.find("TS-0002").unwrap() < markup.find("TS-0001").unwrap());
      assert!(markup.contains("<span class=\"admin-badge admin-badge--search\">trial</span>"));
      assert!(markup.contains("<span class=\"admin-badge admin-badge--ok\">imported</span>"));
      assert!(markup.contains("$5.16"));
      assert!(!markup.contains("autobuy-dismiss"));
      // Not one credential from the deliveries.
      assert!(!markup.contains("JBSWY3DPEHPK3PXP"));
      assert!(!markup.contains("@example.com"));
   }

   #[tokio::test]
   async fn an_order_waiting_on_an_operator_and_a_blocked_product_can_be_acted_on() {
      let markup = rendered(&panels::stuck().await);
      assert!(markup.contains(
         "<span id=\"autobuy-state\" class=\"admin-badge admin-badge--bad\">Needs a look</span>"
      ));
      assert!(markup.contains("admin-gate-card admin-gate-card--bad"));
      assert!(markup.contains("Order #2 needs a look before anything else is bought."));
      assert!(markup.contains("Dismiss order #2 and resume buying"));
      assert_eq!(
         markup
            .matches("autobuy-dismiss\" type=\"button\" data-order=\"2\"")
            .count(),
         2
      );
      assert!(markup.contains("<span class=\"admin-badge admin-badge--bad\">needs a look</span>"));
      assert!(markup.contains("≤ $0.20"));
      // The product that did not import, with the way back.
      assert!(markup.contains("<span class=\"admin-badge admin-badge--bad\">blocked</span>"));
      assert!(markup.contains("only 0 of 10 delivered lines"));
      assert!(markup.contains(
         "class=\"admin-btn admin-btn--sm autobuy-allow\" type=\"button\" data-platform=\"web\" \
          data-format=\"login-pass\" data-parse=\"login:pass:mail:auth_token:ct0:2fa\""
      ));
      assert!(markup.contains("<span class=\"admin-badge admin-badge--search\">untested</span>"));
      // What the wallet buys is worked out at a product that can be bought,
      // not at the cheaper one that is blocked.
      assert!(markup.contains("From $0.005 each"));
      assert!(markup.contains("Buys about 1,637 accounts at $0.02"));
      assert!(markup.contains("· 1 order</dd>"));
   }

   #[tokio::test]
   async fn it_is_a_page_of_its_own_listed_under_the_overview() {
      let recent = [
         RecentAccount {
            id:       4035,
            username: "freshlyimported".to_owned(),
            kind:     SessionKind::Cookie,
            pool:     "search-pass".to_owned(),
            has_ct0:  true,
         },
         RecentAccount {
            id:       4036,
            username: "noct0yet".to_owned(),
            kind:     SessionKind::Cookie,
            pool:     "search".to_owned(),
            has_ct0:  false,
         },
      ];
      let markup = autobuy("black", &panels::sold_out().await, &recent).into_string();
      assert!(markup.contains("data-page=\"autobuy\""));
      // The recently imported accounts are listed with a link to inspect each
      // and a cookie export for the complete ones.
      assert!(markup.contains("Recently imported accounts (latest 2)"));
      assert!(markup.contains("<a href=\"/admin/stats/sessions/4035\">@freshlyimported</a>"));
      assert!(markup.contains(
         "href=\"/admin/stats/sessions/4035/cookies\" download=\"account-4035-cookies.json\""
      ));
      assert!(markup.contains("data-session=\"4035\" data-username=\"freshlyimported\""));
      // The one without a ct0 is flagged and offers no cookie export.
      assert!(markup.contains("no ct0"));
      assert!(!markup.contains("account-4036-cookies.json"));
      assert!(
         markup.contains(
            "<a href=\"/admin/stats/autobuy\" aria-current=\"page\">Account auto-buy</a>"
         )
      );
      let overview = markup.find("Overview &amp; pools").unwrap();
      let own = markup.find(">Account auto-buy</a>").unwrap();
      let next = markup.find("Out / unverified").unwrap();
      assert!(overview < own && own < next);
      // What the script needs to refresh the page by itself.
      assert!(markup.contains("id=\"stats-countdown\""));
      assert!(markup.contains("id=\"autobuy-check\""));
      assert!(!markup.contains("style=\"") && !markup.contains("<script>"));
   }

   #[test]
   fn without_a_seller_the_section_says_how_to_configure_one() {
      let markup = rendered(&panels::unconfigured());
      assert!(markup.contains("Not configured"));
      assert!(markup.contains("Set baseUrl and apiKey under [autobuy]"));
      assert!(!markup.contains("autobuy-save"));
      assert!(!markup.contains("autobuy-buy"));
      assert!(!markup.contains("autobuy-check"));
   }

   #[test]
   fn amounts_for_the_form_drop_only_the_zeros_that_say_nothing() {
      assert_eq!(trim_percent(3.0), "3");
      assert_eq!(trim_percent(97.5), "97.5");
      assert_eq!(trim_percent(100.0), "100");
      assert_eq!(trim_percent(0.0), "0");
      assert_eq!(trim_money(20.0), "20");
      assert_eq!(trim_money(0.05), "0.05");
      assert_eq!(trim_money(0.0048), "0.0048");
      assert_eq!(trim_money(100.0), "100");
      assert_eq!(trim_money(0.0), "0");
   }
}
