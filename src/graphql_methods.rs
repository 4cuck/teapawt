//! The verb each GraphQL query goes out as, chosen live.
//!
//! `[graphqlMethods]` in `config/teapot.toml` names the queries cookie
//! sessions send as a `POST` and the ones they send both ways; every other
//! one goes out as a `GET`. An administrator changes that on
//! `/admin/stats/pacing` without a restart. What is saved there is kept in
//! Postgres and is in force over the configuration file at every start until
//! reset.
//!
//! The same row keeps which of X's clients calls go out as ([`SendAs`]): the
//! web client, whose verbs these are, or X's Android app, for searches or for
//! everything it can ask. And it keeps what a raw search is given
//! ([`RawSearches`]). The choices are saved apart, so that going back to the
//! web client finds the verbs as they were.
//!
//! The request path does not come here: it reads all three from
//! [`RequestMethods`], which this keeps in step. What the choice costs and
//! buys at X is written up in [`crate::api::methods`].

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
use serde::{
   Deserialize,
   Serialize,
};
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
   api::methods::{
      OPERATIONS,
      RawSearches,
      RequestMethods,
      SHARED_POST_WINDOW,
      SendAs,
      Verb,
      Verbs,
   },
   config::GraphqlMethodsConfig,
   search_pacing::Store,
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS graphql_method_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
";

/// How long startup waits for the saved choice before going on with the
/// configuration file's.
const START_PATIENCE: Duration = Duration::from_secs(5);

/// How much of a name nobody recognises is repeated back to its sender.
const ECHO_CHARS: usize = 60;

fn db_error(err: &tokio_postgres::Error) -> String {
   err.as_db_error().map_or_else(
      || "postgres: connection failed".to_owned(),
      |db| format!("postgres: {}", db.message()),
   )
}

/// Postgres-backed persistence for the chosen verbs.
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
            tracing::warn!("postgres GraphQL method settings connection closed");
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
                  "SELECT body, updated_at FROM graphql_method_settings WHERE id = 1",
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
                  "INSERT INTO graphql_method_settings (id, body, updated_at) VALUES (1, $1, $2)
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
               db.execute("DELETE FROM graphql_method_settings WHERE id = 1", &[])
                  .await
                  .map(|rows| rows > 0)
            })
            .await
      })
   }
}

/// What is kept in Postgres: the names, so a build that lists its operations
/// in another order, or lists more of them, reads the same choice. A row
/// saved before a query could go out both ways has only `post`.
///
/// What was not saved here is left out, and is the configuration file's.
#[derive(Serialize, Deserialize)]
struct Saved {
   #[serde(default, skip_serializing_if = "Option::is_none")]
   post:         Option<Vec<String>>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   both:         Option<Vec<String>>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   send_as:      Option<SendAs>,
   #[serde(default, skip_serializing_if = "Option::is_none")]
   raw_searches: Option<RawSearches>,
}

/// The choices that were saved here. One that is `None` was not, and is the
/// configuration file's.
#[derive(Clone, Copy, Default)]
struct Choices {
   /// The verbs, and when they were saved.
   verbs:   Option<(Verbs, i64)>,
   send_as: Option<SendAs>,
   raw:     Option<RawSearches>,
}

impl Saved {
   fn of(chosen: Choices) -> Self {
      let names = |verb| {
         chosen.verbs.map(|(verbs, _)| {
            verbs
               .names(verb)
               .into_iter()
               .map(str::to_owned)
               .collect::<Vec<_>>()
         })
      };
      Self {
         post:         names(Verb::Post),
         both:         names(Verb::Both),
         send_as:      chosen.send_as,
         raw_searches: chosen.raw,
      }
   }
}

/// JSON sent by the buttons that choose the client on `/admin/stats/pacing`.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct SendAsInput {
   #[serde(rename = "sendAs")]
   pub send_as: SendAs,
}

/// What the choice of client comes to, in a sentence or two, for the banner
/// after it is made and for its card.
#[must_use]
pub const fn describe_client(send_as: SendAs) -> &'static str {
   match send_as {
      SendAs::Web => "Every call goes out as X's web client.",
      SendAs::AndroidSearch => {
         "Searches go out as X's Android app. Profiles, posts and everything else go out as the \
          web client."
      },
      SendAs::Android => {
         "Searches, profiles, posts and reposters go out as X's Android app. What it is not asked \
          here goes out as the web client: follower lists, lists, communities, Explore's first page, articles, \
          Spaces and broadcasts."
      },
   }
}

/// JSON sent by the buttons that choose what raw searches are given.
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct RawSearchesInput {
   #[serde(rename = "rawSearches")]
   pub raw_searches: RawSearches,
}

