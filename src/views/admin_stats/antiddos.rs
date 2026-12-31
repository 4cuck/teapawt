//! The Anti-DDoS page, `/admin/stats/antiddos`: what the gate is doing, why,
//! and every setting it follows, changed here without a restart.

use std::fmt::Write as _;

use maud::{
   Markup,
   html,
};

use super::{
   flood_reading_label,
   frame,
   minute_label,
   sustained_label,
};
use crate::{
   config::AntiDdosConfig as Settings,
   gate::{
      MINUTES_MAX,
      PASS_MINUTES_MAX,
      Panel,
      SURGE_MAX,
      Tone,
   },
};

const fn tone_badge(tone: Tone) -> &'static str {
   match tone {
      Tone::Ok => "admin-badge admin-badge--ok",
      Tone::Warn => "admin-badge admin-badge--warn",
      Tone::Bad => "admin-badge admin-badge--bad",
      Tone::Idle => "admin-badge admin-badge--neutral",
   }
}

/// The Anti-DDoS page.
pub(crate) fn antiddos(theme: &str, panel: &Panel) -> Markup {
   let now = time::OffsetDateTime::now_utc().unix_timestamp();
   frame(theme, "Anti-DDoS", "antiddos", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / Anti-DDoS" }
         h1 { "Anti-DDoS gate" }
         p { "A Cloudflare check in front of visitors while a flood drains the X accounts behind the site. Everything on this page takes effect at once: nothing here needs a restart." }
      }
      (content(panel, now))
   })
}

