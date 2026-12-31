//! The Anti-DDoS gate's settings, as the site is running on them.
//!
//! `[antiDdos]` in the configuration file is where they start. An operator
//! changes them on `/admin/stats/antiddos`, and a change is in force from the
//! next request on. It takes no restart, and neither does taking down a
//! check that is up: [`Gate::lift`] does that.
//!
//! What is saved on that page is kept in Postgres and read back at the next
//! start, over the file, so a switch turned off there stays off. Going back
//! to the file forgets it.
//!
//! `pressure` decides whether the pool is flooded and `routes::anti_ddos`
//! asks the visitor. Both take their numbers from here.

use std::{
   env,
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
use serde_json::Value;
use tokio::{
   sync::Mutex,
   time::timeout,
};
use tokio_postgres::{
   Client,
   NoTls,
};

use crate::{
   config::AntiDdosConfig as Settings,
   pressure::{
      self,
      Cause,
      Limits,
      Pressure,
   },
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS anti_ddos_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   body jsonb NOT NULL,
   updated_at bigint NOT NULL
);
";

/// How long a start waits for the saved settings before it goes on with the
/// configuration file's.
const START_PATIENCE: Duration = Duration::from_secs(5);

/// The most minutes a flood window, a hold or a sustained streak can be: a
/// day.
pub const MINUTES_MAX: u32 = 24 * 60;
/// The longest one solved check can let an address through: a week.
pub const PASS_MINUTES_MAX: u32 = 7 * 24 * 60;
/// The highest surge rate, in pages a minute.
pub const SURGE_MAX: u32 = 1_000_000;
/// The most networks, and the most countries, that can be listed.
pub const LISTED_MAX: usize = 500;

/// The settings form as it is posted. Every field has to be there: one left
/// out would otherwise be put back to its default without a word.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsInput {
   pub enabled:              bool,
   pub automatic:            bool,
   pub everyone:             bool,
   #[serde(default)]
   pub cloudflare_turnstile: bool,
   pub flood_percent:        f64,
   pub flood_window_minutes: f64,
   pub flood_hold_minutes:   f64,
   pub sustained_percent:    f64,
   pub sustained_minutes:    f64,
   pub pass_minutes:         f64,
   pub surge_per_minute:     f64,
   /// Network numbers as typed: `132203, AS45102`.
   pub blocked_asns:         String,
   /// Country codes as typed: `SG, de`.
   pub watched_countries:    String,
}

/// A whole number the form sent, inside `low..=high`.
fn whole(value: f64, low: u32, high: u32, name: &str) -> Result<u32, String> {
   if !value.is_finite() || value.fract() != 0.0 {
      return Err(format!("{name} must be a whole number."));
   }
   if value < f64::from(low) || value > f64::from(high) {
      return Err(format!("{name} must be between {low} and {high}."));
   }
   // In range and whole, so the cast is exact.
   Ok(value as u32)
}

/// What was typed into a list field, one entry at a time. Commas,
/// semicolons and blanks all separate.
fn entries(text: &str) -> impl Iterator<Item = &str> {
   text
      .split(|char: char| matches!(char, ',' | ';') || char.is_whitespace())
      .filter(|entry| !entry.is_empty())
}

/// Network numbers from `132203, AS45102`. The same one twice is kept once.
fn parse_asns(text: &str) -> Result<Vec<u32>, String> {
   let mut asns = Vec::new();
   for entry in entries(text) {
      let digits = entry
         .get(..2)
         .filter(|prefix| prefix.eq_ignore_ascii_case("as"))
         .map_or(entry, |_| &entry[2..]);
      // `parse` alone would take "+5".
      let asn = digits
         .bytes()
         .all(|byte| byte.is_ascii_digit())
         .then(|| digits.parse::<u32>().ok())
         .flatten()
         .filter(|asn| *asn > 0);
      let Some(asn) = asn else {
         return Err(format!(
            "{entry:?} is not a network number. List networks by their AS number, such as 132203."
         ));
      };
      if !asns.contains(&asn) {
         asns.push(asn);
      }
   }
   if asns.len() > LISTED_MAX {
      return Err(format!("At most {LISTED_MAX} networks can be listed."));
   }
   Ok(asns)
}

/// Country codes from `SG, de`, in capitals. The same one twice is kept once.
fn parse_countries(text: &str) -> Result<Vec<String>, String> {
   let mut countries = Vec::new();
   for entry in entries(text) {
      if entry.len() != 2 || !entry.bytes().all(|byte| byte.is_ascii_alphabetic()) {
         return Err(format!(
            "{entry:?} is not a country. List countries by their two-letter code, such as SG."
         ));
      }
      let code = entry.to_ascii_uppercase();
      if !countries.contains(&code) {
         countries.push(code);
      }
   }
   if countries.len() > LISTED_MAX {
      return Err(format!("At most {LISTED_MAX} countries can be listed."));
   }
   Ok(countries)
}

impl SettingsInput {
   /// The settings these values make, or the first thing wrong with them.
   pub fn validate(self) -> Result<Settings, String> {
      Ok(Settings {
         enabled:              self.enabled,
         automatic:            self.automatic,
         everyone:             self.everyone,
         cloudflare_turnstile: self.cloudflare_turnstile,
         flood_percent:        whole(self.flood_percent, 1, 100, "The flood share")?,
         flood_window_minutes: whole(
            self.flood_window_minutes,
            1,
            MINUTES_MAX,
            "The flood window",
         )?,
         flood_hold_minutes:   i64::from(whole(
            self.flood_hold_minutes,
            1,
            MINUTES_MAX,
            "The hold",
         )?),
         sustained_percent:    whole(self.sustained_percent, 0, 100, "The sustained share")?,
         sustained_minutes:    whole(self.sustained_minutes, 1, MINUTES_MAX, "The sustained time")?,
         pass_minutes:         i64::from(whole(
            self.pass_minutes,
            1,
            PASS_MINUTES_MAX,
            "The time a solved check lasts",
         )?),
         surge_per_minute:     whole(self.surge_per_minute, 1, SURGE_MAX, "The surge rate")?,
         blocked_asns:         parse_asns(&self.blocked_asns)?,
         watched_countries:    parse_countries(&self.watched_countries)?,
      })
   }
}

