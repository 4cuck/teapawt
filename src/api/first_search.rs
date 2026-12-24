//! An experiment: send every app search with one `query_source`.
//!
//! X's `first_search` is `POST jf.x.com/onboarding/actions/first_search`, the
//! last step of signing up, recorded on 2026-12-24. It takes the signup's own
//! tokens and the words typed, and answers with no posts: only a redirect to
//! `x.com/search?query=…&src=typed_query`, which the app then asks for as an
//! ordinary `SearchTimelineQuery`. It cannot stand in for search, and the search
//! after it is the one teapot already sends.
//!
//! What can be varied is where a search says it came from. The app sends
//! `typed_query`, `typeahead_click`, `trend_click` and `tdqt`; teapot sends
//! `typed_query`. This forces one of them on **every** app search, to see
//! whether X treats it differently. It is off by default; the choice is stored
//! in Postgres and re-applied at the next start, and set live on
//! `/admin/stats/first-search` with no rebuild.

use std::{
   sync::{
      Arc,
      RwLock,
      atomic::{
         AtomicBool,
         Ordering,
      },
   },
   time::Duration,
};

use serde::Serialize;
use tokio::time::timeout;
use tokio_postgres::{
   Client,
   NoTls,
};

use super::android;

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const START_PATIENCE: Duration = Duration::from_secs(5);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS first_search_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   enabled boolean NOT NULL,
   source text NOT NULL
);
";

/// The `query_source` values offered in the admin panel: the four the phone
/// sent in the 2026-12-24 captures, and no others.
pub const SOURCES: &[(&str, &str)] = &[
   ("typeahead_click", "A suggestion tapped in the search box"),
   ("typed_query", "A typed search, which teapot already sends (no change)"),
   ("trend_click", "A trend tapped"),
   ("tdqt", "Seen in the capture; what it marks is not known"),
];

/// The source forced when the experiment is turned on with none named. Not
/// `typed_query`, which would change nothing.
pub const DEFAULT_SOURCE: &str = "typeahead_click";

/// Trim a source and accept it only if it is one the panel offers, so a typo
/// cannot put an unknown `query_source` on every search X sees.
fn clean_source(source: &str) -> Result<String, String> {
   let source = source.trim();
   if source.is_empty() {
      return Ok(DEFAULT_SOURCE.to_owned());
   }
   if SOURCES.iter().any(|&(name, _)| name == source) {
      Ok(source.to_owned())
   } else {
      Err(format!("\"{source}\" is not one of the offered query sources."))
   }
}

/// What the admin panel renders and its data route returns.
#[derive(Clone, Debug, Serialize)]
pub struct FirstSearchPanel {
   pub enabled:     bool,
   pub source:      String,
   pub store_error: Option<String>,
}

/// The experiment in force and its persistence.
pub struct FirstSearch {
   enabled: AtomicBool,
   source:  RwLock<String>,
   db:      tokio::sync::Mutex<Option<Client>>,
   error:   RwLock<Option<String>>,
}

impl FirstSearch {
   /// Build it off by default and lay any saved choice over it.
   pub async fn open() -> Arc<Self> {
      let this = Arc::new(Self {
         enabled: AtomicBool::new(false),
         source:  RwLock::new(DEFAULT_SOURCE.to_owned()),
         db:      tokio::sync::Mutex::new(None),
         error:   RwLock::new(None),
      });
      if timeout(START_PATIENCE, this.restore()).await.is_err() {
         this.note_error("the database did not answer in time".to_owned());
      }
      this.apply();
      this
   }

   fn note_error(&self, message: String) {
      *self.error.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
   }

   async fn connect() -> Result<Client, tokio_postgres::Error> {
      let url =
         std::env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
      tokio::spawn(async move {
         if connection.await.is_err() {
            tracing::warn!("postgres first-search connection closed");
         }
      });
      client.batch_execute(SCHEMA).await?;
      Ok(client)
   }

   async fn with<T>(
      &self,
      work: impl AsyncFnOnce(&Client) -> Result<T, tokio_postgres::Error>,
   ) -> Result<T, String> {
      let mut db = self.db.lock().await;
      if db.as_ref().is_none_or(Client::is_closed) {
         *db = Some(Self::connect().await.map_err(|err| err.to_string())?);
      }
      let Some(client) = db.as_ref() else {
         return Err("postgres: no connection".to_owned());
      };
      work(client).await.map_err(|err| err.to_string())
   }

   async fn restore(&self) {
      let read = self
         .with(async |db| {
            Ok(db.query_opt("SELECT enabled, source FROM first_search_settings WHERE id = 1", &[]).await?)
         })
         .await;
      match read {
         Ok(Some(row)) => {
            let enabled: bool = row.try_get(0).unwrap_or(false);
            let source: String = row.try_get(1).unwrap_or_else(|_| DEFAULT_SOURCE.to_owned());
            let source = clean_source(&source).unwrap_or_else(|_| DEFAULT_SOURCE.to_owned());
            self.enabled.store(enabled, Ordering::Relaxed);
            *self.source.write().unwrap_or_else(std::sync::PoisonError::into_inner) = source;
         },
         Ok(None) => {},
         Err(err) => self.note_error(err),
      }
   }

   /// Present the choice in force on every app search from the next one on.
   fn apply(&self) {
      let source = if self.enabled.load(Ordering::Relaxed) {
         Some(self.source().clone())
      } else {
         None
      };
      android::set_first_search_source(source);
   }

   #[must_use]
   pub fn enabled(&self) -> bool {
      self.enabled.load(Ordering::Relaxed)
   }

   #[must_use]
   pub fn source(&self) -> String {
      self.source.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
   }

   /// Change the experiment and persist it. Returns the cleaned source.
   pub async fn save(&self, enabled: bool, source: &str) -> Result<String, String> {
      let source = clean_source(source)?;
      self
         .with(async |db| {
            db.execute(
               "INSERT INTO first_search_settings (id, enabled, source) VALUES (1, $1, $2)
                ON CONFLICT (id) DO UPDATE SET enabled = EXCLUDED.enabled, source = EXCLUDED.source",
               &[&enabled, &source],
            )
            .await
            .map(|_| ())
         })
         .await?;
      self.enabled.store(enabled, Ordering::Relaxed);
      *self.source.write().unwrap_or_else(std::sync::PoisonError::into_inner) = source.clone();
      *self.error.write().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
      self.apply();
      Ok(source)
   }

   #[must_use]
   pub fn panel(&self) -> FirstSearchPanel {
      FirstSearchPanel {
         enabled:     self.enabled(),
         source:      self.source(),
         store_error: self.error.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_source_is_accepted_only_when_the_panel_offers_it() {
      assert_eq!(clean_source(" typeahead_click ").unwrap(), "typeahead_click");
      assert_eq!(clean_source("").unwrap(), DEFAULT_SOURCE);
      assert!(clean_source("typed_query").is_ok());
      assert!(clean_source("not_a_source").is_err());
      // Never recorded from the app, so not offered.
      assert!(clean_source("hashtag_click").is_err());
      assert!(SOURCES.iter().any(|&(name, _)| name == DEFAULT_SOURCE));
   }
}
