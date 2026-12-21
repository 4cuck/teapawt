use serde_json::Value;

use super::tweet::parse_tweet_object;
use crate::{
   api::schema::{
      Entry,
      Instruction,
      InstructionType,
      Item,
      ListTimelineData,
      SearchTimelineData,
      UserTimelineData,
   },
   error::Result,
   types::{
      Query,
      Timeline,
      Tweets,
      valid_timeline_cursor,
   },
};

/// Parse a user timeline (tweets, media, tweets-and-replies).
pub fn parse_timeline(data: &UserTimelineData) -> Result<Timeline> {
   let Some(instructions) = data
      .user
      .as_ref()
      .or(data.user_result.as_ref())
      .and_then(|nested| nested.result.as_ref())
      .map(super::super::schema::TimelineResultData::instructions)
      .filter(|instr| !instr.is_empty())
   else {
      return Ok(Timeline::default());
   };

   parse_timeline_instructions(instructions)
}

/// The last page of Highlights can contain just the two cursors, with the
/// same bottom cursor we sent. Do not give infinite scroll that page again.
pub fn parse_profile_feed(data: &UserTimelineData, cursor: Option<&str>) -> Result<Timeline> {
   let mut page = parse_timeline(data)?;
   // The pin rides along on later pages, and a bottom cursor sometimes points
   // back at the first page. The first page is the one that shows both.
   if let Some(cursor) = cursor {
      page.confine_to_cursor(cursor);
   }
   page.bottom = page.bottom.filter(|next| Some(next.as_str()) != cursor);
   Ok(page)
}

/// A continuation can replace the cursor in the initial entries, or end
/// the timeline even when those entries still include a bottom cursor.
fn bottom_cursor(instructions: &[Instruction]) -> Option<String> {
   let mut bottom = None;
   for instruction in instructions {
      let entry = match instruction.instruction_type.unwrap_or_default() {
         InstructionType::TimelineAddEntries => instruction
            .entries
            .as_deref()
            .unwrap_or_default()
            .iter()
            .rev()
            .find(|entry| entry.entry_id_str().starts_with("cursor-bottom")),
         InstructionType::TimelineReplaceEntry => instruction.entry.as_ref().filter(|entry| {
            instruction
               .entry_id_to_replace
               .as_deref()
               .unwrap_or_else(|| entry.entry_id_str())
               .starts_with("cursor-bottom")
         }),
         InstructionType::TimelineTerminateTimeline
            if matches!(
               instruction.direction.as_deref(),
               Some("Bottom" | "TopAndBottom")
            ) =>
         {
            return None;
         },
         _ => None,
      };
      if let Some(entry) = entry {
         bottom = entry.cursor_value();
      }
   }
   bottom
      .filter(|value| valid_timeline_cursor(value))
      .map(str::to_owned)
}

/// `parse_timeline` intentionally returns empty on missing instructions and
/// skips unknown entries. Neither case is evidence of an empty Reposts tab.
/// Inspect the envelope only on a seemingly empty, small first page.
pub fn confirmed_empty_reposts(bytes: &[u8], owner: &str) -> bool {
   if bytes.len() > 64 * 1024 || !owner.parse::<i64>().is_ok_and(|id| id > 0) {
      return false;
   }
   let Ok(envelope) = serde_json::from_slice::<Value>(bytes) else {
      return false;
   };
   if envelope
      .get("errors")
      .is_some_and(|errors| !errors.as_array().is_some_and(Vec::is_empty))
   {
      return false;
   }
   let data = &envelope["data"];
   let user = match (data.get("user"), data.get("user_result")) {
      (Some(nested), None) | (None, Some(nested)) => &nested["result"],
      _ => return false,
   };
   if user["__typename"] != "User"
      || user["rest_id"] != owner
      || user
         .get("suspended")
         .is_some_and(|flag| flag.as_bool() != Some(false))
      || user.get("unavailable_message").is_some()
      || user.get("reason").is_some()
   {
      return false;
   }
   // The normal user parser defaults missing protection flags to false.
   // For admission we need at least one explicit false and no contradiction.
   let mut protection = [user, &user["legacy"], &user["privacy"]]
      .into_iter()
      .filter_map(|record| record.get("protected"))
      .peekable();
   if protection.peek().is_none() || protection.any(|flag| flag.as_bool() != Some(false)) {
      return false;
   }
   let mut payloads = ["timeline_v2", "timeline", "timeline_response"]
      .into_iter()
      .filter_map(|name| user.get(name));
   let (Some(payload), None) = (payloads.next(), payloads.next()) else {
      return false;
   };
   let Some(instructions) = payload["timeline"]["instructions"].as_array() else {
      return false;
   };

   // A cursor (even a bottom cursor with value "0") is not by itself a
   // completion signal. Admit only [clear?, add([]), terminate(bottom)].
   let (add, end) = match instructions[..] {
      [ref add, ref end] => (add, end),
      [ref clear, ref add, ref end] if instruction_is(clear, "TimelineClearCache", None) => {
         (add, end)
      },
      _ => return false,
   };
   instruction_is(add, "TimelineAddEntries", Some("entries"))
      && add["entries"].as_array().is_some_and(Vec::is_empty)
      && instruction_is(end, "TimelineTerminateTimeline", Some("direction"))
      && matches!(end["direction"].as_str(), Some("Bottom" | "TopAndBottom"))
}

