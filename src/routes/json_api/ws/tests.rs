//! Exercise a real HTTP upgrade and WebSocket frames on loopback. Stand-ins
//! for the data sources keep these tests independent of Postgres and X.

use axum::{
   Extension,
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde_json::json;
use tokio::{
   net::{
      TcpListener,
      TcpStream,
   },
   sync::Notify,
   time,
};
use tokio_tungstenite::{
   MaybeTlsStream,
   WebSocketStream,
   connect_async,
   tungstenite::{
      Error as WsError,
      Message as Wire,
      client::IntoClientRequest as _,
   },
};

use super::{
   super::{
      ApiQuery,
      PageParams,
      SearchParams,
      SearchPass,
      Segment,
      batch_ids,
      check_api_pass,
      check_search_pass,
      json_ok,
      search_limit,
      search_target,
   },
   *,
};
use crate::passes::limits::{
   Channel,
   Tier,
   Trigger,
};

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;
const ORIGIN: &str = "https://www.teapawt.org";
const LISTED: &str = "203.0.113.5";
const UNLISTED: &str = "203.0.113.6";

struct Fixture {
   url:       String,
   key:       String,
   cookie:    String,
   gate:      SearchGate,
   passes:    Arc<PassStore>,
   admission: Arc<timing::Admission>,
   started:   Arc<Notify>,
   release:   Arc<Notify>,
}

/// Report what reached the GET handler, after routing and query decoding.
async fn echo_read(uri: Uri, ApiQuery(params): ApiQuery<PageParams>) -> Reply {
   if uri.path() == "/api/tweets" {
      batch_ids(params.ids.as_deref())?;
   }
   let query = form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes())
      .into_owned()
      .collect::<BTreeMap<_, _>>();
   Ok(json_ok(&json!({
      "path": uri.path(),
      "query": query,
      "paid": budget::has_search_pass(),
   })))
}

impl Fixture {
   async fn new(ip: &'static str) -> Self {
      let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
      let token = PassStore::test_token();
      let fixture = Self {
         url:       format!("ws://{}/api/ws", listener.local_addr().unwrap()),
         key:       format!("tpk_{}", "ab".repeat(32)),
         cookie:    format!("{}={token}", passes::SESSION_COOKIE),
         gate:      SearchGate::for_tests(SearchGateMode::PassOnly),
         passes:    Arc::new(PassStore::for_tests(Some(1), &[1, 2], &[(&token, 2)], &[(
            LISTED, 2,
         )])),
         admission: Arc::new(timing::Admission::new(4)),
         started:   Arc::new(Notify::new()),
         release:   Arc::new(Notify::new()),
      };
      fixture.passes.set_test_key(&fixture.key, Some(2));
      let started = Arc::clone(&fixture.started);
      let release = Arc::clone(&fixture.release);
      let search_passes = Arc::clone(&fixture.passes);
      let search_gate = fixture.gate.clone();
      let community_passes = Arc::clone(&fixture.passes);
      let community_gate = fixture.gate.clone();
      let mut reads = Router::new()
         .route("/api/search", get(move |Extension(endpoint): Extension<SearchEndpoint>, ApiQuery(params): ApiQuery<SearchParams>| {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            let passes = Arc::clone(&search_passes);
            let gate = search_gate.clone();
            async move {
               // Exercise the HTTP search authorization inside the socket's
               // key scope, as the real SearchPass extractor does.
               check_search_pass(&HeaderMap::new(), &passes, &gate)?;
               let tab = params.tab()?;
               let (query, cursor) = search_target(&params.search, tab)?;
               let pass = SearchPass { jar: CookieJar::new(), endpoint };
               if let Some(limited) = search_limit(&passes, &pass) {
                  return Ok(limited);
               }
               if query == "upstream-limit" {
                  return Err(Refusal::from(crate::error::Error::RateLimited));
               }
               if query == "slow" {
                  started.notify_one();
                  release.notified().await;
               }
               Ok::<_, Refusal>(json_ok(&json!({
                  "data": [], "meta": {"query": query, "cursor": cursor}
               })))
            }
         }))
         .route("/api/communities/search", get(move |uri: Uri, ApiQuery(params): ApiQuery<PageParams>| {
            let passes = Arc::clone(&community_passes);
            let gate = community_gate.clone();
            async move {
               // Exercise the HTTP Pass authorization as the real community_search handler does.
               check_api_pass(&HeaderMap::new(), &passes, &gate)?;
               echo_read(uri, ApiQuery(params)).await
            }
         }))
         .route("/api/tweets/{id}", get(|Segment(id): Segment| async move {
            json_ok(&json!({
               "data": {"id": id},
               "client": budget::current_client().unwrap().as_str(),
               "paid": budget::has_search_pass(),
               "owner": passes::presented_account_id(),
               "origin": host::request_origin(),
            }))
         }))
         .route("/api/tweets/{id}/replies", get(|ApiQuery(params): ApiQuery<PageParams>| async move {
            params.post_fields()?;
            Ok::<_, Refusal>(json_ok(&json!({"data": [], "meta": {"cursor": params.cursor()?}})))
         }));
      for (op, path) in api_read_paths() {
         if !matches!(op, "search" | "community_search" | "tweet" | "replies") {
            reads = reads.route(path, get(echo_read));
         }
      }
      let passes = Arc::clone(&fixture.passes);
      let gate = fixture.gate.clone();
      let admission = Arc::clone(&fixture.admission);
      let app = Router::new().route(
         "/api/ws",
         get(move |uri: Uri, headers: HeaderMap, ws: Upgrade| {
            let endpoint = Endpoint {
               passes:     Arc::clone(&passes),
               gate:       gate.clone(),
               admission:  Arc::clone(&admission),
               stats:      None,
               pass_reads: None,
               origin:     ORIGIN.to_owned(),
            };
            let reads = reads.clone();
            let client = budget::client_from(ip.parse().unwrap(), &headers, &[]);
            budget::CLIENT.scope(client, async move {
               endpoint.connect(&uri, &headers, ws, || reads)
            })
         }),
      );
      tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
      fixture
   }