/// What the choice for raw searches comes to while calls go out as `send_as`,
/// for the banner after it is made and for its card.
#[must_use]
pub fn describe_raw(raw: RawSearches, send_as: SendAs) -> &'static str {
   match (raw, send_as.covers("SearchTimeline")) {
      (RawSearches::Web, true) => {
         "Raw searches go out as X's web client while the other searches go out as its Android \
          app. They are answered with X's exact bytes."
      },
      (RawSearches::Same, true) => {
         "Raw searches go out as X's Android app, like the other searches. The answer has the web \
          client's shape, without a few fields X does not give the app, such as picture sizes."
      },
      (RawSearches::Web | RawSearches::Same, false) => {
         "Raw searches go out as X's web client, like the other searches, and are answered with \
          X's exact bytes."
      },
      (RawSearches::Off, _) => {
         "Raw searches are refused, and X is not asked. The API tells the caller to leave format \
          out."
      },
   }
}

/// JSON submitted by the form on `/admin/stats/pacing`.
#[derive(Clone, Debug, Deserialize)]
pub struct MethodsInput {
   /// Names of the operations to send as a `POST`.
   pub post: Vec<String>,
   /// Names of the operations to send both ways. Every operation on
   /// neither list goes out as a `GET`.
   #[serde(default)]
   pub both: Vec<String>,
}

impl MethodsInput {
   /// The choice the form names. A name that is no operation here is refused
   /// rather than dropped: the form offers only the ones there are, so
   /// anything else is a mistake its sender should hear about.
   pub fn validate(self) -> Result<Verbs, String> {
      let (verbs, unknown) = Verbs::from_names(&self.post, &self.both);
      unknown.first().map_or(Ok(verbs), |name| {
         let shown: String = name.chars().take(ECHO_CHARS).collect();
         Err(format!(
            "\"{shown}\" is not a GraphQL operation this site sends."
         ))
      })
   }
}

/// How many names a sentence spells out before it gives the count alone.
const NAMED: usize = 6;

/// How many queries go out each way, in a few words, for a badge.
#[must_use]
pub fn tally(verbs: Verbs) -> String {
   let total = OPERATIONS.len();
   for (verb, all) in [
      (Verb::Get, "All queries GET"),
      (Verb::Post, "All queries POST"),
      (Verb::Both, "All queries both ways"),
   ] {
      if verbs.count(verb) == total {
         return all.to_owned();
      }
   }
   [
      (Verb::Post, "POST"),
      (Verb::Both, "both ways"),
      (Verb::Get, "GET"),
   ]
   .into_iter()
   .filter(|&(verb, _)| verbs.count(verb) > 0)
   .map(|(verb, label)| format!("{} {label}", verbs.count(verb)))
   .collect::<Vec<_>>()
   .join(" · ")
}

/// What the choice comes to, in a sentence or two, for the banner after a
/// save and for the page's summary line. `admin-stats.js` says the same of
/// a choice that is not saved yet, in the same words.
#[must_use]
pub fn describe(verbs: Verbs) -> String {
   let total = OPERATIONS.len();
   let (post, both) = (verbs.count(Verb::Post), verbs.count(Verb::Both));
   let get = verbs.count(Verb::Get);
   let mut text = if get == total {
      format!("All {total} queries go out as GET.")
   } else if post == total {
      format!("All {total} queries go out as POST.")
   } else if both == total {
      format!("All {total} queries go out both ways, as POST and as GET in turn.")
   } else {
      let parts: Vec<String> = [(post, "as POST"), (both, "both ways"), (get, "as GET")]
         .into_iter()
         .filter(|&(count, _)| count > 0)
         .map(|(count, way)| format!("{count} {way}"))
         .collect();
      let mut text = format!("{total} queries: {}.", parts.join(", "));
      for (verb, label) in [(Verb::Post, "POST"), (Verb::Both, "Both ways")] {
         let count = verbs.count(verb);
         if count > 0 && count <= NAMED {
            let _ = write!(text, " {label}: {}.", verbs.names(verb).join(", "));
         }
      }
      text
   };
   let sharing = verbs.sharing_a_window();
   if sharing > 1 {
      let alone = verbs.only_on_the_shared_window();
      let _ = write!(
         text,
         " {sharing} queries draw their POSTs from the one window of {SHARED_POST_WINDOW} per \
          account per 15 minutes"
      );
      if alone == 0 {
         text.push_str(", and go on as GET once it is spent.");
      } else if alone == sharing {
         text.push_str(", and have no other way out once it is spent.");
      } else {
         let have = if alone == 1 { "has" } else { "have" };
         let _ = write!(
            text,
            "; {alone} of them {have} no other way out once it is spent."
         );
      }
   }
   text
}

