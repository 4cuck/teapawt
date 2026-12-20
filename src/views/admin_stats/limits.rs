//! Per-customer search limits, separate from access and upstream pacing.

mod events;

pub use events::EventFilter;
use maud::{
   Markup,
   html,
};
use time::OffsetDateTime;

use super::{
   MAINTENANCE_PATH,
   frame,
   timestamp,
};
use crate::{
   config::SearchGateMode,
   donations::{
      dollars_string,
      format_usd,
   },
   passes::{
      BOOST_DAYS,
      PassCustomer,
      date,
      limits::{
         Activity,
         Allowances,
         Channel,
         Group,
         MAX_BUYERS,
         MAX_CUSTOM_HOUR,
         MAX_CUSTOM_MINUTE,
         MAX_HOUR,
         MAX_MINUTE,
         MAX_PACKS,
         Market,
         Panel,
         Rates,
         Tier,
         Trigger,
      },
   },
   search_gate::{
      SearchGateStatus,
      SearchSource,
   },
   utils::formatters::format_with_commas,
};

pub const LIMITS_PATH: &str = "/admin/stats/search-limits";
pub const ACCOUNT_LIMITS_PATH: &str = "/admin/stats/search-limits/account";
const PUBLIC_MAX: Rates = Rates {
   minute: MAX_CUSTOM_MINUTE,
   hour:   MAX_CUSTOM_HOUR,
};
const PLAN_MAX: Rates = Rates {
   minute: MAX_MINUTE,
   hour:   MAX_HOUR,
};

pub struct LimitDirectory {
   pub events: EventFilter,
   pub filter: String,
   pub page:   u32,
   pub now:    OffsetDateTime,
   pub more:   bool,
   pub rows:   Option<Vec<(PassCustomer, Allowances)>>,
}

impl LimitDirectory {
   fn url(&self, minutes: u32, page: u32, section: &str) -> String {
      let mut params = form_urlencoded::Serializer::new(String::new());
      params.append_pair("minutes", &minutes.to_string());
      if !self.filter.is_empty() {
         params.append_pair("q", &self.filter);
      }
      if page > 1 {
         params.append_pair("page", &page.to_string());
      }
      self.events.append(&mut params);
      format!("{LIMITS_PATH}?{}#{section}", params.finish())
   }
}

fn rate_fields(label: &str, prefix: &str, rates: Rates, max: Rates) -> Markup {
   html! {
      div class="limit-fields" {
         label {
            (label) " per minute"
            input type="number" name={ (prefix) "minute" } min="1" max=(max.minute) required value=(rates.minute);
         }
         label {
            (label) " per hour"
            input type="number" name={ (prefix) "hour" } min="1" max=(max.hour) required value=(rates.hour);
         }
      }
   }
}

