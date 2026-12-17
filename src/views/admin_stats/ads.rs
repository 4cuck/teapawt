//! The Ads control panel at `/admin/stats/ads`.
//!
//! Lets an administrator switch one-click revenue intensity presets, toggle
//! individual Ad network formats (In-Page Push, Interstitial, Lightbox, PopUnder,
//! Anti-AdBlock Pop), tune per-format cooldowns and delays, manage per-domain
//! tag IDs across all 7 domains, edit sidebar/footer slots, manage verification
//! meta/files, and query live Ad network revenue reports — all without restarting.

use maud::{
   Markup,
   html,
};

use super::frame;
use crate::{
   ads::AdsStatus,
   utils::host::APEX_HOSTS,
};

pub(crate) const ADS_ADMIN_PATH: &str = "/admin/stats/ads";

pub(crate) struct AdsAdminPage<'a> {
   pub status:        &'a AdsStatus,
   pub notice:        Option<&'a str>,
   pub error:         Option<&'a str>,
   pub api_output:    Option<&'a str>,
   pub default_from:  &'a str,
   pub default_to:    &'a str,
   pub all_tags_csv:  &'a str,
}

fn active_preset_label(cfg: &crate::config::AdsConfig) -> &'static str {
   if !cfg.enabled {
      return "Off";
   }
   if cfg.in_page_push
      && !cfg.interstitial
      && !cfg.lightbox
      && !cfg.pop
   {
      return "Light";
   }
   if cfg.in_page_push
      && !cfg.interstitial
      && !cfg.lightbox
      && cfg.pop
      && cfg.pop_cooldown_mins == 0
   {
      return "Balanced";
   }
   if cfg.in_page_push
      && cfg.interstitial
      && cfg.lightbox
      && cfg.pop
      && cfg.interstitial_cooldown_mins == 0
      && cfg.lightbox_cooldown_mins == 0
      && cfg.pop_cooldown_mins == 0
   {
      return "Maximum";
   }
   if cfg.in_page_push
      && cfg.interstitial
      && cfg.lightbox
      && cfg.pop
      && cfg.interstitial_cooldown_mins == 3
      && cfg.lightbox_cooldown_mins == 10
      && cfg.pop_cooldown_mins == 5
   {
      return "High revenue";
   }
   "Custom"
}

fn active_formats_summary(cfg: &crate::config::AdsConfig) -> String {
   if !cfg.enabled {
      return "None (ads disabled)".to_owned();
   }
   let mut parts = Vec::new();
   if cfg.in_page_push {
      parts.push(format!("In-Page Push ({}m)", cfg.in_page_push_cooldown_mins));
   }
   if cfg.interstitial {
      parts.push(format!("Interstitial ({}m)", cfg.interstitial_cooldown_mins));
   }
   if cfg.lightbox {
      parts.push(format!("Lightbox ({}m)", cfg.lightbox_cooldown_mins));
   }
   if cfg.pop {
      if cfg.anti_adblock_pop && !cfg.anti_adblock_script.is_empty() {
         parts.push(format!("Pop + Anti-AdBlock ({}m)", cfg.pop_cooldown_mins));
      } else {
         parts.push(format!("Pop ({}m)", cfg.pop_cooldown_mins));
      }
   }
   if parts.is_empty() {
      "Support rail / custom snippets only".to_owned()
   } else {
      parts.join(" · ")
   }
}