   async fn connect(&self, headers: &[(&'static str, &str)]) -> Result<Client, WsError> {
      let mut request = self.url.as_str().into_client_request().unwrap();
      for &(name, value) in headers {
         request.headers_mut().insert(name, value.parse().unwrap());
      }
      let (socket, response) = connect_async(request).await?;
      assert_eq!(
         response.headers()[header::CACHE_CONTROL],
         "private, no-store"
      );
      Ok(socket)
   }

   async fn refused(&self, headers: &[(&'static str, &str)], status: u16) {
      let Err(WsError::Http(response)) = self.connect(headers).await else {
         panic!("expected HTTP refusal {status}");
      };
      assert_eq!(response.status().as_u16(), status);
      assert_eq!(
         response.headers()["cloudflare-cdn-cache-control"],
         "no-store"
      );
   }
}

async fn receive(socket: &mut Client) -> Wire {
   timeout(Duration::from_secs(3), socket.next())
      .await
      .unwrap()
      .unwrap()
      .unwrap()
}

async fn send(socket: &mut Client, request: Value) {
   socket.send(Wire::text(request.to_string())).await.unwrap();
}

async fn response(socket: &mut Client) -> Value {
   let Wire::Text(text) = receive(socket).await else {
      panic!("expected text")
   };
   serde_json::from_str(&text).unwrap()
}

async fn ask(socket: &mut Client, request: Value) -> Value {
   send(socket, request).await;
   response(socket).await
}

#[tokio::test]
async fn handshake_requires_key_or_trusted_ip_and_rejects_foreign_origins() {
   let mut api = Fixture::new(UNLISTED).await;
   api.refused(&[], 401).await;
   api.refused(&[("x-forwarded-for", LISTED)], 401).await;
   api.refused(&[("cookie", &api.cookie)], 401).await;
   api.refused(&[("x-api-key", "bad")], 401).await;
   api.refused(
      &[("x-api-key", &api.key), ("origin", "https://other.example")],
      403,
   )
   .await;
   api.url.push_str("?q=rust");
   api.refused(&[("x-api-key", &api.key)], 400).await;

   let listed = Fixture::new(LISTED).await;
   listed.refused(&[("origin", "null")], 403).await;
   let mut client = listed.connect(&[("origin", ORIGIN)]).await.unwrap();
   let result = ask(&mut client, json!({"op":"tweet","id":"20"})).await;
   assert_eq!(result["status"], 200);
   assert_eq!(result["body"]["client"], LISTED);
   assert_eq!(result["body"]["paid"], true);
   assert_eq!(result["body"]["origin"], ORIGIN);
   assert!(result["body"]["owner"].is_null());
   listed
      .gate
      .save(SearchGateMode::BrowserMaintenance)
      .await
      .unwrap();
   // The whitelisted IP belongs to account 2, but approval requires its key.
   listed
      .gate
      .set_maintenance_api_account(2, true)
      .await
      .unwrap();
   let search = ask(&mut client, json!({"op":"search","q":"rust"})).await;
   assert_eq!(search["status"], 503);
   assert_eq!(search["body"]["errors"][0]["code"], "maintenance");

   let bearer = format!("Bearer {}", listed.key);
   let mut keyed = listed.connect(&[("authorization", &bearer)]).await.unwrap();
   let operation = json!({"op":"search","q":"rust"});
   assert_eq!(ask(&mut keyed, operation.clone()).await["status"], 200);
   listed.passes.set_test_key(&listed.key, None);
   assert_eq!(ask(&mut keyed, operation).await["status"], 503);
   assert_eq!(
      ask(&mut keyed, json!({"op":"user","username":"jack"})).await["status"],
      200
   );
}

#[tokio::test]
async fn all_other_reads_route_to_their_get_during_search_maintenance() {
   let api = Fixture::new(LISTED).await;
   api.gate
      .save(SearchGateMode::BrowserMaintenance)
      .await
      .unwrap();
   let mut client = api.connect(&[]).await.unwrap();
   for (op, path) in [
      ("user", "/api/users/jack"),
      ("user_by_id", "/api/users/id/20"),
      ("user_tweets", "/api/users/jack/tweets"),
      ("user_with_replies", "/api/users/jack/with_replies"),
      ("user_reposts", "/api/users/jack/reposts"),
      ("about", "/api/users/jack/about"),
      ("recommendations", "/api/users/jack/recommendations"),
      ("following", "/api/users/jack/following"),
      ("following_ids", "/api/users/jack/following/ids"),
      ("followers", "/api/users/jack/followers"),
      ("friends", "/api/users/jack/friends"),
      ("retweeters", "/api/tweets/20/retweeters"),
      ("list_tweets", "/api/lists/20/tweets"),
      ("community_tweets", "/api/communities/20/tweets"),
      ("community_search", "/api/communities/search"),
      ("explore_tabs", "/api/explore"),
      ("explore", "/api/explore/for-you"),
      ("trending", "/api/trending/1900000000000000011"),
      ("timeline_sections", "/api/timeline"),
      ("timeline", "/api/timeline/nfl"),
      ("tweets", "/api/tweets"),
   ] {
      let mut frame = json!({"op":op,"request_id":op});
      if path.contains("/jack") {
         frame["username"] = json!("@jack");
      } else if op == "community_search" {
         frame["q"] = json!("rust");
      } else if op == "explore" {
         frame["tab"] = json!("For_You");
      } else if op == "timeline" {
         frame["section"] = json!("NFL");
      } else if op == "trending" {
         frame["id"] = json!("1900000000000000011");
      } else if op == "tweets" {
         frame["ids"] = json!(["20", "9007199254740993"]);
      } else if !matches!(op, "explore_tabs" | "timeline_sections") {
         frame["id"] = json!("20");
      }
      let answer = ask(&mut client, frame).await;
      assert_eq!(answer["status"], 200, "{op}: {answer}");
      assert_eq!(answer["request_id"], op);
      assert_eq!(answer["body"]["paid"], true);
      assert_eq!(answer["body"]["path"], path);
      if op == "tweets" {
         assert_eq!(
            answer["body"]["query"],
            json!({"ids":"20,9007199254740993"})
         );
      } else if op == "community_search" {
         assert_eq!(answer["body"]["query"], json!({"q":"rust"}));
      } else {
         assert_eq!(answer["body"]["query"], json!({}));
      }
   }
}

#[tokio::test]
async fn path_parameters_are_separate_from_fields_counts_and_opaque_cursors() {
   let api = Fixture::new(UNLISTED).await;
   let mut client = api.connect(&[("x-api-key", &api.key)]).await.unwrap();
   let cursor = "++a/b=&#?%";
   let graph = ask(
      &mut client,
      json!({
         "op":"followers", "username":"id", "user.fields":"verified,bio",
         "cursor":cursor, "count":50, "request_id":"f1"
      }),
   )
   .await;
   assert_eq!(graph["body"]["path"], "/api/users/@id/followers");
   assert_eq!(
      graph["body"]["query"],
      json!({
         "user.fields":"verified,bio", "cursor":cursor, "count":"50"
      })
   );
   let posts = ask(
      &mut client,
      json!({
         "op":"community_tweets", "id":"123", "ranking":"top", "tweet.fields":"media,author"
      }),
   )
   .await;
   assert_eq!(
      posts["body"]["query"],
      json!({"ranking":"top","tweet.fields":"media,author"})
   );
   let replies = ask(
      &mut client,
      json!({"op":"user_with_replies","username":"nasa","cursor":cursor,"tweet.fields":"reply"}),
   )
   .await;
   assert_eq!(replies["body"]["path"], "/api/users/nasa/with_replies");
   assert_eq!(
      replies["body"]["query"],
      json!({"cursor":cursor,"tweet.fields":"reply"})
   );
   let reposts = ask(
      &mut client,
      json!({
         "op":"user_reposts","username":"id","cursor":cursor,
         "tweet.fields":"repost,author","user.fields":"verified","request_id":"rp1"
      }),
   )
   .await;
   assert_eq!(reposts["request_id"], "rp1");
   assert_eq!(reposts["body"]["path"], "/api/users/@id/reposts");
   assert_eq!(
      reposts["body"]["query"],
      json!({"cursor":cursor,"tweet.fields":"repost,author","user.fields":"verified"})
   );
   let batch = ask(&mut client, json!({"op":"tweets","ids":"20,21"})).await;
   assert_eq!(batch["body"]["query"], json!({"ids":"20,21"}));
}

#[tokio::test]
async fn reads_share_parameters_and_revocation_takes_effect_on_an_open_socket() {
   let api = Fixture::new(UNLISTED).await;
   let bearer = format!("Bearer {}", api.key);
   let mut socket = api.connect(&[("authorization", &bearer)]).await.unwrap();
   let tweet = json!({"op":"tweet", "id":"9007199254740993", "request_id":"read"});
   let result = ask(&mut socket, tweet.clone()).await;
   assert_eq!(result["request_id"], "read");
   assert_eq!(result["body"]["data"]["id"], "9007199254740993");
   assert_eq!(result["body"]["client"], UNLISTED);
   assert_eq!(result["body"]["owner"], 2);
   assert_eq!(result["body"]["paid"], true);
   let query = "tea & coffee + #rust ☕";
   let cursor = "a+b%&f=users";
   let search = ask(
      &mut socket,
      json!({"op":"search","q":query,"cursor":cursor}),
   )
   .await;
   assert_eq!(
      search["body"]["meta"],
      json!({"cursor":cursor, "query":query})
   );
   let operators = r#"("football" OR "basketball") -filter:retweets min_replies:100 since_id:123456 lang:en url:"https://example.com/a?b=1&c=2""#;
   let op_search = ask(
      &mut socket,
      json!({"op":"search","q":operators,"f":"latest"}),
   )
   .await;
   assert_eq!(op_search["status"], 200);
   assert_eq!(op_search["body"]["meta"]["query"], operators);
   let replies = ask(
      &mut socket,
      json!({"op":"replies","id":"20","cursor":cursor}),
   )
   .await;
   assert_eq!(replies["body"]["meta"]["cursor"], cursor);
   for mut bad in [
      json!({"op":"search","q":"x".repeat(513)}),
      json!({"op":"replies","id":"20","tweet.fields":"nothing"}),
      json!({"op":"tweet","id":"20/replies"}),
      json!({"op":"tweet","id":20}),
      json!({"op":"search","q":["rust"]}),
      json!({"op":"user","username":"jack/following"}),
      json!({"op":"user_tweets","username":"%2Fsearch"}),
      json!({"op":"user_reposts"}),
      json!({"op":"user_reposts","username":"jack/tweets"}),
      json!({"op":"user_reposts","username":"%2Fsearch"}),
      json!({"op":"user_reposts","username":123}),
      json!({"op":"user_reposts","username":"nasa","cursor":123}),
      json!({"op":"recommendations"}),
      json!({"op":"user_by_id","id":"20?cursor=other"}),
      json!({"op":"list_tweets","id":"a"}),
      json!({"op":"community_tweets"}),
      json!({"op":"trending","id":"20/other"}),
      json!({"op":"trending","id":1900000000000000011_i64}),
      json!({"op":"explore"}),
      json!({"op":"explore","tab":"news?cursor=x"}),
      json!({"op":"explore","tab":"../search"}),
      json!({"op":"explore","tab":"%2Fsearch"}),
      json!({"op":"explore","tab":12}),
      json!({"op":"timeline"}),
      json!({"op":"timeline","section":"../search"}),
      json!({"op":"timeline","section":"no-such-section"}),
      json!({"op":"followers","username":"jack","count":-1}),
      json!({"op":"friends","username":"jack","count":"abc"}),
      json!({"op":"tweets","ids":[20]}),
      json!({"op":"tweets","ids":[]}),
      json!({"op":"tweets","ids":["20,21"]}),
      json!({"op":"/api/ws"}),
      json!({"op":"/api/openapi.json"}),
      json!({"op":"unsupported"}),
   ] {
      bad["request_id"] = json!("bad");
      let rejected = ask(&mut socket, bad).await;
      assert_eq!(rejected["request_id"], "bad");
      assert_eq!(rejected["status"], 400);
      assert_eq!(rejected["body"]["errors"][0]["code"], "invalid");
   }
   socket.send(Wire::text("not JSON")).await.unwrap();
   assert_eq!(response(&mut socket).await["status"], 400);
   api.passes.set_test_key(&api.key, None);
   assert_eq!(ask(&mut socket, tweet).await["status"], 401);
   assert!(
      api.admission
         .snapshot()
         .iter()
         .any(|row| row.route == "/api/tweets/{id}/replies")
   );
}

#[tokio::test]
async fn sockets_share_the_http_quota_across_maintenance_changes() {
   let api = Fixture::new(LISTED).await;
   let mut keyed = api.connect(&[("x-api-key", &api.key)]).await.unwrap();
   let mut listed = api.connect(&[]).await.unwrap();
   let search = json!({"op":"search","q":"rust","request_id":"s1"});
   let community = json!({
      "op":"community_search","q":"rust & tea","f":"top","cursor":"a+/=",
      "user.fields":"verified","request_id":"c1"
   });
   api.gate
      .save(SearchGateMode::BrowserMaintenance)
      .await
      .unwrap();
   assert_eq!(ask(&mut keyed, search.clone()).await["status"], 503);
   // Community-only search stays available during search maintenance without
   // special approval, over both API keys and whitelisted IPs, using no quota.
   assert_eq!(ask(&mut keyed, community.clone()).await["status"], 200);
   assert_eq!(ask(&mut listed, community.clone()).await["status"], 200);
   assert_eq!(api.passes.search_usage(2).api.minute, 0);
   api.gate.set_maintenance_api_account(2, true).await.unwrap();
   assert_eq!(ask(&mut keyed, search.clone()).await["status"], 200);
   assert_eq!(api.passes.search_usage(2).api.minute, 1);
   api.gate.save(SearchGateMode::Off).await.unwrap();
   let jar = CookieJar::from_headers(&HeaderMap::from_iter([(
      header::COOKIE,
      api.cookie.parse().unwrap(),
   )]));
   let pass = SearchPass {
      jar,
      endpoint: SearchEndpoint::Api,
   };
   // One admitted search per socket, the rest of the standard API window
   // via HTTP. The public API limits do not apply to this pass.
   let rates = api.passes.boost_market().settings.standard;
   let http_reads = rates.minute - 2;
   for _ in 0..http_reads {
      assert!(search_limit(&api.passes, &pass).is_none());
   }
   assert_eq!(ask(&mut listed, search.clone()).await["status"], 200);
   let denied = ask(
      &mut keyed,
      json!({"op":"search","q":"x","format":"raw","request_id":"last"}),
   )
   .await;
   assert_eq!(denied["request_id"], "last");
   assert_eq!(denied["status"], 429);
   assert_eq!(denied["body"]["errors"][0]["code"], "rate_limited");
   assert!((1..=60).contains(&denied["retry_after"].as_u64().unwrap()));
   let quota = &denied["body"]["errors"][0]["quota"];
   assert_eq!(quota["window"], "minute");
   assert_eq!(quota["minute"]["limit"], rates.minute);
   assert_eq!(quota["minute"]["retry_after"], denied["retry_after"]);
   assert_eq!(
      quota["hour"],
      json!({"limit": rates.hour, "retry_after": 0})
   );
   assert!(quota.get("account").is_none());
   assert!(quota.get("used").is_none());
   // A full API window still permits an explicit community-only read.
   let limited_results = ask(&mut listed, community.clone()).await;
   assert_eq!(limited_results["status"], 200);
   assert_eq!(limited_results["request_id"], "c1");
   assert_eq!(
      limited_results["body"],
      json!({
         "paid":true, "path":"/api/communities/search",
         "query":{"q":"rust & tea","f":"top","cursor":"a+/=","user.fields":"verified"}
      })
   );
   assert_eq!(api.passes.search_usage(2).api.minute, rates.minute);
   let http = search_limit(&api.passes, &pass).unwrap();
   assert_eq!(http.status(), 429);
   assert_eq!(http.headers()["x-teapot-search-window"], "minute");
   assert_eq!(http.headers()["cache-control"], "private, no-store");
   assert_eq!(http.headers()["cloudflare-cdn-cache-control"], "no-store");
   let panel = api.passes.limits_panel(60);
   assert_eq!(panel.events.len(), 2);
   assert_eq!(panel.events[0].endpoint, SearchEndpoint::Api);
   assert_eq!(panel.events[1].endpoint, SearchEndpoint::WebSocket);
   let Trigger::Quota {
      account: Some(2),
      tier: Tier::Standard,
      limit,
   } = panel.events[1].trigger
   else {
      panic!()
   };
   assert_eq!(limit.own.used.minute, rates.minute);
   assert_eq!(limit.own.used.hour, rates.minute);
   assert_eq!(api.passes.search_usage(2).browser.minute, 0);
   let traffic = panel.traffic;
   assert_eq!(traffic.channels[Channel::WebSocket as usize].allowed, 2);
   assert_eq!(traffic.channels[Channel::WebSocket as usize].minute_only, 1);
   assert_eq!(
      traffic.channels[Channel::Api as usize].allowed,
      http_reads as u64
   );
   assert_eq!(traffic.channels[Channel::Api as usize].blocked(), 1);
   assert_eq!(
      ask(&mut keyed, json!({"op":"tweet","id":"20"})).await["status"],
      200
   );
   api.gate.save(SearchGateMode::AdminOnly).await.unwrap();
   assert_eq!(ask(&mut keyed, search).await["status"], 503);
   assert_eq!(ask(&mut keyed, community.clone()).await["status"], 200);
   assert_eq!(ask(&mut listed, community).await["status"], 200);
}

#[tokio::test]
async fn socket_upstream_429_is_not_a_local_quota_or_http_api_denial() {
   let api = Fixture::new(LISTED).await;
   let mut socket = api.connect(&[]).await.unwrap();
   let denied = ask(&mut socket, json!({"op":"search", "q":"upstream-limit"})).await;
   assert_eq!(denied["status"], 429);
   assert!(denied["body"]["errors"][0].get("quota").is_none());
   let panel = api.passes.limits_panel(60);
   assert_eq!(panel.traffic.total().allowed, 1);
   assert_eq!(panel.traffic.total().blocked(), 0);
   assert_eq!(panel.events.len(), 1);
   assert_eq!(panel.events[0].endpoint, SearchEndpoint::WebSocket);
   assert_eq!(panel.events[0].trigger, Trigger::Other {
      cause:       Throttle::Upstream,
      retry_after: Some(60),
   });
}

#[tokio::test]
async fn approvals_are_live_and_revocation_covers_pending_search_results() {
   let api = Fixture::new(UNLISTED).await;
   let mut client = api.connect(&[("x-api-key", &api.key)]).await.unwrap();
   let search = json!({"op":"search","q":"rust","format":"raw"});
   api.gate
      .save(SearchGateMode::BrowserMaintenance)
      .await
      .unwrap();
   api.gate.set_maintenance_api_account(1, true).await.unwrap();
   let denied = ask(&mut client, search.clone()).await;
   assert_eq!(denied["status"], 503);
   assert_eq!(denied["body"]["errors"][0]["code"], "maintenance");
   api.gate.set_maintenance_api_account(2, true).await.unwrap();
   assert_eq!(ask(&mut client, search.clone()).await["status"], 200);
   send(
      &mut client,
      json!({"op":"search","q":"slow","request_id":"first"}),
   )
   .await;
   timeout(Duration::from_secs(3), api.started.notified())
      .await
      .unwrap();
   api.gate
      .set_maintenance_api_account(2, false)
      .await
      .unwrap();
   api.release.notify_one();
   let pending = response(&mut client).await;
   assert_eq!(pending["request_id"], "first");
   assert_eq!(pending["status"], 503);
   assert_eq!(ask(&mut client, search).await["status"], 503);
   assert_eq!(
      ask(&mut client, json!({"op":"community_search","q":"rust"})).await["status"],
      200
   );
   assert_eq!(
      ask(&mut client, json!({"op":"replies","id":"20"})).await["status"],
      200
   );
}

#[tokio::test]
async fn approval_cannot_override_admin_only_or_global_api_maintenance() {
   let api = Fixture::new(UNLISTED).await;
   api.gate.set_maintenance_api_account(2, true).await.unwrap();
   let mut client = api.connect(&[("x-api-key", &api.key)]).await.unwrap();
   let search = json!({"op":"search","q":"rust"});
   let community = json!({"op":"community_search","q":"rust"});
   let read = json!({"op":"recommendations","username":"nasa"});
   let reposts = json!({"op":"user_reposts","username":"nasa"});
   api.gate.save(SearchGateMode::AdminOnly).await.unwrap();
   assert_eq!(ask(&mut client, search.clone()).await["status"], 503);
   assert_eq!(ask(&mut client, community.clone()).await["status"], 200);
   assert_eq!(ask(&mut client, read.clone()).await["status"], 200);
   assert_eq!(ask(&mut client, reposts.clone()).await["status"], 200);
   api.passes.set_test_key(&api.key, Some(1));
   assert_eq!(ask(&mut client, search.clone()).await["status"], 503);
   api.passes.set_test_key(&api.key, Some(2));
   api.gate
      .save(SearchGateMode::BrowserMaintenance)
      .await
      .unwrap();
   assert_eq!(ask(&mut client, search.clone()).await["status"], 200);
   assert_eq!(ask(&mut client, reposts.clone()).await["status"], 200);
   api.gate.set_api_maintenance(true).await.unwrap();
   assert_eq!(ask(&mut client, search).await["status"], 503);
   assert_eq!(ask(&mut client, community).await["status"], 503);
   assert_eq!(ask(&mut client, read).await["status"], 503);
   assert_eq!(ask(&mut client, reposts).await["status"], 503);
   api.refused(&[("x-api-key", &api.key)], 503).await;
   advance(HEARTBEAT).await;
   let Wire::Close(Some(frame)) = receive(&mut client).await else {
      panic!("global maintenance should close connected sockets");
   };
   assert_eq!(u16::from(frame.code), close_code::AGAIN);
}

// Advance the server timers without waiting on wall time. Keep time running
// for socket I/O so Tokio cannot auto-advance through a pending read.
async fn advance(duration: Duration) {
   time::pause();
   time::advance(duration).await;
   time::resume();
}

#[tokio::test]
async fn sockets_that_never_read_pings_release_their_connection_slots() {
   let api = Fixture::new(LISTED).await;
   let mut idle = Vec::new();
   for _ in 0..4 {
      idle.push(api.connect(&[]).await.unwrap());
   }
   api.refused(&[], 429).await;
   advance(PONG_LIMIT + Duration::from_secs(1)).await;
   let mut fresh = api.connect(&[]).await.unwrap();
   assert_eq!(
      ask(&mut fresh, json!({"op":"tweet","id":"20"})).await["status"],
      200
   );
   drop(idle);
}

#[tokio::test]
async fn slow_calls_allow_heartbeat_and_are_bounded_by_capacity_and_http_deadline() {
   let api = Fixture::new(LISTED).await;
   let mut client = api.connect(&[]).await.unwrap();
   for n in 0..MAX_IN_FLIGHT {
      send(
         &mut client,
         json!({"op":"search","q":"slow","request_id":n.to_string()}),
      )
      .await;
   }
   let busy = ask(
      &mut client,
      json!({"op":"tweet","id":"20","request_id":"extra"}),
   )
   .await;
   assert_eq!(busy["request_id"], "extra");
   assert_eq!(busy["status"], 429);
   assert_eq!(busy["retry_after"], 1);
   assert!(api.passes.limits_panel(60).events.is_empty());
   let busy_search = ask(&mut client, json!({"op":"search","q":"busy"})).await;
   assert_eq!(busy_search["status"], 429);
   let panel = api.passes.limits_panel(60);
   assert_eq!(panel.traffic.total().blocked(), 0);
   assert_eq!(panel.events[0].trigger, Trigger::Other {
      cause:       Throttle::Socket,
      retry_after: Some(1),
   });
   let busy_community = ask(&mut client, json!({"op":"community_search","q":"rust"})).await;
   assert_eq!(busy_community["status"], 429);
   assert!(busy_community["body"]["errors"][0].get("quota").is_none());
   let panel = api.passes.limits_panel(60);
   assert_eq!(panel.events[0].endpoint, SearchEndpoint::CommunityWebSocket);
   assert_eq!(panel.traffic.total().blocked(), 0);
   client.send(Wire::Ping("client".into())).await.unwrap();
   assert_eq!(receive(&mut client).await, Wire::Pong("client".into()));
   for _ in 0..2 {
      advance(HEARTBEAT).await;
      assert!(matches!(receive(&mut client).await, Wire::Ping(_)));
      client.flush().await.unwrap();
   }
   advance(Duration::from_secs(6)).await;
   for _ in 0..MAX_IN_FLIGHT {
      let result = response(&mut client).await;
      assert_eq!(result["status"], 408);
      assert_eq!(result["body"]["errors"][0]["code"], "timeout");
   }
   assert_eq!(
      ask(&mut client, json!({"op":"tweet","id":"20"})).await["status"],
      200
   );
}

fn write_masked_frame(buf: &mut Vec<u8>, fin: bool, rsv1: bool, opcode: u8, payload: &[u8]) {
   buf.push((u8::from(fin) << 7) | (u8::from(rsv1) << 6) | (opcode & 0x0F));
   let mask = [0x37_u8, 0xFA, 0x21, 0x3D];
   if payload.len() <= 125 {
      buf.push(0x80 | u8::try_from(payload.len()).unwrap());
   } else {
      buf.push(0x80 | 126);
      buf.extend_from_slice(&u16::try_from(payload.len()).unwrap().to_be_bytes());
   }
   buf.extend_from_slice(&mask);
   for (idx, byte) in payload.iter().enumerate() {
      buf.push(*byte ^ mask[idx & 3]);
   }
}

async fn read_server_frame(stream: &mut TcpStream) -> (bool, bool, u8, Vec<u8>) {
   let mut head = [0_u8; 2];
   timeout(Duration::from_secs(3), stream.read_exact(&mut head))
      .await
      .unwrap()
      .unwrap();
   let fin = (head[0] & 0x80) != 0;
   let rsv1 = (head[0] & 0x40) != 0;
   let opcode = head[0] & 0x0F;
   assert_eq!(head[1] & 0x80, 0, "server frames must be unmasked");
   let len7 = head[1] & 0x7F;
   let len = match len7 {
      0..=125 => usize::from(len7),
      126 => {
         let mut ext = [0_u8; 2];
         stream.read_exact(&mut ext).await.unwrap();
         usize::from(u16::from_be_bytes(ext))
      },
      127 => {
         let mut ext = [0_u8; 8];
         stream.read_exact(&mut ext).await.unwrap();
         usize::try_from(u64::from_be_bytes(ext)).unwrap()
      },
      _ => unreachable!(),
   };
   let mut payload = vec![0_u8; len];
   if len > 0 {
      timeout(Duration::from_secs(3), stream.read_exact(&mut payload))
         .await
         .unwrap()
         .unwrap();
   }
   (fin, rsv1, opcode, payload)
}

async fn connect_raw_deflate(url: &str, api_key: &str, ext_header: &str) -> (TcpStream, String) {
   let addr = url
      .strip_prefix("ws://")
      .unwrap()
      .strip_suffix("/api/ws")
      .unwrap();
   let mut stream = TcpStream::connect(addr).await.unwrap();
   let key = BASE64.encode(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
   let req = format!(
      "GET /api/ws HTTP/1.1\r\n\
       Host: {addr}\r\n\
       Upgrade: websocket\r\n\
       Connection: Upgrade\r\n\
       Sec-WebSocket-Key: {key}\r\n\
       Sec-WebSocket-Version: 13\r\n\
       Sec-WebSocket-Extensions: {ext_header}\r\n\
       X-Api-Key: {api_key}\r\n\r\n"
   );
   stream.write_all(req.as_bytes()).await.unwrap();
   let mut resp = Vec::new();
   let mut byte = [0_u8; 1];
   while !resp.ends_with(b"\r\n\r\n") {
      timeout(Duration::from_secs(3), stream.read_exact(&mut byte))
         .await
         .unwrap()
         .unwrap();
      resp.push(byte[0]);
   }
   let header_text = String::from_utf8(resp).unwrap();
   assert!(
      header_text.starts_with("HTTP/1.1 101 "),
      "expected 101: {header_text}"
   );
   let expected_accept = accept_header(key.as_bytes()).to_str().unwrap().to_owned();
   assert!(header_text.to_ascii_lowercase().contains(&format!(
      "sec-websocket-accept: {}",
      expected_accept.to_ascii_lowercase()
   )));
   (stream, header_text)
}

#[tokio::test]
async fn per_message_compress_option_supports_gzip_deflate_and_zstd() {
   use std::io::Read as _;

   let api = Fixture::new(UNLISTED).await;
   let mut client = api.connect(&[("x-api-key", &api.key)]).await.unwrap();
   let query = "weather_with_enough_repeated_characters_to_compress_well_weather_weather";

   for algo in ["gzip", "deflate", "zstd"] {
      send(
         &mut client,
         json!({
            "op": "community_search",
            "q": query,
            "f": "latest",
            "compress": algo,
            "request_id": algo,
         }),
      )
      .await;
      let Wire::Binary(bytes) = receive(&mut client).await else {
         panic!("expected binary frame for {algo}");
      };
      let decoded = match algo {
         "gzip" => {
            let mut out = Vec::new();
            flate2::read::GzDecoder::new(&bytes[..])
               .read_to_end(&mut out)
               .unwrap();
            out
         },
         "deflate" => {
            let mut out = Vec::new();
            flate2::read::DeflateDecoder::new(&bytes[..])
               .read_to_end(&mut out)
               .unwrap();
            out
         },
         "zstd" => zstd::stream::decode_all(&bytes[..]).unwrap(),
         _ => unreachable!(),
      };
      let answer: Value = serde_json::from_slice(&decoded).unwrap();
      assert_eq!(answer["status"], 200);
      assert_eq!(answer["request_id"], algo);
      assert_eq!(answer["body"]["path"], "/api/communities/search");
      // `compress` must never be forwarded into the internal query string.
      assert_eq!(
         answer["body"]["query"],
         json!({"q": query, "f": "latest"})
      );
   }

   let plain = ask(
      &mut client,
      json!({"op": "tweet", "id": "20", "compress": "none", "request_id": "p1"}),
   )
   .await;
   assert_eq!(plain["status"], 200);
   assert_eq!(plain["request_id"], "p1");

   let invalid = ask(
      &mut client,
      json!({"op": "tweet", "id": "20", "compress": "brotli", "request_id": "bad"}),
   )
   .await;
   assert_eq!(invalid["status"], 400);
   assert_eq!(invalid["request_id"], "bad");
   assert_eq!(invalid["body"]["errors"][0]["code"], "invalid");
}

#[tokio::test]
async fn rfc7692_permessage_deflate_negotiates_compresses_and_guards_bombs() {
   let api = Fixture::new(UNLISTED).await;

   // Unsupported server_max_window_bits (< 15) declines extension and falls back to plain WS.
   let (mut plain_stream, plain_hdrs) = connect_raw_deflate(
      &api.url,
      &api.key,
      "permessage-deflate; server_max_window_bits=9",
   )
   .await;
   assert!(
      !plain_hdrs
         .to_ascii_lowercase()
         .contains("sec-websocket-extensions:"),
      "expected no extension header: {plain_hdrs}"
   );
   drop(plain_stream.shutdown().await);

   // Standard browser/client offer negotiates stateless permessage-deflate.
   let (mut stream, hdrs) = connect_raw_deflate(
      &api.url,
      &api.key,
      "permessage-deflate; server_max_window_bits=10, permessage-deflate; client_max_window_bits",
   )
   .await;
   let lower = hdrs.to_ascii_lowercase();
   assert!(
      lower.contains(&format!("sec-websocket-extensions: {DEFLATE_EXTENSION}")),
      "missing negotiated extension: {hdrs}"
   );
   assert!(lower.contains("cache-control: private, no-store"));

   // Send a fragmented compressed text frame (`RSV1=1` on first fragment only) whose answer
   // exceeds DEFLATE_THRESHOLD so the server returns an RSV1=1 compressed text frame.
   let long_q = "rust_async_websocket_compression_repeated_repeated_repeated_repeated";
   let req_json = json!({
      "op": "community_search",
      "q": long_q,
      "f": "latest",
      "user.fields": "verified,followers,following,posts,bio,location",
      "request_id": "deflate-1"
   })
   .to_string();
   let req_deflated = deflate_permessage(req_json.as_bytes()).unwrap();
   let split = req_deflated.len() / 2;
   let mut wire = Vec::new();
   write_masked_frame(&mut wire, false, true, 0x01, &req_deflated[..split]);
   // Interleave a control Ping right between fragments per RFC 6455 §5.4.
   write_masked_frame(&mut wire, true, false, 0x09, b"hb");
   write_masked_frame(&mut wire, true, false, 0x00, &req_deflated[split..]);
   stream.write_all(&wire).await.unwrap();

   let (fin, rsv1, op, payload) = read_server_frame(&mut stream).await;
   assert!(fin && !rsv1 && op == 0x0A && payload == b"hb");

   let (fin, rsv1, op, comp_payload) = read_server_frame(&mut stream).await;
   assert!(fin && op == 0x01);
   assert!(rsv1, "expected RSV1=1 compressed text frame");
   let raw_bytes = inflate_permessage(&comp_payload, MAX_RESPONSE).unwrap();
   assert!(
      comp_payload.len() < raw_bytes.len(),
      "expected compressed {} < plain {}",
      comp_payload.len(),
      raw_bytes.len()
   );
   let parsed: Value = serde_json::from_slice(&raw_bytes).unwrap();
   assert_eq!(parsed["status"], 200);
   assert_eq!(parsed["request_id"], "deflate-1");
   assert_eq!(parsed["body"]["query"]["q"], long_q);

   // Explicit `"compress": "zstd"` inside a permessage-deflate socket keeps RSV1=0
   // so the payload is never double-compressed.
   let zstd_req = json!({
      "op": "community_search",
      "q": long_q,
      "compress": "zstd",
      "request_id": "zstd-1"
   })
   .to_string();
   let mut zframe = Vec::new();
   write_masked_frame(&mut zframe, true, false, 0x01, zstd_req.as_bytes());
   stream.write_all(&zframe).await.unwrap();
   let (fin, rsv1, op, zbytes) = read_server_frame(&mut stream).await;
   assert!(fin && !rsv1 && op == 0x02);
   let zval: Value = serde_json::from_slice(&zstd::stream::decode_all(&zbytes[..]).unwrap()).unwrap();
   assert_eq!(zval["status"], 200);
   assert_eq!(zval["request_id"], "zstd-1");

   // Decompression bomb (> MAX_REQUEST decompressed bytes from small wire frame) closes with 1009.
   let bomb_plain = vec![b'a'; MAX_REQUEST + 512];
   let bomb_comp = deflate_permessage(&bomb_plain).unwrap();
   assert!(bomb_comp.len() < 1024);
   let mut bframe = Vec::new();
   write_masked_frame(&mut bframe, true, true, 0x01, &bomb_comp);
   stream.write_all(&bframe).await.unwrap();
   let (fin, _rsv1, op, close_payload) = read_server_frame(&mut stream).await;
   assert!(fin && op == 0x08 && close_payload.len() >= 2);
   assert_eq!(
      u16::from_be_bytes([close_payload[0], close_payload[1]]),
      close_code::SIZE
   );
}
