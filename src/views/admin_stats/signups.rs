//! The Registered accounts page, `/admin/stats/signups`: how the accounts the
//! register tool made were created, and which of those ways X suspends. Also
//! the same of one account, on its own page.

use maud::{
   Markup,
   html,
};

use super::{
   frame,
   minute_label,
};
use crate::{
   routes::{
      SIGNUPS_PATH,
      SignupsQuery,
   },
   signups::{
      DIMENSIONS,
      FEW,
      Group,
      SignupRow,
      Standing,
      groups,
      overall,
      text,
   },
   utils::formatters::format_with_commas,
};

/// The accounts listed at once. The JSON has them all.
const LISTED: usize = 200;
/// What is compared without being unfolded.
const OPEN: [&str; 4] = ["provider", "isp", "onboarding", "phone"];

fn count(value: usize) -> String {
   format_with_commas(i64::try_from(value).unwrap_or(i64::MAX))
}

/// A length of time in its largest unit.
fn span(secs: i64) -> String {
   match secs {
      ..3_600 => format!("{} min", secs / 60),
      3_600..172_800 => format!("{:.1} h", secs as f64 / 3_600.0),
      _ => format!("{:.1} days", secs as f64 / 86_400.0),
   }
}

fn or_dash(value: Option<String>) -> String {
   value.unwrap_or_else(|| "—".to_owned())
}

/// The share of a group X has ended. A few accounts are given no colour: one
/// more or less would change it.
fn lost_badge(group: &Group) -> Markup {
   let Some(percent) = group.lost_percent() else {
      return html! { span class="admin-muted" { "Not tried yet" } };
   };
   let few = group.judged() < FEW;
   let class = if few {
      "admin-badge admin-badge--neutral"
   } else if percent >= 60.0 {
      "admin-badge admin-badge--bad"
   } else if percent >= 25.0 {
      "admin-badge admin-badge--warn"
   } else {
      "admin-badge admin-badge--ok"
   };
   html! {
      span class=(class) { (format!("{percent:.0}%")) " (" (group.lost) " of " (group.judged()) ")" }
      @if few { small class="autobuy-sub" { "too few to judge" } }
   }
}

fn standing_badge(row: &SignupRow) -> Markup {
   let (class, label) = match row.standing {
      Standing::Alive => ("admin-badge admin-badge--ok", "Alive"),
      Standing::Untried => ("admin-badge admin-badge--neutral", "No searches yet"),
      Standing::Lost => ("admin-badge admin-badge--bad", row.ended_as.unwrap_or("Suspended")),
   };
   html! { span class=(class) { (label) } }
}

