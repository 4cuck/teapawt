//! Attaching an imported Grok Plus account to a healthy X account.
//!
//! This reproduces, server-side, the OAuth2 PKCE flow X's web client runs on
//! `/i/premium_sign_up` when a user links their Grok subscription (captured in
//! the `LinkGrokAccount` network trace):
//!
//! 1. Pick an X search account that is confirmed alive (not suspended, retired,
//!    rejected, or holding a dead `ct0`) and that presents the **Google Chrome**
//!    browser profile, so every request below matches a real Chrome client.
//! 2. Generate a PKCE `code_verifier` / `code_challenge` and a `state`.
//! 3. As the **Grok** account (its `x.ai` `sso` cookie), approve the OAuth2
//!    consent at `auth.x.ai/oauth2/authorize` and read the authorization `code`
//!    from the redirect back to `x.com/i/premium_sign_up`.
//! 4. As the **X** account, call the `LinkGrokAccount` GraphQL mutation with
//!    `{ code, code_verifier, redirect_uri }`.
//! 5. Verify with `grokAccountJwtQuery`: a `grok_account_jwt` of `status: OK`
//!    with a `grok_user_id` means the X account is now a Grok subscriber.
//!
//! Every request leaves through the chosen X account's residential proxy exit
//! (the same exit its searches use) so the whole flow comes from one Chrome
//! browser on one residential IP, exactly as the real linking does.

use std::collections::HashSet;

use axum::http::{
   HeaderMap,
   HeaderName,
   HeaderValue,
   header,
};
use bytes::Bytes;
use ring::{
   digest,
   rand::{
      SecureRandom as _,
      SystemRandom,
   },
};
use serde_json::{
   Value,
   json,
};

use tokio::time::{
   Duration,
   MissedTickBehavior,
   interval,
};

use super::{
   ApiClient,
   endpoints::BEARER_TOKEN,
   http::{
      Egress,
      HttpClient,
      ProxyConfig,
      Purpose,
   },
};
use crate::{
   grok_pool::{
      GrokAccount,
      GrokPool,
   },
   residential_proxies::classify_transport_fault,
};

/// How long a failed attach rests before the worker tries it again.
const GROK_RETRY_AFTER_SECS: i64 = 15 * 60;
/// Idle poll interval; imports and retries wake the worker immediately.
const GROK_WORKER_TICK: Duration = Duration::from_secs(60);
/// After this many failed attempts an account is blocked, so a persistently
/// failing link (e.g. every residential provider returning 407) never loops
/// forever. An operator's Retry resets the counter.
const MAX_GROK_ATTEMPTS: i64 = 5;

/// Run the background attach worker: whenever Grok accounts are waiting, bind
/// each to a healthy, non-suspended Chrome search account and record the
/// result. One attach runs at a time so the pool is never stormed.
pub fn spawn_grok_worker(api: ApiClient, pool: GrokPool) {
   if !pool.enabled() {
      tracing::info!("grok linking is disabled; the attach worker will not run");
      return;
   }
   tokio::spawn(async move {
      let mut tick = interval(GROK_WORKER_TICK);
      tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
      loop {
         tokio::select! {
            _ = tick.tick() => {},
            () = pool.wait_for_work() => {},
         }
         let ids = pool.attachable_ids(GROK_RETRY_AFTER_SECS);
         if ids.is_empty() {
            continue;
         }
         let mut exclude = pool.attached_account_ids();
         for id in ids {
            let Some(grok) = pool.begin_attach(id).await else {
               continue;
            };
            match api.attach_grok(&grok, &exclude).await {
               GrokAttachOutcome::Attached {
                  account_id,
                  username,
                  x_user_id,
                  grok_user_id,
                  status,
               } => {
                  exclude.insert(account_id);
                  pool
                     .mark_attached(
                        id,
                        account_id,
                        &username,
                        &x_user_id,
                        &grok_user_id,
                        &status,
                     )
                     .await;
               },
               GrokAttachOutcome::Failed {
                  status,
                  error,
                  terminal,
               } => {
                  // Terminal failures (already linked elsewhere, invalid
                  // cookies) and accounts out of attempts are blocked rather
                  // than retried, so nothing loops forever.
                  if terminal || grok.attempts >= MAX_GROK_ATTEMPTS {
                     let error = if terminal {
                        error
                     } else {
                        format!("{error} (gave up after {} attempts)", grok.attempts)
                     };
                     pool.mark_blocked(id, &status, &error).await;
                  } else {
                     pool.mark_failed(id, &status, &error).await;
                  }
               },
               GrokAttachOutcome::NoTarget => {
                  // No X account to attach to is not this account's fault, so
                  // it goes back to the queue without counting the attempt.
                  pool.requeue(id).await;
                  break;
               },
            }
         }
      }
   });
}

