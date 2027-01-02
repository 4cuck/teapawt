//! Ask X whether a stored verdict is still true.
//!
//! The pool learns a suspension once and never asks again: repeating a probe
//! across thousands of accounts is what starved the search pool before. That
//! makes the verdict cheap but unfalsifiable, and an operator has no way to
//! tell a genuinely suspended account from one that was benched by a wrong
//! reading of a response.
//!
//! This is the manual escape hatch. One account, one call, on demand. It is
//! never scheduled: nothing here runs unless an administrator asks for it.

use std::collections::BTreeMap;

use axum::http::header;
use bytes::Bytes;
use serde::Deserialize;

use super::{
   ApiClient,
   android,
   endpoints,
};
use crate::{
   accounts::SellingCandidate,
   error::{
      Error,
      Result,
   },
   types::{
      SessionCredentials,
      SessionKind,
   },
};

/// Form body for the settings write used as the probe. Same payload the filter
/// batch uses; it only toggles display_sensitive_media so it is idempotent.
const PROBE_SETTINGS_BODY: &str = concat!(
   "include_mention_filter=true&include_nsfw_user_flag=true&include_nsfw_admin_flag=true",
   "&include_ranked_timeline=true&include_alt_text_compose=true",
   "&include_ext_dm_av_call_settings=true&display_sensitive_media=true",
);

/// Which live test an operator asked to run on one account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ProbeMode {
   /// Default health probe: POST `account/settings`, with a GraphQL read
   /// fallback when X gates settings with code 64 or 63.
   #[default]
   Health,
   /// Direct `SearchTimeline` probe: executes an authenticated search query so
   /// unverified or fixed search accounts can be verified immediately.
   Search,
}

/// What X said about one account, asked once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeVerdict {
   /// X accepted the settings write or authenticated read. The account is live.
   Alive,
   /// X refused the settings write with code 64 or 63. That is all this
   /// answer shows: X gates the settings endpoint apart from reading, and
   /// accounts refused here have answered search and profile calls with 200.
   /// It is not proof of a suspension, and it clears nothing either.
   SettingsRefused,
   /// X rejected the `ct0` CSRF token (HTTP 403 code 353).
   CsrfRejected,
   /// The credentials were refused outright (401, 403 code 326, code 89). The
   /// account cannot act, but this says nothing about a suspension.
   CredentialsRejected,
   /// `SearchTimeline` returned HTTP 200 with zero tweets (possible search
   /// ban, age gate, or filter).
   SearchEmpty,
}

impl ProbeVerdict {
   /// The word the admin page shows and its script switches on. Keep these
   /// in step with `public/js/admin-stats.js`.
   pub const fn label(self) -> &'static str {
      match self {
         Self::Alive => "alive",
         Self::SettingsRefused => "settings refused",
         Self::CsrfRejected => "stale ct0",
         Self::CredentialsRejected => "credentials rejected",
         Self::SearchEmpty => "search empty",
      }
   }
}

/// Detailed outcome of a single manual operator probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
   pub verdict:         ProbeVerdict,
   pub detail:          Option<String>,
   /// True when this probe received non-empty `SearchTimeline` results.
   pub verified_search: bool,
   /// Replacement `ct0` returned in `Set-Cookie`, if X issued one.
   pub fresh_ct0:       Option<String>,
}

/// Outcome of the pre-sale credential check run on a `selling` candidate right
/// before delivering it to a buyer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreSaleCheckVerdict {
   /// Account credentials accepted by X; carries any cookies observed in
   /// `Set-Cookie` responses (`auth_token`, `ct0`, etc.).
   Valid {
      fresh_cookies: BTreeMap<String, String>,
   },
   /// Credentials are valid, but X flagged the account suspended (`code 64` /
   /// `suspended: true`). Returned when checking active `selling` stock so it
   /// can be moved into `selling-suspended` instead of wasted.
   Suspended {
      reason: String,
   },
   /// Account credentials rejected or locked (`401`, `89`, `32`, `326`).
   Invalid {
      reason: String,
   },
   /// Proxy/network/429/5xx transient error — keep stock untouched and retry later.
   Transient {
      reason: String,
   },
}

