//! Search pass pages: purchase, account (with the admin's issuing card),
//! checkout return, login and recovery.

use maud::{
   Markup,
   html,
};

use crate::{
   config::SearchGateMode,
   donations::format_usd,
   passes::{
      BOOST_DAYS,
      DAY,
      limits::{
         Allowances,
         BoostStatus,
         Group,
         Market,
         SearchOverride,
         Tier,
      },
   },
};

/// Payment methods this instance has keys for.
pub struct Methods {
   pub card:         bool,
   pub paygate_card: bool,
   pub crypto:       bool,
   pub lzt:          bool,
}

impl Methods {
   pub(crate) const fn any(&self) -> bool {
      self.card || self.paygate_card || self.crypto || self.lzt
   }
}

#[derive(Clone, Copy)]
pub enum Tone {
   Good,
   Bad,
   Info,
}

impl Tone {
   const fn class(self) -> &'static str {
      match self {
         Self::Good => "pass-notice is-good",
         Self::Bad => "pass-notice is-bad",
         Self::Info => "pass-notice is-info",
      }
   }
}

/// A one-line message at the top of a page.
#[derive(Clone, Copy)]
pub struct Notice {
   pub tone: Tone,
   pub text: &'static str,
}

pub struct BuyPage<'a> {
   pub price:           &'a str,
   pub market:          Market,
   pub methods:         &'a Methods,
   pub mail:            bool,
   pub max_addresses:   usize,
   pub search_gate:     SearchGateMode,
   pub api_maintenance: bool,
   pub notice:          Option<Notice>,
}

pub struct AccountPage<'a> {
   pub account_id:              i64,
   pub username:                &'a str,
   pub email:                   &'a str,
   pub paid_until:              &'a str,
   pub active:                  bool,
   pub renews:                  bool,
   pub card:                    bool,
   pub addresses:               &'a [String],
   pub current:                 Option<&'a str>,
   pub max_addresses:           usize,
   pub keys:                    &'a [String],
   pub max_keys:                usize,
   pub price:                   &'a str,
   pub market:                  Market,
   pub search_override:         Option<SearchOverride>,
   pub usage:                   Allowances,
   pub boost:                   BoostStatus,
   pub methods:                 &'a Methods,
   pub search_gate:             SearchGateMode,
   pub api_maintenance:         bool,
   pub maintenance_api_allowed: bool,
   pub mail:                    bool,
   pub notice:                  Option<Notice>,
   /// Set only for the admin account.
   pub admin:                   Option<Admin<'a>>,
}

pub struct Admin<'a> {
   pub default_days:        i64,
   pub max_days:            i64,
   pub issued:              Option<&'a Issued<'a>>,
   pub search_gate:         &'a crate::search_gate::SearchGateStatus,
   pub public_search_count: usize,
   pub pass_search_count:   usize,
}

/// A pass the admin just issued. `password` is `None` when an existing pass
/// on that email was extended and keeps its login.
pub struct Issued<'a> {
   pub username:   &'a str,
   pub password:   Option<&'a str>,
   pub paid_until: &'a str,
   pub days:       i64,
   pub origin:     &'a str,
}

/// What the page after checkout says.
pub enum Return<'a> {
   Waiting,
   Issued {
      username:   &'a str,
      password:   &'a str,
      paid_until: &'a str,
      emailed:    Option<&'a str>,
   },
   SignedIn {
      username:   &'a str,
      paid_until: &'a str,
   },
   Renewed {
      paid_until: &'a str,
   },
   Boosted {
      packs: i16,
   },
   Emailed {
      to: &'a str,
   },
   OtherBrowser,
   Unknown,
}

// ---------------------------------------------------------------------------
// Building blocks

fn shell(narrow: bool, body: Markup) -> Markup {
   let class = if narrow {
      "pass-page is-narrow"
   } else {
      "pass-page"
   };
   html! { div class=(class) { (body) } }
}

fn notice(notice: Option<Notice>) -> Markup {
   html! {
       @if let Some(notice) = notice {
           p class=(notice.tone.class()) role="status" { (notice.text) }
       }
   }
}

/// A one-button form.
fn action(path: &str, class: &str, label: &str) -> Markup {
   html! {
       form method="post" action=(path) {
           button type="submit" class=(class) { (label) }
       }
   }
}

#[derive(Default)]
struct Card<'a> {
   title: &'a str,
   class: &'a str,
   hint:  Option<Markup>,
   /// Right side of the header: a count, a tag or a single button.
   aside: Option<Markup>,
}

impl Card<'_> {
   fn wrap(self, body: Markup) -> Markup {
      html! {
          section class={ "pass-card " (self.class) } {
              header class="pass-card-head" {
                  div {
                      h2 { (self.title) }
                      @if let Some(hint) = self.hint { p class="pass-hint" { (hint) } }
                  }
                  @if let Some(aside) = self.aside { (aside) }
              }
              (body)
          }
      }
   }
}

fn optional_label(id: &str, text: &str) -> Markup {
   html! { label for=(id) { (text) " " span class="pass-optional" { "optional" } } }
}

enum Purchase {
   Pass { renews: bool },
   Boost,
}

fn methods_form(methods: &Methods, price: &str, purchase: Purchase) -> Markup {
   let stripe_shown = methods.card && !matches!(purchase, Purchase::Pass { renews: true });
   let both_cards = stripe_shown && methods.paygate_card;
   let tiles = [
      (
         stripe_shown,
         "stripe",
         if both_cards { "Card (Stripe)" } else { "Card" },
         format!("{price} a month, renews"),
      ),
      (
         methods.paygate_card,
         "paygate_card",
         if both_cards {
            "PayPal / Card (PayGate)"
         } else {
            "PayPal / Card"
         },
         "One month · PayPal, Apple/Google Pay".to_owned(),
      ),
      (
         methods.crypto,
         "paygate_crypto",
         "Crypto",
         "One month · BTC, SOL, XMR, USDC…".to_owned(),
      ),
      (methods.lzt, "lzt", "LZT Market", "One month".to_owned()),
   ];
   html! {
       div class="pass-methods" {
           @for (_, provider, name, terms) in tiles.iter().filter(|tile| tile.0) {
               button type="submit" class="pass-method" name="provider" value=(provider) {
                   strong { (name) }
                   @if matches!(purchase, Purchase::Boost) {
                       span { "One-time payment" }
                   } @else {
                       span { (terms) }
                   }
               }
           }
       }
   }
}

