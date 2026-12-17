//! What is done with an account X keeps refusing, set live.
//!
//! `[refusedAccounts]` in `config/teapot.toml` says how long such an account
//! rests at most, and whether one refused often enough in a row is moved to
//! the other kind of work: a working view account to search, a search
//! account to the views. An administrator changes that on
//! `/admin/stats/pacing` without a restart. What is saved there is kept in
//! Postgres and is in force over the configuration file at every start until
//! reset.
//!
//! The pool does the resting and the moving, and holds the settings in
//! force ([`SessionPool::refused_accounts`]). This keeps them in step with
//! what was saved, and puts them into words for the page.

use std::{
   env,
   fmt::Write as _,
   sync::{
      Arc,
      PoisonError,
      RwLock,
   },
   time::Duration,
};

use futures_core::future::BoxFuture;
use serde::Deserialize;
use serde_json::{
   Value,
   json,
};
use tokio::{
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::{
   api::auth::{
      RefusedCensus,
      SessionPool,
   },
   config::RefusedAccountsConfig as Settings,
   search_pacing::Store,
   types::{
      AccountPool,
      MoveTo,
   },
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS refused_account_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
";

/// How long startup waits for the saved settings before going on with the
/// configuration file's.
const START_PATIENCE: Duration = Duration::from_secs(5);

fn db_error(err: &tokio_postgres::Error) -> String {
   err.as_db_error().map_or_else(
      || "postgres: connection failed".to_owned(),
      |db| format!("postgres: {}", db.message()),
   )
}

/// Postgres-backed persistence for the saved settings.
pub struct PgStore {
   db: Mutex<Option<Client>>,
}

impl PgStore {
   #[must_use]
   pub fn new() -> Self {
      Self {
         db: Mutex::new(None),
      }
   }

   async fn connect() -> Result<Client, tokio_postgres::Error> {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
      tokio::spawn(async move {
         if connection.await.is_err() {
            tracing::warn!("postgres refused-account settings connection closed");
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
         *db = Some(Self::connect().await.map_err(|err| db_error(&err))?);
      }
      let Some(client) = db.as_ref() else {
         return Err("postgres: no connection".to_owned());
      };
      work(client).await.map_err(|err| db_error(&err))
   }
}

impl Default for PgStore {
   fn default() -> Self {
      Self::new()
   }
}

impl Store for PgStore {
   fn load(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.query_opt(
                  "SELECT body, updated_at FROM refused_account_settings WHERE id = 1",
                  &[],
               )
               .await?
               .map(|row| Ok((row.try_get::<_, Value>(0)?, row.try_get::<_, i64>(1)?)))
               .transpose()
            })
            .await
      })
   }

   fn save<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute(
                  "INSERT INTO refused_account_settings (id, body, updated_at) VALUES (1, $1, $2)
                   ON CONFLICT (id) DO UPDATE SET body = EXCLUDED.body, updated_at = \
                   EXCLUDED.updated_at",
                  &[body, &now],
               )
               .await
               .map(|_| ())
            })
            .await
      })
   }

   fn clear(&self) -> BoxFuture<'_, Result<bool, String>> {
      Box::pin(async move {
         self
            .with(async |db| {
               db.execute("DELETE FROM refused_account_settings WHERE id = 1", &[])
                  .await
                  .map(|rows| rows > 0)
            })
            .await
      })
   }
}

/// JSON submitted by the form on `/admin/stats/pacing`.
#[derive(Clone, Debug, Deserialize)]
pub struct RefusedInput {
   pub max_rest_mins:  f64,
   pub move_enabled:   bool,
   pub move_after:     f64,
   /// `search-pass`, `search`, or `off`.
   pub view_clean_to:  String,
   /// `view-clean` or `off`.
   pub search_pass_to: String,
   /// `view-clean` or `off`.
   pub search_to:      String,
   pub min_stay_hours: f64,
   pub max_per_hour:   f64,
}