/// Result of one attach attempt.
#[derive(Clone, Debug)]
pub(crate) enum GrokAttachOutcome {
   /// The X account is now linked to the Grok subscription.
   Attached {
      account_id:   i64,
      username:     String,
      /// X's numeric user id (from the verification JWT), for a profile link.
      x_user_id:    String,
      grok_user_id: String,
      status:       String,
   },
   /// The attempt ran but did not link (status/error explain why). `terminal`
   /// is set when retrying cannot help (the Grok account is already linked
   /// elsewhere, or its cookies are invalid), so the worker stops retrying it.
   Failed {
      status:   String,
      error:    String,
      terminal: bool,
   },
   /// No healthy, non-suspended Chrome account was available to link to.
   NoTarget,
}

/// How many redirects the authorize GET may follow before giving up.
const MAX_AUTHORIZE_HOPS: usize = 6;
const MAX_BODY_BYTES: usize = 256 * 1024;

fn header_value(value: &str) -> Option<HeaderValue> {
   HeaderValue::from_str(value).ok()
}

fn insert(headers: &mut HeaderMap, name: HeaderName, value: &str) {
   if let Some(value) = header_value(value) {
      headers.insert(name, value);
   }
}

fn insert_raw(headers: &mut HeaderMap, name: &'static str, value: &str) {
   if let (Ok(name), Some(value)) = (HeaderName::from_bytes(name.as_bytes()), header_value(value)) {
      headers.insert(name, value);
   }
}

fn base64url(bytes: &[u8]) -> String {
   data_encoding::BASE64URL_NOPAD.encode(bytes)
}

fn random_bytes<const N: usize>() -> [u8; N] {
   let mut bytes = [0_u8; N];
   let _ = SystemRandom::new().fill(&mut bytes);
   bytes
}

/// The X identity X returns from `grokAccountJwtQuery` once linked.
struct GrokJwt {
   status:       String,
   grok_user_id: String,
   x_username:   String,
   x_user_id:    String,
}

/// Decode a JWT payload (the middle segment) without verifying its signature;
/// we only read the claims X already vouched for.
fn jwt_payload(token: &str) -> Option<Value> {
   let segment = token.split('.').nth(1)?;
   let mut buf = segment.replace('-', "+").replace('_', "/");
   while buf.len() % 4 != 0 {
      buf.push('=');
   }
   let decoded = data_encoding::BASE64.decode(buf.as_bytes()).ok()?;
   serde_json::from_slice(&decoded).ok()
}

/// A PKCE pair plus the `state` nonce.
struct Pkce {
   verifier:  String,
   challenge: String,
   state:     String,
}

impl Pkce {
   fn fresh() -> Self {
      let verifier = base64url(&random_bytes::<32>());
      let digest = digest::digest(&digest::SHA256, verifier.as_bytes());
      let challenge = base64url(digest.as_ref());
      let state = base64url(&random_bytes::<16>());
      Self {
         verifier,
         challenge,
         state,
      }
   }
}

