//! Search Pass API reads & bandwidth dashboard at `/admin/stats/api-reads`.

use maud::{
   Markup,
   html,
};
use time::OffsetDateTime;

use super::{
   LIMITS_PATH,
   frame,
   minute_label,
};
use crate::{
   pass_reads::{
      AccountReadRow,
      EndpointReadRow,
      KeyReadRow,
      ReadsPanel,
      TimelineBucket,
      TransportReadRow,
   },
   utils::formatters::format_with_commas,
};

pub(crate) const API_READS_PATH: &str = "/admin/stats/api-reads";
pub(crate) const API_READS_DATA_PATH: &str = "/admin/stats/api-reads/data";
pub(crate) const API_READS_CSV_PATH: &str = "/admin/stats/api-reads/export.csv";

/// Render `/admin/stats/api-reads`.
pub(crate) fn api_reads(theme: &str, panel: &ReadsPanel) -> Markup {
   frame(theme, "API reads", "api-reads", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / Search Pass API" }
         h1 { "Search Pass API reads & bandwidth" }
         p {
            "Tracks every authenticated Search Pass read across the HTTP JSON API ("
            code { "/api/*" } "), WebSocket API (" code { "/api/ws" }
            "), Browser HTML pages & media (profiles, statuses, searches, lists, "
            code { "/pic/*" } "), authenticated RSS feeds, and MCP/A2A agent endpoints — joined "
            "with total payments so resellers and heavy scrapers stand out whether they use the "
            "API or scrape browser pages directly."
         }
      }
      div id="stats-api-reads" class="admin-stats-content" {
         (toolbar(panel))
         @if let Some(err) = &panel.db_error {
            p class="admin-notice admin-notice--warn" {
               "API read telemetry could not be read from Postgres (" (err) "). Reload to try again."
            }
         }
         (filter_bar(panel))
         (summary_kpis(panel))
         (timeline_section(panel))
         (accounts_section(panel))
         (transports_section(&panel.transports, &panel.range))
         (endpoints_section(&panel.endpoints, &panel.range))
         (keys_section(&panel.keys))
      }
   })
}

fn query_href(base: &str, range: &str, transport: &str, sort: &str, q: &str) -> String {
   let mut out = format!("{base}?range={range}&transport={transport}&sort={sort}");
   if !q.is_empty() {
      let encoded: String = form_urlencoded::byte_serialize(q.as_bytes()).collect();
      out.push_str("&q=");
      out.push_str(&encoded);
   }
   out
}

fn toolbar(panel: &ReadsPanel) -> Markup {
   let csv_href = query_href(
      API_READS_CSV_PATH,
      &panel.range,
      &panel.transport,
      &panel.sort,
      &panel.query,
   );
   let json_href = query_href(
      API_READS_DATA_PATH,
      &panel.range,
      &panel.transport,
      &panel.sort,
      &panel.query,
   );
   let refresh_href = query_href(
      API_READS_PATH,
      &panel.range,
      &panel.transport,
      &panel.sort,
      &panel.query,
   );
   html! {
      div class="admin-stats-toolbar" {
         div class="admin-badge-row" {
            span class="admin-badge admin-badge--ok" {
               (format_int(panel.summary.active_accounts as i64)) " active API accounts (" (panel.range) ")"
            }
            span class="admin-badge admin-badge--neutral" {
               "All-time " (format_int(panel.summary.all_time_reads)) " reads · "
               (format_bytes(panel.summary.all_time_bytes))
            }
            @if panel.summary.rate_limited > 0 {
               span class="admin-badge admin-badge--warn" {
                  (format_int(panel.summary.rate_limited)) " HTTP 429s"
               }
            }
         }
         div class="admin-stats-toolbar-meta" {
            p class="admin-stats-updated" {
               span { (minute_label(panel.generated_at)) }
            }
            a class="admin-btn admin-btn--sm" href=(csv_href) { "Export CSV" }
            a class="admin-btn admin-btn--sm" href=(json_href) { "JSON" }
            a class="admin-btn admin-btn--sm admin-btn--primary" href=(refresh_href) { "Refresh" }
         }
      }
   }
}

