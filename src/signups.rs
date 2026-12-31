//! How the accounts the register tool made were created, and what became of
//! each: the page at `/admin/stats/signups`.
//!
//! An account is imported with the whole record of its signup
//! ([`crate::types::Signup`]): the proxy, the provider and network behind it,
//! the phone, the mailbox. Set beside which of them X has suspended, and after
//! how many searches, that says which of those to stop using.
//!
//! The searches and restrictions teapot logs are deleted after 30 days
//! ([`crate::stats`]). What they say of these accounts is written to
//! `signup_outcomes` as it happens, and that is kept.

use std::{
   collections::BTreeMap,
   env,
   sync::Arc,
   time::Duration,
};

use serde::Serialize;
use serde_json::Value;
use tokio::{
   sync::Mutex,
   time::{
      MissedTickBehavior,
      interval,
   },
};
use tokio_postgres::{
   Client,
   NoTls,
   Row,
};

use crate::stats::Restriction;

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";
const REFRESH_EVERY: Duration = Duration::from_secs(60);
/// A minute of searches is counted once nothing more can be added to it.
const SETTLED_SECS: i64 = 120;
/// Fewer accounts than this with a verdict say little about what they share.
pub const FEW: usize = 10;
/// What a group is called whose accounts came without the detail.
pub const NOT_RECORDED: &str = "Not recorded";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS signup_outcomes (
   account_id bigint PRIMARY KEY,
   searches bigint NOT NULL DEFAULT 0,
   empty bigint NOT NULL DEFAULT 0,
   rate_limited bigint NOT NULL DEFAULT 0,
   counted_to bigint NOT NULL DEFAULT 0,
   ended_at bigint,
   ended_kind smallint,
   evidence text
);
CREATE INDEX IF NOT EXISTS account_sessions_signup_idx
   ON account_sessions (ordinal) WHERE body ? 'signup';
";

const ADD_ACCOUNTS: &str = "
INSERT INTO signup_outcomes (account_id)
SELECT id FROM account_sessions WHERE body ? 'signup'
ON CONFLICT (account_id) DO NOTHING";

/// Add the searches of the minutes since the last count, up to `$1`.
const COUNT_SEARCHES: &str = "
UPDATE signup_outcomes o
SET searches = o.searches + m.non_empty,
    empty = o.empty + m.empty,
    rate_limited = o.rate_limited + m.rate_limited
FROM (
   SELECT s.session_id,
          sum(s.non_empty)::bigint AS non_empty,
          sum(s.empty)::bigint AS empty,
          sum(s.rate_limited)::bigint AS rate_limited
   FROM stats_search_account_minutes s
   JOIN signup_outcomes w ON w.account_id = s.session_id
   WHERE s.minute_unix > w.counted_to AND s.minute_unix <= $1
   GROUP BY s.session_id
) m
WHERE o.account_id = m.session_id";

const NOTE_COUNTED: &str = "UPDATE signup_outcomes SET counted_to = $1 WHERE counted_to < $1";

/// Note the first verdict against each account (`$1`) since it was last found
/// well (`$2`). One noted before stays, whatever has been deleted since, until
/// the account is found well after it.
const NOTE_ENDINGS: &str = "
WITH known AS (
   SELECT e.session_id, max(e.observed_unix) FILTER (WHERE e.kind = $2) AS well_at
   FROM stats_account_events e
   JOIN signup_outcomes w ON w.account_id = e.session_id
   WHERE e.kind = $2 OR e.kind = ANY($1)
   GROUP BY e.session_id
), ending AS (
   SELECT DISTINCT ON (e.session_id) e.session_id, e.observed_unix, e.kind, e.evidence
   FROM stats_account_events e
   JOIN known USING (session_id)
   WHERE e.kind = ANY($1) AND e.observed_unix > coalesce(known.well_at, 0)
   ORDER BY e.session_id, e.observed_unix, e.id
)
UPDATE signup_outcomes o
SET ended_at = ending.observed_unix, ended_kind = ending.kind, evidence = ending.evidence
FROM known LEFT JOIN ending USING (session_id)
WHERE o.account_id = known.session_id
   AND (o.ended_at IS NULL OR known.well_at >= o.ended_at)";