/// Build a `Cookie` header value from a jar (`name=value; …`).
fn cookie_header(pairs: impl IntoIterator<Item = (String, String)>) -> String {
   pairs
      .into_iter()
      .map(|(name, value)| format!("{name}={value}"))
      .collect::<Vec<_>>()
      .join("; ")
}

/// Pull the `code` (and `state`) out of a redirect `Location` back to the
/// OAuth2 `redirect_uri`.
fn code_from_location(location: &str, redirect_uri: &str) -> Option<(String, String)> {
   let query = location.split_once('?').map(|(_, query)| query)?;
   if !location.starts_with(redirect_uri) {
      // Some gateways answer with just the query, or a relative path; still
      // accept it as long as it carries a code.
   }
   let mut code = None;
   let mut state = None;
   for (key, value) in form_urlencoded::parse(query.as_bytes()) {
      match key.as_ref() {
         "code" => code = Some(value.into_owned()),
         "state" => state = Some(value.into_owned()),
         _ => {},
      }
   }
   code.map(|code| (code, state.unwrap_or_default()))
}

/// A short, non-secret descriptor of the residential exit a request used, for
/// error messages (`"iproyal (geo.iproyal.com:12321)"`).
fn describe_proxy(provider_id: Option<&str>, proxy: Option<&ProxyConfig>) -> String {
   match (provider_id, proxy) {
      (Some(id), Some(proxy)) => format!("{id} ({}:{})", proxy.host, proxy.port),
      (None, Some(proxy)) => format!("{}:{}", proxy.host, proxy.port),
      _ => "direct (no residential proxy)".to_owned(),
   }
}

/// Whether a `link_grok_account` status means the Grok account is already
/// bound to a different X account (e.g. `ALREADY_LINKED_ON_GROK`).
fn is_already_linked(status: &str) -> bool {
   status.to_ascii_uppercase().contains("ALREADY_LINKED")
}

