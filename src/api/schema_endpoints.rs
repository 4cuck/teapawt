use super::*;

// ── GraphQL response envelope types ─────────────────────────────────────

/// Top-level GraphQL response wrapper. Every endpoint returns `{data: T}`,
/// with `errors` alongside or instead of it when something went wrong.
#[derive(Deserialize)]
pub struct GqlResponse<T> {
   pub data:   Option<T>,
   #[serde(default)]
   pub errors: Vec<ApiError>,
}

/// One entry of X's `errors` array.
#[derive(Deserialize)]
pub struct ApiError {
   #[serde(default)]
   pub code:    i64,
   #[serde(default)]
   pub message: String,
   /// Where in `data` the failed field sits. Empty for an error about the
   /// whole request.
   #[serde(default)]
   pub path:    Vec<serde_json::Value>,
}

// ── ProfileSpotlightsQuery ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ProfileSpotlightsData {
   pub user_result_by_screen_name: Option<ProfileSpotlightWrapper>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ProfileSpotlightWrapper {
   pub id:     Option<String>,
   pub result: Option<ProfileSpotlightUser>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ProfileSpotlightUser {
   pub id: Option<String>,
}

impl ProfileSpotlightsData {
   /// Extract the numeric user id from base64-encoded `"User:<id>"` or
   /// `"UserResults:<id>"`.
   pub fn rest_id(&self) -> Option<String> {
      let wrapper = self.user_result_by_screen_name.as_ref()?;
      let raw = wrapper
         .result
         .as_ref()
         .and_then(|user| user.id.as_deref())
         .or(wrapper.id.as_deref())?;
      let decoded = data_encoding::BASE64.decode(raw.as_bytes()).ok()?;
      let text = std::str::from_utf8(&decoded).ok()?;
      let (_, id) = text.split_once(':')?;
      (!id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit())).then(|| id.to_owned())
   }
}

// ── X Spaces ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct AudioSpaceData {
   #[serde(rename = "audioSpace")]
   pub audio_space: Option<AudioSpace>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct AudioSpace {
   pub metadata:     Option<AudioSpaceMetadata>,
   pub participants: Option<AudioSpaceParticipants>,
}

