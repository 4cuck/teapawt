//! The newest search 429s, filtered separately from the aggregate counters.

use maud::{
   Markup,
   html,
};

use super::{
   LIMITS_PATH,
   LimitDirectory,
   count,
   timestamp,
};
use crate::{
   error::Throttle,
   passes::limits::{
      Channel,
      Panel,
      RECENT_429S,
      Search429,
      Trigger,
   },
};

const ROWS: usize = 25;
const TRIGGERS: [(&str, &str); 6] = [
   ("quota", "Any search quota"),
   ("minute", "Minute only"),
   ("hour", "Hour only"),
   ("both", "Minute + hour"),
   ("shared", "Shared IP extended wait"),
   ("other", "Other 429s"),
];

#[derive(Default)]
pub struct EventFilter {
   channel:  Option<Channel>,
   trigger:  Option<&'static str>,
   pass:     Option<i64>,
   show_all: bool,
}

impl EventFilter {
   pub fn new(
      interface: Option<&str>,
      trigger: Option<&str>,
      pass: Option<&str>,
      show_all: bool,
   ) -> Self {
      Self {
         channel: Channel::ALL
            .into_iter()
            .find(|c| Some(c.code()) == interface),
         trigger: TRIGGERS
            .into_iter()
            .find(|(code, _)| Some(*code) == trigger)
            .map(|(code, _)| code),
         pass: pass
            .and_then(|s| s.trim().trim_start_matches('#').parse().ok())
            .filter(|&id| id > 0),
         show_all,
      }
   }

   pub(super) fn append(&self, params: &mut form_urlencoded::Serializer<'_, String>) {
      if let Some(channel) = self.channel {
         params.append_pair("interface", channel.code());
      }
      if let Some(trigger) = self.trigger {
         params.append_pair("trigger", trigger);
      }
      if let Some(id) = self.pass {
         params.append_pair("pass", &id.to_string());
      }
      if self.show_all {
         params.append_pair("all_events", "true");
      }
   }

   fn matches(&self, event: &Search429) -> bool {
      if self
         .channel
         .is_some_and(|ch| ch != event.endpoint.channel())
      {
         return false;
      }
      match event.trigger {
         Trigger::Quota { account, limit, .. } => {
            (self.pass.is_none() || self.pass == account)
               && match self.trigger {
                  None | Some("quota") => true,
                  Some("shared") => limit.network,
                  Some(code) => limit.cause.code() == code,
               }
         },
         Trigger::Other { .. } => {
            self.pass.is_none() && matches!(self.trigger, None | Some("other"))
         },
      }
   }
}

fn usage(scope: &str, used: usize, cap: usize, wait: u64) -> Markup {
   html! {
      div class=[(wait > 0).then_some("limit-blocks")] {
         (scope) " " (count(used as u64)) " / " (count(cap as u64))
         @if wait > 0 { " · " (wait) "s wait" }
      }
   }
}

fn other_explanation(cause: Throttle) -> &'static str {
   match cause {
      Throttle::Upstream => "The server had no upstream search capacity available.",
      Throttle::UpstreamIp => {
         "The upstream service throttled the server’s IP, not the visitor’s IP."
      },
      Throttle::UncachedBudget => "The caller reached the separate budget for uncached fetches.",
      Throttle::Challenge => "The anti-DDoS gate requested verification before the search.",
      Throttle::Socket => "The socket had too many requests in progress. No search slot was spent.",
      Throttle::Other => "No more specific cause was reported by the server.",
   }
}