const LOAD: &str = "
SELECT s.id, coalesce(s.body->>'username', ''), s.imported_at, s.import_batch_id, s.body->'signup',
       coalesce(o.searches, 0), coalesce(o.empty, 0), coalesce(o.rate_limited, 0),
       o.ended_at, o.ended_kind, o.evidence,
       coalesce((l.body->>'suspended')::boolean, false),
       coalesce((l.body->>'rejected')::boolean, false),
       coalesce((l.body->>'search_banned')::boolean, false),
       nullif(b.pool, '')
FROM account_sessions s
LEFT JOIN signup_outcomes o ON o.account_id = s.id
LEFT JOIN session_limits l ON l.id = s.id
LEFT JOIN account_import_batches b ON b.id = s.import_batch_id
WHERE s.body ? 'signup' AND ($1::bigint IS NULL OR s.id = $1)
ORDER BY s.ordinal DESC";

/// One thing the accounts can be compared by.
pub struct Dimension {
   pub key:   &'static str,
   pub label: &'static str,
   read:      fn(&Value) -> Option<String>,
}

pub const DIMENSIONS: &[Dimension] = &[
   Dimension {
      key:   "provider",
      label: "Proxy provider",
      read:  provider,
   },
   Dimension {
      key:   "isp",
      label: "ISP",
      read:  isp,
   },
   Dimension {
      key:   "route",
      label: "Provider and ISP",
      read:  |signup| Some(format!("{} · {}", provider(signup)?, isp(signup)?)),
   },
   Dimension {
      key:   "onboarding",
      label: "Onboarding",
      read:  |signup| Some(onboarding(signup).to_owned()),
   },
   Dimension {
      key:   "protocol",
      label: "Proxy protocol",
      read:  |signup| text(signup, "/proxy/protocol"),
   },
   Dimension {
      key:   "country",
      label: "Proxy country",
      read:  |signup| text(signup, "/proxy/country").map(|code| code.to_uppercase()),
   },
   Dimension {
      key:   "phone",
      label: "Phone",
      read:  phone,
   },
   Dimension {
      key:   "brand",
      label: "Phone brand",
      read:  |signup| {
         text(signup, "/device/brand").or_else(|| text(signup, "/device/manufacturer"))
      },
   },
   Dimension {
      key:   "android",
      label: "Android version",
      read:  |signup| {
         text(signup, "/device/app/androidRelease")
            .or_else(|| text(signup, "/device/release"))
            .map(|release| format!("Android {release}"))
      },
   },
   Dimension {
      key:   "contact",
      label: "Signed up with",
      read:  contact,
   },
   Dimension {
      key:   "keybox",
      label: "Keybox brand",
      read:  |signup| text(signup, "/keybox_brand"),
   },
   Dimension {
      key:   "app",
      label: "App version",
      read:  |signup| text(signup, "/device/app/version"),
   },
   Dimension {
      key:   "seed",
      label: "Creation seed",
      read:  |signup| text(signup, "/device/seed"),
   },
];

/// The text or number at `pointer`, if there is one.
pub fn text(signup: &Value, pointer: &str) -> Option<String> {
   match signup.pointer(pointer)? {
      Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
      Value::Number(number) => Some(number.to_string()),
      _ => None,
   }
}

fn provider(signup: &Value) -> Option<String> {
   text(signup, "/proxy/provider")
      .or_else(|| text(signup, "/proxy/ip").filter(|address| address == "direct"))
}

