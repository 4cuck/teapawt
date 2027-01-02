use std::fmt::Write as _;

use maud::{
   DOCTYPE,
   Markup,
   html,
};
use serde::Serialize;
use time::{
   OffsetDateTime,
   format_description::well_known::Rfc3339,
};

mod account;
mod ads;
mod antiddos;
mod api_reads;
mod autobuy;
mod fingerprints;
mod grok;
mod investigation;
mod keyboxes;
mod liveness;
mod limits;
mod maintenance;
mod out;
mod pacing;
mod paygate;
mod proxies;
mod recent;
mod refused;
pub(crate) mod shop;
mod signups;
mod version;
pub(crate) use account::account;
pub(crate) use ads::{
   ADS_ADMIN_PATH,
   AdsAdminPage,
   ads,
};
pub(crate) use antiddos::antiddos;
pub(crate) use api_reads::{
   API_READS_CSV_PATH,
   API_READS_DATA_PATH,
   API_READS_PATH,
   api_reads,
};
pub(crate) use autobuy::autobuy;
pub(crate) use fingerprints::fingerprints;
pub(crate) use grok::grok as grok_accounts;
pub(crate) use investigation::restrictions;
pub(crate) use keyboxes::keyboxes as keyboxes_page;
pub(crate) use liveness::liveness as liveness_page;
pub(crate) use version::version as version_page;
pub(crate) use limits::{
   ACCOUNT_LIMITS_PATH,
   EventFilter,
   LIMITS_PATH,
   LimitDirectory,
   search_limits,
};
pub(crate) use maintenance::{
   DegradedSearchPanel,
   MAINTENANCE_PATH,
   MaintenancePage,
   maintenance,
};
pub(crate) use out::out_accounts;
pub(crate) use pacing::pacing;
pub(crate) use paygate::{
   PAYGATE_ADMIN_PATH,
   PAYGATE_CHECK_PATH,
   paygate,
};
pub(crate) use proxies::proxies;
pub(crate) use recent::recent_accounts;
pub(crate) use signups::signups as signups_page;

use crate::{
   api::{
      ClearanceStatus,
      auth::{
         OperationPool,
         PoolCensus,
      },
   },
   pressure::{
      Cause,
      Status as PressureStatus,
   },
   routes::{
      anti_ddos::GateStatus,
      timing::{
         RouteTiming,
         SAMPLES,
      },
   },
   search_gate::SearchGateStatus,
   stats::LatencySummary,
   utils::formatters::format_with_commas,
};

#[derive(Serialize)]
pub(crate) struct Dashboard {
   pub minutes:         i32,
   /// The store's exact half-open interval, including the minute in progress.
   pub start_unix:      i64,
   pub end_unix:        i64,
   pub pool:            Option<(i64, i64)>,
   pub capacity:        Option<f64>,
   pub census:          PoolCensus,
   pub gate:            GateStatus,
   pub search_gate:     SearchGateStatus,
   pub clearance:       ClearanceStatus,
   pub dropped_events:  u64,
   pub origin_timings:  Vec<RouteTiming>,
   pub buckets:         Vec<Bucket>,
   pub restrictions:    Vec<RestrictionCount>,
   pub search_accounts: Vec<SearchAccountRow>,
}

#[derive(Serialize)]
pub(crate) struct SearchAccountRow {
   pub session_id:           i64,
   pub username:             String,
   pub pool:                 String,
   pub verified_search:      bool,
   pub filters_cleared:      bool,
   pub filters_failed:       bool,
   pub suspended:            bool,
   pub credentials_rejected: bool,
   pub empty:                i64,
   pub non_empty:            i64,
   pub rate_limited:         i64,
   pub empty_streak:         u32,
   pub remaining:            Option<i32>,
   pub limit:                Option<i32>,
   pub last_empty_unix:      Option<i64>,
   pub last_non_empty_unix:  Option<i64>,
}

#[derive(Serialize)]
pub(crate) struct Bucket {
   pub minute:           i64,
   pub incoming:         i64,
   pub success:          i64,
   pub empty:            i64,
   /// Access denials, including local search quota 429s. Not a fault.
   pub rejected:         i64,
   pub rate_limited:     i64,
   pub failed:           i64,
   pub other:            i64,
   /// Turnstile and Anti-DDoS challenges served. Not a fault: the gate
   /// working as designed.
   pub challenged:       i64,
   /// Legacy /data fields: rounded all-completed mean and its denominator.
   pub latency_ms:       i64,
   pub finished:         i64,
   /// Keep the exact sums for window and hourly rollups.
   pub latency:          LatencySummary,
   pub answered_latency: LatencySummary,
}

#[derive(Serialize)]
pub(crate) struct RestrictionCount {
   pub minute:      i64,
   pub search_only: i64,
   pub suspended:   i64,
}

const TABLE_LIMIT: usize = 120;
const SIX_HOURS_MINUTES: i32 = 6 * 60;
const DAY_MINUTES: i32 = 24 * 60;
const WEEK_MINUTES: i32 = 7 * 24 * 60;
const RANGES: [(i32, &str); 5] = [
   (15, "15m"),
   (60, "1h"),
   (SIX_HOURS_MINUTES, "6h"),
   (DAY_MINUTES, "24h"),
   (WEEK_MINUTES, "7d"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Health {
   Unknown,
   Healthy,
   Degraded,
   Failing,
}

impl Health {
   const fn label(self) -> &'static str {
      match self {
         Self::Unknown => "No admitted requests",
         Self::Healthy => "Healthy",
         Self::Degraded => "Degraded",
         Self::Failing => "Failing",
      }
   }

   const fn modifier(self) -> &'static str {
      match self {
         Self::Unknown => "idle",
         Self::Healthy => "ok",
         Self::Degraded => "warn",
         Self::Failing => "bad",
      }
   }

   const fn detail(self) -> &'static str {
      match self {
         Self::Unknown => "No admitted search or quote request was recorded in this window.",
         Self::Healthy => "Under 1% of admitted requests were rate limited or failed.",
         Self::Degraded => {
            "At least 1% but less than 5% of admitted requests were rate limited or failed."
         },
         Self::Failing => "At least 5% of admitted requests were rate limited or failed.",
      }
   }
}

#[derive(Default)]
struct TrafficSummary {
   recorded_minutes: i128,
   incoming:         i128,
   successful:       i128,
   empty:            i128,
   rejected:         i128,
   rate_limited:     i128,
   failed:           i128,
   other:            i128,
   challenged:       i128,
   peak:             Option<i64>,
   latency:          LatencySummary,
   answered_latency: LatencySummary,
}

impl TrafficSummary {
   const fn answered(&self) -> i128 {
      self.successful + self.empty
   }

   /// What went wrong for a request that was let in: it was rate limited, or
   /// it failed upstream.
   ///
   /// A caller turned away is not counted, as a fault or among the requests
   /// faults are a share of. A search feed asked for without a pass answers
   /// 402, and a scraper asks for thousands: scored as faults they read as
   /// 13% of a quarter hour in which X failed nothing, and hid the minutes in
   /// which it did. They are counted on their own, as challenges are.
   const fn bad(&self) -> i128 {
      self.rate_limited + self.failed
   }

   const fn admitted(&self) -> i128 {
      self.answered() + self.bad()
   }

   /// Starts and completions are recorded independently. Responses that
   /// crossed a window boundary need not have a start in this window.
   const fn completed(&self) -> i128 {
      self.admitted() + self.rejected + self.challenged + self.other
   }

   fn error_rate(&self) -> Option<f64> {
      let total = self.admitted();
      (total > 0).then(|| 100.0 * self.bad() as f64 / total as f64)
   }

   fn health(&self) -> Health {
      match self.error_rate() {
         None => Health::Unknown,
         Some(rate) if rate >= 5.0 => Health::Failing,
         Some(rate) if rate >= 1.0 => Health::Degraded,
         Some(_) => Health::Healthy,
      }
   }

   fn from_buckets(buckets: &[&Bucket]) -> Self {
      let mut summary = Self {
         recorded_minutes: buckets.len() as i128,
         ..Self::default()
      };
      for bucket in buckets {
         summary.incoming += i128::from(bucket.incoming);
         summary.successful += i128::from(bucket.success);
         summary.empty += i128::from(bucket.empty);
         summary.rejected += i128::from(bucket.rejected);
         summary.rate_limited += i128::from(bucket.rate_limited);
         summary.failed += i128::from(bucket.failed);
         summary.other += i128::from(bucket.other);
         summary.challenged += i128::from(bucket.challenged);
         summary.latency.merge(bucket.latency);
         summary.answered_latency.merge(bucket.answered_latency);
         summary.peak = Some(
            summary
               .peak
               .map_or(bucket.incoming, |peak| peak.max(bucket.incoming)),
         );
      }
      summary
   }
}

/// Keep the exact numerators and denominators until a point is drawn. In
/// particular, a partial hour is not as heavy as a full one, and a minute
/// with only challenges has no fault percentage.
struct Sample {
   minute:  i64,
   traffic: TrafficSummary,
}

fn samples(buckets: &[&Bucket], hourly: bool) -> Vec<Sample> {
   let step = if hourly { 3600 } else { 60 };
   let start = |bucket: &Bucket| bucket.minute.div_euclid(step) * step;
   buckets
      .chunk_by(|left, right| start(left) == start(right))
      .map(|chunk| {
         Sample {
            minute:  start(chunk[0]),
            traffic: TrafficSummary::from_buckets(chunk),
         }
      })
      .collect()
}

fn series_json(series: &[Sample]) -> String {
   let rows: Vec<_> = series
      .iter()
      .map(|sample| {
         let t = &sample.traffic;
         let rate = |count: i128| count as f64 / t.recorded_minutes as f64;
         (
            sample.minute,
            rate(t.incoming),
            rate(t.answered()),
            rate(t.empty),
            rate(t.rejected),
            rate(t.rate_limited),
            rate(t.failed),
            rate(t.other),
            rate(t.challenged),
            t.error_rate(),
            // Keep the existing mean and sample indices for older clients.
            t.latency.avg_ms,
            t.answered_latency.avg_ms,
            t.latency.samples,
            t.answered_latency.samples,
            // Weights for per-minute rates and fault share, respectively.
            t.recorded_minutes,
            t.admitted(),
         )
      })
      .collect();
   serde_json::to_string(&rows).unwrap_or_else(|_| "[]".to_owned())
}

pub(crate) fn timestamp(instant: OffsetDateTime) -> Markup {
   let datetime = instant.format(&Rfc3339).unwrap_or_default();
   let label = format!(
      "{} {:02}:{:02}:{:02} UTC",
      instant.date(),
      instant.hour(),
      instant.minute(),
      instant.second()
   );
   html! { time datetime=(datetime) { (label) } }
}

pub(crate) fn minute_label(minute: i64) -> Markup {
   OffsetDateTime::from_unix_timestamp(minute).map_or_else(|_| html! { "Unknown time" }, timestamp)
}

/// Plain-text UTC timestamp for HTML `title` attributes (never embeds `<time>` markup).
pub(crate) fn minute_label_text(minute: i64) -> String {
   OffsetDateTime::from_unix_timestamp(minute).map_or_else(
      |_| "Unknown time".to_owned(),
      |instant| {
         format!(
            "{} {:02}:{:02}:{:02} UTC",
            instant.date(),
            instant.hour(),
            instant.minute(),
            instant.second()
         )
      },
   )
}

fn axis_time_label(unix: i64, include_date: bool) -> String {
   let Ok(instant) = OffsetDateTime::from_unix_timestamp(unix) else {
      return String::new();
   };
   if include_date {
      format!(
         "{:02}-{:02} {:02}:{:02}",
         u8::from(instant.month()),
         instant.day(),
         instant.hour(),
         instant.minute()
      )
   } else {
      format!("{:02}:{:02} UTC", instant.hour(), instant.minute())
   }
}

fn theme_mode(theme: &str) -> &'static str {
   let lower = theme.to_ascii_lowercase();
   if lower.contains("light")
      || lower.contains("latte")
      || lower.contains("dawn")
      || lower == "twitter"
   {
      "light"
   } else {
      "dark"
   }
}

