//! Public Android account storefront views (`/accounts` and `/accounts/return`).

use maud::{
   Markup,
   html,
};

use crate::{
   account_shop::{
      MAX_KEYS,
      MAX_ORDER_QUANTITY,
      SalePoolKind,
      ShopAccountInfo,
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
   pub unit_cents:                    i64,
   pub suspended_unit_cents:          i64,
   pub selling_count:                 i64,
   pub selling_email_count:           i64,
   pub selling_sms_count:             i64,
   pub selling_suspended_count:       i64,
   pub selling_suspended_email_count: i64,
   pub selling_suspended_sms_count:   i64,
   pub reserve_count:                 i64,
   pub reserve_email_count:           i64,
   pub reserve_sms_count:             i64,
   pub age_summary:                   &'a str,
   pub methods:                       &'a Methods,
   pub account:                 Option<&'a ShopAccountInfo>,
   pub new_account_number:      Option<&'a str>,
   pub new_api_key:             Option<&'a str>,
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
      balance_cents:      Option<i64>,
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
               strong { "ANONYMIZED ACCOUNT NUMBER: " }
               "We do NOT track emails or personal info. To keep track of your balance and orders, you MUST save and keep track of your 16-digit numeric account number."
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
            "Write this 16-digit account number down somewhere safe. We do NOT collect emails — if you lose this number, nobody can recover your balance or orders."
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
                  "Colon-delimited export (one account per line) plus JSON download after checkout."
               }
            }
            span class="pass-count" { "Android OAuth + UA + Cookies" }
         }
         div class="shop-format-box" {
            code class="pass-mono" {
               "username:password:email:email_password:phone:user_id:oauth_token:oauth_secret:auth_token:ct0:user_agent:cookies"
            }
         }
         ul class="shop-format-bullets" {
            li { strong { "Credentials: " } "X username, password, signup email (+ email password if used) or phone number, and numeric user_id." }
            li { strong { "OAuth & User-Agent: " } "Android OAuth 1.0a " code { "oauth_token" } ", " code { "oauth_secret" } ", and the account's exact Android " code { "user_agent" } "." }
            li { strong { "Cookies: " } "All HTTP cookies captured during creation/check (" code { "personalization_id" } ", " code { "guest_id" } ", etc.), plus " code { "auth_token" } " and " code { "ct0" } " whenever grabbed." }
            li { strong { "Optional request info: " } "Tick \"Include full request & device info\" at checkout (or pass " code { "include_details=true" } " on the API) to also receive device IDs (" code { "client_uuid" } ", " code { "device_id" } ", " code { "trusted_device_id" } "), app metadata, timezone/locale, " code { "guest_token" } ", and request headers. Internal anti-bot tokens are never sent." }
         }
      }
   }
}

fn account_access_card(page: &ShopPage<'_>) -> Markup {
   html! {
      section class="pass-card" aria-labelledby="shop-acct-title" {
         header class="pass-card-head" {
            div {
               h2 id="shop-acct-title" { "Anonymized Account & Balance" }
               p class="pass-hint" {
                  "Separate from Search Pass. Identified solely by a 16-digit random account number — zero emails tracked."
               }
            }
            @if let Some(acct) = page.account {
               span class="pass-badge is-good" { "Balance: " (format_usd_cents(acct.balance_cents)) }
            }
         }
         @if let Some(num) = page.new_account_number {
            (new_account_banner(num))
         }
         @if let Some(acct) = page.account {
            dl class="pass-facts" {
               div {
                  dt { "Available balance" }
                  dd { (format_usd_cents(acct.balance_cents)) }
               }
               div {
                  dt { "Internal account ID" }
                  dd { "#" (acct.id) }
               }
               div {
                  dt { "API keys" }
                  dd { (acct.keys.len()) " / " (MAX_KEYS) }
               }
            }
            div class="pass-row" {
               p class="pass-hint" {
                  "Use your balance for instant purchases on this page or via the Auto-Buy JSON API. Keep your 16-digit account number saved."
               }
               form method="post" action="/accounts/logout" {
                  button type="submit" class="pass-btn is-ghost is-small" { "Log out" }
               }
            }
         } @else {
            div class="shop-auth-grid" {
               form method="post" action="/accounts/new" class="shop-auth-pane" {
                  strong { "New buyer? Get an account number" }
                  p class="pass-hint" { "Generates a 16-digit anonymized account number instantly. No email required." }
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
                  p class="pass-hint" { "Enter your 16-digit account number (spaces optional) to check balance & orders." }
               }
            }
         }
      }
   }
}