/// A network by its number too: one company has several.
fn isp(signup: &Value) -> Option<String> {
   let name = text(signup, "/proxy/name").or_else(|| text(signup, "/proxy/org"));
   let number = text(signup, "/proxy/asn").map(|number| format!("AS{number}"));
   match (name, number) {
      (Some(name), Some(number)) => Some(format!("{name} ({number})")),
      (name, number) => name.or(number),
   }
}

/// The name a phone is sold under, and its model where that is another.
fn phone(signup: &Value) -> Option<String> {
   let model = text(signup, "/device/model")?;
   Some(match text(signup, "/device/deviceName") {
      Some(name) if name.contains(&model) => name,
      Some(name) => format!("{name} ({model})"),
      None => model,
   })
}

/// How much of the app's onboarding the register tool took it through.
fn onboarding(signup: &Value) -> &'static str {
   let Some(done) = signup.get("onboarding") else {
      return "Account only";
   };
   if done.get("completed_at").is_some_and(|at| !at.is_null()) {
      "Finished"
   } else if done.get("first_search_sent") == Some(&Value::Bool(true)) {
      "All but the search after it"
   } else if done.pointer("/timelines/0").is_some() {
      "Timelines, no first search"
   } else {
      "Failed"
   }
}

/// The mail service of the address, which is not itself something shared.
fn contact(signup: &Value) -> Option<String> {
   if text(signup, "/contact/kind").as_deref() == Some("phone") {
      return Some("Phone number".to_owned());
   }
   let address = text(signup, "/contact/value")?;
   let (_, service) = address.rsplit_once('@')?;
   Some(service.to_lowercase())
}

/// Where an account stands with X.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
   /// It has searched, and nothing has been said against it.
   Alive,
   /// It has yet to get a search result, so it says nothing either way.
   Untried,
   /// X suspended it, refused its sign-in, or will not let it search.
   Lost,
}

#[derive(Clone, Debug, Serialize)]
pub struct SignupRow {
   pub id:           i64,
   pub username:     String,
   pub created_at:   Option<i64>,
   pub imported_at:  Option<i64>,
   pub batch:        Option<i64>,
   /// The pool it was imported into.
   pub pool:         Option<String>,
   /// What it is compared by, under the key of each [`Dimension`] it has.
   pub facts:        BTreeMap<&'static str, String>,
   pub searches:     i64,
   pub empty:        i64,
   pub rate_limited: i64,
   pub standing:     Standing,
   pub ended_at:     Option<i64>,
   pub ended_as:     Option<&'static str>,
   pub evidence:     Option<String>,
   /// The timelines it picked in onboarding.
   pub timelines:    Vec<String>,
   /// The record of the signup, as it was imported.
   #[serde(skip)]
   pub signup:       Value,
}

/// What is stored of an account, as [`LOAD`] reads it.
#[derive(Default)]
struct Stored {
   id:            i64,
   username:      String,
   imported_at:   Option<i64>,
   batch:         Option<i64>,
   signup:        Value,
   searches:      i64,
   empty:         i64,
   rate_limited:  i64,
   ended_at:      Option<i64>,
   ended_kind:    Option<i16>,
   evidence:      Option<String>,
   suspended:     bool,
   rejected:      bool,
   search_banned: bool,
   pool:          Option<String>,
}

impl Stored {
   fn read(row: &Row) -> Result<Self, tokio_postgres::Error> {
      Ok(Self {
         id:            row.try_get(0)?,
         username:      row.try_get(1)?,
         imported_at:   row.try_get(2)?,
         batch:         row.try_get(3)?,
         signup:        row.try_get(4)?,
         searches:      row.try_get(5)?,
         empty:         row.try_get(6)?,
         rate_limited:  row.try_get(7)?,
         ended_at:      row.try_get(8)?,
         ended_kind:    row.try_get(9)?,
         evidence:      row.try_get(10)?,
         suspended:     row.try_get(11)?,
         rejected:      row.try_get(12)?,
         search_banned: row.try_get(13)?,
         pool:          row.try_get(14)?,
      })
   }
}