fn filter_bar(panel: &ReadsPanel) -> Markup {
   html! {
      section class="admin-stats-panel" {
         form method="get" action=(API_READS_PATH) class="autobuy-form" {
            div class="autobuy-grid" {
               label class="autobuy-field" for="api-reads-range" {
                  span class="autobuy-label" { "Window" }
                  select id="api-reads-range" name="range" {
                     @for (val, label) in [
                        ("15m", "Last 15 minutes"),
                        ("1h", "Last 1 hour"),
                        ("6h", "Last 6 hours"),
                        ("24h", "Last 24 hours"),
                        ("7d", "Last 7 days"),
                        ("30d", "Last 30 days"),
                     ] {
                        option value=(val) selected[panel.range == val] { (label) }
                     }
                  }
               }
               label class="autobuy-field" for="api-reads-transport" {
                  span class="autobuy-label" { "Transport" }
                  select id="api-reads-transport" name="transport" {
                     @for (val, label) in [
                        ("all", "All transports"),
                        ("http", "HTTP JSON API (/api/*)"),
                        ("ws", "WebSocket (/api/ws)"),
                        ("browser", "Browser / HTML pages & media"),
                        ("rss", "Search Pass RSS"),
                        ("agent", "MCP / A2A / Markdown"),
                     ] {
                        option value=(val) selected[panel.transport == val] { (label) }
                     }
                  }
               }
               label class="autobuy-field" for="api-reads-sort" {
                  span class="autobuy-label" { "Sort accounts by" }
                  select id="api-reads-sort" name="sort" {
                     @for (val, label) in [
                        ("reads", "Window reads (highest)"),
                        ("bytes", "Bandwidth sent (highest)"),
                        ("reads_per_dollar", "Reads per $1 paid (reseller check)"),
                        ("rate_limited", "429 rate-limited (highest)"),
                        ("all_time", "All-time reads (highest)"),
                     ] {
                        option value=(val) selected[panel.sort == val] { (label) }
                     }
                  }
               }
               label class="autobuy-field" for="api-reads-q" {
                  span class="autobuy-label" { "Search username, email, #id, or key" }
                  input
                     id="api-reads-q"
                     name="q"
                     type="text"
                     value=(panel.query)
                     placeholder="pass-..., user@..., tpk_...";
               }
            }
            div class="autobuy-actions" {
               button class="admin-btn admin-btn--primary" type="submit" { "Apply filters" }
               a class="admin-btn" href=(API_READS_PATH) { "Reset" }
            }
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

fn summary_kpis(panel: &ReadsPanel) -> Markup {
   let s = &panel.summary;
   let rpm = format!("{:.1}/min", s.reads_per_min);
   let rpd = s
      .window_reads_per_usd
      .map_or_else(|| "—".to_owned(), |v| format_int(v.round() as i64));
   let avg_kb = format_bytes(s.avg_bytes_per_read);
   html! {
      section class="admin-stats-panel" {
         h2 { "API read summary (" (panel.range) ")" }
         dl class="admin-kpi-grid admin-stats-metrics" {
            (kpi(
               "Total API reads",
               &format_int(s.window_reads),
               html! { (format_int(s.ok_reads)) " ok · " (format_int(s.rate_limited)) " 429 · " (format_int(s.error_reads)) " err" },
               "",
            ))
            (kpi(
               "Response bandwidth",
               &format_bytes(s.response_bytes),
               html! { "avg " (avg_kb) " / read · " (rpm) },
               "",
            ))
            (kpi(
               "Active API accounts",
               &format_int(s.active_accounts as i64),
               html! { "paid " (format_usd_exact(s.active_paid_cents)) " total across these accounts" },
               "",
            ))
            (kpi(
               "Window reads per $1 paid",
               &rpd,
               html! { "all-time: " (format_int(s.all_time_reads)) " reads (" (format_bytes(s.all_time_bytes)) ")" },
               if s.window_reads_per_usd.is_some_and(|v| v > 10_000.0) { "warn" } else { "" },
            ))
         }
      }
   }
}

fn timeline_section(panel: &ReadsPanel) -> Markup {
   if panel.timeline.is_empty() {
      return html! {};
   }
   let peak = panel
      .timeline
      .iter()
      .map(|b| b.total_reads)
      .max()
      .unwrap_or(1)
      .max(1);
   html! {
      section class="admin-stats-panel" {
         h2 { "Read volume over time (" (panel.range) ")" }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th { "Bucket (UTC)" }
                     th { "Reads" }
                     th { "429s" }
                     th { "Bandwidth" }
                     th { "Relative load" }
                  }
               }
               tbody {
                  @for bucket in panel.timeline.iter().rev().take(24) {
                     (timeline_row(bucket, peak))
                  }
               }
            }
         }
      }
   }
}

fn timeline_row(bucket: &TimelineBucket, peak: i64) -> Markup {
   let pct = ((bucket.total_reads as f64 / peak as f64) * 100.0).clamp(1.0, 100.0);
   html! {
      tr {
         td { code { (format_utc(bucket.bucket_unix)) } }
         td { strong { (format_int(bucket.total_reads)) } }
         td { (format_int(bucket.rate_limited)) }
         td { (format_bytes(bucket.response_bytes)) }
         td {
            div style="background:rgba(128,128,128,0.2);border-radius:3px;height:10px;min-width:120px;overflow:hidden;" {
               div style=(format!("background:var(--accent,#5b9cf6);height:100%;width:{pct:.1}%;")) {}
            }
         }
      }
   }
}

