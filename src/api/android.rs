//! Calls as X's Android app makes them, and their answers as the web client's.
//!
//! X's Android app has queries of its own, on `api.x.com`, for nearly
//! everything the web client asks. An operator chooses which client calls go
//! out as ([`SendAs`]): the web client, the app for searches alone, or the app
//! for everything in [`QUERIES`]. A call that goes out as the app's is the
//! app's in full: its query, variables, features and headers, over its TLS and
//! HTTP/2 ([`profile`]).
//!
//! All of it is read from the app on Android 17; the version strings it
//! presents are live-set, updated on `/admin/stats/version` without a rebuild
//! ([`Identity`], [`crate::android_version`]). Searches, post pages, profile
//! timelines and every header are as a phone (a Samsung Galaxy S24 Ultra)
//! sent them in recordings of 2026-12-22, -23 and -24 (12.54.2-prod.01). The
//! other queries are not in those recordings: their documents, ids and
//! variables are read from the app's code, and their features by the rule that
//! holds for each one recorded, that a query is sent the flags its document
//! names.
//!
//! The `x-attest-token` that proves to X the app runs on a real phone is
//! attached by [`super::client`] after these headers, from an operator keybox
//! ([`crate::api::attestation`]); the `x-attest-signature` the app adds on a
//! `POST` is not sent. What is signed in here is, for accounts held as cookies
//! alone, the `OAuth` 1.0a token the app is given at login. Signed-in calls
//! carry no `x-guest-token`: the app
//! only keeps one in memory for two hours after a logged-out start. The app
//! goes on sending that one once it is signed in, searches included, so an
//! account imported with the phone it was created on
//! ([`crate::types::Signup`]) presents that phone ([`present`]) and its
//! signup's guest token, renewed when its two hours are over
//! ([`guest_is_live`]). X
//! answered without attestation on that day, and may stop. Nothing X says to
//! one of these calls is therefore taken for the end of an account: it is
//! rested.
//!
//! X answers the app in another shape: a post's text is in `details`, its
//! counts in `counts`, its media beside them. [`web_answer`] puts an answer in
//! the web client's shape as it arrives, so that whatever reads one reads one
//! kind.

use std::{
   borrow::Cow,
   collections::BTreeMap,
   fmt::Write as _,
   io::Write as _,
   sync::{
      Arc,
      LazyLock,
      OnceLock,
      PoisonError,
      RwLock,
   },
   time::{
      Duration,
      Instant,
   },
};

use axum::http::{
   HeaderMap,
   HeaderName,
   HeaderValue,
   header,
};
use data_encoding::{
   BASE64,
   HEXLOWER,
};
use flate2::{
   Compression,
   GzBuilder,
};
use koon_core::{
   BrowserProfile,
   OkHttp,
};
use percent_encoding::{
   AsciiSet,
   NON_ALPHANUMERIC,
   percent_decode_str,
   utf8_percent_encode,
};
use ring::{
   digest,
   hmac,
   rand::{
      SecureRandom as _,
      SystemRandom,
   },
};
use serde_json::{
   Map,
   Value,
   json,
};
use time::{
   OffsetDateTime,
   macros::format_description,
};

use super::{
   endpoints,
   methods::{
      RawSearches,
      SendAs,
   },
};
use crate::{
   error::{
      Error,
      Result,
   },
   types::{
      UNKNOWN_COUNT,
      operation_name,
   },
};

// ── The app's queries ───────────────────────────────────────────────────

/// One of the app's queries, and the web client's that it is sent in place of.
pub struct Query {
   /// What its calls are counted under: the app's query id with the web
   /// client's name for the call ([`crate::types::ANDROID_PREFIX`]).
   pub key:      &'static str,
   /// Its path under [`endpoints::API_URL`].
   pub path:     &'static str,
   /// Calls per account per 15 minutes, as X answered on 2026-12-22.
   pub window:   i32,
   /// Sent as a `POST`, with the variables and features in its body.
   pub post:     bool,
   /// A URT timeline query whose first page (`cursor: null`, `AUTO_REFRESH`)
   /// goes out with `x-twitter-polling: true`; paged fetches (`OLDER_THAN`)
   /// leave it out.
   pub timeline: bool,
   pub features: &'static str,
   /// The app's variables for the call the web client's make.
   variables:    fn(&Value) -> Option<String>,
   /// Puts `data` in the web client's shape.
   answer:       fn(&mut Object),
}

macro_rules! query {
   (
      $name:literal,
      $id:literal,
      $app:literal,
      $window:literal,
      $post:literal,
      $timeline:literal,
      $features:expr,
      $variables:expr,
      $answer:expr
   ) => {
      Query {
         key:       concat!("android:", $id, "/", $name),
         path:      concat!($id, "/", $app),
         window:    $window,
         post:      $post,
         timeline:  $timeline,
         features:  $features,
         variables: $variables,
         answer:    $answer,
      }
   };
}

/// Every call that can go out as the app's. What is not here goes out as the
/// web client's whatever is chosen: follower lists, which the app pages
/// another way, lists, communities, Explore's first page, Spaces and
/// broadcasts.
#[rustfmt::skip]
pub const QUERIES: &[Query] = &[
   query!("SearchTimeline", "XuhTl7dWex5MKl7SrEotnQ", "SearchTimelineQuery", 50, false, true, SEARCH_FEATURES, search_variables, search_answer),
   query!("UserResultByIdQuery", "XZSiLMsahOUNL_MlIuk9AA", "GetUserQuery", 50, false, false, USER_FEATURES, user_variables, user_answer),
   query!("UserByScreenName", "Ny2nmiJcjzmScoLx8mRPTg", "GetUserByScreenNameQuery", 50, false, false, HANDLE_FEATURES, handle_variables, user_answer),
   query!("ProfileSpotlightsQuery", "Ny2nmiJcjzmScoLx8mRPTg", "GetUserByScreenNameQuery", 50, false, false, HANDLE_FEATURES, handle_variables, handle_answer),
   query!("UserOriginalsTimeline", "TiQFbAFYscygfJjoUzEzYw", "UserProfileOriginalsTimelineQuery", 50, false, true, TIMELINE_FEATURES, sorted_tab_variables, tab_answer),
   query!("UserWithProfileTweetsAndRepliesQueryV2", "X-23GAtDDZKN1jIrkukjXA", "UserProfileRepliesTimelineQuery", 50, false, true, TIMELINE_FEATURES, tab_variables, tab_answer),
   query!("UserRepliesTimeline", "knBAF0zwT-o6zHPUBvYhmA", "UserProfileNewRepliesTimelineQuery", 50, false, true, TIMELINE_FEATURES, tab_variables, tab_answer),
   query!("UserRepostsTimeline", "7U8hvAiZetNXFr4fB4HB-w", "UserProfileRepostsTimelineQuery", 50, false, true, TIMELINE_FEATURES, tab_variables, tab_answer),
   query!("MediaTimelineV2", "z7YW-ZbJ-lQIOIVCvhImbw", "UserProfileMediaTimelineQuery", 50, false, true, TIMELINE_FEATURES, tab_variables, tab_answer),
   query!("UserHighlightsTweets", "U5cbUsgugBsutyhsKIPzdA", "UserProfileHighlightsTimelineQuery", 50, false, true, TIMELINE_FEATURES, sorted_tab_variables, tab_answer),
   query!("UserArticlesTweets", "DgXRldIwdeqs-UXjD4T_tQ", "UserProfileArticlesTimelineQuery", 500, false, true, TIMELINE_FEATURES, tab_variables, tab_answer),
   query!("UserLiveTimeline", "OnjXDGy7liNM0VkT3RQDNg", "UserProfileLiveTimelineQuery", 50, false, true, TIMELINE_FEATURES, tab_variables, tab_answer),
   query!("TweetDetail", "n_i36wfmyYTDpaBb0V9dHA", "ConversationTimeline", 187, true, true, TIMELINE_FEATURES, conversation_variables, conversation_answer),
   query!("TweetResultsByRestIds", "9b7aMwuFqDwiVOB_Er1xwQ", "GetPostsByIds", 50, false, false, POSTS_FEATURES, posts_variables, posts_answer),
   query!("Retweeters", "xC0oThkwZyKXHL1b7ZeWUw", "RepostersTimelineQuery", 50, false, true, TIMELINE_FEATURES, reposters_variables, reposters_answer),
   query!("TweetEditHistory", "0KyBenyIFjl1yIqe_Iogag", "EditHistoryTimeline", 500, false, true, TIMELINE_FEATURES, history_variables, history_answer),
   query!("GenericTimelineById", "BnGNMnsVtA6J1BAt1dJhxQ", "TimelineByIdQuery", 500, false, true, TIMELINE_FEATURES, by_id_variables, by_id_answer),
   query!("ListSearch", "XuhTl7dWex5MKl7SrEotnQ", "SearchTimelineQuery", 50, false, true, TIMELINE_FEATURES, list_search_variables, search_answer),
   query!("PeopleSearch", "XuhTl7dWex5MKl7SrEotnQ", "SearchTimelineQuery", 50, false, true, TIMELINE_FEATURES, people_search_variables, search_answer),
   query!("ListMembers", "R0z2txQXzCzKaGNbuLkZ-Q", "ListMembersTimelineQuery", 500, false, true, TIMELINE_FEATURES, list_members_variables, list_members_answer),
   query!("HomeTimeline", "PlIRo2Nl0HWgoadQEW0hTQ", "HomeTimeline", 500, true, false, TIMELINE_FEATURES, section_variables, section_answer),
];

