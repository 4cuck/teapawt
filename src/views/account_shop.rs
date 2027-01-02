//! Public Android account storefront views (`/accounts` and `/accounts/return`).

use maud::{
   Markup,
   html,
};

use crate::{
   account_shop::{
      MAX_ORDER_QUANTITY,
      SalePoolKind,
      ShopOrder,
      ShopOrderView,
      format_account_number,
      format_usd_cents,
   },
   views::pass::{
      Methods,
      Notice,
      Tone,
   },
};

pub const TELEGRAM_SUPPORT_URL: &str = "https://t.me/let0w0";

pub struct ShopPage<'a> {
   pub unit_cents:              i64,
   pub suspended_unit_cents:    i64,
   pub selling_count:           i64,
   pub selling_suspended_count: i64,
   pub reserve_count:           i64,
   pub methods:                 &'a Methods,
   pub signed_in_account:       Option<i64>,
   pub new_account_number:      Option<&'a str>,
   pub orders:                  &'a [ShopOrderView],
   pub notice:                  Option<Notice>,
}

pub enum ReturnPage<'a> {
   Waiting {
      order:              &'a ShopOrder,
      new_account_number: Option<&'a str>,
   },
   Delivered {
      view:               &'a ShopOrderView,
      new_account_number: Option<&'a str>,
   },
   Unknown,
}

fn render_notice(notice: Option<Notice>) -> Markup {
   html! {
      @if let Some(n) = notice {
         @let cls = match n.tone {
            Tone::Good => "pass-notice is-good",
            Tone::Bad => "pass-notice is-bad",
            Tone::Info => "pass-notice is-info",
         };
         p class=(cls) role="status" { (n.text) }
      }
   }
}

fn risk_and_support_warnings() -> Markup {
   html! {
      section class="pass-card shop-warning-card" aria-labelledby="shop-warnings-title" {
         header class="pass-card-head" {
            div {
               h2 id="shop-warnings-title" { "Important Warnings — Read Before Buying" }
               p class="pass-hint" { "High-risk digital goods. No guarantees, no refunds, no email support." }
            }
            span class="pass-badge is-bad" { "HIGH RISK · LITTLE GAIN" }
         }
         div class="shop-warning-list" {
            p class="pass-notice is-bad" {
               strong { "PRE-SALE CHECKED · ZERO GUARANTEES · ZERO REFUNDS: " }
               "Every account's credentials are checked live before delivery. Once an account is handed over, we offer "
               strong { "ZERO guarantees and ZERO refunds no matter WHAT. " }
               strong { "It's HIGH risk. LITTLE GAIN." }
            }
            p class="pass-notice is-info" {
               strong { "ANONYMIZED ACCOUNT NUMBER (MULLVAD-STYLE): " }
               "We do NOT track emails or personal info. To keep track of your orders and re-download accounts later, you MUST save and keep track of your numeric account number."
            }
            p class="pass-notice is-bad" {
               strong { "TELEGRAM-ONLY SUPPORT: " }
               "Support only exists on my Telegram — you must contact through "
               a href=(TELEGRAM_SUPPORT_URL) target="_blank" rel="noopener noreferrer" { (TELEGRAM_SUPPORT_URL) }
               " otherwise I won't bother. "
               strong { "Do NOT contact me by email" }
               " because I rarely check email."
            }
         }
      }
   }
}

fn new_account_banner(raw_digits: &str) -> Markup {
   let formatted = format_account_number(raw_digits);
   html! {
      div class="shop-acct-highlight" role="status" {
         div class="shop-acct-highlight-head" {
            strong { "Your Anonymized Account Number (Save This Now)" }
            span class="pass-tag" { "No email recovery" }
         }
         div class="shop-acct-number-row" {
            code id="shop-new-acct-num" class="shop-acct-number" { (formatted) }
            button type="button" class="pass-btn is-small" data-copy-target="shop-new-acct-num" {
               "Copy number"
            }
         }
         p class="pass-hint" {
            "Write this 16-digit account number down somewhere safe. We do NOT collect emails — if you lose this number, nobody can look up your orders."
         }
      }
   }
}