pub fn search_limits(
   theme: &str,
   panel: &Panel,
   directory: &LimitDirectory,
   pass_cents: i64,
   gate: &SearchGateStatus,
   notice: Option<Result<&str, &str>>,
) -> Markup {
   let market = panel.market;
   let settings = market.settings;
   let extra = settings.increment();
   let max = settings.rates(settings.max_packs);
   let pass_price = format_usd(pass_cents);
   let public = gate.public_search_enabled();
   let cheaper_pass = Group::ALL.into_iter().any(|group| {
      let base = settings.rates(0).get(group);
      let added = extra.get(group);
      i128::from(settings.boost_price_cents) * base.minute as i128
         > i128::from(pass_cents) * added.minute as i128
         || i128::from(settings.boost_price_cents) * base.hour as i128
            > i128::from(pass_cents) * added.hour as i128
   });
   frame(theme, "Search limits", "limits", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / search access" }
         div class="admin-page-header-row" {
            h1 { "Search limits" }
            a class="admin-btn" href=(MAINTENANCE_PATH) { "Search maintenance →" }
         }
         p {
            "Limits apply in every mode. Browser searches have their own allowance. HTTP API, WebSocket, RSS and agent searches share the API allowance."
         }
         nav class="admin-action-buttons" aria-label="Search limits sections" {
            a class="admin-btn" href="#limit-activity" { "Search activity" }
            a class="admin-btn" href="#search-429s" { "Recent 429s" }
            a class="admin-btn" href="#account-limits" { "Find a customer" }
            a class="admin-btn" href="#public-limits" { "Public search" }
            a class="admin-btn" href="#paid-limits" { "Passes & pricing" }
         }
      }
      @if directory.filter.is_empty() {
         (alert(notice))
      }
      (activity(panel, directory))
      (events::recent(panel, directory))
      section class="admin-stats-panel" id="account-limits" aria-labelledby="account-heading" {
         div class="admin-gate-header" {
            h2 id="account-heading" { "Account overrides" }
            span class="admin-badge admin-badge--neutral" { (panel.overrides.len()) " saved" }
         }
         @if !directory.filter.is_empty() {
            (alert(notice))
         }
         p {
            "Overrides replace plan and shared network limits across all devices and keys. "
            "They never extend a pass, bypass maintenance or remove upstream restrictions."
         }
         (customers(panel, directory))
      }
      form class="admin-stats-panel" id="plan-limits" action=(LIMITS_PATH) method="post" {
         div class="admin-gate-header" id="public-limits" {
            h2 { "Public search limits" }
            div class="admin-badge-row" {
               span class="admin-badge admin-badge--neutral" { "Gate: " (gate.mode.label()) }
               @if !public {
                  span class="admin-badge admin-badge--neutral" { "Public search blocked" }
               } @else if gate.maintenance_cache_only {
                  span class="admin-badge admin-badge--warn" { "Degraded limits active" }
               } @else {
                  span class="admin-badge admin-badge--ok" { "Live limits active" }
               }
            }
         }
         p {
            "Each IP address (IPv6 /64) gets its own allowance. These numbers are not a site-wide cap. "
            "Live and degraded searches keep separate counts. Public API limits are for RSS and agent searches when allowed. JSON and WebSocket still require a pass."
         }
         div class="limit-plans" {
            fieldset {
               legend { "Public · live" }
               p class="admin-hint" { "Free searches when degraded search is off. At either browser limit, visitors see the free retry time and a Search Pass offer." }
               (rate_fields("Browser", "public_", settings.public, PUBLIC_MAX))
               (rate_fields("RSS / agents", "public_api_", settings.public_api, PUBLIC_MAX))
            }
            fieldset {
               legend { "Public · degraded" }
               p class="admin-hint" { "Free searches when degraded search is on. Cached pages and limited community results count here." }
               (rate_fields("Browser", "degraded_", settings.public_degraded, PUBLIC_MAX))
               (rate_fields("RSS / agents", "degraded_api_", settings.public_degraded_api, PUBLIC_MAX))
            }
         }
         div class="admin-action-buttons" {
            button type="submit" class="admin-btn admin-btn--primary" name="action" value="save" { "Save all limits & pricing" }
            a class="admin-btn" href={ (MAINTENANCE_PATH) "#degraded-search" } { "Configure degraded search →" }
         }
         div class="admin-gate-header" id="paid-limits" {
            h2 { "Search Pass limits & pricing" }
            span class="admin-badge admin-badge--ok" { "Always on" }
         }
         dl class="admin-gate-facts" {
            div { dt { "Active Boost customers" } dd { (market.buyers) } }
            div { dt { "Current price / pack" } dd { (format_usd(market.unit_cents())) } }
            @for group in Group::ALL {
               @let add = extra.get(group);
               @let cap = max.get(group);
               div { dt { (group.label()) " · per pack" } dd { "+" (add.minute) "/min · +" (add.hour) "/hour" } }
               div { dt { (group.label()) " · max" } dd { (cap.minute) "/min · " (cap.hour) "/hour" } }
            }
         }
         div class="limit-plans" {
            fieldset {
               legend { "Standard" }
               p class="admin-hint" { (pass_price) " monthly Search Pass accounts without packs or overrides." }
               (rate_fields("Browser", "browser_", settings.browser_standard, PLAN_MAX))
               (rate_fields("API", "", settings.standard, PLAN_MAX))
               div class="limit-fields" {
                  label {
                     "Passes on the same IP"
                     select name="share_pass_ip" {
                        option value="true" selected[settings.share_pass_ip] { "Share a network limit" }
                        option value="false" selected[!settings.share_pass_ip] { "Limit each pass separately" }
                     }
                  }
               }
               p class="admin-hint" {
                  "Each allowance follows the pass across all devices, keys and whitelisted IPs. With sharing on, each is also checked across ordinary passes on one IP (IPv6 /64). This prevents stacking but can affect shared networks."
               }
               p class="admin-hint" {
                  "Individual account overrides are exempt from network sharing."
               }
            }
            fieldset {
               legend { "Search Boost · totals with one pack" }
               p class="admin-hint" { "Each pack adds the difference from Standard for " (BOOST_DAYS) " active pass days." }
               (rate_fields("Browser", "browser_boost_", settings.browser_boost, PLAN_MAX))
               (rate_fields("API", "boost_", settings.boost, PLAN_MAX))
               div class="limit-fields" {
                  label {
                     "Price ceiling (USD / pack)"
                     input type="number" name="boost_price" value=(dollars_string(settings.boost_price_cents))
                        min="1" max="10000" step="0.01" required;
                  }
                  label {
                     "Buyers for full price"
                     input type="number" name="full_price_at" value=(settings.full_price_at)
                        min="0" max=(MAX_BUYERS) required;
                  }
                  label {
                     "Max packs per pass"
                     input type="number" name="max_packs" value=(settings.max_packs)
                        min="1" max=(MAX_PACKS) required;
                  }
                  label {
                     "New purchases"
                     select name="sell_boost" {
                        option value="true" selected[settings.sell_boost] { "Allow" }
                        option value="false" selected[!settings.sell_boost] { "Pause" }
                     }
                  }
               }
               p class="admin-hint" {
                  @if settings.full_price_at == 0 {
                     "Fixed price. Set a buyer count above zero to enable demand pricing."
                  } @else {
                     "Starts at " (format_usd(Market { buyers: 0, ..market }.unit_cents()))
                     " (" (Market::INTRO_PERCENT) "%, $1 minimum) and rises evenly to " (format_usd(settings.boost_price_cents))
                     " at " (settings.full_price_at) " active Boost customers. Each buyer counts once, regardless of packs. Set 0 for a fixed price."
                  }
               }
            }
         }
         @if cheaper_pass {
            p class="admin-notice admin-notice--warn" {
               "At this ceiling, an extra pass costs less per unit of minute or hourly capacity than a pack. Consider lowering the ceiling or increasing the pack allowance."
            }
         }
         p {
            "Rates apply immediately to existing packs. Prices are locked when checkout starts. Lowering the pack cap or pausing sales doesn’t remove paid packs. Saving or restoring defaults preserves usage and overrides."
            @if gate.mode == SearchGateMode::AdminOnly {
               " New purchases are unavailable during admin-only maintenance."
            }
         }
         div class="admin-action-buttons" id="save-limits" {
            button type="submit" class="admin-btn admin-btn--primary" name="action" value="save" { "Save all limits & pricing" }
            @if panel.overridden {
               button type="submit" class="admin-btn" name="action" value="reset" formnovalidate { "Restore file settings" }
            }
            span class="admin-hint" {
               @if panel.overridden { "Saved in PostgreSQL" } @else { "Using [searchLimits] defaults" }
            }
         }
      }
      section class="admin-stats-panel" aria-labelledby="limit-pricing" {
         h2 id="limit-pricing" { "X API price reference" }
         p {
            a href="https://docs.x.com/x-api/getting-started/pricing" rel="noreferrer" { "X lists $0.005 per post read" }
            ", not per search. A page of 20 billable posts costs $0.10, so " (pass_price)
            " covers about " (format_with_commas(pass_cents / 10)) " such pages at list price. "
            "This is a comparison, not an hourly allowance from X or a measure of this server’s costs."
         }
      }
   })
}