pub(crate) fn signups(
   theme: &str,
   rows: &Result<Vec<SignupRow>, String>,
   query: &SignupsQuery,
) -> Markup {
   frame(theme, "Registered accounts", "signups", None, html! {
      header class="admin-page-header" {
         div class="admin-page-header-row" {
            div {
               p class="admin-eyebrow" { "Operations / registered accounts" }
               h1 { "Registered accounts" }
               p {
                  "How each account was created, and what X did with it. Compare the suspended share \
                   by proxy provider, ISP, phone and the rest to see what to stop using."
               }
            }
            div class="admin-action-buttons" {
               a class="admin-btn admin-btn--primary" href="/admin/import" { "Import accounts" }
               a class="admin-btn" href=(query.to_uri(&format!("{SIGNUPS_PATH}/data"))) { "JSON" }
            }
         }
      }
      div class="admin-stats-content" {
         @match rows {
            Err(error) => {
               p class="admin-notice admin-notice--error" role="status" {
                  "Could not read the registered accounts from PostgreSQL (" (error) ")."
               }
            }
            Ok(rows) if rows.is_empty() => {
               p class="admin-empty" {
                  @if query.filter.is_some() {
                     "No registered account matches. " a href=(SIGNUPS_PATH) { "Show all" }
                  } @else {
                     "No registered accounts yet. Paste lines of the register tool's sessions.jsonl \
                      on the import page."
                  }
               }
            }
            Ok(rows) => {
               @if let Some((dimension, value)) = query.filter_label() {
                  div class="admin-notice admin-notice--warn admin-batch-banner" {
                     div { strong { (dimension) ": " (value) } }
                     div class="admin-action-buttons" {
                        @if query.filter.as_ref().is_some_and(|(k, _)| *k == "seed") {
                           @let restr_uri = format!(
                              "/admin/stats/restrictions?seed={}",
                              form_urlencoded::byte_serialize(value.as_bytes()).collect::<String>()
                           );
                           a class="admin-btn admin-btn--sm" href=(restr_uri) { "Restrictions log →" }
                        }
                        a class="admin-btn admin-btn--sm" href=(SIGNUPS_PATH) { "Show all" }
                     }
                  }
               }
               (totals(&overall(rows)))
               p class="admin-hint" {
                  "Suspended counts any account X suspended, banned from search or signed out. The \
                   share leaves out accounts with no searches yet. Under " (FEW) " accounts, a \
                   share is mostly luck. These outcomes are kept for good, past the 30 days of the \
                   restriction log."
               }
               @for dimension in DIMENSIONS {
                  (comparison(dimension.key, dimension.label, &groups(rows, dimension.key)))
               }
               (accounts(rows))
            }
         }
      }
   })
}

fn totals(all: &Group) -> Markup {
   let metric = |title: &str, value: String, note: String| {
      html! {
         div class="admin-kpi admin-stats-metric" {
            dt { (title) }
            dd { (value) }
            dd class="admin-stats-note" { (note) }
         }
      }
   };
   html! {
      dl class="admin-kpi-grid admin-stats-metrics" {
         (metric(
            "Registered accounts",
            count(all.total),
            format!("{} alive · {} with no searches yet", count(all.alive), count(all.untried)),
         ))
         (metric(
            "Suspended",
            or_dash(all.lost_percent().map(|percent| format!("{percent:.0}%"))),
            format!("{} of {} that have searched or were suspended", count(all.lost), count(all.judged())),
         ))
         (metric(
            "Searches before suspension",
            or_dash(all.median_searches_lost.map(format_with_commas)),
            "median, with results".to_owned(),
         ))
         (metric(
            "Time to suspension",
            or_dash(all.median_life_secs.map(span)),
            "median, from creation".to_owned(),
         ))
      }
   }
}

fn comparison(key: &str, label: &str, groups: &[Group]) -> Markup {
   html! {
      details class="admin-details" open[OPEN.contains(&key)] {
         summary { (label) " (" (groups.len()) ")" }
         div class="admin-table-wrap admin-stats-table-scroll" role="region"
            aria-label=(format!("Suspensions by {}", label.to_lowercase())) tabindex="0"
         {
            table class="admin-table" {
               thead {
                  tr {
                     th scope="col" { (label) }
                     th scope="col" { "Suspended" }
                     th scope="col" { "Accounts" }
                     th scope="col" { "Alive" }
                     th scope="col" { "No searches yet" }
                     th scope="col" { "Searches" }
                     th scope="col" { "Median searches before suspension" }
                     th scope="col" { "Median time to suspension" }
                  }
               }
               tbody {
                  @for group in groups {
                     tr {
                        th scope="row" {
                           a href=(SignupsQuery::only(key, &group.value).to_uri(SIGNUPS_PATH)) {
                              (group.value)
                           }
                        }
                        td class="admin-nowrap" { (lost_badge(group)) }
                        td { (count(group.total)) }
                        td { (count(group.alive)) }
                        td { (count(group.untried)) }
                        td { (format_with_commas(group.searches)) }
                        td { (or_dash(group.median_searches_lost.map(format_with_commas))) }
                        td class="admin-nowrap" { (or_dash(group.median_life_secs.map(span))) }
                     }
                  }
               }
            }
         }
      }
   }
}