fn login_box(username: &str, password: &str) -> Markup {
   html! {
       dl class="pass-login" {
           dt { "Username" }
           dd { code { (username) } }
           dt { "Password" }
           dd { code { (password) } }
       }
   }
}

// ---------------------------------------------------------------------------
// Purchase

pub fn render_buy(page: &BuyPage<'_>) -> Markup {
   let limits = page.market.settings;
   let checkout = Card {
      title: "Get a pass",
      hint: Some(html! {
          "Stripe card renews every month until you stop it (card-only, no PayPal). "
          "Use PayGate for PayPal, Apple Pay, Google Pay, one-time card, or crypto. "
          "PayGate and LZT Market pay for one month at a time."
      }),
      ..Card::default()
   }
   .wrap(html! {
       form class="pass-stack" method="post" action="/search-pass/buy" {
           @if page.mail {
               div class="pass-field" {
                   (optional_label("pass-email", "Email"))
                   input id="pass-email" name="email" type="email" autocomplete="email"
                       maxlength="254" placeholder="you@example.com";
                   p class="pass-hint" { "Your login is sent there in case you lose it. Leave it empty to buy anonymously." }
               }
           }
           (methods_form(page.methods, page.price, Purchase::Pass { renews: false }))
           p class="pass-hint" {
               "Anonymous passes live in this browser's cookies. The login is shown once after payment, "
               "so do not block cookies for this site."
           }
       }
   });

   let (hero_title, hero_lede, perk_title, perk_desc) = match page.search_gate {
      _ if page.api_maintenance => {
         (
            "Search Pass during API maintenance",
            "The JSON API and WebSocket are temporarily unavailable to customers.",
            "Browser access",
            "Browser search follows the current search settings. Check /api before buying a pass \
             for programmatic access.",
         )
      },
      SearchGateMode::PassOnly => {
         (
            "Search X with a Search Pass",
            "Search in your browser, read RSS feeds and use the JSON API with one pass.",
            "Web search",
            "Search posts, media, users, lists, profiles, quotes, and search RSS directly in this \
             browser.",
         )
      },
      SearchGateMode::BrowserMaintenance => {
         (
            "Search Pass during maintenance",
            "Use the dedicated Search Pass pool for browser search after Turnstile, plus full \
             access to non-search JSON API endpoints. Search RSS and agent search are paused.",
            "10-minute verification",
            "Signed-in Search Pass holders can search for 10 minutes after completing Turnstile.",
         )
      },
      SearchGateMode::AdminOnly => {
         (
            "Search Pass during maintenance",
            "Search is temporarily paused during maintenance. Your Search Pass still unlocks all \
             non-search JSON API endpoints (profiles, posts, lists, communities, and follows) and \
             ad-free browsing.",
            "Non-search API active",
            "Profile, post, list, community, and follow API endpoints work normally during search \
             maintenance.",
         )
      },
      SearchGateMode::Off | SearchGateMode::Turnstile => {
         (
            "Search in your browser and through the API",
            "One pass for ad-free browsing, search RSS, the JSON API and WebSocket.",
            "Browser search",
            "Search posts, profiles, people, lists and media.",
         )
      },
   };

   let search_maintenance = matches!(
      page.search_gate,
      SearchGateMode::BrowserMaintenance | SearchGateMode::AdminOnly
   );

   shell(false, html! {
       section class="pass-hero" {
           span class="pass-eyebrow" { "Search pass" }
           h1 { (hero_title) }
           p class="pass-lede" { (hero_lede) }
           p class="pass-price" { strong { (page.price) } span { "a month" } }
           p id="search-limits" class="pass-hint" {
               "Standard limits: " strong { (rate_label(limits.rates(0))) }
               ". The two allowances are separate. WebSocket, RSS and agent searches count toward API usage. "
               a href="/api#community-search" { "Community-only API search" } " uses no quota."
           }
           @if limits.share_pass_ip {
               (network_notice())
           }
           @if limits.sell_boost && page.methods.any() {
               @let extra = limits.increment();
               p class="pass-hint" {
                   "Need more? " a href="/search-pass/login" { "Sign in" }
                   " to add Search Boost packs. Each adds "
                   strong { (rate_label(extra)) }
                   " for " (BOOST_DAYS) " active pass days. "
                   (pack_price(page.market))
               }
           }
           p class="pass-hint" { (super::contact::higher_search_limits()) }
       }
       ul class="pass-perks" {
           li {
               strong { (perk_title) }
               span { (perk_desc) }
           }
           @if !search_maintenance {
               li {
                   strong { "Feed readers" }
                   span {
                       "Add your API key to a feed's address and it loads in any reader, with no cookies or checks. "
                       "Or whitelist up to " (page.max_addresses) " IP addresses."
                   }
               }
           }
           li {
               strong { "JSON API" }
               span {
                   a href="/api" { "/api" }
                   @if page.api_maintenance {
                       " is in maintenance, including WebSocket reads and search."
                   } @else if page.search_gate == SearchGateMode::BrowserMaintenance {
                       " supports all reads over HTTP and WebSocket. Search on either requires an approved account's API key."
                   } @else if page.search_gate == SearchGateMode::AdminOnly {
                       " supports profiles, posts, replies, lists, communities, and follows. HTTP and WebSocket search are paused for customers."
                   } @else {
                       " returns compact JSON. All Search Pass data endpoints work over HTTP and WebSocket."
                   }
               }
           }
           li {
               strong { "Ad-free browsing" }
               span { "Signed-in Search Pass holders browse completely ad-free while temporary ads are being tested." }
           }
           li {
               strong { "No sign-up" }
               span { "Pay and get a username and password. This browser stays signed in." }
           }
       }
       (notice(page.notice))
       @if page.methods.any() {
           (checkout)
       } @else {
           p class="pass-notice is-info" { "Payments are not set up on this instance." }
       }
       p class="pass-foot" {
           "Already have a pass? "
           a href="/search-pass/login" { "Log in" }
           " · "
           a href="/search-pass/forgot" { "Forgot your login?" }
       }
   })
}

