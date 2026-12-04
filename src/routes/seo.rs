//! robots.txt and sitemaps. Every public path is crawlable.

use std::collections::BTreeSet;

use axum::{
   Router,
   extract::State,
   http::{
      HeaderMap,
      header,
   },
   response::{
      IntoResponse,
      Response,
   },
   routing::get,
};
use time::OffsetDateTime;

use crate::{
   AppState,
   config::Config,
};

/// Well-known public accounts so crawlers have many entry points on day one.
const SEED_PROFILES: &[&str] = &[
   "elonmusk",
   "nasa",
   "spacex",
   "tesla",
   "openai",
   "google",
   "microsoft",
   "apple",
   "meta",
   "amazon",
   "nvidia",
   "intel",
   "ibm",
   "samsung",
   "sony",
   "nintendo",
   "playstation",
   "xbox",
   "steam",
   "github",
   "gitlab",
   "linux",
   "ubuntu",
   "debian",
   "archlinux",
   "mozilla",
   "firefox",
   "torproject",
   "wikimedia",
   "wikipedia",
   "internetarchive",
   "eff",
   "fsf",
   "signalapp",
   "protonprivacy",
   "mullvadnet",
   "cloudflare",
   "fastly",
   "awscloud",
   "azure",
   "googlecloud",
   "vercel",
   "netlify",
   "digitalocean",
   "youtube",
   "twitch",
   "discord",
   "reddit",
   "instagram",
   "tiktok",
   "linkedin",
   "pinterest",
   "snapchat",
   "whatsapp",
   "telegram",
   "spotify",
   "netflix",
   "disney",
   "hulu",
   "bbc",
   "bbcworld",
   "cnn",
   "nytimes",
   "washingtonpost",
   "wsj",
   "reuters",
   "AP",
   "Bloomberg",
   "theeconomist",
   "guardian",
   "npr",
   "pbs",
   "aljazeera",
   "dwnews",
   "france24",
   "abc",
   "cbsnews",
   "nbcnews",
   "foxnews",
   "politico",
   "axios",
   "thehill",
   "TIME",
   "Newsweek",
   "Forbes",
   "wired",
   "techcrunch",
   "verge",
   "engadget",
   "arstechnica",
   "mashable",
   "gizmodo",
   "cnet",
   "zdnet",
   "venturebeat",
   "ProductHunt",
   "ycombinator",
   "paulg",
   "sama",
   "gdb",
   "karpathy",
   "ylecun",
   "fchollet",
   "jeffgeerling",
   "nixcraft",
   "rustlang",
   "golang",
   "Python",
   "nodejs",
   "typescript",
   "reactjs",
   "vuejs",
   "angular",
   "kubernetesio",
   "hashicorp",
   "anthropicai",
   "midjourney",
   "StabilityAI",
   "huggingface",
   "kaggle",
   "AndrewYNg",
   "lexfridman",
   "joerogan",
   "MKBHD",
   "MrBeast",
   "PewDiePie",
   "xQc",
   "Ninja",
   "shroud",
   "pokimane",
   "HasanAbi",
   "asmongold",
   "moistcr1tikal",
   "penguinz0",
   "Markiplier",
   "jacksepticeye",
   "jack",
   "ev",
   "biz",
   "naval",
   "pmarca",
   "balajis",
   "VitalikButerin",
   "cz_binance",
   "saylor",
   "aantonop",
   "DocumentingBTC",
   "whale_alert",
   "coinbase",
   "binance",
   "krakenfx",
   "POTUS",
   "WhiteHouse",
   "UN",
   "WHO",
   "UNICEF",
   "RedCross",
   "Amnesty",
   "HRW",
   "WorldBank",
   "IMFNews",
   "NATO",
   "EU_Commission",
   "govuk",
   "NASAJPL",
   "esa",
   "ISRO",
   "BlueOrigin",
   "VirginGalactic",
   "HubbleSite",
   "NASAWebb",
   "CERN",
   "Fermilab",
   "NSF",
   "NIH",
   "CDCgov",
   "FDA",
   "USDA",
   "NOAA",
   "NWS",
   "USGS",
   "NPS",
   "NatGeo",
   "Discovery",
   "WWF",
   "Greenpeace",
   "NRDC",
   "SierraClub",
   "Oceana",
   "TeamSeas",
   "TeamTrees",
   "MarkRober",
   "veritasium",
   "smartereveryday",
   "minutephysics",
   "3blue1brown",
   "numberphile",
   "standupmaths",
   "tomscott",
   "cgpgrey",
   "Vsauce",
   "SciShow",
   "crashcourse",
   "TEDTalks",
   "TED",
   "KhanAcademy",
   "Coursera",
   "edXonline",
   "Udacity",
   "Udemy",
   "Skillshare",
   "Duolingo",
   "arXiv",
   "Nature",
   "Science",
   "TheLancet",
   "NEJM",
   "BMJ_latest",
   "JAMA_current",
   "WellcomeTrust",
   "gatesfoundation",
   "BarackObama",
   "MichelleObama",
   "BernieSanders",
   "AOC",
   "SenWarren",
   "TheDemocrats",
   "GOP",
   "UKLabour",
   "Conservatives",
   "LibDems",
   "theSNP",
   "SkyNews",
   "ITVNews",
   "Channel4News",
   "FinancialTimes",
   "TheTimes",
   "Telegraph",
   "NewScientist",
   "sciam",
   "PopSci",
   "SPACEcom",
   "UniverseToday",
   "SkyandTelescope",
   "SETIInstitute",
   "JAXA_en",
   "UKSpaceAgency",
   "DLR_en",
   "CNES",
   "NintendoAmerica",
   "XboxP3",
   "ValveSoftware",
   "EpicGames",
   "Fortnite",
   "RiotGames",
   "LeagueOfLegends",
   "VALORANT",
   "PlayApex",
   "CallofDuty",
   "Battlefield",
   "NBA",
   "NFL",
   "MLB",
   "NHL",
   "MLS",
   "FIFA",
   "UEFA",
   "PremierLeague",
   "LaLigaEN",
   "SerieA_EN",
   "F1",
   "MotoGP",
   "INDYCAR",
   "NASCAR",
   "WWE",
   "UFC",
   "ESPN",
   "SportsCenter",
   "BleacherReport",
   "SkySports",
   "CBSSports",
   "FOXSports",
   "NBCSports",
   "TheAthletic",
   "complex",
   "Pitchfork",
   "RollingStone",
   "Billboard",
   "NME",
   "Consequence",
   "AppleMusic",
   "YouTubeMusic",
   "SoundCloud",
   "Bandcamp",
   "Tidal",
   "Deezer",
   "Pandora",
   "iHeartRadio",
   "BBCRadio1",
   "BBCRadio2",
   "NPRMusic",
   "KEXP",
   "ColbertLateShow",
   "jimmyfallon",
   "JimmyKimmelLive",
   "sethmeyers",
   "ConanOBrien",
   "SNL",
   "NBC",
   "ABCnetwork",
   "CBSTV",
   "DisneyPlus",
   "Max",
   "ParamountPlus",
   "AppleTV",
   "Crunchyroll",
   "VIZMedia",
   "StudioGhibli",
   "Pixar",
   "DisneyAnimation",
   "Marvel",
   "MarvelStudios",
   "DCComics",
   "WarnerBros",
   "UniversalPics",
   "ParamountPics",
   "SonyPictures",
   "Lionsgate",
   "A24",
   "Criterion",
   "MUBI",
   "Letterboxd",
   "RottenTomatoes",
   "IMDb",
   "Metacritic",
   "Variety",
   "THR",
   "DEADLINE",
   "EW",
   "People",
   "TMZ",
   "PopCrave",
   "PopBase",
   "BillboardCharts",
   "OfficialCharts",
   "ORICON",
   "SpotifyCharts",
];

