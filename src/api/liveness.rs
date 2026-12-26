//! Cover traffic that makes a search account look like a real, foregrounded X
//! Android app rather than a pure scraper.
//!
//! A capture of the app shows that, while open, it sends far more background
//! traffic than searches: a `badge_count` poll every ~30s, frequent
//! `HomeTimeline` refreshes, and a steady stream of `/1.1/jot` client-event
//! telemetry — in a 28-second browse, ~24 telemetry calls, 6 home refreshes and
//! a badge poll against 6 searches. A teapot search account that only ever sends
//! `SearchTimeline` is the opposite shape, which is a strong bot signal.
//!
//! It sends the badge poll, a `HomeTimeline` refresh, and the `/1.1/jot`
//! telemetry the app does — all answered `200` on an account signed in by OAuth
//! or cookie. The telemetry is the subtle one: X takes it under the app's
//! **bearer** token, not the account's own auth (an authenticated
//! `auth_token`/`ct0`/csrf is answered `404`), so it goes out like the app's
//! own app-level log ([`super::client::ApiClient::send_app_telemetry`]).
//!
//! This worker interleaves that footprint for each active search account, over
//! the same residential exit its searches leave through (a phone has one
//! address) and carrying the same `x-attest-token`, so the account presents one
//! coherent app session. Responses are ignored; the point is the pattern.
//!
//! It is paced so as not to storm X or the residential providers: **light** (the
//! default) touches each account about every ten minutes; **match** leans toward
//! the capture's ratio. An operator sets it on `/admin/stats/liveness`.

use std::{
   collections::HashMap,
   sync::{
      Arc,
      Mutex as StdMutex,
      RwLock,
      atomic::{
         AtomicBool,
         AtomicU8,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use serde::Serialize;
use tokio::time::sleep;
use tokio_postgres::{
   Client,
   NoTls,
};

use super::{
   SessionLease,
   android,
   endpoints,
};

/// How often the worker wakes to send a slice of accounts their cover traffic.
const TICK: Duration = Duration::from_secs(30);
/// The most accounts pinged in one tick, so a large pool does not burst.
const MAX_PER_TICK: usize = 40;

const BADGE_URL: &str =
   "https://api.x.com/2/badge_count/badge_count.json?supports_ntab_urt=1&include_xchat_count=1";
const JOT_URL: &str = "https://api.x.com/1.1/jot/client_event";
/// A plausible first-page `HomeTimeline` refresh: no cursor, nothing seen, and a
/// device status whose values only need to be believable, not real. The feature
/// flags are the app's for 12.54.2.
const HOME_BODY: &str = concat!(
   r#"{"variables":"{\"count\":30,\"cursor\":null,\"request_context\":\"\",\"autoplay_enabled\":true,"#,
   r#"\"include_can_pay\":true,\"seen_tweet_ids\":[],\"topic_ids\":null,\"tag\":null,\"include_cta\":false,"#,
   r#"\"display_size\":{\"dpi\":560,\"height\":3120,\"width\":1440},\"device_status\":{\"audio_route\":\"speaker\","#,
   r#"\"available_storage\":94037.0,\"battery_level\":0.62,\"brightness_level\":0.41,\"curr_session_depth\":0,"#,
   r#"\"curr_session_time\":12,\"is_charging\":false,\"max_storage\":228166.0,\"network_type\":\"wifi\","#,
   r#"\"video_muted\":true,\"volume_level\":0.5}}","features":"{\"android_immersive_media_player_playlist_enabled\":true,"#,
   r#"\"android_profile_dark_images_fetch_enabled\":false,\"grok_edit_with_grok_button_under_post_include_grok_image_annotation_in_graphql\":false,"#,
   r#"\"grok_translations_android_bio_auto_translation_is_enabled\":false,\"grok_translations_community_note_auto_translation_is_enabled\":true,"#,
   r#"\"grok_translations_community_note_translation_is_enabled\":true,\"grok_translations_post_auto_translation_is_enabled\":true,"#,
   r#"\"immersive_video_status_linkable_timestamps\":true,\"media_upload_video_editor_v2_song_pill_enabled\":true,"#,
   r#"\"subscriptions_feature_can_gift_premium\":false,\"unified_cards_destination_url_params_enabled\":true,"#,
   r#"\"x_android_conversation_quick_reply_bar_enabled\":false,\"x_android_jetfuel_supplementary_frame_enabled\":false,"#,
   r#"\"x_elections_post_context_enabled\":true,\"x_lite_profile_work_experience_enabled\":true,"#,
   r#"\"x_lite_quick_promote_analytics_banner_enabled\":false,\"x_sports_post_context_enabled\":true}"}"#,
);

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS liveness_settings (
   id smallint PRIMARY KEY CHECK (id = 1),
   enabled boolean NOT NULL,
   mode text NOT NULL
);
";

/// How heavily to interleave cover traffic.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
   /// Touch each account about every ten minutes; home/jot only sometimes.
   Light,
   /// Lean toward the capture's ratio: every account more often, with home and
   /// jot most times.
   Match,
}

impl Mode {
   /// Parse the wire value; anything but `match` is the light default.
   #[must_use]
   pub fn parse(value: &str) -> Self {
      if value.eq_ignore_ascii_case("match") {
         Self::Match
      } else {
         Self::Light
      }
   }

   /// The wire value stored and sent in the admin form.
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Light => "light",
         Self::Match => "match",
      }
   }

   /// The label the admin panel shows.
   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Light => "light",
         Self::Match => "match the app",
      }
   }

   /// How long between pings of one account, and the odds a ping also refreshes
   /// the home timeline and logs telemetry (the badge poll goes on every ping).
   const fn shape(self) -> (Duration, u32, u32) {
      match self {
         Self::Light => (Duration::from_secs(600), 20, 45),
         Self::Match => (Duration::from_secs(150), 70, 85),
      }
   }
}