// ---------------------------------------------------------------------------
// Account

pub fn render_account(page: &AccountPage<'_>) -> Markup {
   let blocks = [
      Some(status(page)),
      Some(search_limits(page)),
      page.admin.as_ref().map(admin_search_gate_card),
      page.admin.as_ref().map(admin_card),
      page.admin.is_none().then(|| add_time(page)),
      Some(addresses(page)),
      Some(api_keys(page)),
      page.mail.then(|| recovery_email(page)),
      Some(password_card()),
   ];
   shell(false, html! {
       (notice(page.notice))
       @for block in blocks.into_iter().flatten() { (block) }
   })
}

fn rate_label(rates: Allowances) -> String {
   format!(
      "Browser {}/min, {}/hr · API {}/min, {}/hr",
      rates.browser.minute, rates.browser.hour, rates.api.minute, rates.api.hour
   )
}

fn remaining(seconds: i64) -> String {
   if seconds >= DAY {
      format!("{}d {}h", seconds / DAY, seconds.rem_euclid(DAY) / 3600)
   } else if seconds >= 3600 {
      format!("{}h {}m", seconds / 3600, seconds.rem_euclid(3600) / 60)
   } else {
      format!("{}m", (seconds + 59) / 60)
   }
}

fn network_notice() -> Markup {
   html! {
       p class="pass-hint" {
           "Passes on the same IP (IPv6 /64) share a network limit. Buying separate passes won’t add their limits together."
       }
   }
}

fn pack_price(market: Market) -> Markup {
   let ceiling = market.settings.boost_price_cents;
   html! {
       strong { (format_usd(market.unit_cents())) " per pack" }
       @if market.settings.full_price_at == 0 {
           "."
       } @else {
           " now. Prices rise with the number of active Boost customers, up to "
           (format_usd(ceiling)) " per pack. Your total is fixed at checkout."
       }
   }
}

fn boost_form(page: &AccountPage<'_>) -> Markup {
   let market = page.market;
   let limits = market.settings;
   let extra = limits.increment();
   let owned = page.boost.packs;
   if owned >= limits.max_packs {
      return html! { p class="pass-hint" { "You’re at the self-service pack limit." } };
   }
   html! {
       form class="pass-stack pass-boost" method="post" action="/search-pass/boost" {
           div {
               h2 { "Add Search Boost" }
               p class="pass-hint" {
                   "Each pack adds " strong { (rate_label(extra)) }
                   " for " (BOOST_DAYS) " active pass days. " (pack_price(market))
               }
           }
           fieldset class="pass-pack-options" {
               legend { "Packs to add · one-time price · new limits" }
               div id="boost-packs" {
                   @for quote in market.quotes(page.account_id, owned) {
                       label {
                           input type="radio" name="boost" required checked[quote.packs == 1] value=(quote.offer());
                           span {
                               strong {
                                   (quote.packs) (if quote.packs == 1 { " pack" } else { " packs" })
                                   " · " (format_usd(quote.cents))
                               }
                               @for group in Group::ALL {
                                   @let cap = quote.total.get(group);
                                   span { (group.label()) " " (cap.minute) "/min, " (cap.hour) "/hr" }
                               }
                           }
                       }
                   }
               }
           }
           p class="pass-hint" {
               "Packs pause if your pass expires. They never auto-renew, extend your pass or reset usage."
               @if owned > 0 { " Your existing packs keep their own end dates." }
           }
           (methods_form(page.methods, "", Purchase::Boost))
       }
   }
}

fn search_limits(page: &AccountPage<'_>) -> Markup {
   let limits = page.market.settings;
   let (tier, rates) = limits.for_pass(page.boost.packs, page.search_override);
   html! {
       section class="pass-card" id="search-limits" aria-labelledby="limits-heading" {
           header class="pass-card-head" {
               div {
                   h2 id="limits-heading" { "Search limits" }
                   p class="pass-hint" {
                       "Browser and API searches have separate limits across all devices, keys and whitelisted addresses. "
                       "HTTP API, WebSocket, RSS and agent searches share the API allowance."
                   }
               }
               @if page.active {
                   span class="pass-tag" { (tier.label()) }
               }
           }
           @if !page.active {
               p class="pass-hint" { "Standard limits: " (rate_label(limits.rates(0))) "." }
           } @else if let Some(rates) = rates {
               @for group in Group::ALL {
                   @let usage = page.usage.get(group);
                   @let cap = rates.get(group);
                   dl class="pass-facts" {
                       @for (window, used, max) in [
                           ("last minute", usage.minute, cap.minute),
                           ("last hour", usage.hour, cap.hour),
                       ] {
                           @let label = format!("{} · {window}", group.label());
                           div {
                               dt { (label) }
                               dd {
                                   (used) " / " (max) " used"
                                   @if used >= max { " · Limit reached" }
                                   meter min="0" max=(max) value=(used.min(max)) aria-label=(label) {}
                               }
                           }
                       }
                   }
               }
               p class="pass-hint" {
                   "Searches count by page, including infinite scroll. Cached Quotes pages, quota blocks and "
                   a href="/api#community-search" { "community-only API searches" } " don’t count. "
                   "Other searches count even when cached or unsuccessful. Older searches drop out after 60 seconds and 60 minutes. Refresh to update usage."
               }
           } @else {
               p class="pass-notice is-good" {
                   "No local minute or hour cap. Maintenance, service capacity and X’s own limits still apply."
               }
           }
           @if let Some(rule) = page.search_override {
               p class="pass-hint" {
                   "Your account has a custom allowance "
                   @if let Some(day) = rule.through {
                       "through " (day) " UTC."
                   } @else {
                       "with no scheduled end date."
                   }
                   " It requires an active Search Pass."
               }
           }
           @if limits.share_pass_ip && page.search_override.is_none() {
               (network_notice())
           }
           @if page.boost.packs > 0 {
               p class="pass-notice is-info" {
                   strong {
                       "Search Boost · " (page.boost.packs) (if page.boost.packs == 1 { " pack" } else { " packs" })
                   }
                   " · " (page.boost.expiring) (if page.boost.expiring == 1 { " expires in " } else { " expire in " })
                   (remaining(page.boost.next_seconds)) " of active pass time."
                   @if page.search_override.is_some() {
                       " Your custom allowance takes priority. Boost time continues while the pass is active."
                   } @else if page.active {
                       " No automatic renewal."
                   } @else {
                       " Paused until you renew your pass."
                   }
               }
           }
           @if page.admin.is_some() {
               a class="pass-link" href=(super::admin_stats::LIMITS_PATH) { "Manage search limits →" }
           } @else if page.active && page.search_override.is_none() && limits.sell_boost && page.methods.any() {
               (boost_form(page))
           }
           @if tier != Tier::Unlimited && page.admin.is_none() {
               p class="pass-hint" { (super::contact::higher_search_limits()) }
           }
       }
   }
}