fn alert(notice: Option<Result<&str, &str>>) -> Markup {
   html! {
      @match notice {
         Some(Ok(text)) => p class="admin-notice admin-notice--ok" role="status" { (text) },
         Some(Err(text)) => p class="admin-notice admin-notice--error" role="alert" { (text) },
         None => {},
      }
   }
}

fn count(value: u64) -> String {
   format_with_commas(i64::try_from(value).unwrap_or(i64::MAX))
}

fn block_rate(counts: Activity) -> String {
   if counts.attempts() == 0 {
      return "—".into();
   }
   let total = u128::from(counts.attempts());
   let tenths = (u128::from(counts.blocked()) * 1000 + total / 2) / total;
   if tenths == 0 && counts.blocked() > 0 {
      return "<0.1%".into();
   }
   format!("{}.{}%", tenths / 10, tenths % 10)
}

fn breakdown<const N: usize>(
   label: &str,
   rows: [(&str, Option<Allowances>, Activity); N],
) -> Markup {
   html! {
      div class="admin-table-wrap" {
         table class="admin-table limit-traffic" {
            thead {
               tr {
                  th scope="col" { (label) }
                  th scope="col" { "Checked" }
                  th scope="col" { "Allowed through" }
                  th scope="col" { "Blocked (429)" }
                  th scope="col" { "Block rate" }
                  th scope="col" { "Minute only" }
                  th scope="col" { "Hour only" }
                  th scope="col" { "Both" }
                  th scope="col" { "Shared IP" }
               }
            }
            tbody {
               @for (name, rates, row) in rows {
                  tr {
                     th scope="row" {
                        (name)
                        @if let Some(rates) = rates {
                           @for group in Group::ALL {
                              @let rate = rates.get(group);
                              small { (group.label()) " " (rate.minute) "/min · " (rate.hour) "/hour" }
                           }
                        }
                     }
                     td { (count(row.attempts())) }
                     td { (count(row.allowed)) }
                     td class=[(row.blocked() > 0).then_some("limit-blocks")] { (count(row.blocked())) }
                     td { (block_rate(row)) }
                     td { (count(row.minute_only)) }
                     td { (count(row.hour_only)) }
                     td { (count(row.both)) }
                     td { (count(row.network)) }
                  }
               }
            }
         }
      }
   }
}