/// A whole number the form sent, inside `min..=max`.
fn whole(value: f64, min: u32, max: u32, label: &str) -> Result<u32, String> {
   if !value.is_finite() || value.fract() != 0.0 || value < f64::from(min) || value > f64::from(max)
   {
      return Err(format!(
         "{label} must be a whole number between {min} and {max}."
      ));
   }
   // In range and whole, so the cast is exact.
   Ok(value as u32)
}

fn destination(value: &str, pool: &str) -> Result<MoveTo, String> {
   MoveTo::parse(value).ok_or_else(|| format!("Where a {pool} account goes is not a pool here."))
}

impl RefusedInput {
   /// The settings the form names, or what is wrong with them.
   pub fn validate(self) -> Result<Settings, String> {
      let settings = Settings {
         max_rest_mins:  whole(
            self.max_rest_mins,
            Settings::MAX_REST_MINS_MIN,
            Settings::MAX_REST_MINS_MAX,
            "The longest rest (minutes)",
         )?,
         move_enabled:   self.move_enabled,
         move_after:     whole(
            self.move_after,
            Settings::MOVE_AFTER_MIN,
            Settings::MOVE_AFTER_MAX,
            "Refusals in a row before a move",
         )?,
         view_clean_to:  destination(&self.view_clean_to, "view-clean")?,
         search_pass_to: destination(&self.search_pass_to, "search-pass")?,
         search_to:      destination(&self.search_to, "search")?,
         min_stay_hours: whole(
            self.min_stay_hours,
            Settings::MIN_STAY_HOURS_MIN,
            Settings::MIN_STAY_HOURS_MAX,
            "Hours an account stays after a move",
         )?,
         max_per_hour:   whole(
            self.max_per_hour,
            Settings::MAX_PER_HOUR_MIN,
            Settings::MAX_PER_HOUR_MAX,
            "The most accounts moved in an hour",
         )?,
      };
      settings.check()?;
      Ok(settings)
   }
}

/// A length of time in minutes, as it is said: `45 minutes`, `2 hours`,
/// `1 hour 30 minutes`.
#[must_use]
pub fn span(mins: u32) -> String {
   let plural = |count: u32, unit: &str| {
      if count == 1 {
         format!("1 {unit}")
      } else {
         format!("{count} {unit}s")
      }
   };
   match (mins / 60, mins % 60) {
      (0, mins) => plural(mins, "minute"),
      (hours, 0) => plural(hours, "hour"),
      (hours, mins) => format!("{} {}", plural(hours, "hour"), plural(mins, "minute")),
   }
}

/// The pools that are moved and where each goes, as `(from, to)`, in the
/// order the page lists them.
#[must_use]
pub fn routes(settings: &Settings) -> Vec<(&'static str, &'static str)> {
   [
      (AccountPool::View, "view-clean"),
      (AccountPool::SearchPass, "search-pass"),
      (AccountPool::Search, "search"),
   ]
   .into_iter()
   .filter_map(|(pool, name)| {
      let to = match settings.destination(pool)? {
         AccountPool::View => "view-clean",
         other => other.as_str(),
      };
      Some((name, to))
   })
   .collect()
}

/// Whether these settings move any account at all.
#[must_use]
pub fn moves(settings: &Settings) -> bool {
   !routes(settings).is_empty()
}

/// In a few words, for a badge.
#[must_use]
pub fn tally(settings: &Settings) -> String {
   let rest = format!("Rests up to {}", span(settings.max_rest_mins));
   if moves(settings) {
      format!("{rest} · moves after {}", settings.move_after)
   } else {
      format!("{rest} · no moves")
   }
}

/// What the settings come to, in a sentence or two, for the banner after a
/// save and for the page's summary line.
#[must_use]
pub fn describe(settings: &Settings) -> String {
   let mut text = format!(
      "An account X refuses a query sits it out 2 minutes, twice as long for each refusal in a \
       row, up to {}.",
      span(settings.max_rest_mins)
   );
   let routes = routes(settings);
   if routes.is_empty() {
      text.push_str(if settings.move_enabled {
         " Moving is on, but every pool is set to stay: no account is moved."
      } else {
         " No account is moved."
      });
      return text;
   }
   let _ = write!(
      text,
      " Refused {} times in a row, it is moved: {}. At most {} an hour, and not again for {}.",
      settings.move_after,
      routes
         .iter()
         .map(|(from, to)| format!("{from} to {to}"))
         .collect::<Vec<_>>()
         .join(", "),
      settings.max_per_hour,
      span(settings.min_stay_hours.saturating_mul(60)),
   );
   text
}