#[expect(
   clippy::multiple_inherent_impl,
   reason = "the probe is split from GraphQL endpoint methods"
)]
impl ApiClient {
   /// Ask X whether a session can execute an authenticated `SearchTimeline`
   /// read with non-empty results.
   pub(super) async fn probe_search_capable(&self, session_id: i64) -> Result<bool> {
      let session = self.sessions.probe_lease(session_id).await?;
      let (words, tab) = self.check_search(session_id);
      let endpoint = self.search_probe_endpoint_for(session.signup.is_some());
      self
         .graphql_request_inner::<super::schema::SearchTimelineData>(
            &session,
            endpoint,
            &endpoints::search_vars(words, None, tab),
            endpoints::SEARCH_FEATURES,
            None,
         )
         .await
         .map(|(_, body)| !super::client::search_answer_is_empty(&body.text()))
   }

   /// Ask X about one account using the requested [`ProbeMode`].
   pub async fn probe_account_with_mode(
      &self,
      session_id: i64,
      mode: ProbeMode,
   ) -> Result<ProbeReport> {
      // The health probe asks as the web client, with cookies an account
      // created as the Android app does not have. Its search says as much.
      let from_app = self
         .sessions
         .credentials(session_id)
         .is_some_and(|credentials| credentials.signup.is_some());
      match mode {
         ProbeMode::Health if !from_app => self.probe_health(session_id).await,
         ProbeMode::Health => self.probe_search(session_id).await,
         ProbeMode::Search => self.probe_search(session_id).await,
      }
   }

   /// Record that an operator probe verified `SearchTimeline` for a search-pool
   /// account so it immediately counts as verified instead of unverified.
   pub(crate) async fn record_probe_search_verified(&self, session_id: i64) {
      self
         .sessions
         .mark_verified(session_id, endpoints::GRAPH_SEARCH_TIMELINE)
         .await;
      self.sessions.record_tweet_search_ok(session_id, true);
   }

   /// Ask X about one account with a settings write, falling back to a single
   /// authenticated GraphQL read when `account/settings` returns 64 or 63.
   ///
   /// A successful POST to `account/settings` proves the account can act:
   /// a suspended account cannot write settings. When X gates the settings
   /// endpoint with 64 or 63 while the account can still search or read
   /// profiles, one GraphQL read over the account's sticky exit verifies
   /// whether it is actually live without loading `x.com` HTML.
   async fn probe_health(&self, session_id: i64) -> Result<ProbeReport> {
      // Drop the settings lease before any follow-up GraphQL probe acquires
      // another permit on the same slot.
      let (status, fresh_ct0, body) = {
         let session = self.sessions.probe_lease(session_id).await?;
         let path = "/1.1/account/settings.json";
         let mut headers = self
            .settings_headers(&session, "POST", path, "application/x-www-form-urlencoded")
            .await?;
         headers.insert(
            header::REFERER,
            header::HeaderValue::from_static("https://x.com/settings/content_you_see"),
         );
         let (egress, using_residential) = self.egress_for_with_kind(&session);
         let deadline = using_residential.then_some(std::time::Duration::from_secs(8));
         let response = self
            .client
            .post_once_on_with_deadline(
               endpoints::ACCOUNT_SETTINGS_URL,
               &headers,
               Bytes::from_static(PROBE_SETTINGS_BODY.as_bytes()),
               Some(&egress),
               deadline,
            )
            .await?;
         let status = response.status();
         let fresh_ct0 = response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .find_map(super::client::ct0_cookie);
         let body = response.text().await.unwrap_or_default();
         (status, fresh_ct0, body)
      };

      if status.is_success() {
         #[derive(Deserialize)]
         struct Settings {
            display_sensitive_media: bool,
         }
         return match serde_json::from_str::<Settings>(&body) {
            Ok(settings) => {
               let _ = settings.display_sensitive_media;
               Ok(ProbeReport {
                  verdict: ProbeVerdict::Alive,
                  detail: Some("account/settings accepted (HTTP 200)".to_owned()),
                  verified_search: false,
                  fresh_ct0,
               })
            },
            // A 200 without a parseable settings body is not a confirmed answer.
            Err(_) => Err(Error::TransientUpstream),
         };
      }

      match super::twitter_error_code(&body) {
         Some(64 | 63) => self.probe_read_after_settings_refusal(session_id).await,
         Some(353) => {
            Ok(ProbeReport {
               verdict: ProbeVerdict::CsrfRejected,
               detail: Some(format!(
                  "HTTP {status} code 353 — CSRF token (ct0) rejected by X"
               )),
               verified_search: false,
               fresh_ct0,
            })
         },
         Some(326) => {
            Ok(ProbeReport {
               verdict: ProbeVerdict::CredentialsRejected,
               detail: Some(format!(
                  "HTTP {status} code 326 — account locked or requires verification"
               )),
               verified_search: false,
               fresh_ct0,
            })
         },
         Some(89) => {
            Ok(ProbeReport {
               verdict: ProbeVerdict::CredentialsRejected,
               detail: Some(format!("HTTP {status} code 89 — invalid or expired token")),
               verified_search: false,
               fresh_ct0,
            })
         },
         _ if status.as_u16() == 401 => {
            Ok(ProbeReport {
               verdict: ProbeVerdict::CredentialsRejected,
               detail: Some(format!(
                  "HTTP {status} — unauthorized (auth_token rejected)"
               )),
               verified_search: false,
               fresh_ct0,
            })
         },
         _ => Err(Error::TwitterApi(format!("Status {status}: {body}"))),
      }
   }