fn content(panel: &Panel, now: i64) -> Markup {
   let status = &panel.status;
   // Something an operator can take down by lifting: a flood verdict, or a
   // country held as surging. A pinned check is a setting, and is not.
   let liftable = status.armed && (status.pressure.flooding || !panel.surging.is_empty());
   html! {
      div id="stats-antiddos" class="admin-stats-content" {
         div class="admin-stats-toolbar" {
            div class="admin-badge-row" {
               @if panel.settings.enabled {
                  span class="admin-badge admin-badge--ok" { "Anti-DDoS on" }
               } @else {
                  span class="admin-badge admin-badge--neutral" { "Anti-DDoS off" }
               }
               span id="gate-state" class=(tone_badge(panel.tone)) { (panel.state) }
               @if panel.settings.cloudflare_turnstile {
                  span id="gate-cf-badge" class="admin-badge admin-badge--warn" { "CF Edge Turnstile on" }
               } @else {
                  span id="gate-cf-badge" class="admin-badge admin-badge--neutral" { "CF Edge Turnstile off" }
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
               @if panel.cloudflare.configured {
                  button
                     id="gate-cf-toggle"
                     class=(if panel.settings.cloudflare_turnstile { "admin-btn admin-btn--primary" } else { "admin-btn" })
                     type="button"
                     data-cf-next=(if panel.settings.cloudflare_turnstile { "false" } else { "true" })
                     title="Turns Cloudflare Edge Managed Challenge (Turnstile) on or off across every Teapot domain immediately without restarting. Search Pass holders and API keys remain exempt."
                  {
                     @if panel.settings.cloudflare_turnstile {
                        "Turn off CF Turnstile"
                     } @else {
                        "Turn on CF Turnstile"
                     }
                  }
                  button
                     id="gate-cf-sync-ips"
                     class="admin-btn"
                     type="button"
                     title="Sync active Search Pass whitelisted IPs to Cloudflare's $teapot_pass_ips bypass list."
                  {
                     "Sync Pass IPs"
                  }
               }
               button
                  id="gate-lift"
                  class=(if liftable { "admin-btn admin-btn--primary" } else { "admin-btn" })
                  type="button"
                  title="Takes down a check that went up by itself, for a flood or for a surging country, and starts the readings over. No restart."
               {
                  "Lift the check now"
               }
            }
         }
         p id="gate-status" class="admin-notice" role="status" hidden {}
         @if let Some(error) = &panel.store_error {
            p class="admin-notice admin-notice--warn" {
               "The settings saved here could not be read (" (error) "), so the site is running on the configuration file's. Reload this page to try again. Saving now replaces what was saved before."
            }
         }
         (status_card(panel, now))
         (settings_form(panel))
      }
   }
}

fn status_card(panel: &Panel, now: i64) -> Markup {
   let status = &panel.status;
   let pressure = &status.pressure;
   let hold_left = pressure
      .until
      .map(|until| (until - now).max(0))
      .filter(|&secs| secs > 0);
   html! {
      div class=(format!("admin-gate-card admin-gate-card--{}", panel.tone.as_str())) {
         p id="gate-headline" class="autobuy-headline" { (panel.headline) }
         @if !panel.surging.is_empty() {
            p class="admin-gate-detail" {
               "Loading more pages than the surge rate, and asked to solve a check: "
               (panel.surging.join(", ")) "."
            }
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Last minute" }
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
               dt { "Flood trigger" }
               dd { "≥" (pressure.flood_percent) "% over " (pressure.window_minutes) "m" }
            }
            div {
               dt { "Sustained trigger" }
               dd { (sustained_label(pressure)) }
            }
            div {
               dt { "Hold" }
               dd {
                  @if let Some(secs) = hold_left {
                     ((secs + 59) / 60) "m left of " (pressure.hold_minutes) "m"
                  } @else {
                     (pressure.hold_minutes) "m"
                  }
               }
            }
            div {
               dt { "Networks / countries" }
               dd { (status.blocked_networks) " / " (status.watched_countries) }
            }
            div {
               dt { "Cloudflare edge" }
               dd {
                  @if !panel.cloudflare.configured {
                     "Not configured"
                  } @else if panel.settings.cloudflare_turnstile {
                     "On (" (panel.cloudflare.zones_synced) "/" (panel.cloudflare.zones_total) " zones"
                     @if panel.cloudflare.pass_ips_synced > 0 {
                        ", " (panel.cloudflare.pass_ips_synced) " pass IPs"
                     }
                     ")"
                  } @else {
                     "Off (" (panel.cloudflare.zones_synced) "/" (panel.cloudflare.zones_total) " zones)"
                  }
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
         @if let Some(err) = &panel.cloudflare.last_error {
            p class="admin-gate-detail" {
               "Last Cloudflare sync error: " (err)
            }
         }
      }
   }
}

/// The settings in a line, for the heading of the form.
fn summary(settings: &Settings) -> String {
   if !settings.enabled {
      return "Settings — Anti-DDoS off".to_owned();
   }
   let mut line = if settings.automatic {
      format!(
         "Settings — automatic at ≥{}% over {} min",
         settings.flood_percent, settings.flood_window_minutes
      )
   } else {
      "Settings — automatic switch off".to_owned()
   };
   if settings.automatic && settings.sustained_percent > 0 {
      let _ = write!(
         line,
         " or ≥{}% for {} min",
         settings.sustained_percent, settings.sustained_minutes
      );
   }
   if settings.everyone {
      line.push_str(", checking every visitor");
   }
   if !settings.blocked_asns.is_empty() || !settings.watched_countries.is_empty() {
      let _ = write!(
         line,
         ", {} listed, {} watched",
         settings.blocked_asns.len(),
         settings.watched_countries.len()
      );
   }
   line
}

/// What the configuration file says for a setting, shown where the one in
/// force is something else.
fn file_note(differs: bool, file: &str) -> Markup {
   html! {
      @if differs {
         span class="gate-file" { "Configuration file: " (file) }
      }
   }
}

fn switch(name: &str, (on, file): (bool, bool), title: &str, text: &str) -> Markup {
   let id = format!("gate-{name}");
   html! {
      label class="autobuy-check autobuy-check--main" for=(id) {
         input id=(id) type="checkbox" data-gate=(name) checked[on];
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
   (value, file): (i64, i64),
   (min, max): (u32, u32),
   hint: &str,
) -> Markup {
   let id = format!("gate-{name}");
   html! {
      label class="autobuy-field" for=(id) {
         span class="autobuy-label" { (label) }
         input
            id=(id)
            type="number"
            data-gate=(name)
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

fn list(
   name: &str,
   label: &str,
   (value, file): (String, String),
   placeholder: &str,
   hint: &str,
) -> Markup {
   let id = format!("gate-{name}");
   let differs = value != file;
   html! {
      label class="autobuy-field autobuy-field--wide" for=(id) {
         span class="autobuy-label" { (label) }
         input
            id=(id)
            type="text"
            data-gate=(name)
            value=(value)
            maxlength="8000"
            autocomplete="off"
            spellcheck="false"
            placeholder=(placeholder);
         span class="autobuy-hint" { (hint) }
         (file_note(differs, if file.is_empty() { "none" } else { &file }))
      }
   }
}

fn joined<T: ToString>(items: &[T]) -> String {
   items
      .iter()
      .map(ToString::to_string)
      .collect::<Vec<_>>()
      .join(", ")
}

fn settings_form(panel: &Panel) -> Markup {
   let settings = &panel.settings;
   let file = &panel.file;
   html! {
      details id="gate-settings" class="admin-details" open {
         summary { (summary(settings)) }
         div class="autobuy-form" {
            (switch(
               "cloudflare_turnstile",
               (settings.cloudflare_turnstile, file.cloudflare_turnstile),
               "Cloudflare Edge Turnstile (anti-scraping across all domains)",
               "challenges scrapers at Cloudflare's edge before they hit the origin. Search Pass cookies, API keys (tpk_*), and whitelisted IPs bypass it; forged bypass credentials are challenged on origin.",
            ))
            (switch(
               "enabled",
               (settings.enabled, file.enabled),
               "Anti-DDoS on",
               "off, no visitor is ever asked to solve a check: not for a flood, not for a listed network or country, not by hand.",
            ))
            (switch(
               "automatic",
               (settings.automatic, file.automatic),
               "Put the check up by itself when the pool is flooded",
               "off, a flood is still measured and shown here, and nothing is done about it.",
            ))
            (switch(
               "everyone",
               (settings.everyone, file.everyone),
               "Check every visitor",
               "pins the check up for everyone without a pass, flood or no flood, until this is unticked again.",
            ))

            h3 class="autobuy-group" { "What counts as a flood" }
            div class="autobuy-grid" {
               (number(
                  "flood_percent",
                  "Flood share (%)",
                  (i64::from(settings.flood_percent), i64::from(file.flood_percent)),
                  (1, 100),
                  "The share of first profile pages that had to leave UserTweets, over the window, that puts the check up.",
               ))
               (number(
                  "flood_window_minutes",
                  "Measured over (min)",
                  (
                     i64::from(settings.flood_window_minutes),
                     i64::from(file.flood_window_minutes),
                  ),
                  (1, MINUTES_MAX),
                  "15 is X's rate-limit window, the beat a spent pool refills on. At 1 every minute is judged alone, and the minute before a refill reads 99% with no flood.",
               ))
               (number(
                  "flood_hold_minutes",
                  "Hold (min)",
                  (settings.flood_hold_minutes, file.flood_hold_minutes),
                  (1, MINUTES_MAX),
                  "How long the check stays up after the last flooded report.",
               ))
               (number(
                  "sustained_percent",
                  "Sustained share (%)",
                  (
                     i64::from(settings.sustained_percent),
                     i64::from(file.sustained_percent),
                  ),
                  (0, 100),
                  "A lower share that also puts the check up, once it has lasted. 0 turns this trigger off.",
               ))
               (number(
                  "sustained_minutes",
                  "Sustained for (min)",
                  (
                     i64::from(settings.sustained_minutes),
                     i64::from(file.sustained_minutes),
                  ),
                  (1, MINUTES_MAX),
                  "Minutes in a row at or above the sustained share.",
               ))
            }

            h3 class="autobuy-group" { "Who is asked, and for how long" }
            div class="autobuy-grid" {
               (number(
                  "pass_minutes",
                  "A solved check lasts (min)",
                  (settings.pass_minutes, file.pass_minutes),
                  (1, PASS_MINUTES_MAX),
                  "One solved check lets an address through for this long.",
               ))
               (number(
                  "surge_per_minute",
                  "Surge rate (pages/min)",
                  (
                     i64::from(settings.surge_per_minute),
                     i64::from(file.surge_per_minute),
                  ),
                  (1, SURGE_MAX),
                  "What a watched country has to load more than, to be asked.",
               ))
               (list(
                  "blocked_asns",
                  "Networks always asked",
                  (joined(&settings.blocked_asns), joined(&file.blocked_asns)),
                  "none",
                  "AS numbers, separated by commas. Asked on every page, whatever the pool is doing.",
               ))
               (list(
                  "watched_countries",
                  "Countries watched",
                  (
                     joined(&settings.watched_countries),
                     joined(&file.watched_countries),
                  ),
                  "none",
                  "Two-letter codes, separated by commas. Asked while the country loads more than the surge rate, and for ten minutes after.",
               ))
            }

            div class="autobuy-actions" {
               button id="gate-save" class="admin-btn admin-btn--primary" type="button" { "Save settings" }
               button id="gate-discard" class="admin-btn" type="button" { "Discard changes" }
               button
                  id="gate-reset"
                  class="admin-btn"
                  type="button"
                  disabled[panel.saved_at.is_none()]
               {
                  "Use the configuration file"
               }
               span class="admin-hint" {
                  "Saved settings are in force at once and stay in force across restarts, over [antiDdos] in the configuration file. The page stops refreshing while a field is being changed."
               }
            }
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::gate::{
      Gate,
      SettingsInput,
      tests::{
         MemStore,
         flood,
         form,
         keyless,
         rig,
      },
   };

   const NOW: i64 = 1_800_000_090;

   fn rendered(panel: &Panel) -> String {
      let markup = content(panel, NOW).into_string();
      // The admin pages are served with a policy that allows neither.
      assert!(!markup.contains("style=\""), "inline style");
      assert!(!markup.contains("<script"), "inline script");
      markup
   }

   async fn saved(gate: &Gate, change: impl FnOnce(&mut SettingsInput)) {
      let mut filled = form();
      change(&mut filled);
      gate.save(filled.validate().unwrap()).await.unwrap();
   }

   #[tokio::test]
   async fn on_the_configuration_file_every_setting_is_on_the_form_with_its_value() {
      let (gate, ..) = rig(MemStore::default());
      let markup = rendered(&gate.panel(NOW));
      assert!(markup.contains("id=\"stats-antiddos\""));
      assert!(markup.contains("<span class=\"admin-badge admin-badge--ok\">Anti-DDoS on</span>"));
      assert!(
         markup
            .contains("<span id=\"gate-state\" class=\"admin-badge admin-badge--ok\">Calm</span>")
      );
      assert!(markup.contains("admin-gate-card admin-gate-card--ok"));
      assert!(markup.contains(
         "<p id=\"gate-headline\" class=\"autobuy-headline\">No flood. The check goes up for \
          every visitor by itself when the fallback share reaches 99% over 15 min.</p>"
      ));
      assert!(markup.contains("<dt>Flood trigger</dt><dd>≥99% over 15m</dd>"));
      assert!(markup.contains("<dt>Sustained trigger</dt><dd>Off</dd>"));
      assert!(markup.contains("<dt>Hold</dt><dd>15m</dd>"));
      assert!(markup.contains("<dt>Settings from</dt><dd>Configuration file</dd>"));

      assert!(markup.contains("<details id=\"gate-settings\" class=\"admin-details\" open>"));
      assert!(markup.contains("<summary>Settings — automatic at ≥99% over 15 min</summary>"));
      for (name, checked) in [("enabled", true), ("automatic", true), ("everyone", false)] {
         let field = format!(
            "<input id=\"gate-{name}\" type=\"checkbox\" data-gate=\"{name}\"{}>",
            if checked { " checked" } else { "" }
         );
         assert!(markup.contains(&field), "{field}");
      }
      for (name, value, max) in [
         ("flood_percent", "99", "100"),
         ("flood_window_minutes", "15", "1440"),
         ("flood_hold_minutes", "15", "1440"),
         ("sustained_percent", "0", "100"),
         ("sustained_minutes", "5", "1440"),
         ("pass_minutes", "60", "10080"),
         ("surge_per_minute", "300", "1000000"),
      ] {
         let field = format!(
            "<input id=\"gate-{name}\" type=\"number\" data-gate=\"{name}\" value=\"{value}\""
         );
         assert!(markup.contains(&field), "{field}");
         // The range the browser holds the field to is the one the server
         // holds it to.
         let at = markup.find(&field).unwrap();
         let tag = &markup[at..at + markup[at..].find('>').unwrap()];
         assert!(tag.contains(&format!(" max=\"{max}\" ")), "{tag}");
      }
      for name in ["blocked_asns", "watched_countries"] {
         let field =
            format!("<input id=\"gate-{name}\" type=\"text\" data-gate=\"{name}\" value=\"\"");
         assert!(markup.contains(&field), "{field}");
      }
      for control in [
         "id=\"gate-save\"",
         "id=\"gate-discard\"",
         "id=\"gate-lift\"",
         "id=\"gate-status\"",
      ] {
         assert!(markup.contains(control), "{control}");
      }
      // Nothing is saved here, so there is nothing to go back from, and
      // nothing differs from the file.
      assert!(
         markup.contains("<button id=\"gate-reset\" class=\"admin-btn\" type=\"button\" disabled>")
      );
      assert!(!markup.contains("gate-file"));
      // Nothing is up, so lifting is not what the page pushes.
      assert!(markup.contains("<button id=\"gate-lift\" class=\"admin-btn\" type=\"button\""));
   }

   #[tokio::test]
   async fn what_was_saved_here_is_shown_with_what_the_file_says_beside_it() {
      let (gate, ..) = rig(MemStore::default());
      saved(&gate, |form| {
         form.enabled = false;
         form.flood_percent = 60.0;
         form.sustained_percent = 3.0;
         form.blocked_asns = "132203, 45102".to_owned();
         form.watched_countries = "sg".to_owned();
      })
      .await;
      let panel = gate.panel(NOW);
      let markup = rendered(&panel);
      assert!(
         markup.contains("<span class=\"admin-badge admin-badge--neutral\">Anti-DDoS off</span>")
      );
      assert!(markup.contains(
         "<span id=\"gate-state\" class=\"admin-badge admin-badge--neutral\">Off</span>"
      ));
      assert!(markup.contains("admin-gate-card admin-gate-card--idle"));
      assert!(markup.contains("<summary>Settings — Anti-DDoS off</summary>"));
      assert!(
         markup.contains("<input id=\"gate-enabled\" type=\"checkbox\" data-gate=\"enabled\">")
      );
      assert!(markup.contains("data-gate=\"flood_percent\" value=\"60\""));
      assert!(markup.contains("data-gate=\"blocked_asns\" value=\"132203, 45102\""));
      assert!(markup.contains("data-gate=\"watched_countries\" value=\"SG\""));
      assert!(markup.contains("<dt>Networks / countries</dt><dd>2 / 1</dd>"));
      assert!(markup.contains("<dt>Settings from</dt><dd>Saved here, <time"));
      // What the file says, beside each setting that differs from it, and
      // beside none that does not.
      for note in [
         "<span class=\"gate-file\">Configuration file: on</span>",
         "<span class=\"gate-file\">Configuration file: 99</span>",
         "<span class=\"gate-file\">Configuration file: 0</span>",
         "<span class=\"gate-file\">Configuration file: none</span>",
      ] {
         assert!(markup.contains(note), "{note}");
      }
      assert_eq!(markup.matches("gate-file").count(), 5);
      // There is something to go back from now.
      assert!(markup.contains("<button id=\"gate-reset\" class=\"admin-btn\" type=\"button\">"));
   }

   #[tokio::test]
   async fn a_flood_is_shown_with_the_way_to_lift_it() {
      let (gate, _, pressure) = rig(MemStore::default());
      flood(&pressure, NOW);
      let markup = rendered(&gate.panel(NOW));
      assert!(markup.contains(
         "<span id=\"gate-state\" class=\"admin-badge admin-badge--bad\">Checking everyone — \
          flood</span>"
      ));
      assert!(markup.contains("admin-gate-card admin-gate-card--bad"));
      assert!(markup.contains("at once with “Lift the check now”"));
      assert!(markup.contains("<dt>Hold</dt><dd>15m left of 15m</dd>"));
      assert!(markup.contains(
         "<button id=\"gate-lift\" class=\"admin-btn admin-btn--primary\" type=\"button\""
      ));

      // Lifted, the same page a moment later.
      assert!(gate.lift(NOW));
      let markup = rendered(&gate.panel(NOW));
      assert!(markup.contains("admin-badge--ok\">Calm</span>"));
      assert!(markup.contains("<dt>Flood reading</dt><dd>No report yet</dd>"));
      assert!(markup.contains("<button id=\"gate-lift\" class=\"admin-btn\" type=\"button\""));
   }

   #[tokio::test]
   async fn a_surging_country_and_a_store_that_was_not_read_are_said() {
      let (gate, ..) = rig(MemStore::default());
      saved(&gate, |form| form.watched_countries = "sg, de".to_owned()).await;
      let mut panel = gate.panel(NOW);
      panel.surging = vec!["DE".to_owned(), "SG".to_owned()];
      let markup = rendered(&panel);
      assert!(
         markup.contains(
            "Loading more pages than the surge rate, and asked to solve a check: DE, SG."
         )
      );
      assert!(markup.contains(
         "<button id=\"gate-lift\" class=\"admin-btn admin-btn--primary\" type=\"button\""
      ));
      assert!(markup.contains(
         "<summary>Settings — automatic at ≥99% over 15 min, 0 listed, 2 watched</summary>"
      ));
      assert!(!markup.contains("could not be read"));

      // A start that found the database not answering.
      let store = MemStore::default();
      store.fail(true);
      let (gate, ..) = rig(store);
      gate.restore().await;
      let markup = rendered(&gate.panel(NOW));
      assert!(markup.contains(
         "The settings saved here could not be read (postgres: connection failed), so the site is \
          running on the configuration file's."
      ));
   }

   #[test]
   fn the_heading_of_the_form_says_what_is_set() {
      let line = |change: fn(&mut SettingsInput)| {
         let mut filled = form();
         change(&mut filled);
         summary(&filled.validate().unwrap())
      };
      assert_eq!(
         line(|form| form.sustained_percent = 3.0),
         "Settings — automatic at ≥99% over 15 min or ≥3% for 5 min"
      );
      assert_eq!(
         line(|form| {
            form.automatic = false;
            form.sustained_percent = 3.0;
            form.everyone = true;
         }),
         "Settings — automatic switch off, checking every visitor"
      );
      assert_eq!(
         line(|form| form.blocked_asns = "132203".to_owned()),
         "Settings — automatic at ≥99% over 15 min, 1 listed, 0 watched"
      );
   }

   #[tokio::test]
   async fn it_is_a_page_of_its_own_in_the_sidebar() {
      let (gate, ..) = rig(MemStore::default());
      let markup = antiddos("black", &gate.panel(NOW)).into_string();
      assert!(markup.contains("data-page=\"antiddos\""));
      assert!(
         markup.contains("<a href=\"/admin/stats/antiddos\" aria-current=\"page\">Anti-DDoS</a>")
      );
      let autobuy = markup.find(">Account auto-buy</a>").unwrap();
      let own = markup.find(">Anti-DDoS</a>").unwrap();
      let next = markup.find("Out / unverified").unwrap();
      assert!(autobuy < own && own < next);
      // What the script needs to refresh the page by itself.
      assert!(markup.contains("id=\"stats-countdown\""));
      assert!(!markup.contains("style=\"") && !markup.contains("<script>"));
   }

   #[test]
   fn without_turnstile_keys_the_page_says_what_is_missing() {
      let markup = rendered(&keyless().panel(NOW));
      assert!(markup.contains("admin-badge--neutral\">No Turnstile keys</span>"));
      assert!(markup.contains("siteKey and secretKey under [turnstile]"));
   }
}