/// Snapshot rendered on `/admin/stats/pacing`.
#[derive(Clone, Debug)]
pub struct MethodsPanel {
   /// The client calls go out as.
   pub send_as:      SendAs,
   /// The configuration file's choice of it, where another was saved here.
   pub file_send_as: Option<SendAs>,
   /// What a raw search is given.
   pub raw:          RawSearches,
   /// The configuration file's choice of it, where another was saved here.
   pub file_raw:     Option<RawSearches>,
   /// The verbs in force.
   pub verbs:        Verbs,
   /// The configuration file's.
   pub file:         Verbs,
   /// Names the configuration file lists that are no operation here.
   pub file_unknown: Vec<String>,
   pub saved_at:     Option<i64>,
   pub store_error:  Option<String>,
}

struct Live {
   /// When the verbs in force were saved, if they were.
   saved_at:      Option<i64>,
   /// Whether the client in force was.
   send_as_saved: bool,
   /// Whether what raw searches are given was.
   raw_saved:     bool,
   store_error:   Option<String>,
}

struct Inner {
   file:         Verbs,
   file_send_as: SendAs,
   file_raw:     RawSearches,
   file_unknown: Vec<String>,
   /// The verbs the request path reads. It is the one copy of the choice in
   /// force: nothing here holds a second.
   methods:      RequestMethods,
   store:        Arc<dyn Store>,
   live:         RwLock<Live>,
   changing:     Mutex<()>,
}

/// Live handle on the verbs, shared across routes and kept in step with the
/// API client's [`RequestMethods`].
#[derive(Clone)]
pub struct GraphqlMethods {
   inner: Arc<Inner>,
}

fn now_unix() -> i64 {
   time::OffsetDateTime::now_utc().unix_timestamp()
}

impl GraphqlMethods {
   /// Put the configuration file's choice in force on `methods`, then lay
   /// any saved Postgres override over it.
   pub async fn open(file: &GraphqlMethodsConfig, methods: RequestMethods) -> Self {
      let this = Self::assemble(file, methods, Arc::new(PgStore::new()));
      if timeout(START_PATIENCE, this.restore()).await.is_err() {
         this.note_store_error("the database did not answer in time".to_owned());
      }
      this
   }

   fn assemble(
      file: &GraphqlMethodsConfig,
      methods: RequestMethods,
      store: Arc<dyn Store>,
   ) -> Self {
      let file_unknown = file.unknown();
      if !file_unknown.is_empty() {
         tracing::warn!(
            names = %file_unknown.join(", "),
            "[graphqlMethods] names operations this build does not send; they are ignored"
         );
      }
      let (file, file_send_as, file_raw) = (file.verbs(), file.send_as, file.raw_searches);
      methods.set(file);
      methods.set_send_as(file_send_as);
      methods.set_raw_searches(file_raw);
      Self {
         inner: Arc::new(Inner {
            file,
            file_send_as,
            file_raw,
            file_unknown,
            methods,
            store,
            live: RwLock::new(Live {
               saved_at:      None,
               send_as_saved: false,
               raw_saved:     false,
               store_error:   None,
            }),
            changing: Mutex::new(()),
         }),
      }
   }

   fn note_store_error(&self, error: String) {
      tracing::warn!(
         "the saved GraphQL request methods were not read ({error}); running on the configuration \
          file's"
      );
      self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error = Some(error);
   }

   /// Put the saved choices in force, and the configuration file's where none
   /// was saved.
   fn settle(&self, chosen: Choices) {
      let inner = &self.inner;
      inner
         .methods
         .set(chosen.verbs.map_or(inner.file, |(verbs, _)| verbs));
      inner
         .methods
         .set_send_as(chosen.send_as.unwrap_or(inner.file_send_as));
      inner
         .methods
         .set_raw_searches(chosen.raw.unwrap_or(inner.file_raw));
      let mut live = inner.live.write().unwrap_or_else(PoisonError::into_inner);
      live.saved_at = chosen.verbs.map(|(_, at)| at);
      live.send_as_saved = chosen.send_as.is_some();
      live.raw_saved = chosen.raw.is_some();
      live.store_error = None;
   }

   /// What is in force and was saved here, as [`Self::settle`] takes it.
   fn saved(&self) -> Choices {
      let live = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let methods = &self.inner.methods;
      Choices {
         verbs:   live.saved_at.map(|at| (methods.current(), at)),
         send_as: live.send_as_saved.then(|| methods.send_as()),
         raw:     live.raw_saved.then(|| methods.raw_searches()),
      }
   }