fn activity(panel: &Panel, directory: &LimitDirectory) -> Markup {
   let traffic = &panel.traffic;
   let total = traffic.total();
   let plans = Tier::ALL.map(|tier| {
      let rates = match tier {
         Tier::Public => Some(panel.market.settings.public_rates(SearchSource::Live)),
         Tier::PublicDegraded => Some(panel.market.settings.public_rates(SearchSource::Degraded)),
         Tier::Standard => Some(panel.market.settings.rates(0)),
         Tier::Boost | Tier::Custom | Tier::Unlimited => None,
      };
      let label = if tier == Tier::Standard {
         "Search Pass"
      } else {
         tier.label()
      };
      (label, rates, traffic.tiers[tier as usize])
   });
   html! {
      section id="limit-activity" class="admin-stats-panel" aria-labelledby="activity-heading" {
         div class="admin-gate-header" {
            h2 id="activity-heading" { "Search activity" }
            nav class="admin-range-tabs" aria-label="Search activity period" {
               @for (minutes, label) in [(1, "Last minute"), (15, "15 minutes"), (60, "Last hour"), (0, "Since restart")] {
                  a class="admin-range-tab" href=(directory.url(minutes, directory.page, "limit-activity"))
                     aria-current=[(minutes == panel.minutes).then_some("page")] { (label) }
               }
            }
         }
         dl class="admin-kpi-grid" {
            div class="admin-kpi" {
               dt { "Search requests checked" }
               dd { (count(total.attempts())) }
               dd class="admin-kpi-note" { "After access checks. Cached Quotes pages and community-only Search Pass API searches skip quota checks." }
            }
            div class="admin-kpi" {
               dt { "Allowed through" }
               dd { (count(total.allowed)) }
               dd class="admin-kpi-note" { "Each admitted page counts once, including empty results and later errors." }
            }
            div class=(if total.blocked() > 0 { "admin-kpi admin-kpi--warn" } else { "admin-kpi" }) {
               dt { "Blocked by quota" }
               dd { (count(total.blocked())) }
               dd class="admin-kpi-note" { "Returned HTTP 429 before an upstream search. No quota spent." }
            }
            div class="admin-kpi" {
               dt { "Block rate" }
               dd { (block_rate(total)) }
               dd class="admin-kpi-note" { "Quota blocks divided by requests checked. Each retry is a new request." }
            }
         }
         dl class="admin-gate-facts" {
            div { dt { "Minute only" } dd { (count(total.minute_only)) } }
            div { dt { "Hour only" } dd { (count(total.hour_only)) } }
            div { dt { "Both windows" } dd { (count(total.both)) } }
            div { dt { "Shared IP extended wait" } dd { (count(total.network)) } }
         }
         p {
            "The first three counts add up to all quota blocks. Shared IP is the subset where the network required a longer wait than the pass alone. "
            a href="#search-429s" { "See individual 429s and other causes →" }
         }
         (breakdown("Interface", Channel::ALL.map(|channel| (channel.label(), None, traffic.channels[channel as usize]))))
         details class="admin-details" {
            summary { "Same requests by plan" }
            (breakdown("Plan · current limits", plans))
         }
         div class="admin-pagination-bar" {
            span class="admin-hint" {
               "All visitors on this server · Resets on restart · " (timestamp(directory.now))
            }
            a class="admin-btn" href=(directory.url(panel.minutes, directory.page, "limit-activity")) { "Refresh activity" }
         }
      }
   }
}