fn row(event: &Search429, minutes: u32) -> Markup {
   let channel = event.endpoint.channel();
   html! {
      tr {
         th scope="row" { (timestamp(event.at)) }
         td { strong { (channel.label()) } small { (event.endpoint.path()) } }
         @match event.trigger {
            Trigger::Quota { account, tier, limit } => {
               td {
                  span class="admin-badge admin-badge--warn" { (limit.cause.label()) }
                  small {
                     @if account.is_none() { "Public IP" }
                     @else if !limit.own.blocked() { "Shared IP only" }
                     @else if limit.shared_full() { "Pass + shared IP" }
                     @else { "Pass only" }
                  }
                  @if limit.network { small { "Shared IP extended wait" } }
               }
               td {
                  @if let Some(id) = account {
                     a href={ (LIMITS_PATH) "?q=%23" (id) "&minutes=" (minutes) "#account-limits" } { "Pass #" (id) }
                     small { (tier.label()) }
                  } @else {
                     (tier.label())
                  }
               }
               @let scope = if account.is_some() { "Pass" } else { "IP" };
               td {
                  (usage(scope, limit.own.used.minute, limit.rates.minute, limit.own.minute_wait))
                  @if let Some(shared) = limit.shared {
                     (usage("Shared", shared.used.minute, limit.rates.minute, shared.minute_wait))
                  }
               }
               td {
                  (usage(scope, limit.own.used.hour, limit.rates.hour, limit.own.hour_wait))
                  @if let Some(shared) = limit.shared {
                     (usage("Shared", shared.used.hour, limit.rates.hour, shared.hour_wait))
                  }
               }
               td { strong { (limit.retry_after) "s" } }
            },
            Trigger::Other { cause, retry_after } => {
               td { span class="admin-badge admin-badge--neutral" { (cause.label()) } }
               td class="limit-other" colspan="3" { (other_explanation(cause)) }
               td { @if let Some(seconds) = retry_after { (seconds) "s" } @else { "—" } }
            },
         }
      }
   }
}