/// The liveness setting in force, the per-account schedule, and persistence.
pub struct Liveness {
   enabled: AtomicBool,
   mode:    AtomicU8,
   /// When each account was last pinged, so pings are spread not bursted.
   last:    StdMutex<HashMap<i64, Instant>>,
   db:      tokio::sync::Mutex<Option<Client>>,
   /// Set once the store could not be read, for the panel to show.
   error:   RwLock<Option<String>>,
}

/// What the admin panel renders and its data route returns.
#[derive(Clone, Debug, Serialize)]
pub struct LivenessPanel {
   pub enabled:     bool,
   pub mode:        Mode,
   pub store_error: Option<String>,
}

impl Liveness {
   /// Build it with the compiled default (on, light) and lay the saved setting
   /// over it.
   pub async fn open() -> Arc<Self> {
      let this = Arc::new(Self {
         enabled: AtomicBool::new(true),
         mode:    AtomicU8::new(0),
         last:    StdMutex::new(HashMap::new()),
         db:      tokio::sync::Mutex::new(None),
         error:   RwLock::new(None),
      });
      this.restore().await;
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
            tracing::warn!("postgres liveness connection closed");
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
            Ok(db.query_opt("SELECT enabled, mode FROM liveness_settings WHERE id = 1", &[]).await?)
         })
         .await;
      match read {
         Ok(Some(row)) => {
            let enabled: bool = row.try_get(0).unwrap_or(true);
            let mode: String = row.try_get(1).unwrap_or_else(|_| "light".to_owned());
            self.enabled.store(enabled, Ordering::Relaxed);
            self.mode.store(u8::from(Mode::parse(&mode) == Mode::Match), Ordering::Relaxed);
         },
         Ok(None) => {},
         Err(err) => self.note_error(err),
      }
   }

   #[must_use]
   pub fn enabled(&self) -> bool {
      self.enabled.load(Ordering::Relaxed)
   }

   #[must_use]
   pub fn mode(&self) -> Mode {
      if self.mode.load(Ordering::Relaxed) == 1 {
         Mode::Match
      } else {
         Mode::Light
      }
   }

   /// Change the setting and persist it.
   pub async fn save(&self, enabled: bool, mode: Mode) -> Result<(), String> {
      self
         .with(async |db| {
            db.execute(
               "INSERT INTO liveness_settings (id, enabled, mode) VALUES (1, $1, $2)
                ON CONFLICT (id) DO UPDATE SET enabled = EXCLUDED.enabled, mode = EXCLUDED.mode",
               &[&enabled, &mode.as_str()],
            )
            .await
            .map(|_| ())
         })
         .await?;
      self.enabled.store(enabled, Ordering::Relaxed);
      self.mode.store(u8::from(mode == Mode::Match), Ordering::Relaxed);
      *self.error.write().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
      Ok(())
   }

   #[must_use]
   pub fn panel(&self) -> LivenessPanel {
      LivenessPanel {
         enabled:     self.enabled(),
         mode:        self.mode(),
         store_error: self.error.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
      }
   }

   /// Accounts due a ping now, as [`longest_idle`] picks them.
   fn due(&self, ids: &[i64], gap: Duration) -> Vec<i64> {
      let last = self.last.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      longest_idle(&last, ids, Instant::now(), gap)
   }

   fn mark(&self, id: i64) {
      self
         .last
         .lock()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .insert(id, Instant::now());
   }
}