/// Profile paths worth listing for each handle.
const PROFILE_PATHS: &[&str] = &[
   "",
   "/with_replies",
   "/reposts",
   "/articles",
   "/media",
   "/search",
];
const XML_CONTENT_TYPE: &str = "text/xml; charset=utf-8";

pub fn router(indexnow_key: &str) -> Router<AppState> {
   let mut router = Router::new()
      .route("/robots.txt", get(robots_txt))
      .route("/sitemap.xml", get(sitemap_index))
      .route("/sitemap-static.xml", get(sitemap_static))
      .route("/sitemap-profiles.xml", get(sitemap_profiles));
   if let Some(key) = crate::utils::host::indexnow_key(indexnow_key) {
      let path = format!("/{key}.txt");
      router = router.route(&path, get(indexnow_key_file));
   }
   router
}

/// IndexNow ownership file. The body is the configured key and nothing else.
async fn indexnow_key_file(State(state): State<AppState>) -> Response {
   let Some(key) = crate::utils::host::indexnow_key(&state.config.config.indexnow_key) else {
      return axum::http::StatusCode::NOT_FOUND.into_response();
   };
   (
      [
         (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
         (header::CACHE_CONTROL, "public, max-age=86400"),
         (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
      ],
      key.to_owned(),
   )
      .into_response()
}

/// Sitemap and robots loc URLs use the host that was requested when it is one
/// of the public instances, so each webmaster property lists its own URLs.
fn public_origin(headers: &HeaderMap, config: &Config) -> String {
   crate::utils::host::origin_from_headers(headers, config.url_prefix())
}

fn text_response(body: String, content_type: &'static str) -> Response {
   (
      [
         (header::CONTENT_TYPE, content_type),
         (
            header::CACHE_CONTROL,
            "public, max-age=300, s-maxage=86400, stale-while-revalidate=604800",
         ),
         (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
      ],
      body,
   )
      .into_response()
}

const ROBOTS_AGENTS: &[&str] = &[
   "Googlebot",
   "Googlebot-Image",
   "Googlebot-News",
   "Googlebot-Video",
   "AdsBot-Google",
   "APIs-Google",
   "Mediapartners-Google",
   "Bingbot",
   "bingbot",
   "BingPreview",
   "msnbot",
   "AdIdxBot",
   "Yandex",
   "YandexBot",
   "YandexImages",
   "YandexVideo",
   "YandexMedia",
   "YandexNews",
   "DuckDuckBot",
   "DuckAssistBot",
   "Slurp",
   "Yahoo",
   "Baiduspider",
   "Baiduspider-image",
   "Baiduspider-video",
   "Sogou",
   "Sogou web spider",
   "Applebot",
   "Applebot-Extended",
   "FacebookBot",
   "facebookexternalhit",
   "Facebot",
   "Twitterbot",
   "LinkedInBot",
   "Pinterest",
   "Pinterestbot",
   "ia_archiver",
   "archive.org_bot",
   "ia_archiver-web.archive.org",
   "Qwantify",
   "SeznamBot",
   "MojeekBot",
   "PetalBot",
   "Bytespider",
   "GPTBot",
   "ChatGPT-User",
   "ClaudeBot",
   "anthropic-ai",
   "PerplexityBot",
   "YouBot",
];

fn robots_txt_body(origin: &str) -> String {
   use std::fmt::Write as _;
   const RULES: &str = "\
Allow: /
Disallow: /search
Disallow: /hashtag/
Disallow: /*/search
Disallow: /*/status/*/quotes
";
   let mut body = format!(
      "\
# nitter.cf / xitter.cf — public Twitter/X frontend. Crawl profiles and posts.
# Search requires a paid Search Pass and is disallowed for automated crawlers.

User-agent: *
# Cloudflare Content Signals. Bing does not parse this line; crawlers ignore it.
# https://contentsignals.org/
Content-Signal: ai-train=yes, search=yes, ai-input=yes
{RULES}"
   );
   for agent in ROBOTS_AGENTS {
      let _ = write!(body, "\nUser-agent: {agent}\n{RULES}");
   }
   let _ = writeln!(body, "\nSitemap: {origin}/sitemap.xml");
   body
}

async fn robots_txt(State(state): State<AppState>, headers: HeaderMap) -> Response {
   let origin = public_origin(&headers, &state.config);
   text_response(robots_txt_body(&origin), "text/plain; charset=utf-8")
}

fn today() -> String {
   OffsetDateTime::now_utc().date().to_string()
}

fn url_entry(loc: &str, lastmod: &str, changefreq: &str, priority: &str) -> String {
   format!(
      "  <url>\n    <loc>{loc}</loc>\n    <lastmod>{lastmod}</lastmod>\n    \
       <changefreq>{changefreq}</changefreq>\n    <priority>{priority}</priority>\n  </url>\n"
   )
}

fn xml_escape(value: &str) -> String {
   value
      .replace('&', "&amp;")
      .replace('<', "&lt;")
      .replace('>', "&gt;")
      .replace('"', "&quot;")
}

async fn sitemap_index(State(state): State<AppState>, headers: HeaderMap) -> Response {
   let origin = public_origin(&headers, &state.config);
   let lastmod = today();
   let body = format!(
      "\
<?xml version=\"1.0\" encoding=\"UTF-8\"?>
<sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\"><sitemap>\
       
    <loc>{origin}/sitemap-static.xml</loc>
    <lastmod>{lastmod}</lastmod>
  </sitemap>
  <sitemap>
    <loc>{origin}/sitemap-profiles.xml</loc>
    <lastmod>{lastmod}</lastmod>
  </sitemap>
</sitemapindex>
"
   );
   text_response(body, XML_CONTENT_TYPE)
}

async fn sitemap_static(State(state): State<AppState>, headers: HeaderMap) -> Response {
   let origin = public_origin(&headers, &state.config);
   let lastmod = today();
   let static_paths = [
      ("/", "daily", "1.0"),
      ("/about", "weekly", "0.9"),
      ("/api", "weekly", "0.5"),
      ("/contact", "monthly", "0.5"),
      ("/explore", "hourly", "0.7"),
      ("/help", "weekly", "0.4"),
      ("/robots.txt", "daily", "0.2"),
      ("/sitemap.xml", "hourly", "0.2"),
   ];
   let mut body = String::from(
      "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
   );
   for (path, changefreq, priority) in static_paths {
      body.push_str(&url_entry(
         &format!("{origin}{path}"),
         &lastmod,
         changefreq,
         priority,
      ));
   }
   body.push_str("</urlset>\n");
   text_response(body, XML_CONTENT_TYPE)
}

fn collect_profile_usernames(state: &AppState) -> BTreeSet<String> {
   let mut names = BTreeSet::new();
   for handle in SEED_PROFILES {
      if let Some(clean) = sanitize_handle(handle) {
         names.insert(clean);
      }
   }
   for key in state.cache.keys_with_prefix("p:") {
      if let Some(name) = key.strip_prefix("p:")
         && let Some(clean) = sanitize_handle(name)
      {
         names.insert(clean);
      }
   }
   for key in state.cache.keys_with_prefix("u:") {
      if let Some(name) = key.strip_prefix("u:")
         && let Some(clean) = sanitize_handle(name)
      {
         names.insert(clean);
      }
   }
   for key in state.cache.keys_with_prefix("unid:") {
      if let Some(name) = key.strip_prefix("unid:")
         && let Some(clean) = sanitize_handle(name)
      {
         names.insert(clean);
      }
   }
   names
}

fn sanitize_handle(raw: &str) -> Option<String> {
   let handle = raw.trim().trim_start_matches('@').to_ascii_lowercase();
   if handle.is_empty() || handle.len() > 15 {
      return None;
   }
   handle
      .chars()
      .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
      .then_some(handle)
}

async fn sitemap_profiles(State(state): State<AppState>, headers: HeaderMap) -> Response {
   let origin = public_origin(&headers, &state.config);
   let lastmod = today();
   let names = collect_profile_usernames(&state);
   let mut body = String::from(
      "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\n",
   );
   // Stay under the 50_000 URL sitemap limit.
   let mut count = 0usize;
   'outer: for name in names {
      for suffix in PROFILE_PATHS {
         if count >= 49_000 {
            break 'outer;
         }
         let loc = xml_escape(&format!("{origin}/{name}{suffix}"));
         let priority = if suffix.is_empty() { "0.8" } else { "0.6" };
         body.push_str(&url_entry(&loc, &lastmod, "hourly", priority));
         count += 1;
      }
   }
   body.push_str("</urlset>\n");
   text_response(body, XML_CONTENT_TYPE)
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn robots_txt_disallows_search_for_wildcard_and_ai_bots() {
      let body = robots_txt_body("https://xitter.cf");
      assert!(body.contains("User-agent: *\n"));
      assert!(body.contains("Disallow: /search\n"));
      assert!(body.contains("Disallow: /hashtag/\n"));
      assert!(body.contains("Disallow: /*/search\n"));
      assert!(body.contains("Disallow: /*/status/*/quotes\n"));
      for bot in ["GPTBot", "ChatGPT-User", "ClaudeBot", "PerplexityBot"] {
         let block = format!("User-agent: {bot}\nAllow: /\nDisallow: /search\n");
         assert!(body.contains(&block), "missing search disallow for {bot}");
      }
      assert!(body.contains("Sitemap: https://xitter.cf/sitemap.xml\n"));
   }
}