/// The key of the app's `HomeTimeline`, the last of [`QUERIES`]. Teapot makes
/// no such call as the web client, so it is asked for by this key.
///
/// It is not marked as polling: the phone sent none of these with
/// `x-twitter-polling`, first pages among them.
pub const HOME_KEY: &str = QUERIES[QUERIES.len() - 1].key;

/// The key of the app's search, the first of [`QUERIES`].
pub const SEARCH_KEY: &str = QUERIES[0].key;

/// The flags `SearchTimelineQuery` carries on 12.54.3, read from the app on
/// 2026-12-30 (`PCAPdroid_30_Dec_08_13_50.pcap`). Kept apart from
/// [`TIMELINE_FEATURES`] so search — the policed endpoint X retires query ids
/// and gates fastest — can be matched to a capture without touching the profile
/// timelines.
const SEARCH_FEATURES: &str = r#"{"android_immersive_media_player_playlist_enabled":true,"android_profile_dark_images_fetch_enabled":false,"grok_edit_with_grok_button_under_post_include_grok_image_annotation_in_graphql":false,"grok_translations_android_bio_auto_translation_is_enabled":false,"grok_translations_community_note_auto_translation_is_enabled":true,"grok_translations_community_note_translation_is_enabled":true,"grok_translations_post_auto_translation_is_enabled":true,"immersive_video_status_linkable_timestamps":true,"media_upload_video_editor_v2_song_pill_enabled":true,"subscriptions_feature_can_gift_premium":false,"unified_cards_destination_url_params_enabled":true,"x_android_conversation_quick_reply_bar_enabled":false,"x_android_jetfuel_supplementary_frame_enabled":false,"x_elections_post_context_enabled":true,"x_lite_profile_work_experience_enabled":true,"x_lite_quick_promote_analytics_banner_enabled":false,"x_sports_post_context_enabled":true}"#;

/// The flags of a query for posts in a timeline, as the phone sent them on
/// 2026-12-24..30 (12.54.2/3). On this release the profile timelines carry the
/// same set as search (`media_upload_video_editor_v2_song_pill_enabled` is
/// `true` and `x_android_jetfuel_supplementary_frame_enabled` is present); the
/// two are kept apart for the next release where they may diverge again.
const TIMELINE_FEATURES: &str = r#"{"android_immersive_media_player_playlist_enabled":true,"android_profile_dark_images_fetch_enabled":false,"grok_edit_with_grok_button_under_post_include_grok_image_annotation_in_graphql":false,"grok_translations_android_bio_auto_translation_is_enabled":false,"grok_translations_community_note_auto_translation_is_enabled":true,"grok_translations_community_note_translation_is_enabled":true,"grok_translations_post_auto_translation_is_enabled":true,"immersive_video_status_linkable_timestamps":true,"media_upload_video_editor_v2_song_pill_enabled":true,"subscriptions_feature_can_gift_premium":false,"unified_cards_destination_url_params_enabled":true,"x_android_conversation_quick_reply_bar_enabled":false,"x_android_jetfuel_supplementary_frame_enabled":false,"x_elections_post_context_enabled":true,"x_lite_profile_work_experience_enabled":true,"x_lite_quick_promote_analytics_banner_enabled":false,"x_sports_post_context_enabled":true}"#;
const POSTS_FEATURES: &str = r#"{"android_immersive_media_player_playlist_enabled":true,"android_profile_dark_images_fetch_enabled":false,"grok_edit_with_grok_button_under_post_include_grok_image_annotation_in_graphql":false,"grok_translations_android_bio_auto_translation_is_enabled":false,"grok_translations_community_note_auto_translation_is_enabled":true,"grok_translations_community_note_translation_is_enabled":true,"grok_translations_post_auto_translation_is_enabled":true,"immersive_video_status_linkable_timestamps":true,"media_upload_video_editor_v2_song_pill_enabled":true,"subscriptions_feature_can_gift_premium":false,"unified_cards_destination_url_params_enabled":true,"x_android_conversation_quick_reply_bar_enabled":false,"x_android_jetfuel_supplementary_frame_enabled":false,"x_elections_post_context_enabled":true,"x_lite_profile_work_experience_enabled":true,"x_lite_quick_promote_analytics_banner_enabled":false,"x_sports_post_context_enabled":true}"#;
const USER_FEATURES: &str = r#"{"android_profile_dark_images_fetch_enabled":false,"grok_translations_android_bio_auto_translation_is_enabled":false,"immersive_video_status_linkable_timestamps":true,"subscriptions_feature_can_gift_premium":false,"x_lite_profile_work_experience_enabled":true}"#;
/// Those of [`USER_FEATURES`] and one the recording does not have, left off.
const HANDLE_FEATURES: &str = r#"{"android_profile_dark_images_fetch_enabled":false,"grok_translations_android_bio_auto_translation_is_enabled":false,"immersive_video_status_linkable_timestamps":true,"subscriptions_feature_can_gift_premium":false,"x_lite_profile_redirect_enabled":false,"x_lite_profile_work_experience_enabled":true}"#;

tokio::task_local! {
   /// Set while a call is made that only the web client is answered in full.
   static AS_WEB: ();
}

/// Make the calls in `work` as the web client, whatever is chosen.
///
/// That is for what the app's answer does not have. A raw search is X's own
/// `SearchTimeline` answer, byte for byte, unless an operator chose otherwise
/// ([`as_raw`]), and the app's in the web client's shape is not what X sent.
/// The app is given the title of an article and the picture above it, and not
/// the article.
pub fn as_web<F: Future>(work: F) -> impl Future<Output = F::Output> {
   AS_WEB.scope((), work)
}

/// Make the search in `work`, whose answer is given raw, as the client that is
/// chosen for those: the web client, or the one every other search goes out as.
pub async fn as_raw<F: Future>(raw: RawSearches, work: F) -> F::Output {
   if raw == RawSearches::Same {
      work.await
   } else {
      as_web(work).await
   }
}

/// Whether this is being run inside [`as_web`].
#[must_use]
pub fn is_as_web() -> bool {
   AS_WEB.try_with(|()| ()).is_ok()
}

/// The key `endpoint` is asked for under while calls go out as `send_as`, if
/// that makes it the app's.
#[must_use]
pub fn key_for(send_as: SendAs, endpoint: &str) -> Option<&'static str> {
   let name = operation_name(endpoint);
   if !send_as.covers(name) || is_as_web() {
      return None;
   }
   QUERIES
      .iter()
      .map(|query| query.key)
      .find(|key| operation_name(key) == name)
}

/// The app's query a call made under `key` is, if it is one.
#[must_use]
pub fn query(key: &str) -> Option<&'static Query> {
   crate::types::is_app_call(key)
      .then(|| QUERIES.iter().find(|query| query.key == key))
      .flatten()
}

/// The app's TLS and HTTP/2: `OkHttp` 5 over Android's own TLS library.
///
/// All 15 connections `OkHttp` opened to `api.x.com` in the recording match
/// it: the ciphers in the same order, `t13d1513h2_8daaf6152771_eca864cca44a`
/// as the JA4 of a full handshake, a stream window of 16 MiB, a connection
/// window raised to it, and streams counted from 3. The app sends nothing over
/// HTTP/3.
#[must_use]
pub fn profile() -> BrowserProfile {
   OkHttp::version(5).unwrap_or_else(|_| OkHttp::latest())
}

// ── The phone ───────────────────────────────────────────────────────────

/// The app marketing version compiled in, used until an operator override is
/// loaded. Read from the app on 2026-12-31.
const DEFAULT_VERSION: &str = "12.54.4-prod.01";
/// The `(versionCode-revision)` build that goes with [`DEFAULT_VERSION`].
const DEFAULT_BUILD: &str = "312544001-r-01";
/// The bare version code, the attestation client-data's `versionNumber`.
const DEFAULT_VERSION_CODE: &str = "312544001";

/// The X Android app version accounts present: the marketing version in the
/// user agent, its `(versionCode-revision)` build, and the bare version code
/// the attestation client-data carries. X ties these together, so they are
/// updated as a set when the app ships a release — on `/admin/stats/version`,
/// without a rebuild ([`crate::android_version`]).
#[derive(Clone, Debug)]
pub struct Identity {
   pub version:      Arc<str>,
   pub build:        Arc<str>,
   pub version_code: Arc<str>,
}