fn status(page: &AccountPage<'_>) -> Markup {
   let (badge, state, until) = if page.active {
      ("pass-badge is-good", "Active", "Active until")
   } else {
      ("pass-badge is-bad", "Expired", "Ran out on")
   };
   let renewal = match (page.renews, page.card) {
      (true, _) => "Card, monthly",
      (false, true) => "Stopped",
      (false, false) => "Pay as you go",
   };
   html! {
       section class="pass-hero" {
           div class="pass-hero-top" {
               span class=(badge) { (state) }
               (action("/search-pass/logout", "pass-btn is-ghost is-small", "Log out"))
           }
           h1 { "Your search pass" }
           p class="pass-lede" { "Signed in as " strong { (page.username) } "." }
           @if page.active {
               p class="pass-hint" {
                   @if page.api_maintenance {
                       a href="/api" { "API maintenance" }
                       " is active. Customer HTTP and WebSocket requests are paused."
                   } @else if page.search_gate == SearchGateMode::BrowserMaintenance {
                       "While search maintenance is active, "
                       a href="/search" { "browser search" }
                       " requires Turnstile every 10 minutes and search RSS is paused. Non-search "
                       a href="/api" { "JSON API" }
                       " endpoints (profiles, posts, lists, communities, follows) work normally."
                   } @else if page.search_gate == SearchGateMode::AdminOnly {
                       "While search maintenance is active, search and search RSS are paused (administrators only). Non-search "
                       a href="/api" { "JSON API" }
                       " endpoints (profiles, posts, lists, communities, follows) work normally."
                   } @else {
                       a href="/api" { "JSON API" }
                       " for search, profiles, and posts."
                   }
               }
           } @else {
               p class="pass-lede" { "Add time below to use it again." }
           }
           dl class="pass-facts" {
               div { dt { (until) } dd { (page.paid_until) } }
               div { dt { "Renewal" } dd { (renewal) } }
               div { dt { "IP addresses" } dd { (page.addresses.len()) " of " (page.max_addresses) } }
           }
       }
   }
}

fn admin_search_gate_card(admin: &Admin<'_>) -> Markup {
   let gate = admin.search_gate;
   let mode_desc = match gate.mode {
      SearchGateMode::PassOnly => {
         "Paid pass only — free visitors are completely blocked from search."
      },
      SearchGateMode::Turnstile => {
         "Turnstile checkbox — free visitors solve a 5-minute checkbox; pass holders skip it."
      },
      SearchGateMode::Off => "Off — search is open to everyone without a pass or checkbox.",
      SearchGateMode::AdminOnly => {
         "Maintenance (admin only) — all web, RSS, agent, and /api/search requests are blocked \
          except authenticated administrators. Non-search /api endpoints and \
          /api/communities/search stay open for all Search Pass holders."
      },
      SearchGateMode::BrowserMaintenance => gate.browser_maintenance_detail(),
   };
   let source = if gate.saved_at.is_some() {
      "Saved in Postgres (overrides config file)."
   } else {
      "Using configuration file default."
   };
   let default_move = admin.pass_search_count.clamp(1, 10);
   Card {
      title: "Search gate",
      class: "is-admin",
      hint:  Some(html! {
          (mode_desc) " " (source) " Active pools: "
          strong { (admin.public_search_count) " public" }
          " / "
          strong { (admin.pass_search_count) " search-pass" }
          ". Also configurable on "
          a href="/admin/stats" { "/admin/stats" }
          "."
      }),
      aside: Some(html! { span class="pass-tag" { (gate.mode.label()) } }),
   }
   .wrap(html! {
       @if let Some(err) = &gate.store_error {
           p class="pass-notice is-bad" { "Could not read saved search-gate setting: " (err) }
       }
       p class="pass-hint" {
           a href={ (super::admin_stats::MAINTENANCE_PATH) "#degraded-search" } {
               "Degraded search: " (if gate.maintenance_cache_only { "On" } else { "Off" })
           }
           " · "
           a href=(super::admin_stats::MAINTENANCE_PATH) { "Configure search maintenance" }
       }
       form class="pass-inline" method="post" action="/search-pass/gate" {
           button
               type="submit"
               name="mode"
               value="pass_only"
               class=(if gate.mode == SearchGateMode::PassOnly { "pass-btn" } else { "pass-btn is-ghost" })
           {
               "Paid pass only"
           }
           button
               type="submit"
               name="mode"
               value="turnstile"
               class=(if gate.mode == SearchGateMode::Turnstile { "pass-btn" } else { "pass-btn is-ghost" })
               disabled[!gate.keys]
           {
               "Turnstile checkbox"
           }
           button
               type="submit"
               name="mode"
               value="off"
               class=(if gate.mode == SearchGateMode::Off { "pass-btn" } else { "pass-btn is-ghost" })
           {
               "Off (open)"
           }
           button
               type="submit"
               name="mode"
               value="admin_only"
               class=(if gate.mode == SearchGateMode::AdminOnly { "pass-btn" } else { "pass-btn is-ghost" })
           {
               "Maintenance (admin only)"
           }
           button
               type="submit"
               name="mode"
               value=(SearchGateMode::BrowserMaintenance.as_str())
               class=(if gate.mode == SearchGateMode::BrowserMaintenance { "pass-btn" } else { "pass-btn is-ghost" })
               disabled[!gate.keys]
           {
               (SearchGateMode::BrowserMaintenance.label())
           }
           @if gate.saved_at.is_some() {
               button type="submit" name="mode" value="reset" class="pass-btn is-ghost is-small" {
                   "Use config file"
               }
           }
       }
       form class="pass-inline" method="post" action="/search-pass/pool-move" {
           input
               id="pass-pool-move-count"
               name="count"
               type="number"
               min="1"
               max="10000"
               value=(default_move)
               aria-label="Accounts to move"
               required;
           button
               type="submit"
               name="to"
               value="search"
               class="pass-btn is-ghost"
               disabled[admin.pass_search_count == 0]
           {
               "Move → public pool"
           }
           button
               type="submit"
               name="to"
               value="search-pass"
               class="pass-btn is-ghost"
               disabled[admin.public_search_count == 0]
           {
               "Move → search-pass"
           }
       }
   })
}

