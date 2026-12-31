//! Static pages served by teapawt itself.

use axum::{
   Router,
   extract::State,
   http::{
      HeaderMap,
      header,
   },
   response::{
      Html,
      IntoResponse,
      Redirect,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use maud::{
   PreEscaped,
   html,
};

use super::import::no_store;
use crate::{
   AppState,
   accounts::Stats,
   config::SearchGateMode,
   passes::{
      BOOST_DAYS,
      limits::{
         Allowances,
         Group,
         Market,
      },
   },
   search_gate::{
      SearchAccess,
      SearchSource,
   },
   types::Prefs,
   utils::formatters::format_with_commas,
   views::{
      contact::higher_search_limits,
      donate as donate_view,
      layout::PageLayout,
      search as search_view,
   },
};

fn request_host(config: &crate::config::Config) -> (String, String) {
   let origin = crate::utils::host::current_origin(config.url_prefix());
   let host = crate::utils::host::request_origin().map_or_else(
      || crate::utils::host::host_label(config.url_prefix()).to_owned(),
      |value| crate::utils::host::host_label(&value).to_owned(),
   );
   (origin, host)
}

fn home_description(host: &str) -> String {
   format!(
      "{host} is a public Nitter replacement — a privacy-focused Twitter/X frontend. nitter.net \
       shut down; this instance is a drop-in successor."
   )
}

fn about_description(host: &str) -> String {
   format!(
      "About {host}, a public Nitter replacement. After nitter.net shut down, this teapawt \
       instance lets you browse Twitter/X without JavaScript or tracking."
   )
}

fn same_apex(host: &str, domain: &str) -> bool {
   let without_port = host.split(':').next().unwrap_or(host);
   let apex = match without_port.get(..4) {
      Some(prefix) if prefix.eq_ignore_ascii_case("www.") => {
         without_port.get(4..).unwrap_or(without_port)
      },
      _ => without_port,
   };
   apex.eq_ignore_ascii_case(domain)
}

fn mirror_hosts(host: &str) -> Vec<&'static str> {
   crate::utils::host::APEX_HOSTS
      .iter()
      .copied()
      .filter(|item| !same_apex(host, item))
      .collect()
}

fn home_json_ld(origin: &str, host: &str, include_search_action: bool) -> String {
   let same_as: Vec<String> = mirror_hosts(host)
      .into_iter()
      .map(|item| format!("https://{item}"))
      .collect();
   let mut value = serde_json::json!({
      "@context": "https://schema.org",
      "@type": "WebSite",
      "name": host,
      "alternateName": ["teapawt", "Nitter", "xitter"],
      "url": format!("{origin}/"),
      "description": home_description(host),
      "sameAs": same_as,
   });
   if include_search_action {
      value["potentialAction"] = serde_json::json!({
         "@type": "SearchAction",
         "target": {
            "@type": "EntryPoint",
            "urlTemplate": format!("{origin}/search?f=tweets&q={{search_term_string}}")
         },
         "query-input": "required name=search_term_string"
      });
   }
   value.to_string().replace('<', "\\u003c")
}

/// High-traffic public accounts linked from the homepage so crawlers discover
/// profile URLs immediately instead of waiting for the sitemap.
const HOME_PROFILES: &[&str] = &[
   "elonmusk",
   "nasa",
   "spacex",
   "openai",
   "google",
   "microsoft",
   "apple",
   "youtube",
   "bbc",
   "cnn",
   "nytimes",
   "reuters",
   "POTUS",
   "WhiteHouse",
   "UN",
   "WHO",
   "MrBeast",
   "MKBHD",
   "lexfridman",
   "natgeo",
   "espn",
   "nba",
   "nfl",
   "github",
   "rustlang",
   "wikipedia",
];

/// Wallets that keep the instance running, shown on the About page.
const DONATION_ADDRESSES: &[(&str, &str)] = &[
   ("BTC", "bc1qtm4rep7kyp2p28hlkfktpnd0j7uew47vnt2mev"),
   ("LTC", "ltc1q9xlaysse0mpfwf025esd69kt9zu3md22gh23du"),
   ("ETH", "0x6abA18D203520c8F90ca63eE7426a7bC345D98e6"),
   ("SOL", "E5ekoiauCR8yiNp451dmuPzhUxo84P5x3m9WJBK5kxZe"),
   ("XRP", "r3jYXNdMk2Vz5hXhKCKE9re8uz93JQFG1r"),
   ("DOGE", "DSBq5jRWkiwmEh1G7zBwmQDgRkvRr61fmb"),
   (
      "XMR",
      "85CTwq5wGjWZw5GgzgwZPrHyZxpLXMK5oZSSSk5j4x9w1bpqzisaWAUZYaAPfh6rP2MZJcaFqF1XmEzkw6YCqJSS2Txu6Z8",
   ),
];

/// The pages teapawt serves itself rather than fetching from X.
pub fn router() -> Router<AppState> {
   Router::new()
      .route("/", get(home))
      .route("/pool-counts", get(pool_counts))
      .route("/about", get(about))
      .route("/contact", get(contact))
      .route("/support", get(|| async { Redirect::to("/contact") }))
      .route("/help", get(|| async { Redirect::to("/about") }))
}

async fn pool_counts(State(state): State<AppState>) -> impl IntoResponse {
   use axum::{
      Json,
      http::StatusCode,
   };
   match state.accounts.stats().await {
      Ok(stats) => {
         (
            StatusCode::OK,
            [(header::CACHE_CONTROL, "public, max-age=60")],
            Json(serde_json::json!({
               "search": stats.search,
               "search_pass": stats.search_pass,
               "view": stats.view,
               "view_clean": stats.view_clean,
               "view_pass": stats.view_pass,
               "ct0_dead": stats.ct0_dead,
               "rejected": stats.rejected,
               "total": stats.total,
            })),
         )
            .into_response()
      },
      Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
   }
}

fn account_counter(stats: Option<Stats>) -> maud::Markup {
   html! {
       section class="pool-counter" aria-label="Account inventory" {
           @if let Some(stats) = stats {
               a class="pool-counter-total" href="/import" title="View account details" {
                   (format_with_commas(stats.total)) " accounts"
               }
               @if stats.search > 0 {
                   span title="Public search pool" { (format_with_commas(stats.search)) " search" }
               }
               @if stats.search_pass > 0 {
                   span title="Search Pass search pool" { (format_with_commas(stats.search_pass)) " search-pass" }
               }
               span title="Public view pool" { (format_with_commas(stats.view)) " view" }
               span title="Non-suspended accounts in the public view pool" { (format_with_commas(stats.view_clean)) " view-clean" }
               @if stats.view_pass > 0 {
                   span title="Non-suspended accounts in the Search Pass view pool" { (format_with_commas(stats.view_pass)) " view-pass" }
               }
           } @else {
               a href="/import" { "Account stats" }
           }
       }
   }
}

async fn contact(State(state): State<AppState>, jar: CookieJar) -> impl IntoResponse {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let (_, host) = request_host(&state.config);
   let title = format!("Contact {host}");
   let description =
      format!("Contact {host} about custom search limits, support or a past donation.");
   let price = crate::donations::format_usd(state.passes.price_cents());
   let content = crate::views::contact::render_contact(&state.config.contact, &price);
   let markup = PageLayout::new(&state.config, &title, content)
      .description(&description)
      .prefs(&prefs)
      .referer("/contact")
      .render();
   Html(markup.into_string())
}

async fn home(State(state): State<AppState>, jar: CookieJar, headers: HeaderMap) -> Response {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let firefox = headers
      .get(header::USER_AGENT)
      .and_then(|value| value.to_str().ok())
      .is_some_and(crate::views::preferences::is_firefox);
   let warning_hidden = jar
      .get("hideFirefoxWarning")
      .is_some_and(|cookie| cookie.value() == "on");
   let search_access = state.search_gate.access(None);
   let browser_maintenance = search_access.mode == SearchGateMode::BrowserMaintenance;
   let admin_maintenance = search_access.mode == SearchGateMode::AdminOnly;
   let search_paused =
      admin_maintenance || (browser_maintenance && !state.config.turnstile.configured());
   let paid_search_only = search_access.mode == SearchGateMode::PassOnly
      || (browser_maintenance && !search_access.maintenance_public_search);
   let public_search = !paid_search_only && !search_paused;
   let hub = html! {
       section class="landing-hub" aria-label="Popular profiles" {
           h2 { "Browse public profiles" }
           ul class="landing-hub-list" {
               @for handle in HOME_PROFILES {
                   li {
                       a href=(format!("/{handle}")) { "@" (handle) }
                   }
               }
           }
           p class="landing-hub-more" {
               a href="/explore" { "Explore" }
               " · "
               a href="/timeline" { "Timelines" }
               " · "
               a href="/api" { "API docs" }
               " · "
               a href="/about" { "About" }
               " · "
               a href="/contact" { "Contact" }
               " · "
               a href="/sitemap.xml" { "Sitemap" }
           }
       }
   };
   let (origin, host) = request_host(&state.config);
   let (progress, counts) = tokio::join!(
      crate::donations::month_progress(&state.donations, state.config.donations.goal_cents),
      state.accounts.stats(),
   );
   let firefox_note = (firefox && !prefs.proxy_media && !warning_hidden)
      .then(|| crate::views::preferences::firefox_media_warning(false));
   // The settings in force, which an operator changes while the site runs.
   let gate = state.gate.settings();
   let flood_share = gate
      .automatic
      .then(|| state.gate.flood_share(crate::pressure::now()))
      .flatten();
   let gate_active_globally = gate.enabled
      && state.config.turnstile.configured()
      && (gate.gates_everyone() || flood_share.is_some());
   let gate_note = gate_active_globally.then(|| {
      let check_minutes = (gate.pass_minutes > 0).then_some(gate.pass_minutes);
      crate::views::anti_ddos::gate_notice(check_minutes)
   });
   let edge_note = gate
      .cloudflare_turnstile
      .then(crate::views::anti_ddos::edge_turnstile_notice);
   let price = crate::donations::format_usd(state.passes.price_cents());
   let public_source = public_search.then(|| search_access.public_source());
   let notice = Some(html! {
       (donate_view::donate_drive_banner(&progress))
       (maintenance_notice(search_access, search_paused))
       @if let Some(edge_note) = edge_note { (edge_note) }
       @if let Some(gate_note) = gate_note { (gate_note) }
       @if let Some(firefox_note) = firefox_note { (firefox_note) }
   });
   let below = html! {
       (account_counter(counts.ok()))
       (search_tiers(&price, super::pass::customer_market(&state), public_source))
       (hub)
   };
   let content =
      search_view::render_search_page(notice, Some(below), paid_search_only, search_paused);
   let title = format!("{host} — Nitter replacement");
   let description = home_description(&host);
   let json_ld = home_json_ld(&origin, &host, public_search);
   let head = html! {
       meta property="og:type" content="website";
       script type="application/ld+json" {
           (PreEscaped(json_ld))
       }
   };

   let markup = PageLayout::new(&state.config, &title, content)
      .description(&description)
      .prefs(&prefs)
      .referer("/")
      .head_extra(&head)
      .render();
   let mut response = Html(markup.into_string()).into_response();
   // Notices and preferences depend on cookies, User-Agent, and gate state, so a
   // shared or CDN cache must not store one visitor's copy for everyone else.
   no_store(response.headers_mut());
   response
}

/// Only the live gate can put a maintenance notice on the landing page.
fn maintenance_notice(access: SearchAccess, paused: bool) -> maud::Markup {
   let guarded = access.mode == SearchGateMode::BrowserMaintenance;
   html! {
       @if paused || guarded || access.api_maintenance {
           aside class="home-announce" role="status" {
               strong { "Maintenance" }
               p {
                   @if paused {
                       "Browser search is temporarily paused. "
                   } @else if guarded {
                       "Browser search requires verification. "
                       @if !access.maintenance_public_search {
                           "An active Search Pass is required. "
                       }
                   }
                   @if access.api_maintenance {
                       "API and WebSocket access is paused. "
                   } @else if guarded {
                       "API and WebSocket search require an approved key. "
                   } @else if paused {
                       "API search is paused for customers. "
                   }
                   @if guarded || paused { "Search RSS and agent search are paused. " }
                   a href="/api" { "API status" }
               }
           }
       }
   }
}

fn tier_rates(rates: Allowances, prefix: &str) -> maud::Markup {
   html! {
       @for group in Group::ALL {
           @let rate = rates.get(group);
           strong {
               span { (if group == Group::Browser { "Browser" } else { "API / WS" }) }
               span {
                   (prefix) (format_with_commas(rate.minute as i64)) "/min · "
                   (prefix) (format_with_commas(rate.hour as i64)) "/hour"
               }
           }
       }
   }
}

/// Public plan information only: the signed-in allowance lives on the
/// uncached pass page. Both prices and rates come from the live checkout.
fn search_tiers(price: &str, market: Market, public: Option<SearchSource>) -> maud::Markup {
   let limits = market.settings;
   let extra = limits.increment();
   html! {
       section class="home-tiers" aria-labelledby="search-plans-title" {
           div class="home-tiers-heading" {
               h2 id="search-plans-title" { "Search plans & limits" }
               a href="/search-pass#search-limits" { "Usage & upgrades →" }
           }
           div class="home-tiers-grid" {
               div {
                   h3 { a href="/search-pass" { "Search Pass" } " · " (price) "/month" }
                   (tier_rates(limits.rates(0), ""))
                   p { "Ad-free browsing and API access. Browser and API limits are separate." }
               }
               div {
                   h3 {
                       "Search Boost"
                       @if limits.sell_boost { " · " (crate::donations::format_usd(market.unit_cents())) "/pack" }
                   }
                   (tier_rates(extra, "+"))
                   @if limits.sell_boost {
                       p {
                           a href="/search-pass#search-limits" { "Add packs to your pass" }
                           " for " (BOOST_DAYS) " active pass days each. No auto-renewal."
                           @if limits.full_price_at > 0 { " Prices rise with demand." }
                       }
                   } @else {
                       p { "New pack sales are paused. Existing packs still work." }
                   }
               }
           }
           p {
               @if let Some(source) = public {
                   @let rates = limits.public_rates(source).browser;
                   strong {
                       "Free browser search: " (format_with_commas(rates.minute as i64)) "/min · "
                       (format_with_commas(rates.hour as i64)) "/hour per IP. "
                   }
                   @if source == SearchSource::Degraded {
                       "Free results are cached or limited community posts. Search Pass holders get live search. "
                   }
               }
               "Each search page counts once, including infinite scroll. Cached Quotes pages and "
               a href="/api#community-search" { "community-only Search Pass API reads" }
               " don’t count. WebSocket, RSS and agents share API limits. "
               @if limits.share_pass_ip { "Separate passes on one IP don’t stack." }
           }
           p class="home-tiers-contact" { (higher_search_limits()) }
       }
   }
}

async fn about(State(state): State<AppState>, jar: CookieJar) -> impl IntoResponse {
   let prefs = Prefs::from_cookies(&jar, &state.config);
   let (_, host) = request_host(&state.config);
   let title = format!("About {host}");
   let description = about_description(&host);
   let mirrors = mirror_hosts(&host);
   let head = html! {
       meta property="og:type" content="website";
   };
   let content = html! {
       div class="overlay-panel" {
           h1 { "About " (host) }

           p {
               strong { (host) }
               " is a public Nitter replacement — a privacy-focused Twitter/X frontend. "
               "nitter.net shut down; this instance is meant as a drop-in successor. "
               "Same URL style ("
               code { "/username" }
               ", "
               code { "/username/status/id" }
               "), no JavaScript required, and Twitter never sees your IP or fingerprint. "
               "Also available at "
               @for (i, mirror) in mirrors.iter().enumerate() {
                   @if i > 0 { ", " }
                   a href=(format!("https://{mirror}/")) { (*mirror) }
               }
               "."
           }

           p {
               "This site runs "
               a href="https://github.com/4cuck/teapawt" { "teapawt" }
               ", a privacy-focused Twitter/X frontend."
           }

           ul {
               @if state.ads.settings().enabled {
                   li { "Normally ad-free (currently testing temporary non-intrusive ads; Search Pass holders browse ad-free)" }
               } @else {
                   li { "No third-party JavaScript or ads" }
               }
               li { "All requests go through the backend, client never talks to Twitter" }
               li { "Prevents Twitter from tracking your IP or JavaScript fingerprint" }
               li { "Uses Twitter's unofficial API (no developer account required)" }
               li { "Lightweight" }
               li { "RSS feeds" }
               li {
                   a href="/api" { "JSON API" }
                   " for search, profiles, and posts (search pass)"
               }
               li { "Themes" }
               li { "Mobile support (responsive design)" }
               li { "AGPLv3 licensed, no proprietary instances permitted" }
           }

           h2 { "Why use teapawt?" }

           p {
               "It's impossible to use Twitter without JavaScript enabled, and as of 2024 you need to sign up. "
               "For privacy-minded folks, preventing JavaScript analytics and IP-based tracking is important, "
               "but apart from using a VPN and uBlock/uMatrix, it's impossible. Despite being behind a VPN and "
               "using heavy-duty adblockers, you can get accurately tracked with your "
               a href="https://restoreprivacy.com/browser-fingerprinting/" { "browser's fingerprint" }
               ", "
               a href="https://noscriptfingerprint.com/" { "no JavaScript required" }
               ". This all became particularly important after Twitter "
               a href="https://www.eff.org/deeplinks/2020/04/twitter-removes-privacy-option-and-shows-why-we-need-strong-privacy-laws" { "removed the ability" }
               " for users to control whether their data gets sent to advertisers."
           }

           p {
               "Using an instance of teapawt (hosted on a VPS for example), you can browse Twitter without "
               "JavaScript while retaining your privacy. In addition to respecting your privacy, teapawt is on "
               "average around 15 times lighter than Twitter, and in most cases serves pages faster "
               "(eg. timelines load 2-4x faster)."
           }

           h2 { "Donate" }
           p {
               "Running a public instance costs money for servers, bandwidth and the accounts "
               "and exits that keep it working. "
               a href="/donate" { "Donate by card, crypto, or LZT Market" }
               ". Nothing is required."
           }
           ul class="donate-list" {
               @for &(coin, address) in DONATION_ADDRESSES {
                   li {
                       strong { (coin) }
                       code { (address) }
                   }
               }
           }

           h2 { "Contact" }
           p {
               "Support, broken pages, or a search pass for a past donation: see the "
               a href="/contact" { "contact page" } "."
           }

           h2 { "Instance info" }
           p {
               "Version: teapawt " (env!("CARGO_PKG_VERSION"))
           }
       }
   };

   let markup = PageLayout::new(&state.config, &title, content)
      .description(&description)
      .prefs(&prefs)
      .referer("/about")
      .head_extra(&head)
      .render();
   Html(markup.into_string())
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::search_gate::SearchGate;

   #[test]
   fn mirror_lists_exclude_current_apex_and_www_host() {
      for (host, excluded) in [
         ("www.teapawt.org", "teapawt.org"),
         ("teapawt.org", "teapawt.org"),
         ("nitter.cf", "nitter.cf"),
         ("www.nitter.cf:443", "nitter.cf"),
      ] {
         assert!(!mirror_hosts(host).contains(&excluded), "{host}");
         let json_ld = home_json_ld(&format!("https://{host}"), host, true);
         assert!(
            !json_ld.contains(&format!("\"https://{excluded}\"")),
            "{host}"
         );
         assert!(json_ld.contains("SearchAction"));
         let no_search = home_json_ld(&format!("https://{host}"), host, false);
         assert!(!no_search.contains("SearchAction"));
      }
   }

   #[test]
   fn homepage_shows_the_inventory_total_and_pool_counts() {
      let stats = Stats {
         total: 15_000,
         search: 90,
         search_pass: 2_977,
         view: 9_842,
         view_clean: 1_682,
         view_pass: 244,
         ..Stats::default()
      };
      let html = account_counter(Some(stats)).into_string();
      for text in [
         "15,000 accounts",
         "90 search",
         "2,977 search-pass",
         "9,842 view",
         "1,682 view-clean",
         "244 view-pass",
         "href=\"/import\"",
      ] {
         assert!(html.contains(text), "{text}");
      }

      let unavailable = account_counter(None).into_string();
      assert!(unavailable.contains("href=\"/import\""));
      assert!(!unavailable.contains("0 accounts"));
   }

   #[test]
   fn front_page_shows_the_standard_and_boost_allowances_and_contact_link() {
      let market = Market {
         buyers:   0,
         settings: Default::default(),
      };
      let html = search_tiers("$6.70", market, None).into_string();
      assert!(html.contains("href=\"/search-pass\""));
      assert!(html.contains("$6.70/month"));
      assert!(html.contains("Browser"));
      assert!(html.contains("API / WS"));
      assert!(html.contains("60/min · 240/hour"));
      assert!(html.contains("+60/min · +240/hour"));
      assert!(html.contains("30/min · 120/hour"));
      assert!(html.contains("+30/min · +120/hour"));
      assert!(html.contains("$5.99/pack"));
      assert!(html.contains("Add packs to your pass"));
      assert!(html.contains("Prices rise with demand"));
      assert!(html.contains("Need a lot more?"));
      assert!(html.contains("href=\"https://nitter.cf/contact\""));
      assert!(html.contains("Contact me personally"));
      assert!(!html.contains("Free browser search"));
      assert!(!html.to_lowercase().contains("maintenance"));
      let live = search_tiers("$6.70", market, Some(SearchSource::Live)).into_string();
      assert!(live.contains("Free browser search: 15/min · 30/hour per IP"));
   }

   #[tokio::test]
   async fn notices_follow_only_active_maintenance() {
      let gate = SearchGate::for_tests(SearchGateMode::BrowserMaintenance);
      gate.set_maintenance_cache_only(true).await.unwrap();
      let notice = || maintenance_notice(gate.access(None), false).into_string();
      assert!(notice().contains("Browser search requires verification"));
      for mode in [
         SearchGateMode::Off,
         SearchGateMode::PassOnly,
         SearchGateMode::Turnstile,
      ] {
         gate.save(mode).await.unwrap();
         assert!(notice().is_empty());
         let market = Market {
            buyers:   0,
            settings: Default::default(),
         };
         let public = gate
            .status()
            .public_search_enabled()
            .then(|| gate.access(None).public_source());
         let plans = search_tiers("$6.70", market, public).into_string();
         assert_eq!(
            plans.contains("limited community posts"),
            mode != SearchGateMode::PassOnly
         );
         assert_eq!(
            plans.contains("300/min · 3,600/hour per IP"),
            public.is_some()
         );
         assert!(!plans.to_lowercase().contains("maintenance"));
      }
      gate.set_api_maintenance(true).await.unwrap();
      assert!(notice().contains("API and WebSocket access is paused"));
      assert!(!notice().contains("Browser search"));
   }

   #[test]
   fn front_page_reflects_live_rates_and_paused_boost_sales() {
      let mut market = Market {
         buyers:   25,
         settings: Default::default(),
      };
      market.settings.standard.hour = 150;
      market.settings.boost.minute = 90;
      market.settings.browser_standard.minute = 56;
      market.settings.browser_boost.hour = 560;
      market.settings.boost_price_cents = 1295;
      market.settings.public.minute = 83;
      market.settings.public.hour = 480;
      market.settings.public_degraded.hour = 5000;
      let html = search_tiers("$15", market, Some(SearchSource::Live)).into_string();
      assert!(html.contains("30/min · 150/hour"));
      assert!(html.contains("+60/min · +90/hour"));
      assert!(html.contains("56/min · 240/hour"));
      assert!(html.contains("+64/min · +320/hour"));
      assert!(html.contains("Free browser search: 83/min · 480/hour per IP"));
      assert!(!html.contains("limited community posts"));
      assert!(html.contains("$12.95/pack"));
      assert!(html.contains("$15/month"));
      let degraded = search_tiers("$15", market, Some(SearchSource::Degraded)).into_string();
      assert!(degraded.contains("Free browser search: 300/min · 5,000/hour per IP"));
      assert!(!degraded.contains("83/min"));
      assert!(degraded.contains("30/min · 150/hour"));
      market.settings.sell_boost = false;
      market.settings.share_pass_ip = false;
      let paused = search_tiers("$15", market, None).into_string();
      assert!(paused.contains("New pack sales are paused"));
      assert!(!paused.contains("$12.95/pack"));
      assert!(!paused.contains("one IP"));
   }
}