impl Identity {
   /// The versions compiled in, the fallback before any override loads.
   #[must_use]
   pub fn compiled() -> Self {
      Self {
         version:      DEFAULT_VERSION.into(),
         build:        DEFAULT_BUILD.into(),
         version_code: DEFAULT_VERSION_CODE.into(),
      }
   }
}

static IDENTITY: OnceLock<RwLock<Arc<Identity>>> = OnceLock::new();

fn identity_cell() -> &'static RwLock<Arc<Identity>> {
   IDENTITY.get_or_init(|| RwLock::new(Arc::new(Identity::compiled())))
}

/// The app version strings in force right now.
#[must_use]
pub(crate) fn identity() -> Arc<Identity> {
   identity_cell().read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Present `identity` on every app call from the next one on. The admin
/// version panel calls this once it has saved a new release.
pub(crate) fn set_identity(identity: Identity) {
   *identity_cell().write().unwrap_or_else(PoisonError::into_inner) = Arc::new(identity);
}

/// Operator overrides of an app query's id, by its operation name (e.g.
/// `SearchTimeline`). X retires an app's GraphQL query ids when it ships a new
/// release, so a stale id is answered as a bad request — on search, X's most
/// policed read, that reads as the account being refused. Rather than wait for
/// a rebuild, an operator pastes the current ids from a capture on
/// `/admin/stats/version` and [`set_query_ids`] applies them live
/// ([`crate::android_version`]).
static QUERY_IDS: OnceLock<RwLock<Arc<BTreeMap<String, String>>>> = OnceLock::new();

fn query_ids_cell() -> &'static RwLock<Arc<BTreeMap<String, String>>> {
   QUERY_IDS.get_or_init(|| RwLock::new(Arc::new(BTreeMap::new())))
}

/// The id overrides in force, by operation name.
#[must_use]
pub(crate) fn query_ids() -> Arc<BTreeMap<String, String>> {
   query_ids_cell().read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Replace the id overrides. Keys are operation names; an unknown name is
/// harmless (no query is sent under it).
pub(crate) fn set_query_ids(ids: BTreeMap<String, String>) {
   *query_ids_cell().write().unwrap_or_else(PoisonError::into_inner) = Arc::new(ids);
}

/// One row of the app query registry for the admin panel: the operation name
/// calls are keyed by, the app's query name, the id compiled in, and the id in
/// force (the operator override or the compiled one).
pub(crate) struct CatalogEntry {
   pub operation:    &'static str,
   pub app_query:    &'static str,
   pub compiled_id:  &'static str,
   pub effective_id: String,
}

/// Every app query, with its compiled and in-force id, for the admin panel.
#[must_use]
pub(crate) fn query_catalog() -> Vec<CatalogEntry> {
   let overrides = query_ids();
   QUERIES
      .iter()
      .map(|query| {
         let operation = operation_name(query.key);
         let (compiled_id, app_query) = query.path.split_once('/').unwrap_or((query.path, ""));
         CatalogEntry {
            operation,
            app_query,
            compiled_id,
            effective_id: overrides.get(operation).map_or_else(|| compiled_id.to_owned(), Clone::clone),
         }
      })
      .collect()
}
/// What a phone whose owner declined ad tracking gives for its advertising id.
const NO_AD_ID: &str = "00000000-0000-0000-0000-000000000000";

/// A phone an account can present when no keybox attests it.
///
/// `model` is `Build.MODEL`, `product` is `Build.PRODUCT`, and `manufacturer`
/// and `brand` are `Build.MANUFACTURER` and `Build.BRAND`, in the places the
/// app writes them in its user agent ([`user_agent`], and the attesting form in
/// [`super::attestation::Device::user_agent`]).
struct Phone {
   model:        &'static str,
   product:      &'static str,
   manufacturer: &'static str,
   brand:        &'static str,
}

const fn phone(model: &'static str, product: &'static str, manufacturer: &'static str, brand: &'static str) -> Phone {
   Phone {
      model,
      product,
      manufacturer,
      brand,
   }
}

/// The phones accounts call from.
///
/// Every one runs Android 17, whose TLS library is the one [`profile`] was
/// recorded with. The Pixels' user agents are on public lists, in the form
/// [`user_agent`] writes.
///
/// An account's phone is its id modulo the length of this list, so adding or
/// removing one moves nearly every account to another phone under the device id
/// it already has. The Samsung the 2026-12-24 captures came from is presented by
/// accounts on a Samsung keybox ([`super::attestation::Device`]).
const PHONES: [Phone; 7] = [
   phone("Pixel 8", "shiba", "Google", "google"),
   phone("Pixel 8 Pro", "husky", "Google", "google"),
   phone("Pixel 8a", "akita", "Google", "google"),
   phone("Pixel 9", "tokay", "Google", "google"),
   phone("Pixel 9 Pro", "caiman", "Google", "google"),
   phone("Pixel 9 Pro XL", "komodo", "Google", "google"),
   phone("Pixel 9a", "tegu", "Google", "google"),
];

/// The app's user agent on the phone this account calls from.
///
/// The phone goes by the session id, as the account's browser does
/// ([`super::browser::identity_for`]), so it is the same on every start. The
/// `(manufacturer;model;brand;product;…)` tail is the exact shape the app
/// writes, verified against the Samsung and Pixel captures.
#[must_use]
pub fn user_agent(session_id: i64) -> String {
   let turn = session_id.unsigned_abs() % PHONES.len() as u64;
   let phone = &PHONES[usize::try_from(turn).unwrap_or_default()];
   let model = phone.model.replace(' ', "+");
   let app = identity();
   format!(
      "TwitterAndroid/{} ({}) {model}/17 ({};{model};{};{};0;;1;2015)",
      app.version, app.build, phone.manufacturer, phone.brand, phone.product,
   )
}

/// Bytes that are an app install's own, and the same whenever they are asked
/// for. They are drawn from the account's credential, so they cannot be worked
/// out from its number.
fn install_bytes(label: &str, credential: &str) -> [u8; 16] {
   let mut context = digest::Context::new(&digest::SHA256);
   for part in ["teapot android ", label, "\0", credential] {
      context.update(part.as_bytes());
   }
   let mut bytes = [0; 16];
   bytes.copy_from_slice(&context.finish().as_ref()[..16]);
   bytes
}

/// A random UUID the app draws once and keeps.
pub(crate) fn install_uuid(label: &str, credential: &str) -> String {
   let mut bytes = install_bytes(label, credential);
   bytes[6] = (bytes[6] & 0x0F) | 0x40;
   bytes[8] = (bytes[8] & 0x3F) | 0x80;
   let hex = HEXLOWER.encode(&bytes);
   format!(
      "{}-{}-{}-{}-{}",
      &hex[..8],
      &hex[8..12],
      &hex[12..16],
      &hex[16..20],
      &hex[20..]
   )
}

/// The `x-twitter-client-deviceid` an account presents: the first eight bytes
/// of its install id, hex, as the app reports `Settings.Secure.ANDROID_ID`.
fn device_id(credential: &str) -> String {
   HEXLOWER.encode(&install_bytes("device id", credential)[..8])
}

// ── The request ─────────────────────────────────────────────────────────

/// The three kinds of request the app makes, which differ in their headers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
   Get,
   Post,
   /// A call to an endpoint that is no GraphQL query.
   Rest,
}

/// The app's own headers on a call, in the order it sends them. The caller
/// adds the ones that sign the account in, and [`finish_headers`] the last.
///
/// The app draws `trusted-device-id` itself: it is on its very first request,
/// and no answer in the recording carries it. `polling` adds
/// `x-twitter-polling: true` right after `x-twitter-active-user`, as the app's
/// polling interceptor does on the first page of a timeline. `attest` is the
/// `x-attest-token`, set after `x-twitter-client-device-ad-id` where the app
/// puts it.
/// `guest_token` is only carried while an in-memory pre-login token is still
/// live; already-signed-in sessions send none.
#[expect(clippy::too_many_arguments, reason = "every header input the app sets is given here")]
pub fn headers(
   session_id: i64,
   credential: &str,
   form: Form,
   polling: bool,
   guest_token: Option<&str>,
   device: Option<&super::attestation::Device>,
   attest: Option<&str>,
) -> Result<HeaderMap> {
   let own = |value: &str| {
      HeaderValue::from_str(value).map_err(|_| Error::Internal("invalid app header value".into()))
   };
   let is = HeaderValue::from_static;
   let device_id = device_id(credential);
   // The phone the account presents: its keybox's brand ([`device`]), or the
   // default Pixel when no keybox is attesting the account.
   let user_agent = device.map_or_else(
      || user_agent(session_id),
      super::attestation::Device::user_agent,
   );
   let mut headers = HeaderMap::with_capacity(24);
   let mut set = |name: &'static str, value: HeaderValue| {
      headers.insert(HeaderName::from_static(name), value);
   };
   if form == Form::Get {
      set("apollo-require-preflight", is("true"));
   }
   if form != Form::Rest {
      set("accept", is("application/json"));
   }
   set(
      "trusted-device-id",
      own(&install_uuid("trusted device", credential))?,
   );
   set("user-agent", own(&user_agent)?);
   set(
      "x-client-uuid",
      own(&install_uuid("client uuid", credential))?,
   );
   set("x-twitter-api-version", is("5"));
   set("x-twitter-client", is("TwitterAndroid"));
   set("x-twitter-client-deviceid", own(&device_id)?);
   set("x-twitter-client-flavor", is("beta"));
   set("x-twitter-client-version", own(&identity().version)?);
   set("x-twitter-client-adid", is(NO_AD_ID));
   set("accept-language", is("en-US"));
   set("x-twitter-client-language", is("en-US"));
   set("x-twitter-client-limit-ad-tracking", is("1"));
   set("x-twitter-client-device-ad-id", is(NO_AD_ID));
   // 12.54.2 order: the attestation token right after the ad id, then the
   // active-user flag, then polling, then any guest token, with the caller's
   // `authorization` appended after all of them.
   if let Some(token) = attest {
      set("x-attest-token", own(token)?);
   }
   set("x-twitter-active-user", is("yes"));
   if polling {
      set("x-twitter-polling", is("true"));
   }
   if let Some(token) = guest_token {
      set("x-guest-token", own(token)?);
   }
   Ok(headers)
}