   /// Keep the choices in Postgres and put them in force.
   async fn keep(&self, chosen: Choices) -> Result<(), String> {
      let body = json!(Saved::of(chosen));
      self.inner.store.save(&body, now_unix()).await?;
      self.settle(chosen);
      Ok(())
   }

   /// Read the saved choice again and put it in force.
   pub async fn restore(&self) {
      let _changing = self.inner.changing.lock().await;
      let stored = match self.inner.store.load().await {
         Ok(stored) => stored,
         Err(err) => return self.note_store_error(err),
      };
      let Some((body, saved_at)) = stored else {
         return self.settle(Choices::default());
      };
      match serde_json::from_value::<Saved>(body) {
         Ok(saved) => {
            if let Some(send_as) = saved.send_as {
               tracing::info!(
                  client = send_as.label(),
                  "the client calls go out as was saved in Postgres"
               );
            }
            if let Some(raw) = saved.raw_searches {
               tracing::info!(
                  raw = raw.label(),
                  "what raw searches are given was saved in Postgres"
               );
            }
            let chosen = Choices {
               verbs:   None,
               send_as: saved.send_as,
               raw:     saved.raw_searches,
            };
            let Some(post) = saved.post else {
               return self.settle(chosen);
            };
            let (verbs, unknown) = Verbs::from_names(&post, &saved.both.unwrap_or_default());
            if !unknown.is_empty() {
               // Saved by a build that sent them. Nothing sends them now.
               tracing::info!(
                  names = %unknown.join(", "),
                  "the saved GraphQL request methods name operations this build does not send"
               );
            }
            tracing::info!(
               post = %verbs.names(Verb::Post).join(", "),
               both = %verbs.names(Verb::Both).join(", "),
               "GraphQL request methods saved in Postgres are in force over the configuration file"
            );
            self.settle(Choices {
               verbs: Some((verbs, saved_at)),
               ..chosen
            });
         },
         Err(_) => {
            self.note_store_error("the saved GraphQL request methods cannot be read".to_owned());
         },
      }
   }

   /// Whether the saved choice could not be read and asking again is worth it.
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
   pub fn panel(&self) -> MethodsPanel {
      let live = self
         .inner
         .live
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      MethodsPanel {
         send_as:      self.inner.methods.send_as(),
         file_send_as: live.send_as_saved.then_some(self.inner.file_send_as),
         raw:          self.inner.methods.raw_searches(),
         file_raw:     live.raw_saved.then_some(self.inner.file_raw),
         verbs:        self.inner.methods.current(),
         file:         self.inner.file,
         file_unknown: self.inner.file_unknown.clone(),
         saved_at:     live.saved_at,
         store_error:  live.store_error.clone(),
      }
   }

   /// Keep `verbs` in Postgres and put them in force. Requests already on
   /// their way keep the verb they left with; the next one reads the new
   /// choice.
   pub async fn save(&self, verbs: Verbs) -> Result<(), String> {
      let _changing = self.inner.changing.lock().await;
      self
         .keep(Choices {
            verbs: Some((verbs, now_unix())),
            ..self.saved()
         })
         .await
         .map_err(|err| {
            format!("Could not save the GraphQL request methods ({err}). Nothing was changed.")
         })?;
      tracing::info!(
         post = %verbs.names(Verb::Post).join(", "),
         both = %verbs.names(Verb::Both).join(", "),
         "GraphQL request methods updated live"
      );
      Ok(())
   }

   /// Keep in Postgres which client calls go out as, and put it in force.
   /// Calls already on their way end as they began; the next one goes out as
   /// this. The verbs stay what they are.
   pub async fn save_send_as(&self, send_as: SendAs) -> Result<(), String> {
      let _changing = self.inner.changing.lock().await;
      self
         .keep(Choices {
            send_as: Some(send_as),
            ..self.saved()
         })
         .await
         .map_err(|err| format!("Could not save the client ({err}). Nothing was changed."))?;
      tracing::info!(
         client = send_as.label(),
         "the client calls go out as was changed"
      );
      Ok(())
   }

   /// Keep in Postgres what raw searches are given, and put it in force from
   /// the next one on.
   pub async fn save_raw_searches(&self, raw: RawSearches) -> Result<(), String> {
      let _changing = self.inner.changing.lock().await;
      self
         .keep(Choices {
            raw: Some(raw),
            ..self.saved()
         })
         .await
         .map_err(|err| {
            format!("Could not save what raw searches are given ({err}). Nothing was changed.")
         })?;
      tracing::info!(raw = raw.label(), "what raw searches are given was changed");
      Ok(())
   }