/// Reject extra payloads (pins, modules, etc.) and conflicting type tags.
fn instruction_is(item: &Value, name: &str, payload: Option<&str>) -> bool {
   let Some(fields) = item.as_object() else {
      return false;
   };
   (fields.contains_key("type") || fields.contains_key("__typename"))
      && fields.iter().all(|(key, value)| {
         match key.as_str() {
            "type" | "__typename" => value == name,
            field => Some(field) == payload,
         }
      })
}

/// Parse a list timeline.
pub fn parse_list_timeline(data: &ListTimelineData) -> Result<Timeline> {
   let instructions = data.instructions();
   if instructions.is_empty() {
      return Ok(Timeline::default());
   }
   parse_timeline_instructions(instructions)
}

pub(crate) fn parse_timeline_instructions(raw_instructions: &[Instruction]) -> Result<Timeline> {
   let mut tweets: Vec<Tweets> = Vec::new();
   let mut top_cursor = None;

   for instruction in raw_instructions {
      // Handle moduleItems (grid modules used in media timelines).
      // One tweet per group so render_thread does not sort the whole grid by ID.
      if let Some(ref module_items) = instruction.module_items {
         for item in module_items {
            if let Some(tweet_result) = item.tweet_result()
               && let Ok(tweet) = parse_tweet_object(tweet_result)
            {
               tweets.push(vec![tweet]);
            }
         }
         continue;
      }

      match instruction.instruction_type.unwrap_or_default() {
         InstructionType::TimelineAddEntries => {
            for entry in instruction.entries.as_deref().unwrap_or_default() {
               let entry_id = entry.entry_id_str();

               tracing::trace!("timeline entry: {entry_id}");
               if entry_id.contains("promoted") {
                  continue;
               }
               // A media tab is one grid module holding its posts: a profile's
               // is `profile-grid-0`, a community's `communities-grid-0`.
               if entry_id.starts_with("profile-grid-") || entry_id.starts_with("communities-grid-")
               {
                  for item in entry.items() {
                     if let Some(tweet_result) = item.tweet_result()
                        && let Ok(tweet) = parse_tweet_object(tweet_result)
                     {
                        tweets.push(vec![tweet]);
                     }
                  }
               } else if entry_id.starts_with("tweet-")
                  || entry_id.contains("-conversation-")
                  || entry.tweet_result().is_some()
               {
                  let entry_tweets = parse_timeline_entry(entry);
                  if !entry_tweets.is_empty() {
                     tweets.push(entry_tweets);
                  }
               } else if entry_id.starts_with("cursor-top-") {
                  top_cursor = entry.cursor_value().map(str::to_owned);
               }
            }
         },
         InstructionType::TimelinePinEntry => {
            if let Some(mut tweet) = instruction
               .entry
               .as_ref()
               .and_then(|entry| entry.tweet_result())
               .map(parse_tweet_object)
               .transpose()?
            {
               tweet.pinned = true;
               tweets.insert(0, vec![tweet]);
            }
         },
         _ => {},
      }
   }

   Ok(Timeline {
      content:   tweets,
      top:       top_cursor,
      bottom:    bottom_cursor(raw_instructions),
      beginning: false,
      query:     Query::default(),
   })
}

