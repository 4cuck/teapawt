//! Search allowance and add-on settings. Only the signed-in administrator
//! can inspect traffic or change the price.

use axum::{
   Form,
   Router,
   extract::{
      Query,
      State,
   },
   http::{
      HeaderMap,
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse as _,
      Redirect,
      Response,
   },
   routing::{
      get,
      post,
   },
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;
use time::{
   Date,
   OffsetDateTime,
   macros::format_description,
};

use super::import::{
   administrator,
   cross_origin,
};
use crate::{
   AppState,
   donations::parse_amount_cents,
   passes::limits::{
      AccountLimit,
      Allowances,
      Rates,
      SearchLimits,
      SearchOverride,
   },
   types::Prefs,
   utils::host::current_origin,
   views::admin_stats::{
      ACCOUNT_LIMITS_PATH,
      EventFilter,
      LIMITS_PATH,
      LimitDirectory,
      search_limits,
   },
};

const PAGE_SIZE: usize = 10;

pub(super) fn router() -> Router<AppState> {
   Router::new()
      .route(LIMITS_PATH, get(page).post(update))
      .route(ACCOUNT_LIMITS_PATH, post(update_account))
}

#[derive(Default, Deserialize)]
struct PageQuery {
   notice:     Option<String>,
   q:          Option<String>,
   page:       Option<u32>,
   minutes:    Option<u32>,
   interface:  Option<String>,
   trigger:    Option<String>,
   pass:       Option<String>,
   #[serde(default)]
   all_events: bool,
}

impl PageQuery {
   fn period(&self) -> u32 {
      self
         .minutes
         .filter(|m| matches!(m, 0 | 1 | 15 | 60))
         .unwrap_or(60)
   }
}

fn rates(minute: &str, hour: &str) -> Result<Rates, &'static str> {
   let number = |raw: &str| {
      raw.trim()
         .parse::<usize>()
         .map_err(|_| "Enter a whole number for each limit.")
   };
   Ok(Rates {
      minute: number(minute)?,
      hour:   number(hour)?,
   })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AccountUpdate {
   account_id:     i64,
   action:         String,
   #[serde(default)]
   minute:         String,
   #[serde(default)]
   hour:           String,
   #[serde(default)]
   browser_minute: String,
   #[serde(default)]
   browser_hour:   String,
   #[serde(default)]
   through:        String,
}

impl AccountUpdate {
   fn rule(&self, at: i64) -> Result<Option<SearchOverride>, &'static str> {
      if self.account_id <= 0 {
         return Err("Select a Search Pass account.");
      }
      let limit = match self.action.as_str() {
         "clear" => return Ok(None),
         "custom" => {
            AccountLimit::Custom(Allowances {
               browser: rates(&self.browser_minute, &self.browser_hour)?,
               api:     rates(&self.minute, &self.hour)?,
            })
         },
         "unlimited" => AccountLimit::Unlimited,
         _ => return Err("Unknown account limit action."),
      };
      let through = match self.through.trim() {
         "" => None,
         raw => {
            Some(
               Date::parse(raw, format_description!("[year]-[month]-[day]"))
                  .map_err(|_| "Use a valid last day or leave it blank for no expiry.")?,
            )
         },
      };
      let rule = SearchOverride { limit, through };
      rule.validate()?;
      if !rule.current(at) {
         return Err("Choose today or a future date for the last day (UTC).");
      }
      Ok(Some(rule))
   }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Update {
   action:               String,
   public_minute:        String,
   public_hour:          String,
   public_api_minute:    String,
   public_api_hour:      String,
   degraded_minute:      String,
   degraded_hour:        String,
   degraded_api_minute:  String,
   degraded_api_hour:    String,
   minute:               String,
   hour:                 String,
   browser_minute:       String,
   browser_hour:         String,
   boost_minute:         String,
   boost_hour:           String,
   browser_boost_minute: String,
   browser_boost_hour:   String,
   boost_price:          String,
   full_price_at:        String,
   max_packs:            String,
   share_pass_ip:        Option<bool>,
   sell_boost:           Option<bool>,
}

impl Update {
   fn settings(&self) -> Result<Option<SearchLimits>, &'static str> {
      match self.action.as_str() {
         "reset" => return Ok(None),
         "save" => {},
         _ => return Err("Unknown search limits action."),
      }
      let settings = SearchLimits {
         public:              rates(&self.public_minute, &self.public_hour)?,
         public_degraded:     rates(&self.degraded_minute, &self.degraded_hour)?,
         public_api:          rates(&self.public_api_minute, &self.public_api_hour)?,
         public_degraded_api: rates(&self.degraded_api_minute, &self.degraded_api_hour)?,
         standard:            rates(&self.minute, &self.hour)?,
         boost:               rates(&self.boost_minute, &self.boost_hour)?,
         browser_standard:    rates(&self.browser_minute, &self.browser_hour)?,
         browser_boost:       rates(&self.browser_boost_minute, &self.browser_boost_hour)?,
         boost_price_cents:   parse_amount_cents(&self.boost_price)
            .map_err(|_| "Enter a price from $1 to $10,000 with up to two decimal places.")?,
         full_price_at:       self
            .full_price_at
            .trim()
            .parse()
            .map_err(|_| "Enter the number of buyers for full price, or 0 for fixed pricing.")?,
         max_packs:           self
            .max_packs
            .trim()
            .parse()
            .map_err(|_| "Enter a whole number of packs.")?,
         share_pass_ip:       self
            .share_pass_ip
            .ok_or("Choose how to limit passes on one network.")?,
         sell_boost:          self
            .sell_boost
            .ok_or("Choose whether to allow new purchases.")?,
      };
      settings.validate()?;
      Ok(Some(settings))
   }
}