/// Snapshot rendered on `/admin/stats/pacing`.
#[derive(Clone, Debug)]
pub struct RefusedPanel {
   /// The settings in force.
   pub settings:    Settings,
   /// The configuration file's.
   pub file:        Settings,
   pub saved_at:    Option<i64>,
   pub store_error: Option<String>,
   /// Where the accounts X is refusing stand now.
   pub census:      RefusedCensus,
}

struct Live {
   saved_at:    Option<i64>,
   store_error: Option<String>,
}

struct Inner {
   file:     Settings,
   /// The pool holds the settings in force. Nothing here holds a second
   /// copy.
   sessions: SessionPool,
   store:    Arc<dyn Store>,
   live:     RwLock<Live>,
   changing: Mutex<()>,
}

/// Live handle on the settings, shared across routes.
#[derive(Clone)]
pub struct RefusedAccounts {
   inner: Arc<Inner>,
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

fn log(settings: &Settings, what: &str) {
   tracing::info!(
      max_rest_mins = settings.max_rest_mins,
      move_enabled = settings.move_enabled,
      move_after = settings.move_after,
      view_clean_to = settings.view_clean_to.as_str(),
      search_pass_to = settings.search_pass_to.as_str(),
      search_to = settings.search_to.as_str(),
      min_stay_hours = settings.min_stay_hours,
      max_per_hour = settings.max_per_hour,
      "{what}"
   );
}

impl RefusedAccounts {
   /// Put the configuration file's settings in force on the pool, then lay
   /// any saved Postgres override over them.
   pub async fn open(file: Settings, sessions: SessionPool) -> Self {
      let this = Self::assemble(file, sessions, Arc::new(PgStore::new()));
      if timeout(START_PATIENCE, this.restore()).await.is_err() {
         this.note_store_error("the database did not answer in time".to_owned());
      }
      this
   }

   fn assemble(file: Settings, sessions: SessionPool, store: Arc<dyn Store>) -> Self {
      sessions.set_refused_accounts(file);
      Self {
         inner: Arc::new(Inner {
            file,
            sessions,
            store,
            live: RwLock::new(Live {
               saved_at:    None,
               store_error: None,
            }),
            changing: Mutex::new(()),
         }),
      }
   }

   fn note_store_error(&self, error: String) {
      tracing::warn!(
         "the saved settings for refused accounts were not read ({error}); running on the \
          configuration file's"
      );
      self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error = Some(error);
   }

   fn settle(&self, settings: Settings, saved_at: Option<i64>) {
      self.inner.sessions.set_refused_accounts(settings);
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.saved_at = saved_at;
      live.store_error = None;
   }

   /// Read the saved settings again and put them in force.
   pub async fn restore(&self) {
      let _changing = self.inner.changing.lock().await;
      let stored = match self.inner.store.load().await {
         Ok(stored) => stored,
         Err(err) => return self.note_store_error(err),
      };
      let Some((body, saved_at)) = stored else {
         return self.settle(self.inner.file, None);
      };
      // A row is only ever written from settings that passed the check, so
      // one that does not pass it was not written by this.
      match serde_json::from_value::<Settings>(body) {
         Ok(saved) if saved.check().is_ok() => {
            log(
               &saved,
               "settings for refused accounts saved in Postgres are in force over the \
                configuration file",
            );
            self.settle(saved, Some(saved_at));
         },
         _ => {
            self.note_store_error(
               "the saved settings for refused accounts cannot be read".to_owned(),
            );
         },
      }
   }

   /// Whether the saved settings could not be read and asking again is
   /// worth it.
   #[must_use]
   pub fn unread(&self) -> bool {
      self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error
         .is_some()
   }

