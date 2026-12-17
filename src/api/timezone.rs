//! The time zone an account says its browser is in.
//!
//! X's web client sends `timezone: America/Chicago`, or wherever the
//! browser is set to, on every call it makes to `x.com` and `api.x.com`. It
//! is `Intl.DateTimeFormat().resolvedOptions().timeZone`, added by a request
//! filter of its own behind the feature switch
//! `responsive_web_timezone_header_enabled`, which the client build of
//! 2026-12-16 ships on. In a Chrome session recorded that day all 142 calls
//! that carried the account's token carried it too, set after the
//! transaction id and before nothing else.
//!
//! A call without it is one no browser makes, so every cookie session sends
//! it. Sending it changed nothing X answered that day: the `429`s it was
//! first suspected of were Cloudflare's rate limit on a visitor (see
//! [`super::exit_limits`]). It is sent because the browser does.
//!
//! One zone is configured, `[config] timezone`, for a server whose exits
//! are all in one place. With `timezoneFromExit` an account says the zone
//! of the address it leaves through instead, for exits that are not:
//! residential proxies above all. Each exit is asked, through itself, where
//! it is (`timezoneLookup`). The first call through an exit waits a moment
//! for that answer, so that an account does not say one zone and then
//! another; the configured zone is said for an exit that cannot be asked.
//! An exit is asked again a few times a day, since the address behind a
//! proxy's session can change, and keeps the zone it last answered until it
//! answers another.

use std::{
   collections::HashMap,
   sync::{
      Arc,
      PoisonError,
      RwLock,
   },
   time::Duration,
};

use axum::http::HeaderValue;
use tokio::{
   sync::watch,
   time::Instant,
};

/// The zone sent where none is configured: where this server's exits are.
pub const DEFAULT_ZONE: &str = "America/New_York";

/// What is asked, through an exit, for the zone of the address it leaves
/// from, where none is configured. It answers JSON with a `timezone`.
pub const DEFAULT_LOOKUP: &str = "https://get.geojs.io/v1/ip/geo.json";

/// How long an exit that could not be asked is left before it is asked
/// again, and how long one being asked is given before it is taken not to
/// have been.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(15 * 60);

/// How long an exit's answer stands before it is asked again. The address
/// behind a residential session changes when the provider ends the session.
const ANSWER_STANDS: Duration = Duration::from_secs(6 * 60 * 60);

/// Exits remembered before the ones long out of use are forgotten. A
/// residential session that was replaced is never asked for again.
const EXITS_KEPT: usize = 4096;

/// The longest a zone's name is. The longest in the IANA database is 32.
const LONGEST_ZONE: usize = 64;

/// Whether `name` reads as an IANA zone: `Area/Location`, with a second
/// slash for the few that have one, or `UTC`. It is checked for its shape
/// alone, which is all a header needs; whether there is such a zone is the
/// operator's to get right, and the lookup's.
#[must_use]
pub fn is_zone(name: &str) -> bool {
   if name == "UTC" {
      return true;
   }
   if name.is_empty() || name.len() > LONGEST_ZONE {
      return false;
   }
   let mut parts = 0;
   for part in name.split('/') {
      parts += 1;
      let mut bytes = part.bytes();
      if !bytes.next().is_some_and(|first| first.is_ascii_alphabetic())
         || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'+'))
      {
         return false;
      }
   }
   (2..=3).contains(&parts)
}

/// The zone in what a lookup answered: a zone and nothing else, or JSON
/// with it under `timezone` or `time_zone`, as a string or as an object
/// that names it under `id` or `name`.
#[must_use]
pub fn zone_in(answer: &str) -> Option<String> {
   let answer = answer.trim();
   if is_zone(answer) {
      return Some(answer.to_owned());
   }
   let json: serde_json::Value = serde_json::from_str(answer).ok()?;
   ["timezone", "time_zone"]
      .into_iter()
      .filter_map(|key| json.get(key))
      .find_map(|found| {
         let name = found
            .as_str()
            .or_else(|| found.get("id").and_then(serde_json::Value::as_str))
            .or_else(|| found.get("name").and_then(serde_json::Value::as_str))?
            .trim();
         is_zone(name).then(|| name.to_owned())
      })
}

