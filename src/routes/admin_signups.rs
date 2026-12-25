//! Registered accounts page (`/admin/stats/signups`) and its JSON
//! (`/admin/stats/signups/data`): how the accounts the register tool made were
//! created, and what became of them ([`crate::signups`]). Never returns a
//! credential.

use std::future::Future;

use axum::{
   Json,
   Router,
   extract::State,
   http::{
      StatusCode,
      Uri,
   },
   response::{
      Html,
      IntoResponse as _,
      Response,
   },
   routing::get,
};
use axum_extra::extract::CookieJar;
use serde_json::json;

use super::import::administrator;
use crate::{
   AppState,
   signups::{
      DIMENSIONS,
      SignupRow,
      groups,
      overall,
   },
   types::Prefs,
   views::admin_stats as view,
};

pub(crate) const SIGNUPS_PATH: &str = "/admin/stats/signups";

/// The accounts asked for: all of them, or those that have one thing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SignupsQuery {
   /// The key of a [`crate::signups::Dimension`], and the value to have.
   pub filter: Option<(&'static str, String)>,
}

impl SignupsQuery {
   pub(crate) fn only(key: &str, value: &str) -> Self {
      Self {
         filter: DIMENSIONS
            .iter()
            .find(|dimension| dimension.key == key)
            .map(|dimension| (dimension.key, value.to_owned())),
      }
   }

   fn from_uri(uri: &Uri) -> Self {
      let (mut key, mut value) = (String::new(), String::new());
      for (name, given) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
         match name.as_ref() {
            "by" => key = given.into_owned(),
            "is" => value = given.into_owned(),
            _ => {},
         }
      }
      if value.is_empty() {
         return Self::default();
      }
      Self::only(&key, &value)
   }

   pub(crate) fn to_uri(&self, path: &str) -> String {
      let Some((key, value)) = &self.filter else {
         return path.to_owned();
      };
      let query = form_urlencoded::Serializer::new(String::new())
         .append_pair("by", key)
         .append_pair("is", value)
         .finish();
      format!("{path}?{query}")
   }

   /// The filter as it is put to the reader.
   pub(crate) fn filter_label(&self) -> Option<(&'static str, &str)> {
      let (key, value) = self.filter.as_ref()?;
      let dimension = DIMENSIONS.iter().find(|dimension| dimension.key == *key)?;
      Some((dimension.label, value))
   }

   fn takes(&self, row: &SignupRow) -> bool {
      self
         .filter
         .as_ref()
         .is_none_or(|(key, value)| row.fact(key) == value)
   }
}

trait Backend: Clone + Send + Sync + 'static {
   fn administrator(&self, jar: &CookieJar) -> impl Future<Output = bool> + Send;
   fn theme(&self, jar: &CookieJar) -> String;
   fn signups(&self) -> impl Future<Output = Result<Vec<SignupRow>, String>> + Send;
}

impl Backend for AppState {
   async fn administrator(&self, jar: &CookieJar) -> bool {
      administrator(self, jar).await
   }

   fn theme(&self, jar: &CookieJar) -> String {
      Prefs::from_cookies(jar, &self.config).theme
   }

   async fn signups(&self) -> Result<Vec<SignupRow>, String> {
      self.signups.load(None).await
   }
}

pub(super) fn router() -> Router<AppState> {
   routes::<AppState>()
}

fn routes<B: Backend>() -> Router<B> {
   Router::new()
      .route(SIGNUPS_PATH, get(page::<B>))
      .route("/admin/stats/signups/data", get(data::<B>))
}

async fn asked_for<B: Backend>(state: &B, query: &SignupsQuery) -> Result<Vec<SignupRow>, String> {
   let mut rows = state.signups().await?;
   rows.retain(|row| query.takes(row));
   Ok(rows)
}

async fn page<B: Backend>(State(state): State<B>, jar: CookieJar, uri: Uri) -> Response {
   let theme = state.theme(&jar);
   if !state.administrator(&jar).await {
      return super::admin_stats::forbidden_html(&theme);
   }
   let query = SignupsQuery::from_uri(&uri);
   let rows = asked_for(&state, &query).await;
   Html(view::signups_page(&theme, &rows, &query).into_string()).into_response()
}