/// Present the phone an account was created on, in place of the one
/// [`headers`] worked out for it. Each value takes the place of the one that is
/// there, so the app's order stays.
pub fn present(headers: &mut HeaderMap, device: &crate::types::SignupDevice) -> Result<()> {
   for (name, value) in [
      ("trusted-device-id", &device.trusted_device_id),
      ("user-agent", &device.user_agent),
      ("x-client-uuid", &device.client_uuid),
      ("x-twitter-api-version", &device.app.api_version),
      ("x-twitter-client-deviceid", &device.device_id),
      ("x-twitter-client-flavor", &device.app.flavor),
      ("x-twitter-client-version", &device.app.version),
   ] {
      let value = HeaderValue::from_str(value)
         .map_err(|_| Error::Internal("invalid app header value".into()))?;
      headers.insert(HeaderName::from_static(name), value);
   }
   Ok(())
}

/// What the app sends after the headers that sign it in. The cookies follow,
/// wherever they were set.
pub fn finish_headers(headers: &mut HeaderMap, form: Form) {
   if form == Form::Post {
      headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
   }
   headers.insert(
      header::ACCEPT_ENCODING,
      HeaderValue::from_static("br, gzip"),
   );
   if form == Form::Post {
      headers.insert(
         header::CONTENT_TYPE,
         HeaderValue::from_static("application/json"),
      );
   }
}

/// The longest JSON body the app sends as it is. A longer one it compresses.
pub const PLAIN_MAX: usize = 512;

/// [`finish_headers`] for a `POST` of JSON short enough to go out as it is.
pub fn finish_plain_headers(headers: &mut HeaderMap) {
   finish_headers(headers, Form::Rest);
   headers.insert(
      header::CONTENT_TYPE,
      HeaderValue::from_static("application/json"),
   );
}

/// `headers` with the `x-attest-signature` of the body they go with, where
/// 12.54.4 sends it: immediately after `authorization` and before
/// `content-encoding` / `accept-encoding`.
#[must_use]
pub fn attested(headers: &HeaderMap, signature: HeaderValue) -> HeaderMap {
   let mut out = HeaderMap::with_capacity(headers.len() + 1);
   let mut signature = Some(signature);
   for (name, value) in headers {
      out.append(name.clone(), value.clone());
      if name == header::AUTHORIZATION
         && let Some(sig) = signature.take()
      {
         out.insert("x-attest-signature", sig);
      }
   }
   if let Some(sig) = signature {
      out.insert("x-attest-signature", sig);
   }
   out
}

/// The key an account's own settings are written under as the app's.
pub const SETTINGS_KEY: &str = "android:account/settings";

/// The key what an account's searches leave out is kept under as the app's.
pub const SAFETY_KEY: &str = "android:search/searchSafety";

/// Where the app writes an account's settings, and what it has X send back.
/// The one setting that changes is the body. As a phone sent it, turning off
/// another one, in a recording of 2026-12-22.
pub const SETTINGS_URL: &str = concat!(
   "https://api.x.com/1.1/account/settings.json",
   "?include_ext_dm_nsfw_media_filter=true&include_mention_filter=true",
   "&include_universal_quality_filtering=true",
   "&include_ext_sharing_audiospaces_listening_data_with_followers=true",
);

/// Where the app keeps what an account's searches leave out: "Hide sensitive
/// content" and "Remove blocked and muted accounts".
///
/// Version 12.53.0 shows no switch for either, and has the code to write both.
#[must_use]
pub fn safety_url(user_id: &str) -> String {
   format!("https://api.x.com/1.1/strato/column/User/{user_id}/search/searchSafety")
}

#[must_use]
pub fn safety_readonly_url(user_id: &str) -> String {
   format!("{}Readonly", safety_url(user_id))
}

#[must_use]
pub fn typeahead_url(query: &str) -> String {
   let vars = object(&[("query", json!(query)), ("max_count", Value::Null)]);
   format!(
      "{}/14squ4v-vs0nBuf9oxYdgQ/SearchTypeahead?variables={}&features={}",
      endpoints::API_URL,
      utf8_percent_encode(&vars, ESCAPED),
      encoded(USER_FEATURES)
   )
}

#[must_use]
pub fn get_post_url(tweet_id: &str) -> String {
   let vars = object(&[("rest_id", json!(tweet_id)), ("include_can_pay", true.into())]);
   format!(
      "{}/QoPMhPGFOm4u60hRNbYx3Q/GetPostById?variables={}&features={}",
      endpoints::API_URL,
      utf8_percent_encode(&vars, ESCAPED),
      encoded(POSTS_FEATURES)
   )
}

#[must_use]
pub fn avatar_content_url(user_ids: &[String]) -> String {
   let joined = user_ids.join(",");
   format!(
      "https://api.x.com/fleets/v1/avatar_content?user_ids={}&only_spaces=false",
      utf8_percent_encode(&joined, ESCAPED)
   )
}

/// The body of a call that is no query of the app's. Neither kind goes out
/// compressed: the app does that to one of over 512 bytes.
#[derive(Clone, Copy, Debug)]
pub enum Body {
   /// The fields of a form, which are signed with the call.
   Fields(&'static str),
   Json(&'static str),
}

impl Body {
   #[must_use]
   pub const fn text(self) -> &'static str {
      match self {
         Self::Fields(text) | Self::Json(text) => text,
      }
   }

   #[must_use]
   pub const fn content_type(self) -> &'static str {
      match self {
         Self::Fields(_) => "application/x-www-form-urlencoded",
         Self::Json(_) => "application/json; charset=UTF8",
      }
   }

   /// What of it is signed.
   #[must_use]
   pub const fn signed(self) -> &'static str {
      match self {
         Self::Fields(text) => text,
         Self::Json(_) => "",
      }
   }
}

/// Process clock seeded with a plausible phone uptime in nanoseconds, matching
/// the `System.nanoTime()` prefix of the app's `oauth_nonce`.
static MONOTONIC_BASE: LazyLock<(Instant, u128)> = LazyLock::new(|| {
   const ONE_DAY_NS: u128 = 86_400_000_000_000;
   let mut raw = [0_u8; 8];
   let _ = SystemRandom::new().fill(&mut raw);
   let seed = u64::from_le_bytes(raw);
   let extra_days = u128::from(seed % 29);
   let sub_day = u128::from(seed) % ONE_DAY_NS;
   (Instant::now(), (1 + extra_days) * ONE_DAY_NS + sub_day)
});

/// An `oauth_nonce` as the app writes it (`System.nanoTime() + Math.abs(nextLong())`).
fn oauth_nonce() -> String {
   let (started, base) = *MONOTONIC_BASE;
   let uptime = base.saturating_add(started.elapsed().as_nanos());
   let mut raw = [0_u8; 8];
   let _ = SystemRandom::new().fill(&mut raw);
   let random = u64::from_le_bytes(raw) & (i64::MAX as u64);
   format!("{uptime}{random}")
}