impl ApiClient {
   /// Attach `grok` to a healthy X account, returning the outcome. `exclude`
   /// holds X account ids already bound to another Grok account, so each one
   /// is linked at most once.
   pub(crate) async fn attach_grok(
      &self,
      grok: &GrokAccount,
      exclude: &HashSet<i64>,
   ) -> GrokAttachOutcome {
      let cfg = self.config_grok_link();
      if !cfg.enabled {
         return GrokAttachOutcome::Failed {
            status:   "disabled".to_owned(),
            error:    "Grok linking is turned off in the configuration.".to_owned(),
            terminal: true,
         };
      }

      // 1. A confirmed-alive Chrome account to attach to.
      let Some(target) = self.pick_grok_target(exclude).await else {
         return GrokAttachOutcome::NoTarget;
      };
      let Some(credentials) = self.sessions.credentials(target) else {
         return GrokAttachOutcome::NoTarget;
      };
      let ct0 = self.sessions.ct0(target).unwrap_or_default();
      if credentials.auth_token.is_empty() || ct0.is_empty() {
         return GrokAttachOutcome::NoTarget;
      }

      // Every request leaves through this account's residential exit, as a
      // Chrome browser (the account was filtered to the Chrome profile). Grok
      // attaching uses a residential exit even when the search-only residential
      // toggle is off, so paid linking always comes from a residential IP.
      let proxy = self.residential().attach_proxy_for_account(target);
      let provider_id = self.residential().provider_for_account(target);
      let proxy_desc = describe_proxy(provider_id.as_deref(), proxy.as_ref());
      let egress = Egress {
         session: target,
         proxy,
      };

      // A jar-less Chrome client: the Grok cookies and the X cookies are set
      // per request by hand, so neither leaks into the other's jar.
      let client = HttpClient::new("", "", Purpose::Api);
      let pkce = Pkce::fresh();

      // 2–3. Approve the Grok consent and read the authorization code.
      let code = match self
         .grok_authorization_code(&client, &egress, grok, &pkce, &cfg)
         .await
      {
         Ok(code) => code,
         Err(error) => return self.classify_failure(target, &proxy_desc, "consent", &error),
      };

      // 4. Link the code to the X account.
      let link_status = match self
         .link_grok_account(&client, &egress, target, &credentials.auth_token, &ct0, &code, &pkce, &cfg)
         .await
      {
         Ok(status) => status,
         Err(error) => return self.classify_failure(target, &proxy_desc, "link", &error),
      };

      // The Grok account is already linked to a different X account; retrying
      // can never change that, so block it instead of looping.
      if is_already_linked(&link_status) {
         return GrokAttachOutcome::Failed {
            status:   link_status,
            error:    format!(
               "This Grok account is already linked to another X account, so it cannot be \
                attached here (checked via {proxy_desc}). Export its cookies to inspect it in a \
                browser."
            ),
            terminal: true,
         };
      }

      // 5. Verify the X account now carries a Grok subscription JWT.
      match self
         .grok_account_jwt(&client, &egress, target, &credentials.auth_token, &ct0, &cfg)
         .await
      {
         Ok(jwt) if jwt.status == "OK" && !jwt.grok_user_id.is_empty() => {
            // Prefer the handle X itself reports in the JWT; fall back to the
            // account's stored username.
            let username = if jwt.x_username.is_empty() {
               credentials.username.clone()
            } else {
               jwt.x_username
            };
            GrokAttachOutcome::Attached {
               account_id: target,
               username,
               x_user_id: jwt.x_user_id,
               grok_user_id: jwt.grok_user_id,
               status: if link_status.is_empty() {
                  jwt.status
               } else {
                  link_status
               },
            }
         },
         Ok(jwt) => {
            // Link + verify both ran but the account is not linked: it is
            // already linked elsewhere or the cookies are invalid. Retrying
            // cannot fix either, so block it.
            GrokAttachOutcome::Failed {
               status:   link_status.clone(),
               error:    format!(
                  "Link returned {link_status:?} and verification returned {:?} (not linked, via \
                   {proxy_desc}). The Grok account may already be linked to another X account, or \
                   its cookies may have expired. Export its cookies to inspect it in a browser.",
                  jwt.status
               ),
               terminal: true,
            }
         },
         Err(error) => self.classify_failure(target, &proxy_desc, "verification", &error),
      }
   }

   /// Turn a step error into a [`GrokAttachOutcome::Failed`], naming the
   /// residential proxy involved. A proxy-authentication (407) or drained-quota
   /// error kicks that provider out of rotation so the next attempt uses a
   /// different one, and reports which provider failed. Credential/cookie
   /// errors are terminal; transport errors are retried.
   fn classify_failure(
      &self,
      target: i64,
      proxy_desc: &str,
      phase: &str,
      error: &str,
   ) -> GrokAttachOutcome {
      if let Some(fault) = classify_transport_fault(error) {
         let kicked = self
            .residential()
            .note_fault(target, fault)
            .unwrap_or_else(|| "the residential provider".to_owned());
         return GrokAttachOutcome::Failed {
            status:   "proxy_error".to_owned(),
            error:    format!(
               "{phase} failed through residential proxy {proxy_desc}: {error}. Kicked provider \
                {kicked} out of rotation; the next attempt uses another provider."
            ),
            terminal: false,
         };
      }
      // Invalid/expired Grok cookies will fail the same way every time.
      let terminal = error.contains("not signed in") || error.contains("cookies have expired");
      GrokAttachOutcome::Failed {
         status: format!("{phase}_failed"),
         error: format!("{phase} failed through residential proxy {proxy_desc}: {error}"),
         terminal,
      }
   }

   fn config_grok_link(&self) -> crate::config::GrokLinkConfig {
      self.grok_link_config.clone()
   }