   /// Forget the verbs that were saved and go back to `[graphqlMethods]`. The
   /// client calls go out as, and what raw searches are given, stay what they
   /// are.
   pub async fn use_file(&self) -> Result<bool, String> {
      let _changing = self.inner.changing.lock().await;
      let saved = self.saved();
      let rest = Choices {
         verbs: None,
         ..saved
      };
      let kept = if rest.send_as.is_some() || rest.raw.is_some() {
         self.keep(rest).await.map(|()| saved.verbs.is_some())
      } else {
         self.inner.store.clear().await
      };
      let existed = kept
         .map_err(|err| format!("Could not clear the saved GraphQL request methods ({err})."))?;
      self.settle(rest);
      tracing::info!("GraphQL request methods reset to the configuration file");
      Ok(existed)
   }
}

#[cfg(test)]
pub(crate) mod tests {
   use super::*;
   use crate::search_pacing::tests::MemStore;

   fn owned(names: &[&str]) -> Vec<String> {
      names.iter().map(|name| (*name).to_owned()).collect()
   }

   /// `[graphqlMethods]` with these names under `post` and none under `both`.
   pub(crate) fn file(post: &[&str]) -> GraphqlMethodsConfig {
      GraphqlMethodsConfig {
         post: owned(post),
         ..GraphqlMethodsConfig::default()
      }
   }

   /// A controller over an in-memory store, and the verbs the API client
   /// would be reading.
   pub(crate) fn rig(
      store: MemStore,
      file: &GraphqlMethodsConfig,
   ) -> (GraphqlMethods, Arc<MemStore>, RequestMethods) {
      let store = Arc::new(store);
      // Whatever the client held before, the file's choice replaces it.
      let methods = RequestMethods::new(Verbs::all(Verb::Both));
      let controller =
         GraphqlMethods::assemble(file, methods.clone(), Arc::clone(&store) as Arc<dyn Store>);
      (controller, store, methods)
   }

   /// These queries as a `POST`, these both ways, and the rest as a `GET`.
   pub(crate) fn verbs(post: &[&str], both: &[&str]) -> Verbs {
      let (verbs, unknown) = Verbs::from_names(post, both);
      assert!(unknown.is_empty(), "{unknown:?}");
      verbs
   }

   /// Which client calls go out as is a choice of its own: the verbs are what
   /// they were when it is made, and it is what it was when they are saved or
   /// forgotten. A start finds both.
   #[tokio::test]
   async fn the_client_is_chosen_apart_from_the_verbs_and_kept_with_them() {
      let config = GraphqlMethodsConfig {
         send_as: SendAs::AndroidSearch,
         ..file(&["TweetDetail"])
      };
      let (controller, store, methods) = rig(MemStore::default(), &config);
      controller.restore().await;
      assert_eq!(methods.send_as(), SendAs::AndroidSearch);
      assert_eq!(controller.panel().file_send_as, None);

      // Saved alone, it leaves the verbs the file's: the row has none.
      controller.save_send_as(SendAs::Android).await.unwrap();
      assert_eq!(methods.send_as(), SendAs::Android);
      assert_eq!(methods.current(), config.verbs());
      assert_eq!(store.row().unwrap().0, json!({ "send_as": "android" }));
      let panel = controller.panel();
      assert_eq!(panel.file_send_as, Some(SendAs::AndroidSearch));
      assert!(panel.saved_at.is_none());

      let chosen = verbs(&["Retweeters"], &[]);
      controller.save(chosen).await.unwrap();
      assert_eq!(methods.send_as(), SendAs::Android);
      controller.save_send_as(SendAs::Web).await.unwrap();
      assert_eq!(methods.current(), chosen);
      let (body, _) = store.row().unwrap();
      assert_eq!(
         body,
         json!({ "post": ["Retweeters"], "both": [], "send_as": "web" })
      );

      // The next start reads both back, over a file that says otherwise.
      let (later, _, read) = rig(MemStore::holding(body, 7), &config);
      assert_eq!(read.send_as(), SendAs::AndroidSearch);
      later.restore().await;
      assert_eq!((read.send_as(), read.current()), (SendAs::Web, chosen));
      assert!(later.panel().saved_at.is_some());

      // Forgetting the verbs forgets the verbs.
      assert!(later.use_file().await.unwrap());
      assert_eq!(
         (read.send_as(), read.current()),
         (SendAs::Web, config.verbs())
      );
      assert!(!later.use_file().await.unwrap());
      later.restore().await;
      assert_eq!(
         (read.send_as(), read.current()),
         (SendAs::Web, config.verbs())
      );
   }