/// The `Authorization` of a call to `url` by an account that holds the `OAuth`
/// 1.0a token the app is given at login, in the app's exact parameter order
/// and with its `realm`.
///
/// What the URL asks is signed with it, and so are the `fields` of a form. A
/// body of any other kind is not.
pub fn sign(method: &str, url: &str, fields: &str, token: &str, secret: &str) -> String {
   let nonce = oauth_nonce();
   let timestamp = OffsetDateTime::now_utc().unix_timestamp().to_string();
   let encode = |text: &str| utf8_percent_encode(text, ESCAPED).to_string();
   let signature = BASE64.encode(&signature(
      method, url, fields, token, secret, &nonce, &timestamp,
   ));

   format!(
      "OAuth realm=\"https://api.twitter.com/\", oauth_version=\"1.0\", oauth_token=\"{}\", \
       oauth_nonce=\"{nonce}\", oauth_timestamp=\"{timestamp}\", oauth_signature=\"{}\", \
       oauth_consumer_key=\"{}\", oauth_signature_method=\"HMAC-SHA1\"",
      encode(token),
      encode(&signature),
      encode(endpoints::CONSUMER_KEY),
   )
}

/// The `OAuth` 1.0a signature of a call.
fn signature(
   method: &str,
   url: &str,
   fields: &str,
   token: &str,
   secret: &str,
   nonce: &str,
   timestamp: &str,
) -> Vec<u8> {
   let (base, query) = url.split_once('?').unwrap_or((url, ""));
   let encode = |text: &str| utf8_percent_encode(text, ESCAPED).to_string();

   let mut params: Vec<(String, String)> = [query, fields]
      .iter()
      .flat_map(|part| part.split('&'))
      .filter_map(|field| field.split_once('='))
      .map(|(name, value)| {
         let decoded = percent_decode_str(value).decode_utf8_lossy();
         (encode(name), encode(&decoded))
      })
      .collect();
   for (name, value) in [
      ("oauth_consumer_key", endpoints::CONSUMER_KEY),
      ("oauth_nonce", nonce),
      ("oauth_signature_method", "HMAC-SHA1"),
      ("oauth_timestamp", timestamp),
      ("oauth_token", token),
      ("oauth_version", "1.0"),
   ] {
      params.push((encode(name), encode(value)));
   }
   params.sort();
   let normalized = params
      .into_iter()
      .map(|(name, value)| format!("{name}={value}"))
      .collect::<Vec<_>>()
      .join("&");

   let base_string = format!(
      "{}&{}&{}",
      method.to_ascii_uppercase(),
      encode(base),
      encode(&normalized)
   );
   let signing_key = format!("{}&{}", encode(endpoints::CONSUMER_SECRET), encode(secret));
   let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, signing_key.as_bytes());
   hmac::sign(&key, base_string.as_bytes()).as_ref().to_vec()
}

/// How long an account X refused a call as the app sits that query out.
///
/// X answered every account the app's calls when they were written. One it
/// refuses is likely to be refused again, and there are others to ask.
pub const REFUSED_REST: Duration = Duration::from_hours(1);

/// Where the app gets a guest token, with its bearer token alone. The
/// attestation flow sends it as `x-guest-token` to tie enrol to exchange.
pub const GUEST_URL: &str = "https://api.x.com/1.1/guest/activate.json";

/// How long the app keeps a guest token, as its code has it.
const GUEST_LIFE_MS: i64 = 2 * 60 * 60 * 1_000;
/// What the milliseconds in X's ids are counted from.
const ID_EPOCH_MS: i64 = 1_288_834_974_657;

/// Whether the app would still have `token` at `now_ms`. A guest token is an
/// id like any other of X's, and says when it was issued.
#[must_use]
pub fn guest_is_live(token: &str, now_ms: i64) -> bool {
   token
      .parse::<i64>()
      .is_ok_and(|id| now_ms < (id >> 22) + ID_EPOCH_MS + GUEST_LIFE_MS)
}

/// The token in X's answer to [`GUEST_URL`].
#[must_use]
pub fn guest_token(body: &[u8]) -> Option<String> {
   let answer: Value = serde_json::from_slice(body).ok()?;
   let token = answer.get("guest_token")?.as_str()?;
   (!token.is_empty() && token.bytes().all(|digit| digit.is_ascii_digit()))
      .then(|| token.to_owned())
}

/// A built request of the app's: its URL, its body, and whether the app marks
/// it with `x-twitter-polling: true`.
pub struct Prepared {
   pub url:     String,
   pub body:    Vec<u8>,
   /// The body before it was compressed, which is what a phone's key signs.
   pub plain:   Vec<u8>,
   pub polling: bool,
}

impl Query {
   /// `<id>/<AppQuery>` to send: the operator's override of the id where there
   /// is one ([`query_ids`]), or the compiled one. The operation is keyed by
   /// its stable name, so an override changes only the URL X sees, not the
   /// rate-limit bucket or [`is_app_call`] key.
   #[must_use]
   pub fn resolved_path(&self) -> Cow<'static, str> {
      let overrides = query_ids();
      let operation = operation_name(self.key);
      match overrides.get(operation) {
         Some(id) => {
            let app = self.path.split_once('/').map_or(self.path, |(_, app)| app);
            Cow::Owned(format!("{id}/{app}"))
         },
         None => Cow::Borrowed(self.path),
      }
   }

   /// The URL, body, and polling flag of this query for the call the web
   /// client's `variables` make.
   ///
   /// A call is named by the web client's variables until it is sent,
   /// whichever client sends it, so that what logs, coalesces and judges
   /// calls by them reads one kind.
   pub fn request(&self, variables: &str) -> Result<Prepared> {
      let asked: Value = serde_json::from_str(variables)
         .map_err(|err| Error::Internal(format!("graphql variables: {err}")))?;
      let polling = self.timeline
         && asked
            .get("cursor")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty);
      let variables = (self.variables)(&asked)
         .ok_or_else(|| Error::Internal(format!("graphql variables for {}: {asked}", self.path)))?;
      let mut url = format!("{}/{}", endpoints::API_URL, self.resolved_path());
      if self.post {
         // Both go in the body as text.
         let body = object(&[
            ("variables", variables.into()),
            ("features", self.features.into()),
         ]);
         return Ok(Prepared {
            url,
            body: gzip(body.as_bytes())?,
            plain: body.into_bytes(),
            polling,
         });
      }
      let _ = write!(
         url,
         "?variables={}&features={}",
         utf8_percent_encode(&variables, ESCAPED),
         encoded(self.features)
      );
      Ok(Prepared {
         url,
         body: Vec::new(),
         plain: Vec::new(),
         polling,
      })
   }
}

/// As the app's HTTP library compresses a body: Java's `Deflater`, and a
/// header that names no time and no system.
pub(super) fn gzip(body: &[u8]) -> Result<Vec<u8>> {
   let mut packed = GzBuilder::new()
      .operating_system(0)
      .write(Vec::new(), Compression::default());
   packed
      .write_all(body)
      .and_then(|()| packed.finish())
      .map_err(|err| Error::Internal(format!("graphql body: {err}")))
}

/// What the app escapes in a URL: all but the characters RFC 3986 calls
/// unreserved. The web client leaves five more as they are.
const ESCAPED: &AsciiSet = &NON_ALPHANUMERIC
   .remove(b'-')
   .remove(b'.')
   .remove(b'_')
   .remove(b'~');

static ENCODED_TIMELINE_FEATURES: LazyLock<String> =
   LazyLock::new(|| utf8_percent_encode(TIMELINE_FEATURES, ESCAPED).to_string());

static ENCODED_SEARCH_FEATURES: LazyLock<String> =
   LazyLock::new(|| utf8_percent_encode(SEARCH_FEATURES, ESCAPED).to_string());

fn encoded(features: &'static str) -> String {
   if features == TIMELINE_FEATURES {
      ENCODED_TIMELINE_FEATURES.clone()
   } else if features == SEARCH_FEATURES {
      ENCODED_SEARCH_FEATURES.clone()
   } else {
      utf8_percent_encode(features, ESCAPED).to_string()
   }
}

/// A JSON object with its fields in the order they are given, which is on the
/// wire: the app writes them in the order its query declares them.
fn object(fields: &[(&str, Value)]) -> String {
   let mut out = String::from("{");
   for (place, (name, value)) in fields.iter().enumerate() {
      let comma = if place == 0 { "" } else { "," };
      let _ = write!(out, "{comma}\"{name}\":{value}");
   }
   out.push('}');
   out
}

/// The variables every query for a page of a timeline has. One the app has no
/// value for it writes as `null`, the length of a page among them.
fn page(by: &'static str, id: Value, asked: &Value) -> Vec<(&'static str, Value)> {
   vec![
      (by, id),
      ("count", Value::Null),
      ("cursor", asked["cursor"].clone()),
      ("autoplay_enabled", Value::Null),
      ("context", Value::Null),
      ("cards_platform", Value::Null),
   ]
}

/// A field of the web client's that has to be there.
fn given(asked: &Value, name: &str) -> Option<Value> {
   asked.get(name).filter(|value| !value.is_null()).cloned()
}

/// The tabs have the same names in both: `Top`, `Latest`, `People`, `Media`
/// and `Lists`.
fn search_variables(asked: &Value) -> Option<String> {
   Some(object(&[
      ("query", given(asked, "rawQuery")?),
      ("timeline_type", given(asked, "product")?),
      ("query_source", given(asked, "querySource")?),
      ("count", 30.into()),
      ("cursor", asked["cursor"].clone()),
      ("autoplay_enabled", Value::Null),
      ("context", Value::Null),
      ("cards_platform", Value::Null),
      ("include_cta", false.into()),
   ]))
}