async fn render(
   state: &AppState,
   theme: &str,
   query: &PageQuery,
   status: StatusCode,
   notice: Option<Result<&str, &str>>,
) -> Response {
   let panel = state.passes.limits_panel(query.period());
   let pinned: Vec<_> = panel.overrides.keys().copied().collect();
   let mut directory = LimitDirectory {
      events: EventFilter::new(
         query.interface.as_deref(),
         query.trigger.as_deref(),
         query.pass.as_deref(),
         query.all_events,
      ),
      filter: query
         .q
         .as_deref()
         .unwrap_or("")
         .trim()
         .chars()
         .take(254)
         .collect(),
      page:   query.page.unwrap_or(1).max(1),
      now:    OffsetDateTime::now_utc(),
      more:   false,
      rows:   None,
   };
   let size = PAGE_SIZE as i64;
   let customers = state
      .passes
      .pass_customers(
         &pinned,
         &directory.filter,
         directory.now.unix_timestamp(),
         size + 1,
         i64::from(directory.page - 1) * size,
      )
      .await;
   match customers {
      Ok(rows) => {
         directory.more = rows.len() > PAGE_SIZE;
         directory.rows = Some(
            rows
               .into_iter()
               .take(PAGE_SIZE)
               .map(|customer| {
                  let usage = state.passes.search_usage(customer.id);
                  (customer, usage)
               })
               .collect(),
         );
      },
      Err(err) => tracing::warn!("search limits customer lookup failed: {err}"),
   }
   let html = search_limits(
      theme,
      &panel,
      &directory,
      state.passes.price_cents(),
      &state.search_gate.status(),
      notice,
   );
   // Same-origin POSTs must send a real Origin, not `null`.
   (
      status,
      [(header::REFERRER_POLICY, "same-origin")],
      Html(html.into_string()),
   )
      .into_response()
}

async fn page(
   State(state): State<AppState>,
   jar: CookieJar,
   Query(query): Query<PageQuery>,
) -> Response {
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   let notice = match query.notice.as_deref() {
      Some("saved") => Some(Ok("Search limits saved and in effect.")),
      Some("reset") => Some(Ok("Restored the search limits from the configuration file.")),
      Some("custom") => Some(Ok("Custom search limits saved for this account.")),
      Some("unlimited") => Some(Ok("Local search quotas are now unlimited for this account.")),
      Some("clear") => Some(Ok("Override removed. Normal plan limits apply again.")),
      _ => None,
   };
   render(&state, &theme, &query, StatusCode::OK, notice).await
}