fn format_preview_card() -> Markup {
   html! {
      section class="pass-card" aria-labelledby="shop-format-title" {
         header class="pass-card-head" {
            div {
               h2 id="shop-format-title" { "Android Account Format & Included Data" }
               p class="pass-hint" {
                  "Colon-delimited export (one account per line) plus full JSON download after checkout."
               }
            }
            span class="pass-count" { "Android OAuth + Cookies" }
         }
         div class="shop-format-box" {
            code class="pass-mono" {
               "username:password:email:email_password:phone:user_id:oauth_token:oauth_secret:auth_token:ct0:cookies"
            }
         }
         ul class="shop-format-bullets" {
            li { strong { "Credentials: " } "X username, password, signup email (+ email password if used) or phone number, and numeric user_id." }
            li { strong { "OAuth tokens: " } "Android OAuth 1.0a " code { "oauth_token" } " and " code { "oauth_secret" } "." }
            li { strong { "Cookies: " } "All HTTP cookies captured during creation/check (" code { "personalization_id" } ", " code { "guest_id" } ", etc.), plus " code { "auth_token" } " and " code { "ct0" } " whenever grabbed." }
            li { strong { "Unused fields: " } "Fields not used on an account (e.g. phone on an email signup, or web cookies if none issued) stay blank between colons so column positions never shift." }
         }
      }
   }
}

fn account_access_card(page: &ShopPage<'_>) -> Markup {
   html! {
      section class="pass-card" aria-labelledby="shop-acct-title" {
         header class="pass-card-head" {
            div {
               h2 id="shop-acct-title" { "Anonymized Order Account" }
               p class="pass-hint" {
                  "Separate from Search Pass. Identified solely by a 16-digit random account number — zero emails tracked."
               }
            }
            @if page.signed_in_account.is_some() {
               span class="pass-badge is-good" { "Signed in" }
            }
         }
         @if let Some(num) = page.new_account_number {
            (new_account_banner(num))
         }
         @if page.signed_in_account.is_some() {
            div class="pass-row" {
               p class="pass-hint" {
                  "All orders placed from this session are saved to your anonymized account number. Remember to keep your account number saved to log back in from any browser."
               }
               form method="post" action="/accounts/logout" {
                  button type="submit" class="pass-btn is-ghost is-small" { "Log out" }
               }
            }
         } @else {
            div class="shop-auth-grid" {
               form method="post" action="/accounts/new" class="shop-auth-pane" {
                  strong { "New buyer? Get an account number" }
                  p class="pass-hint" { "Generates a 16-digit Mullvad-style account number instantly. No email required." }
                  button type="submit" class="pass-btn is-primary" { "Generate Account Number" }
               }
               form method="post" action="/accounts/login" class="shop-auth-pane" autocomplete="off" {
                  label for="shop-login-num" { strong { "Already have an account number?" } }
                  div class="pass-inline" {
                     input
                        id="shop-login-num"
                        name="account_number"
                        type="text"
                        inputmode="numeric"
                        maxlength="32"
                        required
                        placeholder="1234 5678 9012 3456";
                     button type="submit" class="pass-btn" { "Log in" }
                  }
                  p class="pass-hint" { "Enter your 16-digit account number (spaces optional) to view past orders." }
               }
            }
         }
      }
   }
}