/// Android `SearchTimelineQuery` for Lists search, honoring the caller's
/// `count` (1..=100; X returns up to ~99 lists per page).
fn list_search_variables(asked: &Value) -> Option<String> {
   typed_search_variables(asked, "Lists")
}

/// Android `SearchTimelineQuery` for People search (`f=users`).
fn people_search_variables(asked: &Value) -> Option<String> {
   typed_search_variables(asked, "People")
}

fn typed_search_variables(asked: &Value, timeline_type: &'static str) -> Option<String> {
   let count = given(asked, "count")
      .and_then(|v| v.as_u64())
      .map_or(30_u64, |c| c.clamp(1, 100));
   Some(object(&[
      ("query", given(asked, "rawQuery")?),
      ("timeline_type", timeline_type.into()),
      ("query_source", given(asked, "querySource").unwrap_or_else(|| "typed_query".into())),
      ("count", count.into()),
      ("cursor", asked["cursor"].clone()),
      ("autoplay_enabled", Value::Null),
      ("context", Value::Null),
      ("cards_platform", Value::Null),
      ("include_cta", false.into()),
   ]))
}

fn list_members_variables(asked: &Value) -> Option<String> {
   let list_id = given(asked, "listId").or_else(|| given(asked, "rest_id"))?;
   let count = given(asked, "count")
      .and_then(|v| v.as_u64())
      .map_or(20_u64, |c| c.clamp(1, 100));
   Some(object(&[
      ("rest_id", list_id),
      ("count", count.into()),
      ("cursor", asked["cursor"].clone()),
      ("autoplay_enabled", Value::Null),
      ("context", Value::Null),
      ("cards_platform", Value::Null),
   ]))
}

fn user_variables(asked: &Value) -> Option<String> {
   Some(object(&[
      ("rest_id", given(asked, "rest_id")?),
      ("include_can_pay", true.into()),
   ]))
}

fn handle_variables(asked: &Value) -> Option<String> {
   Some(object(&[
      ("screen_name", given(asked, "screen_name")?),
      ("include_can_pay", true.into()),
   ]))
}

fn tab(asked: &Value) -> Option<Vec<(&'static str, Value)>> {
   let user = given(asked, "userId").or_else(|| given(asked, "rest_id"))?;
   Some(page("rest_id", user, asked))
}

fn tab_variables(asked: &Value) -> Option<String> {
   tab(asked).map(|fields| object(&fields))
}

/// A tab with a Popular order in its menu.
fn sorted_tab_variables(asked: &Value) -> Option<String> {
   let mut fields = tab(asked)?;
   fields.push(("sort_by_most_liked", asked["sortByMostLiked"].clone()));
   Some(object(&fields))
}

fn conversation_variables(asked: &Value) -> Option<String> {
   Some(object(&[
      ("postId", given(asked, "focalTweetId")?),
      ("cursor", asked["cursor"].clone()),
      ("ranking_mode", given(asked, "rankingMode")?),
      ("include_can_pay", true.into()),
      ("include_cta", false.into()),
   ]))
}

fn posts_variables(asked: &Value) -> Option<String> {
   Some(object(&[
      ("rest_ids", given(asked, "tweetIds")?),
      ("include_can_pay", true.into()),
   ]))
}

fn reposters_variables(asked: &Value) -> Option<String> {
   let mut fields = page("postId", given(asked, "tweetId")?, asked);
   fields.push(("enable_ranking", false.into()));
   Some(object(&fields))
}

fn history_variables(asked: &Value) -> Option<String> {
   Some(object(&page("rest_id", given(asked, "tweetId")?, asked)))
}

/// An Explore tab, or the posts of a story.
fn by_id_variables(asked: &Value) -> Option<String> {
   Some(object(&[
      ("timelineId", given(asked, "timelineId")?),
      ("count", Value::Null),
      ("cursor", asked["cursor"].clone()),
      ("context", Value::Null),
      ("cards_platform", Value::Null),
      ("sort_by_most_liked", Value::Null),
   ]))
}

/// A topic's tab on the app's home screen, as it asks when one is opened.
fn section_variables(asked: &Value) -> Option<String> {
   Some(object(&[
      ("count", 30.into()),
      ("cursor", asked["cursor"].clone()),
      ("request_context", Value::Null),
      ("autoplay_enabled", true.into()),
      ("include_can_pay", true.into()),
      ("seen_tweet_ids", json!([])),
      ("topic_ids", Value::Null),
      ("tag", given(asked, "tag")?),
   ]))
}

// ── The answer ──────────────────────────────────────────────────────────

type Object = Map<String, Value>;

/// The app's answer to `query`, as X would have answered the web client.
///
/// `None` for a body that is not a JSON object, which is left as it came.
///
/// It is not written out as text: teapot's types are read from it as it is,
/// and reading them from the text of it again was a tenth of all CPU time.
#[must_use]
pub fn web_answer(query: &Query, body: &[u8]) -> Option<Value> {
   let mut answer: Object = serde_json::from_slice(body).ok()?;
   each(answer.get_mut("errors"), web_error);
   if let Some(data) = object_in(&mut answer, "data") {
      (query.answer)(data);
   }
   Some(answer.into())
}

/// An error names the field it is about by its path, and what an account is
/// refused is read from errors on the timeline: a suspended account above all.
fn web_error(error: &mut Value) {
   if let Some(path) = error.get_mut("path").and_then(Value::as_array_mut) {
      for (at, app, web) in [
         (0, "search", "search_by_raw_query"),
         (1, "timeline_response", "search_timeline"),
      ] {
         if let Some(part) = path.get_mut(at).filter(|part| **part == app) {
            *part = web.into();
         }
      }
   }
}

/// The timeline is all that is kept of a search. One X failed has none, and
/// is told by that from one that found nothing.
fn search_answer(data: &mut Object) {
   let Some(mut search) = data.remove("search") else {
      return;
   };
   let timeline = search
      .get_mut("timeline_response")
      .and_then(Value::as_object_mut)
      .map(|response| {
         web_timeline(response);
         response.retain(|name, _| name == "timeline");
         std::mem::take(response)
      });
   data.insert(
      "search_by_raw_query".to_owned(),
      json!({ "search_timeline": timeline }),
   );
}

fn user_answer(data: &mut Object) {
   result_in(data, "user_result", web_user);
}

/// The numeric id alone, as the web client's `ProfileSpotlightsQuery` gives it:
/// in the account's node id.
fn handle_answer(data: &mut Object) {
   let found = data.remove("user_result").unwrap_or_default();
   let id = found
      .get("rest_id")
      .or_else(|| found.pointer("/result/rest_id"))
      .and_then(Value::as_str);
   let named = id.map(|id| json!({ "id": BASE64.encode(format!("User:{id}").as_bytes()) }));
   data.insert(
      "user_result_by_screen_name".to_owned(),
      json!({ "result": named }),
   );
}

/// A tab of a profile. The tree is the web client's but for the posts in it.
fn tab_answer(data: &mut Object) {
   result_in(data, "user_result", |user| {
      if let Some(user) = user.as_object_mut()
         && let Some(response) = object_in(user, "timeline_response")
      {
         web_timeline(response);
      }
   });
}

/// A post and its replies.
///
/// X does not tell the app which post began a conversation. On a post's page
/// it shows: the first post listed is the first of the conversation, where it
/// answers no other, and all the rest are in it.
fn conversation_answer(data: &mut Object) {
   let Some(Value::Object(mut thread)) = data.remove("timelineResponse") else {
      return;
   };
   each(thread.get_mut("instructions"), web_instruction);
   let mut thread = Value::Object(thread);
   if let Some(opener) = opener(&thread) {
      in_conversation(&mut thread, &opener);
   }
   data.insert(
      "threaded_conversation_with_injections_v2".to_owned(),
      thread,
   );
}

/// The id of the first post on a post's page, where it answers no other.
fn opener(thread: &Value) -> Option<String> {
   let post = thread["instructions"]
      .as_array()?
      .iter()
      .filter_map(|instruction| instruction["entries"].as_array())
      .flatten()
      .find_map(|entry| entry.pointer("/content/itemContent/tweet_results/result"))?;
   let post = post.get("tweet").unwrap_or(post);
   if post.get("reply_to_results").is_some() {
      return None;
   }
   Some(post.get("rest_id")?.as_str()?.to_owned())
}