   /// What raw searches are given is kept beside the other two, and neither
   /// changing nor forgetting one of them changes it.
   #[tokio::test]
   async fn what_raw_searches_are_given_is_kept_apart_from_the_rest() {
      let config = GraphqlMethodsConfig {
         raw_searches: RawSearches::Same,
         ..file(&["TweetDetail"])
      };
      let (controller, store, methods) = rig(MemStore::default(), &config);
      controller.restore().await;
      assert_eq!(methods.raw_searches(), RawSearches::Same);
      assert_eq!(controller.panel().file_raw, None);

      controller
         .save_raw_searches(RawSearches::Off)
         .await
         .unwrap();
      assert_eq!(methods.raw_searches(), RawSearches::Off);
      assert_eq!(store.row().unwrap().0, json!({ "raw_searches": "off" }));
      let panel = controller.panel();
      assert_eq!(panel.raw, RawSearches::Off);
      assert_eq!(panel.file_raw, Some(RawSearches::Same));

      controller.save_send_as(SendAs::Android).await.unwrap();
      controller.save(verbs(&["Retweeters"], &[])).await.unwrap();
      assert!(controller.use_file().await.unwrap());
      assert_eq!(methods.raw_searches(), RawSearches::Off);
      let (body, _) = store.row().unwrap();
      assert_eq!(body, json!({ "send_as": "android", "raw_searches": "off" }));

      // The next start reads it back, over a file that says otherwise.
      let (later, _, read) = rig(MemStore::holding(body, 7), &config);
      assert_eq!(read.raw_searches(), RawSearches::Same);
      later.restore().await;
      assert_eq!(
         (read.raw_searches(), read.send_as()),
         (RawSearches::Off, SendAs::Android)
      );
      // And a row saved before there was a choice leaves it to the file.
      let old = MemStore::holding(json!({ "send_as": "android" }), 7);
      let (older, _, read) = rig(old, &config);
      older.restore().await;
      assert_eq!(read.raw_searches(), RawSearches::Same);
   }

   #[tokio::test]
   async fn the_file_is_in_force_until_a_choice_is_saved_and_again_after_a_reset() {
      let (controller, store, methods) = rig(MemStore::default(), &GraphqlMethodsConfig::default());
      controller.restore().await;
      assert_eq!(methods.current(), Verbs::defaults());
      assert_eq!(methods.verb("ListLatestTweetsTimeline"), Verb::Post);
      assert_eq!(methods.verb("TweetDetail"), Verb::Get);
      let panel = controller.panel();
      assert_eq!(panel.verbs, Verbs::defaults());
      assert_eq!(panel.file, Verbs::defaults());
      assert!(panel.saved_at.is_none());
      assert!(panel.store_error.is_none());

      let chosen = verbs(&["TweetDetail", "UserResultByIdQuery"], &["Retweeters"]);
      controller.save(chosen).await.unwrap();
      // The request path reads the new choice at once.
      assert_eq!(methods.verb("TweetDetail"), Verb::Post);
      assert_eq!(methods.verb("UserResultByIdQuery"), Verb::Post);
      assert_eq!(methods.verb("Retweeters"), Verb::Both);
      assert_eq!(methods.verb("ListLatestTweetsTimeline"), Verb::Get);
      assert_eq!(controller.panel().verbs, chosen);
      assert!(controller.panel().saved_at.is_some());
      // Names are what is kept, in the order the operations are listed.
      let (body, _) = store.row().unwrap();
      assert_eq!(
         body,
         json!({ "post": ["UserResultByIdQuery", "TweetDetail"], "both": ["Retweeters"] })
      );

      assert!(controller.use_file().await.unwrap());
      assert_eq!(methods.current(), Verbs::defaults());
      assert!(controller.panel().saved_at.is_none());
      assert!(store.row().is_none());
      // Nothing was saved any more, and saying so is not an error.
      assert!(!controller.use_file().await.unwrap());
   }

   #[tokio::test]
   async fn a_restart_reads_the_saved_choice_over_the_file() {
      let store = MemStore::holding(
         json!({
            "post": ["Followers", "RetiredQuery", "TweetDetail"],
            "both": ["Retweeters", "AlsoRetired"],
         }),
         1_800_000_000,
      );
      let (controller, _, methods) = rig(store, &file(&["ListLatestTweetsTimeline"]));
      // Until the store is read, the file's choice is in force.
      assert_eq!(methods.current(), Verbs::defaults());
      controller.restore().await;
      // An operation a later build no longer sends is left out, not fatal.
      assert_eq!(
         methods.current(),
         verbs(&["Followers", "TweetDetail"], &["Retweeters"])
      );
      let panel = controller.panel();
      assert_eq!(panel.saved_at, Some(1_800_000_000));
      assert_eq!(panel.file, Verbs::defaults());
      assert!(!controller.unread());
   }

