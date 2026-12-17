use maud::{
   Markup,
   html,
};

use crate::donations::{
   MonthProgress,
   format_usd,
};

pub fn donate_drive_banner(progress: &MonthProgress) -> Markup {
   html! {
       div class="donate-drive donate-drive-meter" {
           (money_meter(progress, true))
       }
   }
}

pub fn render_donate_page(
   progress: &MonthProgress,
   stripe: bool,
   paygate_card: bool,
   crypto: bool,
   lzt: bool,
   message: Option<&str>,
   canceled: bool,
) -> Markup {
   let any = stripe || paygate_card || crypto || lzt;
   let both_cards = stripe && paygate_card;
   html! {
       div class="overlay-panel donate-page" {
           h1 { "Donate" }
           p {
               "xitter.cf needs " (format_usd(progress.goal_cents)) " every month for accounts and proxies. "
               "The counter resets on the 23rd. "
               "Viewing profiles and posts is covered by about 2,100 accounts. "
               "Search runs on over a thousand accounts. "
               "Donations replace those accounts as they get limited. "
               "Choose an amount from $1 to $10,000."
           }
           (money_meter(progress, false))
           @if canceled {
               p class="donate-status" { "The payment was canceled. Nothing was charged." }
           }
           @if let Some(message) = message {
               p class="donate-status donate-error" { (message) }
           }
           @if any {
               form class="donate-form" method="post" action="/donate" {
                   label for="donate-amount" { "Amount in USD" }
                   input id="donate-amount" name="amount" type="text" inputmode="decimal"
                       autocomplete="off" required placeholder="25.00" value="25";
                   div class="donate-methods" {
                       @if stripe {
                           button type="submit" name="provider" value="stripe" {
                               (if both_cards { "Card (Stripe)" } else { "Card" })
                           }
                       }
                       @if paygate_card {
                           button type="submit" name="provider" value="paygate_card" {
                               (if both_cards { "PayPal / Card (PayGate)" } else { "PayPal / Card" })
                           }
                       }
                       @if crypto {
                           button type="submit" name="provider" value="paygate_crypto" { "Crypto" }
                       }
                       @if lzt {
                           button type="submit" name="provider" value="lzt" { "LZT Market" }
                       }
                   }
               }
               p class="donate-note" {
                   "Want to pay with PayPal, Apple Pay, or Google Pay? Use PayGate "
                   "(Stripe is card-only and does not support PayPal; $2 minimum on PayGate). "
                   "Crypto goes through PayGate (BTC, SOL, XMR, LTC, USDC, and more). "
                   "LZT Market uses a balance on that site. "
                   "The minimum is $1 and the maximum is $10,000."
               }
               p class="donate-note" {
                   "If you are not satisfied with this site and do not want to donate because a feature is missing or it is too slow, "
                   a href="https://github.com/4cuck/teapawt/issues" target="_blank" rel="noopener noreferrer" { "request it on GitHub" }
                   ". I will add it as quickly as I can."
               }
           } @else {
               p class="donate-status" { "Donations are not set up on this instance yet." }
           }
       }
   }
}

/// Landing page between the donate form and the provider. The form posts here
/// and this page navigates on, so CSP `form-action` never sees the provider's
/// redirect chain (Chromium/Brave block cross-origin form redirects to unlisted
/// hosts).
pub fn render_checkout_handoff(checkout_url: &str) -> Markup {
   html! {
       div class="overlay-panel donate-page" {
           h1 { "Opening checkout" }
           p { "You are being sent to the payment page." }
           p { a class="donate-meter-button" href=(checkout_url) rel="noreferrer" { "Continue to checkout" } }
       }
   }
}

pub fn render_thanks(confirmed: bool, provider: &str) -> Markup {
   html! {
       div class="overlay-panel donate-page" {
           h1 { "Thank you" }
           @if confirmed {
               p { "Your donation was received. It keeps xitter.cf online." }
           } @else if provider == "paygate_crypto" {
               p { "If the crypto payment has been sent, it shows up here after the network confirms it." }
           } @else {
               p { "If the payment went through, it will show up in a moment. You can close this page." }
           }
           p { a href="/" { "Back to the front page" } }
       }
   }
}

fn money_meter(progress: &MonthProgress, donate_link: bool) -> Markup {
   let raised = format_usd(progress.raised_cents);
   let goal = format_usd(progress.goal_cents);
   let percent = progress.percent();
   let bar = progress.bar_percent();
   let met = if progress.met() { " is-met" } else { "" };
   html! {
       section class=(format!("donate-meter{met}")) aria-label="This month's donations" {
           div class="donate-meter-top" {
               span class="donate-meter-live" { "This month" }
               @if progress.met() {
                   span class="donate-meter-status" { "Goal met" }
               }
               span class="donate-meter-percent" { (percent) "%" }
               @if donate_link {
                   a class="donate-meter-button" href="/donate" { "Donate" }
               }
           }
           div class="donate-meter-track" role="meter"
               aria-valuemin="0"
               aria-valuemax=(progress.goal_cents)
               aria-valuenow=(progress.raised_cents)
               aria-label=(format!("Raised {raised} of {goal} this month")) {
               div class="donate-meter-bar" style=(format!("width: {bar}%")) {}
           }
           p class="donate-meter-figures" {
               strong { (raised) }
               span { "of " span { (goal) } }
           }
           p class="donate-meter-reset" {
               "Resets "
               time datetime=(progress.reset_on) { (progress.reset_label) }
               " (UTC)"
           }
       }
   }
}