fn buy_card(page: &ShopPage<'_>) -> Markup {
   let active_price_str = format_usd_cents(page.unit_cents);
   let susp_price_str = format_usd_cents(page.suspended_unit_cents);
   let default_to_suspended = page.selling_count == 0 && page.selling_suspended_count > 0;
   let initial_unit = if default_to_suspended {
      page.suspended_unit_cents
   } else {
      page.unit_cents
   };
   let initial_stock = if default_to_suspended {
      page.selling_suspended_count
   } else {
      page.selling_count
   };
   let max_buy = initial_stock.clamp(1, i64::from(MAX_ORDER_QUANTITY));
   let active_max = page.selling_count.clamp(1, i64::from(MAX_ORDER_QUANTITY));
   let susp_max = page
      .selling_suspended_count
      .clamp(1, i64::from(MAX_ORDER_QUANTITY));
   let any_available = page.selling_count > 0 || page.selling_suspended_count > 0;
   let both_cards = page.methods.card && page.methods.paygate_card;
   let tiles = [
      (
         page.methods.crypto,
         "paygate_crypto",
         "Crypto",
         "Instant multi-coin · BTC, SOL, XMR, LTC, USDC…",
      ),
      (
         page.methods.paygate_card,
         "paygate_card",
         if both_cards { "PayPal / Card (PayGate)" } else { "PayPal / Card" },
         "PayPal, Apple/Google Pay, Card ($2.00 min)",
      ),
      (
         page.methods.card,
         "stripe",
         if both_cards { "Card (Stripe)" } else { "Card" },
         "One-time card payment",
      ),
      (
         page.methods.lzt,
         "lzt",
         "LZT Market",
         "One-time invoice",
      ),
   ];

   html! {
      section class="pass-card" aria-labelledby="shop-buy-title" {
         header class="pass-card-head" {
            div {
               h2 id="shop-buy-title" { "Buy Android Accounts" }
               p class="pass-hint" {
                  "Live credentials are verified right before delivery. Buy 1 or multiple accounts in one checkout."
               }
            }
            span class="pass-tag" { (active_price_str) " active · " (susp_price_str) " suspended" }
         }
         @if !page.methods.any() {
            p class="pass-notice is-info" { "Payments are not configured on this instance." }
         } @else if !any_available {
            p class="pass-notice is-info" {
               "Both for-sale pools are currently out of stock (0 accounts available). Check back soon or contact "
               a href=(TELEGRAM_SUPPORT_URL) target="_blank" rel="noopener noreferrer" { (TELEGRAM_SUPPORT_URL) }
               "."
            }
         } @else {
            form class="pass-stack" method="post" action="/accounts/buy" {
               div class="shop-pool-choices" role="radiogroup" aria-label="Account pool" {
                  label class="shop-pool-choice" {
                     input
                        type="radio"
                        name="pool"
                        value="selling"
                        checked[!default_to_suspended]
                        disabled[page.selling_count == 0]
                        data-unit-cents=(page.unit_cents)
                        data-max-stock=(active_max)
                        data-stock=(page.selling_count);
                     div {
                        strong { "Active Android Pool · " (active_price_str) " / each" }
                        span class="pass-hint" { (page.selling_count) " ready · checked unlocked & not suspended before delivery" }
                     }
                  }
                  label class="shop-pool-choice" {
                     input
                        type="radio"
                        name="pool"
                        value="selling-suspended"
                        checked[default_to_suspended]
                        disabled[page.selling_suspended_count == 0]
                        data-unit-cents=(page.suspended_unit_cents)
                        data-max-stock=(susp_max)
                        data-stock=(page.selling_suspended_count);
                     div {
                        strong { "Suspended Android Pool · " (susp_price_str) " / each" }
                        span class="pass-hint" { (page.selling_suspended_count) " ready · suspended accounts with checked OAuth/cookie credentials" }
                     }
                  }
               }
               div class="shop-qty-bar" {
                  div class="pass-field" {
                     label id="shop-qty-max-label" for="shop-qty" {
                        "Quantity (max " (initial_stock) " in selected pool)"
                     }
                     div class="shop-qty-controls" {
                        input
                           id="shop-qty"
                           name="quantity"
                           type="number"
                           min="1"
                           max=(max_buy)
                           value="1"
                           required
                           data-unit-cents=(initial_unit);
                        div class="shop-total-box" {
                           span class="pass-hint" { "Total" }
                           strong id="shop-total" { (format_usd_cents(initial_unit)) }
                        }
                     }
                  }
                  div class="shop-presets" {
                     @for n in [1_i64, 5, 10, 25, 50, 100, 200] {
                        button type="button" class="pass-btn is-ghost is-small shop-preset-btn" data-qty=(n) {
                           "×" (n)
                        }
                     }
                  }
               }
               @if page.methods.paygate_card {
                  p id="shop-card-min-hint" class="pass-hint" hidden[initial_unit >= 200] {
                     "Note: PayGate Card / PayPal requires a $2.00 minimum total. Use Crypto for smaller totals."
                  }
               }
               div class="pass-methods" {
                  @for (_, provider, name, terms) in tiles.iter().filter(|t| t.0) {
                     button type="submit" class="pass-method" name="provider" value=(provider) {
                        strong { (name) }
                        span { (terms) }
                     }
                  }
               }
               @if page.signed_in_account.is_none() {
                  p class="pass-hint" {
                     "Not signed in yet? Clicking a payment method automatically creates a new anonymized 16-digit account number for this order and shows it to you after checkout."
                  }
               }
            }
         }
      }
   }
}