   /// What was saved before a query could go out both ways names only the
   /// `POST`s. It still reads, as it did: nothing goes out both ways.
   #[tokio::test]
   async fn a_choice_saved_before_both_ways_existed_is_still_read() {
      let every: Vec<&str> = OPERATIONS.iter().map(|operation| operation.name).collect();
      let store = MemStore::holding(json!({ "post": every }), 7);
      let (controller, _, methods) = rig(store, &GraphqlMethodsConfig::default());
      controller.restore().await;
      assert!(!controller.unread());
      assert_eq!(methods.current(), Verbs::all(Verb::Post));
      assert_eq!(controller.panel().saved_at, Some(7));
   }

   #[tokio::test]
   async fn an_empty_saved_list_means_every_query_is_a_get() {
      let store = MemStore::holding(json!({ "post": [] }), 5);
      let (controller, _, methods) = rig(store, &GraphqlMethodsConfig::default());
      controller.restore().await;
      assert_eq!(methods.current(), Verbs::all(Verb::Get));
      assert_eq!(methods.verb("ListLatestTweetsTimeline"), Verb::Get);
      assert_eq!(controller.panel().saved_at, Some(5));
   }

   #[tokio::test]
   async fn a_store_that_fails_changes_nothing_and_says_so() {
      let (controller, store, methods) = rig(MemStore::default(), &GraphqlMethodsConfig::default());
      store.fail(true);

      controller.restore().await;
      assert!(controller.unread());
      assert_eq!(methods.current(), Verbs::defaults());

      let refused = controller
         .save(verbs(&["TweetDetail"], &[]))
         .await
         .unwrap_err();
      assert!(refused.contains("Nothing was changed"), "{refused}");
      assert_eq!(methods.verb("TweetDetail"), Verb::Get);
      controller.use_file().await.unwrap_err();

      // Asked again once the store is back, the error is gone.
      store.fail(false);
      controller.restore().await;
      assert!(!controller.unread());
      controller.save(verbs(&[], &["TweetDetail"])).await.unwrap();
      assert_eq!(methods.verb("TweetDetail"), Verb::Both);
   }

   #[tokio::test]
   async fn a_saved_body_that_cannot_be_read_leaves_the_file_in_force() {
      let store = MemStore::holding(json!({ "post": "TweetDetail" }), 9);
      let (controller, _, methods) = rig(store, &GraphqlMethodsConfig::default());
      controller.restore().await;
      assert!(controller.unread());
      assert_eq!(methods.current(), Verbs::defaults());
   }

   #[test]
   fn the_files_unknown_names_are_ignored_and_reported() {
      let (controller, _, methods) = rig(MemStore::default(), &GraphqlMethodsConfig {
         post: owned(&["TweetDetail", "TweetDetails", "Followers"]),
         both: owned(&["Retweeters", "Retweeter"]),
         ..GraphqlMethodsConfig::default()
      });
      assert_eq!(
         methods.current(),
         verbs(&["TweetDetail", "Followers"], &["Retweeters"])
      );
      assert_eq!(controller.panel().file_unknown, vec![
         "TweetDetails",
         "Retweeter"
      ]);
   }

   #[test]
   fn the_form_is_refused_a_name_that_is_no_operation() {
      let chosen = MethodsInput {
         post: owned(&["TweetDetail", "Followers"]),
         both: owned(&["Retweeters"]),
      }
      .validate()
      .unwrap();
      assert_eq!(
         chosen,
         verbs(&["TweetDetail", "Followers"], &["Retweeters"])
      );
      // Nothing listed is every query as a GET.
      let nothing: MethodsInput = serde_json::from_value(json!({ "post": [] })).unwrap();
      assert_eq!(nothing.validate().unwrap(), Verbs::all(Verb::Get));

      for (post, both) in [
         (&["TweetDetail", "SearchTimeline"][..], &[][..]),
         (&["TweetDetail"][..], &["SearchTimeline"][..]),
      ] {
         let refused = MethodsInput {
            post: owned(post),
            both: owned(both),
         }
         .validate()
         .unwrap_err();
         assert!(refused.contains("\"SearchTimeline\""), "{refused}");
      }

      // A name is repeated back only so far.
      let refused = MethodsInput {
         post: Vec::new(),
         both: vec!["x".repeat(5_000)],
      }
      .validate()
      .unwrap_err();
      assert!(refused.len() < 200, "{}", refused.len());
   }

