//! The `PayGate` payments & invoices dashboard at `/admin/stats/paygate`.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::{
   donations::format_usd,
   paygate_ledger::{
      BucketStats,
      CoinSummary,
      DomainSummary,
      PayGateFilter,
      PayGateInvoiceRow,
      PayGatePanel,
   },
   utils::formatters::format_with_commas,
};

pub(crate) const PAYGATE_ADMIN_PATH: &str = "/admin/stats/paygate";
pub(crate) const PAYGATE_CHECK_PATH: &str = "/admin/stats/paygate/check";

pub(crate) fn paygate(
   theme: &str,
   panel: &PayGatePanel,
   notice: Option<&str>,
   error: Option<&str>,
) -> Markup {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   frame(theme, "PayGate payments", "paygate", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / PayGate" }
         h1 { "PayGate revenue & invoices" }
         p {
            "Tracks every PayGate Crypto (Hosted Multi-Coin) and PayGate Card checkout created "
            "across "
            a href="/search-pass" { "/search-pass" }
            " and "
            a href="/donate" { "/donate" }
            ", along with verified RSA-signed payout callbacks, coin breakdowns, and per-domain "
            "activity across all checkout subdomains."
         }
      }
      div id="stats-paygate" class="admin-stats-content" {
         (toolbar(panel, now))
         @if let Some(msg) = notice {
            p class="admin-notice admin-notice--ok" role="status" { (msg) }
         }
         @if let Some(msg) = error {
            p class="admin-notice admin-notice--error" role="alert" { (msg) }
         }
         @if let Some(err) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The PayGate invoice ledger could not be read from Postgres (" (err) "). "
               "Reload to try again."
            }
         }
         (window_kpis(panel))
         (range_breakdown(panel))
         (coin_breakdown(&panel.by_coin, &panel.filter.range))
         (domain_breakdown(&panel.by_domain, &panel.filter.range))
         (invoices_section(panel))
         (wallets_section(&panel.wallets))
      }
   })
}

fn toolbar(panel: &PayGatePanel, now: i64) -> Markup {
   let conv = format!("{:.1}%", panel.all_time.conversion_percent());
   html! {
      div class="admin-stats-toolbar" {
         div class="admin-badge-row" {
            @if panel.crypto_enabled {
               span class="admin-badge admin-badge--ok" { "Crypto on" }
            } @else {
               span class="admin-badge admin-badge--neutral" { "Crypto off" }
            }
            @if panel.card_enabled {
               span class="admin-badge admin-badge--ok" { "Cards on" }
            } @else {
               span class="admin-badge admin-badge--neutral" { "Cards off" }
            }
            span class="admin-badge admin-badge--neutral" {
               (panel.wallets.len()) " payout wallets"
            }
            span class="admin-badge admin-badge--neutral" {
               (panel.by_domain.len()) " checkout domains"
            }
            span class="admin-badge admin-badge--neutral" {
               "All-time conversion " (conv)
            }
         }
         div class="admin-stats-toolbar-meta" {
            p class="admin-stats-updated" {
               span { (minute_label(now)) }
            }
            a class="admin-btn admin-btn--sm" href=(PAYGATE_ADMIN_PATH) { "Refresh" }
         }
      }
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

fn window_note(stats: &BucketStats) -> Markup {
   html! {
      (count(stats.paid)) " paid · "
      (count(stats.pending)) " pending · "
      (count(stats.created)) " created"
   }
}

fn window_kpis(panel: &PayGatePanel) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "Revenue overview" }
         dl class="admin-kpi-grid admin-stats-metrics" {
            (kpi(
               "All time",
               &format_usd_exact(panel.all_time.received_cents),
               window_note(&panel.all_time),
               if panel.all_time.received_cents > 0 { "ok" } else { "" },
            ))
            (kpi(
               "Last 24 hours",
               &format_usd_exact(panel.last_24h.received_cents),
               window_note(&panel.last_24h),
               "",
            ))
            (kpi(
               "Last 7 days",
               &format_usd_exact(panel.last_7d.received_cents),
               window_note(&panel.last_7d),
               "",
            ))
            (kpi(
               "Last 30 days",
               &format_usd_exact(panel.last_30d.received_cents),
               window_note(&panel.last_30d),
               "",
            ))
         }
      }
   }
}