/// Where the asking of an exit stands.
enum Asked {
   /// It is being asked, since then. The first time it is, the calls that
   /// leave through it wait on `first` for what it answers: the channel
   /// closes when the answer is in.
   Now {
      since: Instant,
      first: Option<watch::Sender<()>>,
   },
   /// It said where it is, then.
   Answered(Instant),
   /// It could not be asked, then.
   Unanswered(Instant),
}

impl Asked {
   /// Whether it is time to ask again.
   fn due(&self) -> bool {
      match self {
         Self::Now { since, .. } | Self::Unanswered(since) => since.elapsed() >= ASK_AGAIN_AFTER,
         Self::Answered(at) => at.elapsed() >= ANSWER_STANDS,
      }
   }

   /// When it was last asked.
   const fn at(&self) -> Instant {
      match self {
         Self::Now { since: at, .. } | Self::Answered(at) | Self::Unanswered(at) => *at,
      }
   }
}

/// What is known of where an exit is.
struct Exit {
   /// The zone it last answered. It stands while the exit is asked again,
   /// and when it then cannot be.
   zone:  Option<HeaderValue>,
   asked: Asked,
}

struct Inner {
   /// The configured zone. `None` sends no header at all.
   zone:      Option<HeaderValue>,
   from_exit: bool,
   lookup:    String,
   exits:     RwLock<HashMap<String, Exit>>,
}

/// The zone each account says it is in.
#[derive(Clone)]
pub struct Timezones {
   inner: Arc<Inner>,
}

impl Timezones {
   /// `zone` is `[config] timezone`: a zone, or nothing to send none. With
   /// `from_exit` an account says the zone of its exit where that is known,
   /// which `lookup` is asked for.
   ///
   /// # Errors
   ///
   /// When `zone` is not empty and does not read as a zone, or exits are to
   /// be asked something that is not a web address.
   pub fn new(zone: &str, from_exit: bool, lookup: &str) -> Result<Self, String> {
      let zone = zone.trim();
      let zone = match zone {
         "" | "off" | "none" => None,
         named if is_zone(named) => HeaderValue::from_str(named).ok(),
         other => {
            return Err(format!(
               "timezone {other:?} is not an IANA time zone such as {DEFAULT_ZONE}"
            ));
         },
      };
      let lookup = match lookup.trim() {
         "" => DEFAULT_LOOKUP,
         given => given,
      };
      if from_exit && !(lookup.starts_with("https://") || lookup.starts_with("http://")) {
         return Err(format!(
            "timezoneLookup {lookup:?} is not an http(s) address such as {DEFAULT_LOOKUP}"
         ));
      }
      Ok(Self {
         inner: Arc::new(Inner {
            // With no zone to send, none is looked up either.
            from_exit: from_exit && zone.is_some(),
            zone,
            lookup: lookup.to_owned(),
            exits: RwLock::new(HashMap::new()),
         }),
      })
   }

   /// Whether each exit is asked where it is.
   #[must_use]
   pub fn from_exit(&self) -> bool {
      self.inner.from_exit
   }

   /// What an exit is asked for its zone.
   #[must_use]
   pub fn lookup(&self) -> &str {
      &self.inner.lookup
   }

   /// The configured zone: what every account says where exits are not
   /// asked, and what one says whose exit has not answered.
   #[must_use]
   pub fn configured(&self) -> Option<HeaderValue> {
      self.inner.zone.clone()
   }