/// Settings with anything outside the form's ranges put back inside them.
///
/// The configuration file and a stored row are both read through this, so
/// no value the gate acts on is one the form would have refused, and the
/// form never opens on a value it cannot save.
#[must_use]
pub fn repaired(mut settings: Settings) -> Settings {
   settings.flood_percent = settings.flood_percent.clamp(1, 100);
   settings.flood_window_minutes = settings.flood_window_minutes.clamp(1, MINUTES_MAX);
   settings.flood_hold_minutes = settings.flood_hold_minutes.clamp(1, i64::from(MINUTES_MAX));
   settings.sustained_percent = settings.sustained_percent.min(100);
   settings.sustained_minutes = settings.sustained_minutes.clamp(1, MINUTES_MAX);
   settings.pass_minutes = settings.pass_minutes.clamp(1, i64::from(PASS_MINUTES_MAX));
   settings.surge_per_minute = settings.surge_per_minute.clamp(1, SURGE_MAX);
   let mut asns = Vec::new();
   for asn in settings.blocked_asns {
      if asn > 0 && asns.len() < LISTED_MAX && !asns.contains(&asn) {
         asns.push(asn);
      }
   }
   settings.blocked_asns = asns;
   let mut countries = Vec::new();
   for country in settings.watched_countries {
      let code = country.trim().to_ascii_uppercase();
      if code.len() == 2
         && code.bytes().all(|byte| byte.is_ascii_alphabetic())
         && countries.len() < LISTED_MAX
         && !countries.contains(&code)
      {
         countries.push(code);
      }
   }
   settings.watched_countries = countries;
   settings
}

/// What `pressure` decides by under `settings`. `keys` is whether Turnstile
/// has both of its keys: without them there is no check to put up, so no
/// verdict is raised either.
#[must_use]
pub const fn limits(settings: &Settings, keys: bool) -> Limits {
   Limits {
      automatic:         keys && settings.enabled && settings.automatic,
      percent:           settings.flood_percent,
      window_minutes:    settings.flood_window_minutes,
      sustained_percent: settings.sustained_percent,
      sustained_minutes: settings.sustained_minutes,
      hold_minutes:      settings.flood_hold_minutes,
   }
}

/// The settings a stored row makes, laid over the configuration file's.
///
/// The form saves every setting, so a row normally names them all. One
/// written before a setting existed does not name it, and that setting is
/// then the file's rather than a default nobody chose.
fn overlaid(file: &Settings, stored: Value) -> Result<Settings, String> {
   let unreadable = || "the saved Anti-DDoS settings cannot be read".to_owned();
   // Only an object is settings. Anything else that happened to deserialize
   // would come out as the file's, with nothing said.
   let Value::Object(stored) = stored else {
      return Err(unreadable());
   };
   let Ok(Value::Object(mut merged)) = serde_json::to_value(file) else {
      return Err(unreadable());
   };
   merged.extend(stored);
   serde_json::from_value::<Settings>(Value::Object(merged))
      .map(repaired)
      .map_err(|_| unreadable())
}

/// Where the settings saved on the page are kept between starts. A trait so
/// the handle can be run without a database.
pub trait Store: Send + Sync + 'static {
   /// The saved settings and when they were saved. `Ok(None)` is the
   /// database saying there are none, which is different from it not
   /// answering.
   fn load(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>>;
   fn save<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>>;
   /// Forget them. `true` when there were some.
   fn clear(&self) -> BoxFuture<'_, Result<bool, String>>;
}

fn db_error(err: tokio_postgres::Error) -> String {
   // The server's message for a failed statement names columns and
   // constraints, never a bound value.
   match err.as_db_error() {
      Some(db) => format!("postgres: {}", db.message()),
      None => "postgres: connection failed".to_owned(),
   }
}

/// The Postgres store. One connection, opened when first needed and again
/// whenever the server has closed it.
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
            tracing::warn!("postgres Anti-DDoS settings connection closed");
         }
      });
      client.batch_execute(SCHEMA).await?;
      Ok(client)
   }

   /// Run `work` on the connection, opening it first if it is closed.
   async fn with<T>(
      &self,
      work: impl AsyncFnOnce(&Client) -> Result<T, tokio_postgres::Error>,
   ) -> Result<T, String> {
      let mut db = self.db.lock().await;
      if db.as_ref().is_none_or(Client::is_closed) {
         *db = Some(Self::connect().await.map_err(db_error)?);
      }
      let Some(client) = db.as_ref() else {
         return Err("postgres: no connection".to_owned());
      };
      work(client).await.map_err(db_error)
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
                  "SELECT body, updated_at FROM anti_ddos_settings WHERE id = 1",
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
                  "INSERT INTO anti_ddos_settings (id, body, updated_at) VALUES (1, $1, $2)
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
               db.execute("DELETE FROM anti_ddos_settings WHERE id = 1", &[])
                  .await
                  .map(|rows| rows > 0)
            })
            .await
      })
   }
}

