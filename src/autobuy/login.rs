//! The seller's **X Login** tool: turn `username:password:2fa_secret` lines
//! into fresh X sessions (`auth_token`, `ct0`) in bulk, over the same API key
//! as every other seller call.
//!
//! A job is a batch of account lines. It is created under an
//! `Idempotency-Key`, so a create that got no clear answer is sent again with
//! the same key and the seller returns the same job instead of charging
//! twice. The job runs on the seller's side; the engine polls it, downloads
//! the successful sessions when it is done, and imports them into the search
//! pools exactly as an order's delivery is imported. Nothing here decides to
//! start a job; an operator does, from the admin page.
//!
//! The seller charges only for successful logins and definitive account-side
//! failures (wrong password, suspended, locked, 2FA failed). Our-side or
//! temporary failures and invalid 2FA secrets are free, and the up-front
//! reservation is refunded down to what was billed.

use std::time::Duration;

use futures_core::future::BoxFuture;
use reqwest::{
   Method,
   header,
};
use serde_json::Value;
use time::format_description::well_known::Rfc3339;

use super::seller::{
   HttpSeller,
   SellerError,
   api_error,
   count,
   text,
};

/// The X Login endpoints hang under the seller's API base.
const LOGIN_PATH: &str = "/x-login";
/// Creating a job, downloading its results: the seller does real work while
/// the request is open.
const JOB_TIMEOUT: Duration = Duration::from_secs(90);
/// A results file is one line an account; a full job of 5,000 is about a
/// megabyte. Anything past this is not a results file.
const MAX_RESULTS_BYTES: usize = 16 * 1024 * 1024;
/// The default line ceiling, used until the seller's own is read.
pub const DEFAULT_MAX_LINES: u32 = 5000;

/// What the X Login service costs and allows, from `/x-login/meta`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LoginMeta {
   pub enabled:            bool,
   pub price_per_1000_usd: f64,
   pub unit_price_usd:     f64,
   pub max_job_lines:      u32,
}

/// A job the seller has just taken on.
#[derive(Clone, Debug, PartialEq)]
pub struct Created {
   pub job_id:     String,
   pub status:     String,
   pub expires_at: Option<i64>,
}

/// A job's progress, from `/x-login/jobs/{id}`.
#[derive(Clone, Debug, PartialEq)]
pub struct JobInfo {
   /// `pending`, `running`, `completed`, `cancelling`, `cancelled`,
   /// `failed`.
   pub status:            String,
   pub processed:         u32,
   pub success:           u32,
   pub failed:            u32,
   pub errors:            u32,
   pub captured_usd:      f64,
   pub refunded_usd:      f64,
   pub results_available: bool,
   pub expires_at:        Option<i64>,
}

impl JobInfo {
   /// The seller is done with it, one way or another.
   #[must_use]
   pub fn settled(&self) -> bool {
      matches!(
         self.status.as_str(),
         "completed" | "complete" | "cancelled" | "canceled" | "failed" | "expired"
      )
   }
}

/// Which lines a results download returns. Only [`Format::Success`] is
/// imported; the others are part of the seller's API and read by hand.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(
   dead_code,
   reason = "full and cookies are offered by the seller; only success is imported"
)]
pub enum Format {
   /// Every processed line, successes and failures.
   Full,
   /// `username:password:2fa:auth_token:ct0`, successes only.
   Success,
   /// `username:auth_token:ct0`, successes only.
   Cookies,
}

impl Format {
   const fn as_str(self) -> &'static str {
      match self {
         Self::Full => "full",
         Self::Success => "success",
         Self::Cookies => "cookies",
      }
   }
}

/// The X Login service, as the engine uses it. A trait so the job pipeline
/// can be run against a stand-in that signs nothing in and charges nothing.
pub trait LoginClient: Send + Sync + 'static {
   fn meta(&self) -> BoxFuture<'_, Result<LoginMeta, SellerError>>;
   /// Create a job for `lines` under `key`. Sent again with the same two,
   /// the seller returns the first job.
   fn create<'a>(
      &'a self,
      key: &'a str,
      lines: &'a [String],
   ) -> BoxFuture<'a, Result<Created, SellerError>>;
   fn job<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<JobInfo, SellerError>>;
   /// The signed-in sessions, a line each, in `format`.
   fn download<'a>(
      &'a self,
      id: &'a str,
      format: Format,
   ) -> BoxFuture<'a, Result<String, SellerError>>;
   /// Ask the seller to stop a job. In-flight lines still finish and are
   /// charged; the rest is refunded.
   fn cancel<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), SellerError>>;
}