fn admin_card(admin: &Admin<'_>) -> Markup {
   Card {
      title: "Issue a pass",
      class: "is-admin",
      hint:  Some(html! {
          "With an email that already has a pass, the days are added to it. "
          "Otherwise a new username and password are made."
      }),
      aside: Some(html! { span class="pass-tag" { "Admin" } }),
   }
   .wrap(html! {
       @if let Some(issued) = admin.issued { (issued_box(issued)) }
       form class="pass-grid" method="post" action="/search-pass/grant" autocomplete="off" {
           div class="pass-field" {
               (optional_label("grant-email", "Donor email"))
               input id="grant-email" name="email" type="email" maxlength="254"
                   placeholder="donor@example.com";
           }
           div class="pass-field" {
               label for="grant-days" { "Days" }
               input id="grant-days" name="days" type="number" min="1" max=(admin.max_days)
                   value=(admin.default_days) required;
           }
           button type="submit" { "Issue pass" }
       }
   })
}

fn issued_box(issued: &Issued<'_>) -> Markup {
   html! {
       div class="pass-issued" {
           @if let Some(password) = issued.password {
               p { strong { "New pass, " (issued.days) " days." } " Send them this. The password is shown only here." }
               pre class="pass-copy" {
                   "Search pass for " (issued.origin) "\n"
                   "Username: " (issued.username) "\n"
                   "Password: " (password) "\n"
                   "Sign in at " (issued.origin) "/search-pass/login"
               }
           } @else {
               p {
                   strong { "Added " (issued.days) " days" }
                   " to " code { (issued.username) } ", the pass already on that email. Its password still works."
               }
           }
           p class="pass-hint" { "Runs until " (issued.paid_until) "." }
       }
   }
}

fn add_time(page: &AccountPage<'_>) -> Markup {
   let hint = if page.renews {
      "Your Stripe card renews this pass every month. PayGate (PayPal, Apple/Google Pay, card, \
       crypto) and LZT Market add one month at a time."
   } else {
      "Each payment adds a month. Stripe card renews monthly (no PayPal); use PayGate for PayPal, \
       Apple/Google Pay, one-time card, or crypto."
   };
   Card {
      title: "Add time",
      hint: Some(html! { (hint) }),
      aside: Some(html! { span class="pass-count" { (page.price) " / month" } }),
      ..Card::default()
   }
   .wrap(html! {
       @if page.methods.any() {
           form method="post" action="/search-pass/buy" {
               (methods_form(page.methods, page.price, Purchase::Pass { renews: page.renews }))
           }
       } @else {
           p class="pass-empty" { "Payments are not set up on this instance." }
       }
       @if page.renews {
           div class="pass-row" {
               p class="pass-hint" { "Stopping keeps the time already paid for." }
               (action("/search-pass/renewal", "pass-btn is-ghost is-danger is-small", "Stop card renewal"))
           }
       } @else if page.card {
           p class="pass-hint" { "Card renewal is stopped. The pass ends on the date above." }
       }
   })
}

fn addresses(page: &AccountPage<'_>) -> Markup {
   let full = page.addresses.len() >= page.max_addresses;
   let current = page
      .current
      .filter(|current| !page.addresses.iter().any(|address| address == current));
   Card {
      title: "Whitelisted IP addresses",
      hint: Some(html! {
          @if page.api_maintenance {
              "Whitelisted addresses do not bypass global API maintenance."
          } @else if page.search_gate == SearchGateMode::BrowserMaintenance {
              "These addresses still authenticate all non-search JSON API endpoints (profiles, posts, lists, communities, follows) with no cookies, and qualify for the paid browser search pool after Turnstile. Search RSS is paused."
          } @else if page.search_gate == SearchGateMode::AdminOnly {
              "These addresses still authenticate all non-search JSON API endpoints (profiles, posts, lists, communities, follows) with no cookies. Search and search RSS are paused during maintenance."
          } @else {
              "Requests from these addresses unlock search and skip checks while the pass is paid up, with no cookies. "
              "Use one for a feed reader, a script, or the HTTP and WebSocket APIs."
          }
          " An IPv6 address covers its whole /64."
      }),
      aside: Some(html! {
          span class="pass-count" { (page.addresses.len()) " / " (page.max_addresses) }
      }),
      ..Card::default()
   }
   .wrap(html! {
       @if page.addresses.is_empty() {
           p class="pass-empty" { "No addresses yet." }
       } @else {
           ul class="pass-ips" {
               @for address in page.addresses {
                   li {
                       code { (address) }
                       form method="post" action="/search-pass/ips" {
                           input type="hidden" name="action" value="remove";
                           input type="hidden" name="ip" value=(address);
                           button type="submit" class="pass-btn is-ghost is-danger is-small"
                               aria-label={ "Remove " (address) } { "Remove" }
                       }
                   }
               }
           }
       }
       @if full {
           p class="pass-hint" { "The list is full. Remove an address to add another." }
       } @else {
           form class="pass-inline" method="post" action="/search-pass/ips" {
               input type="hidden" name="action" value="add";
               input id="pass-ip" name="ip" type="text" autocomplete="off" maxlength="64"
                   aria-label="IP address" placeholder="203.0.113.7 or 2001:db8::1" required;
               button type="submit" { "Add" }
           }
           @if let Some(current) = current {
               form method="post" action="/search-pass/ips" {
                   input type="hidden" name="action" value="current";
                   button type="submit" class="pass-btn is-ghost is-small" {
                       "Add this connection " span class="pass-mono" { (current) }
                   }
               }
           }
       }
   })
}