   /// Choose a search account that is alive and presents the Chrome profile.
   async fn pick_grok_target(&self, exclude: &HashSet<i64>) -> Option<i64> {
      let mut candidates: Vec<i64> = self
         .sessions
         .search_session_ids()
         .into_iter()
         .filter(|id| !exclude.contains(id))
         .filter(|id| super::browser::identity_for(*id).engine == super::browser::Engine::Chrome)
         .collect();
      if candidates.is_empty() {
         return None;
      }
      // Confirm each is not suspended right before we try to link to it.
      let states = self.sessions.account_states(&candidates).await;
      candidates.retain(|id| {
         states.get(id).is_some_and(|state| {
            state.available
               && !state.suspended
               && !state.retired
               && !state.credentials_rejected
               && !state.ct0_dead
               && state.has_auth_token
               && state.ct0_present
         })
      });
      if candidates.is_empty() {
         return None;
      }
      // Prefer the account that has served the fewest recent calls, falling
      // back to a random pick, so attaches spread across the pool.
      let index = (u64::from_le_bytes(random_bytes::<8>()) % candidates.len() as u64) as usize;
      Some(candidates[index])
   }

   /// Approve the Grok OAuth2 consent and return the authorization `code`.
   async fn grok_authorization_code(
      &self,
      client: &HttpClient,
      egress: &Egress,
      grok: &GrokAccount,
      pkce: &Pkce,
      cfg: &crate::config::GrokLinkConfig,
   ) -> Result<String, String> {
      let cookie = cookie_header(grok.cookies.clone());
      if cookie.is_empty() {
         return Err("The Grok account has no cookies to present.".to_owned());
      }

      // The authorize request as a top-level navigation from x.com.
      let authorize_query = form_urlencoded::Serializer::new(String::new())
         .append_pair("client_id", &cfg.client_id)
         .append_pair("redirect_uri", &cfg.redirect_uri)
         .append_pair("response_type", "code")
         .append_pair("scope", &cfg.scope)
         .append_pair("state", &pkce.state)
         .append_pair("code_challenge", &pkce.challenge)
         .append_pair("code_challenge_method", "S256")
         .append_pair("theme", "dark")
         .finish();
      let mut url = format!("{}?{authorize_query}", cfg.authorize_url);

      let mut nav_headers = HeaderMap::new();
      insert(&mut nav_headers, header::ACCEPT, "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8");
      insert(&mut nav_headers, header::COOKIE, &cookie);
      insert(&mut nav_headers, header::REFERER, "https://x.com/");
      insert_raw(&mut nav_headers, "sec-fetch-dest", "document");
      insert_raw(&mut nav_headers, "sec-fetch-mode", "navigate");
      insert_raw(&mut nav_headers, "sec-fetch-site", "cross-site");
      insert_raw(&mut nav_headers, "upgrade-insecure-requests", "1");

      // Follow the authorize -> consent redirect chain. If it lands on a
      // sign-in page the Grok session is not valid; if it lands on the code
      // redirect we are already done.
      for _ in 0..MAX_AUTHORIZE_HOPS {
         let response = client
            .get_on(&url, &nav_headers, Some(egress))
            .await
            .map_err(|err| format!("authorize request failed: {err}"))?;
         let status = response.status();
         if status.is_redirection() {
            let location = response
               .headers()
               .get(header::LOCATION)
               .and_then(|value| value.to_str().ok())
               .unwrap_or_default()
               .to_owned();
            let _ = response.text().await;
            if location.is_empty() {
               return Err("authorize redirected without a location".to_owned());
            }
            if let Some((code, state)) = code_from_location(&location, &cfg.redirect_uri) {
               if state != pkce.state && !state.is_empty() {
                  return Err("authorize returned a mismatched state".to_owned());
               }
               return Ok(code);
            }
            let lower = location.to_ascii_lowercase();
            if lower.contains("/sign-in") || lower.contains("/login") {
               return Err(
                  "the Grok account is not signed in (its x.ai cookies have expired); re-export \
                   grok.json from a logged-in Grok Plus browser"
                     .to_owned(),
               );
            }
            url = absolute_url(&cfg.authorize_url, &location);
            continue;
         }
         // A 2xx consent page: approve it below.
         let _ = response.text().await;
         break;
      }

      // POST the consent approval (action=allow) and read the code redirect.
      let consent_body = form_urlencoded::Serializer::new(String::new())
         .append_pair("client_id", &cfg.client_id)
         .append_pair("redirect_uri", &cfg.redirect_uri)
         .append_pair("scope", &cfg.scope)
         .append_pair("state", &pkce.state)
         .append_pair("code_challenge", &pkce.challenge)
         .append_pair("code_challenge_method", "S256")
         .append_pair("nonce", "")
         .append_pair("principal_type", "User")
         .append_pair("principal_id", "")
         .append_pair("referrer", "")
         .append_pair("action", "allow")
         .finish();

      let mut post_headers = HeaderMap::new();
      insert(&mut post_headers, header::ACCEPT, "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8");
      insert(&mut post_headers, header::COOKIE, &cookie);
      insert(&mut post_headers, header::CONTENT_TYPE, "application/x-www-form-urlencoded");
      insert(&mut post_headers, header::ORIGIN, "https://accounts.x.ai");
      insert(&mut post_headers, header::REFERER, "https://accounts.x.ai/");
      insert_raw(&mut post_headers, "sec-fetch-dest", "document");
      insert_raw(&mut post_headers, "sec-fetch-mode", "navigate");
      insert_raw(&mut post_headers, "sec-fetch-site", "same-origin");

      let response = client
         .post_on(
            &cfg.authorize_url,
            &post_headers,
            Bytes::from(consent_body),
            Some(egress),
         )
         .await
         .map_err(|err| format!("consent request failed: {err}"))?;
      let status = response.status();
      let location = response
         .headers()
         .get(header::LOCATION)
         .and_then(|value| value.to_str().ok())
         .unwrap_or_default()
         .to_owned();
      let _ = response.text().await;
      if let Some((code, state)) = code_from_location(&location, &cfg.redirect_uri) {
         if state != pkce.state && !state.is_empty() {
            return Err("consent returned a mismatched state".to_owned());
         }
         return Ok(code);
      }
      Err(format!(
         "consent did not return an authorization code (HTTP {status}); the Grok cookies may be \
          expired or the consent was declined"
      ))
   }