fn range_label(range: &str) -> &'static str {
   match range {
      "24h" => "last 24 hours",
      "7d" => "last 7 days",
      "30d" => "last 30 days",
      _ => "all time",
   }
}

fn range_breakdown(panel: &PayGatePanel) -> Markup {
   let label = range_label(&panel.filter.range);
   let conv = format!("{:.1}%", panel.window.conversion_percent());
   html! {
      section class="admin-stats-panel" {
         h2 { "Breakdown (" (label) ")" }
         div class="admin-gate-card" {
            dl class="admin-gate-facts" {
               div {
                  dt { "Search Passes" }
                  dd {
                     (format_usd_exact(panel.search_passes.received_cents))
                     " (" (count(panel.search_passes.paid)) " / " (count(panel.search_passes.created)) ")"
                  }
               }
               div {
                  dt { "Account Shop" }
                  dd {
                     (format_usd_exact(panel.account_shop.received_cents))
                     " (" (count(panel.account_shop.paid)) " / " (count(panel.account_shop.created)) ")"
                  }
               }
               div {
                  dt { "Donations" }
                  dd {
                     (format_usd_exact(panel.donations.received_cents))
                     " (" (count(panel.donations.paid)) " / " (count(panel.donations.created)) ")"
                  }
               }
               div {
                  dt { "PayGate Crypto" }
                  dd {
                     (format_usd_exact(panel.crypto_flow.received_cents))
                     " (" (count(panel.crypto_flow.paid)) " / " (count(panel.crypto_flow.created)) ")"
                  }
               }
               div {
                  dt { "PayGate Card" }
                  dd {
                     (format_usd_exact(panel.card_flow.received_cents))
                     " (" (count(panel.card_flow.paid)) " / " (count(panel.card_flow.created)) ")"
                  }
               }
               div {
                  dt { "Requested total" }
                  dd { (format_usd_exact(panel.window.requested_cents)) }
               }
               div {
                  dt { "Conversion" }
                  dd { (conv) }
               }
               div {
                  dt { "Short payments" }
                  dd { (count(panel.window.short)) }
               }
               div {
                  dt { "Failed checkouts" }
                  dd { (count(panel.window.failed)) }
               }
            }
         }
      }
   }
}

fn coin_breakdown(coins: &[CoinSummary], range: &str) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "Received by coin (" (range_label(range)) ")" }
         @if coins.is_empty() {
            p { "No confirmed PayGate payouts recorded in this window yet." }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Coin" }
                        th { "Payments" }
                        th { "Total received" }
                        th { "Total forwarded" }
                        th { "USD value" }
                        th { "Last paid (UTC)" }
                     }
                  }
                  tbody {
                     @for row in coins {
                        tr {
                           td { code { (row.coin) } }
                           td { (count(row.payments)) }
                           td { code { (format_coin_amount(row.total_coin)) } }
                           td {
                              @if row.total_forwarded > 0.0 {
                                 code { (format_coin_amount(row.total_forwarded)) }
                              } @else {
                                 "—"
                              }
                           }
                           td { strong { (format_usd_exact(row.received_cents)) } }
                           td { (minute_label(row.last_paid_at)) }
                        }
                     }
                  }
               }
            }
         }
      }
   }
}

fn domain_breakdown(domains: &[DomainSummary], range: &str) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "Activity by checkout domain (" (range_label(range)) ")" }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th { "Checkout domain" }
                     th { "Dedicated endpoint" }
                     th { "Created" }
                     th { "Paid" }
                     th { "Pending" }
                     th { "Failed" }
                     th { "Received USD" }
                  }
               }
               tbody {
                  @for dom in domains {
                     tr {
                        td { code { (dom.checkout_domain) } }
                        td {
                           @if dom.api_endpoint.is_empty() {
                              "—"
                           } @else {
                              code { (shorten(&dom.api_endpoint, 36)) }
                           }
                        }
                        td { (count(dom.stats.created)) }
                        td { (count(dom.stats.paid)) }
                        td { (count(dom.stats.pending)) }
                        td { (count(dom.stats.failed)) }
                        td { strong { (format_usd_exact(dom.stats.received_cents)) } }
                     }
                  }
               }
            }
         }
      }
   }
}