/// What the gate is doing right now, for the admin dashboard.
#[derive(Clone, Debug, Serialize)]
pub struct GateStatus {
   /// The master switch, `antiDdos.enabled`.
   pub enabled:           bool,
   /// The master switch with Turnstile keys set: the gate can act at all.
   pub armed:             bool,
   /// `antiDdos.automatic`: a flood verdict puts the check up by itself.
   pub automatic:         bool,
   /// `antiDdos.everyone`: the operator has the check up for every visitor.
   pub everyone:          bool,
   /// Every visitor without a pass is being asked right now, either because
   /// the operator said so or because the flood verdict is up.
   pub checking_everyone: bool,
   /// Whether Cloudflare Edge Turnstile (Managed Challenge) is toggled on
   /// across Teapot's domains.
   pub cloudflare_turnstile: bool,
   /// Networks asked on every page.
   pub blocked_networks:     usize,
   /// Countries asked while their page rate surges.
   pub watched_countries: usize,
   pub surge_per_minute:  u32,
   /// Minutes one solved check lets an address through.
   pub pass_minutes:      i64,
   /// The pool-pressure verdict and the numbers behind it.
   pub pressure:          pressure::Status,
}

/// How the dashboard colours a state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
   Ok,
   Warn,
   Bad,
   Idle,
}

impl Tone {
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Ok => "ok",
         Self::Warn => "warn",
         Self::Bad => "bad",
         Self::Idle => "idle",
      }
   }
}

/// Everything `/admin/stats/antiddos` shows.
#[derive(Clone, Debug, Serialize)]
pub struct Panel {
   pub status:      GateStatus,
   /// The settings in force.
   pub settings:    Settings,
   /// What the configuration file says, which is what "use the
   /// configuration file" goes back to.
   pub file:        Settings,
   /// When the settings in force were saved on the page. `None` while they
   /// are the file's.
   pub saved_at:    Option<i64>,
   /// Why the saved settings could not be read, when they could not. The
   /// site is then running on the file's.
   pub store_error: Option<String>,
   /// `[turnstile]` has both keys, so there is a check to show.
   pub keys:        bool,
   /// Watched countries held as surging right now. The routes fill this in:
   /// the page rates they are worked out from are theirs.
   pub surging:     Vec<String>,
   /// Live Cloudflare Edge Turnstile sync state across configured zones.
   pub cloudflare:  crate::cloudflare::EdgeStatus,
   pub tone:        Tone,
   /// A word or two for the badge.
   pub state:       String,
   /// What the gate is doing and what would change that.
   pub headline:    String,
}

/// The state in a word or two, and in a sentence.
fn describe(status: &GateStatus, keys: bool, now: i64) -> (Tone, &'static str, String) {
   let pressure = &status.pressure;
   if !keys {
      return (
         Tone::Idle,
         "No Turnstile keys",
         "No visitor can be asked to solve a check: siteKey and secretKey under [turnstile] in \
          the configuration file are not both set. Setting them takes a restart."
            .to_owned(),
      );
   }
   if !status.enabled {
      return (
         Tone::Idle,
         "Off",
         "Anti-DDoS is switched off. No visitor is asked to solve a check, whatever the pool is \
          doing. The fallback share is still measured."
            .to_owned(),
      );
   }
   if status.everyone {
      return (
         Tone::Warn,
         "Checking everyone",
         "Every visitor without a pass is asked to solve a check, because “Check every visitor” \
          is ticked. It stays up until that is unticked and saved."
            .to_owned(),
      );
   }
   if status.checking_everyone {
      let why = match pressure.cause {
         Some(Cause::Sustained) => {
            format!(
               "the fallback share stayed at or above {}% for {} min",
               pressure.sustained_percent, pressure.sustained_minutes
            )
         },
         Some(Cause::Spike) | None => {
            format!(
               "the fallback share over the last {} min reached the {}% trigger",
               pressure.window_minutes, pressure.flood_percent
            )
         },
      };
      let left = pressure.until.map_or(0, |until| (until - now).max(0));
      return (
         Tone::Bad,
         "Checking everyone — flood",
         format!(
            "Every visitor without a pass is asked to solve a check: {why}. It comes down by \
             itself in about {} min unless another flooded report extends it, and at once with \
             “Lift the check now”.",
            (left + 59) / 60
         ),
      );
   }
   if !status.automatic {
      return (
         Tone::Ok,
         "Manual",
         "The automatic switch is off, so a flooded pool does not put the check up. It goes up \
          for a listed network, for a watched country that surges, or when “Check every visitor” \
          is ticked."
            .to_owned(),
      );
   }
   if pressure.sustained_percent > 0 && pressure.streak_minutes > 0 {
      return (
         Tone::Warn,
         "Watching",
         format!(
            "The fallback share has been at or above {}% for {} min in a row. At {} the check \
             goes up for every visitor.",
            pressure.sustained_percent, pressure.streak_minutes, pressure.sustained_minutes
         ),
      );
   }
   let sustained = if pressure.sustained_percent > 0 {
      format!(
         ", or stays at or above {}% for {} min in a row",
         pressure.sustained_percent, pressure.sustained_minutes
      )
   } else {
      String::new()
   };
   (
      Tone::Ok,
      "Calm",
      format!(
         "No flood. The check goes up for every visitor by itself when the fallback share reaches \
          {}% over {} min{sustained}.",
         pressure.flood_percent, pressure.window_minutes
      ),
   )
}

/// The settings in force and where they came from.
struct Live {
   settings:    Arc<Settings>,
   saved_at:    Option<i64>,
   store_error: Option<String>,
}

struct Inner {
   /// `[antiDdos]` as the configuration file has it, in range.
   file:     Settings,
   /// `[turnstile]` has both keys.
   keys:     bool,
   pressure: Arc<Pressure>,
   store:    Arc<dyn Store>,
   live:     RwLock<Live>,
   /// One change at a time: a save and a return to the file do not cross.
   changing: Mutex<()>,
}

/// The gate's settings, as the rest of the site holds them.
#[derive(Clone)]
pub struct Gate {
   inner: Arc<Inner>,
}