   /// The zone `exit` itself last answered, when it has and need not be
   /// asked again. With this in hand a call has nothing more to do.
   #[must_use]
   pub fn settled(&self, exit: &str) -> Option<HeaderValue> {
      if !self.inner.from_exit {
         return None;
      }
      let exits = self
         .inner
         .exits
         .read()
         .unwrap_or_else(PoisonError::into_inner);
      let known = exits.get(exit)?;
      if known.asked.due() {
         return None;
      }
      known.zone.clone()
   }

   /// The zone an account that leaves through `exit` says: the exit's own
   /// where it is asked for and known, the configured one otherwise.
   #[must_use]
   pub fn header(&self, exit: &str) -> Option<HeaderValue> {
      if self.inner.from_exit
         && let Some(zone) = self
            .inner
            .exits
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(exit)
            .and_then(|known| known.zone.clone())
      {
         return Some(zone);
      }
      self.inner.zone.clone()
   }

   /// Whether `exit` is to be asked where it is now, by this caller: it is
   /// asked for, and has never been, or long enough ago, and is not being
   /// asked. The caller that is told `true` asks, and says what came of it
   /// with [`Self::answered`].
   #[must_use]
   pub fn should_ask(&self, exit: &str) -> bool {
      if !self.inner.from_exit {
         return false;
      }
      let due = |known: Option<&Exit>| known.is_none_or(|known| known.asked.due());
      if !due(
         self
            .inner
            .exits
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(exit),
      ) {
         return false;
      }
      let mut exits = self
         .inner
         .exits
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      if !due(exits.get(exit)) {
         return false;
      }
      let since = Instant::now();
      match exits.get_mut(exit) {
         Some(known) => {
            // Asked before: what it said stands, and no call waits.
            known.asked = Asked::Now { since, first: None };
         },
         None => {
            if exits.len() >= EXITS_KEPT {
               // In use, an exit is asked again long before this.
               exits.retain(|_, known| known.asked.at().elapsed() < ANSWER_STANDS * 2);
            }
            let (first, _) = watch::channel(());
            exits.insert(exit.to_owned(), Exit {
               zone:  None,
               asked: Asked::Now {
                  since,
                  first: Some(first),
               },
            });
         },
      }
      true
   }

   /// Wait, no longer than `wait`, for the answer of an exit that is being
   /// asked for the first time. A call through any other returns at once.
   pub async fn first_answer(&self, exit: &str, wait: Duration) {
      if !self.inner.from_exit {
         return;
      }
      let mut answer = {
         let exits = self
            .inner
            .exits
            .read()
            .unwrap_or_else(PoisonError::into_inner);
         match exits.get(exit) {
            Some(Exit {
               asked: Asked::Now {
                  first: Some(first), ..
               },
               ..
            }) => first.subscribe(),
            _ => return,
         }
      };
      // Nothing is ever sent: the channel closes when the answer is in.
      let _ = tokio::time::timeout(wait, answer.changed()).await;
   }

   /// What `exit` answered when asked where it is: a lookup's answer, or
   /// `None` when it could not be asked. Returns the zone taken from it.
   pub fn answered(&self, exit: &str, answer: Option<&str>) -> Option<String> {
      let zone = answer.and_then(zone_in);
      let header = zone
         .as_deref()
         .and_then(|name| HeaderValue::from_str(name).ok());
      let now = Instant::now();
      let mut exits = self
         .inner
         .exits
         .write()
         .unwrap_or_else(PoisonError::into_inner);
      let known = exits.entry(exit.to_owned()).or_insert(Exit {
         zone:  None,
         asked: Asked::Unanswered(now),
      });
      // Replacing what stood closes the channel the first calls wait on.
      match header {
         Some(header) => {
            known.zone = Some(header);
            known.asked = Asked::Answered(now);
         },
         None => known.asked = Asked::Unanswered(now),
      }
      zone
   }
}

