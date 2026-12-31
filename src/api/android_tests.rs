use serde::{
   Deserialize as _,
   de::DeserializeOwned,
};

use super::*;
use crate::{
   api::{
      methods::{
         RawBody,
         RequestMethods,
         Verbs,
      },
      parser,
      schema::{
         ConversationData,
         GqlResponse,
         ProfileSpotlightsData,
         SearchTimelineData,
         TweetResultsByRestIdsData,
         UserResultData,
         UserTimelineData,
      },
   },
   types::{
      Timeline,
      Tweet,
      VerifiedType,
   },
};

/// The first page of the Top tab for `lol`, matching 12.54.3 (`2026-12-30`
/// capture): `media_upload_video_editor_v2_song_pill_enabled` is `true`.
const APP_SEARCH_URL: &str = "https://api.x.com/graphql/XuhTl7dWex5MKl7SrEotnQ/SearchTimelineQuery?variables=%7B%22query%22%3A%22lol%22%2C%22timeline_type%22%3A%22Top%22%2C%22query_source%22%3A%22typed_query%22%2C%22count%22%3A30%2C%22cursor%22%3Anull%2C%22autoplay_enabled%22%3Anull%2C%22context%22%3Anull%2C%22cards_platform%22%3Anull%2C%22include_cta%22%3Afalse%7D&features=%7B%22android_immersive_media_player_playlist_enabled%22%3Atrue%2C%22android_profile_dark_images_fetch_enabled%22%3Afalse%2C%22grok_edit_with_grok_button_under_post_include_grok_image_annotation_in_graphql%22%3Afalse%2C%22grok_translations_android_bio_auto_translation_is_enabled%22%3Afalse%2C%22grok_translations_community_note_auto_translation_is_enabled%22%3Atrue%2C%22grok_translations_community_note_translation_is_enabled%22%3Atrue%2C%22grok_translations_post_auto_translation_is_enabled%22%3Atrue%2C%22immersive_video_status_linkable_timestamps%22%3Atrue%2C%22media_upload_video_editor_v2_song_pill_enabled%22%3Atrue%2C%22subscriptions_feature_can_gift_premium%22%3Afalse%2C%22unified_cards_destination_url_params_enabled%22%3Atrue%2C%22x_android_conversation_quick_reply_bar_enabled%22%3Afalse%2C%22x_android_jetfuel_supplementary_frame_enabled%22%3Afalse%2C%22x_elections_post_context_enabled%22%3Atrue%2C%22x_lite_profile_work_experience_enabled%22%3Atrue%2C%22x_lite_quick_promote_analytics_banner_enabled%22%3Afalse%2C%22x_sports_post_context_enabled%22%3Atrue%7D";

/// The app's query for the web client's `name`.
fn app(name: &str) -> &'static Query {
   QUERIES
      .iter()
      .find(|query| operation_name(query.key) == name)
      .unwrap()
}

fn url_for(query: &str, cursor: Option<&str>, product: &str) -> String {
   let asked = endpoints::search_vars(query, cursor, product);
   let built = app("SearchTimeline").request(&asked).unwrap();
   assert!(built.body.is_empty());
   assert_eq!(built.polling, cursor.is_none());
   built.url
}

#[test]
fn a_search_is_the_one_the_app_sent() {
   assert_eq!(url_for("lol", None, "Top"), APP_SEARCH_URL);
   // A later page differs by its tab and its cursor alone.
   assert_eq!(
      url_for("lol", Some("DAADDAAB-_AA"), "Latest"),
      APP_SEARCH_URL
         .replace("%22Top%22", "%22Latest%22")
         .replace("cursor%22%3Anull", "cursor%22%3A%22DAADDAAB-_AA%22"),
   );
}

#[test]
fn the_app_escapes_all_that_is_not_unreserved() {
   let url = url_for("(it's #1!) ~a-b_c.d* é+", None, "Top");
   assert!(
      url.contains(
         "%22query%22%3A%22%28it%27s%20%231%21%29%20~a-b_c.d%2A%20%C3%A9%2B%22%2C%22timeline_type"
      ),
      "{url}"
   );
}