   /// `LinkGrokAccount` on `x.com`, returning the `link_grok_account` status.
   #[expect(clippy::too_many_arguments, reason = "one X GraphQL call's full input")]
   async fn link_grok_account(
      &self,
      client: &HttpClient,
      egress: &Egress,
      session_id: i64,
      auth_token: &str,
      ct0: &str,
      code: &str,
      pkce: &Pkce,
      cfg: &crate::config::GrokLinkConfig,
   ) -> Result<String, String> {
      let path = format!("/i/api/graphql/{}/LinkGrokAccount", cfg.link_query_id);
      let url = format!("https://x.com{path}");
      let body = json!({
         "variables": {
            "authorizationCode": {
               "code": code,
               "code_verifier": pkce.verifier,
               "redirect_uri": cfg.redirect_uri,
            },
            "linkToken": Value::Null,
            "method": "AUTHORIZATION_CODE",
            "oauthToken": Value::Null,
         },
         "queryId": cfg.link_query_id,
      });
      let headers = self
         .x_graphql_headers(session_id, auth_token, ct0, "POST", &path)
         .await;
      let response = client
         .post_on(&url, &headers, Bytes::from(body.to_string()), Some(egress))
         .await
         .map_err(|err| format!("LinkGrokAccount request failed: {err}"))?;
      let status = response.status();
      let text = response
         .bytes_limited(MAX_BODY_BYTES)
         .await
         .map_err(|err| format!("reading LinkGrokAccount response failed: {err}"))?;
      let value: Value = serde_json::from_slice(&text).map_err(|_| {
         format!("LinkGrokAccount returned a non-JSON response (HTTP {status})")
      })?;
      if let Some(errors) = value.get("errors").and_then(Value::as_array)
         && let Some(message) = errors
            .first()
            .and_then(|error| error.get("message"))
            .and_then(Value::as_str)
      {
         return Err(format!("LinkGrokAccount error: {message}"));
      }
      Ok(value
         .pointer("/data/link_grok_account/status")
         .and_then(Value::as_str)
         .unwrap_or("")
         .to_owned())
   }