   async fn probe_search(&self, session_id: i64) -> Result<ProbeReport> {
      let ct0_before = self.sessions.ct0(session_id);
      match self.probe_search_capable(session_id).await {
         Ok(true) => {
            Ok(ProbeReport {
               verdict:         ProbeVerdict::Alive,
               detail:          Some("SearchTimeline returned posts (HTTP 200)".to_owned()),
               verified_search: true,
               fresh_ct0:       None,
            })
         },
         Ok(false) => {
            Ok(ProbeReport {
               verdict:         ProbeVerdict::SearchEmpty,
               detail:          Some(
                  "SearchTimeline returned HTTP 200 with 0 results (possible search filter, age \
                   gate, or search ban)"
                     .to_owned(),
               ),
               verified_search: false,
               fresh_ct0:       None,
            })
         },
         Err(Error::AccountRefused) => {
            Ok(ProbeReport {
               verdict:         ProbeVerdict::SettingsRefused,
               detail:          Some(
                  "SearchTimeline refused by suspended-users gate (LatestTabSrpDenySuspendedUsers)"
                     .to_owned(),
               ),
               verified_search: false,
               fresh_ct0:       None,
            })
         },
         Err(Error::SessionRejected(msg)) => {
            Ok(ProbeReport {
               verdict:         ProbeVerdict::CredentialsRejected,
               detail:          Some(msg),
               verified_search: false,
               fresh_ct0:       None,
            })
         },
         Err(Error::TransientUpstream) => {
            let ct0_after = self.sessions.ct0(session_id);
            let ct0_dead = self
               .sessions
               .account_state(session_id)
               .await
               .is_some_and(|st| st.ct0_dead);
            if ct0_dead {
               Ok(ProbeReport {
                  verdict:         ProbeVerdict::CsrfRejected,
                  detail:          Some(
                     "SearchTimeline rejected the CSRF token (HTTP 403 code 353)".to_owned(),
                  ),
                  verified_search: false,
                  fresh_ct0:       None,
               })
            } else if ct0_after != ct0_before && ct0_after.is_some() {
               Ok(ProbeReport {
                  verdict:         ProbeVerdict::CsrfRejected,
                  detail:          Some(
                     "SearchTimeline returned code 353 and X issued a replacement ct0 (saved; run \
                      probe again to verify)"
                        .to_owned(),
                  ),
                  verified_search: false,
                  fresh_ct0:       None,
               })
            } else {
               Err(Error::TransientUpstream)
            }
         },
         Err(err) => Err(err),
      }
   }