/// Every call that can go out as the app's, by the variables teapot makes it
/// with, and the variables the app has for it.
#[test]
fn every_query_is_asked_for_with_the_apps_variables() {
   let tab = |by: &str, id: &str, cursor: &str, more: &str| {
      format!(
         r#"{{"{by}":"{id}","count":null,"cursor":{cursor},"autoplay_enabled":null,"context":null,"cards_platform":null{more}}}"#
      )
   };
   let most_liked = r#","sort_by_most_liked":null"#;
   let calls = [
      (
         endpoints::GRAPH_USER_BY_ID,
         endpoints::user_by_id_vars("7"),
         r#"{"rest_id":"7","include_can_pay":true}"#.to_owned(),
      ),
      (
         endpoints::GRAPH_USER,
         endpoints::user_by_screen_name_vars("ada"),
         r#"{"screen_name":"ada","include_can_pay":true}"#.to_owned(),
      ),
      (
         endpoints::GRAPH_PROFILE_SPOTLIGHTS,
         endpoints::profile_spotlights_vars("ada"),
         r#"{"screen_name":"ada","include_can_pay":true}"#.to_owned(),
      ),
   ];
   for (endpoint, asked, sent) in calls {
      let query = app(operation_name(endpoint));
      let built = query.request(&asked).unwrap();
      assert!(built.body.is_empty() && !query.post && !built.polling);
      let (head, tail) = built.url.split_once("?variables=").unwrap();
      assert_eq!(head, format!("https://api.x.com/graphql/{}", query.path));
      let (variables, features) = tail.split_once("&features=").unwrap();
      let read = |text: &str| percent_decode_str(text).decode_utf8().unwrap().into_owned();
      assert_eq!(read(variables), sent, "{endpoint}");
      assert_eq!(read(features), query.features);
   }
   let (first, next) = (None, Some("c"));
   for (name, asked, sent) in [
      (
         "UserOriginalsTimeline",
         endpoints::user_originals_vars("7", first, false),
         tab("rest_id", "7", "null", most_liked),
      ),
      (
         "UserOriginalsTimeline",
         endpoints::user_originals_vars("7", next, true),
         tab("rest_id", "7", r#""c""#, r#","sort_by_most_liked":true"#),
      ),
      (
         "UserHighlightsTweets",
         endpoints::user_highlights_vars("7", next, false),
         tab("rest_id", "7", r#""c""#, most_liked),
      ),
      (
         "MediaTimelineV2",
         endpoints::user_media_v2_vars("7", next),
         tab("rest_id", "7", r#""c""#, ""),
      ),
      (
         "UserWithProfileTweetsAndRepliesQueryV2",
         endpoints::user_tweets_and_replies_v2_vars("7", first),
         tab("rest_id", "7", "null", ""),
      ),
      (
         "UserRepliesTimeline",
         endpoints::user_replies_vars("7", next),
         tab("rest_id", "7", r#""c""#, ""),
      ),
      (
         "UserRepostsTimeline",
         endpoints::user_reposts_vars("7", first),
         tab("rest_id", "7", "null", ""),
      ),
      (
         "UserArticlesTweets",
         endpoints::user_articles_vars("7", first),
         tab("rest_id", "7", "null", ""),
      ),
      (
         "Retweeters",
         endpoints::retweeters_vars("20", next),
         tab("postId", "20", r#""c""#, r#","enable_ranking":false"#),
      ),
      (
         "TweetEditHistory",
         endpoints::tweet_edit_history_vars("20"),
         tab("rest_id", "20", "null", ""),
      ),
      (
         "TweetResultsByRestIds",
         endpoints::tweets_by_ids_vars(&["20".to_owned(), "21".to_owned()]),
         r#"{"rest_ids":["20","21"],"include_can_pay":true}"#.to_owned(),
      ),
      (
         "TweetDetail",
         endpoints::tweet_detail_vars("20", next, "Likes"),
         r#"{"postId":"20","cursor":"c","ranking_mode":"Likes","include_can_pay":true,"include_cta":false}"#
            .to_owned(),
      ),
      (
         "GenericTimelineById",
         endpoints::generic_timeline_vars("VGltZQ==", first),
         r#"{"timelineId":"VGltZQ==","count":null,"cursor":null,"context":null,"cards_platform":null,"sort_by_most_liked":null}"#
            .to_owned(),
      ),
      (
         "HomeTimeline",
         endpoints::section_vars("1000000000000000005", next),
         r#"{"count":30,"cursor":"c","request_context":null,"autoplay_enabled":true,"include_can_pay":true,"seen_tweet_ids":[],"topic_ids":null,"tag":"1000000000000000005"}"#
            .to_owned(),
      ),
   ] {
      let asked: Value = serde_json::from_str(&asked).unwrap();
      let query = app(name);
      assert_eq!((query.variables)(&asked), Some(sent), "{name}");
      let built = query.request(&asked.to_string()).unwrap();
      let expected_polling = query.timeline && asked["cursor"].is_null();
      assert_eq!(built.polling, expected_polling, "{name}");
   }
   // One that says nothing of what is wanted is no call.
   for query in QUERIES {
      assert!(query.request("{}").is_err(), "{}", query.path);
   }
}

/// A post page is posted, as a topic's timeline is: its variables and its
/// features as text in one JSON body, compressed. This is the body the phone sent on
/// 2026-12-22, for another post.
#[test]
fn a_post_page_is_the_body_the_app_posts() {
   use std::io::Read as _;

   let query = app("TweetDetail");
   assert!(query.post);
   assert_eq!(QUERIES.iter().filter(|query| query.post).count(), 2);
   let built = query
      .request(r#"{"focalTweetId":"20","rankingMode":"Relevance","withVoice":true}"#)
      .unwrap();
   assert!(built.polling);
   assert_eq!(
      built.url,
      "https://api.x.com/graphql/n_i36wfmyYTDpaBb0V9dHA/ConversationTimeline"
   );
   // As Java writes the header: no time, no name, no system.
   assert_eq!(built.body[..10], [0x1F, 0x8B, 8, 0, 0, 0, 0, 0, 0, 0]);
   let mut read = String::new();
   flate2::read::GzDecoder::new(&built.body[..])
      .read_to_string(&mut read)
      .unwrap();
   let features = TIMELINE_FEATURES.replace('"', r#"\""#);
   assert_eq!(
      read,
      format!(
         r#"{{"variables":"{{\"postId\":\"20\",\"cursor\":null,\"ranking_mode\":\"Relevance\",\"include_can_pay\":true,\"include_cta\":false}}","features":"{features}"}}"#
      )
   );
}

/// One table says which calls are the app's: what each is counted under names
/// it as the web client does, so that everything told by a call's name holds.
#[test]
fn a_call_is_the_apps_where_the_choice_says_so() {
   let mut keys = std::collections::BTreeSet::new();
   for query in QUERIES {
      assert!(keys.insert(query.key), "{} is listed twice", query.key);
      let name = operation_name(query.key);
      let id = query
         .key
         .strip_prefix("android:")
         .and_then(|key| key.strip_suffix(name))
         .unwrap();
      assert!(
         query.path.starts_with(id),
         "{} and {}",
         query.key,
         query.path
      );
      assert_eq!(super::query(query.key).unwrap().path, query.path);
      // Whichever id the web client has for it, and whichever verb.
      for endpoint in [format!("anId/{name}"), format!("post:anId/{name}")] {
         assert!(super::query(&endpoint).is_none());
         assert_eq!(key_for(SendAs::Web, &endpoint), None);
         assert_eq!(key_for(SendAs::Android, &endpoint), Some(query.key));
         assert_eq!(
            key_for(SendAs::AndroidSearch, &endpoint),
            matches!(name, "SearchTimeline" | "ListSearch" | "PeopleSearch").then_some(query.key)
         );
      }
   }
   // What the app has no query for stays the web client's.
   for endpoint in [
      endpoints::GRAPH_FOLLOWING,
      endpoints::GRAPH_COMMUNITY_TWEETS,
      endpoints::GRAPH_LIST_TWEETS,
   ] {
      assert_eq!(key_for(SendAs::Android, endpoint), None, "{endpoint}");
   }
}

/// A raw search is X's answer to the web client, unless raw searches are to go
/// out as the others do.
#[tokio::test]
async fn a_raw_search_is_the_web_clients_until_it_is_to_be_the_same() {
   let search = endpoints::GRAPH_SEARCH_TIMELINE;
   for send_as in SendAs::ALL {
      let others = key_for(send_as, search);
      assert_eq!(
         others,
         send_as.covers("SearchTimeline").then_some(SEARCH_KEY)
      );
      let asked = async || key_for(send_as, search);
      assert_eq!(as_raw(RawSearches::Web, asked()).await, None);
      assert_eq!(as_raw(RawSearches::Same, asked()).await, others);

      let methods = RequestMethods::new(Verbs::defaults());
      methods.set_send_as(send_as);
      for (raw, body) in [
         (RawSearches::Web, RawBody::Exact),
         (
            RawSearches::Same,
            if others.is_some() {
               RawBody::Reshaped
            } else {
               RawBody::Exact
            },
         ),
         (RawSearches::Off, RawBody::Refused),
      ] {
         methods.set_raw_searches(raw);
         assert_eq!(methods.raw_searches(), raw);
         assert_eq!(methods.raw_body(), body, "{send_as:?} {raw:?}");
      }
   }
}

#[test]
fn an_account_keeps_its_phone() {
   // In the form of the app's own on public lists. The phone part is fixed;
   // the version prefix is whatever is in force ([`identity`]).
   let agent = user_agent(2);
   assert!(agent.starts_with("TwitterAndroid/"), "{agent}");
   assert!(
      agent.ends_with(") Pixel+8a/17 (Google;Pixel+8a;google;akita;0;;1;2015)"),
      "{agent}"
   );
   // The list's length decides every account's phone, so it stays as it was.
   assert_eq!(PHONES.len(), 7);
   let mut seen = std::collections::BTreeSet::new();
   for id in -3..500 {
      let agent = user_agent(id);
      assert_eq!(agent, user_agent(id));
      assert!(agent.contains("/17 ("), "{agent}");
      seen.insert(agent);
   }
   assert_eq!(seen.len(), PHONES.len());
}

#[test]
fn the_headers_are_the_apps_in_its_order() {
   let names = |form: Form, polling: bool, guest_token: Option<&str>| -> Vec<String> {
      let mut sent = headers(7, "secret", form, polling, guest_token, None, None).unwrap();
      sent.insert(header::AUTHORIZATION, HeaderValue::from_static("signed"));
      finish_headers(&mut sent, form);
      sent.keys().map(|name| name.as_str().to_owned()).collect()
   };
   // The order the app sends, updated to 12.54.2: `x-twitter-active-user`
   // before `x-twitter-polling`. Built here without `x-attest-token` (it is set
   // right after `x-twitter-client-device-ad-id` when present) and without the
   // `x-attest-signature` the app adds on POST.
   let device = [
      "trusted-device-id",
      "user-agent",
      "x-client-uuid",
      "x-twitter-api-version",
      "x-twitter-client",
      "x-twitter-client-deviceid",
      "x-twitter-client-flavor",
      "x-twitter-client-version",
      "x-twitter-client-adid",
      "accept-language",
      "x-twitter-client-language",
      "x-twitter-client-limit-ad-tracking",
      "x-twitter-client-device-ad-id",
   ];
   let expect = |before: &[&str], after: &[&str]| -> Vec<String> {
      [before, &device, after]
         .concat()
         .into_iter()
         .map(str::to_owned)
         .collect()
   };
   // First page of SearchTimelineQuery (cursor: null) in the recording.
   assert_eq!(
      names(Form::Get, true, None),
      expect(&["apollo-require-preflight", "accept"], &[
         "x-twitter-active-user",
         "x-twitter-polling",
         "authorization",
         "accept-encoding",
      ])
   );
   assert_eq!(
      headers(7, "secret", Form::Get, true, None, None, None).unwrap()["x-twitter-polling"],
      "true"
   );
   // Paginated SearchTimelineQuery (cursor != null) or non-timeline GET.
   assert_eq!(
      names(Form::Get, false, None),
      expect(&["apollo-require-preflight", "accept"], &[
         "x-twitter-active-user",
         "authorization",
         "accept-encoding",
      ])
   );
   // Optional guest token sits right before authorization if supplied.
   assert_eq!(
      names(Form::Get, true, Some("1234")),
      expect(&["apollo-require-preflight", "accept"], &[
         "x-twitter-active-user",
         "x-twitter-polling",
         "x-guest-token",
         "authorization",
         "accept-encoding",
      ])
   );
   // First page of ConversationTimeline (POST, cursor: null).
   assert_eq!(
      names(Form::Post, true, None),
      expect(&["accept"], &[
         "x-twitter-active-user",
         "x-twitter-polling",
         "authorization",
         "content-encoding",
         "accept-encoding",
         "content-type",
      ])
   );
   assert_eq!(
      names(Form::Post, false, None),
      expect(&["accept"], &[
         "x-twitter-active-user",
         "authorization",
         "content-encoding",
         "accept-encoding",
         "content-type",
      ])
   );
   assert_eq!(
      names(Form::Rest, false, None),
      expect(&[], &[
         "x-twitter-active-user",
         "authorization",
         "accept-encoding",
      ])
   );

   // An install's ids are its own, and stay what they are.
   let id = |credential: &str, name: &str| {
      headers(7, credential, Form::Get, false, None, None, None).unwrap()[name].clone()
   };
   for (name, length) in [
      ("trusted-device-id", 36),
      ("x-client-uuid", 36),
      ("x-twitter-client-deviceid", 16),
   ] {
      assert_eq!(id("secret", name), id("secret", name), "{name}");
      assert_ne!(id("secret", name), id("other", name), "{name}");
      assert_eq!(id("secret", name).len(), length, "{name}");
   }
   let uuid = install_uuid("client uuid", "secret");
   assert_eq!(&uuid[14..15], "4", "{uuid}");
   assert!(matches!(&uuid[19..20], "8" | "9" | "a" | "b"), "{uuid}");
   assert_ne!(
      id("secret", "trusted-device-id"),
      id("secret", "x-client-uuid")
   );
}

#[test]
fn a_guest_token_is_read_from_its_answer() {
   assert_eq!(
      guest_token(br#"{"guest_token":"2070000000000000001"}"#).as_deref(),
      Some("2070000000000000001")
   );
   for other in [
      r#"{"guest_token":""}"#,
      r#"{"guest_token":"a b"}"#,
      "{}",
      "",
      "[]",
   ] {
      assert_eq!(guest_token(other.as_bytes()), None, "{other}");
   }
}

/// The guest token of a recorded signup, issued 2026-12-24 at 19:44:41 UTC.
#[test]
fn a_guest_token_is_kept_for_two_hours() {
   let token = "2136186318937891002";
   let issued = 1_798_141_481_000;
   assert!(guest_is_live(token, issued));
   assert!(guest_is_live(token, issued + 119 * 60_000));
   assert!(!guest_is_live(token, issued + 121 * 60_000));
   for other in ["", "none", "0"] {
      assert!(!guest_is_live(other, issued), "{other:?}");
   }
}

/// An account that holds the token the app is given at login signs with it,
/// and what it signs is what the URL says.
#[test]
fn a_call_is_signed_as_its_url_reads() {
   let url = url_for("it's #1", None, "Top");
   let signed = sign("GET", &url, "", "7-token", "secret");
   assert!(
      signed.starts_with(
         r#"OAuth realm="https://api.twitter.com/", oauth_version="1.0", oauth_token="7-token", oauth_nonce=""#
      ),
      "{signed}"
   );
   let keys: Vec<&str> = signed
      .strip_prefix("OAuth ")
      .unwrap()
      .split(", ")
      .map(|field| field.split_once('=').unwrap().0)
      .collect();
   assert_eq!(keys, [
      "realm",
      "oauth_version",
      "oauth_token",
      "oauth_nonce",
      "oauth_timestamp",
      "oauth_signature",
      "oauth_consumer_key",
      "oauth_signature_method",
   ]);
   let nonce = signed
      .split_once(r#"oauth_nonce=""#)
      .unwrap()
      .1
      .split_once('"')
      .unwrap()
      .0;
   assert!(
      nonce.len() >= 20 && nonce.bytes().all(|byte| byte.is_ascii_digit()),
      "{nonce}"
   );
   assert!(
      signed.contains(r#"oauth_consumer_key="3nVuSoBZnx6U4vzUxf5w""#),
      "{signed}"
   );
}

/// X reads the fields of a form into what is signed, and a body of any other
/// kind not. Signed without its fields a settings write is refused as if the
/// account's token were dead.
#[test]
fn a_form_is_signed_with_its_fields_and_json_is_not() {
   use ring::hmac;

   const KEPT: &AsciiSet = &NON_ALPHANUMERIC
      .remove(b'-')
      .remove(b'.')
      .remove(b'_')
      .remove(b'~');
   let encode = |text: &str| utf8_percent_encode(text, KEPT).to_string();
   for (body, extra) in [
      (
         Body::Fields("display_sensitive_media=true"),
         Some(("display_sensitive_media", "true")),
      ),
      (Body::Json(r#"{"optInFiltering":false}"#), None),
   ] {
      let signed = sign("POST", SETTINGS_URL, body.signed(), "7-token", "secret");
      let given = |name: &str| -> String {
         let from = signed.split_once(&format!("{name}=\"")).unwrap().1;
         percent_decode_str(from.split_once('"').unwrap().0)
            .decode_utf8()
            .unwrap()
            .into_owned()
      };
      let (base, query) = SETTINGS_URL.split_once('?').unwrap();
      let mut all: Vec<(String, String)> = query
         .split('&')
         .filter_map(|field| field.split_once('='))
         .chain(extra)
         .map(|(name, value)| (name.to_owned(), value.to_owned()))
         .collect();
      for name in [
         "oauth_consumer_key",
         "oauth_nonce",
         "oauth_signature_method",
         "oauth_timestamp",
         "oauth_token",
         "oauth_version",
      ] {
         all.push((name.to_owned(), given(name)));
      }
      all.sort();
      let all: Vec<String> = all
         .iter()
         .map(|(name, value)| format!("{}={}", encode(name), encode(value)))
         .collect();
      let text = format!("POST&{}&{}", encode(base), encode(&all.join("&")));
      let key = format!("{}&secret", encode(endpoints::CONSUMER_SECRET));
      let key = hmac::Key::new(hmac::HMAC_SHA1_FOR_LEGACY_USE_ONLY, key.as_bytes());
      let expected = BASE64.encode(hmac::sign(&key, text.as_bytes()).as_ref());
      assert_eq!(given("oauth_signature"), expected, "{body:?}");
   }
}

/// An account's own settings go where the app sends them, in the shape it
/// sends them in.
#[test]
fn the_settings_that_hide_posts_are_written_where_the_app_writes_them() {
   assert_eq!(
      SETTINGS_URL,
      "https://api.x.com/1.1/account/settings.json?include_ext_dm_nsfw_media_filter=true&\
       include_mention_filter=true&include_universal_quality_filtering=true&\
       include_ext_sharing_audiospaces_listening_data_with_followers=true"
   );
   assert_eq!(
      safety_url("42"),
      "https://api.x.com/1.1/strato/column/User/42/search/searchSafety"
   );
   let form = Body::Fields("a=b");
   assert_eq!(
      (form.content_type(), form.text(), form.signed()),
      ("application/x-www-form-urlencoded", "a=b", "a=b")
   );
   let json = Body::Json("{}");
   assert_eq!(
      (json.content_type(), json.text(), json.signed()),
      ("application/json; charset=UTF8", "{}", "")
   );
   // A search account is let make both, which are about itself.
   for key in [SETTINGS_KEY, SAFETY_KEY] {
      assert!(crate::types::is_app_call(key), "{key}");
   }
}

// ── Answers ─────────────────────────────────────────────────────────────

/// `data` of an answer, read from the tree of it, as every page but a search
/// is.
fn data<T: DeserializeOwned>(web: &Value) -> T {
   let envelope = GqlResponse::<T>::deserialize(web).unwrap();
   envelope.data.unwrap()
}

/// An answer of the app's to a search, with these instructions.
fn found(instructions: &Value) -> Value {
   let answer = json!({"data": {"search": {"rest_id": "q", "timeline_response": {
      "id": "x", "timeline": {"id": "y", "instructions": instructions}
   }}}});
   web_answer(app("SearchTimeline"), &serde_json::to_vec(&answer).unwrap()).unwrap()
}

/// [`found`], read from the text of it, as every search is.
fn read(instructions: &Value) -> SearchTimelineData {
   let text = found(instructions).to_string();
   let envelope = serde_json::from_str::<GqlResponse<_>>(&text).unwrap();
   envelope.data.unwrap()
}

fn entry(id: &str, content: Value) -> Value {
   json!({"entry_id": id, "sort_index": "9", "content": {
      "__typename": "TimelineTimelineItem",
      "content": content,
      "client_event_info": {"component": "result", "details": {"timelines_details": {
         "controller_data": "DAACDAAF"
      }}}
   }})
}

fn cursor(id: &str, kind: &str, value: &str) -> Value {
   json!({"entry_id": id, "sort_index": "0", "content": {
      "__typename": "TimelineTimelineCursor", "cursor_type": kind, "value": value
   }})
}

fn post_entry(result: Value) -> Value {
   let id = result["rest_id"].as_str().unwrap_or("1").to_owned();
   entry(
      &format!("tweet-{id}"),
      json!({"__typename": "TimelineTweet", "tweet_display_type": "Tweet", "tweet_results": {
         "rest_id": id, "result": result
      }}),
   )
}

fn author() -> Value {
   json!({"rest_id": "7", "result": {
      "__typename": "User", "rest_id": "7",
      "core": {"name": "Ada", "screen_name": "ada", "created_at_ms": 1_142_974_214_000_i64},
      "avatar": {"image_url": "https://pbs.twimg.com/profile_images/1/a_normal.jpg"},
      "profile_bio": {"description": "Engines", "entities": {"description": {}}},
      "relationship_counts": {"followers": 10, "following": 3},
      "pinned_items": {"tweet_ids_str": ["55"]},
      "privacy": {"protected": false, "suspended": false},
      "legacy": {"want_retweets": false, "profile_interstitial_type": ""},
      "verification": {"is_blue_verified": true, "verified": false}
   }})
}

fn post(id: &str, text: &str) -> Value {
   json!({
      "__typename": "Tweet", "rest_id": id, "id": "VHdlZXQ=",
      "core": {"user_results": author()},
      "details": {
         "full_text": text, "created_at_ms": 1_797_568_335_000_i64,
         "display_text_range": [0, text.chars().count()],
         "hashtag_entities": [], "cashtag_entities": [], "timestamp_entities": [], "smarttags": []
      },
      "counts": {
         "favorite_count": 9054, "reply_count": 593, "retweet_count": 856, "quote_count": 286,
         "bookmark_count": 440
      },
      "views": {"count": "5040702"},
      "legacy": {"lang": "en", "possibly_sensitive": true},
      "perspective": {"favorited": false, "retweeted": false},
      "media_entities": [], "url_entities": [], "mention_entities": [],
      "edit_control": {"__typename": "EditControlInitial", "edit_tweet_ids": [id]},
      "is_translatable": false
   })
}

/// The posts are the same whether they are read from the tree of an answer or
/// from the text of it. A type that took the two differently would lose posts
/// on one kind of page and not on the other.
fn page(entries: &[Value]) -> Timeline {
   let instructions = json!([
      {"__typename": "TimelineClearCache"},
      {"__typename": "TimelineAddEntries", "entries": entries},
   ]);
   let text = parser::parse_search_timeline(&read(&instructions));
   let tree = parser::parse_search_timeline(&data(&found(&instructions)));
   assert_eq!(format!("{tree:?}"), format!("{text:?}"));
   text
}

fn only(result: Value) -> Tweet {
   let mut found = page(&[post_entry(result)]).content;
   assert_eq!(found.len(), 1);
   found.remove(0).remove(0)
}

#[test]
fn a_post_is_read_whole() {
   let tweet = only(post("20", "just setting up my twttr"));
   assert_eq!(tweet.id, 20);
   assert_eq!(tweet.text, "just setting up my twttr");
   assert_eq!(tweet.time.unwrap().unix_timestamp(), 1_797_568_335);
   assert_eq!(tweet.lang, "en");
   assert!(tweet.available && tweet.sensitive);
   assert_eq!(tweet.history, [20]);
   let stats = &tweet.stats;
   assert_eq!(
      (
         stats.likes,
         stats.replies,
         stats.retweets,
         stats.quotes,
         stats.bookmarks,
         stats.views
      ),
      (9054, 593, 856, 286, 440, 5_040_702)
   );
   let user = &tweet.user;
   assert_eq!((user.id.as_str(), user.username.as_str()), ("7", "ada"));
   assert_eq!(user.fullname, "Ada");
   assert_eq!(user.bio, "Engines");
   assert!(user.user_pic.ends_with("a_400x400.jpg"));
   assert_eq!((user.followers, user.following), (10, 3));
   assert_eq!(user.verified_type, VerifiedType::Blue);
   assert_eq!(user.pinned_tweet, 55);
   assert_eq!(user.join_date.unwrap().unix_timestamp(), 1_142_974_214);
   // What the app's search does not say is not taken for none.
   assert_eq!([user.tweets, user.likes, user.media], [UNKNOWN_COUNT; 3]);
}

/// The date, the author and the conversation are where a program that reads the
/// web client's posts looks for them, and what the app is not told is left out.
#[test]
fn a_post_is_dated_and_signed_as_the_web_clients_is() {
   let legacy = |mut raw: Value| {
      web_post(&mut raw);
      raw["legacy"].take()
   };
   let own = legacy(post("20", "just setting up my twttr"));
   assert_eq!(own["created_at"], "Fri Dec 18 04:32:15 +0000 2026");
   assert_eq!(own["user_id_str"], "7");
   assert_eq!(own["conversation_id_str"], "20");
   assert_eq!(own["is_quote_status"], false);

   let mut reply = post("21", "@ada hi");
   reply["reply_to_results"] = json!({"rest_id": "20"});
   assert!(legacy(reply).get("conversation_id_str").is_none());
   // One whose post was taken down still names who it answers.
   let mut orphan = post("22", "@ada hi");
   orphan["reply_to_user_results"] = json!({"rest_id": "7"});
   assert!(legacy(orphan).get("conversation_id_str").is_none());

   let mut quote = post("23", "this");
   quote["quoted_tweet_results"] = json!({"rest_id": "20"});
   let quote = legacy(quote);
   assert_eq!(quote["is_quote_status"], true);
   assert_eq!(quote["quoted_status_id_str"], "20");
}

#[test]
fn media_is_read_with_its_sizes_and_streams() {
   let file = |url: &str, info: Value| {
      json!({
         "id_str": "5", "display_url": "pic.x.com/a", "url": url, "indices": [2, 25],
         "expanded_url": "https://x.com/ada/status/1/photo/1",
         "media_results": {"id": "x", "result": {"__typename": "ApiMedia",
            "media_availability_v2": {"status": "Available"}, "media_info": info}}
      })
   };
   let still = |url: &str| json!({"original_img_url": url, "original_img_width": 1080, "original_img_height": 1920});
   let mut raw = post("1", "hi https://t.co/a");
   raw["media_entities"] = json!([
      file(
         "https://t.co/a",
         json!({
            "__typename": "ApiImage", "original_img_url": "https://pbs.twimg.com/media/p.jpg",
            "original_img_width": 800, "original_img_height": 600, "alt_text": "a boat"
         })
      ),
      file(
         "https://t.co/a",
         json!({
            "__typename": "ApiVideo", "duration_millis": 8001,
            "aspect_ratio": {"numerator": 9, "denominator": 16},
            "preview_image": still("https://pbs.twimg.com/v.jpg"),
            "variants": [
               {"content_type": "application/x-mpegURL", "url": "https://video.twimg.com/v.m3u8"},
               {"content_type": "video/mp4", "bit_rate": 950_000,
                  "url": "https://video.twimg.com/vid/avc1/480x852/v.mp4"}
            ]
         })
      ),
      file(
         "https://t.co/a",
         json!({
            "__typename": "ApiGif", "preview_image": still("https://pbs.twimg.com/g.jpg"),
            "variants": [{"content_type": "video/mp4", "bit_rate": 0,
               "url": "https://video.twimg.com/tweet_video/g.mp4"}]
         })
      ),
   ]);
   let tweet = only(raw);
   // The link to a post's own media is not part of what it says.
   assert_eq!(tweet.text, "hi");
   assert_eq!(tweet.photos.len(), 1);
   let photo = &tweet.photos[0];
   assert_eq!(photo.url, "https://pbs.twimg.com/media/p.jpg");
   assert_eq!((photo.width, photo.height), (800, 600));
   assert_eq!(photo.alt_text, "a boat");
   let video = tweet.video.unwrap();
   assert!(video.available);
   assert_eq!(video.duration_ms, 8001);
   assert_eq!(video.thumb, "https://pbs.twimg.com/v.jpg");
   assert_eq!(video.variants.len(), 2);
   assert_eq!(video.variants[0].bitrate, 950_000);
   assert_eq!(video.variants[0].resolution, 852);
   assert_eq!(
      tweet.gifs[0].url,
      "https://video.twimg.com/tweet_video/g.mp4"
   );
   assert_eq!((tweet.gifs[0].width, tweet.gifs[0].height), (1080, 1920));
}

#[test]
fn a_reply_names_who_it_answers_and_not_what_it_does_not_know() {
   let mut raw = post("30", "@bob yes");
   raw["details"]["display_text_range"] = json!([5, 8]);
   raw["mention_entities"] =
      json!([{"id_str": "8", "indices": [0, 4], "name": "Bob", "screen_name": "bob"}]);
   raw["reply_to_results"] = json!({"rest_id": "29"});
   raw["reply_to_user_results"] =
      json!({"result": {"__typename": "User", "rest_id": "8", "core": {"screen_name": "bob"}}});
   let tweet = only(raw);
   assert_eq!(tweet.text, "yes");
   assert_eq!(tweet.reply_id, 29);
   assert_eq!(tweet.reply, ["bob"]);
   // A reply that names itself as its thread is one whose thread is unknown.
   assert_eq!(tweet.thread_id, tweet.id);

   let mut raw = post("31", "and");
   raw["details"]["self_thread_metadata"] = json!({"id_str": "28"});
   let tweet = only(raw);
   assert!(tweet.has_thread);
   assert_eq!(tweet.thread_id, 28);
}

#[test]
fn a_quote_and_a_repost_carry_their_posts() {
   let mut inner = post("40", "quoted");
   inner["quoted_tweet_results"] = json!({"rest_id": "39", "result": {"rest_id": "39"}});
   let mut raw = post("41", "look https://t.co/q");
   raw["quoted_tweet_results"] = json!({"rest_id": "40", "result": {"rest_id": "40"}});
   raw["quotedPostResults"] = json!({"rest_id": "40", "result": inner});
   let quote = only(raw).quote.unwrap();
   assert_eq!((quote.id, quote.text.as_str()), (40, "quoted"));
   assert_eq!(quote.user.username, "ada");
   assert_eq!(quote.quote.unwrap().id, 39);

   // One X will not show is still known by its id.
   let mut raw = post("43", "gone");
   raw["quoted_tweet_results"] = json!({"rest_id": "42"});
   raw["quotedPostResults"] = json!({"rest_id": "42"});
   assert_eq!(only(raw).quote.unwrap().id, 42);

   let mut raw = post("51", "RT @ada: original");
   raw["legacy"]["repostedStatusResults"] =
      json!({"rest_id": "50", "result": post("50", "original")});
   let repost = only(raw).retweet.unwrap();
   assert_eq!((repost.id, repost.text.as_str()), (50, "original"));
}

#[test]
fn what_hangs_off_a_post_is_read() {
   let mut raw = post("60", "cut off… #rust https://t.co/l");
   raw["details"]["hashtag_entities"] = json!([{"indices": [9, 14], "text": "rust"}]);
   raw["url_entities"] = json!([{
      "indices": [15, 29], "url": "https://t.co/l", "display_url": "example.com",
      "expanded_url": "https://example.com/long"
   }]);
   raw["place"] = json!({"full_name": "Accra, Ghana", "name": "Accra"});
   raw["birdwatch_pivot"] = json!({"title": "Readers added context", "subtitle": {
      "text": "See https://t.co/n", "entities": [
         {"from_index": 4, "to_index": 18, "ref": {"url": "https://t.co/n"}}
      ]
   }});
   raw["content_disclosure"] = json!({"advertising_disclosure": {"is_paid_promotion": true}});
   raw["card"] = json!({"rest_id": "https://t.co/l", "legacy": {
      "name": "summary", "url": "https://t.co/l", "binding_values": [
         {"key": "title", "value": {"string_value": "Long", "type": "STRING"}}
      ]
   }});
   let tweet = only(raw.clone());
   assert_eq!(tweet.entities.len(), 2);
   assert_eq!(tweet.location, "Accra, Ghana");
   let note = tweet.note.unwrap();
   assert_eq!(note.links, [(4, 18, "https://t.co/n".to_owned())]);
   assert!(tweet.paid_promotion);
   let card = tweet.card.unwrap();
   assert_eq!(
      (card.title.as_str(), card.url.as_str()),
      ("Long", "https://example.com/long")
   );

   // A card that is an address and nothing else is none.
   raw["card"] = json!({"rest_id": "https://t.co/l"});
   raw["note_tweet"] = json!({"is_expandable": true, "note_tweet_results": {"result": {
      "__typename": "NoteTweet", "text": "all of it",
      "entity_set": {"hashtags": [], "urls": [], "user_mentions": [], "symbols": []}
   }}});
   let tweet = only(raw);
   assert!(tweet.card.is_none());
   assert_eq!(tweet.text, "all of it");

   let mut raw = post("61", "https://x.com/i/article/61");
   raw["article"] = json!({"article_results": {"result": {
      "rest_id": "61", "title": "Notes", "cover_media_results": {"result": {"media_info": {
         "__typename": "ApiImage", "original_img_url": "https://pbs.twimg.com/c.jpg"
      }}}
   }}});
   let card = only(raw).card.unwrap();
   assert_eq!(
      (card.title.as_str(), card.image.as_str()),
      ("Notes", "https://pbs.twimg.com/c.jpg")
   );
}

#[test]
fn a_post_x_holds_back_is_read_for_what_it_is() {
   let mut inner = post("70", "limited");
   inner.as_object_mut().unwrap().remove("__typename");
   let limited = json!({"__typename": "TweetWithVisibilityResults", "tweet": inner,
      "limited_action_results": {"limited_actions": []}});
   assert_eq!(only(limited).text, "limited");

   let tombstone = json!({"__typename": "TweetTombstone", "tombstone": {
      "__typename": "TextTombstone", "text": {"text": "This Post is from a suspended account."}
   }});
   let tweet = only(tombstone);
   assert!(!tweet.available);
   assert_eq!(tweet.tombstone, "This Post is from a suspended account.");
   assert!(!only(json!({"__typename": "TweetUnavailable"})).available);

   // An author X shows nothing of does not lose the post.
   let mut raw = post("71", "still here");
   raw["core"] = json!({"user_results": {"result": {"__typename": "UserUnavailable"}}});
   assert_eq!(only(raw).text, "still here");
}

#[test]
fn pages_go_on_from_their_cursor() {
   let first = page(&[
      cursor("cursor-top-9", "Top", "up"),
      post_entry(post("1", "a")),
      cursor("cursor-bottom-0", "Bottom", "DAADDAAB"),
   ]);
   assert_eq!(first.bottom.as_deref(), Some("DAADDAAB"));

   // Every page after the first replaces the cursors of the one before.
   let next = parser::parse_search_timeline(&read(&json!([
      {"__typename": "TimelineAddEntries", "entries": [post_entry(post("2", "b"))]},
      {"__typename": "TimelineReplaceEntry", "entry_id_to_replace": "cursor-top-9",
         "entry": cursor("cursor-top-9", "Top", "up")},
      {"__typename": "TimelineReplaceEntry", "entry_id_to_replace": "cursor-bottom-0",
         "entry": cursor("cursor-bottom-0", "Bottom", "DAADDAAC")}
   ])));
   assert_eq!(next.content.len(), 1);
   assert_eq!(next.bottom.as_deref(), Some("DAADDAAC"));
}

#[test]
fn modules_are_read_item_by_item() {
   let item = |id: &str, info: Value| {
      json!({"entry_id": format!("search-conversation-7-tweet-{id}"), "item": {
         "content": {"__typename": "TimelineTweet", "tweet_display_type": "Tweet",
            "tweet_results": {"rest_id": id, "result": post(id, "x")}},
         "client_event_info": info
      }})
   };
   let matched = json!({"details": {"timelines_details": {"controller_data": "DAACDAAF"}}});
   let module = |id: &str, items: &[Value]| {
      json!({"entry_id": id, "sort_index": "1", "content": {
         "__typename": "TimelineTimelineModule", "display_type": "VerticalConversation",
         "items": items
      }})
   };
   // Of a conversation on the Top tab, the post that matched is the result.
   let found = page(&[module("search-conversation-7", &[
      item("1", json!({"component": "result"})),
      item("2", matched.clone()),
   ])]);
   let ids: Vec<_> = found
      .content
      .iter()
      .flatten()
      .map(|tweet| tweet.id)
      .collect();
   assert_eq!(ids, [2]);

   // The Media tab is a grid, and its later pages are added to it.
   let grid = [item("3", matched.clone()), item("4", matched.clone())];
   assert_eq!(
      page(&[module("search-grid-0", &grid)])
         .content
         .iter()
         .flatten()
         .count(),
      2
   );
   let more = parser::parse_search_timeline(&read(&json!([
      {"__typename": "TimelineAddToModule", "module_entry_id": "search-grid-0",
         "module_items": [item("5", matched)]}
   ])));
   assert_eq!(more.content[0][0].id, 5);
}

#[test]
fn people_and_lists_are_read() {
   let mut person = author();
   person["result"]["tweet_counts"] = json!({"tweets": 1234});
   person["result"]["location"] = json!({"location": "London"});
   person["result"]["website"] = json!({"url": "https://ada.example"});
   let people = parser::parse_user_search(&read(&json!([{
      "__typename": "TimelineAddEntries", "entries": [
         entry("user-7", json!({"__typename": "TimelineUser", "display_type": "User",
            "user_results": person})),
         cursor("cursor-bottom-0", "Bottom", "next")
      ]
   }])));
   assert_eq!(people.bottom.as_deref(), Some("next"));
   let user = &people.content[0];
   assert_eq!((user.username.as_str(), user.tweets), ("ada", 1234));
   assert_eq!(
      (user.location.as_str(), user.website.as_str()),
      ("London", "https://ada.example")
   );
   assert_eq!([user.likes, user.media], [UNKNOWN_COUNT; 2]);

   let banner = json!({"result": {"media_info": {"__typename": "ApiImage",
      "original_img_url": "https://pbs.twimg.com/b.jpg"}}});
   let lists = parser::parse_list_search(&read(&json!([{
      "__typename": "TimelineAddEntries", "entries": [{
         "entry_id": "list-search-0", "sort_index": "2", "content": {
            "__typename": "TimelineTimelineModule", "items": [{"entry_id": "list-42", "item": {
               "content": {"__typename": "TimelineTwitterList", "list_display_type": "List",
                  "list": {"rest_id": "42", "name": "News", "description": "Headlines",
                     "member_count": 12, "subscriber_count": 3, "facepile_urls": [],
                     "custom_banner_media_results": banner, "owner_results": author()}}
            }}]
         }
      }]
   }])));
   let list = &lists.content[0];
   assert_eq!((list.id.as_str(), list.name.as_str()), ("42", "News"));
   assert_eq!((list.members, list.subscribers), (12, 3));
   assert_eq!(list.username, "ada");
   assert_eq!(list.cover, "https://pbs.twimg.com/b.jpg");

   // Android ListSearch and PeopleSearch honor count and are suspended-only.
   let list_search = app("ListSearch");
   let built = list_search
      .request(r#"{"rawQuery":"doggo","count":100,"querySource":"typed_query"}"#)
      .unwrap();
   assert!(built.url.contains("XuhTl7dWex5MKl7SrEotnQ/SearchTimelineQuery"));
   assert!(built.url.contains("%22timeline_type%22%3A%22Lists%22"));
   assert!(built.url.contains("%22count%22%3A100"));
   assert!(key_for(SendAs::AndroidSearch, endpoints::GRAPH_LIST_SEARCH).is_some());
   assert!(key_for(SendAs::Android, endpoints::GRAPH_LIST_SEARCH).is_some());
   let people_search = app("PeopleSearch");
   let built_p = people_search
      .request(r#"{"rawQuery":"banana","querySource":"typed_query"}"#)
      .unwrap();
   assert!(built_p.url.contains("XuhTl7dWex5MKl7SrEotnQ/SearchTimelineQuery"));
   assert!(built_p.url.contains("%22timeline_type%22%3A%22People%22"));
   assert!(key_for(SendAs::AndroidSearch, endpoints::GRAPH_PEOPLE_SEARCH).is_some());
   assert!(key_for(SendAs::Android, endpoints::GRAPH_PEOPLE_SEARCH).is_some());
   assert!(crate::types::is_suspended_only("ListSearch"));
   assert!(crate::types::is_suspended_only("PeopleSearch"));

   // Android ListMembers maps timeline_response -> members_timeline and honors count.
   let list_members = app("ListMembers");
   let built_m = list_members
      .request(r#"{"listId":"98584248","count":100}"#)
      .unwrap();
   assert!(built_m.url.contains("R0z2txQXzCzKaGNbuLkZ-Q/ListMembersTimelineQuery"));
   assert!(built_m.url.contains("%22rest_id%22%3A%2298584248%22"));
   assert!(built_m.url.contains("%22count%22%3A100"));
   let members_body = json!({
      "data": {
         "list": {
            "rest_id": "98584248",
            "timeline_response": entries(&[
               entry("user-7", json!({"__typename": "TimelineUser", "display_type": "User", "user_results": person})),
               cursor("cursor-bottom-0", "Bottom", "next-m")
            ])
         }
      }
   });
   let parsed_m: crate::api::schema::ListMembersData = data(&web_answer(list_members, &serde_json::to_vec(&members_body).unwrap()).unwrap());
   let mpage = parser::parse_list_members(&parsed_m);
   assert_eq!(mpage.content.len(), 1);
   assert_eq!(mpage.content[0].username, "ada");
   assert_eq!(mpage.bottom.as_deref(), Some("next-m"));
}

/// `answer` as the app's `name` answers it, read as teapot reads the web
/// client's.
fn answered<T: DeserializeOwned>(name: &str, answer: &Value) -> T {
   let body = serde_json::to_vec(&json!({ "data": answer })).unwrap();
   data(&web_answer(app(name), &body).unwrap())
}

fn entries(entries: &[Value]) -> Value {
   json!({"id": "x", "timeline": {"id": "y", "instructions": [
      {"__typename": "TimelineClearCache"},
      {"__typename": "TimelineAddEntries", "entries": entries}
   ]}})
}

#[test]
fn a_profile_is_read_with_what_x_does_not_say_left_unknown() {
   let mut owner = author();
   let it = &mut owner["result"];
   it["tweet_counts"] = json!({"tweets": 1234});
   it["banner"] = json!({"image_url": "https://pbs.twimg.com/profile_banners/7/1"});
   it["location"] = json!({"location": "London"});
   it["highlights_info"] = json!({"can_highlight_tweets": true, "highlighted_tweets": "3"});
   let data = json!({ "user_result": owner });
   for name in ["UserResultByIdQuery", "UserByScreenName"] {
      let user = parser::parse_user(&answered::<UserResultData>(name, &data)).unwrap();
      assert_eq!((user.id.as_str(), user.username.as_str()), ("7", "ada"));
      assert_eq!((user.tweets, user.followers), (1234, 10));
      assert_eq!([user.likes, user.media], [UNKNOWN_COUNT; 2]);
      assert_eq!(user.location, "London");
      assert!(user.has_highlights);
      assert!(
         user.banner.contains("/profile_banners/7/1"),
         "{}",
         user.banner
      );
   }
   // The id is all that is asked of a handle, and is there of an account X
   // has suspended. Of no account there is nothing.
   let id =
      |data: &Value| answered::<ProfileSpotlightsData>("ProfileSpotlightsQuery", data).rest_id();
   assert_eq!(id(&data).as_deref(), Some("7"));
   let suspended = json!({"user_result": {"rest_id": "8", "result": {
      "__typename": "UserUnavailable", "message": "User is suspended",
      "unavailable_reason": "Suspended"
   }}});
   assert_eq!(id(&suspended).as_deref(), Some("8"));
   assert_eq!(id(&json!({})), None);
   let read = parser::parse_user(&answered("UserResultByIdQuery", &suspended));
   let shown = format!("{read:?}");
   assert!(shown.to_lowercase().contains("suspended"), "{shown}");
}

#[test]
fn every_tab_of_a_profile_is_read() {
   let page = entries(&[
      post_entry(post("5", "newest")),
      post_entry(post("4", "older")),
      cursor("cursor-top-9", "Top", "up"),
      cursor("cursor-bottom-0", "Bottom", "DAADDAAB"),
   ]);
   let data = json!({"user_result": {"rest_id": "7", "result": {
      "__typename": "User", "rest_id": "7", "timeline_response": page
   }}});
   let tabs = QUERIES
      .iter()
      .filter(|query| query.path.contains("/UserProfile"))
      .map(|query| operation_name(query.key));
   let mut read = 0;
   for name in tabs {
      let timeline = parser::parse_timeline(&answered::<UserTimelineData>(name, &data)).unwrap();
      let posts: Vec<_> = timeline
         .content
         .iter()
         .flatten()
         .map(|post| (post.id, post.text.as_str(), post.stats.likes))
         .collect();
      assert_eq!(posts, [(5, "newest", 9054), (4, "older", 9054)], "{name}");
      assert_eq!(timeline.bottom.as_deref(), Some("DAADDAAB"), "{name}");
      read += 1;
   }
   assert_eq!(read, 8);
}

/// The page of a post, as the app is given it. X does not tell the app which
/// post began the conversation: it is the first one listed where that answers
/// no other.
#[test]
fn a_post_page_is_read_with_its_replies() {
   let reply = |id: &str, to: &str| {
      let mut raw = post(id, "a reply");
      raw["reply_to_results"] = json!({"rest_id": to});
      raw
   };
   let thread = |id: &str| {
      json!({"entry_id": format!("conversationthread-{id}"), "sort_index": "1", "content": {
         "__typename": "TimelineTimelineModule", "display_type": "VerticalConversation",
         "items": [{"entry_id": format!("conversationthread-{id}-tweet-{id}"), "item": {
            "content": {"__typename": "TimelineTweet", "tweet_display_type": "Tweet",
               "tweet_results": {"rest_id": id, "result": reply(id, "20")}}
         }}]
      }})
   };
   let page = |first: Value| {
      let instructions = entries(&[
         first,
         thread("31"),
         thread("30"),
         cursor("cursor-bottom-0", "Bottom", "DAAD"),
      ])["timeline"]["instructions"]
         .take();
      let data = json!({"timelineResponse": {"id": "x", "instructions": instructions}});
      let data = answered::<ConversationData>("TweetDetail", &data);
      parser::parse_conversation(&data, "20", true).unwrap()
   };
   let read = page(post_entry(post("20", "just setting up my twttr")));
   assert_eq!(
      (read.tweet.id, read.tweet.text.as_str()),
      (20, "just setting up my twttr")
   );
   assert_eq!(read.tweet.thread_id, 20);
   let replies: Vec<_> = read
      .replies
      .content
      .iter()
      .flat_map(|chain| &chain.content)
      .map(|reply| (reply.id, reply.reply_id, reply.thread_id))
      .collect();
   assert_eq!(replies, [(31, 20, 20), (30, 20, 20)]);
   assert_eq!(read.replies.bottom.as_deref(), Some("DAAD"));

   // The first post listed answers one X did not list: what began it is not
   // known, and is not said to be.
   let read = page(post_entry(reply("20", "11")));
   assert_eq!((read.tweet.reply_id, read.tweet.thread_id), (11, 20));
   let replies: Vec<_> = read
      .replies
      .content
      .iter()
      .flat_map(|chain| &chain.content)
      .map(|reply| reply.thread_id == reply.id)
      .collect();
   assert_eq!(replies, [true, true]);
}

#[test]
fn posts_by_id_reposters_and_edits_are_read() {
   let found = json!({"tweet_results_by_rest_ids": [
      {"rest_id": "20", "result": post("20", "first")}, {"rest_id": "21"}
   ]});
   let read = answered::<TweetResultsByRestIdsData>("TweetResultsByRestIds", &found);
   let posts: Vec<_> = read
      .tweet_result
      .iter()
      .filter_map(|nested| nested.result.as_deref())
      .map(|raw| parser::parse_tweet_object(raw).unwrap())
      .collect();
   assert_eq!(posts.len(), 1);
   assert_eq!((posts[0].id, posts[0].text.as_str()), (20, "first"));

   let people = json!({ "timeline_response": entries(&[
      entry("user-7", json!({"__typename": "TimelineUser", "display_type": "User",
         "user_results": author()})),
      cursor("cursor-bottom-0", "Bottom", "next"),
   ]) });
   let read = parser::parse_retweeters(&answered("Retweeters", &people));
   assert_eq!(read.content[0].username, "ada");
   assert_eq!(read.bottom.as_deref(), Some("next"));

   let module = |id: &str, raw: Value| {
      json!({"entry_id": id, "sort_index": "1", "content": {
         "__typename": "TimelineTimelineModule", "display_type": "Vertical",
         "items": [{"entry_id": format!("{id}-1"), "item": {
            "content": {"__typename": "TimelineTweet", "tweet_display_type": "Tweet",
               "tweet_results": {"result": raw}}
         }}]
      }})
   };
   let edits = json!({"tweet_result": {"rest_id": "21", "result": {
      "__typename": "Tweet", "rest_id": "21",
      "edit_history_timeline": entries(&[
         module("latestTweet", post("21", "after")),
         module("staleTweets", post("20", "before")),
      ])
   }}});
   let read = parser::edit_history::parse_edit_history(&answered("TweetEditHistory", &edits));
   let read = read.unwrap();
   assert_eq!((read.latest.id, read.latest.text.as_str()), (21, "after"));
   assert_eq!(read.history.len(), 1);
   assert_eq!(read.history[0].text, "before");
}

/// A topic's timeline is asked for by the app's own key, whichever client the
/// rest goes out as, and is not marked as polling.
#[test]
fn a_section_is_the_apps_home_timeline_with_a_tag() {
   let query = super::query(HOME_KEY).unwrap();
   assert_eq!(query.path, "PlIRo2Nl0HWgoadQEW0hTQ/HomeTimeline");
   let built = query.request(&endpoints::section_vars("7", None)).unwrap();
   assert!(query.post && !built.polling && !built.body.is_empty());

   let post = |id: &str| {
      json!({
         "entry_id": format!("tweet-{id}"), "sort_index": id,
         "content": {"__typename": "TimelineTimelineItem", "content": {
            "__typename": "TimelineTweet", "tweet_display_type": "Tweet",
            "tweet_results": {"rest_id": id, "result": {
               "__typename": "Tweet", "rest_id": id,
               "details": {"full_text": "Kickoff", "created_at_ms": 1_798_106_344_000_i64},
               "core": {"user_results": {"rest_id": "9", "result": {
                  "__typename": "User", "rest_id": "9",
                  "core": {"name": "Ada", "screen_name": "ada", "created_at_ms": 1_449_219_722_738_i64}
               }}}
            }}
         }}
      })
   };
   let answer = json!({"data": {"timeline_response": {"id": "x", "timeline": {
      "id": "sports_custom_timeline",
      "instructions": [
         {"__typename": "TimelineShowAlert", "alertType": "NewTweets"},
         {"__typename": "TimelineAddEntries", "entries": [
            post("2136002606157955165"),
            {"entry_id": "cursor-bottom-1", "sort_index": "1", "content": {
               "__typename": "TimelineTimelineCursor", "cursor_type": "Bottom", "value": "DAAB"
            }}
         ]}
      ]
   }}}});
   let read = web_answer(query, answer.to_string().as_bytes()).unwrap();
   let page = parser::timeline_posts(&read);
   assert_eq!(page.bottom.as_deref(), Some("DAAB"));
   assert_eq!(page.tweets.len(), 1);
   assert_eq!(page.tweets[0].id, 2_136_002_606_157_955_165);
   assert_eq!(page.tweets[0].user.username, "ada");
}

/// The app's trends and stories link into the app. They read as the web's do.
#[test]
fn an_explore_tab_reads_the_same_from_the_app() {
   use crate::types::ExploreItem;

   let row = |entry: &str, content: Value| json!({"entry_id": entry, "item": {"content": content}});
   let answer = json!({"data": {"timeline": {"id": "x", "timeline": {"id": "y", "instructions": [
      {"__typename": "TimelineClearCache"},
      {"__typename": "TimelineAddEntries", "entries": [{
         "entry_id": "stories-1", "sort_index": "1",
         "content": {
            "__typename": "TimelineTimelineModule", "display_type": "Vertical",
            "header": {"text": "Trending today"},
            "items": [
               row("stories-1-trend-2136027988185551168", json!({
                  "__typename": "TimelineTrend", "is_ai_trend": true, "name": "A headline",
                  "social_context": {"text": "News · 2K posts"},
                  "thumbnail_image": {"original_img_url": "https://pbs.twimg.com/media/a.jpg"},
                  "trend_metadata": {},
                  "url": {"url": "twitter://trending/2136027988185551168", "url_type": "DeepLink"}
               })),
               row("trends-1-trend-Clint Eastwood", json!({
                  "__typename": "TimelineTrend", "name": "Clint", "rank": "2",
                  "trend_metadata": {"domain_context": "Trending", "meta_description": "744K posts"},
                  "url": {"url": "twitter://search/?query=%22Clint+Eastwood%22&src=trend_click"}
               }))
            ]
         }
      }]}
   ]}}}});
   let read = web_answer(app("GenericTimelineById"), answer.to_string().as_bytes()).unwrap();
   let feed = parser::parse_explore(&read);
   let [ExploreItem::Header(title), ExploreItem::Trend(story), ExploreItem::Trend(trend)] =
      &feed.items[..]
   else {
      panic!("{:?}", feed.items);
   };
   assert_eq!(title, "Trending today");
   assert_eq!(story.story_id, "2136027988185551168");
   assert_eq!((story.category.as_str(), story.detail.as_str()), ("News", "2K posts"));
   assert_eq!(story.image, "https://pbs.twimg.com/media/a.jpg");
   assert_eq!((trend.query.as_str(), trend.story_id.as_str()), ("\"Clint Eastwood\"", ""));
}

#[test]
fn a_body_that_is_no_answer_is_left_alone() {
   for body in ["Rate limit exceeded.\n", "", "[]", "<html>"] {
      for query in QUERIES {
         assert!(web_answer(query, body.as_bytes()).is_none(), "{body:?}");
      }
   }
   // An error with no data, and data in a shape not known, stay readable.
   let refused = br#"{"errors":[{"code":88,"message":"Rate limit exceeded","path":null}]}"#;
   for query in QUERIES {
      let kept = web_answer(query, refused).unwrap();
      assert_eq!(kept["errors"][0]["code"], 88, "{}", query.path);
   }
   for odd in [
      "null",
      "[]",
      "{}",
      r#"{"search":null}"#,
      r#"{"search":{"timeline_response":7}}"#,
      r#"{"user_result":null}"#,
      r#"{"user_result":{"result":{"timeline_response":{"timeline":[]}}}}"#,
      r#"{"timelineResponse":{"instructions":{"entries":7}}}"#,
      r#"{"tweet_results_by_rest_ids":[null,7,{"result":[]}]}"#,
      r#"{"timeline_response":{"timeline":null}}"#,
      r#"{"tweet_result":{"result":7}}"#,
   ] {
      let body = format!(r#"{{"data":{odd}}}"#);
      for query in QUERIES {
         assert!(
            web_answer(query, body.as_bytes()).is_some(),
            "{odd} for {}",
            query.path
         );
      }
   }
}