fn money(value: &Value) -> f64 {
   value
      .as_f64()
      .filter(|amount| amount.is_finite())
      .unwrap_or(0.0)
}

/// The first of `fields` that holds a non-empty string.
fn first_text(fields: &[&Value]) -> String {
   fields
      .iter()
      .map(|field| text(field))
      .find(|found| !found.is_empty())
      .unwrap_or_default()
}

/// `2026-12-02T09:54:58.995Z` to unix seconds. `None` when it is not a time.
fn parse_time(value: &Value) -> Option<i64> {
   value
      .as_str()
      .and_then(|text| time::OffsetDateTime::parse(text, &Rfc3339).ok())
      .map(|at| at.unix_timestamp())
}

/// A job id as the seller issues it, `xlj_…`. Checked before one is put in a
/// path, so nothing a job answer carries can reach another URL.
#[must_use]
pub fn valid_job_id(id: &str) -> bool {
   !id.is_empty()
      && id.len() <= 64
      && id
         .bytes()
         .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

pub(super) fn parse_meta(body: &Value) -> Result<LoginMeta, SellerError> {
   let unit = body["unitPriceUsd"]
      .as_f64()
      .filter(|price| price.is_finite());
   let per_thousand = body["pricePer1000Usd"]
      .as_f64()
      .filter(|price| price.is_finite());
   let (unit_price_usd, price_per_1000_usd) = match (unit, per_thousand) {
      (Some(unit), per_thousand) => (unit, per_thousand.unwrap_or(unit * 1000.0)),
      (None, Some(per_thousand)) => (per_thousand / 1000.0, per_thousand),
      (None, None) => {
         return Err(SellerError::Malformed(
            "x-login meta without a price".to_owned(),
         ));
      },
   };
   Ok(LoginMeta {
      // A meta that does not say is taken as on: the create call is the one
      // that truly decides, and it refuses when the service is off.
      enabled: body["enabled"].as_bool().unwrap_or(true),
      price_per_1000_usd,
      unit_price_usd,
      max_job_lines: count(&body["maxJobLines"])
         .filter(|lines| *lines > 0)
         .unwrap_or(DEFAULT_MAX_LINES),
   })
}

pub(super) fn parse_created(body: &Value) -> Result<Created, SellerError> {
   let job_id = first_text(&[&body["jobId"], &body["id"], &body["job"]["id"]]);
   if !valid_job_id(&job_id) {
      return Err(SellerError::Malformed(
         "x-login create answer without a job id".to_owned(),
      ));
   }
   let status = first_text(&[&body["status"], &body["job"]["status"]]);
   Ok(Created {
      job_id,
      status: if status.is_empty() {
         "running".to_owned()
      } else {
         status
      },
      expires_at: parse_time(&body["expiresAtUtc"]).or_else(|| parse_time(&body["expiresAt"])),
   })
}

pub(super) fn parse_job(body: &Value) -> Result<JobInfo, SellerError> {
   let status = first_text(&[&body["status"], &body["job"]["status"]]);
   if status.is_empty() {
      return Err(SellerError::Malformed(
         "x-login job answer without a status".to_owned(),
      ));
   }
   let number = |names: &[&str]| {
      names
         .iter()
         .find_map(|name| count(&body[*name]))
         .unwrap_or(0)
   };
   let results_available = body["resultsAvailable"]
      .as_bool()
      .or_else(|| body["downloadReady"].as_bool())
      .or_else(|| body["downloadUrl"].as_str().map(|url| !url.is_empty()))
      .unwrap_or(false);
   Ok(JobInfo {
      status,
      processed: number(&["processed", "processedCount"]),
      success: number(&["successCount", "success", "succeeded"]),
      failed: number(&["failedCount", "failed"]),
      errors: number(&["errorCount", "errors"]),
      captured_usd: money(&body["capturedUsd"]),
      refunded_usd: money(&body["refundedUsd"]),
      results_available,
      expires_at: parse_time(&body["expiresAtUtc"]).or_else(|| parse_time(&body["expiresAt"])),
   })
}

/// The X Login service over HTTP, on the same client and key as the seller.
impl LoginClient for HttpSeller {
   fn meta(&self) -> BoxFuture<'_, Result<LoginMeta, SellerError>> {
      Box::pin(
         async move { parse_meta(&self.json(self.request(Method::GET, &path("/meta"))).await?) },
      )
   }

   fn create<'a>(
      &'a self,
      key: &'a str,
      lines: &'a [String],
   ) -> BoxFuture<'a, Result<Created, SellerError>> {
      Box::pin(async move {
         let body = serde_json::json!({ "accounts": lines }).to_string();
         let request = self
            .request(Method::POST, &path("/jobs"))
            .timeout(JOB_TIMEOUT)
            .header("Idempotency-Key", key)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
         let answer = self.send(request).await?;
         if !(200..300).contains(&answer.status) {
            return Err(api_error(answer.status, answer.retry_after, &answer.body));
         }
         let parsed = serde_json::from_slice::<Value>(&answer.body)
            .map_err(|_| SellerError::Malformed("x-login create answer is not JSON".to_owned()))?;
         if parsed["success"].as_bool() == Some(false) {
            return Err(api_error(answer.status, answer.retry_after, &answer.body));
         }
         parse_created(&parsed)
      })
   }

   fn job<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<JobInfo, SellerError>> {
      Box::pin(async move {
         if !valid_job_id(id) {
            return Err(SellerError::Malformed("not a job id".to_owned()));
         }
         parse_job(
            &self
               .json(self.request(Method::GET, &path(&format!("/jobs/{id}"))))
               .await?,
         )
      })
   }

   fn download<'a>(
      &'a self,
      id: &'a str,
      format: Format,
   ) -> BoxFuture<'a, Result<String, SellerError>> {
      Box::pin(async move {
         if !valid_job_id(id) {
            return Err(SellerError::Malformed("not a job id".to_owned()));
         }
         let request = self
            .request(
               Method::GET,
               &path(&format!("/jobs/{id}/download?format={}", format.as_str())),
            )
            .timeout(JOB_TIMEOUT);
         let answer = self.send(request).await?;
         if !(200..300).contains(&answer.status) {
            return Err(api_error(answer.status, answer.retry_after, &answer.body));
         }
         if answer.body.len() > MAX_RESULTS_BYTES {
            return Err(SellerError::Malformed(
               "x-login results too large".to_owned(),
            ));
         }
         String::from_utf8(answer.body)
            .map_err(|_| SellerError::Malformed("x-login results are not text".to_owned()))
      })
   }

   fn cancel<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), SellerError>> {
      Box::pin(async move {
         if !valid_job_id(id) {
            return Err(SellerError::Malformed("not a job id".to_owned()));
         }
         let answer = self
            .send(self.request(Method::DELETE, &path(&format!("/jobs/{id}"))))
            .await?;
         // A job the seller no longer has is one that is already stopped.
         if (200..300).contains(&answer.status) || answer.status == 404 {
            Ok(())
         } else {
            Err(api_error(answer.status, answer.retry_after, &answer.body))
         }
      })
   }
}