impl Gate {
   /// The handle for the running site: the configuration file's settings,
   /// with what was saved on the page laid over them.
   ///
   /// A database that does not answer in time does not hold the start up.
   /// The site then runs on the file's settings and the page says so.
   pub async fn open(file: &Settings, keys: bool, pressure: Arc<Pressure>) -> Self {
      let gate = Self::assemble(file, keys, pressure, Arc::new(PgStore::new()));
      if timeout(START_PATIENCE, gate.restore()).await.is_err() {
         gate.note_store_error("the database did not answer in time".to_owned());
      }
      gate
   }

   /// The handle on the file's settings alone, with nothing read back yet.
   fn assemble(
      file: &Settings,
      keys: bool,
      pressure: Arc<Pressure>,
      store: Arc<dyn Store>,
   ) -> Self {
      let file = repaired(file.clone());
      pressure.reconfigure(limits(&file, keys), pressure::now());
      Self {
         inner: Arc::new(Inner {
            live: RwLock::new(Live {
               settings:    Arc::new(file.clone()),
               saved_at:    None,
               store_error: None,
            }),
            file,
            keys,
            pressure,
            store,
            changing: Mutex::new(()),
         }),
      }
   }

   fn note_store_error(&self, error: String) {
      tracing::warn!(
         "the saved Anti-DDoS settings were not read ({error}); running on the configuration \
          file's"
      );
      self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner)
         .store_error = Some(error);
   }

   /// Read back what was saved on the page and put it in force. With
   /// nothing saved, the file's settings stay.
   pub async fn restore(&self) {
      let _changing = self.inner.changing.lock().await;
      let stored = match self.inner.store.load().await {
         Ok(stored) => stored,
         Err(err) => return self.note_store_error(err),
      };
      let Some((body, saved_at)) = stored else {
         self.apply(self.inner.file.clone(), None);
         return;
      };
      match overlaid(&self.inner.file, body) {
         Ok(settings) => {
            tracing::info!(
               enabled = settings.enabled,
               automatic = settings.automatic,
               everyone = settings.everyone,
               flood_percent = settings.flood_percent,
               flood_window_minutes = settings.flood_window_minutes,
               "Anti-DDoS settings saved on /admin/stats/antiddos are in force over the \
                configuration file's"
            );
            self.apply(settings, Some(saved_at));
         },
         Err(err) => self.note_store_error(err),
      }
   }

   /// Put `settings` in force. `true` when that took a flood verdict down.
   fn apply(&self, settings: Settings, saved_at: Option<i64>) -> bool {
      let lifted = self
         .inner
         .pressure
         .reconfigure(limits(&settings, self.inner.keys), pressure::now());
      let mut live = self
         .inner
         .live
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      live.settings = Arc::new(settings);
      live.saved_at = saved_at;
      live.store_error = None;
      lifted
   }

   /// The settings in force. Read on every gated request, so it is one
   /// uncontended lock and a reference count.
   #[must_use]
   pub fn settings(&self) -> Arc<Settings> {
      Arc::clone(
         &self
            .inner
            .live
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .settings,
      )
   }

   /// The share to show while the check is up for a flood, `None` when it
   /// is not.
   #[must_use]
   pub fn flood_share(&self, now: i64) -> Option<u32> {
      self.inner.pressure.flood_share(now)
   }

   /// The gate's switches and the pressure verdict in one reading.
   #[must_use]
   pub fn status(&self, now: i64) -> GateStatus {
      let settings = self.settings();
      let armed = settings.enabled && self.inner.keys;
      let pressure = self.inner.pressure.status(now);
      GateStatus {
         enabled: settings.enabled,
         armed,
         automatic: settings.automatic,
         everyone: settings.everyone,
         cloudflare_turnstile: settings.cloudflare_turnstile,
         checking_everyone: armed
            && (settings.everyone || (settings.automatic && pressure.flooding)),
         blocked_networks: settings.blocked_asns.len(),
         watched_countries: settings.watched_countries.len(),
         surge_per_minute: settings.surge_per_minute,
         pass_minutes: settings.pass_minutes,
         pressure,
      }
   }

   /// What the settings page shows.
   #[must_use]
   pub fn panel(&self, now: i64) -> Panel {
      let status = self.status(now);
      let (settings, saved_at, store_error) = {
         let live = self
            .inner
            .live
            .read()
            .unwrap_or_else(PoisonError::into_inner);
         (
            Settings::clone(&live.settings),
            live.saved_at,
            live.store_error.clone(),
         )
      };
      let (tone, state, headline) = describe(&status, self.inner.keys, now);
      Panel {
         status,
         settings,
         file: self.inner.file.clone(),
         saved_at,
         store_error,
         keys: self.inner.keys,
         surging: Vec::new(),
         cloudflare: crate::cloudflare::EdgeStatus::default(),
         tone,
         state: state.to_owned(),
         headline,
      }
   }

   /// Whether `[turnstile]` has both keys, so there is a check to show.
   #[must_use]
   pub fn keys(&self) -> bool {
      self.inner.keys
   }

   /// Whether the saved settings could not be read, so the page may try
   /// again.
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

   /// Store new settings and put them in force. They stay as they were if
   /// they cannot be stored: settings that would be gone after a restart are
   /// not ones to act on now. `Ok(true)` when the change took a flood
   /// verdict down, which turning the gate or its automatic switch off does.
   pub async fn save(&self, settings: Settings) -> Result<bool, String> {
      // What `SettingsInput::validate` made is left as it is by this.
      let settings = repaired(settings);
      let body = serde_json::to_value(&settings)
         .map_err(|_| "The settings could not be stored. Nothing was changed.".to_owned())?;
      let _changing = self.inner.changing.lock().await;
      let now = pressure::now();
      self.inner.store.save(&body, now).await.map_err(|err| {
         format!("The settings could not be stored ({err}). Nothing was changed.")
      })?;
      tracing::info!(
         enabled = settings.enabled,
         automatic = settings.automatic,
         everyone = settings.everyone,
         flood_percent = settings.flood_percent,
         flood_window_minutes = settings.flood_window_minutes,
         flood_hold_minutes = settings.flood_hold_minutes,
         sustained_percent = settings.sustained_percent,
         sustained_minutes = settings.sustained_minutes,
         pass_minutes = settings.pass_minutes,
         blocked_networks = settings.blocked_asns.len(),
         watched_countries = settings.watched_countries.len(),
         surge_per_minute = settings.surge_per_minute,
         "Anti-DDoS settings changed by an operator"
      );
      Ok(self.apply(settings, Some(now)))
   }

   /// Toggle only `cloudflare_turnstile` while keeping all other Anti-DDoS
   /// settings unchanged, and persist it to Postgres.
   pub async fn set_cloudflare_turnstile(&self, enabled: bool) -> Result<(), String> {
      let mut next = Settings::clone(&self.settings());
      next.cloudflare_turnstile = enabled;
      self.save(next).await.map(|_| ())
   }

   /// Forget what was saved on the page and go back to the configuration
   /// file's settings. `Ok(true)` when there was something to forget.
   pub async fn use_file(&self) -> Result<bool, String> {
      let _changing = self.inner.changing.lock().await;
      let forgotten = self.inner.store.clear().await.map_err(|err| {
         format!("The saved settings could not be removed ({err}). Nothing was changed.")
      })?;
      tracing::info!(
         forgotten,
         "Anti-DDoS settings put back to the configuration file's by an operator"
      );
      self.apply(self.inner.file.clone(), None);
      Ok(forgotten)
   }

   /// Take a flood verdict down now. `true` when one was up. The readings
   /// start over, so it cannot come straight back: see [`Pressure::lift`].
   pub fn lift(&self, now: i64) -> bool {
      let lifted = self.inner.pressure.lift(now);
      tracing::info!(lifted, "Anti-DDoS check lifted by an operator");
      lifted
   }
}