/// A tiny deterministic roll in `0..100` from an account id and a salt, so a
/// given account's choices are stable but spread across the pool.
fn roll(id: i64, salt: u64) -> u32 {
   let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ salt;
   for byte in id.to_le_bytes() {
      hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
   }
   u32::try_from(hash % 100).unwrap_or(0)
}

/// The accounts due a ping, longest-idle first and capped to [`MAX_PER_TICK`],
/// so a pool larger than a tick's capacity still rotates evenly instead of
/// starving its tail: an account never pinged is maximally idle and sorts
/// ahead of any that has been.
fn longest_idle(last: &HashMap<i64, Instant>, ids: &[i64], now: Instant, gap: Duration) -> Vec<i64> {
   let idle = |id: &i64| last.get(id).map_or(Duration::MAX, |seen| now.duration_since(*seen));
   let mut due: Vec<i64> = ids.iter().copied().filter(|id| idle(id) >= gap).collect();
   due.sort_by_key(|id| std::cmp::Reverse(idle(id)));
   due.truncate(MAX_PER_TICK);
   due
}

impl super::ApiClient {
   /// Run the liveness worker: every [`TICK`], give a capped, spread slice of
   /// active search accounts the app's background traffic.
   pub fn spawn_liveness(&self) {
      let api = self.clone();
      tokio::spawn(async move {
         loop {
            if api.liveness().enabled() {
               api.liveness_round().await;
            }
            sleep(TICK).await;
         }
      });
   }

   async fn liveness_round(&self) {
      let mode = self.liveness().mode();
      let (gap, home_odds, jot_odds) = mode.shape();
      let ids = self.sessions.search_session_ids();
      let due = self.liveness().due(&ids, gap);
      for id in due {
         self.liveness().mark(id);
         // A lease under a key of its own, so cover traffic never spends search
         // quota or blocks a search waiting on the account. Skip it if it is
         // resting, rejected, or busy — the pattern is nicety, never a cost.
         let Ok(session) = self.sessions.acquire_id(id, LIVENESS_KEY).await else {
            continue;
         };
         self.liveness_badge(&session).await;
         if roll(id, 0x11) < home_odds {
            self.liveness_home(&session).await;
         }
         if roll(id, 0x22) < jot_odds {
            self.liveness_jot(&session).await;
         }
         drop(session);
         // Spread the slice across the tick rather than firing it at once.
         sleep(Duration::from_millis(250)).await;
      }
   }

   /// The ~30s badge poll, a plain app GET.
   async fn liveness_badge(&self, session: &SessionLease) {
      self.poll_badge(session, BADGE_URL).await;
   }

