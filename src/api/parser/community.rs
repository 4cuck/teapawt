use serde::{
   Deserialize,
   Serialize,
};
use time::OffsetDateTime;

use super::{
   timeline::parse_timeline_instructions,
   user::parse_user_object,
};
use crate::{
   api::schema::{
      NestedResult,
      TimelineInstructions,
      UserData,
   },
   error::Result,
   types::{
      PaginatedResult,
      Timeline,
      User,
   },
};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CommunityInfo {
   pub id:          String,
   pub name:        String,
   pub description: String,
   pub members:     i64,
   pub banner:      String,
   pub category:    String,
   pub join_policy: String,
   pub rules:       Vec<(String, String)>,
   /// Hashtags X lists as trending in the community, without the `#`.
   pub hashtags:    Vec<String>,
   #[serde(with = "time::serde::timestamp::option")]
   pub created:     Option<OffsetDateTime>,
   /// Handle of the account that created the community.
   pub creator:     String,
}

/// What every community query answers with, as it sits inside `data`.
///
/// `GqlResponse` has already opened `data`, so `communityResults` is read
/// here directly.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct CommunityQueryData {
   #[serde(rename = "communityResults")]
   community_results: Option<NestedResult<CommunityNode>>,
}

impl CommunityQueryData {
   fn node(&self) -> Option<&CommunityNode> {
      self.community_results.as_ref()?.result.as_deref()
   }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CommunityNode {
   rest_id:      Option<String>,
   id_str:       Option<String>,
   name:         Option<String>,
   description:  Option<String>,
   member_count: Option<i64>,
   join_policy:  Option<String>,
   /// Unix milliseconds.
   created_at:   Option<i64>,
   #[serde(rename = "primary_community_topic")]
   topic:        Option<CommunityTopic>,
   #[serde(rename = "custom_banner_media")]
   banner:       Option<CommunityBanner>,
   #[serde(rename = "creator_results")]
   creator:      Option<NestedResult<UserData>>,
   rules:        Option<Vec<CommunityRuleNode>>,
   #[serde(rename = "trending_hashtags_slice")]
   hashtags:     Option<HashtagSlice>,
   #[serde(rename = "ranked_community_timeline")]
   ranked:       Option<CommunityTimelineBox>,
   #[serde(rename = "community_media_timeline")]
   media:        Option<CommunityTimelineBox>,
   /// The hashtag timeline arrives under this name.
   #[serde(rename = "community_filtered_timeline")]
   filtered:     Option<CommunityTimelineBox>,
   #[serde(rename = "members_slice")]
   members:      Option<UserSlice>,
   #[serde(rename = "moderators_slice")]
   moderators:   Option<UserSlice>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CommunityTopic {
   topic_name: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CommunityBanner {
   media_info: Option<CommunityBannerInfo>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CommunityBannerInfo {
   original_img_url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CommunityRuleNode {
   name:        Option<String>,
   description: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HashtagSlice {
   items: Vec<HashtagItem>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct HashtagItem {
   hashtag: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CommunityTimelineBox {
   timeline: Option<TimelineInstructions>,
}

/// One page of a community's members or moderators.
#[derive(Deserialize, Default)]
#[serde(default)]
struct UserSlice {
   items_results: Vec<NestedResult<UserData>>,
   slice_info:    Option<SliceInfo>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SliceInfo {
   next_cursor: Option<String>,
}

pub fn parse_community(data: &CommunityQueryData) -> CommunityInfo {
   let Some(node) = data.node() else {
      return CommunityInfo::default();
   };
   CommunityInfo {
      id:          node
         .rest_id
         .clone()
         .or_else(|| node.id_str.clone())
         .unwrap_or_default(),
      name:        node.name.clone().unwrap_or_default(),
      description: node.description.clone().unwrap_or_default(),
      members:     node.member_count.unwrap_or(0),
      banner:      node
         .banner
         .as_ref()
         .and_then(|banner| banner.media_info.as_ref())
         .and_then(|info| info.original_img_url.clone())
         .unwrap_or_default(),
      category:    node
         .topic
         .as_ref()
         .and_then(|topic| topic.topic_name.clone())
         .unwrap_or_default(),
      join_policy: node.join_policy.clone().unwrap_or_default(),
      rules:       node
         .rules
         .iter()
         .flatten()
         .filter_map(|rule| {
            let name = rule.name.clone().unwrap_or_default();
            if name.is_empty() {
               None
            } else {
               Some((name, rule.description.clone().unwrap_or_default()))
            }
         })
         .collect(),
      hashtags:    node
         .hashtags
         .iter()
         .flat_map(|slice| &slice.items)
         .filter_map(|item| item.hashtag.as_deref())
         .map(|tag| tag.trim_start_matches('#').to_owned())
         .filter(|tag| !tag.is_empty())
         .collect(),
      created:     node
         .created_at
         .filter(|millis| *millis > 0)
         .and_then(|millis| OffsetDateTime::from_unix_timestamp(millis / 1000).ok()),
      creator:     node
         .creator
         .as_ref()
         .and_then(|nested| nested.result.as_deref())
         .and_then(handle_of)
         .unwrap_or_default(),
   }
}

/// The handle on a user object. A community names its creator with little
/// more than this, and no numeric id, so the full user parser refuses it.
fn handle_of(user: &UserData) -> Option<String> {
   user
      .core
      .as_ref()
      .and_then(|core| core.screen_name.clone())
      .or_else(|| user.legacy.as_ref()?.screen_name.clone())
      .filter(|name| !name.is_empty())
}

/// A community's Top, Latest, Media or hashtag timeline.
pub fn parse_community_timeline(data: &CommunityQueryData) -> Result<Timeline> {
   let Some(node) = data.node() else {
      return Ok(Timeline::default());
   };
   let instructions = node
      .ranked
      .as_ref()
      .or(node.filtered.as_ref())
      .or(node.media.as_ref())
      .and_then(|timeline| timeline.timeline.as_ref())
      .map(|timeline| timeline.instructions.as_slice())
      .unwrap_or_default();
   parse_timeline_instructions(instructions)
}

/// A page of a community's members, or of its moderators: whichever slice
/// the answer carries.
pub fn parse_community_users(data: &CommunityQueryData) -> PaginatedResult<User> {
   let Some(slice) = data
      .node()
      .and_then(|node| node.members.as_ref().or(node.moderators.as_ref()))
   else {
      return PaginatedResult::default();
   };
   PaginatedResult {
      content: slice
         .items_results
         .iter()
         .filter_map(|item| item.result.as_deref())
         .filter_map(|user| parse_user_object(user).ok())
         .filter(|user| !user.username.is_empty())
         .collect(),
      bottom: slice
         .slice_info
         .as_ref()
         .and_then(|info| info.next_cursor.clone())
         .filter(|cursor| !cursor.is_empty()),
      ..PaginatedResult::default()
   }
}

#[cfg(test)]
mod tests {
   use super::*;
   use crate::api::schema::GqlResponse;

   /// The envelope X sends, read the way the client reads it.
   fn answer(body: &str) -> CommunityQueryData {
      serde_json::from_str::<GqlResponse<CommunityQueryData>>(body)
         .expect("a community answer parses")
         .data
         .expect("it carries data")
   }

   /// `CommunityQuery` for a public community, cut down to the fields read.
   const COMMUNITY: &str = r##"{"data":{"communityResults":{"result":{
      "__typename":"Community",
      "rest_id":"1493446837214187523",
      "name":"Build in Public",
      "description":"Share what you are building.",
      "member_count":271782,
      "join_policy":"Open",
      "created_at":1644900447551,
      "is_nsfw":false,
      "role":"NonMember",
      "primary_community_topic":{"topic_name":"Entrepreneurship"},
      "custom_banner_media":{"id":"x","media_info":{"__typename":"ApiImage",
         "original_img_url":"https://pbs.twimg.com/community_banner_img/1/a.jpg",
         "original_img_width":1200,"original_img_height":480}},
      "default_banner_media":{"id":"y","media_info":{
         "original_img_url":"https://pbs.twimg.com/media/default.jpg"}},
      "creator_results":{"id":"VXNlclJlc3VsdHM6NDI=","result":{"__typename":"User",
         "id":"VXNlcjo0Mg==","core":{"screen_name":"founder"},"is_blue_verified":true}},
      "rules":[
         {"rest_id":"1","name":"Share what you're working on","description":"Unfinished is fine."},
         {"rest_id":"2","name":"No self-promotion","description":""},
         {"rest_id":"3","name":"","description":"a rule with no name is left out"}],
      "trending_hashtags_slice":{"__typename":"CommunityHashtagSlice","items":[
         {"hashtag":"#design","id":"a"},{"hashtag":"#code","id":"b"},{"hashtag":"#","id":"c"}]}
   }}}}"##;

   #[test]
   fn a_community_is_read_from_the_answer_x_sends() {
      let info = parse_community(&answer(COMMUNITY));
      assert_eq!(info.id, "1493446837214187523");
      assert_eq!(info.name, "Build in Public");
      assert_eq!(info.description, "Share what you are building.");
      assert_eq!(info.members, 271_782);
      assert_eq!(info.join_policy, "Open");
      assert_eq!(info.category, "Entrepreneurship");
      assert_eq!(
         info.banner,
         "https://pbs.twimg.com/community_banner_img/1/a.jpg"
      );
      assert_eq!(info.creator, "founder");
      assert_eq!(info.hashtags, ["design", "code"]);
      assert_eq!(info.rules.len(), 2);
      assert_eq!(info.rules[0].0, "Share what you're working on");
      assert_eq!(
         info.created.map(OffsetDateTime::unix_timestamp),
         Some(1_644_900_447)
      );
   }

   #[test]
   fn a_missing_community_reads_as_nothing() {
      assert_eq!(parse_community(&answer(r#"{"data":{}}"#)).id, "");
      assert_eq!(
         parse_community(&answer(r#"{"data":{"communityResults":{}}}"#)).name,
         ""
      );
   }

   fn tweet(id: &str) -> String {
      format!(
         r#"{{"__typename":"TimelineTweet","itemType":"TimelineTweet","tweet_results":{{"result":{{
            "__typename":"Tweet","rest_id":"{id}",
            "core":{{"user_results":{{"result":{{"__typename":"User","rest_id":"7",
               "core":{{"screen_name":"poster","name":"Poster"}}}}}}}},
            "legacy":{{"id_str":"{id}","full_text":"post {id}","user_id_str":"7",
               "created_at":"Mon Nov 30 20:02:13 +0000 2026"}}}}}}}}"#
      )
   }

   #[test]
   fn the_ranked_timeline_keeps_its_posts_and_cursor() {
      let body = format!(
         r#"{{"data":{{"communityResults":{{"result":{{"__typename":"Community",
            "ranked_community_timeline":{{"timeline":{{"instructions":[
               {{"type":"TimelineClearCache"}},
               {{"type":"TimelineAddEntries","entries":[
                  {{"entryId":"tweet-101","content":{{"entryType":"TimelineTimelineItem",
                     "itemContent":{}}}}},
                  {{"entryId":"messageprompt-1","content":{{"entryType":"TimelineTimelineItem",
                     "itemContent":{{"itemType":"TimelineMessagePrompt"}}}}}},
                  {{"entryId":"cursor-bottom-9","content":{{"entryType":"TimelineTimelineCursor",
                     "value":"NEXT","cursorType":"Bottom"}}}}]}}]}}}}}}}}}}}}"#,
         tweet("101")
      );
      let timeline = parse_community_timeline(&answer(&body)).expect("timeline");
      let ids: Vec<i64> = timeline
         .content
         .iter()
         .flatten()
         .map(|post| post.id)
         .collect();
      assert_eq!(ids, [101]);
      assert_eq!(timeline.bottom.as_deref(), Some("NEXT"));
   }

   /// The Media tab is one grid module whose items are the posts.
   #[test]
   fn the_media_timeline_is_read_out_of_its_grid() {
      let body = format!(
         r#"{{"data":{{"communityResults":{{"result":{{"__typename":"Community",
            "community_media_timeline":{{"timeline":{{"instructions":[
               {{"type":"TimelineAddEntries","entries":[
                  {{"entryId":"communities-grid-0","content":{{
                     "entryType":"TimelineTimelineModule","items":[
                        {{"entryId":"communities-grid-0-tweet-201","item":{{"itemContent":{}}}}},
                        {{"entryId":"communities-grid-0-tweet-202","item":{{"itemContent":{}}}}}]}}}}
               ]}}]}}}}}}}}}}}}"#,
         tweet("201"),
         tweet("202")
      );
      let timeline = parse_community_timeline(&answer(&body)).expect("timeline");
      let ids: Vec<i64> = timeline
         .content
         .iter()
         .flatten()
         .map(|post| post.id)
         .collect();
      assert_eq!(ids, [201, 202]);
      // One post per group, so the grid is not sorted as if it were a thread.
      assert_eq!(timeline.content.len(), 2);
   }

   #[test]
   fn the_hashtag_timeline_is_the_filtered_one() {
      let body = format!(
         r#"{{"data":{{"communityResults":{{"result":{{"__typename":"Community",
            "community_filtered_timeline":{{"timeline":{{"instructions":[
               {{"type":"TimelineAddEntries","entries":[
                  {{"entryId":"tweet-301","content":{{"entryType":"TimelineTimelineItem",
                     "itemContent":{}}}}}]}}]}}}}}}}}}}}}"#,
         tweet("301")
      );
      let timeline = parse_community_timeline(&answer(&body)).expect("timeline");
      assert_eq!(timeline.content.iter().flatten().count(), 1);
   }

   #[test]
   fn members_and_moderators_come_from_their_slices() {
      let members = answer(
         r#"{"data":{"communityResults":{"result":{"__typename":"Community",
            "members_slice":{"items_results":[
               {"result":{"__typename":"User","rest_id":"1",
                  "core":{"screen_name":"alice","name":"Alice"}}},
               {"result":{"__typename":"UserUnavailable","reason":"Suspended"}},
               {"result":{"__typename":"User","rest_id":"2",
                  "core":{"screen_name":"bob","name":"Bob"}}}],
            "slice_info":{"next_cursor":"PAGE2"}}}}}}"#,
      );
      let page = parse_community_users(&members);
      let names: Vec<&str> = page
         .content
         .iter()
         .map(|user| user.username.as_str())
         .collect();
      assert_eq!(names, ["alice", "bob"]);
      assert_eq!(page.bottom.as_deref(), Some("PAGE2"));

      let moderators = answer(
         r#"{"data":{"communityResults":{"result":{"__typename":"Community",
            "moderators_slice":{"items_results":[
               {"result":{"__typename":"User","rest_id":"3",
                  "core":{"screen_name":"mod","name":"Mod"}}}],
            "slice_info":{"next_cursor":""}}}}}}"#,
      );
      let last_page = parse_community_users(&moderators);
      assert_eq!(last_page.content.len(), 1);
      assert_eq!(last_page.content[0].username, "mod");
      // An empty cursor is the end of the list, not another page.
      assert!(last_page.bottom.is_none());

      assert_eq!(
         parse_community_users(&answer(r#"{"data":{}}"#))
            .content
            .len(),
         0
      );
   }
}