impl From<Stored> for SignupRow {
   fn from(stored: Stored) -> Self {
      // The account's own flags are there before the log has been read.
      let ended = stored
         .ended_kind
         .and_then(Restriction::from_i16)
         .or_else(|| stored.suspended.then_some(Restriction::Suspended))
         .or_else(|| stored.rejected.then_some(Restriction::CredentialsRejected))
         .or_else(|| stored.search_banned.then_some(Restriction::SearchBanned));
      Self {
         id:           stored.id,
         username:     stored.username,
         created_at:   stored.signup.get("created_at").and_then(Value::as_i64),
         imported_at:  stored.imported_at,
         batch:        stored.batch,
         pool:         stored.pool,
         facts:        DIMENSIONS
            .iter()
            .filter_map(|dimension| Some((dimension.key, (dimension.read)(&stored.signup)?)))
            .collect(),
         searches:     stored.searches,
         empty:        stored.empty,
         rate_limited: stored.rate_limited,
         standing:     if ended.is_some() {
            Standing::Lost
         } else if stored.searches > 0 {
            Standing::Alive
         } else {
            Standing::Untried
         },
         ended_at:     stored.ended_at,
         ended_as:     ended.map(Restriction::label),
         evidence:     stored.evidence,
         timelines:    stored
            .signup
            .pointer("/onboarding/timelines")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|name| name.as_str().map(str::to_owned))
            .collect(),
         signup:       stored.signup,
      }
   }
}

impl SignupRow {
   /// How long after it was created X was first seen to have ended it.
   #[must_use]
   pub fn lived_secs(&self) -> Option<i64> {
      let start = self.created_at.or(self.imported_at)?;
      Some((self.ended_at? - start).max(0))
   }

   #[must_use]
   pub fn fact(&self, key: &str) -> &str {
      self.facts.get(key).map_or(NOT_RECORDED, String::as_str)
   }

   /// How it was made, in a line.
   #[must_use]
   pub fn summary(&self) -> String {
      ["provider", "isp", "phone"]
         .iter()
         .filter_map(|key| self.facts.get(key).map(String::as_str))
         .collect::<Vec<_>>()
         .join(" · ")
   }
}

/// The accounts that have one thing in common.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Group {
   pub value:                String,
   pub total:                usize,
   pub alive:                usize,
   pub untried:              usize,
   pub lost:                 usize,
   pub searches:             i64,
   /// Of the lost: half got no more results than this.
   pub median_searches_lost: Option<i64>,
   /// Of the lost: half lasted no longer than this from their creation.
   pub median_life_secs:     Option<i64>,
}

impl Group {
   fn of(value: &str, rows: &[&SignupRow]) -> Self {
      let count = |standing| rows.iter().filter(|row| row.standing == standing).count();
      let lost = || rows.iter().filter(|row| row.standing == Standing::Lost);
      Self {
         value:                value.to_owned(),
         total:                rows.len(),
         alive:                count(Standing::Alive),
         untried:              count(Standing::Untried),
         lost:                 count(Standing::Lost),
         searches:             rows.iter().map(|row| row.searches).sum(),
         median_searches_lost: median(lost().map(|row| row.searches).collect()),
         median_life_secs:     median(lost().filter_map(|row| row.lived_secs()).collect()),
      }
   }

   /// The accounts that say something: the ones lost, and the ones that have
   /// searched and were not.
   #[must_use]
   pub const fn judged(&self) -> usize {
      self.alive + self.lost
   }

   #[must_use]
   pub fn lost_percent(&self) -> Option<f64> {
      (self.judged() > 0).then(|| 100.0 * self.lost as f64 / self.judged() as f64)
   }
}

fn median(mut values: Vec<i64>) -> Option<i64> {
   values.sort_unstable();
   values.get(values.len().checked_sub(1)? / 2).copied()
}