fn delivery_block(order: &ShopOrder, deliveries: &[crate::account_shop::DeliveredAccount]) -> Markup {
   let lines: String = deliveries
      .iter()
      .map(|d| d.vault.format_export_line())
      .collect::<Vec<_>>()
      .join("\n");
   let textarea_id = format!("order-lines-{}", order.id);
   let pool_label = match SalePoolKind::parse(&order.pool_kind) {
      SalePoolKind::Active => "active",
      SalePoolKind::Suspended => "suspended",
   };

   html! {
      div class="shop-order-card" {
         div class="shop-order-head" {
            div {
               code { (order.id) }
               " · "
               span class="pass-tag" { (pool_label) }
               " · "
               strong { (order.delivered_count) " / " (order.quantity) " delivered" }
               " · "
               (format_usd_cents(order.cents))
               " (" (order.provider) ")"
            }
            span class=(if order.status == "paid" { "pass-badge is-good" } else if order.status == "partial" { "pass-badge is-bad" } else { "pass-tag" }) {
               (order.status)
            }
         }
         @if !order.note.is_empty() {
            p class="pass-notice is-bad" { (order.note) }
         }
         @if !deliveries.is_empty() {
            div class="shop-deliveries-wrap" {
               textarea
                  id=(textarea_id)
                  class="shop-deliveries-ta pass-mono"
                  readonly
                  rows=(deliveries.len().clamp(2, 12))
               {
                  (lines)
               }
               div class="shop-delivery-actions" {
                  button type="button" class="pass-btn is-small is-primary" data-copy-target=(textarea_id) {
                     "Copy all lines"
                  }
                  a
                     class="pass-btn is-small is-ghost"
                     href=(format!("/accounts/order/{}/download?format=txt", order.id))
                     download=(format!("{}-accounts.txt", order.id))
                  {
                     "Download .txt"
                  }
                  a
                     class="pass-btn is-small is-ghost"
                     href=(format!("/accounts/order/{}/download?format=json", order.id))
                     download=(format!("{}-accounts.json", order.id))
                  {
                     "Download .json (full info + cookies)"
                  }
               }
            }
         } @else if !order.paid {
            p class="pass-hint" {
               "Waiting for payment confirmation. "
               a href=(format!("/accounts/return?order={}", order.id)) { "Check order status →" }
            }
         }
      }
   }
}

fn orders_history_card(orders: &[ShopOrderView]) -> Markup {
   html! {
      section class="pass-card" aria-labelledby="shop-orders-title" {
         header class="pass-card-head" {
            div {
               h2 id="shop-orders-title" { "Your Orders" }
               p class="pass-hint" { "Orders stored under your anonymized account number." }
            }
            span class="pass-count" { (orders.len()) " order(s)" }
         }
         @if orders.is_empty() {
            p class="pass-empty" { "No orders placed under this account number yet." }
         } @else {
            div class="shop-orders-list" {
               @for item in orders {
                  (delivery_block(&item.order, &item.deliveries))
               }
            }
         }
      }
   }
}

pub fn render_shop(page: &ShopPage<'_>) -> Markup {
   let unit_price = format_usd_cents(page.unit_cents);
   let susp_price = format_usd_cents(page.suspended_unit_cents);
   html! {
      div class="pass-page" {
         section class="pass-hero" {
            span class="pass-eyebrow" { "Android X Accounts" }
            h1 { "Android Account Storefront" }
            p class="pass-lede" {
               "Fresh Android-created X accounts with OAuth credentials, signup contact info, and captured cookies. "
               "Live-checked before delivery. No guarantees, no refunds."
            }
            p class="pass-price" {
               strong { (unit_price) }
               span { "active · " (susp_price) " suspended" }
            }
            dl class="pass-facts" {
               div {
                  dt { "For sale (active)" }
                  dd { (page.selling_count) " ready" }
               }
               div {
                  dt { "For sale (suspended)" }
                  dd { (page.selling_suspended_count) " ready" }
               }
               div {
                  dt { "Reserve pool (untouched)" }
                  dd { (page.reserve_count) " held" }
               }
               div {
                  dt { "Support (Telegram only)" }
                  dd {
                     a href=(TELEGRAM_SUPPORT_URL) target="_blank" rel="noopener noreferrer" { "@let0w0" }
                  }
               }
            }
         }
         (render_notice(page.notice))
         (risk_and_support_warnings())
         (account_access_card(page))
         (buy_card(page))
         (format_preview_card())
         @if page.signed_in_account.is_some() {
            (orders_history_card(page.orders))
         }
         p class="pass-foot" {
            "Need help with an order? Only contact Telegram "
            a href=(TELEGRAM_SUPPORT_URL) target="_blank" rel="noopener noreferrer" { (TELEGRAM_SUPPORT_URL) }
            " — do NOT email."
         }
      }
      script src="/js/accounts-shop.js?v=2" defer="" {}
   }
}