fn same_origin(headers: &HeaderMap, origin: &str) -> bool {
   let present = headers.contains_key(header::ORIGIN)
      || headers
         .get("sec-fetch-site")
         .is_some_and(|value| value == "same-origin");
   present && !cross_origin(headers, origin)
}

async fn update(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Form(form): Form<Update>,
) -> Response {
   if !same_origin(&headers, &current_origin(state.config.url_prefix()))
      || !administrator(&state, &jar).await
   {
      return StatusCode::FORBIDDEN.into_response();
   }
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   let query = PageQuery::default();
   let settings = match form.settings() {
      Ok(settings) => settings,
      Err(why) => {
         return render(
            &state,
            &theme,
            &query,
            StatusCode::BAD_REQUEST,
            Some(Err(why)),
         )
         .await;
      },
   };
   if let Err(err) = state.passes.set_search_limits(settings).await {
      tracing::warn!("search limits update failed: {err}");
      return render(
         &state,
         &theme,
         &query,
         StatusCode::SERVICE_UNAVAILABLE,
         Some(Err(
            "Could not save the search limits. The previous limits are still in effect.",
         )),
      )
      .await;
   }
   let note = if settings.is_some() { "saved" } else { "reset" };
   Redirect::to(&format!("{LIMITS_PATH}?notice={note}")).into_response()
}