fn accounts_section(panel: &ReadsPanel) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 {
            "Per-account API reads (" (panel.accounts.len()) " shown, sorted by " (panel.sort) ")"
         }
         @if panel.accounts.is_empty() {
            p {
               "No Search Pass API reads have been recorded in this window yet. Reads from "
               code { "/api/*" } ", " code { "/api/ws" } ", authenticated RSS feeds, and MCP/A2A "
               "appear here within seconds."
            }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Account" }
                        th { "Paid" }
                        th { "Reads (" (panel.range) ")" }
                        th { "Rate (avg / 5m)" }
                        th { "Bandwidth" }
                        th { "Reads / $1" }
                        th { "H / W / Browser" }
                        th { "Top endpoints" }
                        th { "Keys & IPs" }
                        th { "All-time" }
                        th { "Actions" }
                     }
                  }
                  tbody {
                     @for row in &panel.accounts {
                        (account_row(row))
                     }
                  }
               }
            }
         }
      }
   }
}

fn account_row(row: &AccountReadRow) -> Markup {
   let limits_href = format!(
      "{LIMITS_PATH}?q={}#account-limits",
      form_urlencoded::byte_serialize(row.username.as_bytes()).collect::<String>()
   );
   let rpd_badge = match row.reads_per_dollar {
      Some(val) if val >= 20_000.0 => ("admin-badge admin-badge--bad", format_int(val.round() as i64)),
      Some(val) if val >= 5_000.0 => ("admin-badge admin-badge--warn", format_int(val.round() as i64)),
      Some(val) => ("admin-badge admin-badge--neutral", format_int(val.round() as i64)),
      None => ("admin-badge admin-badge--neutral", "gifted/$0".to_owned()),
   };
   html! {
      tr {
         td {
            strong { (row.username) }
            " "
            span class="admin-stats-note" { "#" (row.account_id) }
            @if !row.active {
               " " span class="admin-badge admin-badge--neutral" { "lapsed" }
            } @else if row.boost_packs > 0 {
               " " span class="admin-badge admin-badge--ok" { "+" (row.boost_packs) " boost" }
            }
            @if !row.email.is_empty() {
               br;
               span class="admin-stats-note" { (row.email) }
            }
            br;
            span class="admin-stats-note" { "Last: " (format_utc(row.last_seen_unix)) }
         }
         td {
            strong { (format_usd_exact(row.paid_cents)) }
            br;
            span class="admin-stats-note" { (row.paid_orders) " order(s)" }
         }
         td {
            strong { (format_int(row.window_reads)) }
            br;
            span class="admin-stats-note" {
               (format_int(row.ok_reads)) " ok"
               @if row.rate_limited > 0 {
                  " · " strong { (format_int(row.rate_limited)) " 429" }
               }
               @if row.error_reads > 0 {
                  " · " (format_int(row.error_reads)) " err"
               }
            }
         }
         td {
            (format!("{:.1}/m", row.reads_per_min))
            br;
            span class="admin-stats-note" { "5m: " (format!("{:.1}/m", row.live_reads_per_min)) }
         }
         td {
            strong { (format_bytes(row.response_bytes)) }
         }
         td {
            span class=(rpd_badge.0) { (rpd_badge.1) }
         }
         td {
            code {
               "H:" (format_int(row.http_reads))
               " W:" (format_int(row.ws_reads))
               " B:" (format_int(row.browser_reads))
               @if row.rss_reads > 0 {
                  " R:" (format_int(row.rss_reads))
               }
               @if row.agent_reads > 0 {
                  " A:" (format_int(row.agent_reads))
               }
            }
         }
         td {
            @for (idx, (op, cnt)) in row.top_ops.iter().enumerate() {
               @if idx > 0 { br; }
               code { (op) } " " span class="admin-stats-note" { "(" (format_int(*cnt)) ")" }
            }
         }
         td {
            @if !row.key_labels.is_empty() {
               code { (row.key_labels.join(", ")) }
               br;
            }
            span class="admin-stats-note" {
               (row.keys_count) " key(s) · " (row.ips_count) " saved IP(s) · "
               @if row.unique_ips_24h > 5 {
                  strong { (row.unique_ips_24h) " live IPs (24h)" }
               } @else {
                  (row.unique_ips_24h) " live IP(s)"
               }
            }
         }
         td {
            (format_int(row.all_time_reads))
            br;
            span class="admin-stats-note" { (format_bytes(row.all_time_bytes)) }
         }
         td {
            a class="admin-btn admin-btn--sm" href=(limits_href) { "Limits" }
         }
      }
   }
}