fn path(tail: &str) -> String {
   format!("{LOGIN_PATH}{tail}")
}

/// The account lines of a paste the seller could take: trimmed, blank and
/// comment lines dropped, and only ones shaped `username:password:secret`.
/// The seller checks the 2FA secret itself and bills nothing for a bad one.
#[must_use]
pub fn clean_lines(text: &str) -> Vec<String> {
   text
      .trim_start_matches('\u{feff}')
      .lines()
      .map(str::trim)
      .filter(|line| !line.is_empty() && !line.starts_with('#'))
      .filter(|line| {
         line.len() <= 512
            && line.bytes().filter(|&byte| byte == b':').count() >= 2
            && !line.chars().any(char::is_control)
      })
      .map(str::to_owned)
      .collect()
}

#[cfg(test)]
mod tests {
   use super::*;

   fn json(text: &str) -> Value {
      serde_json::from_str(text).unwrap()
   }

   // The seller's own answers, as it gave them on 2026-12-02.
   const META: &str = r#"{"success":true,"enabled":true,"pricePer1000Usd":1.0,"unitPriceUsd":0.001,"maxJobLines":5000,"inputFormat":"username:password:2fa_secret","outputFormat":"username:password:2fa:auth_token:ct0","cookiesFormat":"username:auth_token:ct0"}"#;