async fn data<B: Backend>(State(state): State<B>, jar: CookieJar, uri: Uri) -> Response {
   if !state.administrator(&jar).await {
      return StatusCode::FORBIDDEN.into_response();
   }
   match asked_for(&state, &SignupsQuery::from_uri(&uri)).await {
      Ok(rows) => {
         let compared: serde_json::Map<String, serde_json::Value> = DIMENSIONS
            .iter()
            .map(|dimension| (dimension.key.to_owned(), json!(groups(&rows, dimension.key))))
            .collect();
         Json(json!({ "overall": overall(&rows), "groups": compared, "accounts": rows }))
            .into_response()
      },
      Err(error) => (StatusCode::SERVICE_UNAVAILABLE, error).into_response(),
   }
}

#[cfg(test)]
mod tests {
   use axum::{
      body::{
         Body,
         to_bytes,
      },
      http::{
         Request,
         header,
      },
   };
   use serde_json::Value;
   use tower::ServiceExt as _;

   use super::*;
   use crate::{
      passes::SESSION_COOKIE,
      signups::tests::row,
   };

   #[derive(Clone)]
   struct Fixture;

   impl Backend for Fixture {
      async fn administrator(&self, jar: &CookieJar) -> bool {
         jar.get(SESSION_COOKIE)
            .is_some_and(|cookie| cookie.value() == "admin")
      }

      fn theme(&self, _: &CookieJar) -> String {
         "dark".to_owned()
      }

      async fn signups(&self) -> Result<Vec<SignupRow>, String> {
         Ok(vec![
            row(1, "soax", 11, true),
            row(2, "soax", 30, false),
            row(3, "evomi", 9, false),
         ])
      }
   }

   async fn ask(path: &str, session: &str) -> (StatusCode, String) {
      let response = routes::<Fixture>()
         .with_state(Fixture)
         .oneshot(
            Request::builder()
               .uri(path)
               .header(header::COOKIE, format!("{SESSION_COOKIE}={session}"))
               .body(Body::empty())
               .unwrap(),
         )
         .await
         .unwrap();
      let status = response.status();
      let body = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
      (status, String::from_utf8(body.to_vec()).unwrap())
   }

   #[test]
   fn a_filter_goes_through_its_link() {
      let query = SignupsQuery::only("isp", "AT&T Enterprises, LLC (AS7018)");
      let uri = query.to_uri(SIGNUPS_PATH);
      assert_eq!(SignupsQuery::from_uri(&uri.parse().unwrap()), query);
      assert_eq!(query.filter_label(), Some(("ISP", "AT&T Enterprises, LLC (AS7018)")));
      for other in ["", "?by=isp", "?by=nothing&is=x", "?is=x"] {
         let uri = format!("{SIGNUPS_PATH}{other}").parse().unwrap();
         assert_eq!(SignupsQuery::from_uri(&uri).filter, None, "{other}");
      }
   }

   #[tokio::test]
   async fn only_an_administrator_is_shown_the_accounts() {
      for path in [SIGNUPS_PATH, "/admin/stats/signups/data"] {
         let (status, body) = ask(path, "visitor").await;
         assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
         assert!(!body.contains("made_1"));
         let (status, body) = ask(path, "admin").await;
         assert_eq!(status, StatusCode::OK, "{path}");
         assert!(body.contains("made_1") && body.contains("made_3"), "{path}");
         // The guest token is in the record alone, which is not given here.
         assert!(!body.contains("2136446000000000000"), "{path}");
      }

      let (_, body) = ask("/admin/stats/signups/data?by=provider&is=soax", "admin").await;
      let said: Value = serde_json::from_str(&body).unwrap();
      assert_eq!(said["accounts"].as_array().unwrap().len(), 2);
      assert_eq!((said["overall"]["lost"].as_i64(), said["overall"]["alive"].as_i64()), (Some(1), Some(1)));
      assert_eq!(said["groups"]["provider"][0]["value"], "soax");
      assert_eq!(said["accounts"][0]["facts"]["phone"], "Google Pixel 10 Pro XL");
   }
}