   async fn probe_read_after_settings_refusal(&self, session_id: i64) -> Result<ProbeReport> {
      let wants_search = self
         .sessions
         .account_state(session_id)
         .await
         .is_some_and(|st| {
            matches!(st.home_pool, "search" | "search-pass") || st.demoted_from_search
         });

      if wants_search {
         return match self.probe_search_capable(session_id).await {
            Ok(true) => {
               Ok(ProbeReport {
                  verdict:         ProbeVerdict::Alive,
                  detail:          Some(
                     "account/settings refused (code 64/63), but SearchTimeline returned posts"
                        .to_owned(),
                  ),
                  verified_search: true,
                  fresh_ct0:       None,
               })
            },
            Err(Error::AccountRefused) => {
               Ok(ProbeReport {
                  verdict:         ProbeVerdict::SettingsRefused,
                  detail:          Some(
                     "account/settings refused (code 64/63) and SearchTimeline refused by \
                      suspended-users gate (LatestTabSrpDenySuspendedUsers)"
                        .to_owned(),
                  ),
                  verified_search: false,
                  fresh_ct0:       None,
               })
            },
            Err(Error::SessionRejected(msg)) => {
               Ok(ProbeReport {
                  verdict:         ProbeVerdict::CredentialsRejected,
                  detail:          Some(msg),
                  verified_search: false,
                  fresh_ct0:       None,
               })
            },
            Ok(false) => {
               Ok(ProbeReport {
                  verdict:         ProbeVerdict::SettingsRefused,
                  detail:          Some(
                     "account/settings refused (code 64/63) and SearchTimeline returned 0 results"
                        .to_owned(),
                  ),
                  verified_search: false,
                  fresh_ct0:       None,
               })
            },
            Err(err) => {
               Ok(ProbeReport {
                  verdict:         ProbeVerdict::SettingsRefused,
                  detail:          Some(format!(
                     "account/settings refused (code 64/63); SearchTimeline fallback failed: {err}"
                  )),
                  verified_search: false,
                  fresh_ct0:       None,
               })
            },
         };
      }

      let read_session = self.sessions.probe_lease(session_id).await?;
      // Sent the way visitors' calls of this query are, and counted against
      // that window.
      let key = self.query_key(endpoints::GRAPH_USER);
      match self
         .graphql_request_inner::<serde_json::Value>(
            &read_session,
            &key,
            &endpoints::user_by_screen_name_vars("x"),
            endpoints::GQL_FEATURES,
            Some(endpoints::USER_FIELD_TOGGLES),
         )
         .await
      {
         Ok((val, _)) if has_user_result(&val) => {
            Ok(ProbeReport {
               verdict:         ProbeVerdict::Alive,
               detail:          Some(
                  "account/settings refused (code 64/63), but UserByScreenName succeeded"
                     .to_owned(),
               ),
               verified_search: false,
               fresh_ct0:       None,
            })
         },
         Err(Error::SessionRejected(msg)) => {
            Ok(ProbeReport {
               verdict:         ProbeVerdict::CredentialsRejected,
               detail:          Some(msg),
               verified_search: false,
               fresh_ct0:       None,
            })
         },
         Ok(_) | Err(_) => {
            Ok(ProbeReport {
               verdict:         ProbeVerdict::SettingsRefused,
               detail:          Some(
                  "account/settings refused (code 64/63) and UserByScreenName fallback returned \
                   no user"
                     .to_owned(),
               ),
               verified_search: false,
               fresh_ct0:       None,
            })
         },
      }
   }

   /// Verify a `selling` (or `selling-suspended` when `allow_suspended = true`)
   /// account's credentials live against X immediately before sale, without ever
   /// adding the account to `SessionPool` operational rotation. Captures any
   /// `Set-Cookie` cookies (`auth_token`, `ct0`, etc.) returned during the check.
   pub async fn check_selling_account(
      &self,
      candidate: &SellingCandidate,
      allow_suspended: bool,
   ) -> PreSaleCheckVerdict {
      let id = candidate.session.id;
      let credentials = SessionCredentials {
         id,
         username: candidate.session.username.clone(),
         kind: candidate.session.kind,
         oauth_token: candidate.session.oauth_token.clone(),
         oauth_secret: candidate.session.oauth_secret.clone(),
         auth_token: candidate.session.auth_token.clone(),
         ct0: candidate.session.ct0.clone(),
         signup: candidate.session.signup.clone(),
      };

      let use_residential = self.residential.enabled();
      if use_residential {
         let hint = credentials
            .signup
            .as_deref()
            .and_then(crate::types::Signup::proxy_hint);
         self.residential.ensure_assignments_with_hints([(id, hint)]);
      }

      let verdict = self
         .check_selling_with_retries(candidate, &credentials, use_residential, allow_suspended)
         .await;

      if use_residential {
         self.residential.release_accounts([id]);
      }

      verdict
   }