   #[must_use]
   pub fn panel(&self) -> RefusedPanel {
      let (saved_at, store_error) = {
         let live = self
            .inner
            .live
            .read()
            .unwrap_or_else(PoisonError::into_inner);
         (live.saved_at, live.store_error.clone())
      };
      RefusedPanel {
         settings: self.inner.sessions.refused_accounts(),
         file: self.inner.file,
         saved_at,
         store_error,
         census: self.inner.sessions.refused_census(),
      }
   }

   /// Keep `settings` in Postgres and put them in force. A rest already
   /// begun runs its length; the next refusal goes by the new settings.
   pub async fn save(&self, settings: Settings) -> Result<(), String> {
      let _changing = self.inner.changing.lock().await;
      let now = now_unix();
      let body = json!(settings);
      self.inner.store.save(&body, now).await.map_err(|err| {
         format!("Could not save the settings for refused accounts ({err}). Nothing was changed.")
      })?;
      self.settle(settings, Some(now));
      log(&settings, "settings for refused accounts updated live");
      Ok(())
   }

   /// Forget what was saved and go back to `[refusedAccounts]`.
   pub async fn use_file(&self) -> Result<bool, String> {
      let _changing = self.inner.changing.lock().await;
      let existed = self.inner.store.clear().await.map_err(|err| {
         format!("Could not clear the saved settings for refused accounts ({err}).")
      })?;
      self.settle(self.inner.file, None);
      log(
         &self.inner.file,
         "settings for refused accounts reset to the configuration file",
      );
      Ok(existed)
   }
}

#[cfg(test)]
pub(crate) mod tests {
   use super::*;
   use crate::search_pacing::tests::MemStore;

   /// A controller over an in-memory store, and the pool it sets.
   pub(crate) fn rig(
      store: MemStore,
      file: Settings,
   ) -> (RefusedAccounts, Arc<MemStore>, SessionPool) {
      let store = Arc::new(store);
      let pool = SessionPool::empty_for_pacing_tests();
      let controller =
         RefusedAccounts::assemble(file, pool.clone(), Arc::clone(&store) as Arc<dyn Store>);
      (controller, store, pool)
   }

   /// What the form sends for `settings`.
   pub(crate) fn form(settings: &Settings) -> Value {
      json!({
         "max_rest_mins": settings.max_rest_mins,
         "move_enabled": settings.move_enabled,
         "move_after": settings.move_after,
         "view_clean_to": settings.view_clean_to.as_str(),
         "search_pass_to": settings.search_pass_to.as_str(),
         "search_to": settings.search_to.as_str(),
         "min_stay_hours": settings.min_stay_hours,
         "max_per_hour": settings.max_per_hour,
      })
   }

   fn chosen() -> Settings {
      Settings {
         max_rest_mins:  240,
         move_enabled:   true,
         move_after:     4,
         view_clean_to:  MoveTo::Search,
         search_pass_to: MoveTo::Off,
         search_to:      MoveTo::ViewClean,
         min_stay_hours: 24,
         max_per_hour:   10,
      }
   }

   #[tokio::test]
   async fn the_file_is_in_force_until_settings_are_saved_and_again_after_a_reset() {
      // Before anything is set a pool rests as it always did, and moves
      // nothing.
      assert_eq!(
         SessionPool::empty_for_pacing_tests().refused_accounts(),
         Settings::unchanged()
      );
      let (controller, store, pool) = rig(MemStore::default(), Settings::default());
      assert_eq!(pool.refused_accounts(), Settings::default());
      controller.restore().await;
      assert_eq!(pool.refused_accounts(), Settings::default());
      let panel = controller.panel();
      assert_eq!(panel.settings, Settings::default());
      assert_eq!(panel.file, Settings::default());
      assert!(panel.saved_at.is_none() && panel.store_error.is_none());
      assert_eq!(panel.census.pools.len(), 5);

      controller.save(chosen()).await.unwrap();
      // The pool goes by the new settings at the next refusal.
      assert_eq!(pool.refused_accounts(), chosen());
      assert_eq!(controller.panel().settings, chosen());
      assert!(controller.panel().saved_at.is_some());
      // Kept as the configuration file spells them.
      let (body, _) = store.row().unwrap();
      assert_eq!(
         body,
         json!({
            "maxRestMins": 240,
            "moveEnabled": true,
            "moveAfter": 4,
            "viewCleanTo": "search",
            "searchPassTo": "off",
            "searchTo": "view-clean",
            "minStayHours": 24,
            "maxMovesPerHour": 10,
         })
      );

      assert!(controller.use_file().await.unwrap());
      assert_eq!(pool.refused_accounts(), Settings::default());
      assert!(controller.panel().saved_at.is_none());
      assert!(store.row().is_none());
      // Nothing was saved any more, and saying so is not an error.
      assert!(!controller.use_file().await.unwrap());
   }