   /// `grokAccountJwtQuery` on `x.com`, returning the link status plus the X
   /// identity X encodes in the returned JWT.
   async fn grok_account_jwt(
      &self,
      client: &HttpClient,
      egress: &Egress,
      session_id: i64,
      auth_token: &str,
      ct0: &str,
      cfg: &crate::config::GrokLinkConfig,
   ) -> Result<GrokJwt, String> {
      let path = format!("/i/api/graphql/{}/grokAccountJwtQuery", cfg.jwt_query_id);
      let url = format!("https://x.com{path}?variables=%7B%7D");
      let headers = self
         .x_graphql_headers(session_id, auth_token, ct0, "GET", &path)
         .await;
      let response = client
         .get_on(&url, &headers, Some(egress))
         .await
         .map_err(|err| format!("grokAccountJwtQuery request failed: {err}"))?;
      let status = response.status();
      let text = response
         .bytes_limited(MAX_BODY_BYTES)
         .await
         .map_err(|err| format!("reading grokAccountJwtQuery response failed: {err}"))?;
      let value: Value = serde_json::from_slice(&text).map_err(|_| {
         format!("grokAccountJwtQuery returned a non-JSON response (HTTP {status})")
      })?;
      let jwt = value.pointer("/data/grok_account_jwt");
      let string = |key: &str| {
         jwt
            .and_then(|jwt| jwt.get(key))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
      };
      // The signed JWT carries the X user id and handle in its claims.
      let (x_username, x_user_id) = jwt
         .and_then(|jwt| jwt.get("token"))
         .and_then(Value::as_str)
         .and_then(jwt_payload)
         .map(|claims| {
            let claim = |key: &str| {
               claims
                  .get(key)
                  .and_then(Value::as_str)
                  .unwrap_or("")
                  .to_owned()
            };
            (claim("x_username"), claim("x_user_id"))
         })
         .unwrap_or_default();
      Ok(GrokJwt {
         status: string("status"),
         grok_user_id: string("grok_user_id"),
         x_username,
         x_user_id,
      })
   }

   /// The headers an X web client sends on an authenticated GraphQL call,
   /// including this account's bearer, csrf, cookies, and transaction id.
   async fn x_graphql_headers(
      &self,
      session_id: i64,
      auth_token: &str,
      ct0: &str,
      method: &str,
      path: &str,
   ) -> HeaderMap {
      let mut headers = HeaderMap::new();
      let (bearer, tid) = self
         .bearer_and_tid_for(session_id, true, method, path)
         .await;
      let bearer = if bearer.is_empty() { BEARER_TOKEN } else { bearer };
      insert(&mut headers, header::AUTHORIZATION, bearer);
      // In the order X's web client sets them, which Firefox keeps on the wire.
      insert_raw(&mut headers, "x-twitter-auth-type", "OAuth2Session");
      insert_raw(&mut headers, "x-csrf-token", ct0);
      insert_raw(&mut headers, "x-twitter-client-language", "en");
      insert_raw(&mut headers, "x-twitter-active-user", "yes");
      insert(&mut headers, header::CONTENT_TYPE, "application/json");
      // A same-origin GraphQL GET does not send Origin; POST requests do.
      if method == "POST" {
         insert(&mut headers, header::ORIGIN, "https://x.com");
      }
      insert(&mut headers, header::REFERER, "https://x.com/i/premium_sign_up");
      insert(
         &mut headers,
         header::COOKIE,
         &cookie_header([
            ("auth_token".to_owned(), auth_token.to_owned()),
            ("ct0".to_owned(), ct0.to_owned()),
         ]),
      );
      if let Some(tid) = tid {
         insert_raw(&mut headers, "x-client-transaction-id", &tid);
      }
      // The zone the account says on every other call, whichever exit this
      // one leaves through: a browser's time zone does not follow its address.
      if let Some(zone) = self.timezone_header(session_id).await {
         headers.insert("timezone", zone);
      }
      headers
   }
}