   async fn check_selling_with_retries(
      &self,
      candidate: &SellingCandidate,
      credentials: &SessionCredentials,
      use_residential: bool,
      allow_suspended: bool,
   ) -> PreSaleCheckVerdict {
      let mut last_transient = String::from("transient check error");
      for attempt in 0..3_usize {
         let egress = if attempt == 0 && use_residential {
            match self.residential.proxy_for_account(credentials.id) {
               Some(proxy) => {
                  super::http::Egress {
                     session: credentials.id,
                     proxy:   Some(proxy),
                  }
               },
               None => self.egress_for_id(credentials.id),
            }
         } else {
            self.egress_for_id(credentials.id.wrapping_add(attempt as i64))
         };

         let res = match credentials.kind {
            SessionKind::OAuth => {
               self.check_selling_oauth(candidate, credentials, &egress, allow_suspended)
                  .await
            },
            SessionKind::Cookie => {
               self.check_selling_cookie(candidate, credentials, &egress, allow_suspended)
                  .await
            },
         };
         match res {
            PreSaleCheckVerdict::Transient { reason } => {
               last_transient = reason;
            },
            other => return other,
         }
      }
      PreSaleCheckVerdict::Transient {
         reason: last_transient,
      }
   }

   async fn check_selling_oauth(
      &self,
      candidate: &SellingCandidate,
      credentials: &SessionCredentials,
      egress: &super::http::Egress,
      allow_suspended: bool,
   ) -> PreSaleCheckVerdict {
      if credentials.oauth_token.is_empty() || credentials.oauth_secret.is_empty() {
         return PreSaleCheckVerdict::Invalid {
            reason: "missing oauth_token or oauth_secret".to_owned(),
         };
      }
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let device = self.phone_of(credentials);
      let guest = credentials
         .signup
         .as_deref()
         .map(|s| s.guest_token.as_str())
         .filter(|g| !g.is_empty());
      let held_att = candidate
         .attestation
         .as_ref()
         .filter(|a| a.expires_at > now + 60 && !a.token.is_empty());
      let attest_tok = held_att.map(|a| a.token.as_str());
      let forged_key = held_att.and_then(|att| {
         let client_uuid = credentials
            .signup
            .as_deref()
            .map(|s| s.device.client_uuid.as_str())
            .filter(|s| !s.is_empty())?;
         let account = credentials.oauth_token.split('-').next()?;
         let key_id = super::attestation::Forged::key_id(client_uuid, account);
         super::attestation::Forged::hold(&att.private_key, key_id)
      });

      let cookie_str = candidate.vault.cookies_header();
      let mut fresh_cookies = BTreeMap::new();

      // Step 1: verify_credentials.json signed with Android OAuth 1.0a.
      let verify_url = format!(
         "{}?include_entities=false&skip_status=true",
         endpoints::VERIFY_CREDENTIALS_URL
      );
      let mut headers = match super::client::app_headers(
         credentials,
         android::Form::Rest,
         false,
         guest,
         device.as_ref(),
         attest_tok,
      ) {
         Ok(h) => h,
         Err(err) => {
            return PreSaleCheckVerdict::Invalid {
               reason: format!("invalid device/header metadata: {err}"),
            };
         },
      };
      let auth_val = android::sign(
         "GET",
         &verify_url,
         "",
         &credentials.oauth_token,
         &credentials.oauth_secret,
      );
      let Ok(auth_hdr) = auth_val.parse() else {
         return PreSaleCheckVerdict::Invalid {
            reason: "invalid OAuth authorization header".to_owned(),
         };
      };
      headers.insert(header::AUTHORIZATION, auth_hdr);
      android::finish_headers(&mut headers, android::Form::Rest);
      if !cookie_str.is_empty()
         && let Ok(val) = header::HeaderValue::from_str(&cookie_str)
      {
         headers.insert(header::COOKIE, val);
      }

      let deadline = Some(std::time::Duration::from_secs(10));
      let resp = match self
         .app
         .get_once_on_with_deadline(&verify_url, &headers, Some(egress), deadline)
         .await
      {
         Ok(r) => r,
         Err(err) => {
            return PreSaleCheckVerdict::Transient {
               reason: format!("verify_credentials transport error: {err}"),
            };
         },
      };
      let status = resp.status();
      absorb_set_cookies(resp.headers(), &mut fresh_cookies);
      let body = resp.text().await.unwrap_or_default();
      match classify_presale_response(status, &body, true, allow_suspended) {
         Some(verdict) => return verdict,
         None => {},
      }

      if allow_suspended {
         return PreSaleCheckVerdict::Valid { fresh_cookies };
      }

      // Step 2: POST account/settings.json (idempotent allow_ads_personalization=false)
      // to confirm account is unlocked & not suspended (code 64).
      const SETTINGS_POST_BODY: &str = "allow_ads_personalization=false";
      let settings_url = android::SETTINGS_URL;
      if let Ok(mut sh) = super::client::app_headers(
         credentials,
         android::Form::Rest,
         false,
         guest,
         device.as_ref(),
         attest_tok,
      ) {
         let s_auth = android::sign(
            "POST",
            settings_url,
            SETTINGS_POST_BODY,
            &credentials.oauth_token,
            &credentials.oauth_secret,
         );
         if let Ok(hdr) = s_auth.parse() {
            sh.insert(header::AUTHORIZATION, hdr);
            sh.insert(
               header::CONTENT_TYPE,
               header::HeaderValue::from_static("application/x-www-form-urlencoded"),
            );
            android::finish_headers(&mut sh, android::Form::Rest);
            if let Some(ref key) = forged_key
               && let Ok(sig) = key.signature_of(SETTINGS_POST_BODY.as_bytes()).parse()
            {
               sh = android::attested(&sh, sig);
            }
            if !cookie_str.is_empty()
               && let Ok(val) = header::HeaderValue::from_str(&cookie_str)
            {
               sh.insert(header::COOKIE, val);
            }
            if let Ok(s_resp) = self
               .app
               .post_once_on_with_deadline(
                  settings_url,
                  &sh,
                  Bytes::from_static(SETTINGS_POST_BODY.as_bytes()),
                  Some(egress),
                  deadline,
               )
               .await
            {
               let s_status = s_resp.status();
               absorb_set_cookies(s_resp.headers(), &mut fresh_cookies);
               let s_body = s_resp.text().await.unwrap_or_default();
               // Ignore invalid attestation rejection on stale 30d+ tokens so
               // step 1's valid verify_credentials still stands unless X says suspended/locked.
               if !(s_status.as_u16() == 403 && s_body.contains("invalid attestation")) {
                  if let Some(verdict) =
                     classify_presale_response(s_status, &s_body, false, allow_suspended)
                  {
                     return verdict;
                  }
               }
            }
         }
      }

      PreSaleCheckVerdict::Valid { fresh_cookies }
   }