   #[tokio::test]
   async fn a_restart_reads_the_saved_settings_over_the_file() {
      let store = MemStore::holding(json!(chosen()), 1_800_000_000);
      let file = Settings {
         max_rest_mins: 60,
         ..Settings::default()
      };
      let (controller, _, pool) = rig(store, file);
      // Until the store is read, the file's settings are in force.
      assert_eq!(pool.refused_accounts(), file);
      controller.restore().await;
      assert_eq!(pool.refused_accounts(), chosen());
      let panel = controller.panel();
      assert_eq!(panel.saved_at, Some(1_800_000_000));
      assert_eq!(panel.file, file);
      assert!(!controller.unread());

      // A row saved before a setting existed reads with that one's default.
      let store = MemStore::holding(json!({ "maxRestMins": 30, "moveEnabled": false }), 7);
      let (controller, _, pool) = rig(store, Settings::default());
      controller.restore().await;
      assert!(!controller.unread());
      assert_eq!(pool.refused_accounts(), Settings {
         max_rest_mins: 30,
         move_enabled: false,
         ..Settings::default()
      });
   }

   #[tokio::test]
   async fn a_store_that_fails_changes_nothing_and_says_so() {
      let (controller, store, pool) = rig(MemStore::default(), Settings::default());
      store.fail(true);

      controller.restore().await;
      assert!(controller.unread());
      assert_eq!(pool.refused_accounts(), Settings::default());

      let refused = controller.save(chosen()).await.unwrap_err();
      assert!(refused.contains("Nothing was changed"), "{refused}");
      assert_eq!(pool.refused_accounts(), Settings::default());
      controller.use_file().await.unwrap_err();

      // Asked again once the store is back, the error is gone.
      store.fail(false);
      controller.restore().await;
      assert!(!controller.unread());
      controller.save(chosen()).await.unwrap();
      assert_eq!(pool.refused_accounts(), chosen());
   }

   /// A saved row that is not these settings, or that names numbers no form
   /// here would have let through, is not put in force.
   #[tokio::test]
   async fn a_saved_body_that_cannot_be_read_leaves_the_file_in_force() {
      for body in [
         json!({ "maxRestMins": "long" }),
         json!({ "viewCleanTo": "everywhere" }),
         json!({ "maxRestMins": 5 }),
         json!({ "moveEnabled": true, "moveAfter": 0 }),
         json!({ "searchPassTo": "search" }),
      ] {
         let (controller, _, pool) = rig(MemStore::holding(body.clone(), 9), Settings::default());
         controller.restore().await;
         assert!(controller.unread(), "{body}");
         assert_eq!(pool.refused_accounts(), Settings::default(), "{body}");
      }
   }

