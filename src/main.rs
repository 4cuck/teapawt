mod account_repair;
mod account_shop;
mod accounts;
mod ads;
mod android_version;
mod api;
mod attest_key;
mod autobuy;
#[cfg(local_ext)]
include!(concat!(env!("OUT_DIR"), "/local_ext.rs"));
mod cache;
mod cloudflare;
mod config;
mod donations;
mod error;
mod gate;
mod graphql_methods;
mod grok_pool;
mod keyboxes;
mod pass_reads;
mod passes;
mod paygate;
mod paygate_ledger;
mod pressure;
mod refused_accounts;
mod residential_proxies;
mod routes;
mod search_gate;
mod search_pacing;
mod signups;
mod view_pacing;
mod stats;
mod store;
mod transcode;
mod translation;
mod types;
mod utils;
mod views;
mod web_bot_auth;

use std::{
   env,
   io,
   net::{
      IpAddr,
      SocketAddr,
   },
   ops::Deref,
   sync::Arc,
   time::Duration,
};

use axum::{
   Router,
   ServiceExt,
   extract::Request,
   http::{
      Extensions,
      HeaderMap,
      StatusCode,
      Version,
      header,
      header::HeaderValue,
   },
   middleware,
};
use tokio::net::{
   TcpListener,
   TcpSocket,
};
use tower::Layer as _;
use tower_http::{
   CompressionLevel,
   compression::{
      CompressionLayer,
      predicate::{
         Predicate as _,
         SizeAbove,
      },
   },
   normalize_path::NormalizePathLayer,
   services::{
      ServeDir,
      ServeFile,
   },
   set_header::SetResponseHeaderLayer,
};
use tracing_appender::non_blocking::NonBlockingBuilder;
use tracing_subscriber::{
   fmt,
   layer::SubscriberExt as _,
   util::SubscriberInitExt as _,
};

use crate::{
   accounts::AccountStore,
   api::{
      ApiClient,
      HttpClient,
      ProxyPool,
      SessionPool,
   },
   config::{
      Config,
      GifTranscodingMode,
   },
   transcode::GifTranscoder,
};

#[global_allocator]
static ALLOCATOR: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// Application state shared across all routes.
///
/// Each layer and each handler takes a clone of its own for every request, so
/// a clone has to be one counter and not the hundred or so that all of
/// [`Shared`] comes to.
#[derive(Clone)]
pub struct AppState(Arc<Shared>);

impl Deref for AppState {
   type Target = Shared;

   #[inline]
   fn deref(&self) -> &Shared {
      &self.0
   }
}