pub(crate) fn frame(
   theme: &str,
   title: &str,
   active: &str,
   session_id: Option<i64>,
   content: Markup,
) -> Markup {
   let mode = theme_mode(theme);
   let nav_overview = active == "dashboard" || active == "overview";
   let nav_autobuy = active == "autobuy";
   let nav_shop = active == "shop";
   let nav_recent = active == "recent";
   let nav_signups = active == "signups";
   let nav_ads = active == "ads";
   let nav_paygate = active == "paygate";
   let nav_antiddos = active == "antiddos";
   let nav_api_reads = active == "api-reads";
   let nav_limits = active == "limits";
   let nav_maintenance = active == "maintenance";
   let nav_pacing = active == "pacing";
   let nav_proxies = active == "proxies";
   let nav_grok = active == "grok";
   let nav_keyboxes = active == "keyboxes";
   let nav_version = active == "version";
   let nav_liveness = active == "liveness";
   let nav_out = active == "out";
   let nav_restrictions = active == "restrictions" || active == "account";
   let nav_fingerprints = active == "fingerprints";
   let nav_workers = active == "workers";
   let nav_workers_stats = active == "workers-stats";
   let nav_workers_requests = active == "workers-requests";
   html! {
      (DOCTYPE)
      html lang="en" data-theme=(mode) {
         head {
            meta charset="utf-8";
            meta name="viewport" content="width=device-width, initial-scale=1";
            meta name="robots" content="noindex, nofollow";
            title { (title) " · Teapot administration" }
            link rel="stylesheet" href="/css/admin-stats.css?v=32";
            script src="/js/admin-stats.js?v=56" defer="" {}
            @if nav_fingerprints {
               link rel="stylesheet" href="/css/admin-captures.css?v=1";
               script src="/js/admin-captures.js?v=3" defer="" {}
            }
            @if cfg!(local_ext) && (nav_workers || nav_workers_stats || nav_workers_requests) {
               link rel="stylesheet" href="/admin/stats/workers/app.css?v=9";
               script src="/admin/stats/workers/app.js?v=12" defer="" {}
            }
         }
         body data-theme=(mode) {
            a class="admin-skip-link" href="#admin-stats-main" { "Skip to content" }
            div class="admin-layout admin-workspace" {
               nav class="admin-sidebar" aria-label="Administration workspace" {
                  a class="admin-brand" href="/admin/stats" {
                     "TEAPOT"
                     span { "operations" }
                  }
                  a href="/admin/stats" aria-current=[nav_overview.then_some("page")] { "Overview & pools" }
                  a href="/admin/stats/autobuy" aria-current=[nav_autobuy.then_some("page")] { "Account auto-buy" }
                  a href="/admin/stats/shop" aria-current=[nav_shop.then_some("page")] { "Account shop & reserve" }
                  @if cfg!(local_ext) {
                     a href="/admin/stats/workers" aria-current=[nav_workers.then_some("page")] { "Workers" }
                     a href="/admin/stats/workers/telemetry" aria-current=[nav_workers_stats.then_some("page")] { "Worker stats" }
                     a href="/admin/stats/workers/requests" aria-current=[nav_workers_requests.then_some("page")] { "Request logs" }
                  }
                  a href="/admin/stats/recent" aria-current=[nav_recent.then_some("page")] { "Recently imported" }
                  a href="/admin/stats/signups" aria-current=[nav_signups.then_some("page")] { "Registered accounts" }
                  a href="/admin/stats/ads" aria-current=[nav_ads.then_some("page")] { "Ads" }
                  a href=(PAYGATE_ADMIN_PATH) aria-current=[nav_paygate.then_some("page")] { "PayGate" }
                  a href="/admin/stats/antiddos" aria-current=[nav_antiddos.then_some("page")] { "Anti-DDoS" }
                  a href="/admin/stats/pacing" aria-current=[nav_pacing.then_some("page")] { "Pacing" }
                  a href="/admin/stats/proxies" aria-current=[nav_proxies.then_some("page")] { "Residential proxies" }
                  a href="/admin/stats/grok" aria-current=[nav_grok.then_some("page")] { "Grok Plus accounts" }
                  a href="/admin/stats/keyboxes" aria-current=[nav_keyboxes.then_some("page")] { "Android keyboxes" }
                  a href="/admin/stats/version" aria-current=[nav_version.then_some("page")] { "App version" }
                  a href="/admin/stats/liveness" aria-current=[nav_liveness.then_some("page")] { "Liveness" }
                  a href=(API_READS_PATH) aria-current=[nav_api_reads.then_some("page")] { "API reads" }
                  a href=(LIMITS_PATH) aria-current=[nav_limits.then_some("page")] { "Search limits" }
                  a href=(MAINTENANCE_PATH) aria-current=[nav_maintenance.then_some("page")] { "Search maintenance" }
                  a href="/admin/stats/out" aria-current=[nav_out.then_some("page")] { "Out / unverified" }
                  a href="/admin/stats/restrictions" aria-current=[nav_restrictions.then_some("page")] { "Restrictions" }
                  a href="/admin/stats/fingerprints" aria-current=[nav_fingerprints.then_some("page")] { "Fingerprints" }
                  a href="/admin/import" { "Account import" }
                  a class="admin-home" href="/" { "← Back to site" }
               }
               main
                  id="admin-stats-main"
                  class="admin-stats"
                  data-page=(active)
                  data-session-id=[session_id]
               {
                  (content)
               }
            }
         }
      }
   }
}

pub(crate) fn forbidden(theme: &str) -> Markup {
   frame(
      theme,
      "Administrator sign-in required",
      "forbidden",
      None,
      html! {
         header class="admin-page-header" {
            p class="admin-eyebrow" { "Operations / access" }
            h1 { "Administrator sign-in required" }
            p { "Sign in with the administrator pass account to inspect pool telemetry, restriction history, and session probes." }
         }
         section class="admin-stats-panel" {
            p class="admin-notice admin-notice--warn" {
               "Your current browser session does not hold an active administrator pass cookie."
            }
            div class="admin-action-buttons" {
               a class="admin-btn admin-btn--primary" href="/search-pass/login" { "Sign in with pass" }
               a class="admin-btn" href="/" { "Return to home page" }
            }
         }
      },
   )
}

pub(crate) fn kind_label(kind: crate::stats::Restriction) -> &'static str {
   kind.label()
}

pub(crate) fn page(theme: &str, data: Option<&Dashboard>, minutes: i32) -> Markup {
   frame(
      theme,
      "Statistics",
      "dashboard",
      None,
      overview_content(data, minutes),
   )
}

fn overview_header(data: Option<&Dashboard>, minutes: i32, now: OffsetDateTime) -> Markup {
   html! {
      header class="admin-page-header stats-header" {
         div class="admin-page-header-row" {
            div {
               h1 { "Statistics" }
               p class="admin-muted" { "Search, hashtag and quote requests across web, API and RSS." }
            }
            form class="admin-stats-toolbar-meta" action="/admin/stats" method="get" {
               input type="hidden" name="minutes" value=(minutes);
               p class="admin-stats-updated" id="stats-updated" {
                  @if data.is_some() { "Updated " (timestamp(now)) }
                  @else { "Telemetry unavailable" }
               }
               button id="stats-refresh-toggle" class="admin-stats-refresh-badge" type="button"
                  aria-label="Automatic refresh" aria-pressed="true" hidden {
                  span class="admin-stats-live-dot" {}
                  span id="stats-countdown" { "Auto · 30s" }
               }
               button id="stats-refresh-now" class="admin-btn" type="submit" {
                  svg viewBox="0 0 20 20" width="16" height="16" aria-hidden="true" {
                     path d="M16.5 8a7 7 0 1 0 0 4M16.5 3v5h-5"
                        fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" {}
                  }
                  "Refresh"
               }
            }
         }
         div class="stats-navigation" {
            nav class="admin-range-tabs" aria-label="Time window" {
               @for (value, label) in RANGES {
                  @let active = value == minutes;
                  a class="admin-range-tab" href=(format!("/admin/stats?minutes={value}"))
                     aria-current=[active.then_some("page")] { (label) }
               }
            }
            @if let Some(dashboard) = data {
               nav class="stats-jumps" aria-label="Jump to section" {
                  @if !dashboard.buckets.is_empty() {
                     a href="#stats-trends" { "Trends" }
                     a href="#stats-traffic-table" { "Minute data" }
                  }
                  a href="#origin-timings" { "Live routes" }
                  a href="#stats-operations" { "Operations" }
                  a href="#stats-pools" { "Pools" }
               }
            }
         }
      }
   }
}

fn traffic_count(count: i128) -> String {
   i64::try_from(count).map_or_else(|_| count.to_string(), format_with_commas)
}

fn response_mix(summary: &TrafficSummary) -> Markup {
   let total = summary.completed();
   if total == 0 {
      return html! { p class="admin-muted" { "No completed responses in this window." } };
   }
   let outcomes = [
      ("answered", "Success", summary.successful),
      ("empty", "Empty", summary.empty),
      ("challenged", "Challenged", summary.challenged),
      ("rejected", "Denied", summary.rejected),
      ("rate-limited", "Rate limited", summary.rate_limited),
      ("failed", "Failed", summary.failed),
      ("other", "Other", summary.other),
   ];
   let share = |value: i128| 100.0 * value as f64 / total as f64;
   let mut offset = 0;
   let segments = outcomes.map(|(tone, _, count)| {
      let start = share(offset);
      offset += count;
      (tone, start, share(count))
   });
   html! {
      div class="stats-mix" {
         div class="stats-mix-heading" {
            h3 { "Response mix" }
            span { (traffic_count(total)) " completed" }
         }
         svg class="stats-mix-bar" viewBox="0 0 100 1" preserveAspectRatio="none" aria-hidden="true" {
            @for (tone, start, width) in segments {
               @if width > 0.0 {
                  rect data-tone=(tone) x=(start) y="0" width=(width) height="1" {}
               }
            }
         }
         dl class="stats-mix-legend" {
            @for (tone, label, count) in outcomes {
               div data-tone=(tone) {
                  dt { (label) }
                  dd { (traffic_count(count)) }
                  dd class="stats-share" { (format_panel_val(Some(share(count)), "%")) }
               }
            }
         }
      }
   }
}

fn traffic_summary(t: &TrafficSummary, minutes: i32, latest: i64) -> Markup {
   let health = t.health();
   html! {
      section class=(format!("admin-verdict admin-verdict--{}", health.modifier())) aria-labelledby="stats-health" {
         div class="admin-verdict-main" {
            h2 id="stats-health" {
               span class="admin-verdict-dot" {}
               "Origin search health: " (health.label())
            }
            p class="admin-muted" {
               (traffic_count(t.recorded_minutes)) " of " (format_with_commas(i64::from(minutes))) " minutes recorded"
               " · Latest " (minute_label(latest))
            }
         }
         dl class="admin-verdict-facts" {
            div {
               dt { "Incoming" }
               dd { (traffic_count(t.incoming)) }
               dd class="stats-detail" { @if let Some(peak) = t.peak { "Peak " (format_with_commas(peak)) "/min" } }
            }
            div {
               dt { "Answered" }
               dd { (traffic_count(t.answered())) }
               dd class="stats-detail" {
                  @if t.answered() > 0 {
                     (format_panel_val(Some(100.0 * t.empty as f64 / t.answered() as f64), "%")) " empty"
                  } @else { "No answers" }
               }
            }
            div {
               dt { "Faults" }
               dd { (traffic_count(t.bad())) }
               dd class="stats-detail" {
                  @if let Some(rate) = t.error_rate() {
                     (format_panel_val(Some(rate), "%")) " fault share"
                  } @else { "No admissions" }
               }
            }
            div {
               dt { "Answered latency (mean)" }
               dd { (format_panel_val(t.answered_latency.avg_ms, "ms")) }
               dd class="stats-detail" {
                  @if let Some(max) = t.answered_latency.max_ms { "Max " (max) " ms" }
                  @else { "No timed answers" }
               }
            }
         }
         (response_mix(t))
         details id="stats-definitions" class="stats-definitions" {
            summary { "How to read these numbers" }
            p {
               (health.detail()) " Fault share is measured across " (traffic_count(t.admitted())) " admitted responses. "
               "Callers turned away or challenged are not counted."
            }
            p {
               "Incoming counts requests when they start. The mix shows each outcome as a share of completed responses. "
               "Answers include successes, redirects and empty results. Only recorded minutes contribute to rates, "
               "including the minute in progress."
            }
            p {
               (format_with_commas(t.answered_latency.samples)) " of " (traffic_count(t.answered())) " answers timed. "
               "Latency includes queue time and ends at the response headers. Timed answers exclude redirects "
               "and older responses without separate timings. "
               "All completed latency (mean): " (format_panel_val(t.latency.avg_ms, "ms"))
               @if let Some(max) = t.latency.max_ms {
                  " · n=" (t.latency.samples) " · max " (max) " ms"
               }
            }
         }
      }
   }
}

fn latency_cell(latency: LatencySummary) -> Markup {
   html! {
      td {
         (format_panel_val(latency.avg_ms, "ms"))
         @if let Some(max) = latency.max_ms {
            small { "n=" (latency.samples) " · max " (max) " ms" }
         }
      }
   }
}

