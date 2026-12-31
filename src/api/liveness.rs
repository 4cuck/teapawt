//! Cover traffic that makes a search account look like a real, foregrounded X
//! Android app rather than a pure scraper.
//!
//! Decrypted captures of the app (`12.53.0`–`12.54.3`) show that while open and
//! searching it sends far more background and telemetry calls than searches:
//! `badge_count` polls every ~30s, `HomeTimeline` refreshes, continuous
//! `/1.1/jot/client_event` batches (~every 5s) with search-funnel & linger
//! events, `SearchTypeahead`, `searchSafetyReadonly`, `fleets/v1/avatar_content`,
//! `GetPostById`, and periodic Play Integrity attempts (`GenerateAttestationNonce`
//! -> `GenerateAttestationTokenV2`). A teapot search account that only ever
//! sends `SearchTimeline` is the opposite shape, which triggers X's
//! `LatestTabSrpDenySuspendedUsers` gate.
//!
//! This worker interleaves both periodic background liveness (`liveness_round`)
//! and non-blocking search-correlated cover traffic (`note_search_liveness`)
//! over the account's own app exit (`app_exit`) carrying its `x-attest-token`
//! and `x-attest-signature`, using per-account monotonic event sequences and
//! realistic device status.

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
/// Minimum seconds between search-triggered cover bursts on the same account.
const SEARCH_COVER_COOLDOWN: Duration = Duration::from_secs(6);
/// Minimum seconds between pre-search typeahead bursts on the same account.
const PRE_SEARCH_COOLDOWN: Duration = Duration::from_secs(6);
/// How often a `signup` account fires a background Play Integrity attempt.
const PI_INTERVAL: Duration = Duration::from_secs(240);

const BADGE_URL: &str =
   "https://api.x.com/2/badge_count/badge_count.json?supports_ntab_urt=1&include_xchat_count=1";
const JOT_URL: &str = "https://api.x.com/1.1/jot/client_event";

/// Captured standard Play Integrity protobuf tokens (12.54.2/3, Dec 24) used
/// for background `GenerateAttestationTokenV2` attempts matching the app's
/// periodic attestation behavior.
const PI_TOKENS: &[&str] = &[
   "CrcCARCnMGsQrD6KL-B9W9e4Xel95AMiO-8sUwd_QqBxFkq_AE5ux0o8Mw4ht2o216YEAYa_AJl_ruQshVYRrcRIWm9ganMmoLWLdKuAl_3zevl2X5AgMHYMyQnxsotIUOcr6XPT7iqBL1LT8XcHIm5HOEeKMChXSgA3m9Z4gEUAO54DUbxFsuj20F3OFBod73AuFc1fH5RX_dFZjydfYVW86uRhmHgLJMFInz-0RQUmAjNRzPI8v7nA_kEbZTvep66D6L-C3dj-VXz0fOivcZm8wTTCQvMI4urjQKC8lbUryRX0FCoDoD4CRGbP_Nf4ZK32RAFe0_ySBPxKC04k2AUqta8a_asH-PFnEegZgXQ4oHOHflV9lk_xvpjVIkbuaW_lec3do5q0Vd1n-lH7fuSJh7W9-G1wdCQaagHJyjW9ZhnzJEUEgcP9VOkrRnSK2qjwFAFO7XqeN0qYMqvFQGTCUhRxApi9eogG1cEKgsqyjdKVSxD2veoDX_YOnpOgUalmC_szzpwXcrHbp_pb7rFauOn_zproovmtU4vpnuaD0DHD8PI",
   "CrcCARCnMGsQrD6KL-B9W9e4Xel95AMiO-8sUwd_QqBxFkq_AE5ux0o8Mw4ht2o216YEAYa_AJl_ruQshVYRrcRIWm9ganMmoLWLdKuAl_3zevl2X5AgMHYMyQnxsotIUOcr6XPT7iqBL1LT8XcHIm5HOEeKMChXSgA3m9Z4gEUAO54DUbxFsuj20F3OFBod73AuFc1fH5RX_dFZjydfYVW86uRhmHgLJMFInz-0RQUmAjNRzPI8v7nA_kEbZTvep66D6L-C3dj-VXz0fOivcZm8wTTCQvMI4urjQKC8lbUryRX0FCoDoD4CRGbP_Nf4ZK32RAFe0_ySBPxKC04k2AUqta8a_asH-PFnEegZgXQ4oHOHflV9lk_xvpjVIkbuaW_lec3do5q0Vd1n-lH7fuSJh7W9-G1wdCQaaQHJyjW9Ed0eV1vVFM_QAQkL4aHaL6ctIprw45yy1JNU4JMO3M6Go3oQ-urSxXF9ZLKc1d1aaJkMhUNCA0OdtuZ-HfUe9OWwMe7cJ3REIj41Bn7cYhDuxBn8SYEr8dMIcmDDVSuPyRV9FQ",
];