/// Parse tweets from a timeline entry.
fn parse_timeline_entry(entry: &Entry) -> Tweets {
   let mut tweets = Vec::new();

   // Single tweet entry
   if let Some(tweet_result) = entry.tweet_result() {
      if let Ok(tweet) = parse_tweet_object(tweet_result) {
         tweets.push(tweet);
      }
      return tweets;
   }

   // Conversation module (thread)
   for item in entry.items() {
      if let Some(tweet_result) = item.tweet_result()
         && let Ok(tweet) = parse_tweet_object(tweet_result)
      {
         tweets.push(tweet);
      }
   }

   tweets
}

/// Parse the global community post search timeline (the maintenance fallback).
///
/// The envelope key is not from a capture, so the first `instructions` array
/// in the response is used wherever X nests it, then read as an ordinary
/// search/timeline page.
pub fn parse_global_communities_search(data: &Value) -> Timeline {
   find_instructions(data)
      .and_then(|value| serde_json::from_value::<Vec<Instruction>>(value.clone()).ok())
      .and_then(|instructions| parse_timeline_instructions(&instructions).ok())
      .unwrap_or_default()
}

/// The first array under an `"instructions"` key, at any depth.
fn find_instructions(value: &Value) -> Option<&Value> {
   match value {
      Value::Object(map) => map
         .get("instructions")
         .filter(|found| found.is_array())
         .or_else(|| map.values().find_map(find_instructions)),
      Value::Array(items) => items.iter().find_map(find_instructions),
      _ => None,
   }
}

/// The posts in a search conversation that matched the search.
///
/// The Top tab lists a matching reply under the posts it answers. Those are
/// context: they can miss the words that were searched for, or break a filter
/// such as `min_replies:` or `since_id:`. If X marks no post in the
/// conversation as a match, all of them are kept so that none is lost.
fn search_matches(entry: &Entry) -> Tweets {
   let items = entry.items();
   let marked = items.iter().any(Item::is_search_match);
   items
      .iter()
      .filter(|item| !marked || item.is_search_match())
      .filter_map(Item::tweet_result)
      .filter_map(|result| parse_tweet_object(result).ok())
      .collect()
}