fn customers(panel: &Panel, directory: &LimitDirectory) -> Markup {
   html! {
      form class="admin-filters" action={ (LIMITS_PATH) "#account-limits" } method="get" {
         input type="hidden" name="minutes" value=(panel.minutes);
         label class="admin-filter-field--search" {
            "Find a Search Pass account"
            input type="search" name="q" value=(directory.filter) maxlength="254" placeholder="Username, email or account ID";
         }
         div class="admin-filters-actions" {
            button type="submit" class="admin-btn admin-btn--primary" { "Find account" }
            @if !directory.filter.is_empty() {
               a class="admin-btn" href={ (LIMITS_PATH) "?minutes=" (panel.minutes) "#account-limits" } { "Clear search" }
            }
         }
      }
      p {
         "Overrides appear first. Select an account to edit it. Usage shows the last minute and hour, regardless of the activity period above. "
         "Active Boost customers: " (panel.market.buyers) "."
      }
      @match directory.rows.as_deref() {
         None => p class="admin-notice admin-notice--warn" { "The customer directory is unavailable. Try again later." },
         Some([]) => p class="admin-empty" { "No matching active passes or saved overrides." },
         Some(rows) => div class="limit-accounts" {
            @for (customer, usage) in rows {
               (account_editor(panel, directory, customer, *usage))
            }
         },
      }
      @if directory.page > 1 || directory.more {
         nav class="admin-action-buttons" aria-label="Customer pages" {
            @if directory.page > 1 {
               a class="admin-btn" href=(directory.url(panel.minutes, directory.page - 1, "account-limits")) { "Previous" }
            }
            span class="admin-hint" { "Page " (directory.page) }
            @if directory.more {
               a class="admin-btn" href=(directory.url(panel.minutes, directory.page.saturating_add(1), "account-limits")) { "Next" }
            }
         }
      }
   }
}