/// A plausible first-page `HomeTimeline` refresh: no cursor, nothing seen, and a
/// device status whose values are patched from the account's own device.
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
   /// Lean toward the capture's ratio: every account frequently, with home,
   /// search telemetry, and jot almost every time.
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
         Self::Match => (Duration::from_secs(90), 70, 90),
      }
   }
}

#[derive(Clone)]
struct AccountJotState {
   start_ms:          i64,
   seq:               u32,
   safety_checked:    bool,
   last_pi_at:        Option<Instant>,
   last_pre_search:   Option<Instant>,
   last_search_cover: Option<Instant>,
}

/// The liveness setting in force, the per-account schedule, and persistence.
pub struct Liveness {
   enabled: AtomicBool,
   mode:    AtomicU8,
   /// When each account was last pinged, so pings are spread not bursted.
   last:    StdMutex<HashMap<i64, Instant>>,
   /// Per-account telemetry state (sequence numbers, start timestamp, safety/PI).
   states:  StdMutex<HashMap<i64, AccountJotState>>,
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
         states:  StdMutex::new(HashMap::new()),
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

   fn alloc_events(&self, id: i64, count: u32) -> (i64, u32) {
      let now_ms = now_unix_ms();
      let mut states = self.states.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      let entry = states.entry(id).or_insert_with(|| AccountJotState {
         start_ms:          now_ms,
         seq:               0,
         safety_checked:    false,
         last_pi_at:        None,
         last_pre_search:   None,
         last_search_cover: None,
      });
      // Reset session start if idle > 2h so sequence numbers stay realistic.
      if now_ms - entry.start_ms > 7_200_000 {
         entry.start_ms = now_ms;
         entry.seq = 0;
      }
      let first_seq = entry.seq.saturating_add(1);
      entry.seq = entry.seq.saturating_add(count);
      (entry.start_ms, first_seq)
   }

   fn take_safety_check_due(&self, id: i64) -> bool {
      let now_ms = now_unix_ms();
      let mut states = self.states.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      let entry = states.entry(id).or_insert_with(|| AccountJotState {
         start_ms:          now_ms,
         seq:               0,
         safety_checked:    false,
         last_pi_at:        None,
         last_pre_search:   None,
         last_search_cover: None,
      });
      if entry.safety_checked {
         false
      } else {
         entry.safety_checked = true;
         true
      }
   }

   fn claim_search_cover(&self, id: i64) -> bool {
      let now = Instant::now();
      let now_ms = now_unix_ms();
      let mut states = self.states.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      let entry = states.entry(id).or_insert_with(|| AccountJotState {
         start_ms:          now_ms,
         seq:               0,
         safety_checked:    false,
         last_pi_at:        None,
         last_pre_search:   None,
         last_search_cover: None,
      });
      if entry
         .last_search_cover
         .is_some_and(|at| now.duration_since(at) < SEARCH_COVER_COOLDOWN)
      {
         false
      } else {
         entry.last_search_cover = Some(now);
         true
      }
   }

   fn claim_pre_search(&self, id: i64) -> bool {
      let now = Instant::now();
      let now_ms = now_unix_ms();
      let mut states = self.states.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      let entry = states.entry(id).or_insert_with(|| AccountJotState {
         start_ms:          now_ms,
         seq:               0,
         safety_checked:    false,
         last_pi_at:        None,
         last_pre_search:   None,
         last_search_cover: None,
      });
      if entry
         .last_pre_search
         .is_some_and(|at| now.duration_since(at) < PRE_SEARCH_COOLDOWN)
      {
         false
      } else {
         entry.last_pre_search = Some(now);
         true
      }
   }