async fn update_account(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Query(mut query): Query<PageQuery>,
   Form(form): Form<AccountUpdate>,
) -> Response {
   if !same_origin(&headers, &current_origin(state.config.url_prefix()))
      || !administrator(&state, &jar).await
   {
      return StatusCode::FORBIDDEN.into_response();
   }
   // Pin the response to the exact account, even if the edit reorders the
   // directory or the initial lookup matched multiple customers.
   let id = form.account_id;
   query.q = Some(format!("#{id}"));
   query.page = None;
   let (status, error) = match form.rule(OffsetDateTime::now_utc().unix_timestamp()) {
      Err(message) => (StatusCode::BAD_REQUEST, message),
      Ok(rule) => {
         match state.passes.set_account_override(id, rule).await {
            Ok(true) => {
               return Redirect::to(&format!(
                  "{LIMITS_PATH}?q=%23{id}&minutes={}&notice={}#account-limits",
                  query.period(),
                  form.action
               ))
               .into_response();
            },
            Ok(false) => {
               (
                  StatusCode::BAD_REQUEST,
                  "Select an active Search Pass to set an override.",
               )
            },
            Err(err) => {
               tracing::warn!(
                  account_id = id,
                  "could not save search limit override: {err}"
               );
               (
                  StatusCode::SERVICE_UNAVAILABLE,
                  "Could not save the override. Please try again.",
               )
            },
         }
      },
   };
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   render(&state, &theme, &query, status, Some(Err(error))).await
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn only_explicit_unlimited_exempts_an_account_and_the_last_day_is_inclusive() {
      let at = time::macros::datetime!(2026-12-18 23:59:59 UTC).unix_timestamp();
      let mut update = AccountUpdate {
         account_id:     18,
         action:         "custom".into(),
         minute:         "1000".into(),
         hour:           "60000".into(),
         browser_minute: "99".into(),
         browser_hour:   "1800".into(),
         through:        "2026-12-18".into(),
      };
      let rule = update.rule(at).unwrap().unwrap();
      assert_eq!(
         rule.limit,
         AccountLimit::Custom(Allowances {
            api:     Rates {
               minute: 1000,
               hour:   60000,
            },
            browser: Rates {
               minute: 99,
               hour:   1800,
            },
         })
      );
      assert!(rule.current(at));
      assert!(!rule.current(at + 1));
      update.rule(at + 1).unwrap_err();
      update.through = String::new();
      update.browser_hour = "98".into();
      update.rule(at).unwrap_err();
      update.browser_hour = "110".into();
      for bad in ["", "0", "-1", "1k", "10001"] {
         update.minute = bad.into();
         update.rule(at).unwrap_err();
      }
      update.minute = "10".into();
      for bad in ["", "0", "9", "60001"] {
         update.hour = bad.into();
         update.rule(at).unwrap_err();
      }
      update.action = "unlimited".into();
      assert_eq!(
         update.rule(at).unwrap().unwrap().limit,
         AccountLimit::Unlimited
      );
      update.through = "2027-02-31".into();
      update.rule(at).unwrap_err();
      update.action = "clear".into();
      assert_eq!(update.rule(at), Ok(None));
      update.account_id = 0;
      update.rule(at).unwrap_err();
   }

   #[test]
   fn settings_require_whole_positive_limits_a_higher_tier_and_an_exact_price() {
      let mut form = Update {
         action:               "save".into(),
         public_minute:        "80".into(),
         public_hour:          "900".into(),
         public_api_minute:    "12".into(),
         public_api_hour:      "96".into(),
         degraded_minute:      "1000".into(),
         degraded_hour:        "12000".into(),
         degraded_api_minute:  "55".into(),
         degraded_api_hour:    "444".into(),
         minute:               "10".into(),
         hour:                 "45".into(),
         browser_minute:       "25".into(),
         browser_hour:         "130".into(),
         boost_minute:         "24".into(),
         boost_hour:           "80".into(),
         browser_boost_minute: "55".into(),
         browser_boost_hour:   "255".into(),
         boost_price:          "7.05".into(),
         full_price_at:        "25".into(),
         max_packs:            "12".into(),
         share_pass_ip:        Some(true),
         sell_boost:           Some(false),
      };
      let settings = form.settings().unwrap().unwrap();
      assert_eq!(settings.public, Rates {
         minute: 80,
         hour:   900,
      });
      assert_eq!(settings.public_degraded, Rates {
         minute: 1000,
         hour:   12000,
      });
      assert_eq!(settings.public_api, Rates {
         minute: 12,
         hour:   96,
      });
      assert_eq!(settings.public_degraded_api, Rates {
         minute: 55,
         hour:   444,
      });
      assert_eq!(settings.increment().api, Rates {
         minute: 14,
         hour:   35,
      });
      assert_eq!(settings.increment().browser, Rates {
         minute: 30,
         hour:   125,
      });
      assert_eq!(settings.boost_price_cents, 705);
      assert_eq!((settings.full_price_at, settings.max_packs), (25, 12));
      assert!(settings.share_pass_ip);
      assert!(!settings.sell_boost);
      form.browser_boost_minute = "24".into();
      form.settings().unwrap_err();
      form.browser_boost_minute = "55".into();
      for bad in ["", "0", "-1", "1.5", "901", "10001"] {
         form.public_minute = bad.into();
         form.settings().unwrap_err();
      }
      form.public_minute = "80".into();
      for bad in ["", "0", "999", "60001"] {
         form.degraded_hour = bad.into();
         form.settings().unwrap_err();
      }
      form.degraded_hour = "12000".into();
      for bad in ["", "0", "-1", "1.5", "24", "46", "9999999999999999999999"] {
         form.minute = bad.into();
         form.settings().unwrap_err();
      }
      form.minute = "10".into();
      form.max_packs = "17".into();
      form.settings().unwrap_err();
      form.max_packs = "1".into();
      form.full_price_at = "-1".into();
      form.settings().unwrap_err();
      form.full_price_at = "0".into();
      form.share_pass_ip = Some(false);
      assert!(!form.settings().unwrap().unwrap().share_pass_ip);
      form.boost_price = "7.005".into();
      form.settings().unwrap_err();
      form.action = "reset".into();
      assert_eq!(form.settings(), Ok(None));
   }

   #[test]
   fn posts_require_positive_same_origin_evidence() {
      let origin = "https://teapot.test";
      let mut headers = HeaderMap::new();
      assert!(!same_origin(&headers, origin));
      headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
      assert!(same_origin(&headers, origin));
      headers.insert(header::ORIGIN, "https://example.org".parse().unwrap());
      assert!(!same_origin(&headers, origin));
      headers.insert(header::ORIGIN, origin.parse().unwrap());
      assert!(same_origin(&headers, origin));
   }
}