   #[test]
   fn reads_the_price_and_the_line_ceiling() {
      let meta = parse_meta(&json(META)).unwrap();
      assert!(meta.enabled);
      assert!((meta.unit_price_usd - 0.001).abs() < 1.0e-12);
      assert!((meta.price_per_1000_usd - 1.0).abs() < 1.0e-12);
      assert_eq!(meta.max_job_lines, 5000);

      // A meta with only one of the two prices still reads, the other worked
      // out from it.
      let only_unit = parse_meta(&json(r#"{"unitPriceUsd":0.002}"#)).unwrap();
      assert!((only_unit.price_per_1000_usd - 2.0).abs() < 1.0e-9);
      assert_eq!(only_unit.max_job_lines, DEFAULT_MAX_LINES);
      let only_thousand = parse_meta(&json(r#"{"pricePer1000Usd":2.0}"#)).unwrap();
      assert!((only_thousand.unit_price_usd - 0.002).abs() < 1.0e-9);
      assert!(parse_meta(&json(r#"{"enabled":true}"#)).is_err());
   }

   #[test]
   fn reads_a_created_job_and_its_progress() {
      let created = parse_created(&json(
         r#"{"success":true,"jobId":"xlj_5f3c1a40abcd","statusUrl":"/x-login/jobs/xlj_5f3c1a40abcd","status":"pending","expiresAtUtc":"2026-12-05T09:54:58.995Z"}"#,
      ))
      .unwrap();
      assert_eq!(created.job_id, "xlj_5f3c1a40abcd");
      assert_eq!(created.status, "pending");
      assert!(created.expires_at.unwrap() > 1_796_000_000);

      // No usable id, however the rest reads, is a malformed answer.
      assert!(parse_created(&json(r#"{"success":true,"status":"pending"}"#)).is_err());
      assert!(parse_created(&json(r#"{"jobId":"../meta"}"#)).is_err());

      let info = parse_job(&json(
         r#"{"success":true,"status":"completed","processed":10,"successCount":7,"failedCount":2,"errorCount":1,"capturedUsd":0.009,"refundedUsd":0.001,"resultsAvailable":true,"downloadUrl":"http://x/y","expiresAtUtc":"2026-12-05T09:54:58.995Z"}"#,
      ))
      .unwrap();
      assert_eq!(
         (info.processed, info.success, info.failed, info.errors),
         (10, 7, 2, 1)
      );
      assert!((info.captured_usd - 0.009).abs() < 1.0e-9);
      assert!((info.refunded_usd - 0.001).abs() < 1.0e-9);
      assert!(info.results_available);
      assert!(info.settled());

      // Still going: not settled, and its download is not up.
      let running = parse_job(&json(r#"{"status":"running","processed":3}"#)).unwrap();
      assert!(!running.settled());
      assert!(!running.results_available);
      assert_eq!(running.success, 0);

      // A download url counts as results even without the flag.
      let by_url = parse_job(&json(
         r#"{"status":"completed","downloadUrl":"http://x/y"}"#,
      ))
      .unwrap();
      assert!(by_url.results_available);
      assert!(parse_job(&json(r#"{"processed":1}"#)).is_err());

      let cancelled = parse_job(&json(r#"{"status":"cancelled"}"#)).unwrap();
      assert!(cancelled.settled());
   }

   #[test]
   fn a_job_id_in_a_path_is_checked() {
      assert!(valid_job_id("xlj_5f3c1a40abcd"));
      assert!(valid_job_id("xlj_A-b_0"));
      for bad in [
         "",
         "../meta",
         "xlj_/..",
         "a b",
         &"x".repeat(65),
         "xlj_\u{2028}",
      ] {
         assert!(!valid_job_id(bad), "{bad}");
      }
   }

   #[test]
   fn only_lines_shaped_like_an_account_are_kept() {
      let kept = clean_lines(
         "\u{feff}user1:pass1:JBSWY3DPEHPK3PXP\n # a \
          comment\n\nuser2:pass2:SECRET2\nnotanaccount\nuser3:only\n",
      );
      assert_eq!(kept, [
         "user1:pass1:JBSWY3DPEHPK3PXP".to_owned(),
         "user2:pass2:SECRET2".to_owned(),
      ]);
      assert!(clean_lines("   \n\n# nothing here\n").is_empty());
      // A control character or an over-long line is dropped, not sent.
      assert!(clean_lines("user:pass:sec\u{7}ret").is_empty());
      assert!(clean_lines(&format!("user:pass:{}", "a".repeat(600))).is_empty());
   }

   mod over_http {
      use std::sync::{
         Arc,
         Mutex,
      };

      use axum::{
         Router,
         extract::{
            Path,
            Query,
            State,
         },
         http::{
            HeaderMap,
            StatusCode,
            header,
         },
         response::{
            IntoResponse as _,
            Response,
         },
         routing::{
            get,
            post,
         },
      };

      use super::*;

      const KEY: &str = "tsa_live_0123456789abcdef_synthetic";
      const JOB: &str = "xlj_5f3c1a40abcd";
      const RESULTS: &str = "user1:pass1:JBSWY3DPEHPK3PXP:\
                             aaaa1111bbbb2222cccc3333dddd4444eeee5555:ct0\nuser2:pass2:SECRET2:\
                             ffff:ct0\n";

      /// Every job the stand-in was asked to create: the key and the body.
      type Received = Arc<Mutex<Vec<(String, String)>>>;

      fn reply(status: StatusCode, body: &'static str) -> Response {
         (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
      }

      fn keyless(headers: &HeaderMap) -> Option<Response> {
         (headers.get("x-api-key").and_then(|key| key.to_str().ok()) != Some(KEY)).then(|| {
            reply(
               StatusCode::UNAUTHORIZED,
               r#"{"success":false,"errorCode":"UNAUTHORIZED","message":"Missing or invalid API key."}"#,
            )
         })
      }

      async fn create(
         State(received): State<Received>,
         headers: HeaderMap,
         body: String,
      ) -> Response {
         if let Some(refusal) = keyless(&headers) {
            return refusal;
         }
         let key = headers
            .get("idempotency-key")
            .and_then(|key| key.to_str().ok())
            .unwrap_or_default()
            .to_owned();
         received.lock().unwrap().push((key.clone(), body.clone()));
         if key == "tpl-nolines" || body.contains("\"accounts\":[]") {
            return reply(
               StatusCode::BAD_REQUEST,
               r#"{"success":false,"errorCode":"NO_VALID_LINES","message":"No valid lines."}"#,
            );
         }
         reply(
            StatusCode::OK,
            r#"{"success":true,"jobId":"xlj_5f3c1a40abcd","statusUrl":"/x-login/jobs/xlj_5f3c1a40abcd","status":"pending","expiresAtUtc":"2026-12-05T09:54:58.995Z"}"#,
         )
      }

      async fn status(headers: HeaderMap, Path(id): Path<String>) -> Response {
         if let Some(refusal) = keyless(&headers) {
            return refusal;
         }
         if id == JOB {
            reply(
               StatusCode::OK,
               r#"{"success":true,"status":"completed","processed":2,"successCount":2,"failedCount":0,"errorCount":0,"capturedUsd":0.002,"refundedUsd":0.0,"resultsAvailable":true}"#,
            )
         } else {
            reply(
               StatusCode::NOT_FOUND,
               r#"{"success":false,"errorCode":"NOT_FOUND","message":"Job not found."}"#,
            )
         }
      }

      async fn download(
         headers: HeaderMap,
         Path(id): Path<String>,
         Query(query): Query<std::collections::HashMap<String, String>>,
      ) -> Response {
         if let Some(refusal) = keyless(&headers) {
            return refusal;
         }
         if id == JOB && query.get("format").map(String::as_str) == Some("success") {
            (
               [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
               RESULTS,
            )
               .into_response()
         } else {
            reply(
               StatusCode::CONFLICT,
               r#"{"success":false,"errorCode":"NOT_READY","message":"Not ready."}"#,
            )
         }
      }

      async fn cancel(headers: HeaderMap, Path(id): Path<String>) -> Response {
         if let Some(refusal) = keyless(&headers) {
            return refusal;
         }
         if id == JOB {
            reply(StatusCode::OK, r#"{"success":true,"status":"cancelling"}"#)
         } else {
            reply(
               StatusCode::NOT_FOUND,
               r#"{"success":false,"errorCode":"NOT_FOUND","message":"Job not found."}"#,
            )
         }
      }

      async fn stand_in() -> (String, Received) {
         let received = Received::default();
         let app = Router::new()
            .route(
               "/api/twitter-seller/v1/x-login/meta",
               get(|headers: HeaderMap| {
                  async move { keyless(&headers).unwrap_or_else(|| reply(StatusCode::OK, META)) }
               }),
            )
            .route("/api/twitter-seller/v1/x-login/jobs", post(create))
            .route(
               "/api/twitter-seller/v1/x-login/jobs/{id}",
               get(status).delete(cancel),
            )
            .route(
               "/api/twitter-seller/v1/x-login/jobs/{id}/download",
               get(download),
            )
            .with_state(Arc::clone(&received));
         let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
         let address = format!("http://{}", listener.local_addr().unwrap());
         tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
         (address, received)
      }

      #[tokio::test]
      async fn a_job_runs_from_create_to_download() {
         let (address, received) = stand_in().await;
         let client = HttpSeller::new(&format!("{address}/"), KEY).unwrap();

         let meta = LoginClient::meta(&client).await.unwrap();
         assert_eq!(meta.max_job_lines, 5000);

         let lines = vec![
            "user1:pass1:JBSWY3DPEHPK3PXP".to_owned(),
            "user2:pass2:SECRET2".to_owned(),
         ];
         let created = client.create("tpl-abc", &lines).await.unwrap();
         assert_eq!(created.job_id, JOB);
         assert_eq!(received.lock().unwrap()[0].0, "tpl-abc");
         assert!(received.lock().unwrap()[0].1.contains("JBSWY3DPEHPK3PXP"));

         let info = client.job(JOB).await.unwrap();
         assert!(info.settled() && info.results_available);
         assert_eq!(info.success, 2);

         let results = client.download(JOB, Format::Success).await.unwrap();
         assert_eq!(results, RESULTS);
         client.cancel(JOB).await.unwrap();

         // A job the seller does not have: download and status both say so,
         // and cancel treats a 404 as already stopped.
         let other = "xlj_missing";
         assert!(client.job(other).await.is_err());
         assert!(client.download(other, Format::Success).await.is_err());
         client.cancel(other).await.unwrap();
      }

      #[tokio::test]
      async fn a_create_the_seller_refuses_and_a_wrong_key_are_told_apart() {
         let (address, _) = stand_in().await;
         let client = HttpSeller::new(&address, KEY).unwrap();
         let refused = client
            .create("tpl-nolines", &["x:y:z".to_owned()])
            .await
            .unwrap_err();
         assert!(!refused.leaves_order_in_doubt());
         assert_eq!(refused.summary(), "NO_VALID_LINES: No valid lines.");

         let stranger = HttpSeller::new(&address, "tsa_live_wrong").unwrap();
         let wrong = LoginClient::meta(&stranger).await.unwrap_err();
         assert!(wrong.is_refused_key());
         assert!(!wrong.summary().contains("tsa_live"));

         // A path that is not a job id never reaches the seller.
         assert!(matches!(
            client.job("../meta").await,
            Err(SellerError::Malformed(_))
         ));
      }
   }
}