fn accounts(rows: &[SignupRow]) -> Markup {
   html! {
      section class="admin-stats-panel" aria-labelledby="signup-accounts-title" {
         h2 id="signup-accounts-title" { "Accounts, newest first" }
         @if rows.len() > LISTED {
            p class="admin-hint" {
               "The newest " (LISTED) " of " (count(rows.len())) ". The JSON has them all."
            }
         }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th scope="col" { "Account" }
                     th scope="col" { "Outcome" }
                     th scope="col" { "Proxy" }
                     th scope="col" { "Phone" }
                     th scope="col" { "Signed up with" }
                     th scope="col" { "Searches" }
                  }
               }
               tbody {
                  @for row in rows.iter().take(LISTED) { (account(row)) }
               }
            }
         }
      }
   }
}

fn account(row: &SignupRow) -> Markup {
   html! {
      tr {
         th scope="row" class="admin-nowrap" {
            a href=(format!("/admin/stats/sessions/{}", row.id)) { "@" (row.username) }
            small class="autobuy-sub" {
               "#" (row.id)
               @if let Some(pool) = row.pool.as_deref() { " · " (pool) }
            }
            @if let Some(created) = row.created_at {
               small class="autobuy-sub" { "Created " (minute_label(created)) }
            }
         }
         td {
            (standing_badge(row))
            @if let Some(lived) = row.lived_secs() {
               small class="autobuy-sub" { "after " (span(lived)) }
            }
            @if let Some(evidence) = row.evidence.as_deref() {
               small class="autobuy-sub" { (evidence) }
            }
         }
         td {
            strong { (row.fact("provider")) }
            @if let Some(isp) = row.facts.get("isp") { small class="autobuy-sub" { (isp) } }
            @if let Some(address) = text(&row.signup, "/proxy/ip") {
               small class="autobuy-sub" { (address) }
            }
         }
         td {
            (row.fact("phone"))
            @if let Some(release) = row.facts.get("android") {
               small class="autobuy-sub" { (release) }
            }
         }
         td {
            (row.fact("contact"))
            small class="autobuy-sub" { "keybox: " (row.fact("keybox")) }
         }
         td class="admin-nowrap" {
            (format_with_commas(row.searches)) " with results"
            small class="autobuy-sub" {
               (format_with_commas(row.empty)) " empty · "
               (format_with_commas(row.rate_limited)) " rate limited"
            }
         }
      }
   }
}

/// One line of what is known of a signup: what it is, and what it was.
fn fact(label: &str, value: Option<Markup>) -> Markup {
   html! {
      @if let Some(value) = value {
         div { dt { (label) } dd { (value) } }
      }
   }
}