   fn claim_pi_due(&self, id: i64) -> Option<usize> {
      let now = Instant::now();
      let now_ms = now_unix_ms();
      let mut states = self.states.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
      let entry = states.entry(id).or_insert_with(|| AccountJotState {
         start_ms:          now_ms,
         seq:               0,
         safety_checked:    false,
         last_pi_at:        None,
         last_pre_search:   None,
         last_search_cover: None,
      });
      if entry
         .last_pi_at
         .is_some_and(|at| now.duration_since(at) < PI_INTERVAL)
      {
         None
      } else {
         entry.last_pi_at = Some(now);
         let idx = usize::try_from(id.unsigned_abs() % PI_TOKENS.len() as u64).unwrap_or(0);
         Some(idx)
      }
   }
}

fn now_unix_ms() -> i64 {
   i64::try_from(time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000)
      .unwrap_or(0)
}

/// Whether to replay the two captured Play Integrity blobs to X's integrity
/// endpoint as background liveness. Off unless `TEAPOT_LIVENESS_PI` is a truthy
/// value (`1`/`true`/`yes`/`on`): see the call site in [`ApiClient::liveness_round`].
fn pi_replay_enabled() -> bool {
   std::env::var("TEAPOT_LIVENESS_PI").is_ok_and(|v| {
      matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on")
   })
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

/// Extract up to 20 unique user `rest_id`s and one tweet `rest_id` from a
/// `SearchTimeline` JSON body (either raw Android or converted web shape).
pub(super) fn extract_search_entities(body: &str) -> (Vec<String>, Option<String>) {
   let mut user_ids = Vec::new();
   for marker in [r#""user_results":{"rest_id":""#, r#""rest_id":""#] {
      if user_ids.len() >= 20 {
         break;
      }
      let mut rest = body;
      while let Some(pos) = rest.find(marker) {
         let after = &rest[pos + marker.len()..];
         if let Some(end) = after.find('"') {
            let candidate = &after[..end];
            if (5..=21).contains(&candidate.len())
               && candidate.bytes().all(|b| b.is_ascii_digit())
               && !user_ids.iter().any(|held| held == candidate)
            {
               user_ids.push(candidate.to_owned());
               if user_ids.len() >= 20 {
                  break;
               }
            }
            rest = &after[end..];
         } else {
            break;
         }
      }
   }

   let tweet_id = body.find(r#""entry_id":"tweet-"#).and_then(|pos| {
      let after = &body[pos + r#""entry_id":"tweet-"#.len()..];
      let end = after.find('"')?;
      let candidate = &after[..end];
      ((10..=22).contains(&candidate.len()) && candidate.bytes().all(|b| b.is_ascii_digit()))
         .then(|| candidate.to_owned())
   });

   (user_ids, tweet_id)
}

/// Extract a clean human-like typeahead string from a complex search query.
fn clean_typeahead_term(raw: &str) -> Option<String> {
   for token in raw.split_whitespace() {
      let trimmed = token.trim_matches(|c: char| matches!(c, '(' | ')' | '"' | '\''));
      if trimmed.is_empty()
         || trimmed.starts_with('-')
         || trimmed.contains(':')
         || trimmed.eq_ignore_ascii_case("OR")
         || trimmed.eq_ignore_ascii_case("AND")
      {
         continue;
      }
      let clean = trimmed.trim_start_matches('#');
      if clean.chars().count() >= 2 && clean.len() <= 32 {
         return Some(clean.to_owned());
      }
   }
   None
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

   /// Send realistic pre-search cover traffic (`searchSafetyReadonly` on first
   /// use and `SearchTypeahead`) on the account's own sticky exit right before
   /// a non-paginated Android `SearchTimeline` executes.
   pub(super) async fn pre_search_liveness(&self, session: &SessionLease, query: &str) {
      if !self.sessions.is_search_session(session.id) || !self.liveness().claim_pre_search(session.id) {
         return;
      }
      let _ = tokio::time::timeout(Duration::from_millis(900), async {
         if self.liveness().take_safety_check_due(session.id)
            && let Some(uid) = self.known_user_id(session.id).await
         {
            let url = android::safety_readonly_url(&uid);
            self
               .app_get_on_exit(session, &url, android::Form::Rest, false)
               .await;
         }
         if let Some(term) = clean_typeahead_term(query) {
            let ta_url = android::typeahead_url(&term);
            self
               .app_get_on_exit(session, &ta_url, android::Form::Get, false)
               .await;
            let jitter_ms = 140 + u64::from(roll(session.id, 0x33) % 120);
            sleep(Duration::from_millis(jitter_ms)).await;
         }
      })
      .await;
   }

   /// Trigger asynchronous, non-blocking post-search cover traffic
   /// (`fleets/v1/avatar_content`, search-funnel `jot/client_event`, and
   /// occasional `GetPostById`) right after a real search executes on `session_id`.
   pub(super) fn note_search_liveness(&self, session_id: i64, query: String, body_text: &str) {
      if !self.sessions.is_search_session(session_id) || !self.liveness().claim_search_cover(session_id) {
         return;
      }
      let (user_ids, tweet_id) = extract_search_entities(body_text);
      let api = self.clone();
      tokio::spawn(async move {
         let Ok(session) = api.sessions.acquire_id(session_id, LIVENESS_KEY).await else {
            return;
         };
         if api.liveness().take_safety_check_due(session_id)
            && let Some(uid) = api.known_user_id(session_id).await
         {
            let url = android::safety_readonly_url(&uid);
            api.app_get_on_exit(&session, &url, android::Form::Rest, false)
               .await;
         }
         if !user_ids.is_empty() {
            let av_url = android::avatar_content_url(&user_ids);
            api.app_get_on_exit(&session, &av_url, android::Form::Rest, false)
               .await;
         }
         let jot = search_jot_body(&api.liveness(), session_id, &query, session.signup.as_deref());
         let _ = api.send_app_telemetry(&session, JOT_URL, &jot).await;
         if let Some(tid) = tweet_id
            && now_unix_ms() % 3 == 0
         {
            let post_url = android::get_post_url(&tid);
            api.app_get_on_exit(&session, &post_url, android::Form::Get, false)
               .await;
         }
         drop(session);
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
         // Background Play Integrity replay is OFF by default: the pool only has
         // two captured `GenerateAttestationTokenV2` blobs (12.54.2/3, Dec 24),
         // and POSTing one of two static, now-stale attestation objects to X's
         // integrity endpoint from thousands of accounts is a replay/farm tell
         // that outweighs the realism. The per-account forged `x-attest-token`
         // (keybox) already attests every app call. Set `TEAPOT_LIVENESS_PI=1`
         // to restore the old behavior once fresh per-account tokens exist.
         let mut pi_attempted = None;
         if pi_replay_enabled()
            && session.signup.is_some()
            && let Some(idx) = self.liveness().claim_pi_due(id)
         {
            pi_attempted = self.attempt_play_integrity(&session, PI_TOKENS[idx]).await;
         }
         if pi_attempted.is_some() || roll(id, 0x22) < jot_odds {
            self.liveness_jot(&session, pi_attempted).await;
         }
         drop(session);
         // Spread the slice across the tick rather than firing it at once.
         sleep(Duration::from_millis(250)).await;
      }
   }

   /// The ~30s badge poll, a plain app GET.
   pub(super) async fn liveness_badge(&self, session: &SessionLease) {
      self.poll_badge(session, BADGE_URL).await;
   }

   /// A home-timeline refresh, the app's `POST` with a believable body.
   async fn liveness_home(&self, session: &SessionLease) {
      let Some(home) = android::query(android::HOME_KEY) else {
         return;
      };
      let url = format!("{}/{}", endpoints::API_URL, home.resolved_path());
      let body = home_body_live(session.signup.as_deref(), session.id);
      self.refresh_home(session, &url, &body).await;
   }

   /// A multi-event `client_event` telemetry log with incrementing sequence
   /// numbers, device status, and optional Play Integrity outcome events.
   async fn liveness_jot(&self, session: &SessionLease, pi_outcome: Option<bool>) {
      let body = background_jot_body(
         &self.liveness(),
         session.id,
         session.signup.as_deref(),
         pi_outcome,
      );
      let _ = self.send_app_telemetry(session, JOT_URL, &body).await;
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

/// Live [`home_body`] with realistic per-ping session depth and session time.
fn home_body_live(signup: Option<&crate::types::Signup>, id: i64) -> String {
   let mut body = home_body(signup);
   let tick = (now_unix_ms().unsigned_abs() ^ id.unsigned_abs()) % 37;
   let sess_time = 8 + tick;
   let depth = tick % 3;
   body = body.replace(
      r#"\"curr_session_depth\":0,\"curr_session_time\":12"#,
      &format!(r#"\"curr_session_depth\":{depth},\"curr_session_time\":{sess_time}"#),
   );
   body
}

/// Device status JSON fragment for `jot/client_event` items.
fn jot_device_status(signup: Option<&crate::types::Signup>) -> serde_json::Value {
   let number = |name: &str| {
      signup
         .and_then(|s| s.device.rest.get(name))
         .and_then(serde_json::Value::as_f64)
   };
   let battery = number("batteryLevel").unwrap_or(0.68);
   let brightness = number("screenBrightness").unwrap_or(0.41);
   let free_mb = number("storageFreeBytes").map_or(94_037.0, |v| (v / 1_048_576.0).round());
   let max_mb = number("storageTotalBytes").map_or(228_166.0, |v| (v / 1_048_576.0).round());
   let cellular = signup.is_some_and(|s| {
      s.device
         .rest
         .get("cellularData")
         .and_then(serde_json::Value::as_bool)
         == Some(true)
   });
   serde_json::json!({
      "audio_route": "speaker",
      "available_storage": free_mb,
      "battery_level": (battery * 100.0).round() / 100.0,
      "brightness_level": (brightness * 1000.0).round() / 1000.0,
      "is_charging": false,
      "max_storage": max_mb,
      "network_type": if cellular { "cellular" } else { "wifi" },
      "video_muted": true,
      "volume_level": 0.5
   })
}

fn encode_jot_events(
   id: i64,
   start_ms: i64,
   first_seq: u32,
   signup: Option<&crate::types::Signup>,
   specs: &[(&str, Option<&str>)],
) -> String {
   let now_ms = now_unix_ms();
   let session = android::install_uuid("jot session", &id.to_string());
   let status = jot_device_status(signup);
   let events: Vec<serde_json::Value> = specs
      .iter()
      .enumerate()
      .map(|(offset, (name, query))| {
         let seq = first_seq + u32::try_from(offset).unwrap_or(0);
         let ts = now_ms + i64::try_from(offset * 15).unwrap_or(0);
         let mut obj = serde_json::json!({
            "_category_": "client_event",
            "ts": ts,
            "event_name": name,
            "session_id": session,
            "client_event_sequence_number": seq,
            "client_event_sequence_start_timestamp": start_ms,
            "format_version": 2,
            "mobile_details": { "orientation": 1 },
            "device_status": status,
         });
         if let Some(q) = query
            && let Some(map) = obj.as_object_mut()
         {
            map.insert("query".to_owned(), serde_json::json!(q));
            map.insert("message".to_owned(), serde_json::json!(q));
         }
         obj
      })
      .collect();
   let log = serde_json::to_string(&events).unwrap_or_else(|_| "[]".to_owned());
   format!(
      "log={}&lang=en&client_sent_at_ms={now_ms}&mode=embedded",
      urlencode(&log)
   )
}

fn background_jot_body(
   liveness: &Liveness,
   id: i64,
   signup: Option<&crate::types::Signup>,
   pi_outcome: Option<bool>,
) -> String {
   let mut specs: Vec<(&str, Option<&str>)> = vec![
      ("android:app::::become_active", None),
      ("android:app:badge:update:all:zero", None),
      ("android:home:home:::impression", None),
      ("android:home:home:stream:linger:results", None),
   ];
   if let Some(succeeded) = pi_outcome {
      specs.push(("android:attestation:::generate:create_nonce", None));
      specs.push(("android:attestation:::generate:nonce_acquired", None));
      specs.push(("android:attestation:::generate:generating_attestation", None));
      specs.push(("android:attestation:::generate:success", None));
      if !succeeded {
         specs.push(("android:attestation:::generate:token_failure", None));
         specs.push(("android:attestation:::generate:retry_scheduled", None));
      }
   }
   let (start_ms, first_seq) =
      liveness.alloc_events(id, u32::try_from(specs.len()).unwrap_or(1));
   encode_jot_events(id, start_ms, first_seq, signup, &specs)
}

fn search_jot_body(
   liveness: &Liveness,
   id: i64,
   query: &str,
   signup: Option<&crate::types::Signup>,
) -> String {
   let q_opt = (!query.is_empty()).then_some(query);
   let specs: [(&str, Option<&str>); 6] = [
      ("android:search::search_box::search", q_opt),
      ("android:search::::impression", None),
      ("android:search:search_filter_top:::impression", None),
      ("android:search:search_filter_top:::get_initial", None),
      ("android:search:search_filter_top:stream::results", None),
      ("android:search:search_filter_top:stream:linger:results", None),
   ];
   let (start_ms, first_seq) =
      liveness.alloc_events(id, u32::try_from(specs.len()).unwrap_or(6));
   encode_jot_events(id, start_ms, first_seq, signup, &specs)
}

/// A plausible `client_event` payload for `id`, with a fresh timestamp and the
/// account's own session id, url-encoded as the `log` form field.
#[cfg(test)]
fn jot_body(id: i64) -> String {
   let now_ms = now_unix_ms();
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
      Liveness,
      MAX_PER_TICK,
      Mode,
      clean_typeahead_term,
      extract_search_entities,
      home_body,
      home_body_live,
      jot_body,
      longest_idle,
      search_jot_body,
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
      assert!(body.contains("client_event"), "{body}");
      assert!(body.contains("become_active"), "{body}");
      assert!(body.contains("session_id"), "{body}");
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
      assert!(home_body_live(Some(&signup), 7).contains("battery_level"));
   }

   #[test]
   fn a_jot_session_id_is_stable_per_account_and_distinct_across_them() {
      assert_eq!(session_of(&jot_body(7)), session_of(&jot_body(7)));
      assert_ne!(session_of(&jot_body(7)), session_of(&jot_body(8)));
   }

   #[test]
   fn longest_idle_serves_never_pinged_first_and_skips_the_recent() {
      let base = Instant::now();
      let later = base + Duration::from_secs(600);
      let mut last = HashMap::new();
      last.insert(1_i64, later);
      last.insert(2_i64, base);
      let gap = Duration::from_secs(150);
      let due = longest_idle(&last, &[1, 2, 3], later, gap);
      assert_eq!(due, vec![3, 2], "1 is within the gap; 3 (never) sorts before 2");
   }

   #[test]
   fn longest_idle_caps_a_large_pool_to_one_tick() {
      let now = Instant::now();
      let last = HashMap::new();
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

   #[test]
   fn search_entities_and_typeahead_terms_extract_cleanly() {
      let body = r#"{"entry_id":"tweet-2136345795339182081","user_results":{"rest_id":"1137770852450295808"}}"#;
      let (users, tweet) = extract_search_entities(body);
      assert_eq!(users, vec!["1137770852450295808"]);
      assert_eq!(tweet.as_deref(), Some("2136345795339182081"));
      assert_eq!(
         clean_typeahead_term("since:2026-12-26 (filter:links -filter:replies) (#Sweepstakes OR #sweeps)"),
         Some("Sweepstakes".to_owned())
      );
      assert_eq!(clean_typeahead_term("since:2026-12-26 -filter:replies"), None);
   }

   #[tokio::test]
   async fn search_jot_body_increments_sequence_numbers_and_carries_search_events() {
      let liv = Liveness {
         enabled: std::sync::atomic::AtomicBool::new(true),
         mode:    std::sync::atomic::AtomicU8::new(1),
         last:    std::sync::Mutex::new(HashMap::new()),
         states:  std::sync::Mutex::new(HashMap::new()),
         db:      tokio::sync::Mutex::new(None),
         error:   std::sync::RwLock::new(None),
      };
      let first = search_jot_body(&liv, 9, "cats", None);
      let second = search_jot_body(&liv, 9, "dogs", None);
      assert!(first.contains("search_box") && first.contains("linger"));
      assert!(first.contains("client_event_sequence_number%22%3A1"));
      assert!(second.contains("client_event_sequence_number%22%3A7"));
   }
}
