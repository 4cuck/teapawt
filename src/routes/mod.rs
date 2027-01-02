//! HTTP routes.

mod admin_ads;
mod admin_antiddos;
mod admin_api_reads;
mod admin_autobuy;
mod admin_grok;
mod admin_keyboxes;
mod admin_limits;
mod admin_liveness;
mod admin_maintenance;
mod admin_pacing;
mod admin_paygate;
mod admin_proxies;
mod admin_recent;
mod admin_signups;
pub(crate) mod admin_stats;
mod admin_version;
pub(crate) mod account_shop;
pub(crate) mod ads;
pub(crate) mod agents;
pub(crate) mod anti_ddos;
pub(crate) use admin_recent::{
   AccountHealthBucket,
   BatchSummaryRow,
   CohortSummary,
   ProxyBreakdownRow,
   RECENT_PATH,
   RecentAccountRow,
   RecentAccountsPageData,
   RecentAccountsQuery,
   RecentScope,
};
pub(crate) use admin_signups::{
   SIGNUPS_PATH,
   SignupsQuery,
};
pub(crate) use admin_stats::{
   AccountData,
   InvestigationData,
   InvestigationQuery,
   Observation,
   OutAccountRow,
   OutAccountsPageData,
   OutAccountsQuery,
   admin_no_store,
   forbidden_html,
   record_search,
};
mod app;
mod broadcast;
mod community;
mod debug;
mod donate;
mod embed;
mod explore;
mod fingerprint;
mod game;
pub mod helpers;
pub(crate) mod import;
mod intent;
mod json_api;
mod json_openapi;
mod list;
mod media;
mod middleware;
mod notes;
mod pages;
mod pass;
mod preferences;
mod redirect;
mod rss;
mod search;
mod search_gate;
mod sections;
mod seo;
mod space;
mod status;
mod timeline;
pub(crate) mod timing;
mod trending;
mod unsupported;

pub use agents::negotiate;
pub use anti_ddos::gate;
pub use app::router;
pub(crate) use json_api::api_read_paths;
pub use middleware::{
   client_middleware,
   prefs_middleware,
   snowflake_guard,
};