pub struct Shared {
   pub config:              Arc<Config>,
   pub api:                 ApiClient,
   pub accounts:            AccountStore,
   pub stats:               Option<stats::StatsStore>,
   /// How registered accounts were created and what became of them, for
   /// `/admin/stats/signups`.
   pub signups:             Arc<signups::SignupLog>,
   pub(crate) admission:    Arc<routes::timing::Admission>,
   pub http_client:         HttpClient,
   pub gif_transcoder:      Option<Arc<GifTranscoder>>,
   pub translation_limiter: Arc<translation::TranslationLimiter>,
   /// Peers permitted to name a different caller through forwarding headers.
   pub trusted_proxies:     Arc<[IpAddr]>,
   pub donations:           Arc<donations::DonationLedger>,
   pub paygate_ledger:      paygate_ledger::PayGateLedger,
   pub pass_reads:          pass_reads::PassReadTracker,
   pub passes:              Arc<passes::PassStore>,
   pub account_shop:        Arc<account_shop::AccountShop>,
   pub cloudflare:          cloudflare::CloudflareEdge,
   /// Buys X accounts when the search pools run low. Inert without a
   /// configured seller.
   pub autobuy:             autobuy::AutoBuy,
   /// The Anti-DDoS gate's settings as they are in force: `[antiDdos]`
   /// with what was saved on `/admin/stats/antiddos` laid over it. Read
   /// these, not `config.anti_ddos`, which is only where they start.
   pub gate:                gate::Gate,
   /// The search gate's setting as it is in force (`pass_only`, `turnstile`,
   /// or `off`): `[searchGate]` with what was saved in the admin panel laid
   /// over it.
   pub search_gate:         search_gate::SearchGate,
   /// Live per-account `SearchTimeline` pacing, daily caps, and warm-up ramp:
   /// `[searchPacing]` with what was saved on `/admin/stats/pacing` laid over
   /// it.
   pub search_pacing:       search_pacing::SearchPacing,
   /// Live per-account view-clean pacing, daily caps, and warm-up ramp:
   /// `[viewPacing]` with what was saved on `/admin/stats/pacing` laid over it.
   pub view_pacing:         view_pacing::ViewPacing,
   /// The GraphQL queries cookie sessions send as a `POST` rather than a
   /// `GET`: `[graphqlMethods]` with what was saved on `/admin/stats/pacing`
   /// laid over it. The API client reads the same set on every request.
   pub graphql_methods:     graphql_methods::GraphqlMethods,
   /// What is done with an account X keeps refusing: `[refusedAccounts]`
   /// with what was saved on `/admin/stats/pacing` laid over it. The account
   /// pool reads the same settings at every refusal.
   pub refused_accounts:    refused_accounts::RefusedAccounts,
   /// Search-only residential proxy pool: `[residentialProxies]` with what
   /// was saved on `/admin/stats/proxies` laid over it.
   pub residential_proxies: residential_proxies::ResidentialProxies,
   /// Pool of imported Grok Plus accounts and their attach state. Each is
   /// linked to a healthy X search account to raise its limits and lower its
   /// suspension rate.
   pub grok_pool:           grok_pool::GrokPool,
   /// The X Android app version accounts present, live-editable at
   /// `/admin/stats/version`. Applied to [`api::android`] as it is read.
   pub android_version:     Arc<android_version::AppVersion>,
   /// Temporary, non-intrusive ad settings, live-editable at
   /// `/admin/stats/ads`.
   pub ads:                 ads::AdsStore,
   /// PostgreSQL page store: profile first pages (`first_pages`, checked
   /// against X's account record or served unasked when fresh/quiet) and
   /// short-lived answers (`answers`: post threads, retweeters, tabs, cursor
   /// pages, lists, communities, translations, account context, and Explore).
   pub store:               store::PageStore,
}

/// Log lines held for stdout before new ones are dropped.
const LOG_BUFFER_LINES: usize = 10_000;

/// Connections the kernel holds until they are accepted. A restart leaves
/// them unaccepted for most of a second, while the pool loads and the
/// browser probe runs, and nginx opens one per request in that time, up to
/// 1,500 a second. That can fill tokio's own 1,024 before the first is taken.
const LISTEN_BACKLOG: u32 = 8192;

/// Listen on `addr` now; connections queue until they are accepted.
fn bind(addr: SocketAddr) -> io::Result<TcpListener> {
   let socket = if addr.is_ipv4() {
      TcpSocket::new_v4()?
   } else {
      TcpSocket::new_v6()?
   };
   // As `TcpListener::bind` sets it, so a restart is not refused the address
   // while the last process's connections are still closing.
   socket.set_reuseaddr(true)?;
   socket.bind(addr)?;
   socket.listen(LISTEN_BACKLOG)
}

/// Pages, feeds, JSON, scripts and playlists. Images, video and audio come
/// compressed already, and a video relay must stream byte ranges as they are.
fn compressible(_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions) -> bool {
   let Some(kind) = headers
      .get(header::CONTENT_TYPE)
      .and_then(|value| value.to_str().ok())
   else {
      return false;
   };
   let kind = kind.to_ascii_lowercase();
   kind.starts_with("text/")
      || kind.contains("json")
      || kind.contains("xml")
      || kind.contains("javascript")
      || kind.contains("mpegurl")
}