impl Default for Timezones {
   fn default() -> Self {
      Self {
         inner: Arc::new(Inner {
            zone:      Some(HeaderValue::from_static(DEFAULT_ZONE)),
            from_exit: false,
            lookup:    DEFAULT_LOOKUP.to_owned(),
            exits:     RwLock::new(HashMap::new()),
         }),
      }
   }
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_zone_is_read_by_its_shape() {
      for zone in [
         "America/New_York",
         "America/Chicago",
         "Europe/Berlin",
         "Asia/Kolkata",
         "America/Argentina/Buenos_Aires",
         "America/Port-au-Prince",
         "Etc/GMT+5",
         "Etc/GMT-14",
         "UTC",
      ] {
         assert!(is_zone(zone), "{zone}");
      }
      for not in [
         "",
         "New York",
         "America",
         "America/",
         "/New_York",
         "America//New_York",
         "America/New York",
         "America/New_York\r\nx-injected: 1",
         "a/b/c/d",
         "1/2",
         "GMT",
         "Europe/Zürich",
         &"A/".repeat(40),
      ] {
         assert!(!is_zone(not), "{not:?}");
      }
   }

   #[test]
   fn a_lookups_answer_is_read_as_text_or_as_json() {
      // As the services asked through an exit on 2026-12-16 answered.
      assert_eq!(
         zone_in("America/New_York\n").as_deref(),
         Some("America/New_York")
      );
      assert_eq!(
         zone_in(r#"{"country":"United States","city":"New York","timezone":"America\/New_York"}"#)
            .as_deref(),
         Some("America/New_York")
      );
      assert_eq!(
         zone_in(r#"{"timezone":{"id":"Europe/Berlin","abbr":"CET","utc":"+01:00"}}"#).as_deref(),
         Some("Europe/Berlin")
      );
      assert_eq!(
         zone_in(r#"{"time_zone":{"name":"Asia/Tokyo"}}"#).as_deref(),
         Some("Asia/Tokyo")
      );
      for nothing in [
         "",
         "Undefined",
         "<html>429 Too Many Requests</html>",
         r#"{"error":true,"reason":"RateLimited"}"#,
         r#"{"timezone":"somewhere"}"#,
         r#"{"timezone":null}"#,
         r#"{"timezone":"America/New_York\r\nx: y"}"#,
      ] {
         assert_eq!(zone_in(nothing), None, "{nothing:?}");
      }
   }

   #[test]
   fn the_configured_zone_is_what_every_account_says() {
      let zones = Timezones::default();
      assert!(!zones.from_exit());
      assert_eq!(zones.configured().unwrap(), "America/New_York");
      assert_eq!(zones.header("127.0.0.1:1081").unwrap(), "America/New_York");
      assert_eq!(zones.header("direct").unwrap(), "America/New_York");
      // No exit is asked anything.
      assert!(!zones.should_ask("127.0.0.1:1081"));
      assert_eq!(zones.settled("127.0.0.1:1081"), None);

      let chicago = Timezones::new(" America/Chicago ", false, "").unwrap();
      assert_eq!(chicago.header("x").unwrap(), "America/Chicago");
      assert_eq!(chicago.lookup(), DEFAULT_LOOKUP);

      // Nothing configured, nothing sent, and nothing looked up.
      for off in ["", "off", "none"] {
         let silent = Timezones::new(off, true, "").unwrap();
         assert_eq!(silent.header("x"), None);
         assert!(!silent.from_exit());
         assert!(!silent.should_ask("x"));
      }
      // What is not a zone is refused where the configuration is read, and
      // so is a lookup that is no address, where one would be asked.
      let refused = Timezones::new("New York", false, "").err().unwrap();
      assert!(refused.contains("\"New York\""), "{refused}");
      assert!(Timezones::new("auto", false, "").is_err());
      assert!(Timezones::new("UTC", true, "geojs").is_err());
      assert!(Timezones::new("UTC", false, "geojs").is_ok());
   }

   #[tokio::test(start_paused = true)]
   async fn an_exit_asked_where_it_is_says_its_own_zone_once_it_has_answered() {
      let zones = Timezones::new("America/New_York", true, "https://example.test/zone").unwrap();
      assert!(zones.from_exit());
      assert_eq!(zones.lookup(), "https://example.test/zone");
      let (berlin, tokyo) = ("gate:8000:user-session-a", "gate:8000:user-session-b");

      // Until it has answered, the configured zone stands.
      assert_eq!(zones.header(berlin).unwrap(), "America/New_York");
      assert_eq!(zones.settled(berlin), None);
      // One caller asks. The others do not, while it does.
      assert!(zones.should_ask(berlin));
      assert!(!zones.should_ask(berlin));
      assert_eq!(zones.header(berlin).unwrap(), "America/New_York");
      assert_eq!(
         zones
            .answered(berlin, Some(r#"{"timezone":"Europe/Berlin"}"#))
            .as_deref(),
         Some("Europe/Berlin")
      );
      assert_eq!(zones.header(berlin).unwrap(), "Europe/Berlin");
      assert_eq!(zones.settled(berlin).unwrap(), "Europe/Berlin");
      assert!(!zones.should_ask(berlin));
      // Every exit is asked for itself.
      assert_eq!(zones.header(tokyo).unwrap(), "America/New_York");
      assert!(zones.should_ask(tokyo));
      assert_eq!(
         zones.answered(tokyo, Some("Asia/Tokyo")).as_deref(),
         Some("Asia/Tokyo")
      );
      assert_eq!(zones.header(tokyo).unwrap(), "Asia/Tokyo");
      assert_eq!(zones.header(berlin).unwrap(), "Europe/Berlin");

      // One that cannot be asked, or answers no zone, keeps the configured
      // one and is not asked again at once, but is in time.
      for (exit, answer) in [("dead", None), ("limited", Some("<html>429</html>"))] {
         assert!(zones.should_ask(exit));
         assert_eq!(zones.answered(exit, answer), None);
         assert_eq!(zones.header(exit).unwrap(), "America/New_York");
         assert!(!zones.should_ask(exit));
         tokio::time::advance(ASK_AGAIN_AFTER).await;
         assert!(zones.should_ask(exit));
         assert!(!zones.should_ask(exit));
      }
      // The ones that answered are not asked again that soon.
      assert!(!zones.should_ask(berlin));
      assert_eq!(zones.settled(tokyo).unwrap(), "Asia/Tokyo");
   }

   #[tokio::test(start_paused = true)]
   async fn an_exit_is_asked_again_in_time_and_keeps_its_zone_meanwhile() {
      let zones = Timezones::new("America/New_York", true, "").unwrap();
      let exit = "gate:8000:user-session-a";
      assert!(zones.should_ask(exit));
      zones.answered(exit, Some("Europe/Berlin"));
      tokio::time::advance(ANSWER_STANDS - Duration::from_secs(60)).await;
      assert!(!zones.should_ask(exit));
      assert_eq!(zones.settled(exit).unwrap(), "Europe/Berlin");

      // The session's address may have changed by now. It is asked, and says
      // what it said until it says otherwise.
      tokio::time::advance(Duration::from_secs(60)).await;
      assert_eq!(zones.settled(exit), None);
      assert_eq!(zones.header(exit).unwrap(), "Europe/Berlin");
      assert!(zones.should_ask(exit));
      assert!(!zones.should_ask(exit));
      assert_eq!(zones.header(exit).unwrap(), "Europe/Berlin");
      // Unanswered this time, it keeps the zone it has.
      zones.answered(exit, None);
      assert_eq!(zones.header(exit).unwrap(), "Europe/Berlin");
      assert!(!zones.should_ask(exit));
      tokio::time::advance(ASK_AGAIN_AFTER).await;
      assert!(zones.should_ask(exit));
      zones.answered(exit, Some("Europe/Lisbon"));
      assert_eq!(zones.header(exit).unwrap(), "Europe/Lisbon");
      assert_eq!(zones.settled(exit).unwrap(), "Europe/Lisbon");

      // An asking that never came back is taken up again.
      let stuck = "gate:8000:user-session-b";
      assert!(zones.should_ask(stuck));
      assert!(!zones.should_ask(stuck));
      tokio::time::advance(ASK_AGAIN_AFTER).await;
      assert!(zones.should_ask(stuck));
   }

   #[tokio::test(start_paused = true)]
   async fn the_first_call_through_an_exit_waits_for_where_it_is() {
      let zones = Timezones::new("America/New_York", true, "").unwrap();
      let exit = "gate:8000:user-session-a";

      // Nothing is being asked: nothing to wait for.
      let before = tokio::time::Instant::now();
      zones.first_answer(exit, Duration::from_secs(5)).await;
      assert_eq!(before.elapsed(), Duration::ZERO);

      // The answer comes a second into the asking. The call that waited says
      // the exit's zone, not the configured one and then another.
      assert!(zones.should_ask(exit));
      let asked = zones.clone();
      let asking = tokio::spawn(async move {
         tokio::time::sleep(Duration::from_secs(1)).await;
         asked.answered(exit, Some("Europe/Berlin"));
      });
      zones.first_answer(exit, Duration::from_secs(5)).await;
      assert_eq!(before.elapsed(), Duration::from_secs(1));
      assert_eq!(zones.header(exit).unwrap(), "Europe/Berlin");
      asking.await.unwrap();
      // And none waits after it.
      zones.first_answer(exit, Duration::from_secs(5)).await;
      assert_eq!(before.elapsed(), Duration::from_secs(1));

      // An exit that does not answer holds a call no longer than it is given,
      // and the call goes out saying the configured zone.
      let slow = "gate:8000:user-session-b";
      assert!(zones.should_ask(slow));
      let before = tokio::time::Instant::now();
      zones.first_answer(slow, Duration::from_secs(5)).await;
      assert_eq!(before.elapsed(), Duration::from_secs(5));
      assert_eq!(zones.header(slow).unwrap(), "America/New_York");
      // An answer already in is not waited for either.
      zones.answered(slow, None);
      let before = tokio::time::Instant::now();
      zones.first_answer(slow, Duration::from_secs(5)).await;
      assert_eq!(before.elapsed(), Duration::ZERO);

      // Asked again later, no call waits: it has a zone to say meanwhile.
      tokio::time::advance(ANSWER_STANDS).await;
      assert!(zones.should_ask(exit));
      let before = tokio::time::Instant::now();
      zones.first_answer(exit, Duration::from_secs(5)).await;
      assert_eq!(before.elapsed(), Duration::ZERO);
      assert_eq!(zones.header(exit).unwrap(), "Europe/Berlin");
   }

   #[tokio::test(start_paused = true)]
   async fn exits_long_out_of_use_are_forgotten() {
      let zones = Timezones::new("America/New_York", true, "").unwrap();
      let ask = |sessions: std::ops::Range<usize>| {
         for session in sessions {
            let exit = format!("gate:8000:user-session-{session}");
            assert!(zones.should_ask(&exit));
            zones.answered(&exit, Some("Europe/Berlin"));
         }
      };
      // Half of them were replaced long ago.
      ask(0..EXITS_KEPT / 2);
      tokio::time::advance(ANSWER_STANDS * 2).await;
      ask(EXITS_KEPT / 2..EXITS_KEPT);
      assert!(zones.should_ask("gate:8000:user-session-new"));
      let kept = zones.inner.exits.read().unwrap().len();
      assert_eq!(kept, EXITS_KEPT / 2 + 1);
      assert_eq!(
         zones
            .header(&format!("gate:8000:user-session-{}", EXITS_KEPT - 1))
            .unwrap(),
         "Europe/Berlin"
      );
   }
}