   async fn check_selling_cookie(
      &self,
      candidate: &SellingCandidate,
      credentials: &SessionCredentials,
      egress: &super::http::Egress,
      allow_suspended: bool,
   ) -> PreSaleCheckVerdict {
      if credentials.auth_token.is_empty() {
         return PreSaleCheckVerdict::Invalid {
            reason: "missing auth_token".to_owned(),
         };
      }
      let mut fresh_cookies = BTreeMap::new();
      let mut ct0 = candidate.vault.ct0.clone();
      let verify_url = format!(
         "{}?include_entities=false&skip_status=true",
         endpoints::VERIFY_CREDENTIALS_URL
      );
      let deadline = Some(std::time::Duration::from_secs(10));

      for csrf_try in 0..2_u8 {
         let mut headers = header::HeaderMap::new();
         headers.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_static(endpoints::BEARER_TOKEN_NO_TID),
         );
         headers.insert(
            "x-twitter-auth-type",
            header::HeaderValue::from_static("OAuth2Session"),
         );
         headers.insert(
            "x-twitter-active-user",
            header::HeaderValue::from_static("yes"),
         );
         headers.insert(
            "x-twitter-client-language",
            header::HeaderValue::from_static("en"),
         );
         if super::client::install_csrf(&mut headers, &credentials.auth_token, &ct0).is_err() {
            return PreSaleCheckVerdict::Invalid {
               reason: "invalid cookie characters".to_owned(),
            };
         }
         let resp = match self
            .client
            .get_once_on_with_deadline(&verify_url, &headers, Some(egress), deadline)
            .await
         {
            Ok(r) => r,
            Err(err) => {
               return PreSaleCheckVerdict::Transient {
                  reason: format!("cookie verify transport error: {err}"),
               };
            },
         };
         let status = resp.status();
         absorb_set_cookies(resp.headers(), &mut fresh_cookies);
         let body = resp.text().await.unwrap_or_default();
         if csrf_try == 0
            && status.as_u16() == 403
            && super::twitter_error_code(&body) == Some(353)
            && let Some(new_ct0) = fresh_cookies.get("ct0").cloned()
         {
            ct0 = new_ct0;
            continue;
         }
         if let Some(verdict) = classify_presale_response(status, &body, true, allow_suspended) {
            return verdict;
         }
         break;
      }

      if allow_suspended {
         return PreSaleCheckVerdict::Valid { fresh_cookies };
      }