/// All of `rows` as one group.
#[must_use]
pub fn overall(rows: &[SignupRow]) -> Group {
   Group::of("All", &rows.iter().collect::<Vec<_>>())
}

/// `rows` by what they have for `key`, the largest group first.
#[must_use]
pub fn groups(rows: &[SignupRow], key: &str) -> Vec<Group> {
   let mut by_value: BTreeMap<&str, Vec<&SignupRow>> = BTreeMap::new();
   for row in rows {
      by_value.entry(row.fact(key)).or_default().push(row);
   }
   let mut groups: Vec<Group> = by_value
      .into_iter()
      .map(|(value, rows)| Group::of(value, &rows))
      .collect();
   groups.sort_by_key(|group| (group.value == NOT_RECORDED, std::cmp::Reverse(group.total)));
   groups
}

/// Reads the signups, and keeps what became of them.
pub struct SignupLog {
   db: Mutex<Option<Client>>,
}

impl SignupLog {
   /// Start keeping the outcomes. Nothing waits for it.
   #[must_use]
   pub fn open() -> Arc<Self> {
      let this = Arc::new(Self {
         db: Mutex::new(None),
      });
      let log = Arc::clone(&this);
      tokio::spawn(async move {
         let mut every = interval(REFRESH_EVERY);
         every.set_missed_tick_behavior(MissedTickBehavior::Delay);
         let mut failing = false;
         loop {
            every.tick().await;
            match log.refresh().await {
               Ok(()) => failing = false,
               Err(err) if !failing => {
                  failing = true;
                  tracing::warn!("signup outcomes were not updated: {err}");
               },
               Err(_) => {},
            }
         }
      });
      this
   }

   async fn connect() -> Result<Client, tokio_postgres::Error> {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned());
      let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
      tokio::spawn(async move {
         if connection.await.is_err() {
            tracing::warn!("postgres signup connection closed");
         }
      });
      client.batch_execute(SCHEMA).await?;
      Ok(client)
   }

   async fn with<T>(
      &self,
      work: impl AsyncFnOnce(&mut Client) -> Result<T, tokio_postgres::Error>,
   ) -> Result<T, String> {
      let said = |err: tokio_postgres::Error| {
         err.as_db_error().map_or_else(
            || "postgres: connection failed".to_owned(),
            |db| format!("postgres: {}", db.message()),
         )
      };
      let mut db = self.db.lock().await;
      if db.as_ref().is_none_or(Client::is_closed) {
         *db = Some(Self::connect().await.map_err(said)?);
      }
      let Some(client) = db.as_mut() else {
         return Err("postgres: no connection".to_owned());
      };
      work(client).await.map_err(said)
   }

   /// Write down what the logs have come to say since the last time.
   async fn refresh(&self) -> Result<(), String> {
      let now = time::OffsetDateTime::now_utc().unix_timestamp();
      let settled = now - now.rem_euclid(60) - SETTLED_SECS;
      let endings = [
         Restriction::Suspended as i16,
         Restriction::CredentialsRejected as i16,
         Restriction::SearchBanned as i16,
      ];
      self
         .with(async |client| {
            let tx = client.transaction().await?;
            tx.execute(ADD_ACCOUNTS, &[]).await?;
            tx.execute(COUNT_SEARCHES, &[&settled]).await?;
            tx.execute(NOTE_COUNTED, &[&settled]).await?;
            tx.execute(NOTE_ENDINGS, &[
               &endings.as_slice(),
               &(Restriction::Reinstated as i16),
            ])
            .await?;
            tx.commit().await
         })
         .await
   }

   /// Every account imported with its signup, the newest first, or the one
   /// with this `id`.
   pub async fn load(&self, id: Option<i64>) -> Result<Vec<SignupRow>, String> {
      self
         .with(async |client| {
            client
               .query(LOAD, &[&id])
               .await?
               .iter()
               .map(|row| Stored::read(row).map(SignupRow::from))
               .collect()
         })
         .await
   }
}