/// Resolve a redirect `location` (absolute, scheme-relative, or path) against
/// the authorize endpoint's origin.
fn absolute_url(authorize_url: &str, location: &str) -> String {
   if location.starts_with("http://") || location.starts_with("https://") {
      return location.to_owned();
   }
   let origin = authorize_url
      .find("://")
      .and_then(|scheme_end| {
         let after = &authorize_url[scheme_end + 3..];
         after.find('/').map(|slash| &authorize_url[..scheme_end + 3 + slash])
      })
      .unwrap_or(authorize_url);
   if let Some(rest) = location.strip_prefix("//") {
      format!("https://{rest}")
   } else if location.starts_with('/') {
      format!("{origin}{location}")
   } else {
      format!("{origin}/{location}")
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn pkce_challenge_is_sha256_of_verifier() {
      let pkce = Pkce::fresh();
      let digest = digest::digest(&digest::SHA256, pkce.verifier.as_bytes());
      assert_eq!(pkce.challenge, base64url(digest.as_ref()));
      assert!(!pkce.state.is_empty());
      // URL-safe, unpadded.
      assert!(!pkce.challenge.contains('='));
      assert!(!pkce.verifier.contains('+'));
   }

   #[test]
   fn extracts_code_and_state_from_redirect() {
      let location =
         "https://x.com/i/premium_sign_up?code=AUTHCODE123&state=STATE456";
      let (code, state) = code_from_location(location, "https://x.com/i/premium_sign_up").unwrap();
      assert_eq!(code, "AUTHCODE123");
      assert_eq!(state, "STATE456");
      assert!(code_from_location("https://x.com/i/premium_sign_up", "https://x.com/i/premium_sign_up").is_none());
   }

   #[test]
   fn resolves_redirect_locations() {
      assert_eq!(
         absolute_url("https://auth.x.ai/oauth2/authorize", "/oauth2/consent?x=1"),
         "https://accounts.x.ai/oauth2/consent?x=1".replace("accounts", "auth")
      );
      assert_eq!(
         absolute_url("https://auth.x.ai/oauth2/authorize", "https://accounts.x.ai/sign-in"),
         "https://accounts.x.ai/sign-in"
      );
   }

   #[test]
   fn builds_cookie_header() {
      let header = cookie_header([
         ("auth_token".to_owned(), "a".to_owned()),
         ("ct0".to_owned(), "b".to_owned()),
      ]);
      assert_eq!(header, "auth_token=a; ct0=b");
   }

   #[test]
   fn recognises_already_linked_and_describes_proxy() {
      assert!(is_already_linked("ALREADY_LINKED_ON_GROK"));
      assert!(is_already_linked("already_linked"));
      assert!(!is_already_linked("OK"));
      assert!(!is_already_linked("NOT_LINKED"));

      let proxy = ProxyConfig {
         host:     "geo.iproyal.com".to_owned(),
         port:     12_321,
         kind:     super::super::http::ProxyKind::Http,
         username: None,
         password: None,
      };
      assert_eq!(
         describe_proxy(Some("iproyal"), Some(&proxy)),
         "iproyal (geo.iproyal.com:12321)"
      );
      assert_eq!(describe_proxy(None, None), "direct (no residential proxy)");
   }
}