#[cfg(test)]
pub(crate) mod tests {
   use std::sync::{
      Mutex as StdMutex,
      atomic::{
         AtomicBool,
         Ordering,
      },
   };

   use serde_json::json;

   use super::*;
   use crate::pressure::Level;

   /// The store, in memory. `fail` makes it stop answering.
   #[derive(Default)]
   pub(crate) struct MemStore {
      row:  StdMutex<Option<(Value, i64)>>,
      fail: AtomicBool,
   }

   impl MemStore {
      pub(crate) fn holding(body: Value, saved_at: i64) -> Self {
         Self {
            row:  StdMutex::new(Some((body, saved_at))),
            fail: AtomicBool::new(false),
         }
      }

      pub(crate) fn row(&self) -> Option<(Value, i64)> {
         self.row.lock().unwrap().clone()
      }

      pub(crate) fn fail(&self, failing: bool) {
         self.fail.store(failing, Ordering::Relaxed);
      }

      fn answer<T>(&self, value: T) -> Result<T, String> {
         if self.fail.load(Ordering::Relaxed) {
            Err("postgres: connection failed".to_owned())
         } else {
            Ok(value)
         }
      }
   }

   impl Store for MemStore {
      fn load(&self) -> BoxFuture<'_, Result<Option<(Value, i64)>, String>> {
         Box::pin(async move { self.answer(self.row()) })
      }

      fn save<'a>(&'a self, body: &'a Value, now: i64) -> BoxFuture<'a, Result<(), String>> {
         Box::pin(async move {
            self.answer(())?;
            *self.row.lock().unwrap() = Some((body.clone(), now));
            Ok(())
         })
      }