fn invoices_section(panel: &PayGatePanel) -> Markup {
   let filter = &panel.filter;
   html! {
      section class="admin-stats-panel" {
         h2 {
            "Invoices (" (count(panel.total_matching as u64)) " matching"
            @if panel.total_matching > panel.invoices.len() {
               ", showing newest " (panel.invoices.len())
            }
            ")"
         }
         (filter_form(filter))
         @if panel.invoices.is_empty() {
            p { "No PayGate invoices match the current filter." }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Created (UTC)" }
                        th { "Invoice" }
                        th { "Type / Method" }
                        th { "Domain" }
                        th { "Status" }
                        th { "Amount" }
                        th { "Transactions / Details" }
                        th { "Check" }
                     }
                  }
                  tbody {
                     @for row in &panel.invoices {
                        (invoice_row(row))
                     }
                  }
               }
            }
         }
      }
   }
}

fn filter_form(filter: &PayGateFilter) -> Markup {
   html! {
      form class="admin-filters" method="get" action=(PAYGATE_ADMIN_PATH) {
         label class="admin-filter-field" {
            span { "Window" }
            select name="range" {
               option value="all" selected[filter.range == "all"] { "All time" }
               option value="24h" selected[filter.range == "24h"] { "Last 24h" }
               option value="7d" selected[filter.range == "7d"] { "Last 7d" }
               option value="30d" selected[filter.range == "30d"] { "Last 30d" }
            }
         }
         label class="admin-filter-field" {
            span { "Status" }
            select name="status" {
               option value="all" selected[filter.status == "all"] { "All statuses" }
               option value="paid" selected[filter.status == "paid"] { "Paid" }
               option value="sent" selected[filter.status == "sent"] { "Sent (confirming)" }
               option value="pending" selected[filter.status == "pending"] { "Pending" }
               option value="short" selected[filter.status == "short"] { "Short" }
               option value="failed" selected[filter.status == "failed"] { "Failed" }
            }
         }
         label class="admin-filter-field" {
            span { "Type" }
            select name="kind" {
               option value="all" selected[filter.kind == "all"] { "All types" }
               option value="search_pass" selected[filter.kind == "search_pass"] { "Search Pass" }
               option value="account_shop" selected[filter.kind == "account_shop"] { "Account Shop" }
               option value="donation" selected[filter.kind == "donation"] { "Donation" }
            }
         }
         label class="admin-filter-field" {
            span { "Method" }
            select name="provider" {
               option value="all" selected[filter.provider == "all"] { "Crypto + Card" }
               option value="paygate_crypto" selected[filter.provider == "paygate_crypto"] { "Crypto" }
               option value="paygate_card" selected[filter.provider == "paygate_card"] { "Card" }
            }
         }
         label class="admin-filter-field admin-filter-field--search" {
            span { "Search" }
            input type="search" name="q" value=(filter.query) placeholder="Invoice id, coin, txid, domain…";
         }
         div class="admin-filters-actions" {
            button type="submit" class="admin-btn admin-btn--primary admin-btn--sm" { "Apply" }
            a class="admin-btn admin-btn--sm" href=(PAYGATE_ADMIN_PATH) { "Reset" }
         }
      }
   }
}