   #[test]
   fn the_form_is_checked_before_anything_is_saved() {
      let input = |body: Value| serde_json::from_value::<RefusedInput>(body).unwrap();
      assert_eq!(input(form(&chosen())).validate().unwrap(), chosen());
      assert_eq!(
         input(form(&Settings::default())).validate().unwrap(),
         Settings::default()
      );

      let wrong = |field: &str, value: Value| {
         let mut body = form(&chosen());
         body[field] = value;
         input(body).validate().unwrap_err()
      };
      for (field, value, says) in [
         ("max_rest_mins", json!(14), "between 15 and 1440"),
         ("max_rest_mins", json!(1_441), "between 15 and 1440"),
         ("max_rest_mins", json!(60.5), "whole number"),
         ("move_after", json!(1), "between 2 and 20"),
         ("move_after", json!(21), "between 2 and 20"),
         ("min_stay_hours", json!(0), "between 1 and 168"),
         ("max_per_hour", json!(0), "between 1 and 1000"),
         ("max_per_hour", json!(-3), "between 1 and 1000"),
         ("view_clean_to", json!("view-pass"), "view-clean account"),
         ("search_to", json!("nowhere"), "search account"),
         // A pool is sent to the other kind of work, or stays.
         (
            "view_clean_to",
            json!("view-clean"),
            "search-pass or search",
         ),
         ("search_pass_to", json!("search"), "view-clean"),
      ] {
         let refused = wrong(field, value.clone());
         assert!(refused.contains(says), "{field} = {value}: {refused}");
      }
      // A form with a field missing is not the form.
      let mut partial = form(&chosen());
      partial.as_object_mut().unwrap().remove("max_per_hour");
      assert!(serde_json::from_value::<RefusedInput>(partial).is_err());
   }

   /// The form is collected by `admin-stats.js` and read by [`RefusedInput`].
   /// The script is held to the names this side reads, and to the paths
   /// the routes answer on.
   #[test]
   fn the_page_script_sends_the_form_under_the_names_it_is_read_by() {
      let script = include_str!("../public/js/admin-stats.js");
      let sent = form(&Settings::default());
      for name in sent.as_object().unwrap().keys() {
         assert!(
            script.contains(&format!("'{name}'")) || script.contains(&format!("settings.{name} =")),
            "admin-stats.js does not send {name}"
         );
         assert!(
            name == "move_enabled" || script.contains(&format!("'{name}'")),
            "admin-stats.js does not read {name} from the form"
         );
      }
      assert!(script.contains("[data-refused=\"move_enabled\"]"));
      for path in [
         "/admin/stats/pacing/refused/settings",
         "/admin/stats/pacing/refused/reset",
      ] {
         assert!(
            script.contains(path),
            "admin-stats.js does not post to {path}"
         );
      }
   }

   #[test]
   fn the_settings_are_put_into_words() {
      assert_eq!(span(45), "45 minutes");
      assert_eq!(span(1), "1 minute");
      assert_eq!(span(60), "1 hour");
      assert_eq!(span(120), "2 hours");
      assert_eq!(span(90), "1 hour 30 minutes");
      assert_eq!(span(1_440), "24 hours");

      let on = Settings::default();
      let off = Settings {
         move_enabled: false,
         ..on
      };
      assert!(!moves(&off));
      assert_eq!(
         describe(&off),
         "An account X refuses a query sits it out 2 minutes, twice as long for each refusal in a \
          row, up to 2 hours. No account is moved."
      );
      assert_eq!(tally(&off), "Rests up to 2 hours · no moves");

      assert!(moves(&on));
      assert_eq!(routes(&on), [
         ("view-clean", "search-pass"),
         ("search-pass", "view-clean"),
         ("search", "view-clean"),
      ]);
      assert_eq!(
         describe(&on),
         "An account X refuses a query sits it out 2 minutes, twice as long for each refusal in a \
          row, up to 2 hours. Refused 6 times in a row, it is moved: view-clean to search-pass, \
          search-pass to view-clean, search to view-clean. At most 30 an hour, and not again for \
          12 hours."
      );
      assert_eq!(tally(&on), "Rests up to 2 hours · moves after 6");

      assert_eq!(routes(&chosen()), [
         ("view-clean", "search"),
         ("search", "view-clean")
      ]);
      // Switched on with nowhere to go is said for what it is.
      let nowhere = Settings {
         view_clean_to: MoveTo::Off,
         search_pass_to: MoveTo::Off,
         search_to: MoveTo::Off,
         ..on
      };
      assert!(!moves(&nowhere));
      assert!(describe(&nowhere).ends_with("every pool is set to stay: no account is moved."));
      assert_eq!(tally(&nowhere), "Rests up to 2 hours · no moves");
   }
}