#[cfg(test)]
pub(crate) mod tests {
   use serde_json::json;

   use super::*;

   fn signup(provider: &str, asn: i64) -> Value {
      json!({
         "created_at": 1_798_209_538,
         "keybox_brand": "oneplus",
         "guest_token": "2136446000000000000",
         "contact": { "kind": "email", "value": "Someone@Outlook.com" },
         "device": {
            "brand": "google",
            "model": "Pixel 10 Pro XL",
            "deviceName": "Google Pixel 10 Pro XL",
            "seed": "deadbeef1234",
            "app": { "version": "12.54.2-prod.01", "androidRelease": "16" }
         },
         "proxy": {
            "provider": provider, "protocol": "socks5", "ip": "203.0.113.10", "asn": asn,
            "org": "ATT-INTERNET4", "name": "AT&T Enterprises, LLC", "session": "0a1b2c3d4e5f",
            "host": "198.51.100.7", "port": 1002, "country": "us"
         }
      })
   }

   /// An account of `provider`'s that was lost after `lost_after` results, or
   /// has had `searches` and is well.
   pub(crate) fn row(id: i64, provider: &str, searches: i64, lost: bool) -> SignupRow {
      Stored {
         id,
         username: format!("made_{id}"),
         imported_at: Some(1_798_209_600),
         signup: signup(provider, 7018),
         searches,
         ended_at: lost.then_some(1_798_209_538 + 60 * id),
         ended_kind: lost.then_some(Restriction::Suspended as i16),
         evidence: lost.then(|| "refused by the gate".to_owned()),
         ..Stored::default()
      }
      .into()
   }

   #[test]
   fn a_signup_is_read_for_what_it_shares_with_others() {
      let made = row(1, "evomi", 3, false);
      for (key, value) in [
         ("provider", "evomi"),
         ("isp", "AT&T Enterprises, LLC (AS7018)"),
         ("route", "evomi · AT&T Enterprises, LLC (AS7018)"),
         ("protocol", "socks5"),
         ("country", "US"),
         ("phone", "Google Pixel 10 Pro XL"),
         ("brand", "google"),
         ("android", "Android 16"),
         ("contact", "outlook.com"),
         ("keybox", "oneplus"),
         ("app", "12.54.2-prod.01"),
         ("seed", "deadbeef1234"),
      ] {
         assert_eq!(made.fact(key), value, "{key}");
      }
      assert_eq!(made.facts.len(), DIMENSIONS.len());
      assert_eq!(made.created_at, Some(1_798_209_538));
      assert_eq!(
         made.summary(),
         "evomi · AT&T Enterprises, LLC (AS7018) · Google Pixel 10 Pro XL"
      );

      // One from before the proxy was written down, and one that had none.
      let mut older = signup("evomi", 7018);
      older.as_object_mut().unwrap().remove("proxy");
      assert_eq!(provider(&older), None);
      older["proxy"] = json!({ "ip": "direct", "asn": "" });
      assert_eq!(provider(&older).as_deref(), Some("direct"));
      assert_eq!(isp(&older), None);
      older["contact"] = json!({ "kind": "phone", "value": "+14155550100" });
      assert_eq!(contact(&older).as_deref(), Some("Phone number"));
      older["device"]["deviceName"] = "Xiaomi 15".into();
      older["device"]["model"] = "24129PN74G".into();
      assert_eq!(phone(&older).as_deref(), Some("Xiaomi 15 (24129PN74G)"));
   }