pub(crate) fn ads(theme: &str, page: &AdsAdminPage<'_>) -> Markup {
   let cfg = &page.status.settings;
   let preset = active_preset_label(cfg);
   let formats_summary = active_formats_summary(cfg);

   frame(theme, "Ads", "ads", None, html! {
      header class="admin-page-header" {
         p class="admin-eyebrow" { "Operations / monetization" }
         h1 { "Temporary ads" }
         p {
            "Loaded through the uncached "
            code { "/.ads/loader.js" }
            " endpoint so Cloudflare keeps caching HTML pages while signed-in Search Pass holders, "
            code { "/search-pass*" }
            ", admins, donations, embeds, RSS, API, and crawlers stay 100% ad-free."
         }
      }

      @if let Some(notice) = page.notice {
         p class="admin-notice admin-notice--ok" role="status" { (notice) }
      }
      @if let Some(err) = page.error {
         p class="admin-notice admin-notice--warn" role="alert" { (err) }
      }
      @if let Some(err) = &page.status.store_error {
         p class="admin-notice admin-notice--warn" { "Postgres ad settings warning: " (err) }
      }

      section class=(if cfg.enabled { "admin-gate-card" } else { "admin-gate-card admin-gate-card--warn" }) aria-labelledby="ads-status-heading" {
         div class="admin-gate-header" {
            strong id="ads-status-heading" { "Live status & one-click presets (all 7 domains)" }
            span class=(if cfg.enabled { "admin-badge admin-badge--ok" } else { "admin-badge admin-badge--neutral" }) {
               (if cfg.enabled { format!("Enabled · {preset}") } else { "Disabled".to_owned() })
            }
         }
         dl class="admin-gate-facts" {
            div {
               dt { "Active formats" }
               dd { (formats_summary) }
            }
            div {
               dt { "Anti-AdBlock Pop script" }
               dd {
                  @if cfg.anti_adblock_script.is_empty() {
                     "Not configured"
                  } @else if cfg.anti_adblock_pop && cfg.pop && cfg.enabled {
                     "Active (served on demand at /.ads/aab.js)"
                  } @else {
                     "Loaded in config (currently toggled off)"
                  }
               }
            }
            div {
               dt { "Source" }
               dd {
                  @if page.status.saved_at.is_some() {
                     "Saved in Postgres (overrides teapot.toml)"
                  } @else {
                     "config/teapot.toml"
                  }
               }
            }
            div {
               dt { "Domains covered" }
               dd { (APEX_HOSTS.join(", ")) }
            }
         }

         p class="admin-gate-detail" {
            "Switch monetization intensity live across all 7 domains without a restart:"
         }
         div class="admin-action-buttons admin-preset-row" {
            form action=(ADS_ADMIN_PATH) method="post" {
               input type="hidden" name="action" value="preset";
               input type="hidden" name="preset" value="light";
               button class=(if preset == "Light" { "admin-btn admin-btn--primary" } else { "admin-btn" }) type="submit" title="In-Page Push only, zero popups or overlays" {
                  "Light (Floater only)"
               }
            }
            form action=(ADS_ADMIN_PATH) method="post" {
               input type="hidden" name="action" value="preset";
               input type="hidden" name="preset" value="balanced";
               button class=(if preset == "Balanced" { "admin-btn admin-btn--primary" } else { "admin-btn" }) type="submit" title="Pop/New Tab (Ad network capping) + Anti-AdBlock + In-Page Push; no Interstitial/Lightbox overlays" {
                  "Balanced (New Tab + Floater)"
               }
            }
            form action=(ADS_ADMIN_PATH) method="post" {
               input type="hidden" name="action" value="preset";
               input type="hidden" name="preset" value="high";
               button class=(if preset == "High revenue" { "admin-btn admin-btn--primary" } else { "admin-btn" }) type="submit" title="All 4 formats + Anti-AdBlock: Interstitial 3m, Lightbox 10m, Pop 5m, heavy on /" {
                  "High revenue"
               }
            }
            form action=(ADS_ADMIN_PATH) method="post" {
               input type="hidden" name="action" value="preset";
               input type="hidden" name="preset" value="max";
               button class=(if preset == "Maximum" { "admin-btn admin-btn--primary" } else { "admin-btn" }) type="submit" title="All 4 formats + Anti-AdBlock at 0m cooldown (full Ad network capping)" {
                  "Maximum (0m cap)"
               }
            }
            form action=(ADS_ADMIN_PATH) method="post" {
               input type="hidden" name="action" value="preset";
               input type="hidden" name="preset" value="off";
               button class=(if preset == "Off" { "admin-btn admin-btn--primary" } else { "admin-btn" }) type="submit" {
                  "Turn ads off"
               }
            }
            @if page.status.saved_at.is_some() {
               form action=(ADS_ADMIN_PATH) method="post" {
                  input type="hidden" name="action" value="reset";
                  button class="admin-btn" type="submit" { "Reset to teapot.toml" }
               }
            }
            a class="admin-btn" href="/.ads/status" target="_blank" { "Inspect /.ads/status" }
         }
      }

      section class="admin-stats-panel" aria-labelledby="ads-formats-heading" {
         h2 id="ads-formats-heading" { "Ad formats, frequency caps & pacing" }
         p class="admin-gate-detail" {
            "Toggle each Ad network format independently and set a per-browser cooldown in minutes ("
            code { "0" }
            " = load on every eligible page and let Ad network handle capping). All changes take effect immediately on every domain."
         }
         form class="admin-form-stack" action=(ADS_ADMIN_PATH) method="post" {
            input type="hidden" name="action" value="save_formats";

            label class="admin-check-row" {
               input type="checkbox" name="enabled" value="1" checked[cfg.enabled];
               strong { "Master switch: enable temporary ads & front-page notice" }
            }

            div class="admin-format-grid" {
               fieldset class="provider-row" {
                  legend { "In-Page Push (Native Floater · op=32)" }
                  p class="admin-gate-detail" { "Small floating corner notification; least intrusive, works on desktop & mobile." }
                  label class="admin-check-row" {
                     input type="checkbox" name="in_page_push" value="1" checked[cfg.in_page_push];
                     " Enable In-Page Push"
                  }
                  div class="admin-field-grid" {
                     label class="admin-filter-field" {
                        "Cooldown (minutes, 0 = every page)"
                        input type="number" name="in_page_push_cooldown_mins" min="0" max="1440" value=(cfg.in_page_push_cooldown_mins);
                     }
                     label class="admin-filter-field" {
                        "Fallback tag ID"
                        input type="number" name="in_page_push_tag_id" min="0" value=(cfg.in_page_push_tag_id);
                     }
                  }
               }

               fieldset class="provider-row" {
                  legend { "Interstitial (5s floating banner · op=15)" }
                  p class="admin-gate-detail" { "Centered floating banner for 5 seconds; noticeably higher CPM without opening tabs." }
                  label class="admin-check-row" {
                     input type="checkbox" name="interstitial" value="1" checked[cfg.interstitial];
                     " Enable Interstitial"
                  }
                  div class="admin-field-grid" {
                     label class="admin-filter-field" {
                        "Cooldown (minutes, 0 = Ad network cap)"
                        input type="number" name="interstitial_cooldown_mins" min="0" max="1440" value=(cfg.interstitial_cooldown_mins);
                     }
                     label class="admin-filter-field" {
                        "Fallback tag ID"
                        input type="number" name="interstitial_tag_id" min="0" value=(cfg.interstitial_tag_id);
                     }
                  }
               }

               fieldset class="provider-row" {
                  legend { "Lightbox (75% closable overlay · op=62)" }
                  p class="admin-gate-detail" { "Large high-engagement overlay that can be dismissed with one click." }
                  label class="admin-check-row" {
                     input type="checkbox" name="lightbox" value="1" checked[cfg.lightbox];
                     " Enable Lightbox"
                  }
                  div class="admin-field-grid" {
                     label class="admin-filter-field" {
                        "Cooldown (minutes, 0 = Ad network cap)"
                        input type="number" name="lightbox_cooldown_mins" min="0" max="1440" value=(cfg.lightbox_cooldown_mins);
                     }
                     label class="admin-filter-field" {
                        "Fallback tag ID"
                        input type="number" name="lightbox_tag_id" min="0" value=(cfg.lightbox_tag_id);
                     }
                  }
               }

               fieldset class="provider-row" {
                  legend { "Pop / PopUnder (highest eCPM · op=2)" }
                  p class="admin-gate-detail" { "Highest-paying Ad network format. Anti-AdBlock fallback loads on demand from /.ads/aab.js when Pop is eligible." }
                  label class="admin-check-row" {
                     input type="checkbox" name="pop" value="1" checked[cfg.pop];
                     " Enable Pop / PopUnder"
                  }
                  label class="admin-check-row" {
                     input type="checkbox" name="anti_adblock_pop" value="1" checked[cfg.anti_adblock_pop];
                     " Enable Anti-AdBlock Pop fallback (recovers adblock revenue)"
                  }
                  div class="admin-field-grid" {
                     label class="admin-filter-field" {
                        "Cooldown (minutes, 0 = Ad network cap)"
                        input type="number" name="pop_cooldown_mins" min="0" max="1440" value=(cfg.pop_cooldown_mins);
                     }
                     label class="admin-filter-field" {
                        "Fallback tag ID"
                        input type="number" name="pop_tag_id" min="0" value=(cfg.pop_tag_id);
                     }
                  }
               }
            }

            fieldset class="provider-row" {
               legend { "Pacing, homepage rules & support UI" }
               div class="admin-field-grid" {
                  label class="admin-filter-field" {
                     "Skip heavy formats on first N page views"
                     input type="number" name="delay_page_views" min="0" max="50" value=(cfg.delay_page_views);
                  }
                  label class="admin-filter-field" {
                     "Delay Interstitial / Lightbox (seconds)"
                     input type="number" name="heavy_delay_secs" min="0" max="60" value=(cfg.heavy_delay_secs);
                  }
                  label class="admin-filter-field" {
                     "Desktop rail dismiss cooldown (mins)"
                     input type="number" name="support_rail_cooldown_mins" min="0" max="10080" value=(cfg.support_rail_cooldown_mins);
                  }
                  label class="admin-filter-field" {
                     "Mobile bottom bar dismiss cooldown (mins)"
                     input type="number" name="mobile_bar_cooldown_mins" min="0" max="10080" value=(cfg.mobile_bar_cooldown_mins);
                  }
               }
               div class="admin-field-grid" {
                  label class="admin-check-row" {
                     input type="checkbox" name="ads_on_home" value="1" checked[cfg.ads_on_home];
                     " Load ads on homepage (/)"
                  }
                  label class="admin-check-row" {
                     input type="checkbox" name="heavy_on_home" value="1" checked[cfg.heavy_on_home];
                     " Allow heavy formats (Pop/Interstitial/Lightbox) on /"
                  }
                  label class="admin-check-row" {
                     input type="checkbox" name="show_support_rail" value="1" checked[cfg.show_support_rail];
                     " Show desktop side-rail upsell card (>= 1340px)"
                  }
                  label class="admin-check-row" {
                     input type="checkbox" name="show_mobile_bar" value="1" checked[cfg.show_mobile_bar];
                     " Show compact sticky bottom bar (< 1340px / mobile)"
                  }
               }
               label class="admin-filter-field" {
                  "Ad network tag loader URL prefix"
                  input type="url" name="script_base_url" value=(cfg.script_base_url);
               }
            }

            div class="admin-action-buttons" {
               button class="admin-btn admin-btn--primary" type="submit" { "Save format & pacing settings" }
            }
         }
      }

      section class="admin-stats-panel" aria-labelledby="ads-domains-heading" {
         h2 id="ads-domains-heading" { "Per-domain tag IDs & overrides (all 7 domains)" }
         p class="admin-gate-detail" {
            "Each domain uses its own verified Ad network tag IDs so impressions and revenue are tracked separately in Ad network. Leave any field 0 or blank to inherit the global fallback."
         }
         div class="admin-table-wrap" {
            table class="admin-table" {
               thead {
                  tr {
                     th { "Domain" }
                     th { "In-Page Push" }
                     th { "Interstitial" }
                     th { "Lightbox" }
                     th { "Pop" }
                     th { "Smart Link" }
                     th { "Meta" }
                  }
               }
               tbody {
                  @for host in APEX_HOSTS {
                     @let ov = cfg.domains.get(*host);
                     @let ipp = ov.map_or(0, |d| d.in_page_push_tag_id);
                     @let inter = ov.map_or(0, |d| d.interstitial_tag_id);
                     @let lb = ov.map_or(0, |d| d.lightbox_tag_id);
                     @let pop = ov.map_or(0, |d| d.pop_tag_id);
                     tr {
                        td { code { (*host) } }
                        td { (if ipp > 0 { ipp.to_string() } else { format!("({})", cfg.in_page_push_tag_id) }) }
                        td { (if inter > 0 { inter.to_string() } else { format!("({})", cfg.interstitial_tag_id) }) }
                        td { (if lb > 0 { lb.to_string() } else { format!("({})", cfg.lightbox_tag_id) }) }
                        td { (if pop > 0 { pop.to_string() } else { format!("({})", cfg.pop_tag_id) }) }
                        td {
                           (if ov.is_some_and(|d| !d.smart_link_url.is_empty()) {
                              "Custom"
                           } else if !cfg.smart_link_url.is_empty() {
                              "Global"
                           } else {
                              "—"
                           })
                        }
                        td {
                           (if let Some(meta) = ov.map(|d| d.verification_meta.as_str()).filter(|s| !s.is_empty()) {
                              meta
                           } else if !cfg.verification_meta.is_empty() {
                              cfg.verification_meta.as_str()
                           } else {
                              "—"
                           })
                        }
                     }
                  }
               }
            }
         }
         form class="admin-form-stack" action=(ADS_ADMIN_PATH) method="post" {
            input type="hidden" name="action" value="save_domain";
            div class="admin-field-grid" {
               label class="admin-filter-field" {
                  "Domain"
                  select name="domain" {
                     @for host in APEX_HOSTS {
                        option value=(*host) { (*host) }
                     }
                  }
               }
               label class="admin-filter-field" {
                  "In-Page Push tag ID (0 = inherit)"
                  input type="number" name="in_page_push_tag_id" min="0" placeholder="e.g. 1738881";
               }
               label class="admin-filter-field" {
                  "Interstitial tag ID (0 = inherit)"
                  input type="number" name="interstitial_tag_id" min="0" placeholder="e.g. 1738882";
               }
               label class="admin-filter-field" {
                  "Lightbox tag ID (0 = inherit)"
                  input type="number" name="lightbox_tag_id" min="0" placeholder="e.g. 1738884";
               }
               label class="admin-filter-field" {
                  "Pop tag ID (0 = inherit)"
                  input type="number" name="pop_tag_id" min="0" placeholder="e.g. 1738827";
               }
               label class="admin-filter-field" {
                  "Domain verification meta"
                  input type="text" name="verification_meta" maxlength="256" placeholder="Leave blank to inherit";
               }
               label class="admin-filter-field" {
                  "Domain Smart Link URL"
                  input type="url" name="smart_link_url" placeholder="Leave blank to inherit";
               }
            }
            label class="admin-filter-field" {
               "Extra domain script tag (optional)"
               textarea name="script_tag" rows="2" {}
            }
            div class="admin-field-grid" {
               label class="admin-filter-field" {
                  "Domain left sidebar HTML"
                  textarea name="sidebar_left_html" rows="2" {}
               }
               label class="admin-filter-field" {
                  "Domain right sidebar HTML"
                  textarea name="sidebar_right_html" rows="2" {}
               }
               label class="admin-filter-field" {
                  "Domain footer HTML"
                  textarea name="footer_html" rows="2" {}
               }
            }
            div class="admin-action-buttons" {
               button class="admin-btn" type="submit" { "Update domain override" }
            }
         }
      }

      section class="admin-stats-panel" aria-labelledby="ads-global-heading" {
         h2 id="ads-global-heading" { "Custom slots, Smart Link & API key" }
         p class="admin-gate-detail" {
            "Add custom sidebar banners (170px desktop margins on >= 1340px screens), footer banners, extra script tags, or rotate your Ad network API key."
         }
         form class="admin-form-stack" action=(ADS_ADMIN_PATH) method="post" {
            input type="hidden" name="action" value="save_global";

            div class="admin-field-grid" {
               label class="admin-filter-field" {
                  "Ad network API key (leave blank to keep current)"
                  input type="password" name="api_key" autocomplete="off" placeholder=(if cfg.configured() { "Configured — enter new key to rotate" } else { "64-char hex Ad network API key" });
               }
               label class="admin-filter-field" {
                  "Ad network sub_id (optional, max 7 chars)"
                  input type="text" name="sub_id" maxlength="7" value=(cfg.sub_id) placeholder="e.g. teapawt";
               }
               label class="admin-filter-field" {
                  "Global verification meta (verification meta name)"
                  input type="text" name="verification_meta" maxlength="256" value=(cfg.verification_meta) placeholder="content value from Ad network meta tag";
               }
               label class="admin-filter-field" {
                  "Global Smart Link / sponsor URL"
                  input type="url" name="smart_link_url" value=(cfg.smart_link_url) placeholder="https://...";
               }
            }

            label class="admin-filter-field" {
               "Extra global head script tag(s) (in addition to the format toggles above)"
               textarea name="script_tag" rows="3" placeholder="<script data-cfasync=\"false\" src=\"https://...\"></script>" { (cfg.script_tag) }
            }
            div class="admin-field-grid" {
               label class="admin-filter-field" {
                  "Left desktop sidebar HTML / script"
                  textarea name="sidebar_left_html" rows="3" placeholder="Optional banner/native snippet for left rail" { (cfg.sidebar_left_html) }
               }
               label class="admin-filter-field" {
                  "Right desktop sidebar HTML / script"
                  textarea name="sidebar_right_html" rows="3" placeholder="Optional banner/native snippet (replaces support card)" { (cfg.sidebar_right_html) }
               }
               label class="admin-filter-field" {
                  "Footer / bottom slot HTML / script"
                  textarea name="footer_html" rows="3" placeholder="Optional banner snippet below the feed" { (cfg.footer_html) }
               }
            }

            div class="admin-action-buttons" {
               button class="admin-btn admin-btn--primary" type="submit" { "Save custom slots & key" }
            }
         }
      }

      section class="admin-stats-panel" aria-labelledby="ads-files-heading" {
         h2 id="ads-files-heading" { "Root verification / service-worker files" }
         p class="admin-gate-detail" {
            "Served immediately at "
            code { "/{filename}" }
            " on all 7 domains (e.g. Ad network ownership files or Push service workers)."
         }
         @if !cfg.verification_files.is_empty() {
            div class="admin-table-wrap" {
               table class="admin-table" {
                  thead {
                     tr {
                        th { "Path" }
                        th { "Size" }
                        th { "Action" }
                     }
                  }
                  tbody {
                     @for (name, body) in &cfg.verification_files {
                        tr {
                           td { a href=(format!("/{name}")) target="_blank" { code { "/" (name) } } }
                           td { (body.len()) " bytes" }
                           td {
                              form action=(ADS_ADMIN_PATH) method="post" {
                                 input type="hidden" name="action" value="delete_file";
                                 input type="hidden" name="filename" value=(name);
                                 button class="admin-btn" type="submit" { "Remove" }
                              }
                           }
                        }
                     }
                  }
               }
            }
         }
         form class="admin-form-stack" action=(ADS_ADMIN_PATH) method="post" {
            input type="hidden" name="action" value="save_file";
            div class="admin-field-grid" {
               label class="admin-filter-field" {
                  "Filename (must contain a dot, e.g. verify.html or sw.js)"
                  input type="text" name="filename" maxlength="128" placeholder="verify.html" required;
               }
               label class="admin-filter-field" {
                  "File contents"
                  textarea name="content" rows="2" required {}
               }
            }
            div class="admin-action-buttons" {
               button class="admin-btn" type="submit" { "Save root file" }
            }
         }
      }

      section class="admin-stats-panel" aria-labelledby="ads-api-heading" {
         h2 id="ads-api-heading" { "Ad network revenue reports & Content Locker API" }
         @if let Some(output) = page.api_output {
            pre class="admin-code-output" { (output) }
         }
         div class="admin-field-grid" {
            form class="admin-form-stack" action=(ADS_ADMIN_PATH) method="post" {
               input type="hidden" name="action" value="fetch_reports";
               h3 { "Fetch Ad network revenue report (all 7 domains pre-filled)" }
               div class="admin-field-grid" {
                  label class="admin-filter-field" {
                     "From (YYYY-MM-DD)"
                     input type="text" name="from_date" value=(page.default_from);
                  }
                  label class="admin-filter-field" {
                     "To (YYYY-MM-DD)"
                     input type="text" name="to_date" value=(page.default_to);
                  }
               }
               label class="admin-filter-field" {
                  "Tag IDs (comma-separated — all 28 domain tags pre-filled)"
                  input type="text" name="tags" value=(page.all_tags_csv);
               }
               label class="admin-filter-field" {
                  "Group by"
                  select name="group_by" {
                     option value="report_date" { "report_date (daily total)" }
                     option value="tags" { "tags (per domain & format)" }
                     option value="country_code" { "country_code" }
                     option value="subid" { "subid" }
                  }
               }
               button class="admin-btn admin-btn--primary" type="submit" disabled[!cfg.configured()] { "Fetch Ad network revenue report" }
            }

            form class="admin-form-stack" action=(ADS_ADMIN_PATH) method="post" {
               input type="hidden" name="action" value="test_locker";
               h3 { "Create Content Locker link via API" }
               label class="admin-filter-field" {
                  "Title (max 30 chars)"
                  input type="text" name="title" maxlength="30" value="Support teapawt";
               }
               label class="admin-filter-field" {
                  "Destination URL"
                  input type="url" name="url" value="https://xitter.cf/";
               }
               label class="admin-filter-field" {
                  "sub_id (optional)"
                  input type="text" name="sub_id" maxlength="7" value=(cfg.sub_id);
               }
               button class="admin-btn" type="submit" disabled[!cfg.configured()] { "Call /api/public/content_locker" }
            }
         }
      }
   })
}