pub fn render_return(page: &ReturnPage<'_>) -> Markup {
   html! {
      div class="pass-page" {
         @match page {
            ReturnPage::Waiting { order, new_account_number } => {
               section class="pass-card pass-center" {
                  span class="pass-tag" { "Checking payment" }
                  h1 { "Waiting for payment confirmation" }
                  p class="pass-hint" {
                     "Order " code { (order.id) } " (" (order.quantity) " × " (format_usd_cents(order.unit_cents))
                     " = " (format_usd_cents(order.cents)) "). This page refreshes automatically."
                  }
                  @if let Some(num) = new_account_number {
                     (new_account_banner(num))
                  }
                  a class="pass-link" href="/accounts" { "Back to account shop →" }
               }
            },
            ReturnPage::Delivered { view, new_account_number } => {
               section class="pass-card" {
                  header class="pass-card-head" {
                     div {
                        h1 { "Accounts Ready" }
                        p class="pass-hint" {
                           "Pre-sale checked before delivery. ZERO guarantees & ZERO refunds — HIGH RISK. LITTLE GAIN."
                        }
                     }
                     span class="pass-badge is-good" { (view.order.delivered_count) " / " (view.order.quantity) }
                  }
                  @if let Some(num) = new_account_number {
                     (new_account_banner(num))
                  }
                  (delivery_block(&view.order, &view.deliveries))
                  p class="pass-notice is-bad" {
                     "Support is ONLY on Telegram at "
                     a href=(TELEGRAM_SUPPORT_URL) target="_blank" rel="noopener noreferrer" { (TELEGRAM_SUPPORT_URL) }
                     ". Do NOT email."
                  }
                  a class="pass-link" href="/accounts" { "Back to Android account storefront →" }
               }
            },
            ReturnPage::Unknown => {
               section class="pass-card pass-center" {
                  h1 { "Order not found" }
                  p class="pass-hint" { "That order link does not match any account shop order." }
                  a class="pass-link" href="/accounts" { "Back to Android account storefront →" }
               }
            },
         }
      }
      script src="/js/accounts-shop.js?v=2" defer="" {}
   }
}

pub fn render_checkout_handoff(url: &str) -> Markup {
   html! {
      div class="pass-page is-narrow" {
         section class="pass-card pass-center" {
            span class="pass-tag" { "Opening checkout" }
            h1 { "Redirecting to payment…" }
            p class="pass-hint" {
               "You are being sent to the payment provider. "
               "If your browser does not redirect automatically, click below."
            }
            a class="pass-btn is-primary" href=(url) { "Continue to checkout →" }
            a class="pass-link" href="/accounts" { "Cancel and go back" }
         }
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn storefront_renders_pool_counts_format_warnings_and_telegram_support() {
      let methods = Methods {
         card:         false,
         paygate_card: true,
         crypto:       true,
         lzt:          false,
      };
      let html = render_shop(&ShopPage {
         unit_cents:              20,
         suspended_unit_cents:    1,
         selling_count:           42,
         selling_suspended_count: 19,
         reserve_count:           17,
         methods:                 &methods,
         signed_in_account:       None,
         new_account_number:      Some("1234567890123456"),
         orders:                  &[],
         notice:                  None,
      })
      .into_string();

      assert!(html.contains("$0.20"));
      assert!(html.contains("$0.01"));
      assert!(html.contains("42 ready"));
      assert!(html.contains("19 ready"));
      assert!(html.contains("17 held"));
      assert!(html.contains("1234 5678 9012 3456"));
      assert!(html.contains("username:password:email:email_password:phone:user_id:oauth_token:oauth_secret:auth_token:ct0:cookies"));
      assert!(html.contains("ZERO guarantees and ZERO refunds no matter WHAT"));
      assert!(html.contains("HIGH risk. LITTLE GAIN."));
      assert!(html.contains("https://t.me/let0w0"));
      assert!(html.contains("Do NOT contact me by email"));
   }
}