/// What is known of one account's signup, on the account's own page.
pub(super) fn how_it_was_created(row: &SignupRow) -> Markup {
   // What it can be compared by links to the accounts that share it.
   let shared = |key: &str| {
      row.facts.get(key).map(|value| {
         html! { a href=(SignupsQuery::only(key, value).to_uri(SIGNUPS_PATH)) { (value) } }
      })
   };
   let plain = |pointer: &str| text(&row.signup, pointer).map(|value| html! { (value) });
   let id = |pointer: &str| text(&row.signup, pointer).map(|value| html! { code { (value) } });
   let gateway = text(&row.signup, "/proxy/host").map(|host| {
      let protocol = row.facts.get("protocol").map(|name| format!("{name}://"));
      let port = text(&row.signup, "/proxy/port").map(|port| format!(":{port}"));
      html! { (protocol.unwrap_or_default()) (host) (port.unwrap_or_default()) }
   });
   let address = text(&row.signup, "/proxy/ip").map(|address| {
      html! {
         (address)
         @if let Some(country) = row.facts.get("country") { " (" (country) ")" }
      }
   });
   html! {
      section class="admin-stats-panel" {
         div class="signup-facts-head" {
            h2 { "How this account was created" }
            (standing_badge(row))
         }
         div class="signup-facts" {
            div {
               h3 { "Signup" }
               dl {
                  (fact("Created", row.created_at.map(minute_label)))
                  (fact(row.ended_as.unwrap_or("Suspended"), row.ended_at.map(|ended| html! {
                     (minute_label(ended))
                     @if let Some(lived) = row.lived_secs() { ", after " (span(lived)) }
                  })))
                  (fact("Searches", Some(html! { (format_with_commas(row.searches)) " with results" })))
                  (fact("Email or phone", plain("/contact/value")))
                  (fact("Keybox", shared("keybox")))
                  (fact("Onboarding", shared("onboarding")))
                  (fact("Timelines", (!row.timelines.is_empty()).then(|| html! {
                     (row.timelines.join(", "))
                  })))
                  (fact("First search", plain("/onboarding/first_search")))
                  (fact("Stopped at", plain("/onboarding/error")))
               }
            }
            div {
               h3 { "Proxy" }
               dl {
                  (fact("Provider", shared("provider")))
                  (fact("ISP", shared("isp")))
                  (fact("Exit IP", address))
                  (fact("Gateway", gateway))
                  (fact("Session", id("/proxy/session")))
                  @if !row.facts.contains_key("provider") {
                     (fact("Proxy", Some(html! { "Not recorded" })))
                  }
               }
            }
            div {
               h3 { "Phone" }
               dl {
                  (fact("Model", shared("phone")))
                  (fact("Android", shared("android")))
                  (fact("App", shared("app")))
                  (fact("Device ID", id("/device/deviceId")))
                  (fact("Client UUID", id("/device/clientUuid")))
                  (fact("Trusted ID", id("/device/trustedDeviceId")))
                  (fact("Seed", shared("seed")))
               }
            }
         }
         details class="admin-details" {
            summary { "Full signup record" }
            pre class="admin-pre" {
               code { (serde_json::to_string_pretty(&row.signup).unwrap_or_default()) }
            }
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::signups::tests::row;

   #[test]
   fn the_page_compares_what_was_lost_and_says_when_it_is_too_few() {
      let mut rows: Vec<SignupRow> = (1..=12).map(|id| row(id, "soax", 11, id <= 9)).collect();
      rows.push(row(13, "evomi", 4, true));
      let all = Ok(rows.clone());
      let page = signups("dark", &all, &SignupsQuery::default()).into_string();
      assert!(page.contains("data-page=\"signups\""));
      assert!(!page.contains("style=\"") && !page.contains("<script>"));
      assert!(page.contains("admin-badge--bad\">75% (9 of 12)"), "{page}");
      assert!(page.contains("admin-badge--neutral\">100% (1 of 1)"), "{page}");
      assert!(page.contains("too few to judge"));
      assert!(page.contains("/admin/stats/signups?by=provider&amp;is=soax"));
      assert!(page.contains("AT&amp;T Enterprises, LLC (AS7018)"));
      assert!(page.contains("@made_13"));

      let one = how_it_was_created(&rows[0]).into_string();
      for shown in ["203.0.113.10", "0a1b2c3d4e5f", "Google Pixel 10 Pro XL", "Full signup record",
         "Someone@Outlook.com", "socks5://198.51.100.7:1002", "203.0.113.10 (US)"] {
         assert!(one.contains(shown), "{shown}");
      }

      let none = signups("dark", &Ok(Vec::new()), &SignupsQuery::default()).into_string();
      assert!(none.contains("No registered accounts yet"));
      let failed = signups("dark", &Err("gone".into()), &SignupsQuery::default()).into_string();
      assert!(failed.contains("(gone)"));
   }

   #[test]
   fn a_time_is_told_in_its_largest_unit() {
      assert_eq!(span(59 * 60), "59 min");
      assert_eq!(span(5_400), "1.5 h");
      assert_eq!(span(3 * 86_400), "3.0 days");
   }
}