fn overview_content(data: Option<&Dashboard>, minutes: i32) -> Markup {
   let buckets = data.map_or_else(Vec::new, |dashboard| {
      let mut sorted: Vec<_> = dashboard.buckets.iter().collect();
      sorted.sort_unstable_by_key(|bucket| bucket.minute);
      sorted
   });
   let now = OffsetDateTime::now_utc();
   let now_unix = now.unix_timestamp();
   let summary = TrafficSummary::from_buckets(&buckets);
   let hourly = minutes == WEEK_MINUTES;
   let include_date = minutes >= DAY_MINUTES;
   let series = samples(&buckets, hourly);
   // Plot bucket starts, including the first partial hour of a week. Do not
   // shift the axis to the last nonempty bucket when traffic stops.
   let step = if hourly { 3600 } else { 60 };
   let window_start = data.map_or(0, |d| d.start_unix.div_euclid(step) * step);
   let window_end = data.map_or(0, |d| (d.end_unix - 1).div_euclid(step) * step);
   let estimate = data
      .and_then(|dashboard| dashboard.capacity)
      .filter(|value| value.is_finite());
   let mut restrictions: Vec<_> = data
      .into_iter()
      .flat_map(|dashboard| &dashboard.restrictions)
      .filter(|row| row.search_only > 0 || row.suspended > 0)
      .collect();
   restrictions.sort_unstable_by_key(|row| std::cmp::Reverse(row.minute));

   html! {
      div
         class="admin-stats-content"
         data-minutes=(minutes)
         data-refresh-interval="30"
         data-series=(series_json(&series))
         data-window-start=(window_start)
         data-window-end=(window_end)
         data-hourly=(hourly)
         data-include-date=(include_date)
      {
         (overview_header(data, minutes, now))
         p id="stats-status" class="admin-notice admin-notice--error" role="status" hidden[data.is_some()] {
            @if data.is_none() {
               "Statistics are temporarily unavailable. Use Refresh to retry."
            }
         }
         @if let Some(dashboard) = data && dashboard.dropped_events > 0 {
            p class="admin-notice admin-notice--warn" {
               "Some statistics may be incomplete. This server dropped " (dashboard.dropped_events)
               " telemetry events since startup, across all time windows."
            }
         }
         @if let Some(latest) = buckets.last() {
            (traffic_summary(&summary, minutes, latest.minute))
         }

         section id="stats-trends" class="admin-section" aria-labelledby="stats-red-title" hidden[data.is_none()] {
            div class="admin-section-heading" {
               div {
                  h2 id="stats-red-title" { "Traffic trends" }
                  p id="inspector-hint" hidden[series.is_empty()] {
                     @if hourly { "Hourly averages" } @else { "Minute by minute" }
                     " · " span id="chart-timezone" { "UTC" }
                     span class="stats-interactive" { " · Click to pin, drag to zoom, Esc to clear." }
                  }
               }
               div class="admin-chart-controls" hidden[series.is_empty()] {
                  div class="admin-range-tabs" role="group" aria-label="Charts to show" {
                     @for (group, label) in [("all", "All"), ("volume", "Volume"), ("latency", "Latency"), ("outcomes", "Outcomes")] {
                        button type="button" id=(format!("chart-group-{group}")) class="admin-range-tab" data-chart-group=(group)
                           aria-pressed=(group == "all") { (label) }
                     }
                  }
                  div class="admin-range-tabs" role="group" aria-label="Smoothing" {
                     button id="chart-mode-raw" class="admin-range-tab" type="button" data-smooth="1" aria-pressed="true" { "Raw" }
                     button id="chart-mode-smooth" class="admin-range-tab" type="button" data-smooth="3" aria-pressed="false"
                        title="Average neighboring points. The range average always uses the original measurements." { "3-point avg" }
                  }
               }
            }
            div id="stats-inspector" class="admin-inspector" hidden[series.is_empty()] {
               div class="stats-inspector-tools" {
                  span id="inspector-time" {}
                  input id="chart-scrub" type="range" min="0" max=(series.len().saturating_sub(1))
                     aria-label="Inspect a recorded interval" aria-describedby="inspector-hint";
                  div class="stats-inspector-actions" {
                     button id="chart-unpin" class="admin-btn" type="button" disabled { "Unpin" }
                     button id="chart-reset-zoom" class="admin-btn" type="button" disabled { "Reset zoom" }
                     button id="chart-values-toggle" class="admin-btn" type="button" aria-expanded="false" aria-controls="inspector-values" { "All values" }
                  }
               }
               div id="inspector-values" class="admin-inspector-grid" hidden {}
            }
            p id="stats-traffic-empty" class="admin-empty" hidden[!series.is_empty()] {
               @if data.is_some() { "No search or quote requests recorded. Try a longer time window." }
            }
            div id="stats-red" class="admin-panel-grid" hidden[series.is_empty()] {
               @if !series.is_empty() {
                  @for spec in &PANELS {
                     (panel(&series, spec, (window_start, window_end), hourly, include_date))
                  }
               }
            }
            @if !series.is_empty() {
               section id="stats-outcomes" class="admin-section" aria-labelledby="stats-breakdown-title" {
                  div class="admin-section-heading" {
                     h2 id="stats-breakdown-title" { "Faults & other responses" }
                     a class="admin-btn" href={ (LIMITS_PATH) "#search-429s" } { "Inspect recent 429s →" }
                  }
                  p class="admin-hint" {
                     "Search quota 429s count as Denied. Verification prompts count as Challenged. "
                     "Other search 429s include upstream capacity and uncached fetch budgets."
                  }
                  @if summary.bad() == 0 && summary.rejected == 0 && summary.other == 0 {
                     p class="admin-zero-faults" {
                        "No failures, rate limits, denials or other errors recorded."
                     }
                  } @else {
                     div id="stats-breakdown" class="admin-panel-grid admin-panel-grid--compact" {
                        @for spec in &BREAKDOWN {
                           (panel(&series, spec, (window_start, window_end), hourly, include_date))
                        }
                     }
                  }
               }
            }
         }
         @if !buckets.is_empty() {
            (minute_table(&buckets))
         }

         @if let Some(dashboard) = data {
            (origin_timings(&dashboard.origin_timings))

            section id="stats-operations" class="admin-section" aria-labelledby="stats-operations-title" {
               div class="admin-section-heading" {
                  h2 id="stats-operations-title" { "Live operations" }
                  a class="admin-text-link" href="#admin-stats-main" { "Back to statistics ↑" }
               }
               div class="admin-hero-grid" {
                  (gate_card(&dashboard.gate, now_unix))
                  (search_gate_card(
                     &dashboard.search_gate,
                     dashboard.census.search,
                     dashboard.census.search_pass,
                     dashboard.census.view_clean,
                     dashboard.census.view_pass,
                  ))
                  (clearance_card(&dashboard.clearance))
               }
            }
            (pools_section(&dashboard.census, dashboard.pool, estimate, dashboard.dropped_events))
            (search_empty_accounts_section(&dashboard.search_accounts))
         }

         section class="admin-section" aria-labelledby="stats-restrictions-title" hidden[data.is_none()] {
            div class="admin-section-heading" {
               div {
                  h2 id="stats-restrictions-title" { "Recent restrictions" }
                  p { "Latest observation per account and restriction type in this window. Showing up to 12 minutes." }
               }
               a class="admin-btn" href="/admin/stats/restrictions" { "Investigate restrictions →" }
            }
            p id="stats-restrictions-empty" class="admin-empty" hidden[!restrictions.is_empty()] {
               "No account restriction events were recorded in this window."
            }
            div id="stats-restrictions-list" class="stats-restrictions-list" hidden[restrictions.is_empty()] {
               @for row in restrictions.into_iter().take(12) {
                  div class="stats-restriction-row" {
                     (minute_label(row.minute))
                     div class="admin-badge-row" {
                        @if row.search_only > 0 {
                           a class="stats-restriction-badge stats-restriction-badge--search" href="/admin/stats/restrictions?kind=1" {
                              (row.search_only) " search-only / banned"
                           }
                        }
                        @if row.suspended > 0 {
                           a class="stats-restriction-badge stats-restriction-badge--suspended" href="/admin/stats/restrictions?kind=2" {
                              (row.suspended) " suspended"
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

fn minute_table(buckets: &[&Bucket]) -> Markup {
   html! {
      details id="stats-traffic-table" class="admin-details" {
         summary {
            "Minute data"
            span class="admin-muted" {
               (buckets.len().min(TABLE_LIMIT))
               @if buckets.len() > TABLE_LIMIT { " of " (buckets.len()) }
               " recorded minutes"
            }
         }
         div id="stats-minute-scroll" class="admin-table-wrap admin-stats-table-scroll" role="region" aria-label="Traffic data table" tabindex="0" {
            table class="admin-table" {
               caption {
                  "Latency is the mean of n timed requests. A dash means no samples. "
                  @if buckets.len() > TABLE_LIMIT {
                     "Showing the latest " (TABLE_LIMIT) " recorded minutes."
                  }
               }
               thead {
                  tr {
                     @for label in ["Minute", "Incoming", "Answered", "Empty", "Denied", "Other 429s", "Failed", "Other", "Challenged", "Fault %", "Answered latency", "All completed latency"] {
                        th scope="col" { (label) }
                     }
                  }
               }
               tbody id="stats-rows" {
                  @for bucket in buckets.iter().rev().take(TABLE_LIMIT) {
                     @let row = TrafficSummary::from_buckets(&[bucket]);
                     tr data-minute=(bucket.minute) {
                        th scope="row" class="admin-col-time" { (minute_label(bucket.minute)) }
                        td { (bucket.incoming) }
                        td { (row.answered()) }
                        td { (bucket.empty) }
                        td { (bucket.rejected) }
                        td { (bucket.rate_limited) }
                        td { (bucket.failed) }
                        td { (bucket.other) }
                        td { (bucket.challenged) }
                        td class=(format!("stats-fault--{}", row.health().modifier())) { (format_panel_val(row.error_rate(), "%")) }
                        (latency_cell(bucket.answered_latency))
                        (latency_cell(bucket.latency))
                     }
                  }
               }
            }
         }
      }
   }
}

fn origin_timings(rows: &[RouteTiming]) -> Markup {
   let samples: usize = rows.iter().map(|row| row.samples).sum();
   let timeouts: usize = rows.iter().map(|row| row.timeouts).sum();
   let incomplete: usize = rows.iter().map(|row| row.incomplete).sum();
   html! {
      details id="origin-timings" class="admin-details" open {
         summary {
            "Live routes · last 60 seconds"
            @if !rows.is_empty() {
               span class="admin-muted" { (samples) " samples · " (timeouts) " timeouts · " (incomplete) " incomplete" }
            }
         }
         @if rows.is_empty() {
            p class="admin-empty" { "No route samples on this server in the last minute." }
         } @else {
            div id="stats-route-scroll" class="admin-table-wrap admin-stats-table-scroll" role="region" aria-label="Response times by route" tabindex="0" {
               table class="admin-table" {
                  caption {
                     "p50 / " strong { "p95" } " / p99 in ms · up to " (SAMPLES) " samples per route on this server. "
                     span class="stats-interactive" { "Sort time columns by p95. " }
                     "Queue measures admission. Body includes compression and streaming. Incomplete includes cancellations and body errors."
                  }
                  thead {
                     tr {
                        @for label in ["Route", "Samples", "Queue", "Handler", "Body", "Total", "Timeouts", "Incomplete"] {
                           th scope="col" aria-sort=[(label == "Samples").then_some("descending")] { (label) }
                        }
                     }
                  }
                  tbody {
                     @for row in rows {
                        tr {
                           th scope="row" { (row.route) }
                           td { (row.samples) }
                           @for [p50, p95, p99] in [row.queue_ms, row.handler_ms, row.body_ms, row.total_ms] {
                              td data-sort=(p95) { (p50) " / " strong { (p95) } " / " (p99) }
                           }
                           td class=[(row.timeouts > 0).then_some("stats-fault--bad")] { (row.timeouts) }
                           td class=[(row.incomplete > 0).then_some("stats-fault--warn")] { (row.incomplete) }
                        }
                     }
                  }
               }
            }
         }
      }
   }
}

/// The reading the flood trigger is held against: the share over the
/// window, not the last minute's, which can be the pool's dry minute.
fn flood_reading_label(pressure: &PressureStatus) -> String {
   if pressure.window_reports == 0 {
      "No report yet".to_owned()
   } else if pressure.window_ready {
      format!(
         "{}% over {}m",
         pressure.window_share, pressure.window_reports
      )
   } else {
      format!(
         "{}% over {}/{}m, not judged yet",
         pressure.window_share, pressure.window_reports, pressure.window_minutes
      )
   }
}

/// How far the sustained trigger's streak has run, or that it is off.
fn sustained_label(pressure: &PressureStatus) -> String {
   if pressure.sustained_percent == 0 {
      "Off".to_owned()
   } else {
      format!(
         "{}/{}m @ ≥{}%",
         pressure.streak_minutes, pressure.sustained_minutes, pressure.sustained_percent
      )
   }
}

fn gate_card(gate: &GateStatus, now_unix: i64) -> Markup {
   let pressure = &gate.pressure;
   let (tone, badge_tone, state_label, summary_line) = if !gate.enabled {
      (
         "idle",
         "neutral",
         "Off",
         "Anti-DDoS is switched off: no visitor is asked to solve a check. The fallback share is \
          still measured.",
      )
   } else if !gate.armed {
      (
         "idle",
         "neutral",
         "Unarmed",
         "Turnstile keys are not configured, so there is no check to show.",
      )
   } else if gate.everyone {
      (
         "warn",
         "warn",
         "Active — Everyone",
         "Manual override is challenging every unverified visitor across gated pages.",
      )
   } else if gate.checking_everyone {
      let reason_text = match pressure.cause {
         Some(Cause::Sustained) => "Sustained profile-timeline fallback crossed threshold.",
         Some(Cause::Spike) | None => {
            "Profile-timeline fallback over the flood window crossed the flood threshold."
         },
      };
      ("bad", "bad", "Active — Flood", reason_text)
   } else if !gate.automatic {
      (
         "ok",
         "ok",
         "Armed — Manual",
         "The automatic switch is off: a flooded pool does not put the check up by itself.",
      )
   } else if pressure.streak_minutes > 0 {
      (
         "warn",
         "warn",
         "Armed — Watching streak",
         "Fallback is above the sustained threshold; gate activates if streak reaches target.",
      )
   } else {
      (
         "ok",
         "ok",
         "Armed — Calm",
         "UserTweets pool is keeping up with demand; automatic gate is standing by.",
      )
   };

   let hold_remaining = pressure
      .until
      .map(|until| (until - now_unix).max(0))
      .filter(|&secs| secs > 0);

   html! {
      div class=(format!("admin-gate-card admin-gate-card--{tone}")) {
         div class="admin-gate-header" {
            strong { "Anti-DDoS & timeline pressure" }
            span class=(format!("admin-badge admin-badge--{badge_tone}")) { (state_label) }
         }
         p class="admin-gate-detail" {
            (summary_line)
            @if let Some(secs) = hold_remaining {
               " Hold remaining: " ((secs + 59) / 60) "m."
            }
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Fallback share" }
               dd {
                  (pressure.share) "%"
                  @if pressure.sample > 0 {
                     " (" (pressure.sample) "/m)"
                  }
               }
            }
            div {
               dt { "Flood reading" }
               dd { (flood_reading_label(pressure)) }
            }
            div {
               dt { "Sustained trigger" }
               dd { (sustained_label(pressure)) }
            }
            div {
               dt { "Spike / hold" }
               dd {
                  "≥" (pressure.flood_percent) "% over " (pressure.window_minutes) "m · "
                  (pressure.hold_minutes) "m"
               }
            }
            div {
               dt { "Pass / edges" }
               dd {
                  (gate.pass_minutes) "m · "
                  (gate.blocked_networks) " ASN · "
                  (gate.watched_countries) " CC"
               }
            }
         }
         // Changed, switched off, or lifted without a restart. A check that
         // went up by itself can be lifted from here as well; one pinned up
         // by hand is a setting, and is taken down on its page.
         div class="admin-action-buttons" {
            @if gate.checking_everyone && !gate.everyone {
               button
                  id="gate-lift"
                  class="admin-btn admin-btn--primary"
                  type="button"
                  title="Takes the check down now and starts the readings over. No restart."
               {
                  "Lift the check now"
               }
            }
            a class="admin-btn" href="/admin/stats/antiddos" { "Anti-DDoS settings →" }
         }
      }
   }
}

/// Live Search Gate, API Maintenance, and Pool Transfer control card on `/admin/stats`.
fn search_gate_card(
   status: &SearchGateStatus,
   public_search_accounts: usize,
   pass_search_accounts: usize,
   public_view_clean_accounts: usize,
   pass_view_accounts: usize,
) -> Markup {
   use crate::config::SearchGateMode;
   let (tone, badge, label, detail) = match status.mode {
      SearchGateMode::PassOnly => {
         (
            "ok",
            "ok",
            "Paid pass only",
            "Free visitors are blocked from /search, hashtags, profile search, quote search, and \
             search RSS. Only active search-pass holders can search.",
         )
      },
      SearchGateMode::Turnstile => {
         (
            "warn",
            "warn",
            "Turnstile checkbox",
            "Free visitors solve a 5-minute Cloudflare Turnstile checkbox before searching. \
             Search-pass holders skip it.",
         )
      },
      SearchGateMode::Off => {
         if status.configured_mode == SearchGateMode::Turnstile && !status.keys {
            (
               "warn",
               "warn",
               "Off — No keys",
               "Turnstile checkbox mode is configured, but [turnstile] keys are missing, so \
                search is currently open to everyone.",
            )
         } else {
            (
               "idle",
               "neutral",
               "Off — Open",
               "Search gate is off. All visitors can run searches without a pass or checkbox.",
            )
         }
      },
      SearchGateMode::AdminOnly => {
         (
            "bad",
            "bad",
            "Maintenance (admin only)",
            "Search maintenance mode is active. Only authenticated administrators (admin session \
             or admin API key) can search; all other web, RSS, agent, and /api/search callers \
             receive HTTP 503.",
         )
      },
      SearchGateMode::BrowserMaintenance => {
         (
            "warn",
            "warn",
            status.mode.label(),
            status.browser_maintenance_detail(),
         )
      },
   };
   let btn_class = |mode: SearchGateMode| {
      if status.mode == mode {
         "admin-btn admin-btn--primary"
      } else {
         "admin-btn"
      }
   };
   let default_move = pass_search_accounts.clamp(1, 10);
   let default_view_move = public_view_clean_accounts.max(pass_view_accounts).clamp(1, 10);

   html! {
      div id="search-gate-card" class=(format!("admin-gate-card admin-gate-card--{tone}")) {
         div class="admin-gate-header" {
            strong { "Search gate & API maintenance" }
            div class="admin-badge-row" {
               @if status.api_maintenance {
                  span class="admin-badge admin-badge--bad" { "All APIs: Maintenance" }
               } @else {
                  span class="admin-badge admin-badge--ok" { "API: Active" }
               }
               span class=(format!("admin-badge admin-badge--{badge}")) { (label) }
            }
         }
         p class="admin-gate-detail" {
            @if status.api_maintenance {
               strong { "HTTP APIs (/api/*, /mcp, /a2a) are in maintenance mode (administrators only). All WebSockets are disabled. " }
            } @else if status.mode == SearchGateMode::BrowserMaintenance {
               strong { "HTTP and WebSocket search require an approved account's API key. Other reads remain available. " }
            } @else if status.mode == SearchGateMode::AdminOnly {
               strong { "WebSocket search is paused for everyone. Other reads remain available. " }
            }
            (detail)
            @if status.public_search_enabled() && !status.maintenance_cache_only && public_search_accounts == 0 {
               " Note: the public search pool currently has 0 accounts — move accounts below to \
                let public searches run."
            }
            @if let Some(err) = &status.store_error {
               " Saved setting could not be read (" (err) "); running on config file."
            }
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Active mode" }
               dd { (status.mode.label()) }
            }
            div {
               dt { "Degraded search" }
               dd {
                  a href={ (MAINTENANCE_PATH) "#degraded-search" } {
                     (if status.maintenance_cache_only { "On" } else { "Off" })
                  }
               }
            }
            div {
               dt { "All API access" }
               dd { (if status.api_maintenance { "Maintenance (503)" } else { "Open (per pass)" }) }
            }
            div {
               dt { "Public / search-pass" }
               dd { (public_search_accounts) " / " (pass_search_accounts) }
            }
            div {
               dt { "View-clean / view-pass" }
               dd { (public_view_clean_accounts) " / " (pass_view_accounts) }
            }
            div {
               dt { "Settings from" }
               dd {
                  @if let Some(at) = status.saved_at {
                     "Saved here, " (minute_label(at))
                  } @else {
                     "Config file (" (status.file_mode.label()) ")"
                  }
               }
            }
            div {
               dt { "Turnstile keys" }
               dd { (if status.keys { "Configured" } else { "Not configured" }) }
            }
            @if status.mode == SearchGateMode::BrowserMaintenance {
               div {
                  dt { "Approved API search accounts" }
                  dd { (status.maintenance_api_accounts.len()) }
               }
            }
         }
         div class="admin-action-buttons" {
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
               disabled[!status.keys]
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
               disabled[!status.keys]
            {
               (SearchGateMode::BrowserMaintenance.label())
            }
            a class="admin-btn" href=(MAINTENANCE_PATH) { "Configure maintenance →" }
            a class="admin-btn" href=(LIMITS_PATH) { "Search limits →" }
            @if status.api_maintenance {
               button
                  class="admin-btn admin-btn--primary"
                  type="button"
                  data-api-maintenance="false"
                  title="Turn global API maintenance off so /api/* resumes for active Search Pass holders"
               {
                  "Re-open all APIs"
               }
            } @else {
               button
                  class="admin-btn"
                  type="button"
                  data-api-maintenance="true"
                  title="Put all /api/*, /mcp, and /a2a endpoints into maintenance mode (503 for non-admins)"
               {
                  "Put all APIs in maintenance"
               }
            }
            @if status.saved_at.is_some() {
               button id="search-gate-reset" class="admin-btn" type="button" {
                  "Use config file"
               }
            }
         }
         div class="admin-pool-transfer" {
            label for="pool-move-count" { "Search pools" }
            input
               id="pool-move-count"
               type="number"
               min="1"
               max="10000"
               step="1"
               value=(default_move)
               inputmode="numeric"
               aria-label="Number of accounts to move between search pools";
            button
               class="admin-btn"
               type="button"
               data-pool-move-to="search"
               disabled[pass_search_accounts == 0]
               title="Move healthy active accounts from search-pass into the public search pool"
            {
               "→ Public pool"
            }
            button
               class="admin-btn"
               type="button"
               data-pool-move-to="search-pass"
               disabled[public_search_accounts == 0]
               title="Move active accounts from the public search pool back into search-pass"
            {
               "→ Search-pass"
            }
            @if public_search_accounts > 0 {
               button
                  class="admin-btn"
                  type="button"
                  data-pool-move-to="search-pass"
                  data-pool-move-all=(public_search_accounts)
                  title="Move all active accounts from public search back into search-pass"
               {
                  "Move all → search-pass"
               }
            }
         }
         div class="admin-pool-transfer" {
            label for="view-pool-move-count" { "View-clean pools" }
            input
               id="view-pool-move-count"
               type="number"
               min="1"
               max="50000"
               step="1"
               value=(default_view_move)
               inputmode="numeric"
               aria-label="Number of clean view accounts to move between view-clean and view-pass";
            button
               class="admin-btn"
               type="button"
               data-pool-move-to="view-clean"
               disabled[pass_view_accounts == 0]
               title="Move clean view accounts from view-pass back into the public view-clean pool"
            {
               "→ View-clean"
            }
            button
               class="admin-btn"
               type="button"
               data-pool-move-to="view-pass"
               disabled[public_view_clean_accounts == 0]
               title="Move clean view accounts from public view-clean into the search-pass-only view-pass pool"
            {
               "→ View-pass"
            }
            @if public_view_clean_accounts > 0 {
               button
                  class="admin-btn"
                  type="button"
                  data-pool-move-to="view-pass"
                  data-pool-move-all=(public_view_clean_accounts)
                  title="Move all clean view accounts from public view-clean into view-pass"
               {
                  "Move all → view-pass"
               }
            }
            @if pass_view_accounts > 0 {
               button
                  class="admin-btn"
                  type="button"
                  data-pool-move-to="view-clean"
                  data-pool-move-all=(pass_view_accounts)
                  title="Move all clean view accounts from view-pass back into public view-clean"
               {
                  "Move all → view-clean"
               }
            }
         }
         div class="admin-pool-transfer" {
            label for="pool-move-from" { "Move between any pools" }
            select id="pool-move-from" aria-label="Source pool" {
               option value="search-pass" data-pool-count=(pass_search_accounts) selected[pass_search_accounts > 0] {
                  "From: Search-pass (" (pass_search_accounts) ")"
               }
               option value="search" data-pool-count=(public_search_accounts) selected[pass_search_accounts == 0 && public_search_accounts > 0] {
                  "From: Public search (" (public_search_accounts) ")"
               }
               option value="view-clean" data-pool-count=(public_view_clean_accounts) selected[pass_search_accounts == 0 && public_search_accounts == 0 && public_view_clean_accounts > 0] {
                  "From: Public view-clean (" (public_view_clean_accounts) ")"
               }
               option value="view-pass" data-pool-count=(pass_view_accounts) selected[pass_search_accounts == 0 && public_search_accounts == 0 && public_view_clean_accounts == 0] {
                  "From: View-pass (" (pass_view_accounts) ")"
               }
               option value="reserve" data-pool-count="50000" { "From: Reserve" }
               option value="selling" data-pool-count="50000" { "From: For sale (selling)" }
               option value="selling-suspended" data-pool-count="50000" { "From: For sale (suspended)" }
            }
            select id="pool-move-to" aria-label="Destination pool" {
               option value="view-pass" selected[pass_search_accounts > 0 || public_view_clean_accounts > 0] {
                  "→ To: View-pass (" (pass_view_accounts) ")"
               }
               option value="view-clean" selected[pass_search_accounts == 0 && public_view_clean_accounts == 0] {
                  "→ To: Public view-clean (" (public_view_clean_accounts) ")"
               }
               option value="search-pass" {
                  "→ To: Search-pass (" (pass_search_accounts) ")"
               }
               option value="search" {
                  "→ To: Public search (" (public_search_accounts) ")"
               }
               option value="reserve" { "→ To: Reserve (untouched)" }
               option value="selling" { "→ To: For sale (selling)" }
               option value="selling-suspended" { "→ To: For sale (suspended)" }
            }
            input
               id="pool-move-any-count"
               type="number"
               min="1"
               max="50000"
               step="1"
               value=(default_move.max(default_view_move))
               inputmode="numeric"
               aria-label="Number of accounts to move between selected pools";
            button
               id="pool-move-any-btn"
               class="admin-btn admin-btn--primary"
               type="button"
               title="Move the specified number of active clean accounts from the selected source pool to the destination pool"
            {
               "Move"
            }
            button
               id="pool-move-any-all-btn"
               class="admin-btn"
               type="button"
               title="Move all eligible active accounts from the selected source pool to the destination pool"
            {
               "Move all"
            }
            a class="admin-btn" href="/admin/stats/recent?pool=search-pass" { "View search-pass" }
            a class="admin-btn" href="/admin/stats/recent?pool=view-pass" { "View view-pass" }
            a class="admin-btn" href="/admin/stats/recent?pool=view-clean" { "View view-clean" }
         }
      }
   }
}

/// The search `cf_clearance` (Cloudflare JSD) flow and its circuit breaker.
fn clearance_card(status: &ClearanceStatus) -> Markup {
   let (tone, badge, label, detail): (&str, &str, &str, &str) = if !status.enabled {
      (
         "idle",
         "neutral",
         "Disabled",
         "searchClearance is off. Search runs without a cf_clearance cookie.",
      )
   } else if status.tripped {
      (
         "bad",
         "bad",
         "Tripped — disabled",
         "A JSD solve failed, so the whole clearance flow is off until restart. No more x.com \
          clearance requests are made; search continues without the cookie.",
      )
   } else if status.successes == 0 {
      (
         "warn",
         "warn",
         "Armed — no mint yet",
         "Waiting for the first search to visit x.com and mint a cf_clearance.",
      )
   } else {
      (
         "ok",
         "ok",
         "Active",
         "Solving Cloudflare's JSD and attaching cf_clearance to search calls.",
      )
   };

   html! {
      div class=(format!("admin-gate-card admin-gate-card--{tone}")) {
         div class="admin-gate-header" {
            strong { "Search cf_clearance (JSD)" }
            span class=(format!("admin-badge admin-badge--{badge}")) { (label) }
         }
         p class="admin-gate-detail" {
            (detail)
            @if status.tripped {
               @if let Some(reason) = &status.reason {
                  " Reason: " (reason) "."
               }
            }
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Sessions cleared" }
               dd { (status.active_sessions) }
            }
            div {
               dt { "Mints" }
               dd { (status.successes) " / " (status.attempts) }
            }
            div {
               dt { "Failures" }
               dd {
                  (status.failures)
                  @if status.transient_failures > 0 {
                     " (" (status.transient_failures) " transient)"
                  }
               }
            }
            @if let Some(at) = &status.last_ok {
               div {
                  dt { "Last mint" }
                  dd { (at) }
               }
            }
            @if let Some(at) = &status.tripped_at {
               div {
                  dt { "Tripped at" }
                  dd { (at) }
               }
            }
            @if !status.tripped {
               @if let Some(err) = &status.last_error {
                  div {
                     dt { "Last error" }
                     dd { (err) }
                  }
               }
            }
         }
      }
   }
}

   pub(super) fn pool_badge_class(pool: &str) -> &'static str {
      match pool {
         "search" => "admin-badge admin-badge--search",
         "search-pass" | "view-clean" | "view-pass" | "sold" => "admin-badge admin-badge--ok",
         "selling" => "admin-badge admin-badge--search",
         "selling-suspended" => "admin-badge admin-badge--warn",
         "reserve" => "admin-badge admin-badge--neutral",
         "ct0_dead" => "admin-badge admin-badge--warn",
         "rejected" => "admin-badge admin-badge--bad",
         _ => "admin-badge admin-badge--view",
      }
   }

fn pools_section(
   census: &PoolCensus,
   stored_pool: Option<(i64, i64)>,
   estimate: Option<f64>,
   dropped_events: u64,
) -> Markup {
   let pool_value = stored_pool
      .map(|(search, view)| format!("{search} / {view}"))
      .unwrap_or_else(|| format!("{} / {}", census.search + census.search_pass, census.view));

   html! {
      section id="stats-pools" class="admin-section" aria-labelledby="stats-pool-title" {
         div class="admin-section-heading" {
            div {
               h2 id="stats-pool-title" { "Live account pools & operation capacity" }
               p { "Real-time slot states across active search, search-pass, and view pools. Permanently rejected/locked and stale-ct0 accounts are separated into their own pools so active utilization stays accurate." }
            }
            a class="admin-btn" href="/admin/import" { "Import accounts" }
         }

         dl class="admin-kpi-grid admin-stats-metrics" {
            (metric(
               "stats-pool",
               "Active search / view",
               Some(pool_value),
               &format!(
                  "{} loaded ({} search · {} search-pass · {} view-clean · {} view-pass · {} view · {} ct0_dead · {} rejected)",
                  census.total,
                  census.search,
                  census.search_pass,
                  census.view_clean,
                  census.view_pass,
                  census.view,
                  census.ct0_dead_pool,
                  census.rejected_pool
               ),
               "",
            ))
            (metric(
               "stats-estimate",
               "Search budget ceiling",
               estimate.map(|val| format!("{val:.1} calls/min")),
               "50 calls / 15m per verified search account",
               "",
            ))
            div class=(if census.ct0_dead_pool > 0 { "admin-kpi admin-stats-metric admin-kpi--warn admin-stats-metric--warn" } else { "admin-kpi admin-stats-metric" }) {
               dt { "Stale ct0 pool (ct0_dead)" }
               dd id="stats-ct0-dead-pool" {
                  @if census.ct0_dead_pool > 0 {
                     a href="/admin/stats/out?pool=ct0_dead" { (census.ct0_dead_pool) }
                  } @else {
                     "0"
                  }
               }
               dd class="admin-stats-note" { "Excluded from active slots · not restored automatically" }
               @if census.ct0_dead_pool > 0 {
                  button
                     id="resurrect-all-ct0"
                     class="admin-btn admin-btn--sm admin-resurrect-all-ct0"
                     type="button"
                  {
                     "Resurrect all dead CT0"
                  }
               }
            }
            div class=(if census.rejected_pool > 0 { "admin-kpi admin-stats-metric admin-kpi--bad admin-stats-metric--bad" } else { "admin-kpi admin-stats-metric" }) {
               dt { "Rejected / locked pool" }
               dd id="stats-rejected-pool" {
                  @if census.rejected_pool > 0 {
                     a href="/admin/stats/out?pool=rejected" { (census.rejected_pool) }
                  } @else {
                     "0"
                  }
               }
               dd class="admin-stats-note" {
                  @if census.credentials_rejected > 0 {
                     a href="/admin/stats/out?pool=rejected&reason=credentials_rejected" { (census.credentials_rejected) " bad auth" }
                  } @else {
                     (census.credentials_rejected) " bad auth"
                  }
                  " · "
                  @if census.retired > 0 {
                     a href="/admin/stats/out?pool=rejected&reason=retired" { (census.retired) " retired" }
                  } @else {
                     (census.retired) " retired"
                  }
                  " · never retried"
               }
            }
            div class=(if census.demoted_from_search > 0 { "admin-kpi admin-stats-metric admin-kpi--warn admin-stats-metric--warn" } else { "admin-kpi admin-stats-metric" }) {
               dt { "Demoted from search" }
               dd id="stats-demoted" {
                  @if census.demoted_from_search > 0 {
                     a href="/admin/stats/out?pool=demoted" { (census.demoted_from_search) }
                  } @else {
                     "0"
                  }
               }
               dd class="admin-stats-note" { "Queued for trickle SearchTimeline recovery" }
            }
            (metric(
               "stats-bans",
               "Bans & suspensions",
               Some(format!("{} / {}", census.suspended, census.profile_banned)),
               &format!(
                  "{} suspended · {} search-banned · {} profile-banned",
                  census.suspended, census.search_banned, census.profile_banned
               ),
               "",
            ))
            (metric(
               "stats-filters",
               "NSFW filter sync",
               Some(format!("{} cleared", census.filters_cleared)),
               &format!("{} settings-write refused", census.settings_refused),
               "",
            ))
            (metric(
               "stats-parked",
               "Parked calls / global 429",
               Some(format!("{} / {}", census.parked_calls, census.globally_limited)),
               &format!("In-flight waits / cooled · {} dropped stat events", dropped_events),
               if census.parked_calls > 0 || dropped_events > 0 { "warn" } else { "" },
            ))
         }

         @if !census.operations.is_empty() {
            div class="admin-table-wrap" {
               table class="admin-table admin-ops-table" {
                  caption {
                     div class="admin-bar-legend" {
                        span { i class="admin-legend-swatch admin-legend-swatch--free" {} "Free" }
                        span { i class="admin-legend-swatch admin-legend-swatch--busy" {} "Mid-call" }
                        span { i class="admin-legend-swatch admin-legend-swatch--held" {} "Held" }
                        span { i class="admin-legend-swatch admin-legend-swatch--pacing" {} "Pacing (interval)" }
                        span { i class="admin-legend-swatch admin-legend-swatch--resting" {} "Resting (429)" }
                        span { i class="admin-legend-swatch admin-legend-swatch--spent" {} "Window spent" }
                        a class="admin-legend-link" href="/admin/stats/out" title="Inspect all Out / unverified accounts" {
                           i class="admin-legend-swatch admin-legend-swatch--out" {}
                           "Out / unverified"
                        }
                     }
                  }
                  thead {
                     tr {
                        th scope="col" { "GraphQL operation" }
                        th scope="col" { "Pool" }
                        th scope="col" { "Slot utilization" }
                        th scope="col" { "Free" }
                        th scope="col" { "Mid-call" }
                        th scope="col" { "Pacing" }
                        th scope="col" { "Resting" }
                        th scope="col" { "Spent" }
                        th scope="col" { "Out" }
                        th scope="col" { "Pool total" }
                     }
                  }
                  tbody {
                     @for op in &census.operations {
                        (operation_row(op))
                     }
                  }
               }
            }
         }
      }
   }
}

fn operation_row(op: &OperationPool) -> Markup {
   let total = op.accounts.max(1) as f64;
   let non_out_segments = [
      (op.free, "admin-bar-fill--free"),
      (op.busy, "admin-bar-fill--busy"),
      (op.held, "admin-bar-fill--held"),
      (op.pacing, "admin-bar-fill--pacing"),
      (op.resting, "admin-bar-fill--resting"),
      (op.spent, "admin-bar-fill--spent"),
   ];
   let mut cursor_x = 0.0_f64;
   let mut rects = Vec::new();
   for (count, class_name) in non_out_segments {
      if count == 0 {
         continue;
      }
      let width = (count as f64 * 100.0 / total).clamp(0.0, 100.0 - cursor_x);
      rects.push((format!("{cursor_x:.2}"), format!("{width:.2}"), class_name));
      cursor_x = (cursor_x + width).min(100.0);
   }

   let out_href = if op.pool == "search-pass" {
      "/admin/stats/out?pool=search-pass".to_owned()
   } else {
      format!("/admin/stats/out?op={}", op.operation)
   };
   let out_rect = (op.out > 0).then(|| {
      let raw_width = (op.out as f64 * 100.0 / total).clamp(0.0, 100.0);
      let width = raw_width.max(3.0).min(100.0);
      let x = (100.0 - width).min(cursor_x);
      (format!("{x:.2}"), format!("{width:.2}"))
   });

   let pool_badge = pool_badge_class(op.pool);

   html! {
      tr {
         th scope="row" { (op.operation) }
         td { span class=(pool_badge) { (op.pool) } }
         td {
            svg
               class="admin-bar-svg"
               viewBox="0 0 100 10"
               preserveAspectRatio="none"
               role="group"
               aria-label=(format!("{} slot utilization", op.operation))
            {
               @for (x, width, class_name) in &rects {
                  rect x=(x) y="0" width=(width) height="10" class=(class_name) {}
               }
               @if let Some((x, width)) = &out_rect {
                  a
                     href=(out_href)
                     class="admin-bar-link"
                     aria-label=(format!("Inspect {} out or unverified {} accounts", op.out, op.operation))
                  {
                     rect x=(x) y="0" width=(width) height="10" class="admin-bar-fill--out" {
                        title { (op.out) " out / unverified — click to inspect" }
                     }
                  }
               }
            }
         }
         td { (op.free) }
         td { (op.busy + op.held) }
         td { (op.pacing) }
         td { (op.resting) }
         td { (op.spent) }
         td {
            @if op.out > 0 {
               a
                  class="admin-out-link"
                  href=(out_href)
                  title=(format!("Inspect {} out / unverified {} accounts", op.out, op.operation))
               {
                  (op.out)
               }
            } @else {
               "0"
            }
         }
         td { (op.accounts) }
      }
   }
}

fn metric(id: &str, title: &str, value: Option<String>, note: &str, modifier: &str) -> Markup {
   let class = if modifier.is_empty() {
      "admin-kpi admin-stats-metric".to_string()
   } else {
      format!("admin-kpi admin-stats-metric admin-kpi--{modifier} admin-stats-metric--{modifier}")
   };
   html! {
      div class=(class) {
         dt { (title) }
         dd id=(id) { (value.as_deref().unwrap_or("Unavailable")) }
         dd class="admin-stats-note" { (note) }
      }
   }
}

fn search_empty_accounts_section(rows: &[SearchAccountRow]) -> Markup {
   let suspect_count = rows
      .iter()
      .filter(|row| {
         let total = row.empty + row.non_empty;
         row.verified_search
            && ((row.empty >= 5 && total > 0 && row.empty * 2 >= total)
               || row.empty_streak >= crate::api::auth::SEARCH_EMPTY_STREAK_ALERT)
      })
      .count();

   html! {
      section id="stats-search-empty-accounts" class="admin-section" aria-labelledby="stats-search-empty-title" {
         div class="admin-section-heading" {
            div {
               h2 id="stats-search-empty-title" { "Search pool empty-response tracker" }
               p {
                  "Per-account SearchTimeline empty vs non-empty responses recorded in PostgreSQL for this window. "
                  "Supposedly valid (verified) accounts with high empty ratios or active streaks are sorted first."
               }
            }
            div class="admin-badge-row" {
               @if suspect_count > 0 {
                  span class="admin-badge admin-badge--bad" {
                     (suspect_count) " verified account" @if suspect_count != 1 { "s" } " ≥50% empty"
                  }
               }
               a class="admin-btn" href="/admin/stats/restrictions?kind=12" { "Empty-streak alerts →" }
            }
         }

         @if rows.is_empty() {
            p class="admin-empty" {
               "No empty or rate-limited SearchTimeline account responses were recorded in this window."
            }
         } @else {
            div class="admin-table-wrap admin-stats-table-scroll" role="region" aria-label="Search account empty responses" tabindex="0" {
               table class="admin-table" {
                  thead {
                     tr {
                        th scope="col" { "Account" }
                        th scope="col" { "Pool & status" }
                        th scope="col" { "Empty" }
                        th scope="col" { "With results" }
                        th scope="col" { "Empty %" }
                        th scope="col" { "Live streak" }
                        th scope="col" { "RL switches" }
                        th scope="col" { "Quota" }
                        th scope="col" { "Last empty (local)" }
                     }
                  }
                  tbody {
                     @for row in rows {
                        @let total = row.empty + row.non_empty;
                        @let empty_pct = if total > 0 { 100.0 * row.empty as f64 / total as f64 } else { 0.0 };
                        @let pct_class = if row.empty >= 5 && empty_pct >= 80.0 {
                           "admin-badge admin-badge--bad"
                        } else if row.empty >= 5 && empty_pct >= 40.0 {
                           "admin-badge admin-badge--warn"
                        } else {
                           "admin-badge admin-badge--neutral"
                        };
                        @let streak_class = if row.empty_streak >= crate::api::auth::SEARCH_EMPTY_STREAK_ALERT {
                           "admin-badge admin-badge--bad"
                        } else if row.empty_streak >= 5 {
                           "admin-badge admin-badge--warn"
                        } else {
                           "admin-badge admin-badge--neutral"
                        };
                        tr {
                           th scope="row" class="admin-nowrap" {
                              a href=(format!("/admin/stats/sessions/{}", row.session_id)) {
                                 @if row.username.is_empty() {
                                    strong { "Account #" (row.session_id) }
                                 } @else {
                                    strong { "@" (row.username) }
                                    " "
                                    small class="admin-muted" { "#" (row.session_id) }
                                 }
                              }
                           }
                           td {
                              div class="admin-badge-row" {
                                 span class=(pool_badge_class(&row.pool)) {
                                    (row.pool)
                                 }
                                 @if row.verified_search {
                                    span class="admin-badge admin-badge--ok" { "verified" }
                                 } @else {
                                    span class="admin-badge admin-badge--neutral" { "unverified" }
                                 }
                                 @if row.filters_failed {
                                    span class="admin-badge admin-badge--warn" { "filters refused" }
                                 } @else if !row.filters_cleared {
                                    span class="admin-badge admin-badge--neutral" { "filters pending" }
                                 }
                                 @if row.credentials_rejected {
                                    span class="admin-badge admin-badge--bad" { "creds rejected" }
                                 }
                                 @if row.suspended {
                                    span class="admin-badge admin-badge--bad" { "suspended" }
                                 }
                              }
                           }
                           td { (row.empty) }
                           td { (row.non_empty) }
                           td class="admin-nowrap" {
                              @if total > 0 {
                                 span class=(pct_class) { (format!("{empty_pct:.1}%")) }
                              } @else {
                                 "—"
                              }
                           }
                           td class="admin-nowrap" {
                              @if row.empty_streak > 0 {
                                 span class=(streak_class) { (row.empty_streak) }
                              } @else {
                                 "0"
                              }
                           }
                           td { (row.rate_limited) }
                           td class="admin-nowrap" {
                              @if let (Some(rem), Some(lim)) = (row.remaining, row.limit) {
                                 (rem) "/" (lim)
                              } @else {
                                 "—"
                              }
                           }
                           td class="admin-col-time" {
                              @if let Some(ts) = row.last_empty_unix {
                                 (minute_label(ts))
                              } @else {
                                 "—"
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

struct Panel {
   key:       &'static str,
   title:     &'static str,
   unit:      &'static str,
   note:      &'static str,
   tone:      &'static str,
   /// Numerator and weight. A zero weight is a gap, not a zero reading.
   reading:   fn(&TrafficSummary) -> (i128, i128),
   threshold: Option<f64>,
}

const PANELS: [Panel; 6] = [
   Panel {
      key:       "incoming",
      title:     "Request rate",
      unit:      "req/min",
      note:      "Origin search & quote requests per recorded minute.",
      tone:      "rate",
      reading:   |t| (t.incoming, t.recorded_minutes),
      threshold: None,
   },
   Panel {
      key:       "error_rate",
      title:     "Fault rate",
      unit:      "%",
      note:      "Failed or rate limited, per admitted request. Dashed line: 5%.",
      tone:      "errors",
      reading:   |t| (100 * t.bad(), t.admitted()),
      threshold: Some(5.0),
   },
   Panel {
      key:       "answered_latency",
      title:     "Answered latency",
      unit:      "ms",
      note:      "Mean for successful and empty responses only. Gaps have no timed answers.",
      tone:      "latency",
      reading:   |t| {
         (
            i128::from(t.answered_latency.sum_ms),
            i128::from(t.answered_latency.samples),
         )
      },
      threshold: None,
   },
   Panel {
      key:       "latency",
      title:     "All completed latency",
      unit:      "ms",
      note:      "Mean for every completion, including challenges, denials and faults.",
      tone:      "other",
      reading:   |t| (i128::from(t.latency.sum_ms), i128::from(t.latency.samples)),
      threshold: None,
   },
   Panel {
      key:       "answered",
      title:     "Answers served",
      unit:      "resp/min",
      note:      "Successful and empty responses per recorded minute.",
      tone:      "answered",
      reading:   |t| (t.answered(), t.recorded_minutes),
      threshold: None,
   },
   Panel {
      key:       "challenged",
      title:     "Challenges served",
      unit:      "resp/min",
      note:      "Turnstile checks served to visitors (excluded from fault rate).",
      tone:      "challenged",
      reading:   |t| (t.challenged, t.recorded_minutes),
      threshold: None,
   },
];

const BREAKDOWN: [Panel; 4] = [
   Panel {
      key:       "rejected",
      title:     "Access denied",
      unit:      "resp/min",
      note:      "Local quota 429s, maintenance 503s, missing passes, and protected or suspended accounts. Not a fault.",
      tone:      "rejected",
      reading:   |t| (t.rejected, t.recorded_minutes),
      threshold: None,
   },
   Panel {
      key:       "rate_limited",
      title:     "Other 429s",
      unit:      "resp/min",
      note:      "Upstream capacity, IP throttling and fetch budgets. Excludes local search quotas and verification.",
      tone:      "rate-limited",
      reading:   |t| (t.rate_limited, t.recorded_minutes),
      threshold: None,
   },
   Panel {
      key:       "failed",
      title:     "Search failed",
      unit:      "resp/min",
      note:      "Search timeouts and origin or upstream errors. Maintenance blocks are tracked \
                  under Access denied.",
      tone:      "failed",
      reading:   |t| (t.failed, t.recorded_minutes),
      threshold: None,
   },
   Panel {
      key:       "other",
      title:     "Other non-2xx",
      unit:      "resp/min",
      note:      "Other non-fault status codes (such as 404).",
      tone:      "other",
      reading:   |t| (t.other, t.recorded_minutes),
      threshold: None,
   },
];

fn format_panel_val(value: Option<f64>, unit: &str) -> String {
   let Some(value) = value else {
      return "—".to_owned();
   };
   // Match Math.round in admin-stats.js on decimal ties. Toggling smoothing
   // must not change the range average (e.g. 14.25 requests/min).
   if unit == "ms" {
      format!("{:.0} ms", value.round())
   } else if unit == "%" || (value > 0.0 && value < 0.1) {
      let suffix = if unit == "%" { "%" } else { "" };
      if value > 0.0 && value < 0.01 {
         format!("<0.01{suffix}")
      } else {
         format!("{:.2}{suffix}", (value * 100.0).round() / 100.0)
      }
   } else if value >= 100.0 || (value - value.round()).abs() < 0.05 {
      format!("{:.0}", value.round())
   } else {
      format!("{:.1}", (value * 10.0).round() / 10.0)
   }
}

fn panel(
   samples: &[Sample],
   panel: &Panel,
   (window_start, window_end): (i64, i64),
   hourly: bool,
   include_date: bool,
) -> Markup {
   let mut sum = 0_i128;
   let mut weight = 0_i128;
   let values: Vec<_> = samples
      .iter()
      .map(|sample| {
         let (total, count) = (panel.reading)(&sample.traffic);
         let value = (count > 0).then(|| {
            sum += total;
            weight += count;
            total as f64 / count as f64
         });
         (sample.minute, value)
      })
      .collect();
   let peak = values.iter().filter_map(|(_, val)| *val).reduce(f64::max);
   let latest = values.last().and_then(|(_, val)| *val);
   let mean = (weight > 0).then(|| sum as f64 / weight as f64);
   let maximum = peak
      .unwrap_or(0.0)
      .max(panel.threshold.unwrap_or(0.0))
      .max(1.0);
   let span = (window_end - window_start).max(0);
   let span_denom = span.max(60) as f64;
   let max_gap = if hourly { 3600 } else { 60 };

   let x_at = |minute: i64| -> f64 {
      16.0 + 728.0 * ((minute - window_start).clamp(0, span) as f64 / span_denom)
   };
   let y_at = |value: f64| -> f64 { 240.0 - 224.0 * (value.clamp(0.0, maximum) / maximum) };

   // Split into contiguous runs so missing minutes are not connected by fake
   // lines.
   let mut segments: Vec<Vec<(f64, f64)>> = Vec::new();
   let mut prev_minute: Option<i64> = None;
   for &(minute, value) in &values {
      let Some(value) = value else {
         prev_minute = None;
         continue;
      };
      let point = (x_at(minute), y_at(value));
      if let Some(prev) = prev_minute
         && minute.saturating_sub(prev) <= max_gap
         && let Some(seg) = segments.last_mut()
      {
         seg.push(point);
      } else {
         segments.push(vec![point]);
      }
      prev_minute = Some(minute);
   }

   let mut line = String::new();
   let mut area = String::new();
   let mut dots: Vec<(String, String)> = Vec::new();

   for seg in &segments {
      if let [(pt_x, pt_y)] = seg.as_slice() {
         dots.push((format!("{pt_x:.2}"), format!("{pt_y:.2}")));
         continue;
      }
      if let Some(&(first_x, first_y)) = seg.first()
         && let Some(&(last_x, _)) = seg.last()
      {
         if !line.is_empty() {
            line.push(' ');
         }
         let _ = write!(line, "M{first_x:.2} {first_y:.2}");
         if !area.is_empty() {
            area.push(' ');
         }
         let _ = write!(area, "M{first_x:.2} {first_y:.2}");
         for &(pt_x, pt_y) in &seg[1..] {
            let _ = write!(line, " L{pt_x:.2} {pt_y:.2}");
            let _ = write!(area, " L{pt_x:.2} {pt_y:.2}");
         }
         let _ = write!(area, " L{last_x:.2} 240 L{first_x:.2} 240 Z");
      }
   }

   let threshold = panel.threshold.map(|value| {
      let pt_y = y_at(value);
      format!("M16 {pt_y:.2} H744")
   });

   let mid_unix = window_start + span / 2;
   let category = match panel.key {
      "incoming" | "answered" => "volume",
      "answered_latency" | "latency" => "latency",
      _ => "outcomes",
   };

   html! {
      figure
         class="admin-panel"
         data-tone=(panel.tone)
         data-category=(category)
         data-panel-key=(panel.key)
         data-unit=(panel.unit)
         data-threshold=[panel.threshold.map(|val| val.to_string())]
      {
         figcaption class="admin-panel-header" {
            div class="admin-panel-head" {
               h3 { (panel.title) }
               span { (panel.unit) }
            }
            dl class="admin-panel-stats" {
               div {
                  dt data-last-label="" { "Last" }
                  dd data-stat="last" { (format_panel_val(latest, panel.unit)) }
                  dd class="admin-panel-hover-val" data-hover-val="" hidden {}
               }
               div {
                  dt { "Average" }
                  dd data-stat="avg" { (format_panel_val(mean, panel.unit)) }
               }
               div {
                  dt { @if panel.unit == "ms" { "peak mean" } @else { "peak" } }
                  dd data-stat="peak" { (format_panel_val(peak, panel.unit)) }
               }
            }
         }
         p class="admin-empty" data-panel-empty="" hidden[peak.is_some()] {
            @if panel.key == "answered_latency" { "No timed answers in this range." }
            @else if panel.key == "error_rate" { "No admitted requests in this range." }
            @else { "No samples in this range." }
         }
         div class="admin-chart" hidden[peak.is_none()] {
            div class="admin-panel-axis" aria-hidden="true" {
               span data-axis="max" { (format_panel_val(Some(maximum), panel.unit)) }
               span data-axis="mid" { (format_panel_val(Some(maximum / 2.0), panel.unit)) }
               span { "0" }
            }
            svg
               class="admin-panel-svg"
               viewBox="0 0 760 260"
               role="img"
               preserveAspectRatio="none"
               aria-label=(format!("{} over selected window", panel.title))
            {
               path
                  class="stats-grid"
                  vector-effect="non-scaling-stroke"
                  d="M16 16 H744 M16 72 H744 M16 128 H744 M16 184 H744 M16 240 H744"
               {}
               @if let Some(path_d) = threshold {
                  path class="stats-threshold" vector-effect="non-scaling-stroke" d=(path_d) {}
               }
               path class="stats-area" d=(area) {}
               path class="stats-line" vector-effect="non-scaling-stroke" d=(line) {}
               g class="stats-dots" {
                  @for (cx, cy) in &dots {
                     circle class="stats-dot" cx=(cx) cy=(cy) r="4" {}
                  }
               }
               rect class="stats-brush" x="16" y="16" width="0" height="224" hidden {}
               line class="stats-crosshair" x1="16" y1="16" x2="16" y2="240" hidden {}
               circle class="stats-hover-ring" cx="0" cy="0" r="8" hidden {}
               circle class="stats-hover-dot" cx="0" cy="0" r="4.2" hidden {}
               rect class="stats-hit-area" x="16" y="12" width="728" height="236" {}
            }
         }
         div class="admin-panel-xaxis" aria-hidden="true" hidden[peak.is_none()] {
            span data-xaxis="start" { (axis_time_label(window_start, include_date)) }
            span data-xaxis="mid" { (axis_time_label(mid_unix, include_date)) }
            span data-xaxis="end" { (axis_time_label(window_end, include_date)) }
         }
         p class="admin-panel-note" { (panel.note) }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   fn sample_gate() -> GateStatus {
      GateStatus {
         enabled:              true,
         armed:                true,
         automatic:            true,
         everyone:             false,
         cloudflare_turnstile: false,
         checking_everyone:    false,
         blocked_networks:  1,
         watched_countries: 1,
         surge_per_minute:  300,
         pass_minutes:      60,
         pressure:          PressureStatus {
            flooding:          false,
            cause:             None,
            since:             None,
            until:             None,
            share:             0,
            sample:            120,
            observed_at:       Some(1_700_000_000),
            streak_minutes:    0,
            flood_percent:     50,
            window_minutes:    15,
            window_share:      0,
            window_reports:    15,
            window_ready:      true,
            sustained_percent: 3,
            sustained_minutes: 5,
            hold_minutes:      15,
         },
      }
   }

   fn sample_clearance() -> ClearanceStatus {
      ClearanceStatus {
         enabled:            true,
         armed:              true,
         tripped:            false,
         reason:             None,
         tripped_at:         None,
         attempts:           3,
         successes:          3,
         failures:           0,
         transient_failures: 0,
         active_sessions:    3,
         last_ok:            None,
         last_error:         None,
      }
   }

   fn bucket(minute: i64, incoming: i64, success: i64, empty: i64, latency_ms: i64) -> Bucket {
      let finished = success + empty;
      let latency = LatencySummary::new(finished, finished * latency_ms, latency_ms);
      Bucket {
         minute,
         incoming,
         success,
         empty,
         rejected: 0,
         rate_limited: 0,
         failed: 0,
         other: 0,
         challenged: 0,
         latency_ms,
         finished,
         latency,
         answered_latency: latency,
      }
   }

   #[test]
   fn summary_weights_latency_and_counts_answered_without_double_counting_empty() {
      let first = bucket(0, 2, 1, 1, 20);
      let next = bucket(60, 4, 2, 2, 100);
      let current = bucket(120, 5, 4, 0, 140);
      let summary = TrafficSummary::from_buckets(&[&first, &next, &current]);
      assert_eq!(summary.incoming, 11);
      assert_eq!(summary.successful, 7);
      assert_eq!(summary.empty, 3);
      assert_eq!(summary.answered(), 10);
      assert_eq!(summary.completed(), 10);
      assert_eq!(summary.peak, Some(5));
      assert_eq!(summary.latency, LatencySummary::new(10, 1000, 140));
      assert_eq!(summary.answered_latency, summary.latency);
   }

   #[test]
   fn sample_preserves_already_averaged_latency_without_redividing() {
      let row = Bucket {
         minute:           0,
         incoming:         28,
         success:          9,
         empty:            1,
         rejected:         3,
         rate_limited:     5,
         failed:           2,
         other:            1,
         challenged:       7,
         latency_ms:       245,
         finished:         28,
         latency:          LatencySummary::new(28, 6860, 600),
         answered_latency: LatencySummary::new(10, 4512, 550),
      };
      let series = samples(&[&row], false);
      let sample = &series[0].traffic;
      assert_eq!(sample.answered(), 10);
      assert_eq!(sample.empty, 1);
      // 5 rate limited and 2 failed, of the 10 answered and those 7. The 3
      // turned away are on neither side.
      assert!((sample.error_rate().unwrap() - 100.0 * 7.0 / 17.0).abs() < 0.01);
      assert_eq!(sample.latency.avg_ms, Some(245.0));
      assert_eq!(sample.answered_latency.avg_ms, Some(451.2));
   }

   /// A minute that answered ten requests and challenged five hundred, with
   /// `denied` callers turned away and this many faults beside them.
   fn minute_with(denied: i64, rate_limited: i64, failed: i64) -> Bucket {
      let finished = 510 + denied + rate_limited + failed;
      Bucket {
         minute: 0,
         incoming: 600,
         success: 9,
         empty: 1,
         rejected: denied,
         rate_limited,
         failed,
         other: 0,
         challenged: 500,
         latency_ms: 20,
         finished,
         latency: LatencySummary::new(finished, finished * 20, 800),
         answered_latency: LatencySummary::new(10, 5000, 800),
      }
   }

   fn refusal_only(minute: i64, rejected: i64, challenged: i64) -> Bucket {
      let finished = rejected + challenged;
      Bucket {
         rejected,
         challenged,
         finished,
         latency: LatencySummary::new(finished, finished * 20, 40),
         ..bucket(minute, finished, 0, 0, 20)
      }
   }

   #[test]
   fn a_caller_turned_away_is_neither_a_fault_nor_a_request_faults_are_a_share_of() {
      // Ninety feeds refused for want of a pass, and nothing wrong: a healthy
      // minute. It used to read as 90% failed.
      let refused = minute_with(90, 0, 0);
      let quiet = TrafficSummary::from_buckets(&[&refused]);
      assert_eq!(quiet.rejected, 90);
      assert_eq!(quiet.bad(), 0);
      assert!(quiet.error_rate().unwrap().abs() < 0.01);
      assert_eq!(quiet.health(), Health::Healthy);
      assert_eq!(quiet.admitted(), 10);

      // Five rate limited and five failed, of ten answered and those ten: half,
      // however many were refused in the same minute.
      let failing = Bucket {
         minute: 60,
         ..minute_with(90, 5, 5)
      };
      let broken = TrafficSummary::from_buckets(&[&failing]);
      assert_eq!(broken.bad(), 10);
      assert!((broken.error_rate().unwrap() - 50.0).abs() < 0.01);
      assert_eq!(broken.health(), Health::Failing);
      assert_eq!(broken.admitted(), 20);

      // The hour the 7d chart draws agrees with its minutes: those ten faults,
      // of the twenty answered in both and themselves.
      let hour = samples(&[&refused, &failing], true);
      assert_eq!(hour.len(), 1);
      let rows: serde_json::Value = serde_json::from_str(&series_json(&hour)).unwrap();
      assert!((rows[0][9].as_f64().unwrap() - 100.0 * 10.0 / 30.0).abs() < 0.01);
      assert_eq!(rows[0][4], 90.0);
      assert_eq!(rows[0][14], 2);
      assert_eq!(rows[0][15], 30);

      // Nothing but refusals and challenges is no sample at all, not a failure.
      let only_refused = refusal_only(0, 90, 500);
      let idle = TrafficSummary::from_buckets(&[&only_refused]);
      assert_eq!(idle.error_rate(), None);
      assert_eq!(idle.health(), Health::Unknown);
      assert_eq!(idle.answered_latency.avg_ms, None);
      assert_eq!(idle.latency.avg_ms, Some(20.0));
   }

   fn sample_search_gate() -> SearchGateStatus {
      SearchGateStatus {
         mode:                      crate::config::SearchGateMode::PassOnly,
         configured_mode:           crate::config::SearchGateMode::PassOnly,
         file_mode:                 crate::config::SearchGateMode::PassOnly,
         saved_at:                  None,
         store_error:               None,
         keys:                      true,
         maintenance_public_search: true,
         maintenance_cache_only:    false,
         api_maintenance:           false,
         maintenance_api_accounts:  Default::default(),
      }
   }

   fn traffic_dashboard(buckets: Vec<Bucket>) -> Dashboard {
      let end_unix = buckets.iter().map(|row| row.minute).max().unwrap_or(0) + 60;
      Dashboard {
         minutes: 15,
         start_unix: end_unix - 15 * 60,
         end_unix,
         pool: Some((10, 20)),
         capacity: Some(33.3),
         census: PoolCensus::default(),
         gate: sample_gate(),
         search_gate: sample_search_gate(),
         clearance: sample_clearance(),
         dropped_events: 0,
         origin_timings: Vec::new(),
         buckets,
         restrictions: Vec::new(),
         search_accounts: Vec::new(),
      }
   }

   #[test]
   fn a_window_of_refusals_reads_healthy_and_still_shows_how_many() {
      let refused = traffic_dashboard(vec![Bucket {
         minute: 3600,
         ..minute_with(90, 0, 0)
      }]);
      let markup = page("dark", Some(&refused), 15).into_string();
      assert!(markup.contains("Origin search health: Healthy"));
      assert!(markup.contains("0.00% fault share"));
      assert!(markup.contains("Callers turned away or challenged are not counted."));
      assert!(markup.contains("<dt>Faults</dt><dd>0</dd>"));
      assert!(markup.contains("<dt>Denied</dt><dd>90</dd>"));
      assert!(markup.contains("<dt>Answered latency (mean)</dt><dd>500 ms</dd>"));
      assert!(markup.contains("10 of 10 answers timed"));
      assert!(markup.contains("All completed latency (mean): 20 ms · n=600"));
      assert!(markup.contains("<td>500 ms<small>n=10 · max 800 ms</small></td>"));
      // Nothing failed, and the breakdown is still drawn: the refusals are in
      // it, under a note that says they are not a fault.
      assert!(!markup.contains("admin-zero-faults"));
      assert!(markup.contains("id=\"stats-breakdown\""));
      assert!(markup.contains("data-panel-key=\"rejected\""));
      assert!(markup.contains("or suspended accounts. Not a fault."));
   }

   fn chart<'a>(markup: &'a str, key: &str) -> &'a str {
      let (_, panel) = markup
         .split_once(&format!("data-panel-key=\"{key}\""))
         .unwrap();
      panel.split_once("</figure>").unwrap().0
   }

   #[test]
   fn chart_labels_round_ties_consistently_and_keep_small_nonzero_readings() {
      assert_eq!(format_panel_val(Some(14.25), "req/min"), "14.3");
      assert_eq!(format_panel_val(Some(100.5), "resp/min"), "101");
      assert_eq!(format_panel_val(Some(1.125), "%"), "1.13%");
      assert_eq!(format_panel_val(Some(0.001), "%"), "<0.01%");
      assert_eq!(format_panel_val(Some(1.0 / 60.0), "resp/min"), "0.02");
      assert_eq!(format_panel_val(Some(0.0), "ms"), "0 ms");
      assert_eq!(format_panel_val(None, "%"), "—");
   }

   #[test]
   fn fault_chart_uses_admissions_and_mix_uses_completions_not_starts() {
      let dashboard = traffic_dashboard(vec![
         refusal_only(3840, 0, 100),
         bucket(3600, 1200, 95, 4, 80),
         Bucket {
            failed: 1,
            finished: 1,
            latency: LatencySummary::new(1, 2000, 2000),
            ..bucket(3660, 1, 0, 0, 2000)
         },
         refusal_only(3720, 50, 50),
      ]);
      let markup = page("dark", Some(&dashboard), 15).into_string();
      assert!(markup.contains("4 of 15 minutes recorded"));
      assert!(markup.contains("<dt>Incoming</dt><dd>1,401</dd>"));
      assert!(markup.contains("300 completed"));
      assert!(markup.contains("4.04% empty"));
      assert!(markup.contains("<dt>Empty</dt><dd>4</dd><dd class=\"stats-share\">1.33%</dd>"));
      // 99 answers and one failure in two different minutes. The other
      // 200 completions have no bearing on health or the chart average.
      assert!(markup.contains("Origin search health: Degraded"));
      assert!(markup.contains("1.00% fault share"));
      let faults = chart(&markup, "error_rate");
      assert!(faults.contains("data-stat=\"avg\">1.00%</dd>"));
      assert!(faults.contains("data-stat=\"peak\">100.00%</dd>"));
      assert!(faults.contains("data-stat=\"last\">—</dd>"));
      assert_eq!(markup.matches("class=\"stats-fault--idle\">—").count(), 2);
      // Missing minute 3780 separates the last point from the first three.
      assert_eq!(
         chart(&markup, "incoming")
            .matches("class=\"stats-dot\"")
            .count(),
         1
      );
   }

   #[test]
   fn idle_intervals_have_no_fault_percentage_and_do_not_shift_the_window() {
      let mut dashboard = traffic_dashboard(vec![refusal_only(3600, 10, 5)]);
      dashboard.start_unix = 3300;
      dashboard.end_unix = 4200;
      dashboard.dropped_events = 42;
      let markup = page("light", Some(&dashboard), 15).into_string();
      assert!(markup.contains("data-window-start=\"3300\""));
      assert!(markup.contains("data-window-end=\"4140\""));
      assert!(markup.contains("dropped 42 telemetry events since startup"));
      let faults = chart(&markup, "error_rate");
      assert!(faults.contains("No admitted requests in this range."));
      assert!(faults.contains("class=\"admin-chart\" hidden"));
      assert!(faults.contains("data-stat=\"avg\">—</dd>"));
      let (_, data) = markup.split_once("data-series=\"").unwrap();
      let rows: serde_json::Value = serde_json::from_str(data.split_once('"').unwrap().0).unwrap();
      assert!(rows[0][9].is_null());
      assert_eq!(rows[0][15], 0);
   }

   #[test]
   fn empty_traffic_does_not_hide_route_data_or_imply_zero_latency() {
      let empty = traffic_dashboard(Vec::new());
      let markup = page("dark", Some(&empty), 15).into_string();
      assert!(markup.contains("No search or quote requests recorded."));
      assert!(markup.contains("No route samples on this server"));
      assert!(!markup.contains("id=\"stats-health\""));
      assert!(!markup.contains("data-panel-key="));
      let pending = traffic_dashboard(vec![bucket(3600, 7, 0, 0, 0)]);
      let markup = page("dark", Some(&pending), 15).into_string();
      assert!(markup.contains("No completed responses in this window."));
      assert!(!markup.contains("class=\"stats-mix-bar\""));
      assert!(chart(&markup, "latency").contains("data-stat=\"avg\">—</dd>"));
   }

   #[test]
   fn historical_answers_and_refusals_have_no_answered_latency_points() {
      let old = Bucket {
         answered_latency: LatencySummary::default(),
         ..bucket(3600, 2, 1, 1, 450)
      };
      for row in [old, refusal_only(3600, 90, 0), refusal_only(3600, 0, 500)] {
         let all = row.latency;
         let dashboard = traffic_dashboard(vec![row]);
         let markup = page("dark", Some(&dashboard), 15).into_string();
         assert!(markup.contains("<dt>Answered latency (mean)</dt><dd>—</dd>"));
         assert!(markup.contains("<td>—</td><td>"));
         assert!(!markup.contains("class=\"admin-chart-controls\" hidden"));
         let panel = chart(&markup, "answered_latency");
         assert!(panel.contains("No timed answers in this range."));
         assert!(panel.contains("class=\"admin-chart\" hidden"));
         assert!(!panel.contains("class=\"stats-dot\""));
         for stat in ["last", "avg", "peak"] {
            assert!(panel.contains(&format!("data-stat=\"{stat}\">—</dd>")));
         }

         // The inspector receives the legacy mean, a missing answered mean
         // and two independent denominators, even when there were successes.
         let (_, series) = markup.split_once("data-series=\"").unwrap();
         let rows: serde_json::Value =
            serde_json::from_str(series.split_once('"').unwrap().0).unwrap();
         assert_eq!(rows[0][10].as_f64(), all.avg_ms);
         assert!(rows[0][11].is_null());
         assert_eq!(rows[0][12], all.samples);
         assert_eq!(rows[0][13], 0);
      }
   }

   #[test]
   fn answered_trend_leaves_gaps_and_weights_real_zero_ms_samples() {
      let dashboard = traffic_dashboard(vec![
         bucket(3600, 1, 0, 1, 0),
         refusal_only(3660, 90, 0),
         bucket(3720, 3, 3, 0, 300),
         refusal_only(3780, 0, 500),
      ]);
      let markup = page("dark", Some(&dashboard), 15).into_string();
      assert!(markup.contains("<dt>Answered latency (mean)</dt><dd>225 ms</dd>"));
      assert!(markup.contains("<td>0 ms<small>n=1 · max 0 ms</small></td>"));
      let panel = chart(&markup, "answered_latency");
      assert_eq!(panel.matches("class=\"stats-dot\"").count(), 2);
      assert!(panel.contains("data-stat=\"last\">—</dd>"));
      assert!(panel.contains("data-stat=\"avg\">225 ms</dd>"));
      assert!(panel.contains("data-stat=\"peak\">300 ms</dd>"));
   }

   #[test]
   fn hourly_rollup_computes_true_hourly_averages_and_weighted_latency() {
      let first = bucket(0, 10, 3, 1, 100);
      // A rolling upgrade: only two of the twelve answers were timed separately.
      let second = Bucket {
         latency: LatencySummary::new(12, 2160, 301),
         answered_latency: LatencySummary::new(2, 501, 301),
         ..bucket(60, 20, 9, 3, 180)
      };
      let later = Bucket {
         answered_latency: LatencySummary::default(),
         ..bucket(7200, 6, 5, 1, 150)
      };
      let buckets = [&first, &second, &later];

      let hourly = samples(&buckets, true);
      assert_eq!(hourly.len(), 2);
      assert_eq!(hourly[0].minute, 0);
      let rows: serde_json::Value = serde_json::from_str(&series_json(&hourly)).unwrap();
      assert_eq!(rows[0][1], 15.0);
      assert_eq!(rows[0][2], 8.0);
      assert_eq!(rows[0][3], 2.0);
      assert_eq!(hourly[0].traffic.latency.avg_ms, Some(160.0));
      assert_eq!(
         hourly[0].traffic.answered_latency,
         LatencySummary::new(6, 901, 301)
      );
      assert_eq!(hourly[1].minute, 7200);
      assert_eq!(
         hourly[1].traffic.answered_latency,
         LatencySummary::default()
      );
      let summary = TrafficSummary::from_buckets(&buckets);
      assert_eq!(summary.answered(), 22);
      assert_eq!(summary.answered_latency, hourly[0].traffic.answered_latency);
      assert_eq!(summary.latency, LatencySummary::new(22, 3460, 301));
      // 36 requests in 3 recorded minutes, not the mean of 15 and 6.
      let rate = panel(&hourly, &PANELS[0], (0, 7200), true, true).into_string();
      assert!(rate.contains("data-stat=\"avg\">12</dd>"));
      assert_eq!(rate.matches("class=\"stats-dot\"").count(), 2);
   }

   #[test]
   fn dashboard_markup_is_csp_clean_and_renders_live_pools_and_gate() {
      let mut census = PoolCensus {
         total: 5440,
         search: 536,
         view: 4600,
         ct0_dead_pool: 204,
         rejected_pool: 100,
         credentials_rejected: 100,
         ct0_dead: 204,
         demoted_from_search: 12,
         ..PoolCensus::default()
      };
      census.operations.push(OperationPool {
         operation: "UserTweets".to_owned(),
         pool:      "view",
         accounts:  4904,
         free:      4100,
         busy:      80,
         held:      0,
         pacing:    0,
         resting:   0,
         spent:     10,
         out:       714,
      });

      let dashboard = Dashboard {
         minutes: WEEK_MINUTES,
         start_unix: 7260 - i64::from(WEEK_MINUTES) * 60,
         end_unix: 7260,
         pool: Some((536, 4904)),
         capacity: Some(1786.6),
         census,
         gate: sample_gate(),
         search_gate: sample_search_gate(),
         clearance: sample_clearance(),
         dropped_events: 0,
         origin_timings: vec![RouteTiming {
            route: "/{username}".into(),
            samples: 10,
            timeouts: 1,
            incomplete: 0,
            queue_ms: [0, 20, 50],
            handler_ms: [50, 200, 500],
            body_ms: [1, 2, 3],
            total_ms: [51, 222, 553],
         }],
         buckets: (0..=120)
            .map(|index| bucket(index * 60, 12, 10, 1, 240))
            .collect(),
         restrictions: Vec::new(),
         search_accounts: vec![SearchAccountRow {
            session_id:           1235,
            username:             "amy82si6".to_owned(),
            pool:                 "search".to_owned(),
            verified_search:      true,
            filters_cleared:      true,
            filters_failed:       false,
            suspended:            false,
            credentials_rejected: false,
            empty:                187,
            non_empty:            0,
            rate_limited:         1,
            empty_streak:         187,
            remaining:            Some(0),
            limit:                Some(187),
            last_empty_unix:      Some(7200),
            last_non_empty_unix:  None,
         }],
      };

      let markup = page("light", Some(&dashboard), WEEK_MINUTES).into_string();
      assert!(markup.contains("data-theme=\"light\""));
      assert!(markup.contains("/css/admin-stats.css?v=32"));
      assert!(markup.contains("/js/admin-stats.js?v=56"));
      assert!(markup.contains("/admin/stats/search-limits#search-429s"));
      assert!(markup.contains("<a href=\"/admin/stats/search-limits\">Search limits</a>"));
      assert!(markup.contains("<a href=\"/admin/stats/recent\">Recently imported</a>"));
      assert!(markup.contains("<a href=\"/admin/stats/ads\">Ads</a>"));
      assert!(markup.contains("id=\"search-gate-card\""));
      assert!(markup.contains("data-search-gate-mode=\"pass_only\""));
      assert!(markup.contains("data-search-gate-mode=\"off\""));
      assert!(markup.contains("id=\"pool-move-count\""));
      assert!(markup.contains("data-pool-move-to=\"search\""));
      // Account auto-buy has a page of its own, linked from the sidebar.
      assert!(markup.contains("<a href=\"/admin/stats/autobuy\">Account auto-buy</a>"));
      assert!(!markup.contains("stats-autobuy"));
      // So has Anti-DDoS: linked from the sidebar, and from its card here.
      assert!(markup.contains("<a href=\"/admin/stats/antiddos\">Anti-DDoS</a>"));
      assert!(markup.contains(
         "<a class=\"admin-btn\" href=\"/admin/stats/antiddos\">Anti-DDoS settings →</a>"
      ));
      assert!(!markup.contains("stats-antiddos"));
      assert!(markup.contains("Resurrect all dead CT0"));
      assert!(markup.contains("href=\"/admin/stats/out?op=UserTweets\""));
      assert!(!markup.contains("style=\""));
      assert!(!markup.contains("<script>"));
      assert!(markup.contains("Anti-DDoS &amp; timeline pressure"));
      assert!(markup.contains("UserTweets"));
      assert!(markup.contains("id=\"stats-search-empty-accounts\""));
      assert!(markup.contains("id=\"origin-timings\""));
      assert!(markup.contains("<td data-sort=\"20\">0 / <strong>20</strong> / 50</td>"));
      assert!(markup.contains("<td data-sort=\"222\">51 / <strong>222</strong> / 553</td>"));
      assert!(markup.contains("@amy82si6"));
      assert!(markup.contains("100.0%"));
      assert!(markup.contains("1 verified account ≥50% empty"));
      assert!(markup.contains("id=\"stats-pool\">536 / 4904</dd>"));
      assert!(markup.contains("id=\"stats-ct0-dead-pool\""));
      assert!(markup.contains("href=\"/admin/stats/out?pool=ct0_dead\""));
      assert!(markup.contains("id=\"stats-rejected-pool\""));
      assert!(markup.contains("href=\"/admin/stats/out?pool=rejected\""));
      assert!(markup.contains("data-series=\"[[0,"));
      assert!(markup.contains("data-window-start=\"-597600\""));
      assert!(markup.contains("data-window-end=\"7200\""));
      assert!(markup.contains("data-hourly=\"true\""));
      assert!(markup.contains("data-include-date=\"true\""));
      assert!(markup.contains("id=\"chart-mode-raw\""));
      assert!(markup.contains("id=\"chart-mode-smooth\""));
      assert!(markup.contains("id=\"chart-unpin\""));
      assert!(markup.contains("id=\"chart-reset-zoom\""));
      assert!(markup.contains("id=\"stats-inspector\""));
      assert!(markup.contains("id=\"chart-scrub\" type=\"range\""));
      assert!(markup.contains("id=\"stats-refresh-toggle\""));
      assert!(markup.contains("aria-sort=\"descending\">Samples</th>"));
      assert!(
         markup.find("id=\"stats-trends\"").unwrap() < markup.find("id=\"stats-pools\"").unwrap()
      );
      assert!(markup.contains("data-panel-key=\"incoming\""));
      assert!(markup.contains("data-panel-key=\"error_rate\""));
      assert!(markup.contains("data-panel-key=\"answered_latency\""));
      assert!(markup.contains("data-panel-key=\"latency\""));
      assert!(markup.contains("data-threshold=\"5\""));
      assert!(markup.contains("data-hover-val=\"\""));
      assert!(markup.contains("data-stat=\"last\""));
      assert!(markup.contains("data-stat=\"avg\""));
      assert!(markup.contains("data-stat=\"peak\""));
      assert!(markup.contains("data-axis=\"max\""));
      assert!(markup.contains("data-axis=\"mid\""));
      assert!(markup.contains("data-xaxis=\"start\""));
      assert!(markup.contains("data-xaxis=\"mid\""));
      assert!(markup.contains("data-xaxis=\"end\""));
      assert!(
         markup.contains("<svg class=\"admin-panel-svg\" viewBox=\"0 0 760 260\" role=\"img\"")
      );
      assert!(markup.contains("class=\"stats-dots\""));
      assert!(markup.contains("class=\"stats-brush\""));
      assert!(markup.contains("class=\"stats-crosshair\""));
      assert!(markup.contains("class=\"stats-hover-ring\""));
      assert!(markup.contains("class=\"stats-hover-dot\""));
      assert!(markup.contains("class=\"stats-hit-area\""));
      assert!(markup.contains("<tr data-minute=\"7200\">"));
      assert_eq!(
         markup
            .matches("scope=\"row\" class=\"admin-col-time\"")
            .count(),
         TABLE_LIMIT
      );
   }

   #[test]
   fn single_sample_anchors_to_window_end_and_empty_hides_chart_controls() {
      let single = traffic_dashboard(vec![bucket(3600, 10, 9, 1, 120)]);
      let markup = page("dark", Some(&single), 15).into_string();
      assert!(!markup.contains("style=\""));
      assert!(!markup.contains("<script>"));
      assert!(markup.contains("data-window-start=\"2760\""));
      assert!(markup.contains("data-window-end=\"3600\""));
      assert!(markup.contains("data-hourly=\"false\""));
      assert!(markup.contains("data-include-date=\"false\""));
      assert!(markup.contains("class=\"stats-dot\" cx=\"744.00\" cy=\"16.00\" r=\"4\""));

      let empty_markup = page("dark", None, 15).into_string();
      assert!(empty_markup.contains("class=\"admin-chart-controls\" hidden"));
      assert!(empty_markup.contains("id=\"stats-inspector\" class=\"admin-inspector\" hidden"));
      assert!(empty_markup.contains("data-series=\"[]\""));
      assert!(empty_markup.contains("Statistics are temporarily unavailable."));
      assert!(!empty_markup.contains("id=\"stats-health\""));
   }

   #[test]
   fn the_gate_card_shows_the_window_reading_beside_the_last_minute() {
      // The pool's dry minute: 99% of the last minute's pages fell back,
      // 24% of the quarter hour's, and the trigger is held against the 24.
      let mut gate = sample_gate();
      gate.pressure.flood_percent = 99;
      gate.pressure.share = 99;
      gate.pressure.sample = 15_065;
      gate.pressure.window_share = 24;
      let card = gate_card(&gate, 1_700_000_000).into_string();
      assert!(card.contains("Armed — Calm"));
      assert!(card.contains("<dt>Fallback share</dt><dd>99% (15065/m)</dd>"));
      assert!(card.contains("<dt>Flood reading</dt><dd>24% over 15m</dd>"));
      assert!(card.contains("<dt>Spike / hold</dt><dd>≥99% over 15m · 15m</dd>"));

      // After a start the window is still filling, and nothing is judged.
      gate.pressure.window_reports = 3;
      gate.pressure.window_ready = false;
      let filling = gate_card(&gate, 1_700_000_000).into_string();
      assert!(filling.contains("<dd>24% over 3/15m, not judged yet</dd>"));

      // It starts over when a verdict goes up.
      gate.pressure.window_reports = 0;
      gate.pressure.window_ready = true;
      let started_over = gate_card(&gate, 1_700_000_000).into_string();
      assert!(started_over.contains("<dt>Flood reading</dt><dd>No report yet</dd>"));
   }

   #[test]
   fn the_gate_card_says_which_switch_is_off() {
      let badge = |gate: &GateStatus| {
         let card = gate_card(gate, 1_700_000_000).into_string();
         let from = card.find("<span class=\"admin-badge").unwrap();
         let to = from + card[from..].find("</span>").unwrap();
         card[from..to].rsplit('>').next().unwrap().to_owned()
      };
      let mut gate = sample_gate();
      assert_eq!(badge(&gate), "Armed — Calm");

      // The automatic switch off: a streak is still counted, and it is not
      // what the card should be warning about.
      gate.automatic = false;
      gate.pressure.streak_minutes = 4;
      assert_eq!(badge(&gate), "Armed — Manual");

      // The whole gate off outranks everything, a pinned check included.
      gate.enabled = false;
      gate.armed = false;
      gate.everyone = true;
      assert_eq!(badge(&gate), "Off");
      let card = gate_card(&gate, 1_700_000_000).into_string();
      assert!(card.contains("Anti-DDoS is switched off"));

      // On, without the keys to show a check with.
      gate.enabled = true;
      assert_eq!(badge(&gate), "Unarmed");
   }

   #[test]
   fn a_check_that_went_up_by_itself_can_be_lifted_from_the_overview() {
      let lift = "<button id=\"gate-lift\" class=\"admin-btn admin-btn--primary\" type=\"button\"";
      let mut gate = sample_gate();
      // Calm: there is nothing to lift, only the way to the settings.
      let card = gate_card(&gate, 1_700_000_000).into_string();
      assert!(!card.contains("gate-lift"));
      assert!(card.contains("href=\"/admin/stats/antiddos\""));

      // Up for a flood.
      gate.checking_everyone = true;
      gate.pressure.flooding = true;
      gate.pressure.cause = Some(Cause::Spike);
      gate.pressure.until = Some(1_700_000_600);
      let card = gate_card(&gate, 1_700_000_000).into_string();
      assert!(card.contains("Active — Flood"));
      assert!(card.contains("Hold remaining: 10m."));
      assert!(card.contains(lift));

      // Pinned up by hand: that is a setting, changed on its own page.
      gate.everyone = true;
      let card = gate_card(&gate, 1_700_000_000).into_string();
      assert!(card.contains("Active — Everyone"));
      assert!(!card.contains("gate-lift"));
   }

   #[test]
   fn the_search_gate_card_renders_modes_warning_and_reset() {
      use crate::config::SearchGateMode;
      let paid = sample_search_gate();
      let html = search_gate_card(&paid, 0, 25, 20, 8).into_string();
      assert!(html.contains("Paid pass only"));
      assert!(html.contains("data-search-gate-mode=\"pass_only\""));
      assert!(html.contains("data-search-gate-mode=\"off\""));
      assert!(html.contains("<dt>Public / search-pass</dt><dd>0 / 25</dd>"));
      assert!(html.contains("<dt>View-clean / view-pass</dt><dd>20 / 8</dd>"));
      assert!(html.contains("data-pool-move-to=\"search\""));
      assert!(html.contains("data-pool-move-to=\"view-pass\""));
      assert!(html.contains("data-pool-move-to=\"view-clean\""));
      assert!(!html.contains("public search pool currently has 0 accounts"));
      assert!(!html.contains("id=\"search-gate-reset\""));
      assert!(!html.contains("Move all → search-pass"));

      let open = SearchGateStatus {
         mode:                      SearchGateMode::Off,
         configured_mode:           SearchGateMode::Off,
         file_mode:                 SearchGateMode::PassOnly,
         saved_at:                  Some(1_700_000_000),
         store_error:               None,
         keys:                      false,
         maintenance_public_search: true,
         maintenance_cache_only:    false,
         api_maintenance:           false,
         maintenance_api_accounts:  Default::default(),
      };
      let html = search_gate_card(&open, 0, 12, 0, 0).into_string();
      assert!(html.contains("Off — Open"));
      assert!(html.contains("public search pool currently has 0 accounts"));
      assert!(html.contains("id=\"search-gate-reset\""));
      assert!(html.contains("data-search-gate-mode=\"turnstile\" disabled"));

      let mixed = search_gate_card(&open, 8, 12, 5, 10).into_string();
      assert!(mixed.contains("<dt>Public / search-pass</dt><dd>8 / 12</dd>"));
      assert!(mixed.contains("Move all → search-pass"));

      let degraded = SearchGateStatus {
         maintenance_cache_only: true,
         ..open
      };
      let html = search_gate_card(&degraded, 0, 12, 0, 0).into_string();
      assert!(html.contains("#degraded-search\">On</a>"));
      assert!(!html.contains("public search pool currently has 0 accounts"));
   }
}