fn api_keys(page: &AccountPage<'_>) -> Markup {
   let full = page.keys.len() >= page.max_keys;
   Card {
      title: "API keys",
      hint: Some(html! {
          @if page.api_maintenance {
              "WebSockets and customer HTTP requests are paused during global maintenance. See the "
          } @else if page.search_gate == SearchGateMode::BrowserMaintenance {
              @if page.maintenance_api_allowed {
                  "Your keys are approved for HTTP and WebSocket search during maintenance while your pass is active. See the "
              } @else {
                  "HTTP and WebSocket search require approval during maintenance. Your keys still work for non-search reads in the "
              }
          } @else if page.search_gate == SearchGateMode::AdminOnly {
              "HTTP search is restricted to administrators. WebSocket search is paused. Your keys still work for non-search reads in the "
          } @else {
              "A key unlocks search and calls the "
          }
          a href="/api" { "JSON API" }
          ". Send it as "
          code { "Authorization: Bearer" }
          " or "
          code { "X-Api-Key" }
          " on HTTP requests or the "
          a href="/api#websocket" { "WebSocket handshake" }
          ". In a feed reader, put it at the end of an RSS address: "
          code { "/nasa/rss?key=tpk_…" }
          ". The key is shown once, and only its hash is kept."
      }),
      aside: Some(html! {
          span class="pass-count" { (page.keys.len()) " / " (page.max_keys) }
      }),
      ..Card::default()
   }
   .wrap(html! {
       @if page.keys.is_empty() {
           p class="pass-empty" { "No keys yet." }
       } @else {
           ul class="pass-ips" {
               @for label in page.keys {
                   li {
                       code { (label) "…" }
                       form method="post" action="/search-pass/keys" {
                           input type="hidden" name="action" value="revoke";
                           input type="hidden" name="label" value=(label);
                           button type="submit" class="pass-btn is-ghost is-danger is-small"
                               aria-label={ "Revoke " (label) } { "Revoke" }
                       }
                   }
               }
           }
       }
       @if full {
           p class="pass-hint" { "This pass has as many keys as it can hold. Revoke one to mint another." }
       } @else {
           form method="post" action="/search-pass/keys" {
               input type="hidden" name="action" value="create";
               button type="submit" { "Create API key" }
           }
       }
   })
}

fn recovery_email(page: &AccountPage<'_>) -> Markup {
   Card {
      title: "Recovery email",
      hint: Some(html! { "A forgotten login is sent here. Leave it empty to remove it." }),
      ..Card::default()
   }
   .wrap(html! {
       form class="pass-inline" method="post" action="/search-pass/email" {
           input id="pass-email" name="email" type="email" autocomplete="email" maxlength="254"
               aria-label="Recovery email" value=(page.email) placeholder="you@example.com";
           button type="submit" { "Save" }
       }
   })
}

fn password_card() -> Markup {
   Card {
      title: "Password",
      hint: Some(html! { "The old password stops working. Signed-in browsers stay signed in." }),
      aside: Some(action(
         "/search-pass/password",
         "pass-btn is-ghost",
         "Make a new password",
      )),
      ..Card::default()
   }
   .wrap(html! {})
}

// ---------------------------------------------------------------------------
// Checkout return, login and recovery

/// Landing page between the buy form and the provider. The form posts to
/// this site and this page navigates on, so CSP `form-action` never sees the
/// provider's redirect chain (Chromium/Brave block cross-origin form
/// redirects to unlisted hosts). Same handoff as `/donate`.
pub fn render_checkout_handoff(checkout_url: &str) -> Markup {
   shell(true, html! {
       section class="pass-card pass-center" {
           h1 { "Opening checkout" }
           p class="pass-hint" { "You are being sent to the payment page." }
           p { a class="pass-btn" href=(checkout_url) rel="noreferrer" { "Continue to checkout" } }
       }
   })
}

pub fn render_return(view: &Return<'_>) -> Markup {
   let manage = html! { a class="pass-link" href="/search-pass" { "Manage the pass and its IP addresses →" } };
   let body = match view {
      Return::Waiting => {
         html! {
             span class="pass-spinner" aria-hidden="true" {}
             h1 { "Waiting for the payment" }
             p class="pass-hint" { "This page checks again every 10 seconds. Crypto can take a while to confirm." }
             p class="pass-hint" {
                 "You can close it. Opening " a href="/search-pass" { "the search pass page" }
                 " in this browser later shows your purchase."
             }
         }
      },
      Return::Issued {
         username,
         password,
         paid_until,
         emailed,
      } => {
         html! {
             span class="pass-badge is-good" { "Paid" }
             h1 { "Your search pass is ready" }
             p class="pass-hint" { "Search skips the checkbox until " strong { (paid_until) } ". This browser is signed in." }
             (login_box(username, password))
             @if let Some(to) = emailed {
                 p class="pass-notice is-info" { "A copy is on its way to " (to) "." }
             } @else {
                 p class="pass-notice is-bad" { "Save this login now. It is shown once, and with no email it cannot be sent again." }
             }
             (manage)
         }
      },
      Return::SignedIn {
         username,
         paid_until,
      } => {
         html! {
             span class="pass-badge is-good" { "Paid" }
             h1 { "Your search pass is ready" }
             p class="pass-hint" {
                 "Signed in as " strong { (username) } ". Search skips the checkbox until " strong { (paid_until) } "."
             }
             p class="pass-hint" { "The password was shown or emailed already. You can make a new one on the pass page." }
             (manage)
         }
      },
      Return::Renewed { paid_until } => {
         html! {
             span class="pass-badge is-good" { "Paid" }
             h1 { "Thank you" }
             p class="pass-hint" { "The pass now runs until " strong { (paid_until) } "." }
             a class="pass-link" href="/search-pass" { "Back to the pass →" }
         }
      },
      Return::Boosted { packs } => {
         html! {
             span class="pass-badge is-good" { "Paid" }
             h1 { "Search Boost added" }
             p class="pass-hint" {
                 "You bought " (packs) (if *packs == 1 { " pack" } else { " packs" })
                 " for " (BOOST_DAYS) " active pass days each. "
                 "Your pass expiration and renewal settings have not changed."
             }
             a class="pass-link" href="/search-pass#search-limits" { "View search limits →" }
         }
      },
      Return::Emailed { to } => {
         html! {
             span class="pass-badge is-good" { "Paid" }
             h1 { "Payment received" }
             p class="pass-hint" { "The login is on its way to " (to) ". It can take a few minutes." }
             a class="pass-link" href="/search-pass/login" { "Log in →" }
         }
      },
      Return::OtherBrowser => {
         html! {
             span class="pass-badge is-good" { "Paid" }
             h1 { "Payment received" }
             p class="pass-hint" {
                 "Open this page in the browser you paid from. An anonymous pass is handed to that browser's cookies only."
             }
         }
      },
      Return::Unknown => {
         html! {
             h1 { "Order not found" }
             a class="pass-link" href="/search-pass" { "Back to the search pass →" }
         }
      },
   };
   shell(
      true,
      html! { section class="pass-card pass-center" { (body) } },
   )
}