      // Confirm via POST account/settings.json that account is not suspended/locked.
      let mut headers = header::HeaderMap::new();
      headers.insert(
         header::AUTHORIZATION,
         header::HeaderValue::from_static(endpoints::BEARER_TOKEN_NO_TID),
      );
      headers.insert(
         "x-twitter-auth-type",
         header::HeaderValue::from_static("OAuth2Session"),
      );
      headers.insert(
         "x-twitter-active-user",
         header::HeaderValue::from_static("yes"),
      );
      headers.insert(
         header::CONTENT_TYPE,
         header::HeaderValue::from_static("application/x-www-form-urlencoded"),
      );
      headers.insert(
         header::REFERER,
         header::HeaderValue::from_static("https://x.com/settings/content_you_see"),
      );
      if super::client::install_csrf(&mut headers, &credentials.auth_token, &ct0).is_err() {
         return PreSaleCheckVerdict::Invalid {
            reason: "invalid cookie characters".to_owned(),
         };
      }
      if let Ok(resp) = self
         .client
         .post_once_on_with_deadline(
            endpoints::ACCOUNT_SETTINGS_URL,
            &headers,
            Bytes::from_static(PROBE_SETTINGS_BODY.as_bytes()),
            Some(egress),
            deadline,
         )
         .await
      {
         let status = resp.status();
         absorb_set_cookies(resp.headers(), &mut fresh_cookies);
         let body = resp.text().await.unwrap_or_default();
         if let Some(verdict) = classify_presale_response(status, &body, false, allow_suspended) {
            return verdict;
         }
      }

      PreSaleCheckVerdict::Valid { fresh_cookies }
   }
}

fn absorb_set_cookies(headers: &header::HeaderMap, out: &mut BTreeMap<String, String>) {
   for value in headers.get_all(header::SET_COOKIE) {
      let Ok(raw) = value.to_str() else {
         continue;
      };
      let lower = raw.to_ascii_lowercase();
      if lower.contains("max-age=0") || lower.contains("1970") {
         continue;
      }
      let Some(nv) = raw.split(';').next() else {
         continue;
      };
      let Some((name, val)) = nv.split_once('=') else {
         continue;
      };
      let name = name.trim();
      let val = val
         .trim()
         .strip_prefix('"')
         .and_then(|s| s.strip_suffix('"'))
         .unwrap_or(val.trim());
      if !name.is_empty() && !val.is_empty() && !val.eq_ignore_ascii_case("deleted") {
         out.insert(name.to_owned(), val.to_owned());
      }
   }
}

fn classify_presale_response(
   status: axum::http::StatusCode,
   body: &str,
   expect_verify_payload: bool,
   allow_suspended: bool,
) -> Option<PreSaleCheckVerdict> {
   let code = super::twitter_error_code(body);
   if status.is_success() {
      let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
         return Some(PreSaleCheckVerdict::Transient {
            reason: "unparseable 200 JSON from X".to_owned(),
         });
      };
      if let Some(c) = code {
         if matches!(c, 37 | 64) {
            if !allow_suspended {
               return Some(PreSaleCheckVerdict::Suspended {
                  reason: format!("X flagged account suspended (error code {c})"),
               });
            }
         } else if matches!(c, 32 | 89 | 215 | 326) {
            return Some(PreSaleCheckVerdict::Invalid {
               reason: format!("X rejected account with error code {c}"),
            });
         }
      }
      if val.get("suspended").and_then(serde_json::Value::as_bool) == Some(true) && !allow_suspended {
         return Some(PreSaleCheckVerdict::Suspended {
            reason: "account is suspended".to_owned(),
         });
      }
      if expect_verify_payload
         && val
            .get("id_str")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
         && val
            .get("screen_name")
            .and_then(serde_json::Value::as_str)
            .is_none_or(str::is_empty)
      {
         return Some(PreSaleCheckVerdict::Transient {
            reason: "verify_credentials missing user fields".to_owned(),
         });
      }
      return None;
   }

   if super::client::cloudflare_ip_ban(status, body) || status.as_u16() == 429 || status.is_server_error() {
      return Some(PreSaleCheckVerdict::Transient {
         reason: format!("upstream/proxy HTTP {status}"),
      });
   }
   if matches!(code, Some(37 | 64)) {
      if allow_suspended {
         return None;
      }
      return Some(PreSaleCheckVerdict::Suspended {
         reason: format!("HTTP {status} code {code:?} (suspended)"),
      });
   }
   if status.as_u16() == 401 || matches!(code, Some(32 | 89 | 215 | 326)) {
      return Some(PreSaleCheckVerdict::Invalid {
         reason: format!("HTTP {status} code {code:?}"),
      });
   }
   if status.as_u16() == 403 && code == Some(353) {
      return Some(PreSaleCheckVerdict::Transient {
         reason: "CSRF token (ct0) challenge 353".to_owned(),
      });
   }
   Some(PreSaleCheckVerdict::Transient {
      reason: format!("unexpected HTTP {status}"),
   })
}