fn topup_card(page: &ShopPage<'_>) -> Markup {
   let Some(acct) = page.account else {
      return html! {};
   };
   let both_cards = page.methods.card && page.methods.paygate_card;
   let tiles = [
      (
         page.methods.crypto,
         "paygate_crypto",
         "Crypto",
         "BTC, SOL, XMR, LTC, USDC… ($0.50 min)",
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
         "One-time card top-up",
      ),
      (
         page.methods.lzt,
         "lzt",
         "LZT Market",
         "One-time invoice",
      ),
   ];

   html! {
      section class="pass-card" aria-labelledby="shop-topup-title" {
         header class="pass-card-head" {
            div {
               h2 id="shop-topup-title" { "Top Up Balance" }
               p class="pass-hint" {
                  "Add USD funds to your anonymized account for instant storefront & API auto-buys."
               }
            }
            span class="pass-tag" { "Current: " (format_usd_cents(acct.balance_cents)) }
         }
         @if !page.methods.any() {
            p class="pass-notice is-info" { "Payments are not configured on this instance." }
         } @else {
            form class="pass-stack" method="post" action="/accounts/topup" {
               div class="shop-qty-bar" {
                  div class="pass-field" {
                     label for="shop-topup-usd" { "Top-up amount (USD)" }
                     div class="shop-qty-controls" {
                        input
                           id="shop-topup-usd"
                           name="amount_usd"
                           type="number"
                           min="0.50"
                           max="10000"
                           step="0.01"
                           value="5.00"
                           required;
                        div class="shop-presets" {
                           @for amt in ["1.00", "5.00", "10.00", "25.00", "50.00", "100.00"] {
                              button type="button" class="pass-btn is-ghost is-small shop-topup-preset" data-usd=(amt) {
                                 "$" (amt)
                              }
                           }
                        }
                     }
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
                  "Origin / Происхождение: Personal / Autoreg (Личный / Авторег, self-registered) · Rest / Отлега: " (page.age_summary) " · Live credentials verified right before delivery."
               }
            }
            span class="pass-tag" { (active_price_str) " active · " (susp_price_str) " suspended" }
         }
         @if !any_available {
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
                        data-stock=(page.selling_count)
                        data-email-stock=(page.selling_email_count)
                        data-sms-stock=(page.selling_sms_count);
                     div {
                        strong { "Active Android Pool · " (active_price_str) " / each" }
                        span class="pass-hint" {
                           (page.selling_count) " ready (" (page.selling_email_count) " email · " (page.selling_sms_count) " SMS) · checked unlocked & not suspended"
                        }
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
                        data-stock=(page.selling_suspended_count)
                        data-email-stock=(page.selling_suspended_email_count)
                        data-sms-stock=(page.selling_suspended_sms_count);
                     div {
                        strong { "Suspended Android Pool · " (susp_price_str) " / each" }
                        span class="pass-hint" {
                           (page.selling_suspended_count) " ready (" (page.selling_suspended_email_count) " email · " (page.selling_suspended_sms_count) " SMS) · suspended accounts with checked credentials"
                        }
                     }
                  }
               }
               div class="shop-contact-row" role="radiogroup" aria-label="Signup verification type" {
                  span class="shop-contact-label" { "Created with:" }
                  label class="shop-contact-pill" {
                     input type="radio" name="contact" value="any" checked;
                     span {
                        "Any ("
                        span id="shop-contact-any-count" { (initial_stock) }
                        ")"
                     }
                  }
                  label class="shop-contact-pill" {
                     @let init_email = if default_to_suspended { page.selling_suspended_email_count } else { page.selling_email_count };
                     input type="radio" name="contact" value="email" disabled[init_email == 0];
                     span {
                        "Email ("
                        span id="shop-contact-email-count" { (init_email) }
                        ")"
                     }
                  }
                  label class="shop-contact-pill" {
                     @let init_sms = if default_to_suspended { page.selling_suspended_sms_count } else { page.selling_sms_count };
                     input type="radio" name="contact" value="sms" disabled[init_sms == 0];
                     span {
                        "SMS ("
                        span id="shop-contact-sms-count" { (init_sms) }
                        ")"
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
               label class="shop-check-row" {
                  input type="checkbox" name="include_details" value="1";
                  span {
                     strong { "Include additional request & device info" }
                     " (optional: device IDs, app version, timezone/locale, guest token, and HTTP request headers — no internal anti-bot/castle tokens)."
                  }
               }
               @if page.methods.paygate_card {
                  p id="shop-card-min-hint" class="pass-hint" hidden[initial_unit >= 200] {
                     "Note: PayGate Card / PayPal requires a $2.00 minimum total. Use Account Balance or Crypto for smaller totals."
                  }
               }
               div class="pass-methods" {
                  @if let Some(acct) = page.account {
                     button
                        id="shop-balance-btn"
                        type="submit"
                        class="pass-method"
                        name="provider"
                        value="balance"
                        data-balance-cents=(acct.balance_cents)
                        disabled[acct.balance_cents < initial_unit]
                     {
                        strong { "Account Balance (" (format_usd_cents(acct.balance_cents)) ")" }
                        span id="shop-balance-terms" {
                           @if acct.balance_cents >= initial_unit {
                              "Instant delivery from your balance"
                           } @else {
                              "Insufficient balance — top up above"
                           }
                        }
                     }
                  }
                  @for (_, provider, name, terms) in tiles.iter().filter(|t| t.0) {
                     button type="submit" class="pass-method" name="provider" value=(provider) {
                        strong { (name) }
                        span { (terms) }
                     }
                  }
               }
               @if page.account.is_none() {
                  p class="pass-hint" {
                     "Not signed in yet? Clicking a payment method automatically creates a new anonymized 16-digit account number for this order and shows it to you after checkout."
                  }
               }
            }
         }
      }
   }
}

fn api_keys_and_docs_card(page: &ShopPage<'_>) -> Markup {
   html! {
      section id="shop-api" class="pass-card" aria-labelledby="shop-api-title" {
         header class="pass-card-head" {
            div {
               h2 id="shop-api-title" { "Auto-Buy JSON API" }
               p class="pass-hint" {
                  "Automate stock checks and instant balance purchases over HTTP. Authenticate using your 16-digit account number OR a revocable "
                  code { "sak_..." }
                  " API key."
               }
            }
            span class="pass-tag" { "JSON API" }
         }
         @if let Some(raw_key) = page.new_api_key {
            div class="shop-acct-highlight" role="status" {
               div class="shop-acct-highlight-head" {
                  strong { "New Shop API Key (Shown Once — Copy Now)" }
                  span class="pass-tag" { "Keep secret" }
               }
               div class="shop-acct-number-row" {
                  code id="shop-new-api-key" class="pass-mono" { (raw_key) }
                  button type="button" class="pass-btn is-small" data-copy-target="shop-new-api-key" {
                     "Copy key"
                  }
               }
            }
         }
         @if let Some(acct) = page.account {
            div class="shop-keys-box" {
               div class="pass-row" {
                  strong { "Your Shop API Keys (" (acct.keys.len()) " / " (MAX_KEYS) ")" }
                  @if acct.keys.len() < MAX_KEYS {
                     form method="post" action="/accounts/keys" {
                        input type="hidden" name="action" value="create";
                        button type="submit" class="pass-btn is-small is-primary" { "Create API Key" }
                     }
                  }
               }
               @if acct.keys.is_empty() {
                  p class="pass-hint" { "No separate API keys created yet. You can either create one above or pass your 16-digit account number directly in Authorization / X-Account-Number." }
               } @else {
                  ul class="shop-key-list" {
                     @for k in &acct.keys {
                        li class="pass-row" {
                           code { (k.label) "…" }
                           form method="post" action="/accounts/keys" {
                              input type="hidden" name="action" value="revoke";
                              input type="hidden" name="label" value=(k.label);
                              button type="submit" class="pass-btn is-small is-ghost" { "Revoke" }
                           }
                        }
                     }
                  }
               }
            }
         }
         div class="shop-format-box" {
            pre class="pass-mono shop-api-pre" {
               "# Public live stock & pricing\n"
               "GET  /accounts/api/stock\n\n"
               "# Authenticated (Authorization: Bearer <16-digit-account-or-sak_key>  OR  X-Account-Number: ...)\n"
               "GET  /accounts/api/account\n"
               "POST /accounts/api/buy       {\"pool\":\"selling\",\"contact\":\"any\",\"quantity\":5,\"include_details\":false}\n"
               "GET  /accounts/api/orders/{order_id}?include_details=1\n"
               "POST /accounts/api/topup     {\"provider\":\"paygate_crypto\",\"amount_usd\":\"10.00\"}"
            }
         }
         p class="pass-hint" {
            "Every delivered account in JSON always includes " code { "user_agent" } ", " code { "cookies" } ", "
            code { "auth_token" } "/" code { "ct0" } " (when grabbed), OAuth tokens, credentials, and " code { "line" } ". "
            "Pass " code { "\"include_details\": true" } " to also include " code { "details" } " (device profile & HTTP request headers, with all Castle/anti-bot tokens stripped)."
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
   let details_qs = if order.include_details { "&details=1" } else { "" };

   html! {
      div class="shop-order-card" {
         div class="shop-order-head" {
            div {
               code { (order.id) }
               " · "
               @if order.is_topup() {
                  span class="pass-tag" { "balance top-up" }
                  " · "
                  strong { "+" (format_usd_cents(order.cents)) }
               } @else {
                  @let pool_label = match SalePoolKind::parse(&order.pool_kind) {
                     SalePoolKind::Active => "active",
                     SalePoolKind::Suspended => "suspended",
                  };
                  span class="pass-tag" { (pool_label) " · " (order.contact_kind) }
                  " · "
                  strong { (order.delivered_count) " / " (order.quantity) " delivered" }
                  " · "
                  (format_usd_cents(order.cents))
               }
               " (" (order.provider) ")"
            }
            span class=(if order.status == "paid" { "pass-badge is-good" } else if order.status == "partial" { "pass-badge is-bad" } else { "pass-tag" }) {
               (order.status)
            }
         }
         @if !order.note.is_empty() {
            p class="pass-notice is-bad" { (order.note) }
         }
         @if !order.is_topup() && !deliveries.is_empty() {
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
                     href=(format!("/accounts/order/{}/download?format=txt{}", order.id, details_qs))
                     download=(format!("{}-accounts.txt", order.id))
                  {
                     "Download .txt"
                  }
                  a
                     class="pass-btn is-small is-ghost"
                     href=(format!("/accounts/order/{}/download?format=json", order.id))
                     download=(format!("{}-accounts.json", order.id))
                  {
                     "Download .json"
                  }
                  a
                     class="pass-btn is-small is-ghost"
                     href=(format!("/accounts/order/{}/download?format=json&details=1", order.id))
                     download=(format!("{}-accounts-details.json", order.id))
                  {
                     "Download .json (+ request info)"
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
               h2 id="shop-orders-title" { "Your Orders & Top-Ups" }
               p class="pass-hint" { "History stored under your anonymized account number." }
            }
            span class="pass-count" { (orders.len()) " record(s)" }
         }
         @if orders.is_empty() {
            p class="pass-empty" { "No orders or top-ups placed under this account number yet." }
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
               "Fresh Android-created X accounts with OAuth credentials, user-agent, signup contact info, and captured cookies. "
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
                  dd class="pass-hint" { (page.selling_email_count) " email · " (page.selling_sms_count) " SMS" }
               }
               div {
                  dt { "For sale (suspended)" }
                  dd { (page.selling_suspended_count) " ready" }
                  dd class="pass-hint" { (page.selling_suspended_email_count) " email · " (page.selling_suspended_sms_count) " SMS" }
               }
               div {
                  dt { "Reserve pool (untouched)" }
                  dd { (page.reserve_count) " held" }
                  dd class="pass-hint" { (page.reserve_email_count) " email · " (page.reserve_sms_count) " SMS" }
               }
               div {
                  dt { "Origin & Rest / Происхождение и отлега" }
                  dd { "Personal / Autoreg (Личный / Авторег)" }
                  dd class="pass-hint" { (page.age_summary) " · 0 followers" }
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
         (topup_card(page))
         (buy_card(page))
         (format_preview_card())
         (api_keys_and_docs_card(page))
         @if page.account.is_some() {
            (orders_history_card(page.orders))
         }
         p class="pass-foot" {
            "Need help with an order? Only contact Telegram "
            a href=(TELEGRAM_SUPPORT_URL) target="_blank" rel="noopener noreferrer" { (TELEGRAM_SUPPORT_URL) }
            " — do NOT email."
         }
      }
      script src="/js/accounts-shop.js?v=4" defer="" {}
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
                     "Order " code { (order.id) } " (" (format_usd_cents(order.cents)) "). This page refreshes automatically."
                  }
                  @if let Some(num) = new_account_number {
                     (new_account_banner(num))
                  }
                  a class="pass-link" href="/accounts" { "Back to account shop →" }
               }
            },
            ReturnPage::Delivered { view, balance_cents, new_account_number } => {
               section class="pass-card" {
                  @if view.order.is_topup() {
                     header class="pass-card-head" {
                        div {
                           h1 { "Balance Credited" }
                           p class="pass-hint" {
                              "Added " (format_usd_cents(view.order.cents)) " to your anonymized account balance."
                           }
                        }
                        @if let Some(bal) = balance_cents {
                           span class="pass-badge is-good" { "Balance: " (format_usd_cents(*bal)) }
                        }
                     }
                  } @else {
                     header class="pass-card-head" {
                        div {
                           h1 { "Accounts Ready" }
                           p class="pass-hint" {
                              "Pre-sale checked before delivery. ZERO guarantees & ZERO refunds — HIGH RISK. LITTLE GAIN."
                           }
                        }
                        span class="pass-badge is-good" { (view.order.delivered_count) " / " (view.order.quantity) }
                     }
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
      script src="/js/accounts-shop.js?v=4" defer="" {}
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
      let acct = ShopAccountInfo {
         id:            7,
         balance_cents: 100_000,
         keys:          Vec::new(),
      };
      let html = render_shop(&ShopPage {
         unit_cents:                    20,
         suspended_unit_cents:          1,
         selling_count:                 42,
         selling_email_count:           30,
         selling_sms_count:             12,
         selling_suspended_count:       19,
         selling_suspended_email_count: 15,
         selling_suspended_sms_count:   4,
         reserve_count:                 17,
         reserve_email_count:           10,
         reserve_sms_count:             7,
         age_summary:                   "Newly created (0h-12h) / Свежерег (отлега 0h-12h)",
         methods:                       &methods,
         account:                 Some(&acct),
         new_account_number:      Some("1234567890123456"),
         new_api_key:             None,
         orders:                  &[],
         notice:                  None,
      })
      .into_string();

      assert!(!html.to_ascii_lowercase().contains("mullvad"));
      assert!(html.contains("$0.20"));
      assert!(html.contains("$0.01"));
      assert!(html.contains("$1000.00"));
      assert!(html.contains("42 ready"));
      assert!(html.contains("30 email · 12 SMS"));
      assert!(html.contains("19 ready"));
      assert!(html.contains("17 held"));
      assert!(html.contains("Personal / Autoreg (Личный / Авторег)"));
      assert!(html.contains("Newly created (0h-12h) / Свежерег (отлега 0h-12h)"));
      assert!(html.contains("name=\"contact\" value=\"email\""));
      assert!(html.contains("name=\"contact\" value=\"sms\""));
      assert!(html.contains("1234 5678 9012 3456"));
      assert!(html.contains("username:password:email:email_password:phone:user_id:oauth_token:oauth_secret:auth_token:ct0:user_agent:cookies"));
      assert!(html.contains("ZERO guarantees and ZERO refunds no matter WHAT"));
      assert!(html.contains("HIGH risk. LITTLE GAIN."));
      assert!(html.contains("https://t.me/let0w0"));
      assert!(html.contains("Do NOT contact me by email"));
      assert!(html.contains("/accounts/api/buy"));
   }
}