      fn clear(&self) -> BoxFuture<'_, Result<bool, String>> {
         Box::pin(async move {
            self.answer(())?;
            Ok(self.row.lock().unwrap().take().is_some())
         })
      }
   }

   /// `[antiDdos]` as the site had it on 2026-12-02: 99% over a quarter
   /// hour, the sustained trigger off.
   pub(crate) fn file() -> Settings {
      Settings {
         enabled:              true,
         blocked_asns:         Vec::new(),
         watched_countries:    Vec::new(),
         surge_per_minute:     300,
         pass_minutes:         60,
         automatic:            true,
         flood_percent:        99,
         flood_window_minutes: 15,
         sustained_percent:    0,
         sustained_minutes:    5,
         flood_hold_minutes:   15,
         everyone:             false,
         cloudflare_turnstile: false,
      }
   }

   /// A gate on [`file`] with Turnstile keys, the store it saves to, and
   /// the pressure it steers.
   pub(crate) fn rig(store: MemStore) -> (Gate, Arc<MemStore>, Arc<Pressure>) {
      let store = Arc::new(store);
      let pressure = Arc::new(Pressure::new(50, 15));
      let gate = Gate::assemble(
         &file(),
         true,
         Arc::clone(&pressure),
         Arc::clone(&store) as Arc<dyn Store>,
      );
      (gate, store, pressure)
   }

   /// A gate on [`file`] without Turnstile keys: there is no check to show.
   pub(crate) fn keyless() -> Gate {
      Gate::assemble(
         &file(),
         false,
         Arc::new(Pressure::new(50, 15)),
         Arc::new(MemStore::default()),
      )
   }

   /// The form, filled in with [`file`].
   pub(crate) fn form() -> SettingsInput {
      SettingsInput {
         enabled:              true,
         automatic:            true,
         everyone:             false,
         cloudflare_turnstile: false,
         flood_percent:        99.0,
         flood_window_minutes: 15.0,
         flood_hold_minutes:   15.0,
         sustained_percent:    0.0,
         sustained_minutes:    5.0,
         pass_minutes:         60.0,
         surge_per_minute:     300.0,
         blocked_asns:         String::new(),
         watched_countries:    String::new(),
      }
   }

   /// Raise a flood verdict the way the report loop would.
   pub(crate) fn flood(pressure: &Pressure, now: i64) {
      let window = i64::from(pressure.window_minutes());
      for minute in 0..window {
         pressure.observe(1_000, 1_000, now - (window - 1 - minute) * 60);
      }
      assert_eq!(pressure.level(now), Level::Flooding);
   }

   #[test]
   fn a_valid_form_is_the_settings_it_shows() {
      assert_eq!(form().validate().unwrap(), file());

      let mut filled = form();
      filled.enabled = false;
      filled.everyone = true;
      filled.flood_percent = 50.0;
      filled.blocked_asns = " AS132203, 45102;as7922\n132203 ".to_owned();
      filled.watched_countries = "sg, DE de".to_owned();
      let settings = filled.validate().unwrap();
      assert!(!settings.enabled && settings.everyone);
      assert_eq!(settings.flood_percent, 50);
      assert_eq!(settings.blocked_asns, [132_203, 45_102, 7_922]);
      assert_eq!(settings.watched_countries, ["SG", "DE"]);
      // What the form accepts is left as it is by the repair every stored
      // row goes through.
      assert_eq!(repaired(settings.clone()), settings);
   }

   #[test]
   fn a_form_with_a_bad_value_names_it() {
      let cases: [(fn(&mut SettingsInput), &str); 12] = [
         (|input| input.flood_percent = 0.0, "flood share"),
         (|input| input.flood_percent = 101.0, "flood share"),
         (|input| input.flood_percent = 99.5, "whole number"),
         (|input| input.flood_window_minutes = 0.0, "flood window"),
         (|input| input.flood_window_minutes = 1441.0, "flood window"),
         (|input| input.flood_hold_minutes = f64::NAN, "hold"),
         (|input| input.sustained_percent = -1.0, "sustained share"),
         (|input| input.sustained_minutes = 0.0, "sustained time"),
         (|input| input.pass_minutes = 0.0, "solved check lasts"),
         (|input| input.surge_per_minute = 0.0, "surge rate"),
         (
            |input| input.blocked_asns = "132203, tencent".to_owned(),
            "\"tencent\" is not a network number",
         ),
         (
            |input| input.watched_countries = "SG, Singapore".to_owned(),
            "\"Singapore\" is not a country",
         ),
      ];
      for (spoil, expected) in cases {
         let mut input = form();
         spoil(&mut input);
         let error = input.validate().unwrap_err();
         assert!(error.contains(expected), "{error}");
      }
      for asn in ["0", "AS0", "+5", "-5", "4294967296", "AS", "1.5", "１２"] {
         let mut input = form();
         input.blocked_asns = asn.to_owned();
         assert!(input.validate().is_err(), "{asn}");
      }
      let mut crowded = form();
      crowded.blocked_asns = (1..=501).map(|asn| format!("{asn} ")).collect();
      assert!(crowded.validate().unwrap_err().contains("At most 500"));
   }

   #[test]
   fn a_form_missing_a_field_is_refused_instead_of_defaulted() {
      let complete = json!({
         "enabled": true, "automatic": true, "everyone": false, "flood_percent": 99,
         "flood_window_minutes": 15, "flood_hold_minutes": 15, "sustained_percent": 0,
         "sustained_minutes": 5, "pass_minutes": 60, "surge_per_minute": 300,
         "blocked_asns": "", "watched_countries": ""
      });
      let input = serde_json::from_value::<SettingsInput>(complete.clone()).unwrap();
      assert_eq!(input.validate().unwrap(), file());
      let mut missing = complete.clone();
      missing.as_object_mut().unwrap().remove("automatic");
      assert!(serde_json::from_value::<SettingsInput>(missing).is_err());
      let mut extra = complete;
      extra["secretKey"] = json!("x");
      assert!(serde_json::from_value::<SettingsInput>(extra).is_err());
   }

   #[test]
   fn settings_out_of_range_are_put_back_in_range() {
      let repaired = repaired(Settings {
         flood_percent: 0,
         flood_window_minutes: 0,
         flood_hold_minutes: -3,
         sustained_percent: 250,
         sustained_minutes: 0,
         pass_minutes: 0,
         surge_per_minute: 0,
         blocked_asns: vec![0, 132_203, 132_203],
         watched_countries: vec![" sg ".to_owned(), "SG".to_owned(), "Singapore".to_owned()],
         ..file()
      });
      assert_eq!(repaired.flood_percent, 1);
      assert_eq!(repaired.flood_window_minutes, 1);
      assert_eq!(repaired.flood_hold_minutes, 1);
      assert_eq!(repaired.sustained_percent, 100);
      assert_eq!(repaired.sustained_minutes, 1);
      assert_eq!(repaired.pass_minutes, 1);
      assert_eq!(repaired.surge_per_minute, 1);
      assert_eq!(repaired.blocked_asns, [132_203]);
      assert_eq!(repaired.watched_countries, ["SG"]);
      assert_eq!(super::repaired(file()), file());
   }

   #[test]
   fn the_limits_follow_the_switches() {
      let on = limits(&file(), true);
      assert_eq!(on, Limits {
         automatic:         true,
         percent:           99,
         window_minutes:    15,
         sustained_percent: 0,
         sustained_minutes: 5,
         hold_minutes:      15,
      });
      // Nothing is raised with the gate off, with its automatic switch off,
      // or without the keys to show a check with.
      let off = Settings {
         enabled: false,
         ..file()
      };
      let manual = Settings {
         automatic: false,
         ..file()
      };
      assert!(!limits(&off, true).automatic);
      assert!(!limits(&manual, true).automatic);
      assert!(!limits(&file(), false).automatic);
   }

   #[tokio::test]
   async fn with_nothing_saved_the_site_runs_on_the_configuration_file() {
      let (gate, store, pressure) = rig(MemStore::default());
      // The pressure was built on other numbers. Assembling the gate puts
      // the file's in force.
      assert_eq!(pressure.limits(), limits(&file(), true));
      gate.restore().await;
      assert_eq!(*gate.settings(), file());
      let panel = gate.panel(1_000);
      assert_eq!(panel.settings, file());
      assert_eq!(panel.file, file());
      assert_eq!((panel.saved_at, panel.store_error), (None, None));
      assert!(panel.keys);
      assert_eq!((panel.tone, panel.state.as_str()), (Tone::Ok, "Calm"));
      assert_eq!(
         panel.headline,
         "No flood. The check goes up for every visitor by itself when the fallback share reaches \
          99% over 15 min."
      );
      assert!(store.row().is_none());
      assert!(!gate.unread());
   }

   #[tokio::test]
   async fn what_was_saved_is_in_force_at_the_next_start_over_the_file() {
      let (gate, store, _) = rig(MemStore::default());
      let mut filled = form();
      filled.enabled = false;
      filled.flood_percent = 60.0;
      filled.blocked_asns = "132203".to_owned();
      assert_eq!(gate.save(filled.validate().unwrap()).await, Ok(false));
      let (row, saved_at) = store.row().unwrap();
      // Stored under the names the configuration file uses.
      assert_eq!(row["enabled"], false);
      assert_eq!(row["floodPercent"], 60);
      assert_eq!(row["floodWindowMinutes"], 15);
      assert_eq!(row["blockedAsns"], json!([132_203]));
      assert_eq!(gate.panel(1_000).saved_at, Some(saved_at));

      // The next start, on the same file.
      let (restarted, _, pressure) = rig(MemStore::holding(row, saved_at));
      restarted.restore().await;
      let settings = restarted.settings();
      assert!(!settings.enabled);
      assert_eq!(settings.flood_percent, 60);
      assert_eq!(settings.blocked_asns, [132_203]);
      assert_eq!(restarted.panel(1_000).saved_at, Some(saved_at));
      assert_eq!(restarted.panel(1_000).file, file());
      assert!(!pressure.limits().automatic);
      assert_eq!(pressure.limits().percent, 60);
   }

   #[tokio::test]
   async fn a_row_saved_before_a_setting_existed_takes_that_setting_from_the_file() {
      // Saved by a build that knew no flood window, with a key no build
      // knows and a value out of range.
      let old = json!({ "enabled": true, "floodPercent": 250, "retired": 1 });
      let (gate, ..) = rig(MemStore::holding(old, 77));
      gate.restore().await;
      let settings = gate.settings();
      assert_eq!(settings.flood_percent, 100);
      assert_eq!(settings.flood_window_minutes, 15);
      assert_eq!(settings.flood_hold_minutes, 15);
      assert_eq!(gate.panel(1_000).saved_at, Some(77));
   }

   #[tokio::test]
   async fn a_row_that_cannot_be_read_leaves_the_file_in_force_and_says_so() {
      for bad in [
         json!("off"),
         json!([1, 2]),
         json!(null),
         json!({ "floodPercent": "ninety-nine" }),
      ] {
         let (gate, ..) = rig(MemStore::holding(bad.clone(), 1));
         gate.restore().await;
         assert_eq!(*gate.settings(), file(), "{bad}");
         assert!(gate.unread());
         assert_eq!(
            gate.panel(1_000).store_error.as_deref(),
            Some("the saved Anti-DDoS settings cannot be read"),
            "{bad}"
         );
      }

      // A database that does not answer is said too, and read again later.
      let (gate, store, _) = rig(MemStore::holding(json!({ "enabled": false }), 5));
      store.fail(true);
      gate.restore().await;
      assert!(gate.settings().enabled);
      assert!(gate.unread());
      store.fail(false);
      gate.restore().await;
      assert!(!gate.settings().enabled);
      assert!(!gate.unread());
   }

   #[tokio::test]
   async fn settings_that_cannot_be_stored_are_not_put_in_force() {
      let (gate, store, pressure) = rig(MemStore::default());
      store.fail(true);
      let mut filled = form();
      filled.enabled = false;
      let error = gate.save(filled.validate().unwrap()).await.unwrap_err();
      assert_eq!(
         error,
         "The settings could not be stored (postgres: connection failed). Nothing was changed."
      );
      assert!(gate.settings().enabled);
      assert!(pressure.limits().automatic);
      assert!(
         gate
            .use_file()
            .await
            .unwrap_err()
            .contains("Nothing was changed")
      );
      assert!(store.row().is_none());
   }

   #[tokio::test]
   async fn a_change_is_in_force_at_once_and_switching_off_takes_the_check_down() {
      let (gate, _, pressure) = rig(MemStore::default());
      let now = pressure::now();
      flood(&pressure, now);
      let status = gate.status(now);
      assert!(status.armed && status.checking_everyone && status.pressure.flooding);
      let panel = gate.panel(now);
      assert_eq!(
         (panel.tone, panel.state.as_str()),
         (Tone::Bad, "Checking everyone — flood")
      );
      assert!(panel.headline.contains(
         "the fallback share over the last 15 min reached the 99% trigger. It comes down by \
          itself in about 15 min"
      ));

      // The automatic switch off: no restart, and the check is down.
      let mut manual = form();
      manual.automatic = false;
      assert_eq!(gate.save(manual.validate().unwrap()).await, Ok(true));
      assert!(!gate.settings().automatic);
      assert_eq!(pressure.level(now), Level::Calm);
      assert_eq!(gate.flood_share(now), None);
      let status = gate.status(now);
      assert!(status.armed && !status.checking_everyone);
      assert_eq!(gate.panel(now).state, "Manual");

      // The whole gate off, with the check pinned up: nobody is asked.
      let mut off = form();
      off.enabled = false;
      off.everyone = true;
      assert_eq!(gate.save(off.validate().unwrap()).await, Ok(false));
      let status = gate.status(now);
      assert!(!status.enabled && !status.armed && !status.checking_everyone);
      assert_eq!(gate.panel(now).state, "Off");

      // On again, pinned: everyone is asked, flood or no flood.
      let mut pinned = form();
      pinned.everyone = true;
      assert_eq!(gate.save(pinned.validate().unwrap()).await, Ok(false));
      assert!(gate.status(now).checking_everyone);
      assert_eq!(gate.panel(now).state, "Checking everyone");
   }

   #[tokio::test]
   async fn going_back_to_the_file_forgets_what_was_saved() {
      let (gate, store, pressure) = rig(MemStore::default());
      let mut filled = form();
      filled.flood_percent = 40.0;
      filled.flood_window_minutes = 5.0;
      gate.save(filled.validate().unwrap()).await.unwrap();
      assert_eq!(pressure.limits().percent, 40);
      assert_eq!(pressure.window_minutes(), 5);

      assert_eq!(gate.use_file().await, Ok(true));
      assert!(store.row().is_none());
      assert_eq!(*gate.settings(), file());
      assert_eq!(gate.panel(1_000).saved_at, None);
      assert_eq!(pressure.limits(), limits(&file(), true));
      // Nothing was saved any more: said, and harmless.
      assert_eq!(gate.use_file().await, Ok(false));
   }

   #[tokio::test]
   async fn an_operator_lifts_a_flood_verdict_without_changing_a_setting() {
      let (gate, store, pressure) = rig(MemStore::default());
      let now = pressure::now();
      flood(&pressure, now);
      assert!(gate.lift(now));
      assert!(!gate.status(now).checking_everyone);
      assert_eq!(gate.flood_share(now), None);
      assert!(!gate.lift(now));
      // The settings are the same and nothing was written.
      assert_eq!(*gate.settings(), file());
      assert!(store.row().is_none());
      // The readings started over: it is not judged again before a whole
      // new window.
      assert!(!gate.status(now).pressure.window_ready);
   }

   #[test]
   fn without_turnstile_keys_nothing_is_raised_and_the_page_says_why() {
      let gate = keyless();
      assert!(!gate.inner.pressure.limits().automatic);
      let panel = gate.panel(1_000);
      assert!(!panel.keys && !panel.status.armed);
      assert_eq!(
         (panel.tone, panel.state.as_str()),
         (Tone::Idle, "No Turnstile keys")
      );
      assert!(panel.headline.contains("[turnstile]"));
   }

   #[tokio::test]
   async fn the_state_is_put_into_words() {
      let (gate, _, pressure) = rig(MemStore::default());
      let mut watching = form();
      watching.flood_percent = 50.0;
      watching.sustained_percent = 3.0;
      gate.save(watching.validate().unwrap()).await.unwrap();
      let now = pressure::now();
      assert_eq!(
         gate.panel(now).headline,
         "No flood. The check goes up for every visitor by itself when the fallback share reaches \
          50% over 15 min, or stays at or above 3% for 5 min in a row."
      );
      pressure.observe(40, 1_000, now - 60);
      pressure.observe(40, 1_000, now);
      let panel = gate.panel(now);
      assert_eq!((panel.tone, panel.state.as_str()), (Tone::Warn, "Watching"));
      assert_eq!(
         panel.headline,
         "The fallback share has been at or above 3% for 2 min in a row. At 5 the check goes up \
          for every visitor."
      );
      for minute in 1..=3 {
         pressure.observe(40, 1_000, now + minute * 60);
      }
      let panel = gate.panel(now + 180);
      assert_eq!(panel.state, "Checking everyone — flood");
      assert!(
         panel
            .headline
            .contains("the fallback share stayed at or above 3% for 5 min")
      );
   }

   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn the_postgres_store_keeps_one_row_and_gives_it_back() {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      assert!(url.starts_with("host=/tmp/teapot-runtime-test-"));
      let store = Arc::new(PgStore::new());
      assert_eq!(store.load().await, Ok(None));
      assert_eq!(store.clear().await, Ok(false));

      let pressure = Arc::new(Pressure::new(50, 15));
      let gate = Gate::assemble(
         &file(),
         true,
         Arc::clone(&pressure),
         Arc::clone(&store) as Arc<dyn Store>,
      );
      gate.restore().await;
      assert_eq!(*gate.settings(), file());

      let mut filled = form();
      filled.enabled = false;
      filled.flood_percent = 60.0;
      filled.watched_countries = "sg".to_owned();
      gate.save(filled.clone().validate().unwrap()).await.unwrap();
      filled.flood_percent = 70.0;
      gate.save(filled.validate().unwrap()).await.unwrap();
      let (row, saved_at) = store.load().await.unwrap().unwrap();
      assert_eq!(row["floodPercent"], 70);
      assert_eq!(row["watchedCountries"], json!(["SG"]));
      assert!(saved_at > 1_700_000_000);

      // A new process on the same database, through the door the site uses.
      let restarted = Gate::open(&file(), true, Arc::new(Pressure::new(50, 15))).await;
      assert!(!restarted.settings().enabled);
      assert_eq!(restarted.settings().flood_percent, 70);
      assert_eq!(restarted.panel(saved_at).saved_at, Some(saved_at));

      assert_eq!(restarted.use_file().await, Ok(true));
      assert_eq!(store.load().await, Ok(None));
      assert_eq!(*restarted.settings(), file());
   }
}