   #[test]
   fn a_group_counts_what_became_of_its_accounts() {
      let mut rows = vec![
         row(1, "soax", 10, true),
         row(2, "soax", 12, true),
         row(3, "soax", 40, true),
         row(4, "soax", 90, false),
         row(5, "evomi", 0, false),
      ];
      let mut unknown = row(6, "x", 5, false);
      unknown.facts.remove("provider");
      rows.push(unknown);

      let by_provider = groups(&rows, "provider");
      let names: Vec<&str> = by_provider.iter().map(|group| group.value.as_str()).collect();
      assert_eq!(names, ["soax", "evomi", NOT_RECORDED]);
      let soax = &by_provider[0];
      assert_eq!((soax.total, soax.alive, soax.lost, soax.untried), (4, 1, 3, 0));
      assert_eq!((soax.searches, soax.median_searches_lost), (152, Some(12)));
      assert_eq!(soax.median_life_secs, Some(120));
      assert_eq!(soax.lost_percent(), Some(75.0));
      // One that has not searched yet is no sign that its provider is good.
      assert_eq!((by_provider[1].untried, by_provider[1].lost_percent()), (1, None));
      assert_eq!(overall(&rows).total, 6);
   }

   #[test]
   fn an_account_s_own_flags_count_before_the_log_does() {
      let made = |change: fn(&mut Stored)| {
         let mut stored = Stored::default();
         change(&mut stored);
         SignupRow::from(stored)
      };
      assert_eq!(made(|_| {}).standing, Standing::Untried);
      assert_eq!(made(|it| it.searches = 1).standing, Standing::Alive);
      for (record, shown) in [
         (json!({}), "Account only"),
         (json!({ "onboarding": { "timelines": [], "error": "topics: HTTP 403" } }), "Failed"),
         (
            json!({ "onboarding": { "timelines": ["Pets"], "first_search_sent": false } }),
            "Timelines, no first search",
         ),
         (
            json!({ "onboarding": { "timelines": ["Pets"], "first_search_sent": true } }),
            "All but the search after it",
         ),
         (
            json!({ "onboarding": { "timelines": ["Pets", "Soccer"], "completed_at": 1 } }),
            "Finished",
         ),
      ] {
         let made = SignupRow::from(Stored {
            signup: record,
            ..Stored::default()
         });
         assert_eq!(made.fact("onboarding"), shown);
         assert_eq!(made.timelines.is_empty(), matches!(shown, "Account only" | "Failed"));
      }
      let suspended = made(|it| it.suspended = true);
      assert_eq!(suspended.standing, Standing::Lost);
      assert_eq!(suspended.ended_as, Some(Restriction::Suspended.label()));
      assert_eq!(suspended.lived_secs(), None);
      assert_eq!(made(|it| it.rejected = true).standing, Standing::Lost);
   }