fn has_user_result(data: &serde_json::Value) -> bool {
   [
      "/user/result",
      "/user_result/result",
      "/user_results/result",
      "/data/user/result",
   ]
   .into_iter()
   .find_map(|path| data.pointer(path))
   .and_then(serde_json::Value::as_object)
   .is_some_and(|obj| !obj.is_empty())
}

#[cfg(test)]
mod tests {
   use std::collections::BTreeMap;

   use axum::http::{
      HeaderMap,
      HeaderValue,
      StatusCode,
      header,
   };
   use serde_json::json;

   use super::{
      PreSaleCheckVerdict,
      absorb_set_cookies,
      classify_presale_response,
      has_user_result,
   };

   #[test]
   fn detects_user_result_in_unwrapped_or_envelope_json() {
      assert!(has_user_result(&json!({
         "user": { "result": { "__typename": "User", "rest_id": "783214" } }
      })));
      assert!(has_user_result(&json!({
         "data": { "user": { "result": { "__typename": "User", "rest_id": "783214" } } }
      })));
      assert!(!has_user_result(&json!({ "user": { "result": null } })));
      assert!(!has_user_result(&json!({ "user": {} })));
   }

   #[test]
   fn absorbs_valid_set_cookies_and_ignores_expired() {
      let mut h = HeaderMap::new();
      h.append(
         header::SET_COOKIE,
         HeaderValue::from_static(r#"personalization_id="v1_abc"; Max-Age=63072000; Path=/"#),
      );
      h.append(
         header::SET_COOKIE,
         HeaderValue::from_static("auth_token=deadbeef0123; Path=/; HttpOnly"),
      );
      h.append(
         header::SET_COOKIE,
         HeaderValue::from_static("ct0=old; Max-Age=0; Path=/"),
      );
      let mut jar = BTreeMap::new();
      absorb_set_cookies(&h, &mut jar);
      assert_eq!(jar.get("personalization_id").map(String::as_str), Some("v1_abc"));
      assert_eq!(jar.get("auth_token").map(String::as_str), Some("deadbeef0123"));
      assert!(!jar.contains_key("ct0"));
   }

   #[test]
   fn classifies_presale_responses_accurately() {
      assert!(classify_presale_response(
         StatusCode::OK,
         r#"{"id_str":"123","screen_name":"ok","suspended":false}"#,
         true,
         false
      ).is_none());
      assert!(matches!(
         classify_presale_response(
            StatusCode::OK,
            r#"{"id_str":"123","screen_name":"bad","suspended":true}"#,
            true,
            false
         ),
         Some(PreSaleCheckVerdict::Suspended { .. })
      ));
      assert!(classify_presale_response(
         StatusCode::OK,
         r#"{"id_str":"123","screen_name":"susp","suspended":true}"#,
         true,
         true
      ).is_none());
      assert!(matches!(
         classify_presale_response(StatusCode::UNAUTHORIZED, r#"{"errors":[{"code":89,"message":"Invalid"}]}"#, true, false),
         Some(PreSaleCheckVerdict::Invalid { .. })
      ));
      assert!(matches!(
         classify_presale_response(StatusCode::FORBIDDEN, r#"{"errors":[{"code":326}]}"#, false, true),
         Some(PreSaleCheckVerdict::Invalid { .. })
      ));
      assert!(matches!(
         classify_presale_response(StatusCode::FORBIDDEN, r#"{"errors":[{"code":64}]}"#, false, false),
         Some(PreSaleCheckVerdict::Suspended { .. })
      ));
      assert!(classify_presale_response(StatusCode::FORBIDDEN, r#"{"errors":[{"code":64}]}"#, false, true).is_none());
      assert!(matches!(
         classify_presale_response(StatusCode::TOO_MANY_REQUESTS, "rate limit", true, false),
         Some(PreSaleCheckVerdict::Transient { .. })
      ));
   }
}