/// Who holds the microphone. Listeners are not named.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct AudioSpaceParticipants {
   /// The host first, then any co-hosts.
   pub admins:   Vec<AudioSpaceParticipant>,
   pub speakers: Vec<AudioSpaceParticipant>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct AudioSpaceParticipant {
   pub twitter_screen_name: Option<String>,
   pub display_name:        Option<String>,
   pub avatar_url:          Option<String>,
   pub is_verified:         Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct AudioSpaceMetadata {
   pub rest_id:                       Option<String>,
   pub state:                         Option<String>,
   pub title:                         Option<String>,
   /// Names the audio stream, for `live_video_stream/status`.
   pub media_key:                     Option<String>,
   /// Unix milliseconds. X sends `started_at` as a number and `ended_at` as
   /// a string.
   #[serde(default, deserialize_with = "deser_optional_i64")]
   pub started_at:                    Option<i64>,
   #[serde(default, deserialize_with = "deser_optional_i64")]
   pub ended_at:                      Option<i64>,
   #[serde(default, deserialize_with = "deser_optional_i64")]
   pub scheduled_start:               Option<i64>,
   pub is_space_available_for_replay: Option<bool>,
   #[serde(default, deserialize_with = "deser_optional_i64")]
   pub total_live_listeners:          Option<i64>,
   #[serde(default, deserialize_with = "deser_optional_i64")]
   pub total_replay_watched:          Option<i64>,
   pub creator_results:               Option<NestedResult<UserData>>,
}

// ── Live broadcasts ──

/// The player reads a single broadcast, unlike the REST previews below.
#[derive(Deserialize, Default)]
pub struct BroadcastQueryData {
   pub broadcast: Option<BroadcastMetadata>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct BroadcastsData {
   pub broadcasts: HashMap<String, BroadcastMetadata>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct BroadcastMetadata {
   pub broadcast_id:         String,
   pub status:               Option<String>,
   pub image_url:            Option<String>,
   pub state:                String,
   /// `BroadcastQuery` nests the host; REST previews use the two flat fields.
   pub user_results:         Option<NestedResult<UserData>>,
   pub user_display_name:    String,
   pub twitter_username:     String,
   pub available_for_replay: bool,
   pub media_key:            Option<String>,
   pub tweet_results:        Option<NestedResult<BroadcastPost>>,
   #[serde(default, deserialize_with = "deser_optional_i64")]
   pub total_watching:       Option<i64>,
   #[serde(default, deserialize_with = "deser_optional_i64")]
   pub total_watched:        Option<i64>,
}

/// Only the attached card is needed, not the post's author or conversation.
#[derive(Deserialize, Default)]
pub struct BroadcastPost {
   pub card: Option<CardData>,
}

impl BroadcastMetadata {
   /// The web response can also carry the media key on the original post.
   /// Never take a key from a card for a different broadcast.
   pub fn card_media_key(&self) -> Option<&str> {
      let post = self.tweet_results.as_ref()?.result.as_deref()?;
      let values = post.card.as_ref()?.binding_values();
      (values.string("broadcast_id") == self.broadcast_id)
         .then(|| values.string("broadcast_media_key"))
   }
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct LiveStreamStatus {
   pub source: Option<LiveStreamSource>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct LiveStreamSource {
   #[serde(rename = "noRedirectPlaybackUrl")]
   pub no_redirect_playback_url: Option<String>,
   pub location:                 Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum I64OrString {
   I64(i64),
   String(String),
}

pub(super) fn deser_optional_i64<'de, D>(de: D) -> result::Result<Option<i64>, D::Error>
where
   D: Deserializer<'de>,
{
   Option::<I64OrString>::deserialize(de)?
      .map(|value| {
         match value {
            I64OrString::I64(value) => Ok(value),
            I64OrString::String(value) => value.parse().map_err(D::Error::custom),
         }
      })
      .transpose()
}

/// `{timeline: {instructions: [...]}}` wrapper shared by all timeline-shaped
/// endpoints.
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TimelinePayload {
   pub timeline: TimelineInstructions,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TimelineInstructions {
   pub instructions: Vec<Instruction>,
}

// ── User endpoints (get_user, get_user_by_id) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct UserResultData {
   pub user:         Option<NestedResult<UserData>>,
   pub user_result:  Option<NestedResult<UserData>>,
   pub user_results: Option<NestedResult<UserData>>,
}

// ── User timeline (get_user_tweets, get_user_media,
// get_user_tweets_and_replies) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct UserTimelineData {
   pub user:        Option<TimelineNested>,
   pub user_result: Option<TimelineNested>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TimelineNested {
   pub result: Option<TimelineResultData>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TimelineResultData {
   pub timeline_v2:       Option<TimelinePayload>,
   pub timeline:          Option<TimelinePayload>,
   pub timeline_response: Option<TimelinePayload>,
}

impl TimelineResultData {
   pub fn instructions(&self) -> &[Instruction] {
      self
         .timeline_v2
         .as_ref()
         .or(self.timeline.as_ref())
         .or(self.timeline_response.as_ref())
         .map(|payload| payload.timeline.instructions.as_slice())
         .unwrap_or_default()
   }
}

// ── Search (search, search_users) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct SearchTimelineData {
   pub search_by_raw_query: Option<SearchNested>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct SearchNested {
   pub search_timeline: Option<TimelinePayload>,
}

impl SearchTimelineData {
   pub fn instructions(&self) -> &[Instruction] {
      self
         .search_by_raw_query
         .as_ref()
         .and_then(|nested| nested.search_timeline.as_ref())
         .map(|payload| payload.timeline.instructions.as_slice())
         .unwrap_or_default()
   }
}

// ── Conversation (get_conversation) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ConversationData {
   #[serde(rename = "tweetResult")]
   pub tweet_result:                             Option<NestedResult<TweetData>>,
   pub threaded_conversation_with_injections_v2: Option<TimelineInstructions>,
}

// ── Tweet results by rest IDs (get_tweets_by_ids) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct TweetResultsByRestIdsData {
   #[serde(rename = "tweetResult", alias = "tweet_results")]
   pub tweet_result: Vec<NestedResult<TweetData>>,
}

// ── List timeline (get_list_tweets) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListTimelineData {
   pub list: Option<ListTimelineNested>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListTimelineNested {
   pub timeline_response: Option<TimelinePayload>,
   /// Current web query `ListLatestTweetsTimeline` nests the posts here.
   pub tweets_timeline:   Option<TimelinePayload>,
}

impl ListTimelineData {
   pub fn instructions(&self) -> &[Instruction] {
      self
         .list
         .as_ref()
         .and_then(|nested| {
            nested
               .tweets_timeline
               .as_ref()
               .or(nested.timeline_response.as_ref())
         })
         .map(|payload| payload.timeline.instructions.as_slice())
         .unwrap_or_default()
   }
}

// ── List members (get_list_members) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListMembersData {
   pub list: Option<ListMembersNested>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListMembersNested {
   #[serde(alias = "membersTimeline", alias = "timeline_response")]
   pub members_timeline: Option<TimelinePayload>,
}

impl ListMembersData {
   pub fn instructions(&self) -> &[Instruction] {
      self
         .list
         .as_ref()
         .and_then(|nested| nested.members_timeline.as_ref())
         .map(|payload| payload.timeline.instructions.as_slice())
         .unwrap_or_default()
   }
}

// ── User lists (ListOwnerships / ListMemberships) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct UserListsData {
   pub user:            Option<UserListsOuter>,
   pub user_by_rest_id: Option<UserListsResult>,
   pub user_result:     Option<UserListsOuter>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct UserListsOuter {
   pub result: Option<UserListsResult>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct UserListsResult {
   #[serde(alias = "timeline_response")]
   pub timeline: Option<TimelinePayload>,
}

impl UserListsData {
   pub fn instructions(&self) -> &[Instruction] {
      self
         .user
         .as_ref()
         .and_then(|outer| outer.result.as_ref())
         .or(self.user_by_rest_id.as_ref())
         .or_else(|| {
            self
               .user_result
               .as_ref()
               .and_then(|outer| outer.result.as_ref())
         })
         .and_then(|res| res.timeline.as_ref())
         .map(|payload| payload.timeline.instructions.as_slice())
         .unwrap_or_default()
   }
}

// ── Retweeters (get_retweeters) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct RetweetersData {
   pub retweeters_timeline: Option<TimelinePayload>,
}

impl RetweetersData {
   pub fn instructions(&self) -> &[Instruction] {
      self
         .retweeters_timeline
         .as_ref()
         .map(|payload| payload.timeline.instructions.as_slice())
         .unwrap_or_default()
   }
}

// ── List by ID (get_list) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListByIdData {
   pub list: Option<ListByIdWrapper>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListByIdWrapper {
   #[serde(flatten)]
   pub data:   ListData,
   pub result: Option<Box<ListData>>,
}

impl ListByIdWrapper {
   pub fn list_data(&self) -> &ListData {
      self.result.as_deref().unwrap_or(&self.data)
   }
}

// ── List by slug (get_list_by_slug) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListBySlugData {
   pub user_by_screen_name: Option<ListBySlugNested>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ListBySlugNested {
   pub list: Option<ListData>,
}

// ── Edit history (get_edit_history) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct EditHistoryData {
   pub tweet_result_by_rest_id: Option<EditHistoryNested>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct EditHistoryNested {
   pub result: Option<EditHistoryResult>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct EditHistoryResult {
   pub edit_history_timeline: Option<TimelinePayload>,
}

impl EditHistoryData {
   pub fn instructions(&self) -> &[Instruction] {
      self
         .tweet_result_by_rest_id
         .as_ref()
         .and_then(|nested| nested.result.as_ref())
         .and_then(|result| result.edit_history_timeline.as_ref())
         .map(|payload| payload.timeline.instructions.as_slice())
         .unwrap_or_default()
   }
}

// ── Article / Notes (inline in tweet response) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleWrapper {
   pub article_results: Option<NestedResult<InlineArticle>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct InlineArticle {
   pub rest_id:        Option<String>,
   pub title:          Option<String>,
   pub cover_media:    Option<InlineArticleCoverMedia>,
   pub media_entities: Option<Vec<ArticleMediaEntry>>,
   pub metadata:       Option<InlineArticleMetadata>,
   pub content_state:  Option<InlineContentState>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct InlineArticleCoverMedia {
   pub media_info: Option<InlineArticleCoverMediaInfo>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct InlineArticleCoverMediaInfo {
   pub original_img_url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct InlineArticleMetadata {
   pub first_published_at_secs: Option<i64>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct InlineContentState {
   pub blocks:     Vec<ArticleBlock>,
   #[serde(rename = "entityMap")]
   pub entity_map: Vec<EntityMapEntry>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct EntityMapEntry {
   pub key:   String,
   pub value: ArticleRawEntity,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleBlock {
   pub text:                String,
   #[serde(rename = "type")]
   pub block_type:          String,
   #[serde(rename = "inlineStyleRanges")]
   pub inline_style_ranges: Vec<ArticleRawStyleRange>,
   #[serde(rename = "entityRanges")]
   pub entity_ranges:       Vec<ArticleRawEntityRange>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleRawStyleRange {
   pub offset: usize,
   pub length: usize,
   pub style:  String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleRawEntityRange {
   pub offset: usize,
   pub length: usize,
   pub key:    usize,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleRawEntity {
   #[serde(rename = "type")]
   pub entity_type: String,
   pub data:        Option<ArticleRawEntityData>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleRawEntityData {
   pub url:         Option<String>,
   pub markdown:    Option<String>,
   #[serde(rename = "mediaItems")]
   pub media_items: Option<Vec<ArticleRawMediaItem>>,
   #[serde(rename = "tweetId")]
   pub tweet_id:    Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleRawMediaItem {
   #[serde(rename = "mediaId")]
   pub media_id: String,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleMediaEntry {
   pub media_id:   Option<String>,
   pub media_info: Option<ArticleMediaInfo>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleMediaInfo {
   #[expect(clippy::pub_underscore_fields, reason = "serde field name matches API")]
   pub __typename:       Option<String>,
   pub original_img_url: Option<String>,
   pub variants:         Option<Vec<ArticleMediaVariant>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct ArticleMediaVariant {
   pub url: Option<String>,
}

// ── Sidebar user recommendations (works on suspended view accounts) ──

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct SidebarUserRecommendationsData {
   pub sidebar_user_recommendations: Vec<SidebarUserRecommendation>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct SidebarUserRecommendation {
   pub user_results: Option<NestedResult<UserData>>,
}