   #[test]
   fn the_choice_is_described_with_what_it_shares() {
      let total = OPERATIONS.len();
      let shared = Verbs::all(Verb::Post).sharing_a_window();
      assert!(shared > 1 && shared < total);
      let window = format!(
         "{shared} queries draw their POSTs from the one window of {SHARED_POST_WINDOW} per \
          account per 15 minutes"
      );

      assert_eq!(
         describe(Verbs::all(Verb::Get)),
         format!("All {total} queries go out as GET.")
      );
      // Posted and nothing else, the queries on the shared window stop
      // when it is spent.
      assert_eq!(
         describe(Verbs::all(Verb::Post)),
         format!(
            "All {total} queries go out as POST. {window}, and have no other way out once it is \
             spent."
         )
      );
      // Sent both ways they do not.
      assert_eq!(
         describe(Verbs::all(Verb::Both)),
         format!(
            "All {total} queries go out both ways, as POST and as GET in turn. {window}, and go \
             on as GET once it is spent."
         )
      );

      // A few of each: counted, and named while they are few.
      let own = describe(verbs(&["TweetDetail", "Following"], &["Followers"]));
      assert_eq!(
         own,
         format!(
            "{total} queries: 2 as POST, 1 both ways, {} as GET. POST: Following, TweetDetail. \
             Both ways: Followers.",
            total - 3
         )
      );
      // One query on the shared window shares it with nothing.
      assert!(!describe(verbs(&["Retweeters"], &[])).contains("one window"));
      // Two do, and it says which of them have nowhere else to go.
      let mixed = describe(verbs(&["Retweeters", "TweetDetail"], &[
         "MediaTimelineV2",
         "AudioSpaceById",
      ]));
      assert!(
         mixed.ends_with(
            "3 queries draw their POSTs from the one window of 187 per account per 15 minutes; 1 \
             of them has no other way out once it is spent."
         ),
         "{mixed}"
      );
      // Many of one verb are counted and not listed.
      let (most, _) = Verbs::all(Verb::Post).with(["TweetDetail"], Verb::Get);
      let most = describe(most);
      assert!(
         most.starts_with(&format!(
            "{total} queries: {} as POST, 1 as GET. ",
            total - 1
         )),
         "{most}"
      );
      assert!(!most.contains("POST: "), "{most}");
   }

   /// Before a choice is saved, the page says what it comes to from
   /// `admin-stats.js`; once it is saved, the same sentence comes from
   /// [`describe`]. It is written twice, so the script is held to the
   /// phrases this side uses, and to the same count of names spelled out.
   #[test]
   fn the_page_script_describes_a_choice_in_the_same_words() {
      let script = include_str!("../public/js/admin-stats.js");
      let said = [
         describe(Verbs::all(Verb::Get)),
         describe(Verbs::all(Verb::Post)),
         describe(Verbs::all(Verb::Both)),
         describe(verbs(&["Retweeters", "ListMembers"], &["MediaTimelineV2"])),
      ]
      .join(" ");
      for phrase in [
         "queries go out as GET.",
         "queries go out as POST.",
         "queries go out both ways, as POST and as GET in turn.",
         " as POST",
         " both ways",
         " as GET",
         " POST: ",
         " Both ways: ",
         "queries draw their POSTs from the one window of",
         "per account per 15 minutes",
         ", and go on as GET once it is spent.",
         ", and have no other way out once it is spent.",
         "no other way out once it is spent.",
      ] {
         assert!(said.contains(phrase), "describe no longer says: {phrase}");
         assert!(
            script.contains(phrase),
            "admin-stats.js does not say: {phrase}"
         );
      }
      assert!(script.contains(&format!("const METHOD_NAMED = {NAMED};")));
   }

   #[test]
   fn the_tally_is_a_few_words() {
      assert_eq!(tally(Verbs::all(Verb::Get)), "All queries GET");
      assert_eq!(tally(Verbs::all(Verb::Post)), "All queries POST");
      assert_eq!(tally(Verbs::all(Verb::Both)), "All queries both ways");
      let total = OPERATIONS.len();
      assert_eq!(
         tally(Verbs::defaults()),
         format!("1 POST · {} GET", total - 1)
      );
      assert_eq!(
         tally(verbs(&["TweetDetail"], &["Followers", "Retweeters"])),
         format!("1 POST · 2 both ways · {} GET", total - 3)
      );
   }
}