fn invoice_row(row: &PayGateInvoiceRow) -> Markup {
   let badge_class = match row.status.as_str() {
      "paid" => "admin-badge admin-badge--ok",
      "pending" | "sent" => "admin-badge admin-badge--warn",
      "short" | "failed" => "admin-badge admin-badge--bad",
      _ => "admin-badge admin-badge--neutral",
   };
   let kind_label = match row.kind.as_str() {
      "search_pass" => "Search Pass",
      "account_shop" => "Account Shop",
      _ => "Donation",
   };
   let method_label = if row.provider == "paygate_card" {
      "Card"
   } else {
      "Crypto"
   };
   html! {
      tr {
         td {
            (minute_label(row.created_at))
            @if row.paid_at > 0 {
               br;
               span class="admin-muted" { "paid " (minute_label(row.paid_at)) }
            }
         }
         td {
            code { (row.id) }
            @if !row.email.is_empty() {
               br;
               span class="admin-muted" { (row.email) }
            }
         }
         td {
            (kind_label)
            br;
            span class="admin-badge admin-badge--neutral" { (method_label) }
         }
         td {
            @if row.checkout_domain.is_empty() {
               "—"
            } @else {
               code { (row.checkout_domain) }
            }
         }
         td {
            span class=(badge_class) { (row.status) }
            @if row.callbacks_count > 0 {
               br;
               span class="admin-muted" { (row.callbacks_count) " cb" }
            }
         }
         td {
            div { "Req: " (format_usd(row.requested_cents)) }
            @if row.received_cents > 0 {
               div { strong { "Got: " (format_usd_exact(row.received_cents)) } }
            }
            @if !row.coin.is_empty() {
               div {
                  code { (row.value_coin) " " (row.coin) }
               }
            }
            @if !row.value_forwarded_coin.is_empty() {
               div class="admin-muted" { "fwd " (row.value_forwarded_coin) }
            }
         }
         td class="autobuy-note" {
            @if !row.txid_in.is_empty() {
               div { "in: " code title=(row.txid_in) { (shorten(&row.txid_in, 18)) } }
            }
            @if !row.txid_out.is_empty() {
               div { "out: " code title=(row.txid_out) { (shorten(&row.txid_out, 18)) } }
            }
            @if !row.address_in.is_empty() {
               div { "addr: " code title=(row.address_in) { (shorten(&row.address_in, 18)) } }
            }
            @if !row.error_message.is_empty() {
               div { (row.error_message) }
            }
            @if row.txid_in.is_empty()
               && row.txid_out.is_empty()
               && row.address_in.is_empty()
               && row.error_message.is_empty()
            {
               "—"
            }
         }
         td {
            @if !row.ipn_token.is_empty() && matches!(row.status.as_str(), "pending" | "sent") {
               form method="post" action=(PAYGATE_CHECK_PATH) {
                  input type="hidden" name="id" value=(row.id);
                  @if row.provider == "paygate_card" {
                     button type="submit" class="admin-btn admin-btn--sm" { "Check status" }
                  } @else {
                     input type="text" name="ticker" size="11" placeholder="sol/sol"
                        title="PayGate coin ticker (e.g. polygon/usdc, sol/sol, btc, ltc, xmr)";
                     " "
                     button type="submit" class="admin-btn admin-btn--sm" { "Check" }
                  }
               }
            } @else {
               "—"
            }
         }
      }
   }
}

fn wallets_section(wallets: &[(String, String)]) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "Active payout wallets (" (wallets.len()) ")" }
         @if wallets.is_empty() {
            p { "No payout wallets configured under [donations.paygate]." }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Network key" }
                        th { "Payout wallet address" }
                     }
                  }
                  tbody {
                     @for (network, address) in wallets {
                        tr {
                           td { code { (network) } }
                           td { code { (address) } }
                        }
                     }
                  }
               }
            }
         }
      }
   }
}

fn count(value: u64) -> String {
   format_with_commas(i64::try_from(value).unwrap_or(i64::MAX))
}

fn format_usd_exact(cents: i64) -> String {
   let cents = u64::try_from(cents.max(0)).unwrap_or(0);
   format!("${}.{:02}", cents / 100, cents % 100)
}

fn format_coin_amount(value: f64) -> String {
   if value <= 0.0 {
      return "0".to_owned();
   }
   let formatted = format!("{value:.8}");
   let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
   trimmed.to_owned()
}

fn shorten(text: &str, max_chars: usize) -> String {
   let total = text.chars().count();
   if total <= max_chars || max_chars < 8 {
      return text.to_owned();
   }
   let head = max_chars / 2;
   let tail = max_chars - head - 1;
   let start: String = text.chars().take(head).collect();
   let end: String = text.chars().skip(total - tail).collect();
   format!("{start}…{end}")
}