/// Name `opener` as what began the conversation, on every post of a page that
/// is in it. A quoted or reposted post is in one of its own.
fn in_conversation(value: &mut Value, opener: &str) {
   match value {
      Value::Object(object) => {
         for (name, inner) in object {
            match name.as_str() {
               "tweet_results" => {
                  if let Some(mut post) = inner.get_mut("result") {
                     if post.get("tweet").is_some() {
                        post = &mut post["tweet"];
                     }
                     if let Some(legacy) = post.get_mut("legacy").and_then(Value::as_object_mut) {
                        legacy.insert("conversation_id_str".to_owned(), opener.into());
                     }
                  }
               },
               _ => in_conversation(inner, opener),
            }
         }
      },
      Value::Array(items) => {
         for item in items {
            in_conversation(item, opener);
         }
      },
      _ => {},
   }
}

fn posts_answer(data: &mut Object) {
   rename(data, &[("tweet_results_by_rest_ids", "tweetResult")]);
   each(data.get_mut("tweetResult"), |found| {
      if let Some(post) = found.get_mut("result") {
         web_post(post);
      }
   });
}

fn reposters_answer(data: &mut Object) {
   rename(data, &[("timeline_response", "retweeters_timeline")]);
   if let Some(response) = object_in(data, "retweeters_timeline") {
      web_timeline(response);
   }
}

fn history_answer(data: &mut Object) {
   rename(data, &[("tweet_result", "tweet_result_by_rest_id")]);
   result_in(data, "tweet_result_by_rest_id", |post| {
      if let Some(post) = post.as_object_mut()
         && let Some(response) = object_in(post, "edit_history_timeline")
      {
         web_timeline(response);
      }
   });
}

fn by_id_answer(data: &mut Object) {
   if let Some(response) = object_in(data, "timeline") {
      web_timeline(response);
   }
}

fn list_members_answer(data: &mut Object) {
   if let Some(list) = object_in(data, "list") {
      rename(list, &[("timeline_response", "members_timeline")]);
      if let Some(response) = object_in(list, "members_timeline") {
         web_timeline(response);
      }
   }
}

fn section_answer(data: &mut Object) {
   if let Some(response) = object_in(data, "timeline_response") {
      web_timeline(response);
   }
}

/// Whatever holds a `timeline`.
fn web_timeline(holder: &mut Object) {
   if let Some(timeline) = object_in(holder, "timeline") {
      each(timeline.get_mut("instructions"), web_instruction);
   }
}

fn web_instruction(instruction: &mut Value) {
   let Some(it) = instruction.as_object_mut() else {
      return;
   };
   rename(it, &[
      ("__typename", "type"),
      ("module_items", "moduleItems"),
      ("module_entry_id", "moduleEntryId"),
   ]);
   each(it.get_mut("entries"), web_entry);
   if let Some(entry) = it.get_mut("entry") {
      web_entry(entry);
   }
   each(it.get_mut("moduleItems"), web_module_item);
}

fn web_entry(entry: &mut Value) {
   let Some(it) = entry.as_object_mut() else {
      return;
   };
   rename(it, &[("entry_id", "entryId"), ("sort_index", "sortIndex")]);
   let Some(content) = object_in(it, "content") else {
      return;
   };
   copy(content, "__typename", "entryType");
   rename(content, &[
      ("cursor_type", "cursorType"),
      ("display_type", "displayType"),
   ]);
   each(content.get_mut("items"), web_module_item);
   web_item(content);
}

fn web_module_item(item: &mut Value) {
   let Some(it) = item.as_object_mut() else {
      return;
   };
   rename(it, &[("entry_id", "entryId")]);
   if let Some(inner) = object_in(it, "item") {
      web_item(inner);
   }
}

/// What an entry holds when it holds one thing, and what each item of a module
/// holds: the thing, and what X says of its place on the page.
fn web_item(it: &mut Object) {
   rename(it, &[
      ("content", "itemContent"),
      ("client_event_info", "clientEventInfo"),
      ("feedback_info", "feedbackInfo"),
   ]);
   // A post that matched the search is told from one shown for context by
   // these details (`schema::deser_search_match`).
   if let Some(details) =
      object_in(it, "clientEventInfo").and_then(|info| object_in(info, "details"))
   {
      rename(details, &[("timelines_details", "timelinesDetails")]);
      if let Some(timeline) = object_in(details, "timelinesDetails") {
         rename(timeline, &[
            ("controller_data", "controllerData"),
            ("injection_type", "injectionType"),
            ("source_data", "sourceData"),
         ]);
      }
   }
   let Some(content) = object_in(it, "itemContent") else {
      return;
   };
   copy(content, "__typename", "itemType");
   rename(content, &[
      ("tweet_display_type", "tweetDisplayType"),
      ("display_type", "userDisplayType"),
      ("list_display_type", "displayType"),
      ("cursor_type", "cursorType"),
      ("social_context", "socialContext"),
   ]);
   result_in(content, "tweet_results", web_post);
   result_in(content, "user_results", web_user);
   if let Some(list) = content.get_mut("list") {
      web_list(list);
   }
   if content.get("__typename").is_some_and(|name| name == "TimelineTrend") {
      web_trend(content);
   }
}

/// A trend or a story. The app is given links into itself.
fn web_trend(trend: &mut Object) {
   rename(trend, &[("url", "trend_url")]);
   if let Some(Value::String(url)) = object_in(trend, "trend_url").and_then(|link| link.get_mut("url"))
   {
      if let Some(story) = url.strip_prefix("twitter://trending/") {
         *url = format!("https://x.com/i/trending/{story}");
      } else if let Some(query) = url.strip_prefix("twitter://search/?query=") {
         // The app writes a space as `+`, and a plus as `%2B`.
         *url = format!("https://x.com/search?q={}", query.replace('+', "%20"));
      }
   }
   if let Some(image) = object_in(trend, "thumbnail_image") {
      rename(image, &[("original_img_url", "url")]);
   }
}

/// A post. What the web client is sent in `legacy` the app is sent in half a
/// dozen places.
fn web_post(post: &mut Value) {
   let Some(it) = post.as_object_mut() else {
      return;
   };
   drop_nulls(it);
   match it.get("__typename").and_then(Value::as_str) {
      Some("TweetWithVisibilityResults") => {
         if let Some(inner) = it.get_mut("tweet") {
            web_post(inner);
         }
         return;
      },
      Some("TweetUnavailable") => {
         rename(it, &[("message", "reason")]);
         return;
      },
      Some("TweetTombstone" | "TweetPreviewDisplay") => return,
      _ => {},
   }

   let mut legacy = take_object(it, "legacy");
   let mut details = take_object(it, "details");
   rename(&mut details, &[("self_thread_metadata", "self_thread")]);
   for name in [
      "full_text",
      "created_at_ms",
      "display_text_range",
      "self_thread",
      "conversation_control",
   ] {
      if let Some(value) = details.remove(name) {
         legacy.insert(name.to_owned(), value);
      }
   }
   legacy.append(&mut take_object(it, "counts"));
   legacy.append(&mut take_object(it, "perspective"));
   if let Some(id) = it.get("rest_id") {
      legacy.insert("id_str".to_owned(), id.clone());
   }
   if let Some(place) = it.remove("place") {
      legacy.insert("place".to_owned(), place);
   }

   let mut media = it.remove("media_entities");
   each(media.as_mut(), web_media);
   let mut entities = Object::new();
   for (name, to) in [
      ("hashtag_entities", "hashtags"),
      ("cashtag_entities", "symbols"),
      ("timestamp_entities", "timestamps"),
      ("url_entities", "urls"),
      ("mention_entities", "user_mentions"),
   ] {
      if let Some(found) = details.remove(name).or_else(|| it.remove(name)) {
         entities.insert(to.to_owned(), found);
      }
   }
   if let Some(media) = media.filter(|media| media.as_array().is_some_and(|all| !all.is_empty())) {
      entities.insert("media".to_owned(), media.clone());
      legacy.insert("extended_entities".to_owned(), json!({ "media": media }));
   }
   legacy.insert("entities".to_owned(), entities.into());

   // The post this one answers. X does not tell the app which one began the
   // conversation ([`conversation_answer`]).
   if let Some(id) = it.get("reply_to_results").and_then(|to| to.get("rest_id")) {
      legacy.insert("in_reply_to_status_id_str".to_owned(), id.clone());
   }
   if let Some(author) = it
      .get("reply_to_user_results")
      .and_then(|to| to.get("result"))
   {
      for (at, to) in [
         ("/rest_id", "in_reply_to_user_id_str"),
         ("/core/screen_name", "in_reply_to_screen_name"),
      ] {
         if let Some(value) = author.pointer(at) {
            legacy.insert(to.to_owned(), value.clone());
         }
      }
   }

   // The quoted post is there in full under its alias. The field of its own
   // name has its id alone, and is all there is of one a quoted post quotes.
   if let Some(quoted) = it.remove("quoted_tweet_results") {
      legacy.insert("is_quote_status".to_owned(), true.into());
      if let Some(id) = quoted.get("rest_id") {
         legacy.insert("quoted_status_id_str".to_owned(), id.clone());
      }
   }
   rename(it, &[("quotedPostResults", "quoted_status_result")]);
   result_in(it, "quoted_status_result", web_post);
   rename(&mut legacy, &[(
      "repostedStatusResults",
      "retweeted_status_result",
   )]);
   result_in(&mut legacy, "retweeted_status_result", web_post);
   web_post_facts(it, &mut legacy);
   it.insert("legacy".to_owned(), legacy.into());

   if let Some(core) = object_in(it, "core") {
      result_in(core, "user_results", web_user);
   }
   // A link to another post comes with a card that is its address and nothing
   // else. The web client is sent none for it.
   if it
      .get("card")
      .is_some_and(|card| card.get("legacy").is_none())
   {
      it.remove("card");
   }
   if let Some(note) = object_in(it, "birdwatch_pivot").and_then(|it| object_in(it, "subtitle")) {
      each(note.get_mut("entities"), |entity| {
         if let Some(entity) = entity.as_object_mut() {
            rename(entity, &[
               ("from_index", "fromIndex"),
               ("to_index", "toIndex"),
            ]);
         }
      });
   }
   if let Some(article) = it
      .get_mut("article")
      .and_then(|article| article.pointer_mut("/article_results/result"))
      .and_then(Value::as_object_mut)
      && let Some(mut cover) = article.remove("cover_media_results")
      && let Some(cover) = cover.get_mut("result")
   {
      article.insert("cover_media".to_owned(), cover.take());
   }
}