   /// The queries themselves: searches are counted once, a verdict outlives
   /// the log it was read from, and one that is taken back is dropped.
   #[tokio::test]
   #[ignore = "requires a fresh isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn outcomes_outlive_the_logs_they_are_read_from() {
      let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
      assert!(url.starts_with("host=/tmp/teapot-runtime-test-"));
      let _accounts = crate::accounts::AccountStore::connect().await.unwrap();
      let _stats = crate::stats::StatsStore::connect().await.unwrap();
      let log = SignupLog {
         db: Mutex::new(None),
      };
      let run = async |sql: String| {
         log.with(async |client| client.batch_execute(&sql).await)
            .await
            .unwrap();
      };
      run("CREATE TABLE IF NOT EXISTS session_limits (id bigint PRIMARY KEY, body jsonb)".into())
         .await;
      let record = signup("evomi", 7018).to_string().replace('\'', "''");
      for id in [1, 2] {
         run(format!(
            "INSERT INTO account_sessions (id, body, imported_at) VALUES ({id}, \
             jsonb_build_object('username', 'made_{id}', 'signup', '{record}'::jsonb), 1798209600)"
         ))
         .await;
      }
      run(r#"INSERT INTO account_sessions (id, body) VALUES (3, '{"username":"bought"}')"#.into())
         .await;

      let minute = |ago: i64| {
         let now = time::OffsetDateTime::now_utc().unix_timestamp();
         now - now.rem_euclid(60) - 60 * ago
      };
      let search = async |id: i64, ago: i64, found: i64| {
         run(format!(
            "INSERT INTO stats_search_account_minutes (minute_unix, session_id, non_empty, empty, \
             rate_limited) VALUES ({}, {id}, {found}, 1, 0)",
            minute(ago)
         ))
         .await;
      };
      let event = async |id: i64, ago: i64, kind: Restriction, said: &str| {
         run(format!(
            "INSERT INTO stats_account_events (session_id, kind, observed_unix, endpoint, \
             evidence) VALUES ({id}, {}, {}, 'x', '{said}')",
            kind as i16,
            minute(ago)
         ))
         .await;
      };
      let one = async |id: i64| log.load(Some(id)).await.unwrap().remove(0);

      search(1, 30, 7).await;
      search(1, 20, 4).await;
      search(3, 20, 4).await;
      // This minute is not over, and is left for the next count.
      search(1, 0, 100).await;
      event(1, 19, Restriction::Suspended, "first").await;
      event(1, 18, Restriction::Suspended, "second").await;
      for _ in 0..3 {
         log.refresh().await.unwrap();
      }
      let all = log.load(None).await.unwrap();
      assert_eq!(all.iter().map(|row| row.id).collect::<Vec<_>>(), [2, 1]);
      assert_eq!(all[0].standing, Standing::Untried);
      let lost = one(1).await;
      assert_eq!((lost.searches, lost.empty, lost.standing), (11, 2, Standing::Lost));
      assert_eq!((lost.ended_at, lost.evidence.as_deref()), (Some(minute(19)), Some("first")));
      assert_eq!(lost.fact("provider"), "evomi");

      // The logs are emptied, as they are after 30 days.
      run("DELETE FROM stats_account_events; DELETE FROM stats_search_account_minutes".into())
         .await;
      log.refresh().await.unwrap();
      let kept = one(1).await;
      assert_eq!((kept.searches, kept.standing), (11, Standing::Lost));

      // Found well after all, and then suspended again.
      event(1, 10, Restriction::Reinstated, "well").await;
      log.refresh().await.unwrap();
      assert_eq!(one(1).await.standing, Standing::Alive);
      event(1, 5, Restriction::Suspended, "again").await;
      log.refresh().await.unwrap();
      assert_eq!(one(1).await.evidence.as_deref(), Some("again"));

      // An import of the same record again fills in what the first one lacked.
      let line = |proxy: bool| {
         let mut record = signup("soax", 21928);
         record["username"] = "again1".into();
         record["oauth_token"] = "1234567890123456789-abcDEF0123456789abcDEF01234567".into();
         record["oauth_secret"] = "z9Y8x7W6v5U4t3S2r1Q0p9O8n7M6l5K4j3I2h1G0ABCDE".into();
         let device = record["device"].as_object_mut().unwrap();
         for name in ["userAgent", "clientUuid", "trustedDeviceId", "deviceId", "osVersionNumber"] {
            device.insert(name.to_owned(), "x".into());
         }
         for name in ["versionCode", "flavor", "apiVersion"] {
            device["app"][name] = "1".into();
         }
         if !proxy {
            record.as_object_mut().unwrap().remove("proxy");
         }
         record.to_string()
      };
      run("INSERT INTO account_migrations VALUES ('legacy-v1') ON CONFLICT DO NOTHING".into()).await;
      let pool = crate::types::AccountPool::Search;
      let first = _accounts.import_text(&line(false), pool).await.unwrap();
      assert_eq!((first.imported, first.duplicates), (1, 0));
      let made = log.load(None).await.unwrap().remove(0);
      assert_eq!((made.fact("provider"), made.pool.as_deref()), (NOT_RECORDED, Some("search")));
      let second = _accounts.import_text(&line(true), pool).await.unwrap();
      assert_eq!((second.imported, second.duplicates), (0, 1));
      assert_eq!(one(made.id).await.fact("provider"), "soax");
   }
}
