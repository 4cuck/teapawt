//! Administrator controls for temporary ads (`/admin/stats/ads`).

use std::time::Duration;

use axum::{
   Form,
   Router,
   extract::{
      Query,
      State,
   },
   http::{
      HeaderMap,
      HeaderValue,
      StatusCode,
      header,
   },
   response::{
      Html,
      IntoResponse as _,
      Redirect,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde::Deserialize;
use time::OffsetDateTime;

use super::import::{
   administrator,
   cross_origin,
};
use crate::{
   AppState,
   config::{
      DomainAdsConfig,
      is_safe_verification_filename,
   },
   types::Prefs,
   utils::host::{
      APEX_HOSTS,
      current_origin,
   },
   views::admin_stats::{
      self as view,
      ADS_ADMIN_PATH,
      AdsAdminPage,
   },
};

#[derive(Default, Deserialize)]
struct PageQuery {
   notice: Option<String>,
   error:  Option<String>,
}

#[derive(Default, Deserialize)]
struct AdsForm {
   #[serde(default)]
   action:                     String,
   #[serde(default)]
   preset:                     String,
   #[serde(default)]
   enabled:                    String,
   #[serde(default)]
   in_page_push:               String,
   #[serde(default)]
   in_page_push_cooldown_mins: String,
   #[serde(default)]
   in_page_push_tag_id:        String,
   #[serde(default)]
   interstitial:               String,
   #[serde(default)]
   interstitial_cooldown_mins: String,
   #[serde(default)]
   interstitial_tag_id:        String,
   #[serde(default)]
   lightbox:                   String,
   #[serde(default)]
   lightbox_cooldown_mins:     String,
   #[serde(default)]
   lightbox_tag_id:            String,
   #[serde(default)]
   pop:                        String,
   #[serde(default)]
   anti_adblock_pop:           String,
   #[serde(default)]
   pop_cooldown_mins:          String,
   #[serde(default)]
   pop_tag_id:                 String,
   #[serde(default)]
   delay_page_views:           String,
   #[serde(default)]
   heavy_delay_secs:           String,
   #[serde(default)]
   ads_on_home:                String,
   #[serde(default)]
   heavy_on_home:              String,
   #[serde(default)]
   show_support_rail:          String,
   #[serde(default)]
   support_rail_cooldown_mins: String,
   #[serde(default)]
   show_mobile_bar:            String,
   #[serde(default)]
   mobile_bar_cooldown_mins:   String,
   #[serde(default)]
   script_base_url:            String,
   #[serde(default)]
   api_key:                    String,
   #[serde(default)]
   sub_id:                     String,
   #[serde(default)]
   smart_link_url:             String,
   #[serde(default)]
   verification_meta:          String,
   #[serde(default)]
   script_tag:                 String,
   #[serde(default)]
   sidebar_left_html:          String,
   #[serde(default)]
   sidebar_right_html:         String,
   #[serde(default)]
   footer_html:                String,
   #[serde(default)]
   domain:                     String,
   #[serde(default)]
   filename:                   String,
   #[serde(default)]
   content:                    String,
   #[serde(default)]
   title:                      String,
   #[serde(default)]
   url:                        String,
   #[serde(default)]
   from_date:                  String,
   #[serde(default)]
   to_date:                    String,
   #[serde(default)]
   tags:                       String,
   #[serde(default)]
   group_by:                   String,
}

pub(super) fn router() -> Router<AppState> {
   Router::new().route(ADS_ADMIN_PATH, get(page).post(update))
}

fn default_report_dates() -> (String, String) {
   let today = OffsetDateTime::now_utc().date();
   let week_ago = today - time::Duration::days(7);
   let fmt = |d: time::Date| format!("{:04}-{:02}-{:02}", d.year(), u8::from(d.month()), d.day());
   (fmt(week_ago), fmt(today))
}

fn parse_u32(raw: &str, fallback: u32) -> u32 {
   raw.trim().parse().unwrap_or(fallback)
}

fn parse_u64(raw: &str, fallback: u64) -> u64 {
   raw.trim().parse().unwrap_or(fallback)
}

fn notice_text(key: Option<&str>) -> Option<&'static str> {
   match key {
      Some("preset_light") => Some("Preset applied: Light (In-Page Push floater only)."),
      Some("preset_balanced") => {
         Some(
            "Preset applied: Balanced (Pop/New Tab with network capping + Anti-AdBlock + In-Page \
             Push).",
         )
      },
      Some("preset_high") => {
         Some("Preset applied: High revenue (all 4 formats + Anti-AdBlock Pop active).")
      },
      Some("preset_max") => {
         Some("Preset applied: Maximum revenue (all 4 formats + Anti-AdBlock at 0m cooldown).")
      },
      Some("preset_off") => Some("Temporary ads disabled across all 7 domains."),
      Some("saved_formats") => {
         Some("Ad format toggles, cooldowns, and pacing saved and live immediately.")
      },
      Some("saved_global") => Some("Custom ad slots and API settings saved to Postgres."),
      Some("saved_domain") => Some("Per-domain ad override updated."),
      Some("saved_file") => Some("Root verification/service-worker file saved."),
      Some("deleted_file") => Some("Root verification/service-worker file removed."),
      Some("reset") => Some("Reverted to [ads] in config/teapot.toml."),
      _ => None,
   }
}

fn see_notice(key: &str) -> Response {
   Redirect::to(&format!("{ADS_ADMIN_PATH}?notice={key}")).into_response()
}

fn see_error(msg: &str) -> Response {
   let mut ser = form_urlencoded::Serializer::new(String::new());
   ser.append_pair("error", msg);
   Redirect::to(&format!("{ADS_ADMIN_PATH}?{}", ser.finish())).into_response()
}

fn render_page(
   state: &AppState,
   theme: &str,
   notice: Option<&str>,
   error: Option<&str>,
   api_output: Option<&str>,
) -> Response {
   let status = state.ads.status();
   let (default_from, default_to) = default_report_dates();
   let all_tags_csv = state
      .ads
      .all_tag_ids()
      .into_iter()
      .map(|id| id.to_string())
      .collect::<Vec<_>>()
      .join(",");
   let html = view::ads(theme, &AdsAdminPage {
      status: &status,
      notice,
      error,
      api_output,
      default_from: &default_from,
      default_to: &default_to,
      all_tags_csv: &all_tags_csv,
   });
   // A same-origin form POST must carry its real Origin, not `Origin: null`
   // from the site-wide `no-referrer` policy.
   (
      [
         (
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/html; charset=utf-8"),
         ),
         (
            header::REFERRER_POLICY,
            HeaderValue::from_static("same-origin"),
         ),
      ],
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
   if state.ads.unread() {
      let _ = tokio::time::timeout(Duration::from_secs(3), state.ads.restore()).await;
   }
   render_page(
      &state,
      &theme,
      notice_text(query.notice.as_deref()),
      query.error.as_deref(),
      None,
   )
}

async fn update(
   State(state): State<AppState>,
   jar: CookieJar,
   headers: HeaderMap,
   Form(form): Form<AdsForm>,
) -> Response {
   let origin = current_origin(state.config.url_prefix());
   if cross_origin(&headers, &origin) {
      return (
         StatusCode::FORBIDDEN,
         "Cross-origin requests are not permitted.",
      )
         .into_response();
   }
   let theme = Prefs::from_cookies(&jar, &state.config).theme;
   if !administrator(&state, &jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }

   match form.action.as_str() {
      "preset" => {
         let mut cfg = state.ads.settings();
         let key = match form.preset.as_str() {
            "light" => {
               cfg.enabled = true;
               cfg.in_page_push = true;
               cfg.in_page_push_cooldown_mins = 0;
               cfg.interstitial = false;
               cfg.lightbox = false;
               cfg.pop = false;
               cfg.anti_adblock_pop = false;
               cfg.delay_page_views = 0;
               cfg.heavy_delay_secs = 3;
               cfg.ads_on_home = true;
               cfg.heavy_on_home = false;
               cfg.show_support_rail = true;
               cfg.show_mobile_bar = true;
               "preset_light"
            },
            "balanced" => {
               cfg.enabled = true;
               cfg.in_page_push = true;
               cfg.in_page_push_cooldown_mins = 0;
               cfg.interstitial = false;
               cfg.interstitial_cooldown_mins = 10;
               cfg.lightbox = false;
               cfg.lightbox_cooldown_mins = 15;
               cfg.pop = true;
               cfg.anti_adblock_pop = true;
               cfg.pop_cooldown_mins = 0;
               cfg.delay_page_views = 0;
               cfg.heavy_delay_secs = 2;
               cfg.ads_on_home = true;
               cfg.heavy_on_home = true;
               cfg.show_support_rail = true;
               cfg.show_mobile_bar = true;
               "preset_balanced"
            },
            "high" => {
               cfg.enabled = true;
               cfg.in_page_push = true;
               cfg.in_page_push_cooldown_mins = 0;
               cfg.interstitial = true;
               cfg.interstitial_cooldown_mins = 3;
               cfg.lightbox = true;
               cfg.lightbox_cooldown_mins = 10;
               cfg.pop = true;
               cfg.anti_adblock_pop = true;
               cfg.pop_cooldown_mins = 5;
               cfg.delay_page_views = 0;
               cfg.heavy_delay_secs = 1;
               cfg.ads_on_home = true;
               cfg.heavy_on_home = true;
               cfg.show_support_rail = true;
               cfg.show_mobile_bar = true;
               "preset_high"
            },
            "max" => {
               cfg.enabled = true;
               cfg.in_page_push = true;
               cfg.in_page_push_cooldown_mins = 0;
               cfg.interstitial = true;
               cfg.interstitial_cooldown_mins = 0;
               cfg.lightbox = true;
               cfg.lightbox_cooldown_mins = 0;
               cfg.pop = true;
               cfg.anti_adblock_pop = true;
               cfg.pop_cooldown_mins = 0;
               cfg.delay_page_views = 0;
               cfg.heavy_delay_secs = 0;
               cfg.ads_on_home = true;
               cfg.heavy_on_home = true;
               cfg.show_support_rail = true;
               cfg.show_mobile_bar = true;
               "preset_max"
            },
            "off" => {
               cfg.enabled = false;
               "preset_off"
            },
            _ => return see_error("Unknown preset."),
         };
         match state.ads.save(cfg).await {
            Ok(()) => see_notice(key),
            Err(err) => see_error(&err),
         }
      },
      "save_formats" => {
         let mut cfg = state.ads.settings();
         cfg.enabled = form.enabled == "1";
         cfg.in_page_push = form.in_page_push == "1";
         cfg.in_page_push_cooldown_mins =
            parse_u32(&form.in_page_push_cooldown_mins, cfg.in_page_push_cooldown_mins);
         cfg.in_page_push_tag_id = parse_u64(&form.in_page_push_tag_id, cfg.in_page_push_tag_id);
         cfg.interstitial = form.interstitial == "1";
         cfg.interstitial_cooldown_mins =
            parse_u32(&form.interstitial_cooldown_mins, cfg.interstitial_cooldown_mins);
         cfg.interstitial_tag_id = parse_u64(&form.interstitial_tag_id, cfg.interstitial_tag_id);
         cfg.lightbox = form.lightbox == "1";
         cfg.lightbox_cooldown_mins =
            parse_u32(&form.lightbox_cooldown_mins, cfg.lightbox_cooldown_mins);
         cfg.lightbox_tag_id = parse_u64(&form.lightbox_tag_id, cfg.lightbox_tag_id);
         cfg.pop = form.pop == "1";
         cfg.anti_adblock_pop = form.anti_adblock_pop == "1";
         cfg.pop_cooldown_mins = parse_u32(&form.pop_cooldown_mins, cfg.pop_cooldown_mins);
         cfg.pop_tag_id = parse_u64(&form.pop_tag_id, cfg.pop_tag_id);
         cfg.delay_page_views = parse_u32(&form.delay_page_views, cfg.delay_page_views);
         cfg.heavy_delay_secs = parse_u32(&form.heavy_delay_secs, cfg.heavy_delay_secs);
         cfg.ads_on_home = form.ads_on_home == "1";
         cfg.heavy_on_home = form.heavy_on_home == "1";
         cfg.show_support_rail = form.show_support_rail == "1";
         cfg.support_rail_cooldown_mins =
            parse_u32(&form.support_rail_cooldown_mins, cfg.support_rail_cooldown_mins);
         cfg.show_mobile_bar = form.show_mobile_bar == "1";
         cfg.mobile_bar_cooldown_mins =
            parse_u32(&form.mobile_bar_cooldown_mins, cfg.mobile_bar_cooldown_mins);
         if !form.script_base_url.trim().is_empty() {
            cfg.script_base_url = form.script_base_url;
         }
         match state.ads.save(cfg).await {
            Ok(()) => see_notice("saved_formats"),
            Err(err) => see_error(&err),
         }
      },
      "save_global" => {
         let mut cfg = state.ads.settings();
         if !form.api_key.trim().is_empty() {
            cfg.api_key = form.api_key.trim().to_owned();
         }
         cfg.sub_id = form.sub_id;
         cfg.smart_link_url = form.smart_link_url;
         cfg.verification_meta = form.verification_meta;
         cfg.script_tag = form.script_tag;
         cfg.sidebar_left_html = form.sidebar_left_html;
         cfg.sidebar_right_html = form.sidebar_right_html;
         cfg.footer_html = form.footer_html;
         match state.ads.save(cfg).await {
            Ok(()) => see_notice("saved_global"),
            Err(err) => see_error(&err),
         }
      },
      "save_domain" => {
         let domain = form.domain.trim().to_ascii_lowercase();
         if !APEX_HOSTS.contains(&domain.as_str()) {
            return see_error("Unknown domain selected.");
         }
         let mut cfg = state.ads.settings();
         let existing = cfg.domains.get(&domain).cloned().unwrap_or_default();
         let ov = DomainAdsConfig {
            in_page_push_tag_id: if form.in_page_push_tag_id.trim().is_empty() {
               existing.in_page_push_tag_id
            } else {
               parse_u64(&form.in_page_push_tag_id, existing.in_page_push_tag_id)
            },
            interstitial_tag_id: if form.interstitial_tag_id.trim().is_empty() {
               existing.interstitial_tag_id
            } else {
               parse_u64(&form.interstitial_tag_id, existing.interstitial_tag_id)
            },
            lightbox_tag_id:     if form.lightbox_tag_id.trim().is_empty() {
               existing.lightbox_tag_id
            } else {
               parse_u64(&form.lightbox_tag_id, existing.lightbox_tag_id)
            },
            pop_tag_id:          if form.pop_tag_id.trim().is_empty() {
               existing.pop_tag_id
            } else {
               parse_u64(&form.pop_tag_id, existing.pop_tag_id)
            },
            script_tag:          form.script_tag,
            sidebar_left_html:   form.sidebar_left_html,
            sidebar_right_html:  form.sidebar_right_html,
            footer_html:         form.footer_html,
            smart_link_url:      if form.smart_link_url.trim().is_empty() {
               existing.smart_link_url
            } else {
               form.smart_link_url
            },
            verification_meta:   if form.verification_meta.trim().is_empty() {
               existing.verification_meta
            } else {
               form.verification_meta
            },
         };
         cfg.domains.insert(domain, ov);
         match state.ads.save(cfg).await {
            Ok(()) => see_notice("saved_domain"),
            Err(err) => see_error(&err),
         }
      },
      "save_file" => {
         let name = form.filename.trim().trim_start_matches('/').to_owned();
         if !is_safe_verification_filename(&name) {
            return see_error(
               "Filename must be 3-128 chars, contain a dot (like verify.html or sw.js), and use \
                only letters, digits, dots, dashes, or underscores.",
            );
         }
         if form.content.len() > 64 * 1024 {
            return see_error("Verification file must be 64 KiB or smaller.");
         }
         let mut cfg = state.ads.settings();
         cfg.verification_files.insert(name, form.content);
         match state.ads.save(cfg).await {
            Ok(()) => see_notice("saved_file"),
            Err(err) => see_error(&err),
         }
      },
      "delete_file" => {
         let name = form.filename.trim().trim_start_matches('/');
         let mut cfg = state.ads.settings();
         cfg.verification_files.remove(name);
         match state.ads.save(cfg).await {
            Ok(()) => see_notice("deleted_file"),
            Err(err) => see_error(&err),
         }
      },
      "reset" => {
         match state.ads.reset().await {
            Ok(()) => see_notice("reset"),
            Err(err) => see_error(&err),
         }
      },
      "test_locker" => {
         match state
            .ads
            .create_content_locker(&form.title, &form.url, "", &form.sub_id)
            .await
         {
            Ok(result) => {
               let out = format!(
                  "Created Content Locker link:\ndesturl: {}\nshort:   {}\ntitle:   {}\nurl:     {}",
                  result.desturl, result.short, result.title, result.url
               );
               render_page(
                  &state,
                  &theme,
                  Some("Content locker API succeeded."),
                  None,
                  Some(&out),
               )
            },
            Err(err) => render_page(&state, &theme, None, Some(&err), None),
         }
      },
      "fetch_reports" => {
         match state
            .ads
            .fetch_reports(&form.from_date, &form.to_date, &form.tags, &form.group_by)
            .await
         {
            Ok(json) => {
               render_page(
                  &state,
                  &theme,
                  Some("Fetched the ad revenue report."),
                  None,
                  Some(&json),
               )
            },
            Err(err) => render_page(&state, &theme, None, Some(&err), None),
         }
      },
      _ => see_error("Unknown ads action."),
   }
}