/// Parse search results.
pub fn parse_search_timeline(data: &SearchTimelineData) -> Timeline {
   let raw_instructions = data.instructions();

   let mut tweets: Vec<Tweets> = Vec::new();

   for instruction in raw_instructions {
      if let Some(ref module_items) = instruction.module_items {
         let mut module_tweets = Vec::new();
         for item in module_items {
            if let Some(tweet_result) = item.tweet_result()
               && let Ok(tweet) = parse_tweet_object(tweet_result)
            {
               module_tweets.push(tweet);
            }
         }
         for tweet in module_tweets {
            tweets.push(vec![tweet]);
         }
      }

      if instruction.instruction_type == Some(InstructionType::TimelineAddEntries) {
         for entry in instruction.entries.as_deref().unwrap_or_default() {
            let entry_id = entry.entry_id_str();
            if entry_id.contains("promoted") {
               continue;
            }
            let entry_tweets = if entry_id.starts_with("search-conversation-") {
               search_matches(entry)
            } else if entry_id.starts_with("tweet-") || entry_id.starts_with("search-grid-") {
               parse_timeline_entry(entry)
            } else {
               continue;
            };
            if !entry_tweets.is_empty() {
               tweets.push(entry_tweets);
            }
         }
      }
   }

   Timeline {
      content:   tweets,
      top:       None,
      bottom:    bottom_cursor(raw_instructions),
      beginning: false,
      query:     Query::default(),
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::api::schema::ProfileSpotlightsData;

   #[test]
   fn a_reply_on_top_is_kept_without_the_posts_it_answers() {
      use serde_json::json;

      let post = |id: i64| {
         json!({"tweet_results": {"result": {
            "__typename": "Tweet", "rest_id": id.to_string(), "legacy": {"full_text": "Post"}
         }}})
      };
      let details = json!({
         "component": "result", "element": "tweet",
         "details": {"timelinesDetails": {"controllerData": "DAACDAAF"}}
      });
      let plain = |id: i64| {
         json!({"entryId": format!("tweet-{id}"), "content": {
            "itemContent": post(id), "clientEventInfo": details
         }})
      };
      let conversation = |posts: &[(i64, &Value)]| {
         let items: Vec<_> = posts
            .iter()
            .map(|&(id, info)| {
               json!({"entryId": format!("search-conversation-7-tweet-{id}"), "item": {
                  "itemContent": post(id), "clientEventInfo": info
               }})
            })
            .collect();
         json!({"entryId": "search-conversation-7", "content": {"items": items}})
      };
      let read = |posts: &[(i64, &Value)]| {
         let data = serde_json::from_value(json!({"search_by_raw_query": {"search_timeline": {
            "timeline": {"instructions": [{"type": "TimelineAddEntries", "entries": [
               plain(1),
               conversation(posts),
               plain(9),
               {"entryId": "cursor-bottom-0", "content": {"value": "next"}}
            ]}]}
         }}}))
         .unwrap();
         let page = parse_search_timeline(&data);
         assert_eq!(page.bottom.as_deref(), Some("next"));
         let ids = |group: &Tweets| group.iter().map(|tweet| tweet.id).collect::<Vec<_>>();
         page.content.iter().map(ids).collect::<Vec<_>>()
      };
      let context = json!({"component": "result", "element": "tweet"});

      // The reply matched. The two posts above it are there to be read with it.
      let reply = read(&[(4, &context), (5, &context), (6, &details)]);
      assert_eq!(reply, [vec![1], vec![6], vec![9]]);
      // A post and a reply to it that both matched are both results.
      let both = read(&[(5, &details), (6, &details)]);
      assert_eq!(both, [vec![1], vec![5, 6], vec![9]]);
      // Without a mark X is known to send, nothing is lost and nothing fails.
      for unknown in [json!(null), json!("tweet"), json!({"details": ["new"]})] {
         let kept = read(&[(5, &unknown), (6, &unknown)]);
         assert_eq!(kept, [vec![1], vec![5, 6], vec![9]], "{unknown}");
      }
   }

   #[test]
   fn global_community_search_is_read_wherever_x_nests_the_timeline() {
      use serde_json::json;

      // The envelope key is unknown, so the parser must find the instructions
      // at any depth and read tweets and the bottom cursor from them.
      let data = json!({
         "global_communities_post_search": { "search_timeline": { "timeline": {
            "instructions": [{
               "type": "TimelineAddEntries",
               "entries": [
                  {"entryId": "tweet-5", "content": {"itemContent": {"tweet_results": {"result": {
                     "__typename": "Tweet", "rest_id": "5", "legacy": {"full_text": "community hit"}
                  }}}}},
                  {"entryId": "cursor-bottom-0", "content": {"value": "MORE"}}
               ]
            }]
         }}}
      });
      let page = parse_global_communities_search(&data);
      assert_eq!(page.content.len(), 1);
      assert_eq!(page.content[0][0].id, 5);
      assert_eq!(page.content[0][0].text, "community hit");
      assert_eq!(page.bottom.as_deref(), Some("MORE"));

      // A response with no timeline is an empty page, not an error.
      assert!(parse_global_communities_search(&json!({"data": {}})).content.is_empty());
   }

   #[test]
   fn profile_continuations_use_the_replacement_unless_the_bottom_was_terminated() {
      use serde_json::json;

      let page = |next: &str, direction: &str| {
         let data = serde_json::from_value(json!({"user_result":{"result":{"timeline_response":{
            "timeline":{"instructions":[
               {"__typename":"TimelineTerminateTimeline","direction":direction},
               {"__typename":"TimelineAddEntries","entries":[
                  {"entryId":"cursor-bottom-0","content":{"value":"first"}}
               ]},
               {"__typename":"TimelineReplaceEntry","entryIdToReplace":"cursor-bottom-0",
                "entry":{"entryId":"cursor-bottom-1","content":{"value":next}}},
               {"__typename":"TimelineReplaceEntry","entry_id_to_replace":"cursor-top-0",
                "entry":{"entryId":"cursor-top-1","content":{"value":"newer"}}}
            ]}
         }}}})).unwrap();
         parse_timeline(&data).unwrap().bottom
      };
      assert_eq!(page("A+/=", "Top").as_deref(), Some("A+/="));
      assert!(page("A+/=", "Bottom").is_none());
      assert!(page("A+/=", "TopAndBottom").is_none());
      assert!(page("0", "Top").is_none());
      assert!(page("", "Top").is_none());
   }

   #[test]
   fn highlights_keep_the_curated_order_and_stop_at_the_repeated_cursor() {
      use serde_json::json;

      let tweet = |id: &str| {
         json!({
            "entryId": format!("tweet-{id}"),
            "content": {"itemContent":{"tweet_results":{"result":{
               "__typename":"Tweet", "rest_id":id, "legacy":{"full_text":"Highlight"}
            }}}}
         })
      };
      let bottom = json!({"entryId":"cursor-bottom-1","content":{"value":"next"}});
      let page = |entries: Value| {
         serde_json::from_value(
            json!({"user":{"result":{"timeline":{"timeline":{"instructions":[
               {"type":"TimelineAddEntries","entries":entries}
            ]}}}}}),
         )
         .unwrap()
      };
      let first = page(json!([tweet("2"), tweet("3"), tweet("1"), bottom]));
      let highlights = parse_profile_feed(&first, None).unwrap();
      let ids: Vec<_> = highlights
         .content
         .iter()
         .flatten()
         .map(|tweet| tweet.id)
         .collect();
      assert_eq!(ids, [2, 3, 1]);
      assert_eq!(highlights.bottom.as_deref(), Some("next"));

      let last = parse_profile_feed(&page(json!([bottom])), Some("next")).unwrap();
      assert!(last.content.is_empty());
      assert!(last.bottom.is_none());

      let pin = json!({
         "type": "TimelinePinEntry",
         "entry": {"entryId": "tweet-9", "content": {"itemContent": {"tweet_results": {"result": {
            "__typename": "Tweet", "rest_id": "9", "legacy": {"full_text": "Pinned"}
         }}}}}
      });
      let continued = serde_json::from_value(json!({"user":{"result":{"timeline":{"timeline":{
         "instructions": [pin, {"type":"TimelineAddEntries","entries":[tweet("4"), bottom]}]
      }}}}})).unwrap();
      let later = parse_profile_feed(&continued, Some("here")).unwrap();
      let ids: Vec<_> = later.content.iter().flatten().map(|tweet| tweet.id).collect();
      assert_eq!(ids, [4]);
      assert_eq!(later.bottom.as_deref(), Some("next"));
      let first_with_pin = parse_profile_feed(&continued, None).unwrap();
      assert!(first_with_pin.content.iter().flatten().any(|tweet| tweet.pinned && tweet.id == 9));
   }

   #[test]
   fn livestreams_link_the_entire_broadcast_card_to_the_local_player() {
      use serde_json::json;

      use crate::{
         config::Config,
         views::timeline::render_timeline,
      };

      for (kind, key, value) in [
         (
            "broadcast",
            "broadcast_url",
            "https://x.com/i/broadcasts/1AbCd?share=1",
         ),
         ("periscope_broadcast", "broadcast_id", "1AbCd"),
      ] {
         let tweet = json!({
            "__typename":"Tweet", "rest_id":"123",
            "legacy":{"full_text":"On air"},
            "card":{"legacy":{"name":kind,"binding_values":[
               {"key":key,"value":{"string_value":value}},
               {"key":"broadcast_title","value":{"string_value":"Live show"}},
               {"key":"broadcast_thumbnail_large","value":{"image_value":{"url":"https://pbs.twimg.com/show.jpg"}}}
            ]}}
         });
         let entry = json!({"entryId":"profile-grid-0","content":{"items":[
            {"item":{"itemContent":{"tweet_results":{"result":tweet}}}}
         ]}});
         let data = serde_json::from_value(json!({"user":{"result":{"timeline":{"timeline":{
            "instructions":[{"type":"TimelineAddEntries","entries":[entry]}]
         }}}}}))
         .unwrap();
         let page = parse_profile_feed(&data, None).unwrap();
         let card = page.content[0][0].card.as_ref().unwrap();
         assert!(card.video.is_none());
         let html = render_timeline(&page.content, &Config::for_tests(), None, None).into_string();
         let (_, preview) = html
            .split_once(r#"<a class="card-container" href="/i/broadcasts/1AbCd">"#)
            .unwrap();
         let (preview, _) = preview.split_once("</a>").unwrap();
         assert!(preview.contains("card-overlay"));
         assert!(preview.contains("<img"));
         assert!(preview.contains("Live show"));
         assert!(!preview.contains("<video"));
      }
   }

   #[test]
   fn empty_livestreams_are_a_valid_page() {
      let data = serde_json::from_str(
         r#"{
         "user":{"result":{"__typename":"User","timeline":{"timeline":{"instructions":[
            {"type":"TimelineClearCache"},
            {"type":"TimelineTerminateTimeline","direction":"Top"},
            {"type":"TimelineAddEntries","entries":[]}
         ]}}}}
      }"#,
      )
      .unwrap();
      let page = parse_profile_feed(&data, None).unwrap();
      assert!(page.content.is_empty());
      assert!(page.bottom.is_none());
   }

   #[test]
   fn only_an_explicit_error_free_empty_end_for_the_requested_user_is_cacheable() {
      let raw = serde_json::json!({"data":{"user":{"result":{
         "__typename":"User","rest_id":"42","privacy":{"protected":false},
         "timeline_v2":{"timeline":{"instructions":[
            {"type":"TimelineClearCache"},
            {"type":"TimelineAddEntries","entries":[]},
            {"type":"TimelineTerminateTimeline","direction":"Bottom"}
         ]}}
      }}}});
      let confirmed =
         |value: &Value| confirmed_empty_reposts(&serde_json::to_vec(value).unwrap(), "42");
      // Both envelopes decode to identical empty timelines. Only one
      // explicitly establishes that there are no entries.
      let mut missing = raw.clone();
      missing["data"]["user"]["result"]["timeline_v2"]["timeline"] = serde_json::json!({});
      for envelope in [&raw, &missing] {
         let data = serde_json::from_value(envelope["data"].clone()).unwrap();
         assert!(parse_timeline(&data).unwrap().content.is_empty());
      }
      assert!(confirmed(&raw));
      assert!(!confirmed(&missing));
      assert!(!confirmed_empty_reposts(
         &serde_json::to_vec(&raw).unwrap(),
         "43"
      ));
      assert!(!confirmed(&serde_json::json!({"data": {}})));
      let mut bad = raw.clone();
      bad["errors"] = serde_json::json!([{"message":"upstream error"}]);
      assert!(!confirmed(&bad));
      for (field, value) in [
         ("privacy", Value::Null),
         ("privacy", serde_json::json!({"protected":"false"})),
         ("legacy", serde_json::json!({"protected":true})),
         ("protected", Value::Bool(true)),
         ("suspended", Value::Bool(true)),
         ("unavailable_message", serde_json::json!({})),
         ("__typename", serde_json::json!("UserUnavailable")),
      ] {
         let mut page = raw.clone();
         page["data"]["user"]["result"][field] = value;
         assert!(!confirmed(&page), "{field}");
      }
   }

   #[test]
   fn an_empty_reposts_page_needs_exact_order_and_no_entries_or_placeholders() {
      use serde_json::json;

      let confirmed = |instructions: Value| {
         let raw = json!({"data":{"user_result":{"result":{
            "__typename":"User","rest_id":"42","legacy":{"protected":false},
            "timeline_response":{"timeline":{"instructions":instructions}}
         }}}});
         let bytes = serde_json::to_vec(&raw).unwrap();
         confirmed_empty_reposts(&bytes, "42")
      };
      let add = json!({"__typename":"TimelineAddEntries","entries":[]});
      let end = json!({"__typename":"TimelineTerminateTimeline","direction":"TopAndBottom"});
      assert!(confirmed(json!([add, end])));
      for instructions in [
         Value::Null,
         json!([]),
         json!([add]),
         json!([end, add]),
         json!([add, add, end]),
         json!([{"type":"TimelineAddEntries"},end]),
         json!([add,{"type":"TimelineTerminateTimeline","direction":"Top"}]),
         json!([add,{"type":"TimelinePinEntry"},end]),
         json!([add,{"type":"Unknown"},end]),
         json!([{"type":"TimelineAddEntries","entries":[],"moduleItems":[]},end]),
         json!([{"type":"TimelineAddEntries","__typename":"Unknown","entries":[]},end]),
      ] {
         assert!(!confirmed(instructions));
      }
      for entry in [
         json!({"content":{"cursorType":"Bottom","value":"0"}}),
         json!({"content":{"cursorType":"Bottom","value":"next"}}),
         json!({"entryId":"tweet-1"}),
         json!({"entryId":"tombstone-1"}),
      ] {
         let cursors = json!({"type":"TimelineAddEntries","entries":[entry]});
         assert!(!confirmed(json!([cursors])));
         assert!(!confirmed(json!([cursors, end])));
      }
   }

   #[test]
   fn parses_v2_profile_tweets_and_replies_timeline_shape() {
      let raw = r#"{
         "user_result": {
            "result": {
               "timeline_response": {
                  "timeline": {
                     "instructions": [
                        { "__typename": "TimelineClearCache" },
                        {
                           "__typename": "TimelineAddEntries",
                           "entries": [
                              {
                                 "entryId": "tweet-2131129311134650805",
                                 "content": {
                                    "__typename": "TimelineTimelineItem",
                                    "content": {
                                       "__typename": "TimelineTweet",
                                       "tweetResult": {
                                          "result": {
                                             "__typename": "Tweet",
                                             "rest_id": "2131129311134650805",
                                             "core": {
                                                "user_result": {
                                                   "result": {
                                                      "__typename": "User",
                                                      "rest_id": "4398626122",
                                                      "legacy": {
                                                         "screen_name": "OpenAI",
                                                         "name": "OpenAI"
                                                      }
                                                   }
                                                }
                                             },
                                             "legacy": {
                                                "id_str": "2131129311134650805",
                                                "full_text": "hello from v2"
                                             }
                                          }
                                       }
                                    }
                                 }
                              },
                              {
                                 "entryId": "cursor-top-1",
                                 "content": {
                                    "__typename": "TimelineTimelineCursor",
                                    "cursorType": "Top",
                                    "value": "TOP_CURSOR"
                                 }
                              },
                              {
                                 "entryId": "cursor-bottom-1",
                                 "content": {
                                    "__typename": "TimelineTimelineCursor",
                                    "cursorType": "Bottom",
                                    "value": "BOTTOM_CURSOR"
                                 }
                              }
                           ]
                        }
                     ]
                  }
               }
            }
         }
      }"#;
      let data: UserTimelineData = serde_json::from_str(raw).unwrap();
      let timeline = parse_timeline(&data).unwrap();
      assert_eq!(timeline.content.len(), 1);
      assert_eq!(timeline.content[0][0].id, 2_131_129_311_134_650_805);
      assert_eq!(timeline.content[0][0].user.username, "OpenAI");
      assert_eq!(timeline.content[0][0].text, "hello from v2");
      assert_eq!(timeline.top.as_deref(), Some("TOP_CURSOR"));
      assert_eq!(timeline.bottom.as_deref(), Some("BOTTOM_CURSOR"));
   }

   #[test]
   fn extracts_numeric_id_from_profile_spotlights_response() {
      let raw = r#"{
         "user_result_by_screen_name": {
            "id": "VXNlclJlc3VsdHM6NDM5ODYyNjEyMg==",
            "result": {
               "id": "VXNlcjo0Mzk4NjI2MTIy"
            }
         }
      }"#;
      let parsed: ProfileSpotlightsData = serde_json::from_str(raw).unwrap();
      assert_eq!(parsed.rest_id().as_deref(), Some("4398626122"));

      let empty: ProfileSpotlightsData = serde_json::from_str("{}").unwrap();
      assert_eq!(empty.rest_id(), None);
   }
}