/// What the web client is told of a post in `legacy` and the app is told
/// elsewhere or in other words. The pages here do without, and a program that
/// reads a raw search does not.
fn web_post_facts(post: &Object, legacy: &mut Object) {
   if let Some(time) = legacy
      .get("created_at_ms")
      .and_then(Value::as_i64)
      .and_then(web_time)
   {
      legacy.insert("created_at".to_owned(), time.into());
   }
   if let Some(author) = post.get("core").and_then(|core| {
      core
         .pointer("/user_results/rest_id")
         .or_else(|| core.pointer("/user_results/result/rest_id"))
   }) {
      legacy.insert("user_id_str".to_owned(), author.clone());
   }
   if !legacy.contains_key("is_quote_status") {
      legacy.insert("is_quote_status".to_owned(), false.into());
   }
   // A post that answers nobody began the conversation it is in. Which one an
   // answer or a repost is in is not said.
   let elsewhere = ["reply_to_results", "reply_to_user_results"]
      .iter()
      .any(|name| post.contains_key(*name))
      || legacy.contains_key("retweeted_status_result");
   if !elsewhere && let Some(id) = post.get("rest_id") {
      legacy.insert("conversation_id_str".to_owned(), id.clone());
   }
}

/// One photo, video, or GIF of a post.
fn web_media(media: &mut Value) {
   let Some(it) = media.as_object_mut() else {
      return;
   };
   drop_nulls(it);
   let mut file = it
      .remove("media_results")
      .and_then(|mut results| results.get_mut("result").map(Value::take))
      .unwrap_or_default();
   if let Some(availability) = file.get_mut("media_availability_v2") {
      it.insert("ext_media_availability".to_owned(), availability.take());
   }
   if let Some(author) = it.remove("source_user_results") {
      let mut info = take_object(it, "additional_media_info");
      info.insert("source_user".to_owned(), json!({ "user_results": author }));
      it.insert("additional_media_info".to_owned(), info.into());
   }
   let Some(info) = file.get_mut("media_info") else {
      return;
   };
   let kind = match info["__typename"].as_str() {
      Some("ApiImage") => "photo",
      Some("ApiVideo") => "video",
      Some("ApiGif") => "animated_gif",
      _ => return,
   };
   it.insert("type".to_owned(), kind.into());
   // Of a video or a GIF the picture is the still shown before it plays.
   let picture = if kind == "photo" {
      &*info
   } else {
      &info["preview_image"]
   };
   if let Some(url) = picture.get("original_img_url") {
      it.insert("media_url_https".to_owned(), url.clone());
   }
   if let (Some(width), Some(height)) = (
      picture
         .get("original_img_width")
         .filter(|width| width.is_i64()),
      picture
         .get("original_img_height")
         .filter(|height| height.is_i64()),
   ) {
      it.insert(
         "original_info".to_owned(),
         json!({ "width": width, "height": height }),
      );
   }
   if let Some(text) = info.get("alt_text").or_else(|| picture.get("alt_text")) {
      it.insert("ext_alt_text".to_owned(), text.clone());
   }
   if kind == "photo" {
      return;
   }
   each(info.get_mut("variants"), |variant| {
      if let Some(variant) = variant.as_object_mut() {
         drop_nulls(variant);
         rename(variant, &[("bit_rate", "bitrate")]);
      }
   });
   let mut video = Object::new();
   for name in ["duration_millis", "variants"] {
      if let Some(value) = info.get_mut(name).filter(|value| !value.is_null()) {
         video.insert(name.to_owned(), value.take());
      }
   }
   it.insert("video_info".to_owned(), video.into());
}

/// An account: the author of a post, or one a search for people found.
fn web_user(user: &mut Value) {
   let Some(it) = user.as_object_mut() else {
      return;
   };
   drop_nulls(it);
   if it
      .get("__typename")
      .is_some_and(|kind| kind == "UserUnavailable")
   {
      rename(it, &[("unavailable_reason", "reason")]);
      return;
   }
   if let Some(blue) = it
      .get("verification")
      .and_then(|verification| verification.get("is_blue_verified"))
      .cloned()
   {
      it.insert("is_blue_verified".to_owned(), blue);
   }
   if let Some(core) = object_in(it, "core")
      && let Some(joined) = core
         .remove("created_at_ms")
         .and_then(|ms| web_time(ms.as_i64()?))
   {
      core.insert("created_at".to_owned(), joined.into());
   }
   // The app asks for how many posts an account has on no page but one of
   // people, and never for how many it liked or how many have media. Left out
   // they would read as none.
   let posts = it
      .get("tweet_counts")
      .and_then(|counts| counts.get("tweets"))
      .and_then(Value::as_i64)
      .unwrap_or(UNKNOWN_COUNT);
   it.insert(
      "tweet_counts".to_owned(),
      json!({ "tweets": posts, "media_tweets": UNKNOWN_COUNT }),
   );
   it.insert(
      "action_counts".to_owned(),
      json!({ "favorites_count": UNKNOWN_COUNT }),
   );
}

fn web_list(list: &mut Value) {
   let Some(it) = list.as_object_mut() else {
      return;
   };
   drop_nulls(it);
   copy(it, "rest_id", "id_str");
   rename(it, &[("owner_results", "user_results")]);
   result_in(it, "user_results", web_user);
   for (from, to) in [
      ("banner_media_results", "banner_media"),
      ("custom_banner_media_results", "custom_banner_media"),
      ("default_banner_media_results", "default_banner_media"),
   ] {
      if let Some(mut banner) = it.remove(from)
         && let Some(file) = banner.get_mut("result")
      {
         it.insert(to.to_owned(), file.take());
      }
   }
}

/// A time as the web client is sent it: `Tue Mar 21 20:50:14 +0000 2006`.
fn web_time(millis: i64) -> Option<String> {
   OffsetDateTime::from_unix_timestamp(millis.div_euclid(1000))
      .ok()?
      .format(format_description!(
         "[weekday repr:short] [month repr:short] [day] [hour]:[minute]:[second] +0000 [year]"
      ))
      .ok()
}

/// Put each value that is there under the name the web client knows it by.
fn rename(object: &mut Object, names: &[(&str, &str)]) {
   for &(from, to) in names {
      if let Some(value) = object.remove(from) {
         object.insert(to.to_owned(), value);
      }
   }
}

fn copy(object: &mut Object, from: &str, to: &str) {
   if let Some(value) = object.get(from).cloned() {
      object.insert(to.to_owned(), value);
   }
}

/// A field with no value and a field that is not there read the same, but for
/// a number or a list, which cannot be read from `null`.
fn drop_nulls(object: &mut Object) {
   object.retain(|_, value| !value.is_null());
}

fn object_in<'a>(object: &'a mut Object, name: &str) -> Option<&'a mut Object> {
   object.get_mut(name)?.as_object_mut()
}

fn take_object(object: &mut Object, name: &str) -> Object {
   match object.remove(name) {
      Some(Value::Object(mut taken)) => {
         drop_nulls(&mut taken);
         taken
      },
      _ => Object::new(),
   }
}

fn each(list: Option<&mut Value>, change: impl Fn(&mut Value)) {
   if let Some(items) = list.and_then(Value::as_array_mut) {
      items.iter_mut().for_each(change);
   }
}

/// Change what is in `{name: {result: …}}`.
fn result_in(object: &mut Object, name: &str, change: impl Fn(&mut Value)) {
   if let Some(result) = object_in(object, name).and_then(|results| results.get_mut("result")) {
      change(result);
   }
}

#[cfg(test)]
#[path = "android_tests.rs"]
mod tests;
