//! The route table.

use axum::{
   Router,
   routing::post,
};

use crate::AppState;

/// Axum matches in merge order, so anything that would be swallowed by
/// `timeline`'s greedy `/{username}` must be merged before it.
pub fn router(indexnow_key: &str) -> Router<AppState> {
   let r = Router::new()
      .merge(super::seo::router(indexnow_key))
      .merge(super::agents::router())
      .merge(super::pages::router())
      .merge(super::fingerprint::router())
      .merge(super::donate::router())
      .merge(super::pass::router())
      .merge(super::account_shop::router())
      .merge(super::import::router())
      .merge(super::admin_stats::router())
      .merge(super::admin_recent::router())
      .merge(super::admin_signups::router())
      .merge(super::admin_ads::router())
      .merge(super::admin_paygate::router())
      .merge(super::admin_autobuy::router())
      .merge(super::admin_antiddos::router())
      .merge(super::admin_api_reads::router())
      .merge(super::admin_limits::router())
      .merge(super::admin_maintenance::router())
      .merge(super::admin_pacing::router())
      .merge(super::admin_proxies::router())
      .merge(super::admin_grok::router())
      .merge(super::admin_keyboxes::router())
      .merge(super::admin_version::router())
      .merge(super::admin_liveness::router())
      .merge(super::unsupported::router())
      .merge(super::debug::router())
      .merge(super::anti_ddos::router())
      .merge(super::ads::router())
      .route("/.scrape-check", post(super::anti_ddos::check))
      .merge(super::redirect::router())
      .merge(super::intent::router())
      .merge(super::search::router())
      .merge(super::json_api::router())
      .merge(super::explore::router())
      .merge(super::sections::router())
      .merge(super::preferences::router())
      .merge(super::embed::router())
      .merge(super::status::router())
      .merge(super::media::router())
      .merge(super::rss::router())
      .merge(super::list::router())
      .merge(super::broadcast::router())
      .merge(super::space::router())
      .merge(super::game::router())
      .merge(super::trending::router())
      .merge(super::community::router())
      .merge(super::notes::router())
      .merge(super::unsupported::i_catchall_router());
   #[cfg(local_ext)]
   let r = r.merge(crate::local_ext::router());
   r.merge(super::timeline::router())
}

#[cfg(test)]
mod tests {
   /// Axum panics while the table is being built if two routes claim the same
   /// path or name one parameter two ways. Without this, the first sign of
   /// that is a server that does not start.
   #[test]
   fn every_route_fits_beside_the_others() {
      drop(super::router("0123456789abcdef0123456789abcdef"));
   }
}