pub(super) fn recent(panel: &Panel, directory: &LimitDirectory) -> Markup {
   let filter = &directory.events;
   let matching: Vec<_> = panel
      .events
      .iter()
      .filter(|event| filter.matches(event))
      .collect();
   let visible = if filter.show_all {
      matching.len()
   } else {
      matching.len().min(ROWS)
   };
   let total_other: u64 = panel.traffic.other.iter().sum();
   html! {
      section id="search-429s" class="admin-stats-panel" aria-labelledby="search-429s-title" {
         div class="admin-gate-header" {
            h2 id="search-429s-title" { "Recent search 429s" }
            a class="admin-btn" href=(directory.url(panel.minutes, directory.page, "search-429s")) { "Refresh 429s" }
         }
         p {
            "Quota rows show searches used / limit at refusal. A wait marks a full rolling window. "
            "Retry-After is the longest wait at that time, not a live countdown."
         }
         @if total_other > 0 {
            div class="admin-badge-row" {
               strong { "Other 429s in this period: " (count(total_other)) }
               @for cause in Throttle::ALL {
                  @let n = panel.traffic.other[cause as usize];
                  @if n > 0 {
                     span class="admin-badge admin-badge--neutral" { (cause.label()) ": " (count(n)) }
                  }
               }
            }
         }
         form class="admin-filters" method="get" action={ (LIMITS_PATH) "#search-429s" } {
            input type="hidden" name="minutes" value=(panel.minutes);
            label {
               "Interface"
               select name="interface" {
                  option value="" { "All interfaces" }
                  @for channel in Channel::ALL {
                     option value=(channel.code()) selected[filter.channel == Some(channel)] { (channel.label()) }
                  }
               }
            }
            label {
               "Trigger"
               select name="trigger" {
                  option value="" { "All triggers" }
                  @for (code, label) in TRIGGERS {
                     option value=(code) selected[filter.trigger == Some(code)] { (label) }
                  }
               }
            }
            label {
               "Pass ID · quota only"
               input type="number" name="pass" min="1" placeholder="All passes & public" value=[filter.pass];
            }
            label {
               "Results"
               select name="all_events" {
                  option value="false" selected[!filter.show_all] { "Newest " (ROWS) }
                  option value="true" selected[filter.show_all] { "All retained matches" }
               }
            }
            div class="admin-filters-actions" {
               button type="submit" class="admin-btn admin-btn--primary" { "Filter 429s" }
               a class="admin-btn" href={ (LIMITS_PATH) "?minutes=" (panel.minutes) "#search-429s" } { "Clear" }
            }
         }
         @if matching.is_empty() {
            p class="admin-empty" { "No matching 429s in the recent log." }
         } @else {
            div class="admin-table-wrap limit-event-log" tabindex="0" role="region" aria-label="Recent search 429s" {
               table class="admin-table limit-events" {
                  thead {
                     tr {
                        @for title in ["Time", "Interface / route", "Trigger", "Account / plan", "Last minute", "Last hour", "Retry-After"] {
                           th scope="col" { (title) }
                        }
                     }
                  }
                  tbody {
                     @for event in matching.iter().take(visible) {
                        (row(event, panel.minutes))
                     }
                  }
               }
            }
         }
         p class="admin-hint" {
            "Showing " (visible) " of " (matching.len()) " recent matches · "
            @if panel.minutes == 0 { "Since restart, up to one hour" }
            @else if panel.minutes == 1 { "Last minute" }
            @else { "Last " (panel.minutes) " minutes" }
            ". Keeps the newest " (RECENT_429S) " events for up to one hour in memory. "
            "No search terms, keys or IP addresses are logged here. Filters affect this table only."
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::{
      passes::{
         PassStore,
         limits::Endpoint,
         scope_presented,
      },
      search_gate::SearchSource,
   };

   #[test]
   fn all_retained_matches_remain_filterable_after_a_refresh() {
      let store = PassStore::for_tests(None, &[], &[], &[]);
      for _ in 0..=ROWS {
         store.record_other_429(Endpoint::Search, Throttle::Challenge, Some(60));
      }
      store.record_other_429(Endpoint::Api, Throttle::Upstream, Some(60));
      let panel = store.limits_panel(60);
      let mut directory = LimitDirectory {
         events: EventFilter::new(Some("browser"), Some("other"), None, false),
         filter: String::new(),
         page:   1,
         now:    time::OffsetDateTime::now_utc(),
         more:   false,
         rows:   None,
      };
      let html = recent(&panel, &directory).into_string();
      assert_eq!(html.matches("<small>/search</small>").count(), ROWS);
      directory.events.show_all = true;
      let html = recent(&panel, &directory).into_string();
      assert_eq!(html.matches("<small>/search</small>").count(), ROWS + 1);
      assert!(!html.contains("<small>/api/search</small>"));
      assert!(html.contains("interface=browser&amp;trigger=other&amp;all_events=true#search-429s"));
   }

   #[tokio::test]
   async fn a_paid_socket_refusal_is_filterable_by_account_window_and_transport() {
      let store = PassStore::for_tests(None, &[42], &[], &[]);
      scope_presented(42, async {
         for _ in 0..30 {
            store
               .take_search(None, Endpoint::Api, SearchSource::Live)
               .unwrap();
         }
         store
            .take_search(None, Endpoint::WebSocket, SearchSource::Live)
            .unwrap_err();
      })
      .await;
      store.record_other_429(Endpoint::Hashtag, Throttle::Upstream, Some(60));
      let panel = store.limits_panel(15);
      let filter = EventFilter::new(Some("websocket"), Some("minute"), Some("42"), false);
      assert!(!filter.matches(&panel.events[0]));
      let event = &panel.events[1];
      assert!(filter.matches(event));
      assert!(!EventFilter::new(None, Some("hour"), None, false).matches(event));
      assert!(!EventFilter::new(Some("api"), None, None, false).matches(event));
      assert!(!EventFilter::new(None, None, Some("43"), false).matches(event));
      let html = row(event, 15).into_string();
      for label in [
         "WebSocket",
         "/api/ws · search",
         "Pass #42",
         "Minute only",
         "Pass 30 / 30",
         "Pass 30 / 120",
         "q=%2342",
         "UTC",
      ] {
         assert!(html.contains(label), "{label}");
      }
      let other = row(&panel.events[0], 15).into_string();
      assert!(other.contains("Upstream search capacity"));
      assert!(other.contains("/hashtag/{tag}"));
      assert!(!other.contains("Pass #"));
   }
}