fn account_editor(
   panel: &Panel,
   directory: &LimitDirectory,
   customer: &PassCustomer,
   usage: Allowances,
) -> Markup {
   let now = directory.now.unix_timestamp();
   let active = customer.paid_until > now;
   let settings = panel.market.settings;
   let rule = panel.overrides.get(&customer.id).copied();
   let through = rule.and_then(|rule| rule.through);
   let (tier, rates) = settings.for_pass(customer.boost_packs, rule);
   let fields = rates.unwrap_or_else(|| settings.rates(customer.boost_packs));
   let badge = if rule.is_some() {
      "admin-badge admin-badge--ok"
   } else {
      "admin-badge admin-badge--neutral"
   };
   html! {
      details class="admin-details limit-account" open[directory.filter == format!("#{}", customer.id)] {
         summary {
            span class="limit-identity" {
               (customer.username) " · #" (customer.id)
               @if !customer.email.is_empty() { small { (customer.email) } }
            }
            span class=(badge) { (tier.label()) }
            span class="admin-hint" {
               @if !active {
                  "Inactive · pass expired"
               } @else {
                  @for group in Group::ALL {
                     @let used = usage.get(group);
                     span class="limit-usage" {
                        (group.label()) ": "
                        @if let Some(rates) = rates {
                           @let cap = rates.get(group);
                           (used.minute) " / " (cap.minute) " last minute · " (used.hour) " / " (cap.hour) " last hour"
                        } @else {
                           (used.minute) " last minute · " (used.hour) (if used.hour == MAX_CUSTOM_HOUR { "+" } else { "" }) " last hour"
                        }
                     }
                  }
               }
            }
            span class="limit-edit-label" { "Edit" }
         }
         form class="limit-editor" method="post" action={ (ACCOUNT_LIMITS_PATH) "?minutes=" (panel.minutes) "#account-limits" } {
            input type="hidden" name="account_id" value=(customer.id);
            p class="admin-hint" {
               "Pass " (if active { "active until " } else { "expired " }) (date(customer.paid_until)) ". "
               @if let Some(day) = through {
                  "Override through " (day) " UTC. "
               } @else if rule.is_some() {
                  "Override stays until removed. "
               }
               @if active && customer.boost_packs > 0 {
                  "Active packs: " (customer.boost_packs) ". Boost time continues while an override is active."
               }
            }
            p class="admin-hint" {
               @if let Some(last) = panel.events.iter().find(|e| matches!(e.trigger, Trigger::Quota { account: Some(id), .. } if id == customer.id))
                  && let Trigger::Quota { limit, .. } = last.trigger {
                  "Last quota 429: " (last.endpoint.channel().label()) " · " (limit.cause.label()) " · " (timestamp(last.at)) ". "
               }
               a href={ (LIMITS_PATH) "?pass=" (customer.id) "&minutes=" (panel.minutes) "#search-429s" } { "View this pass’s 429s →" }
            }
            @if active {
               (rate_fields("Browser", "browser_", fields.browser, PUBLIC_MAX))
               (rate_fields("API", "", fields.api, PUBLIC_MAX))
               div class="limit-fields" {
                  label {
                     "Last day (UTC, optional)"
                     input type="date" name="through" min=(directory.now.date()) value=[through];
                  }
               }
               p class="admin-hint" {
                  "Set separate browser and API caps, or choose unlimited for both. Leave the date blank to keep the override until you remove it."
               }
            }
            div class="admin-action-buttons" {
               @if active {
                  button type="submit" class="admin-btn admin-btn--primary" name="action" value="custom" { "Save custom limits" }
                  button type="submit" class="admin-btn" name="action" value="unlimited" formnovalidate { "Set unlimited" }
               }
               @if rule.is_some() {
                  button type="submit" class="admin-btn admin-btn--danger" name="action" value="clear" formnovalidate { "Remove override" }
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
      passes::{
         PassStore,
         limits::{
            AccountLimit,
            Endpoint,
            SearchOverride,
         },
      },
      search_gate::SearchGate,
   };

   #[test]
   fn customer_controls_target_one_id_and_escape_the_directory() {
      let store = PassStore::for_tests(None, &[42], &[], &[]);
      let mut panel = store.limits_panel(15);
      let mut directory = LimitDirectory {
         events: EventFilter::default(),
         filter: "a&b".into(),
         page:   2,
         more:   true,
         now:    time::macros::datetime!(2026-12-18 12:00 UTC),
         rows:   Some(vec![(
            PassCustomer {
               id:          42,
               username:    "pass-one".into(),
               email:       "<a>@example.org".into(),
               paid_until:  time::macros::datetime!(2026-12-24 00:00 UTC).unix_timestamp(),
               boost_packs: 0,
               has_api_key: false,
            },
            Allowances {
               browser: Rates {
                  minute: 3,
                  hour:   6,
               },
               api:     Rates {
                  minute: 1,
                  hour:   9,
               },
            },
         )]),
      };
      let html = customers(&panel, &directory).into_string();
      assert!(html.contains("name=\"account_id\" value=\"42\""));
      assert!(html.contains("value=\"unlimited\""));
      assert!(!html.contains("Remove override"));
      assert!(html.contains("1 / 30 last minute"));
      assert!(html.contains("3 / 60 last minute"));
      assert!(html.contains("pass=42&amp;minutes=15#search-429s"));
      assert!(html.contains("q=a%26b&amp;page=3"));
      assert!(html.contains("&lt;a&gt;@example.org"));
      panel.overrides.insert(42, SearchOverride {
         limit:   AccountLimit::Custom(Allowances {
            browser: Rates {
               minute: 44,
               hour:   444,
            },
            api:     Rates {
               minute: 100,
               hour:   1000,
            },
         }),
         through: Some(time::macros::date!(2026 - 12 - 31)),
      });
      let html = customers(&panel, &directory).into_string();
      assert!(html.contains("9 / 1000 last hour"));
      assert!(html.contains("6 / 444 last hour"));
      assert!(html.contains("value=\"2026-12-31\""));
      assert!(html.contains("Remove override"));
      directory.now = time::macros::datetime!(2026-12-25 00:00 UTC);
      let expired = customers(&panel, &directory).into_string();
      assert!(expired.contains("Remove override"));
      assert!(!expired.contains("Set unlimited"));
   }

   #[tokio::test]
   async fn shows_live_limits_activity_and_pricing_without_exposing_callers() {
      let store = PassStore::for_tests(None, &[], &[], &[]);
      for _ in 0..16 {
         let _ = store.take_search(None, Endpoint::Search, SearchSource::Live);
      }
      store
         .take_search(None, Endpoint::Search, SearchSource::Degraded)
         .unwrap();
      let gate = SearchGate::for_tests(SearchGateMode::BrowserMaintenance);
      let render = || {
         search_limits(
            "Light",
            &store.limits_panel(60),
            &LimitDirectory {
               events: EventFilter::default(),
               filter: String::new(),
               page:   1,
               now:    OffsetDateTime::now_utc(),
               more:   false,
               rows:   Some(Vec::new()),
            },
            670,
            &gate.status(),
            None,
         )
         .into_string()
      };
      let html = render();
      assert!(html.contains(&format!("href=\"{LIMITS_PATH}\" aria-current=\"page\"")));
      assert!(html.contains("Always on"));
      assert!(html.contains("Maintenance (configurable)"));
      assert!(html.contains("Live limits active"));
      assert!(html.contains("href=\"#public-limits\""));
      for field in [
         "public_minute",
         "public_hour",
         "degraded_minute",
         "degraded_hour",
         "public_api_minute",
         "public_api_hour",
         "degraded_api_minute",
         "degraded_api_hour",
         "browser_minute",
         "browser_hour",
         "browser_boost_minute",
         "browser_boost_hour",
      ] {
         assert!(html.contains(&format!("name=\"{field}\"")), "{field}");
      }
      assert!(html.contains("Public · live<small>Browser 15/min · 30/hour</small>"));
      assert!(html.contains("Public · degraded<small>Browser 300/min · 3600/hour</small>"));
      assert!(html.contains(
         "Search Pass<small>Browser 60/min · 240/hour</small><small>API 30/min · 120/hour</small>"
      ));
      assert!(html.contains("Allowed through"));
      assert!(html.contains("Blocked by quota"));
      assert!(html.contains("Minute only"));
      assert!(html.contains("Shared IP"));
      assert!(html.contains("name=\"share_pass_ip\""));
      assert!(html.contains("name=\"max_packs\" value=\"16\""));
      assert!(html.contains("name=\"full_price_at\" value=\"20\""));
      assert!(html.contains("$5.99"));
      assert!(html.contains("Same requests by plan"));
      assert!(html.contains("Recent search 429s"));
      assert!(html.contains("IP 15 / 15"));
      assert!(html.contains("IP 15 / 30"));
      assert!(html.contains("Public IP"));
      assert!(
         html.contains("<td>16</td><td>15</td><td class=\"limit-blocks\">1</td><td>6.3%</td>")
      );
      assert!(html.contains("name=\"boost_price\" value=\"6.30\""));
      assert!(html.contains("$6.70 covers about 67"));
      assert!(html.contains("https://docs.x.com/x-api/getting-started/pricing"));
      assert!(!html.contains("Restore file settings"));
      gate.set_maintenance_cache_only(true).await.unwrap();
      assert!(render().contains("Degraded limits active"));
      gate.save(SearchGateMode::PassOnly).await.unwrap();
      assert!(render().contains("Public search blocked"));
   }
}