/// The one page a new key is shown on. `origin` is this instance, for a call
/// and a feed address that can be pasted as they are.
///
/// The key is in the boxes and nowhere in the sentences between them: a
/// 68-character token cannot wrap there, and ran past the card.
pub fn render_new_key(key: &str, origin: &str, search_restricted: bool) -> Markup {
   let example = if search_restricted {
      "/api/users/nasa"
   } else {
      "/api/search?q=rust"
   };
   shell(true, html! {
       section class="pass-card" {
           h1 { "New API key" }
           p class="pass-notice is-bad" { "Save it now. It is shown once, and cannot be looked up later." }
           pre class="pass-copy" { (key) }
           p class="pass-hint" {
               "Send it as "
               code { "Authorization: Bearer" }
               " or "
               code { "X-Api-Key" }
               " on each HTTP request or in the "
               a href="/api#websocket" { "WebSocket handshake" }
               ". "
               @if search_restricted {
                   "It calls all non-search "
                   a href="/api" { "/api" }
                   " endpoints (profiles, posts, lists, communities, follows) and "
                   code { "/api/communities/search" }
                   " while this pass is paid up; "
                   code { "/api/search" }
                   " and WebSocket search are restricted during search maintenance. To try a read:"
               } @else {
                   "It gives you access to "
                   a href="/api" { "/api" }
                   " while this pass is paid up. To try it:"
               }
           }
           pre class="pass-copy" {
               "curl -H 'Authorization: Bearer " (key) "' '" (origin) (example) "'"
           }
           p class="pass-hint" {
               "For a feed reader, put it at the end of any RSS address after "
               code { "?key=" }
               ", or after "
               code { "&key=" }
               " if the address already has a "
               code { "?" }
               ". Keep that address as private as the key."
           }
           pre class="pass-copy" { (origin) "/nasa/rss?key=" (key) }
           a class="pass-link" href="/search-pass" { "Back to the pass →" }
       }
   })
}

pub fn render_new_password(username: &str, password: &str) -> Markup {
   shell(true, html! {
       section class="pass-card" {
           h1 { "New password" }
           (login_box(username, password))
           p class="pass-notice is-bad" { "Save it now. It is shown once." }
           a class="pass-link" href="/search-pass" { "Back to the pass →" }
       }
   })
}

pub fn render_login(message: Option<Notice>) -> Markup {
   shell(true, html! {
       section class="pass-card" {
           h1 { "Log in" }
           p class="pass-hint" { "Use the username and password from your search pass." }
           (notice(message))
           form class="pass-stack" method="post" action="/search-pass/login" {
               div class="pass-field" {
                   label for="pass-username" { "Username" }
                   input id="pass-username" name="username" type="text" autocomplete="username"
                       autocapitalize="none" spellcheck="false" maxlength="64" required;
               }
               div class="pass-field" {
                   label for="pass-password" { "Password" }
                   input id="pass-password" name="password" type="password" autocomplete="current-password"
                       maxlength="256" required;
               }
               button type="submit" class="pass-btn is-block" { "Log in" }
           }
       }
       p class="pass-foot" {
           a href="/search-pass/forgot" { "Forgot your login?" }
           " · "
           a href="/search-pass" { "Get a search pass" }
       }
   })
}

pub fn render_forgot(mail: bool, sent: bool) -> Markup {
   let body = if !mail {
      html! { p class="pass-notice is-info" { "Email is not set up on this instance, so a lost login cannot be sent." } }
   } else if sent {
      html! {
          p class="pass-notice is-good" {
              "If a pass uses that email, a new password is on its way. "
              "It can take a few minutes, and only one is sent every 10 minutes."
          }
          a class="pass-link" href="/search-pass/login" { "Log in →" }
      }
   } else {
      html! {
          p class="pass-hint" { "Enter the email you gave when buying. A new password is sent there; the old one stops working." }
          form class="pass-stack" method="post" action="/search-pass/forgot" {
              div class="pass-field" {
                  label for="pass-email" { "Email" }
                  input id="pass-email" name="email" type="email" autocomplete="email" maxlength="254" required;
              }
              button type="submit" class="pass-btn is-block" { "Send a new password" }
          }
          p class="pass-hint" { "Anonymous passes have no email. Sign in from the browser you paid from instead." }
      }
   };
   shell(true, html! {
       section class="pass-card" {
           h1 { "Forgot your login" }
           (body)
       }
       p class="pass-foot" { a href="/search-pass/login" { "Back to log in" } }
   })
}

#[cfg(test)]
mod tests {
   use super::{
      AccountPage,
      BoostStatus,
      DAY,
      Market,
      Methods,
      SearchGateMode,
      SearchOverride,
      render_checkout_handoff,
      render_new_key,
      search_limits,
   };
   use crate::passes::limits::{
      AccountLimit,
      Allowances,
      Rates,
      SearchLimits,
   };