   /// A home-timeline refresh, the app's `POST` with a believable body.
   async fn liveness_home(&self, session: &SessionLease) {
      let Some(home) = android::query(android::HOME_KEY) else {
         return;
      };
      let url = format!("{}/{}", endpoints::API_URL, home.resolved_path());
      let body = home_body(session.signup.as_deref());
      self.refresh_home(session, &url, &body).await;
   }

   /// A `client_event` telemetry log, the app's biggest footprint, with a fresh
   /// per-account payload.
   async fn liveness_jot(&self, session: &SessionLease) {
      let _ = self.send_app_telemetry(session, JOT_URL, &jot_body(session.id)).await;
   }
}

/// [`HOME_BODY`] with the screen and battery of the phone an account was
/// created on, where that is known.
fn home_body(signup: Option<&crate::types::Signup>) -> String {
   let Some(signup) = signup else {
      return HOME_BODY.to_owned();
   };
   let number = |name: &str| signup.device.rest.get(name).and_then(serde_json::Value::as_f64);
   let mut body = HOME_BODY.to_owned();
   if let (Some(width), Some(height), Some(density)) =
      (number("width"), number("height"), number("density"))
   {
      body = body.replace(
         r#"\"dpi\":560,\"height\":3120,\"width\":1440"#,
         &format!(
            r#"\"dpi\":{:.0},\"height\":{height:.0},\"width\":{width:.0}"#,
            density * 160.0
         ),
      );
   }
   if let Some(battery) = number("batteryLevel") {
      body = body.replace(
         r#"\"battery_level\":0.62"#,
         &format!(r#"\"battery_level\":{battery:.2}"#),
      );
   }
   if let Some(free) = number("storageFreeBytes") {
      body = body.replace(
         r#"\"available_storage\":94037.0"#,
         &format!(r#"\"available_storage\":{:.0}"#, free / 1_048_576.0),
      );
   }
   if let Some(total) = number("storageTotalBytes") {
      body = body.replace(
         r#"\"max_storage\":228166.0"#,
         &format!(r#"\"max_storage\":{:.0}"#, total / 1_048_576.0),
      );
   }
   if signup
      .device
      .rest
      .get("cellularData")
      .and_then(serde_json::Value::as_bool)
      == Some(true)
   {
      body = body.replace(r#"\"network_type\":\"wifi\""#, r#"\"network_type\":\"cellular\""#);
   }
   body
}

/// A plausible `client_event` payload for `id`, with a fresh timestamp and the
/// account's own session id, url-encoded as the `log` form field.
fn jot_body(id: i64) -> String {
   let now_ms = time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
   let session = android::install_uuid("jot session", &id.to_string());
   let log = format!(
      r#"[{{"_category_":"client_event","ts":{now_ms},"event_name":"android:app::::become_active","session_id":"{session}","client_event_sequence_number":1,"client_event_sequence_start_timestamp":{now_ms},"format_version":2,"mobile_details":{{"orientation":1}}}}]"#
   );
   format!("log={}&client_sent_at_ms={now_ms}&mode=embedded", urlencode(&log))
}

/// Percent-encode everything that is not an unreserved character, as a form
/// value must be.
fn urlencode(value: &str) -> String {
   let mut out = String::with_capacity(value.len());
   for byte in value.bytes() {
      if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
         out.push(byte as char);
      } else {
         use std::fmt::Write as _;
         let _ = write!(out, "%{byte:02X}");
      }
   }
   out
}

/// The rate-limit key liveness leases take, apart from any real call.
const LIVENESS_KEY: &str = "android:liveness";

#[cfg(test)]
mod tests {
   use std::{
      collections::HashMap,
      time::{
         Duration,
         Instant,
      },
   };

   use super::{
      HOME_BODY,
      MAX_PER_TICK,
      Mode,
      home_body,
      jot_body,
      longest_idle,
      urlencode,
   };

   #[test]
   fn urlencode_keeps_unreserved_and_escapes_the_rest() {
      assert_eq!(urlencode("aZ09-_.~"), "aZ09-_.~");
      assert_eq!(urlencode("a b"), "a%20b");
      assert_eq!(urlencode(r#"{"k":"v"}"#), "%7B%22k%22%3A%22v%22%7D");
   }

   #[test]
   fn a_jot_body_is_a_log_form_of_one_become_active_event() {
      let body = jot_body(1234);
      assert!(body.starts_with("log="), "{body}");
      // Unreserved runs — letters, digits, `_` — survive url-encoding, so the
      // event's telltale names are still literally present in the form value.
      assert!(body.contains("client_event"), "{body}");
      assert!(body.contains("become_active"), "{body}");
      assert!(body.contains("session_id"), "{body}");
      // The JSON's structural bytes must be escaped, not raw.
      assert!(!body.contains('{') && !body.contains('"'), "{body}");
   }

   /// The session id a jot body carries, dug out of the url-encoded form.
   fn session_of(body: &str) -> &str {
      let (_, after) = body
         .split_once("session_id%22%3A%22")
         .expect("a session_id field");
      after.split_once("%22").expect("a closing quote").0
   }

   #[test]
   fn a_home_refresh_names_the_screen_of_the_account_s_own_phone() {
      let signup: crate::types::Signup = serde_json::from_str(
         r#"{"device":{"width":1080,"height":2400,"density":3,"batteryLevel":0.69,"storageTotalBytes":472105342112,"storageFreeBytes":148673251328,"cellularData":true}}"#,
      )
      .unwrap();
      let body = home_body(Some(&signup));
      assert!(
         body.contains(r#"\"display_size\":{\"dpi\":480,\"height\":2400,\"width\":1080}"#),
         "{body}"
      );
      assert!(body.contains(r#"\"battery_level\":0.69,"#), "{body}");
      assert!(body.contains(r#"\"available_storage\":141786,"#), "{body}");
      assert!(body.contains(r#"\"max_storage\":450235,"#), "{body}");
      assert!(body.contains(r#"\"network_type\":\"cellular\""#), "{body}");
      let read: serde_json::Value = serde_json::from_str(&body).unwrap();
      let variables = read["variables"].as_str().unwrap();
      assert!(serde_json::from_str::<serde_json::Value>(variables).is_ok());
      assert_eq!(home_body(None), HOME_BODY);
   }

   #[test]
   fn a_jot_session_id_is_stable_per_account_and_distinct_across_them() {
      assert_eq!(session_of(&jot_body(7)), session_of(&jot_body(7)));
      assert_ne!(session_of(&jot_body(7)), session_of(&jot_body(8)));
   }

   #[test]
   fn longest_idle_serves_never_pinged_first_and_skips_the_recent() {
      // Build times by advancing from a base so no `Instant` goes before boot.
      let base = Instant::now();
      let later = base + Duration::from_secs(600);
      let mut last = HashMap::new();
      last.insert(1_i64, later); // pinged "now": idle 0
      last.insert(2_i64, base); // pinged 600s ago: idle 600s
      // id 3 never pinged: maximally idle.
      let gap = Duration::from_secs(150);
      let due = longest_idle(&last, &[1, 2, 3], later, gap);
      assert_eq!(due, vec![3, 2], "1 is within the gap; 3 (never) sorts before 2");
   }

   #[test]
   fn longest_idle_caps_a_large_pool_to_one_tick() {
      let now = Instant::now();
      let last = HashMap::new(); // nobody pinged: every id is due
      let ids: Vec<i64> = (0..(MAX_PER_TICK as i64 + 25)).collect();
      let due = longest_idle(&last, &ids, now, Duration::from_secs(150));
      assert_eq!(due.len(), MAX_PER_TICK);
   }

   #[test]
   fn match_mode_is_denser_than_light() {
      let (light_gap, light_home, light_jot) = Mode::Light.shape();
      let (match_gap, match_home, match_jot) = Mode::Match.shape();
      assert!(match_gap < light_gap);
      assert!(match_home > light_home);
      assert!(match_jot > light_jot);
      assert_eq!(Mode::parse("match"), Mode::Match);
      assert_eq!(Mode::parse("LIGHT"), Mode::Light);
      assert_eq!(Mode::parse("whatever"), Mode::Light);
   }
}