#[tokio::main]
async fn main() -> eyre::Result<()> {
   // pm2 reads stdout. While it lags, a direct write blocks the thread that
   // is logging and every request scheduled on it; once this buffer is full,
   // lines are dropped instead.
   let (log_writer, _log_flush) = NonBlockingBuilder::default()
      .buffered_lines_limit(LOG_BUFFER_LINES)
      .lossy(true)
      .finish(io::stdout());
   tracing_subscriber::registry()
      .with(
         tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| "teapot=info,tower_http=info".into()),
      )
      .with(fmt::layer().with_writer(log_writer))
      .init();

   // Load configuration
   let config_path =
      env::var("TEAPOT_CONF_FILE").unwrap_or_else(|_| "config/teapot.toml".to_owned());
   let config = Config::load(&config_path)?;
   let config = Arc::new(config);

   tracing::info!(
      "Starting {} on {}:{}",
      config.server.title,
      config.server.address,
      config.server.port
   );

   error::set_messages(error::Messages {
      client_budget:  config.config.client_budget_message.clone(),
      rate_limited:   config.config.rate_limited_message.clone(),
      internal_error: config.config.internal_error_message.clone(),
   });

   // Bound before the account pool, the proxy exits and the browser probe,
   // which together take most of a second. Until the address was bound
   // nginx had nowhere to connect, and one restart answered 4,254 requests
   // with a 502. Bound first, those requests wait in the accept queue and
   // are served as soon as the router is up. The other side of that: should
   // start-up stall, they wait for it instead of being refused at once.
   let addr = SocketAddr::new(config.server.address.parse()?, config.server.port);
   let listener = bind(addr)?;

   // Require the offline migration before starting background work; never
   // import account files from the web process.
   let accounts = AccountStore::connect().await?;
   // Undo verdicts that were written down on evidence that proved nothing,
   // before the pool reads them. A failure here does not keep the site down:
   // the pool still loads with what is stored, and the next start tries again.
   match account_repair::run().await {
      Ok(summary) if summary.changed() => {
         tracing::info!(
            restored_to_search = summary.restored_to_search,
            unretired = summary.unretired,
            cleared_suspended = summary.cleared_suspended,
            persisted_rejected = summary.persisted_rejected,
            moved_to_search_pass = summary.moved_to_search_pass,
            "account repair applied"
         )
      },
      Ok(_) => {},
      Err(err) => tracing::warn!("account repair did not run: {err}"),
   }
   let sessions = SessionPool::from_store(accounts.clone(), config.config.max_concurrent_reqs)
      .await?
      .with_search_pacing(config.search_pacing);

   // With a page store, the ids are kept in its database: both are copies of
   // what X says, on the volume set aside for them.
   let ids_database = env::var("TEAPOT_IDS_DATABASE_URL")
      .ok()
      .or_else(|| config.page_store.enabled.then(store::database_url));
   tokio::spawn(cache::ids::open(ids_database));

   let proxies = ProxyPool::load(&config).await?;

   // Find the newest browser version per engine that X's edge accepts, so
   // every session client built from here on presents one X will talk to.
   api::browser::probe_accepted(proxies.as_ref().map(ProxyPool::first)).await;

   let fallback_proxies = api::load_fallback_proxies(&config.config.fallback_proxies_file).await?;
   // The exits every client leaves through, taken before the pool moves into
   // the API client. Nothing in the process fetches from the host's own
   // address.
   let exits = proxies.as_ref().map(ProxyPool::all).unwrap_or_default();

   let stats = match tokio::time::timeout(Duration::from_secs(5), stats::StatsStore::connect())
      .await
   {
      Ok(Ok(store)) => Some(store),
      _ => {
         tracing::warn!("statistics storage unavailable; search will continue without telemetry");
         None
      },
   };

   // Search-only residential proxies: file settings first, then any saved
   // admin override, assignments, and provider kick state from Postgres.
   let residential_proxies =
      residential_proxies::ResidentialProxies::open(config.residential_proxies.clone()).await;

   // The X Android app version accounts present, laid over the compiled
   // default. Read before the first call so every one presents the right
   // version; the compiled default stands until then.
   let android_version = android_version::AppVersion::open().await;

   // Initialize API client
   let mut api = ApiClient::new(
      &config,
      sessions,
      proxies,
      fallback_proxies,
      accounts.clone(),
      residential_proxies.clone(),
   )
   .await?
   .with_telemetry(stats.clone())
   .with_android_version(Arc::clone(&android_version));
   // Every search account holds its signup proxy exit (or a residential
   // provider + sticky session) from the start; new accounts are assigned
   // before entering the pool.
   api.reconcile_residential_assignments();
   api.sessions.set_telemetry(stats.clone());
   // Before any account is handed a call: the zone it says is its exit's
   // from the first one. Nothing is asked unless `timezoneFromExit` is set.
   api.learn_exit_zones().await;

   let search_pacing =
      search_pacing::SearchPacing::open(config.search_pacing, api.sessions.clone()).await;
   let view_pacing =
      view_pacing::ViewPacing::open(config.view_pacing, api.sessions.clone()).await;
   // The verb an operator chose for each GraphQL query, and the client calls
   // go out as (`SendAs`), over the file's. Load these before background
   // workers start so `search_check` never runs its first pass with `Web`.
   let graphql_methods =
      graphql_methods::GraphqlMethods::open(&config.graphql_methods, api.request_methods().clone())
         .await;
   // How long an account X keeps refusing rests, and whether it is moved to
   // the other pool. Until this is read the pool rests as it always did and
   // moves nothing.
   let refused_accounts =
      refused_accounts::RefusedAccounts::open(config.refused_accounts, api.sessions.clone()).await;

   api.spawn_tid_warmup();
   api.spawn_filter_sync();
   api.spawn_search_check();
   api.spawn_latency_report();
   // Give search accounts the app's idle traffic (badge polls, home refreshes,
   // telemetry) so they do not look like bare scrapers.
   api.spawn_liveness();
   // Mark any submitted keybox whose certificate Google has revoked.
   api.keyboxes().spawn_revocation_worker();
   // Alert on /admin/stats/version when a newer app is on the Play Store, and
   // suggest updated query ids from new APKs.
   android_version.spawn_version_watch();
   android_version.spawn_id_watch();

   // Initialize GIF transcoder if local mode
   let mut http_client = HttpClient::new(
      &config.config.proxy,
      &config.config.proxy_auth,
      api::http::Purpose::Media,
   );
   if !exits.is_empty() {
      http_client = http_client.with_primary_proxies(exits);
   }
   let gif_transcoder = if config.gif_transcoding.mode == GifTranscodingMode::Local {
      tracing::info!("GIF transcoder enabled (local mode)");
      Some(Arc::new(GifTranscoder::new(http_client.clone())))
   } else {
      if config.gif_transcoding.mode == GifTranscodingMode::External {
         tracing::info!(
            "GIF transcoding enabled (external mode, domain: {})",
            config.gif_transcoding.external_domain
         );
      }
      None
   };

   // Validated at load, so anything here parses.
   let trusted_proxies = config
      .config
      .trusted_proxies
      .iter()
      .filter_map(|proxy| proxy.parse::<IpAddr>().ok())
      .collect::<Vec<_>>();
   if trusted_proxies.is_empty() {
      tracing::info!("No trustedProxies configured, billing clients by socket address");
   }

   let passes = passes::PassStore::open(Arc::clone(&config)).await;
   passes.spawn_upkeep();

   // Refills the search pools from the configured seller. It starts after
   // the pool has loaded, since what it buys depends on what the pool holds.
   let autobuy = autobuy::AutoBuy::start(&config.autobuy, api.clone(), accounts.clone());

   // The Anti-DDoS settings an operator saved on the dashboard, over the
   // file's. Read before the first request is served, and well before the
   // pool's first minute is judged by them.
   let gate = gate::Gate::open(
      &config.anti_ddos,
      config.turnstile.configured(),
      Arc::clone(api.pressure()),
   )
   .await;

   // Cloudflare edge anti-scraping Turnstile manager & `$teapot_pass_ips` sync.
   let cloudflare = cloudflare::CloudflareEdge::new(
      config.cloudflare.clone(),
      gate.settings().cloudflare_turnstile,
   );
   if cloudflare.configured() {
      let cf_sync = cloudflare.clone();
      let passes_sync = Arc::clone(&passes);
      let cf_enabled = gate.settings().cloudflare_turnstile;
      tokio::spawn(async move {
         // Initial pass IP sync + rule reconciliation on startup, then periodic IP sync.
         let ips = passes_sync.active_whitelisted_ips();
         if let Err(err) = cf_sync.sync_pass_ips(&ips).await {
            tracing::warn!("initial Cloudflare pass IP sync failed: {err}");
         }
         if let Err(err) = cf_sync.set_turnstile_enabled(cf_enabled).await {
            tracing::warn!("initial Cloudflare edge Turnstile sync failed: {err}");
         }
         let mut interval = tokio::time::interval(Duration::from_secs(600));
         interval.tick().await;
         loop {
            interval.tick().await;
            let ips = passes_sync.active_whitelisted_ips();
            if let Err(err) = cf_sync.sync_pass_ips(&ips).await {
               tracing::warn!("periodic Cloudflare pass IP sync failed: {err}");
            }
         }
      });
   }

   // Persistent Search Pass API reads & bandwidth tracker for `/admin/stats/api-reads`.
   let pass_reads = pass_reads::PassReadTracker::open();
   pass_reads.init_and_spawn().await;

   let search_gate = search_gate::SearchGate::open(
      config.search_gate.resolve(&config.turnstile),
      config.search_gate.maintenance_public_search.unwrap_or(true),
      config.search_gate.maintenance_cache_only,
      config.search_gate.api_maintenance.unwrap_or(false),
      config.turnstile.configured(),
   )
   .await;

   // Pool of imported Grok Plus accounts. Each imported account is linked to
   // a healthy X search account by the background attach worker.
   let grok_pool = grok_pool::GrokPool::open(config.grok_link.enabled).await;
   api::spawn_grok_worker(api.clone(), grok_pool.clone());

   // Temporary ad settings (Postgres overrides `[ads]`).
   let ads = ads::AdsStore::open(config.ads.clone()).await;

   // Persistent PostgreSQL ledger of PayGate invoices and payouts for
   // `/admin/stats/paygate`.
   let paygate_ledger = paygate_ledger::PayGateLedger::open();
   paygate_ledger.init().await;
   let paygate_ledger_proxy = paygate_ledger.clone();

   let account_shop = account_shop::AccountShop::open(
      Arc::clone(&config),
      accounts.clone(),
      api.clone(),
      paygate_ledger.clone(),
   )
   .await;
   account_shop.spawn_upkeep();

   // First pages of profiles, in a Postgres cluster of their own. It is not
   // waited for: no page depends on it, and it connects when that cluster
   // is there.
   let store = store::PageStore::open(&config.page_store);

   // Create application state
   let state = AppState(Arc::new(Shared {
      config: Arc::clone(&config),
      api,
      accounts,
      stats,
      signups: signups::SignupLog::open(),
      admission: Arc::new(routes::timing::Admission::new(
         usize::try_from(config.server.http_max_connections).unwrap_or(usize::MAX),
      )),
      http_client,
      gif_transcoder,
      translation_limiter: Arc::new(translation::TranslationLimiter::new()),
      trusted_proxies: trusted_proxies.into(),
      donations: donations::DonationLedger::open(&config.donations.ledger_file),
      paygate_ledger,
      pass_reads,
      passes,
      account_shop,
      cloudflare,
      autobuy,
      gate,
      search_gate,
      search_pacing,
      view_pacing,
      graphql_methods,
      refused_accounts,
      residential_proxies,
      grok_pool,
      android_version,
      ads,
      store,
   }));

   // Build the router with specific routes before static files
   #[cfg(local_ext)]
   local_ext::spawn(state.clone());
   let static_dir = config.server.static_dir.clone();
   let app = Router::new()
        .merge(routes::router(&config.config.indexnow_key))
        // Serve static files at various paths
        .nest_service("/public", ServeDir::new(&static_dir))
        .nest_service("/css", ServeDir::new(format!("{static_dir}/css")))
        .nest_service("/js", ServeDir::new(format!("{static_dir}/js")))
        .nest_service("/fonts", ServeDir::new(format!("{static_dir}/fonts")))
        .nest_service("/md", ServeDir::new(format!("{static_dir}/md")))
        // Root-level static files
        .route_service("/logo.svg", ServeFile::new(format!("{static_dir}/logo.svg")))
        .route_service("/logo.png", ServeFile::new(format!("{static_dir}/logo.png")))
        .route_service("/favicon.ico", ServeFile::new(format!("{static_dir}/favicon.ico")))
        .route_service("/favicon-16x16.png", ServeFile::new(format!("{static_dir}/favicon-16x16.png")))
        .route_service("/favicon-32x32.png", ServeFile::new(format!("{static_dir}/favicon-32x32.png")))
        .route_service("/apple-touch-icon.png", ServeFile::new(format!("{static_dir}/apple-touch-icon.png")))
        .route_service("/android-chrome-192x192.png", ServeFile::new(format!("{static_dir}/android-chrome-192x192.png")))
        .route_service("/android-chrome-384x384.png", ServeFile::new(format!("{static_dir}/android-chrome-384x384.png")))
        .route_service("/android-chrome-512x512.png", ServeFile::new(format!("{static_dir}/android-chrome-512x512.png")))
        .route_service("/site.webmanifest", ServeFile::new(format!("{static_dir}/site.webmanifest")))
        .route_service("/opensearch.xml", ServeFile::new(format!("{static_dir}/opensearch.xml")))
        .layer(middleware::from_fn(routes::snowflake_guard))
        // Inside prefs and client layers: the gate keys its pass on the caller
        // and honors `?theme=` overrides on challenge pages.
        .layer(middleware::from_fn_with_state(state.clone(), routes::gate))
        .layer(middleware::from_fn(routes::prefs_middleware))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            routes::client_middleware,
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        ))
        // The embed pages answer with their own copy of this policy, one
        // that lets other sites frame them; every other page gets this one.
        .layer(SetResponseHeaderLayer::if_not_present(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_str(&routes::helpers::content_security_policy("'none'"))?,
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        .layer(SetResponseHeaderLayer::if_not_present(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains"),
        ))
        .layer(middleware::from_fn(routes::negotiate))
        // Cloudflare compresses for visitors, but it reaches this process
        // through a tunnel, and a page sent as-is crosses that at full size.
        // Only gzip is built in. Keeping brotli, zstd, and deflate disabled
        // ensures the layer never negotiates an uncompiled codec from
        // Cloudflare's `Accept-Encoding` and sends the page uncompressed.
        .layer(
            CompressionLayer::new()
                .no_br()
                .no_zstd()
                .no_deflate()
                .quality(CompressionLevel::Fastest)
                .compress_when(SizeAbove::new(1024).and(compressible)),
        )
        // Axum applies a layer to each endpoint. Share the permit pool across
        // them, and start both the timeout and the search clock before waiting.
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state.admission),
            routes::timing::admit,
        ))
        .layer(middleware::from_fn_with_state(
            (state.stats.clone(), Arc::clone(&state.passes)),
            routes::record_search,
        ))
        .layer(middleware::from_fn(routes::admin_no_store))
        .with_state(state);

   // Start server
   tracing::info!("Listening on {addr}");
   // `/user/` and `/user/status/id/` are the same pages as the slash-free paths.
   // `checkout.<domain>` requests are intercepted before teapot's CSP, anti-DDoS,
   // and path normalization layers and reverse-proxied to PayGate's endpoint.
   axum::serve(
      listener,
      ServiceExt::<Request>::into_make_service_with_connect_info::<SocketAddr>(
         paygate::CheckoutProxyService::new(
            Arc::clone(&config),
            paygate_ledger_proxy,
            NormalizePathLayer::trim_trailing_slash().layer(app),
         ),
      ),
   )
   .await?;

   Ok(())
}