fn transports_section(rows: &[TransportReadRow], range: &str) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "By transport (" (range) ")" }
         @if rows.is_empty() {
            p { "No transport traffic recorded in this window." }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Transport" }
                        th { "Reads" }
                        th { "Share" }
                        th { "OK" }
                        th { "429s" }
                        th { "Bandwidth" }
                        th { "Accounts" }
                     }
                  }
                  tbody {
                     @for row in rows {
                        tr {
                           td { strong { (transport_label(&row.transport)) } }
                           td { (format_int(row.total_reads)) }
                           td { (format!("{:.1}%", row.share_pct)) }
                           td { (format_int(row.ok_reads)) }
                           td { (format_int(row.rate_limited)) }
                           td { (format_bytes(row.response_bytes)) }
                           td { (format_int(row.accounts)) }
                        }
                     }
                  }
               }
            }
         }
      }
   }
}

fn endpoints_section(rows: &[EndpointReadRow], range: &str) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "By API endpoint (" (range) ")" }
         @if rows.is_empty() {
            p { "No endpoints called in this window." }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Endpoint (op)" }
                        th { "Reads" }
                        th { "Share" }
                        th { "OK" }
                        th { "429s" }
                        th { "Errors" }
                        th { "Bandwidth" }
                        th { "Avg size" }
                        th { "Accounts" }
                     }
                  }
                  tbody {
                     @for row in rows {
                        @let avg = if row.total_reads > 0 { row.response_bytes / row.total_reads } else { 0 };
                        tr {
                           td { code { (row.op) } }
                           td { strong { (format_int(row.total_reads)) } }
                           td { (format!("{:.1}%", row.share_pct)) }
                           td { (format_int(row.ok_reads)) }
                           td { (format_int(row.rate_limited)) }
                           td { (format_int(row.error_reads)) }
                           td { (format_bytes(row.response_bytes)) }
                           td { (format_bytes(avg)) }
                           td { (format_int(row.accounts)) }
                        }
                     }
                  }
               }
            }
         }
      }
   }
}

fn keys_section(rows: &[KeyReadRow]) -> Markup {
   html! {
      section class="admin-stats-panel" {
         h2 { "All-time reads by API key / credential (" (rows.len()) ")" }
         @if rows.is_empty() {
            p { "No key totals recorded yet." }
         } @else {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Key / Auth" }
                        th { "Owner" }
                        th { "Total reads" }
                        th { "OK" }
                        th { "429s" }
                        th { "Errors" }
                        th { "Bandwidth" }
                        th { "Last seen (UTC)" }
                     }
                  }
                  tbody {
                     @for row in rows {
                        tr {
                           td { code { (row.key_label) } }
                           td {
                              strong { (row.username) }
                              " " span class="admin-stats-note" { "#" (row.account_id) }
                              @if !row.email.is_empty() {
                                 " · " span class="admin-stats-note" { (row.email) }
                              }
                           }
                           td { strong { (format_int(row.total_reads)) } }
                           td { (format_int(row.ok_reads)) }
                           td { (format_int(row.rate_limited)) }
                           td { (format_int(row.error_reads)) }
                           td { (format_bytes(row.response_bytes)) }
                           td { code { (format_utc(row.last_seen_unix)) } }
                        }
                     }
                  }
               }
            }
         }
      }
   }
}

fn transport_label(code: &str) -> &str {
   match code {
      "http" => "HTTP JSON API (/api/*)",
      "ws" => "WebSocket (/api/ws)",
      "browser" => "Browser / HTML pages & media",
      "rss" => "Authenticated RSS",
      "agent" => "MCP / A2A / Markdown",
      other => other,
   }
}

fn format_int(value: i64) -> String {
   format_with_commas(value)
}

fn format_usd_exact(cents: i64) -> String {
   let abs = cents.saturating_abs();
   let dollars = abs / 100;
   let rem = abs % 100;
   let prefix = if cents < 0 { "-$" } else { "$" };
   format!("{prefix}{}.{rem:02}", format_with_commas(dollars))
}

fn format_bytes(bytes: i64) -> String {
   const KB: f64 = 1024.0;
   const MB: f64 = 1024.0 * 1024.0;
   const GB: f64 = 1024.0 * 1024.0 * 1024.0;
   const TB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
   let b = bytes.max(0) as f64;
   if b >= TB {
      format!("{:.2} TB", b / TB)
   } else if b >= GB {
      format!("{:.2} GB", b / GB)
   } else if b >= MB {
      format!("{:.2} MB", b / MB)
   } else if b >= KB {
      format!("{:.1} KB", b / KB)
   } else {
      format!("{bytes} B")
   }
}

fn format_utc(unix: i64) -> String {
   let Ok(dt) = OffsetDateTime::from_unix_timestamp(unix) else {
      return "—".to_owned();
   };
   format!(
      "{:04}-{:02}-{:02} {:02}:{:02}",
      dt.year(),
      u8::from(dt.month()),
      dt.day(),
      dt.hour(),
      dt.minute(),
   )
}