   #[test]
   fn customers_see_usage_and_only_a_one_time_offer_while_eligible() {
      let mut page = AccountPage {
         account_id:              41,
         username:                "example",
         email:                   "",
         paid_until:              "January 1, 2027",
         active:                  true,
         renews:                  true,
         card:                    true,
         addresses:               &[],
         current:                 None,
         max_addresses:           5,
         keys:                    &[],
         max_keys:                5,
         price:                   "$6.70",
         market:                  Market {
            settings: SearchLimits::default(),
            buyers:   0,
         },
         search_override:         None,
         usage:                   Allowances {
            browser: Rates {
               minute: 4,
               hour:   87,
            },
            api:     Rates {
               minute: 8,
               hour:   41,
            },
         },
         boost:                   BoostStatus::default(),
         methods:                 &Methods {
            card:         true,
            paygate_card: true,
            crypto:       true,
            lzt:          true,
         },
         search_gate:             SearchGateMode::BrowserMaintenance,
         api_maintenance:         false,
         maintenance_api_allowed: false,
         mail:                    false,
         notice:                  None,
         admin:                   None,
      };
      let standard = search_limits(&page).into_string();
      assert!(standard.contains("8 / 30 used"));
      assert!(standard.contains("41 / 120 used"));
      assert!(standard.contains("4 / 60 used"));
      assert!(standard.contains("87 / 240 used"));
      assert_eq!(standard.matches("<meter").count(), 4);
      assert!(standard.contains("action=\"/search-pass/boost\""));
      assert!(!standard.contains("action=\"/search-pass/buy\""));
      assert_eq!(standard.matches("name=\"boost\" required").count(), 16);
      assert_eq!(
         standard.matches("name=\"boost\" required checked").count(),
         1
      );
      assert!(standard.contains(
         "1 pack · $5.99</strong><span>Browser 120/min, 480/hr</span><span>API 60/min, 240/hr"
      ));
      assert!(standard.contains(
         "2 packs · $11.98</strong><span>Browser 180/min, 720/hr</span><span>API 90/min, 360/hr"
      ));
      assert!(standard.contains("same IP"));
      assert!(standard.contains("value=\"stripe\""));
      assert_eq!(standard.matches("One-time payment").count(), 4);
      assert!(!standard.contains("a month, renews"));
      assert!(standard.contains("https://nitter.cf/contact"));
      page.search_override = Some(SearchOverride {
         limit:   AccountLimit::Custom(Allowances {
            api:     Rates {
               minute: 100,
               hour:   1000,
            },
            browser: Rates {
               minute: 20,
               hour:   87,
            },
         }),
         through: Some(time::macros::date!(2027 - 03 - 01)),
      });
      let custom = search_limits(&page).into_string();
      assert!(custom.contains("41 / 1000 used"));
      assert!(custom.contains("87 / 87 used · Limit reached"));
      assert!(custom.contains("through 2027-03-01 UTC"));
      assert!(!custom.contains("<form"));
      page.search_override = Some(SearchOverride {
         limit:   AccountLimit::Unlimited,
         through: None,
      });
      let unlimited = search_limits(&page).into_string();
      assert!(unlimited.contains("Unlimited"));
      assert!(!unlimited.contains("<meter"));
      assert!(!unlimited.contains("<form"));
      page.search_override = None;
      page.market.settings.sell_boost = false;
      assert!(!search_limits(&page).into_string().contains("<form"));
      page.boost = BoostStatus {
         packs:        1,
         expiring:     1,
         next_seconds: 2 * DAY,
      };
      let boosted = search_limits(&page).into_string();
      assert!(boosted.contains("8 / 60 used"));
      assert!(boosted.contains("41 / 240 used"));
      assert!(boosted.contains("4 / 120 used"));
      assert!(boosted.contains("87 / 480 used"));
      assert!(!boosted.contains("<form"));
      page.market.settings.sell_boost = true;
      page.market.buyers = 20;
      let more = search_limits(&page).into_string();
      assert!(more.contains(
         "1 pack · $6.30</strong><span>Browser 180/min, 720/hr</span><span>API 90/min, 360/hr"
      ));
      page.market.settings.max_packs = 1;
      assert!(!search_limits(&page).into_string().contains("<form"));
      page.active = false;
      let paused = search_limits(&page).into_string();
      assert!(paused.contains("Paused until you renew"));
      assert!(!paused.contains("<form"));
   }

   #[test]
   fn checkout_handoff_links_to_the_provider_instead_of_posting_to_it() {
      // Brave/Chromium run a form post's redirect chain through CSP
      // `form-action`, so the buy handler must answer with this page and let
      // a plain link (not a form, not a redirect) carry the buyer on.
      let html =
         render_checkout_handoff("https://checkout.stripe.com/c/pay/cs_test_123").into_string();
      assert!(html.contains(
         "<a class=\"pass-btn\" href=\"https://checkout.stripe.com/c/pay/cs_test_123\" \
          rel=\"noreferrer\">Continue to checkout</a>"
      ));
      assert!(!html.contains("<form"));
   }

   #[test]
   fn a_new_key_is_shown_whole_only_in_the_boxes_that_wrap() {
      let key = format!("tpk_{}", "ab".repeat(32));
      let html = render_new_key(&key, "https://xitter.cf", false).into_string();
      assert!(html.contains(&format!("<pre class=\"pass-copy\">{key}</pre>")));
      assert!(html.contains("https://xitter.cf/api/search?q=rust"));
      assert!(html.contains(&format!(
         "<pre class=\"pass-copy\">https://xitter.cf/nasa/rss?key={key}</pre>"
      )));
      // Alone, in the call to paste and in the feed's address.
      assert_eq!(html.matches(&key).count(), 3);
      let hints: Vec<&str> = html
         .split("<p class=\"pass-hint\">")
         .skip(1)
         .filter_map(|rest| rest.split("</p>").next())
         .collect();
      assert_eq!(hints.len(), 2);
      assert!(hints[0].contains("<code>Authorization: Bearer</code>"));
      assert!(hints[1].contains("<code>?key=</code>"));
      assert!(hints.iter().all(|hint| !hint.contains(&key)));

      // During search maintenance, the test curl uses a non-search endpoint.
      let maint = render_new_key(&key, "https://xitter.cf", true).into_string();
      assert!(maint.contains("https://xitter.cf/api/users/nasa"));
      assert!(!maint.contains("https://xitter.cf/api/search?q=rust"));
      assert_eq!(maint.matches(&key).count(), 3);
   }
}
