/// Twitter/X API constants and endpoints.
use std::{
   borrow::Cow,
   sync::LazyLock,
};

use data_encoding::BASE64;
use serde::{
   Deserialize,
   Serialize,
};
use serde_json::json;

pub const CONSUMER_KEY: &str = "3nVuSoBZnx6U4vzUxf5w";
pub const CONSUMER_SECRET: &str = "Bcs59EFbbsdF6Sl9Ng71smgStWEGwXXKSjYvPVt7qys";
/// Bearer token that requires x-client-transaction-id (used for cookie sessions
/// with TID).
pub const BEARER_TOKEN: &str =
   "Bearer AAAAAAAAAAAAAAAAAAAAANRILgAAAAAAnNwIzUejRCOuH5E6I8xnZz4puTs%\
    3D1Zv7ttfk8LF81IUq16cHjhLTvJu4FA33AGWWjCpTnA";

/// Fallback bearer token that doesn't require x-client-transaction-id.
pub const BEARER_TOKEN_NO_TID: &str =
   "Bearer AAAAAAAAAAAAAAAAAAAAAFXzAwAAAAAAMHCxpeSDG1gLNLghVe8d74hl6k4%\
    3DRUMF4xAQLsbeBhTSRrCiQpJtxoGWeyHrDb5te2jpGskWDFW82F";

// GraphQL endpoints
pub const GRAPH_USER: &str = "-oaLodhGbbnzJBACb1kk2Q/UserByScreenName";
pub const GRAPH_USER_BY_ID: &str = "VN33vKXrPT7p35DgNR27aw/UserResultByIdQuery";
/// Screen name -> numeric user id lookup used by X's web client (500/15m,
/// works on read-only suspended accounts too).
pub const GRAPH_PROFILE_SPOTLIGHTS: &str = "mzoqrVGwk-YTSGME1dRfXQ/ProfileSpotlightsQuery";
/// Related/recommended profiles for a `profileUserId`, returning full V2 user
/// records (followers, following, tweets, media, bio, pinned tweet). Works on
/// suspended view accounts as well.
pub const GRAPH_SIDEBAR_USER_RECOMMENDATIONS: &str =
   "BSYrSirC_dVN6R9Q0Mpmvg/SidebarUserRecommendations";
pub const SIDEBAR_USER_RECOMMENDATIONS_FEATURES: &str = r#"{"profile_label_improvements_pcf_label_in_post_enabled":true,"responsive_web_profile_redirect_enabled":true,"rweb_tipjar_consumption_enabled":false,"verified_phone_label_enabled":false,"responsive_web_graphql_timeline_navigation_enabled":true}"#;
pub const GRAPH_USER_TWEETS: &str = "N9_71NodX1yntoC5pa4IFw/UserTweets";
pub const GRAPH_USER_MEDIA: &str = "36oKqyQ7E_9CmtONGjJRsA/UserMedia";
pub const GRAPH_USER_MEDIA_V2: &str = "bp0e_WdXqgNBIwlLukzyYA/MediaTimelineV2";
pub const GRAPH_TWEET_DETAIL: &str = "flqCy6kvOMolEquuRpOaHQ/TweetDetail";
/// Web `SearchTimeline` query (`GET`, 50/15m bucket), from a logged-in Chrome
/// 159 capture of Top and Latest on 2026-12-18. This is the compiled id: the
/// key the pool counts searches under, and the id sent until the web
/// client's own has been read ([`super::operations`]). It dates quickly: on
/// 2026-12-16 Chrome sent `WcMk5GS1l9BTv_pVWxqS8A` in the morning and this
/// id by the evening.
pub const GRAPH_SEARCH_TIMELINE: &str = "sWZ1gDRWJeyq091NSuyu8A/SearchTimeline";
/// Separate rate-limit bucket key for `POST SearchTimeline` (187/15m). The
/// `post:` prefix is stripped before building the wire path while preserving
/// `operation_name(...) == "SearchTimeline"` and
/// `.ends_with("/SearchTimeline")`.
pub const GRAPH_SEARCH_TIMELINE_POST: &str = "post:sWZ1gDRWJeyq091NSuyu8A/SearchTimeline";
/// Web `ExplorePage` query, from a logged-in Chrome capture of `/explore`.
pub const GRAPH_EXPLORE_PAGE: &str = "BMib5Px-wibex8mYlOUhmQ/ExplorePage";
/// Web `GenericTimelineById` query. Each Explore tab is one of these timelines.
pub const GRAPH_GENERIC_TIMELINE: &str = "cW93hZ3nlNYbYcUROF5r5A/GenericTimelineById";
/// Score, teams, and play ids for one NFL game. Chrome sends this from the
/// game Highlights page.
pub const GRAPH_NFL_GAME: &str = "CN2G3v-dUfNQe3NNv-Lxqw/NFLGameHydrate";
/// Posts attached to a game. The Highlights page loads this timeline.
pub const GRAPH_SPORTS_GAME_TOP: &str = "kYTK7T6VUvMvsIUab_n_cA/SportsGameTopTimeline";
/// Hydrates the clip ids the game page already knows.
pub const GRAPH_TWEETS_BY_IDS: &str = "aiX7QIJ4jp1QR8wT32vkHQ/TweetResultsByRestIds";
/// Season schedule. Used to list games on the Sports tab.
pub const GRAPH_NFL_SCHEDULE: &str = "I0s-QbdS2Bq_PRCSTCoz8g/NFLSchedule";
/// Web `AiTrendByRestId`. `/i/trending/{id}` loads the story writeup and posts.
pub const GRAPH_AI_TREND: &str = "70JIli1rci1EkuMbkjGBiw/AiTrendByRestId";
/// Lists search uses the same query id with `product=Lists`.
pub const GRAPH_SEARCH_LISTS: &str = GRAPH_SEARCH_TIMELINE;
/// Dedicated key for `list_search` so it routes through Android's
/// `SearchTimelineQuery` (`timeline_type: "Lists"`) across suspended view
/// accounts instead of the web/search-pass `SearchTimeline` bucket.
pub const GRAPH_LIST_SEARCH: &str = "sWZ1gDRWJeyq091NSuyu8A/ListSearch";
/// Dedicated key for people search (`f=users`) so it routes through Android's
/// `SearchTimelineQuery` (`timeline_type: "People"`) across suspended view
/// accounts instead of the web/search-pass `SearchTimeline` bucket.
pub const GRAPH_PEOPLE_SEARCH: &str = "sWZ1gDRWJeyq091NSuyu8A/PeopleSearch";
pub const GRAPH_LIST_BY_ID: &str = "T-YE5ZY0cd0UVtWu8AP04Q/ListByRestId";
pub const GRAPH_LIST_BY_SLUG: &str = "K6wihoTiTrzNzSF8y1aeKQ/ListBySlug";
pub const GRAPH_LIST_TWEETS: &str = "wD-euF_1WoOc5VygdYIhYA/ListLatestTweetsTimeline";
pub const GRAPH_LIST_MEMBERS: &str = "BQp2IEYkgxuSxqbTAr1e1g/ListMembers";
pub const GRAPH_LIST_OWNERSHIPS: &str = "xcq9Wy_zlLIXaG7VK99Hew/ListOwnerships";
pub const GRAPH_LIST_MEMBERSHIPS: &str = "WadnzGZ8WErxkx75fEckuw/ListMemberships";
pub const GRAPH_USER_TWEETS_AND_REPLIES: &str = "kkaJ0Mf34PZVarrxzLihjg/UserTweetsAndReplies";
/// Web query for a profile's Replies tab. It lists replies and threads alone:
/// X's current web client has no tab with the account's other posts beside
/// them, which is what `UserTweetsAndReplies` was for.
pub const GRAPH_USER_REPLIES: &str = "wx8Axy-IrFCQnwCuW2NuRA/UserRepliesTimeline";
/// Web query for a profile's Reposts tab, from a logged-in Chrome capture.
pub const GRAPH_USER_REPOSTS: &str = "X3Yar4H4vE0i_QHX-mVGVg/UserRepostsTimeline";
/// Web query for a profile's Articles tab, from a logged-in Chrome capture of
/// `/prestonjbyrne/articles`.
pub const GRAPH_USER_ARTICLES: &str = "px0ZuoJAreztxT8_nJr9Xg/UserArticlesTweets";
/// Original posts. Chrome's profile timeline, including scroll, from the
/// 2026-12-16 capture of `x.com/OpenAI` (`keNl-IeO-93-eEGwf92lug`).
pub const GRAPH_USER_ORIGINALS: &str = "keNl-IeO-93-eEGwf92lug/UserOriginalsTimeline";
/// The web client's `/{user}/highlights` and `/{user}/media?filter=live`.
pub const GRAPH_USER_HIGHLIGHTS: &str = "FJucF1E-ZTqvcHgxiGghTQ/UserHighlightsTweets";
pub const GRAPH_USER_LIVE: &str = "HYiLvzCZDY3WoTNBFv5elA/UserLiveTimeline";
/// An account's posts, reposts and replies in one timeline, newest first.
pub const GRAPH_USER_TWEETS_AND_REPLIES_V2: &str =
   "BDX77Xzqypdt11-mDfgdpQ/UserWithProfileTweetsAndRepliesQueryV2";
pub const GRAPH_TWEET_EDIT_HISTORY: &str = "upS9teTSG45aljmP9oTuXA/TweetEditHistory";
pub const GRAPH_RETWEETERS: &str = "tj-dlOvzRKjw69iy4z3LzQ/Retweeters";
/// Accounts a user follows. The web client refreshes this id; the compiled
/// one covers the gap before that read.
pub const GRAPH_FOLLOWING: &str = "eDqlbOS46zda8jDT8dEQ_Q/Following";
/// Accounts that follow a user: the same timeline as `Following`, read the
/// other way. The id is the one the web client shipped on 2026-12-01.
pub const GRAPH_FOLLOWERS: &str = "Xe3y9_ndZ9-RtWz8zd_wpg/Followers";
pub const GRAPH_ABOUT_ACCOUNT: &str = "XRqGa7EeokUU5kppkh13EA/AboutAccountQuery";
pub const GRAPH_AUDIO_SPACE: &str = "xpwpkJD3FetGBaSq7zH4Lw/AudioSpaceById";
/// The broadcast page reads the playback media key from `data.broadcast`.
pub const GRAPH_BROADCAST: &str = "fvg7sWa5OCFUjGDxzybTyw/BroadcastQuery";
pub const GRAPH_COMMUNITY: &str = "-ElI1vg3dYbttVMhBhGdLw/CommunityQuery";
pub const GRAPH_COMMUNITY_TWEETS: &str = "EwftYyqQemkckQ0wzGM6uw/CommunityTweetsTimeline";
pub const GRAPH_COMMUNITY_MEDIA: &str = "ESJtwnI_apuGesbJncpc0Q/CommunityMediaTimeline";
/// Posts in a community under one of its hashtags. The id is the one the web
/// client shipped on 2026-12-01.
pub const GRAPH_COMMUNITY_HASHTAGS: &str = "IMZEHGa1lyeldnXAJSIdCg/CommunityHashtagsTimeline";
/// A community's members, and its moderators, a page at a time. Both are
/// Relay queries, which the web client declares in a form `Operations` does
/// not read, so these ids stay as compiled.
pub const GRAPH_COMMUNITY_MEMBERS: &str = "woAp_YdzAdqnWDrqLTNpAw/membersSliceTimeline_Query";
pub const GRAPH_COMMUNITY_MODERATORS: &str = "0oYT9GRiWUhrz5xoqFE9uw/moderatorsSliceTimeline_Query";
/// Global community post search, the degraded search fallback during
/// maintenance. X still serves these to suspended accounts, so the view
/// suspended pool answers them while non-suspended accounts are left alone.
/// Query ids are the web client's (per codeberg.org/shitter/shitter); the
/// variable set and response shape are not from a local capture, so the
/// request sends the common search fields and the parser finds the timeline
/// wherever X nests it.
pub const GRAPH_GLOBAL_COMMUNITIES_SEARCH: &str =
   "NmHwTyC9Og3VP8Kl5cMYcA/GlobalCommunitiesPostSearchTimeline";
pub const GRAPH_GLOBAL_COMMUNITIES_SEARCH_LATEST: &str =
   "LZT5Y3qRJDPEIvSXL7RyHg/GlobalCommunitiesLatestPostSearchTimeline";
pub const FRIENDS_IDS_PATH: &str = "/i/api/1.1/friends/ids.json";
pub const FRIENDS_LIST_PATH: &str = "/i/api/1.1/friends/list.json";
pub const FOLLOWERS_LIST_PATH: &str = "/i/api/1.1/followers/list.json";
pub const BROADCAST_SHOW_PATH: &str = "/i/api/1.1/broadcasts/show.json";
pub const LIVE_VIDEO_STREAM_PATH: &str = "/i/api/1.1/live_video_stream/status/";

/// Strato translation keeps its own budget, so it must not be accounted
/// against `TweetDetail`.
pub const STRATO_TRANSLATE: &str = "strato/translateTweet";

// Base URLs
pub const GRAPHQL_URL: &str = "https://x.com/i/api/graphql";
pub const API_URL: &str = "https://api.x.com/graphql";
pub const STRATO_URL: &str = "https://x.com/i/api/1.1/strato/column/None";
/// A cookie session's own account settings. The body is a form.
pub const ACCOUNT_SETTINGS_URL: &str = "https://api.x.com/1.1/account/settings.json";
/// `acquire_id` allows search accounts to use this settings operation.
pub const ACCOUNT_SETTINGS: &str = "account/settings";
/// A cookie session's own account, including its numeric id. Keyed by the
/// session itself, so it resolves an id whatever the import was named.
pub const VERIFY_CREDENTIALS_URL: &str = "https://api.x.com/1.1/account/verify_credentials.json";
pub const VERIFY_CREDENTIALS: &str = "account/verify_credentials";
pub const SEARCH_SAFETY: &str = "search/searchSafety";
pub const X_POSED_LOOKUP_URL: &str = "https://x-posed-cache.xaitax.workers.dev/lookup";

/// GraphQL features to include in requests.
pub const GQL_FEATURES: &str = r#"{"android_ad_formats_media_component_render_overlay_enabled":false,"android_graphql_skip_api_media_color_palette":false,"android_professional_link_spotlight_display_enabled":false,"blue_business_profile_image_shape_enabled":false,"commerce_android_shop_module_enabled":false,"creator_subscriptions_subscription_count_enabled":false,"creator_subscriptions_tweet_preview_api_enabled":true,"freedom_of_speech_not_reach_fetch_enabled":true,"graphql_is_translatable_rweb_tweet_is_translatable_enabled":true,"hidden_profile_likes_enabled":false,"highlights_tweets_tab_ui_enabled":false,"interactive_text_enabled":false,"longform_notetweets_consumption_enabled":true,"longform_notetweets_inline_media_enabled":true,"longform_notetweets_rich_text_read_enabled":true,"longform_notetweets_richtext_consumption_enabled":true,"mobile_app_spotlight_module_enabled":false,"responsive_web_edit_tweet_api_enabled":true,"responsive_web_enhance_cards_enabled":false,"responsive_web_graphql_exclude_directive_enabled":true,"responsive_web_graphql_skip_user_profile_image_extensions_enabled":false,"responsive_web_graphql_timeline_navigation_enabled":true,"responsive_web_media_download_video_enabled":false,"responsive_web_text_conversations_enabled":false,"responsive_web_twitter_article_tweet_consumption_enabled":true,"unified_cards_destination_url_params_enabled":false,"responsive_web_twitter_blue_verified_badge_is_enabled":true,"rweb_lists_timeline_redesign_enabled":true,"spaces_2022_h2_clipping":true,"spaces_2022_h2_spaces_communities":true,"standardized_nudges_misinfo":true,"subscriptions_verification_info_enabled":true,"subscriptions_verification_info_reason_enabled":true,"subscriptions_verification_info_verified_since_enabled":true,"super_follow_badge_privacy_enabled":false,"super_follow_exclusive_tweet_notifications_enabled":false,"super_follow_tweet_api_enabled":false,"super_follow_user_api_enabled":false,"tweet_awards_web_tipping_enabled":false,"tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled":true,"tweetypie_unmention_optimization_enabled":false,"unified_cards_ad_metadata_container_dynamic_card_content_query_enabled":false,"verified_phone_label_enabled":false,"vibe_api_enabled":false,"view_counts_everywhere_api_enabled":true,"premium_content_api_read_enabled":false,"communities_web_enable_tweet_community_results_fetch":true,"responsive_web_jetfuel_frame":true,"responsive_web_grok_analyze_button_fetch_trends_enabled":false,"responsive_web_grok_image_annotation_enabled":true,"responsive_web_grok_imagine_annotation_enabled":true,"rweb_tipjar_consumption_enabled":true,"profile_label_improvements_pcf_label_in_post_enabled":true,"creator_subscriptions_quote_tweet_preview_enabled":false,"c9s_tweet_anatomy_moderator_badge_enabled":true,"responsive_web_grok_analyze_post_followups_enabled":true,"rweb_video_timestamps_enabled":false,"responsive_web_grok_share_attachment_enabled":true,"articles_preview_enabled":true,"immersive_video_status_linkable_timestamps":false,"articles_api_enabled":false,"responsive_web_grok_analysis_button_from_backend":true,"rweb_video_screen_enabled":false,"payments_enabled":false,"responsive_web_profile_redirect_enabled":false,"responsive_web_grok_show_grok_translated_post":false,"responsive_web_grok_community_note_auto_translation_is_enabled":false,"profile_label_improvements_pcf_label_in_profile_enabled":false,"grok_android_analyze_trend_fetch_enabled":false,"grok_translations_community_note_auto_translation_is_enabled":false,"grok_translations_post_auto_translation_is_enabled":false,"grok_translations_community_note_translation_is_enabled":false,"grok_translations_timeline_user_bio_auto_translation_is_enabled":false,"subscriptions_feature_can_gift_premium":false,"responsive_web_twitter_article_notes_tab_enabled":false,"subscriptions_verification_info_is_identity_verified_enabled":false,"hidden_profile_subscriptions_enabled":false,"content_disclosure_indicator_enabled":true,"content_disclosure_ai_generated_indicator_enabled":true}"#;

pub const USER_FIELD_TOGGLES: &str = r#"{"withPayments":false,"withAuxiliaryUserLabels":true}"#;
pub const USER_TWEETS_FIELD_TOGGLES: &str = r#"{"withArticlePlainText":false}"#;
pub const USER_REPOSTS_FIELD_TOGGLES: &str =
   r#"{"withPayments":false,"withArticlePlainText":false}"#;
/// Features Chrome sent with `UserOriginalsTimeline` on 2026-12-16. The query
/// id above is paired with this set.
pub const USER_ORIGINALS_FEATURES: &str = r#"{"rweb_video_screen_enabled":false,"rweb_cashtags_enabled":true,"responsive_web_jetfuel_supplementary_frame_enabled":false,"profile_label_improvements_pcf_label_in_post_enabled":true,"responsive_web_profile_redirect_enabled":true,"rweb_tipjar_consumption_enabled":false,"verified_phone_label_enabled":false,"creator_subscriptions_tweet_preview_api_enabled":true,"responsive_web_graphql_timeline_navigation_enabled":true,"premium_content_api_read_enabled":false,"communities_web_enable_tweet_community_results_fetch":true,"c9s_tweet_anatomy_moderator_badge_enabled":true,"responsive_web_grok_analyze_button_fetch_trends_enabled":false,"responsive_web_grok_analyze_post_followups_enabled":true,"rweb_cashtags_composer_attachment_enabled":true,"responsive_web_jetfuel_frame":true,"rweb_sports_post_context_enabled":true,"x_elections_post_context_enabled":true,"responsive_web_grok_share_attachment_enabled":true,"responsive_web_grok_annotations_enabled":true,"articles_preview_enabled":true,"responsive_web_edit_tweet_api_enabled":true,"rweb_conversational_replies_downvote_enabled":false,"graphql_is_translatable_rweb_tweet_is_translatable_enabled":true,"view_counts_everywhere_api_enabled":true,"longform_notetweets_consumption_enabled":true,"responsive_web_twitter_article_tweet_consumption_enabled":true,"content_disclosure_indicator_enabled":true,"content_disclosure_ai_generated_indicator_enabled":true,"responsive_web_grok_show_grok_translated_post":true,"responsive_web_grok_analysis_button_from_backend":true,"post_ctas_fetch_enabled":true,"freedom_of_speech_not_reach_fetch_enabled":true,"standardized_nudges_misinfo":true,"tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled":true,"longform_notetweets_rich_text_read_enabled":true,"longform_notetweets_inline_media_enabled":false,"responsive_web_nested_quote_preview_enabled":true,"responsive_web_grok_image_annotation_enabled":true,"responsive_web_grok_imagine_annotation_enabled":true,"responsive_web_made_on_x_label_enabled":false,"responsive_web_grok_community_note_auto_translation_is_enabled":true,"responsive_web_enhance_cards_enabled":false}"#;
/// Field toggles Chrome sent with `UserArticlesTweets`, plus the rich article
/// state so each row can link to the article itself.
pub const USER_ARTICLES_FIELD_TOGGLES: &str =
   r#"{"withPayments":false,"withArticlePlainText":false,"withArticleRichContentState":true}"#;
/// Features sent with `UserRepostsTimeline` in the same capture. The query
/// id is paired with this set; the older shared blob is a different generation.
pub const USER_REPOSTS_FEATURES: &str = r#"{"rweb_video_screen_enabled":false,"rweb_cashtags_enabled":true,"profile_label_improvements_pcf_label_in_post_enabled":true,"responsive_web_profile_redirect_enabled":true,"rweb_tipjar_consumption_enabled":false,"verified_phone_label_enabled":false,"creator_subscriptions_tweet_preview_api_enabled":true,"responsive_web_graphql_timeline_navigation_enabled":true,"premium_content_api_read_enabled":false,"communities_web_enable_tweet_community_results_fetch":true,"c9s_tweet_anatomy_moderator_badge_enabled":true,"responsive_web_grok_analyze_button_fetch_trends_enabled":false,"responsive_web_grok_analyze_post_followups_enabled":true,"rweb_cashtags_composer_attachment_enabled":true,"responsive_web_jetfuel_frame":true,"rweb_sports_post_context_enabled":true,"responsive_web_grok_share_attachment_enabled":true,"responsive_web_grok_annotations_enabled":true,"articles_preview_enabled":true,"responsive_web_edit_tweet_api_enabled":true,"rweb_conversational_replies_downvote_enabled":false,"graphql_is_translatable_rweb_tweet_is_translatable_enabled":true,"view_counts_everywhere_api_enabled":true,"longform_notetweets_consumption_enabled":true,"responsive_web_twitter_article_tweet_consumption_enabled":true,"content_disclosure_indicator_enabled":true,"content_disclosure_ai_generated_indicator_enabled":true,"responsive_web_grok_show_grok_translated_post":true,"responsive_web_grok_analysis_button_from_backend":true,"post_ctas_fetch_enabled":false,"freedom_of_speech_not_reach_fetch_enabled":true,"standardized_nudges_misinfo":true,"tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled":true,"longform_notetweets_rich_text_read_enabled":true,"longform_notetweets_inline_media_enabled":false,"responsive_web_nested_quote_preview_enabled":true,"responsive_web_grok_image_annotation_enabled":true,"responsive_web_grok_imagine_annotation_enabled":true,"responsive_web_grok_community_note_auto_translation_is_enabled":true,"responsive_web_enhance_cards_enabled":false}"#;
/// Features Chrome 159 sent with `SearchTimeline` on 2026-12-18: to the byte
/// the set it sent with `UserOriginalsTimeline`, in the same order. The
/// query id above is paired with it. All 44 searches in two recordings of
/// that build sent it, on Top and Latest; the build before sent one set on
/// Top, Latest, Media and Lists alike, so the set is the query's and not the
/// tab's.
///
/// Until then search borrowed [`USER_REPOSTS_FEATURES`], an older
/// generation: it has no `responsive_web_jetfuel_supplementary_frame_enabled`,
/// `x_elections_post_context_enabled` or
/// `responsive_web_made_on_x_label_enabled`, and has
/// `post_ctas_fetch_enabled` off.
///
/// This is the compiled set, sent until the web client has been read. After
/// that [`super::operations`] supplies the live one. A test in `client`
/// holds it and the id to the URL Chrome sent, so a refresh of one that
/// leaves the other behind does not pass.
pub const SEARCH_FEATURES: &str = USER_ORIGINALS_FEATURES;
/// Features sent with `ExplorePage` and `GenericTimelineById` in the Chrome
/// capture of Explore. Sports context is off; otherwise this matches search.
pub const EXPLORE_FEATURES: &str = r#"{"articles_preview_enabled":true,"c9s_tweet_anatomy_moderator_badge_enabled":true,"communities_web_enable_tweet_community_results_fetch":true,"content_disclosure_ai_generated_indicator_enabled":true,"content_disclosure_indicator_enabled":true,"creator_subscriptions_tweet_preview_api_enabled":true,"freedom_of_speech_not_reach_fetch_enabled":true,"graphql_is_translatable_rweb_tweet_is_translatable_enabled":true,"longform_notetweets_consumption_enabled":true,"longform_notetweets_inline_media_enabled":false,"longform_notetweets_rich_text_read_enabled":true,"post_ctas_fetch_enabled":false,"premium_content_api_read_enabled":false,"profile_label_improvements_pcf_label_in_post_enabled":true,"responsive_web_edit_tweet_api_enabled":true,"responsive_web_enhance_cards_enabled":false,"responsive_web_graphql_timeline_navigation_enabled":true,"responsive_web_grok_analysis_button_from_backend":true,"responsive_web_grok_analyze_button_fetch_trends_enabled":false,"responsive_web_grok_analyze_post_followups_enabled":true,"responsive_web_grok_annotations_enabled":true,"responsive_web_grok_community_note_auto_translation_is_enabled":true,"responsive_web_grok_image_annotation_enabled":true,"responsive_web_grok_imagine_annotation_enabled":true,"responsive_web_grok_share_attachment_enabled":true,"responsive_web_grok_show_grok_translated_post":true,"responsive_web_jetfuel_frame":true,"responsive_web_nested_quote_preview_enabled":true,"responsive_web_profile_redirect_enabled":true,"responsive_web_twitter_article_tweet_consumption_enabled":true,"rweb_cashtags_composer_attachment_enabled":true,"rweb_cashtags_enabled":true,"rweb_conversational_replies_downvote_enabled":false,"rweb_sports_post_context_enabled":false,"rweb_tipjar_consumption_enabled":false,"rweb_video_screen_enabled":false,"standardized_nudges_misinfo":true,"tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled":true,"verified_phone_label_enabled":false,"view_counts_everywhere_api_enabled":true}"#;
/// Features sent with `TweetResultsByRestIds` on the game Highlights page.
pub const TWEET_RESULTS_FEATURES: &str = r#"{"creator_subscriptions_tweet_preview_api_enabled":true,"premium_content_api_read_enabled":false,"communities_web_enable_tweet_community_results_fetch":true,"c9s_tweet_anatomy_moderator_badge_enabled":true,"responsive_web_grok_analyze_button_fetch_trends_enabled":false,"responsive_web_grok_analyze_post_followups_enabled":true,"rweb_cashtags_composer_attachment_enabled":true,"responsive_web_jetfuel_frame":true,"rweb_sports_post_context_enabled":false,"responsive_web_grok_share_attachment_enabled":true,"responsive_web_grok_annotations_enabled":true,"articles_preview_enabled":true,"responsive_web_edit_tweet_api_enabled":true,"rweb_conversational_replies_downvote_enabled":false,"graphql_is_translatable_rweb_tweet_is_translatable_enabled":true,"view_counts_everywhere_api_enabled":true,"longform_notetweets_consumption_enabled":true,"responsive_web_twitter_article_tweet_consumption_enabled":true,"content_disclosure_indicator_enabled":true,"content_disclosure_ai_generated_indicator_enabled":true,"responsive_web_grok_show_grok_translated_post":true,"responsive_web_grok_analysis_button_from_backend":true,"post_ctas_fetch_enabled":false,"freedom_of_speech_not_reach_fetch_enabled":true,"standardized_nudges_misinfo":true,"tweet_with_visibility_results_prefer_gql_limited_actions_policy_enabled":true,"rweb_cashtags_enabled":true,"longform_notetweets_rich_text_read_enabled":true,"longform_notetweets_inline_media_enabled":false,"profile_label_improvements_pcf_label_in_post_enabled":true,"responsive_web_profile_redirect_enabled":true,"rweb_tipjar_consumption_enabled":false,"verified_phone_label_enabled":false,"responsive_web_nested_quote_preview_enabled":true,"responsive_web_grok_image_annotation_enabled":true,"responsive_web_grok_imagine_annotation_enabled":true,"responsive_web_grok_community_note_auto_translation_is_enabled":true,"responsive_web_graphql_timeline_navigation_enabled":true}"#;
pub const TWEET_RESULTS_TOGGLES: &str = r#"{"withArticleRichContentState":true,"withArticlePlainText":false,"withArticleSummaryText":true,"withArticleVoiceOver":true,"withPayments":false}"#;
/// Same feature set the web client sent with the Lists search query.
pub const LIST_SEARCH_FEATURES: &str = SEARCH_FEATURES;
/// Features sent with `ListByRestId` when a list page opens.
pub const LIST_BY_ID_FEATURES: &str = r#"{"profile_label_improvements_pcf_label_in_post_enabled":true,"responsive_web_profile_redirect_enabled":true,"rweb_tipjar_consumption_enabled":false,"verified_phone_label_enabled":false,"responsive_web_graphql_timeline_navigation_enabled":true}"#;
pub const TWEET_DETAIL_FIELD_TOGGLES: &str = r#"{"withPayments":false,"withDmBlocks":false,"withArticleRichContentState":true,"withArticlePlainText":false,"withArticleSummaryText":true,"withArticleVoiceOver":true,"withGrokAnalyze":false,"withDisallowedReplyControls":false}"#;

/// `TweetDetail`'s `rankingMode` for X's own ordering of replies. The only
/// order that marks a thread's continuation as one, and the slowest: the
/// same post takes X a median 300 ms, against 200 by likes or by date.
pub const RANK_RELEVANCE: &str = "Relevance";

/// Ask for the highlight count on profile reads. Some user queries omit the
/// field even with the switch on, so it is a hint, not a visibility check.
pub static USER_PROFILE_FEATURES: LazyLock<String> = LazyLock::new(|| {
   let mut features: serde_json::Value = serde_json::from_str(GQL_FEATURES).unwrap();
   features["highlights_tweets_tab_ui_enabled"] = json!(true);
   features.to_string()
});

/// Highlights and Livestreams send the same switches in Chrome 158. Keep
/// their changes local: the older profile switches are still what
/// `UserRepostsTimeline` goes out with.
pub static PROFILE_FEED_FEATURES: LazyLock<String> = LazyLock::new(|| {
   let mut features: serde_json::Value = serde_json::from_str(USER_REPOSTS_FEATURES).unwrap();
   features["x_elections_post_context_enabled"] = json!(true);
   features["post_ctas_fetch_enabled"] = json!(true);
   features["responsive_web_made_on_x_label_enabled"] = json!(false);
   features.to_string()
});

/// Chrome's `BroadcastQuery` uses the Livestreams switches minus these two.
pub static BROADCAST_FEATURES: LazyLock<String> = LazyLock::new(|| {
   let mut features: serde_json::Map<_, _> = serde_json::from_str(&PROFILE_FEED_FEATURES).unwrap();
   features.remove("rweb_video_screen_enabled");
   features.remove("responsive_web_enhance_cards_enabled");
   serde_json::Value::Object(features).to_string()
});

fn encode_query_value(raw: &str) -> String {
   form_urlencoded::byte_serialize(raw.as_bytes()).collect()
}

static ENCODED_USER_FIELD_TOGGLES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(USER_FIELD_TOGGLES));
static ENCODED_USER_TWEETS_FIELD_TOGGLES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(USER_TWEETS_FIELD_TOGGLES));
static ENCODED_USER_REPOSTS_FIELD_TOGGLES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(USER_REPOSTS_FIELD_TOGGLES));
static ENCODED_USER_ARTICLES_FIELD_TOGGLES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(USER_ARTICLES_FIELD_TOGGLES));
static ENCODED_TWEET_DETAIL_FIELD_TOGGLES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(TWEET_DETAIL_FIELD_TOGGLES));
static ENCODED_TWEET_RESULTS_TOGGLES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(TWEET_RESULTS_TOGGLES));

static ENCODED_GQL_FEATURES: LazyLock<String> = LazyLock::new(|| encode_query_value(GQL_FEATURES));
static ENCODED_USER_PROFILE_FEATURES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(&USER_PROFILE_FEATURES));
static ENCODED_PROFILE_FEED_FEATURES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(&PROFILE_FEED_FEATURES));
static ENCODED_BROADCAST_FEATURES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(&BROADCAST_FEATURES));
static ENCODED_USER_REPOSTS_FEATURES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(USER_REPOSTS_FEATURES));
static ENCODED_USER_ORIGINALS_FEATURES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(USER_ORIGINALS_FEATURES));
static ENCODED_EXPLORE_FEATURES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(EXPLORE_FEATURES));
static ENCODED_TWEET_RESULTS_FEATURES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(TWEET_RESULTS_FEATURES));
static ENCODED_LIST_BY_ID_FEATURES: LazyLock<String> =
   LazyLock::new(|| encode_query_value(LIST_BY_ID_FEATURES));

/// Percent-encoded query value for `fieldToggles`, reusing pre-encoded strings
/// for all compile-time constants.
pub fn encoded_field_toggles(raw: &str) -> Cow<'static, str> {
   match raw {
      USER_FIELD_TOGGLES => Cow::Borrowed(ENCODED_USER_FIELD_TOGGLES.as_str()),
      USER_TWEETS_FIELD_TOGGLES => Cow::Borrowed(ENCODED_USER_TWEETS_FIELD_TOGGLES.as_str()),
      USER_REPOSTS_FIELD_TOGGLES => Cow::Borrowed(ENCODED_USER_REPOSTS_FIELD_TOGGLES.as_str()),
      USER_ARTICLES_FIELD_TOGGLES => Cow::Borrowed(ENCODED_USER_ARTICLES_FIELD_TOGGLES.as_str()),
      TWEET_DETAIL_FIELD_TOGGLES => Cow::Borrowed(ENCODED_TWEET_DETAIL_FIELD_TOGGLES.as_str()),
      TWEET_RESULTS_TOGGLES => Cow::Borrowed(ENCODED_TWEET_RESULTS_TOGGLES.as_str()),
      _ => Cow::Owned(encode_query_value(raw)),
   }
}

/// Percent-encoded query value for compiled `features`, reusing pre-encoded
/// strings for all known static feature sets.
pub fn encoded_features(raw: &str) -> Cow<'static, str> {
   match raw {
      "{}" => Cow::Borrowed("%7B%7D"),
      GQL_FEATURES => Cow::Borrowed(ENCODED_GQL_FEATURES.as_str()),
      USER_REPOSTS_FEATURES => Cow::Borrowed(ENCODED_USER_REPOSTS_FEATURES.as_str()),
      USER_ORIGINALS_FEATURES => Cow::Borrowed(ENCODED_USER_ORIGINALS_FEATURES.as_str()),
      EXPLORE_FEATURES => Cow::Borrowed(ENCODED_EXPLORE_FEATURES.as_str()),
      TWEET_RESULTS_FEATURES => Cow::Borrowed(ENCODED_TWEET_RESULTS_FEATURES.as_str()),
      LIST_BY_ID_FEATURES => Cow::Borrowed(ENCODED_LIST_BY_ID_FEATURES.as_str()),
      _ if raw == USER_PROFILE_FEATURES.as_str() => Cow::Borrowed(&ENCODED_USER_PROFILE_FEATURES),
      _ if raw == PROFILE_FEED_FEATURES.as_str() => Cow::Borrowed(&ENCODED_PROFILE_FEED_FEATURES),
      _ if raw == BROADCAST_FEATURES.as_str() => Cow::Borrowed(&ENCODED_BROADCAST_FEATURES),
      _ => Cow::Owned(encode_query_value(raw)),
   }
}

// ── Helper ──────────────────────────────────────────────────────────────

/// Serialize a JSON value to string, stripping null fields (for optional
/// cursor).
fn vars(mut value: serde_json::Value) -> String {
   if let Some(obj) = value.as_object_mut() {
      obj.retain(|_, val| !val.is_null());
   }
   value.to_string()
}

// ── Builder functions ───────────────────────────────────────────────────

/// `TweetDetail`'s variables as X's web client writes them: these names, in
/// this order.
///
/// The order is on the wire, in the request URL, and `json!` sorts keys by
/// name. Until 2026-12-16 this went out sorted, and with `withRuxInjections`
/// where the web client has always written `with_rux_injections`: a
/// variable no browser sends, on the query sent most. All nine `TweetDetail`
/// requests of a Chrome session recorded that day have these keys in this
/// order, `cursor` only on the pages after the first. X answered both
/// shapes the same, entry for entry, when they were sent in turn.
///
/// Two values are not the browser's, on purpose: it asks for promoted posts,
/// which a reader here is not shown, and names the page the reader came
/// from, with that page's `controller_data` where it has any.
#[derive(Serialize)]
struct TweetDetailVars<'a> {
   #[serde(rename = "focalTweetId")]
   focal_tweet_id: &'a str,
   /// Left out of the first page, as the web client leaves it out.
   #[serde(skip_serializing_if = "Option::is_none")]
   cursor: Option<&'a str>,
   referrer: &'static str,
   with_rux_injections: bool,
   #[serde(rename = "rankingMode")]
   ranking_mode: &'a str,
   #[serde(rename = "includePromotedContent")]
   include_promoted_content: bool,
   #[serde(rename = "withCommunity")]
   with_community: bool,
   #[serde(rename = "withQuickPromoteEligibilityTweetFields")]
   with_quick_promote_eligibility_tweet_fields: bool,
   #[serde(rename = "withBirdwatchNotes")]
   with_birdwatch_notes: bool,
   #[serde(rename = "withVoice")]
   with_voice: bool,
}

pub fn tweet_detail_vars(focal_tweet_id: &str, cursor: Option<&str>, ranking_mode: &str) -> String {
   let variables = TweetDetailVars {
      focal_tweet_id,
      cursor,
      referrer: "profile",
      with_rux_injections: false,
      ranking_mode,
      include_promoted_content: false,
      with_community: true,
      with_quick_promote_eligibility_tweet_fields: true,
      with_birdwatch_notes: true,
      with_voice: true,
   };
   serde_json::to_string(&variables).expect("strings and flags always serialize")
}

pub fn user_tweets_vars(user_id: &str, cursor: Option<&str>) -> String {
   user_tweets_sorted_vars(user_id, cursor, false)
}

/// `UserTweets`, with Popular sort when requested.
pub fn user_tweets_sorted_vars(user_id: &str, cursor: Option<&str>, popular: bool) -> String {
   let mut value = json!({
      "userId": user_id, "cursor": cursor, "count": 20,
      "includePromotedContent": false,
      "withQuickPromoteEligibilityTweetFields": true, "withVoice": true,
   });
   if popular {
      value["sortByMostLiked"] = json!(true);
   }
   vars(value)
}

/// Original posts (`UserOriginalsTimeline`), as Chrome sends them on a profile.
/// The first page leaves `cursor` out; a later page puts it after `count`.
pub fn user_originals_vars(user_id: &str, cursor: Option<&str>, popular: bool) -> String {
   let mut value = json!({ "userId": user_id, "count": 20 });
   if let Some(cursor) = cursor {
      value["cursor"] = json!(cursor);
   }
   value["includePromotedContent"] = json!(true);
   value["withQuickPromoteEligibilityTweetFields"] = json!(true);
   value["withVoice"] = json!(true);
   if popular {
      value["sortByMostLiked"] = json!(true);
   }
   vars(value)
}

/// Highlighted posts. `sortByMostLiked` is the Popular item in the same menu.
pub fn user_highlights_vars(user_id: &str, cursor: Option<&str>, popular: bool) -> String {
   let mut value = json!({
      "userId": user_id, "cursor": cursor, "count": 20,
      "includePromotedContent": true, "withVoice": true,
   });
   if popular {
      value["sortByMostLiked"] = json!(true);
   }
   vars(value)
}

pub fn user_reposts_vars(user_id: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "userId": user_id, "cursor": cursor, "count": 20,
      "includePromotedContent": true, "withVoice": true,
   }))
}

/// As Chrome sent them from a profile's Articles tab.
pub fn user_articles_vars(user_id: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "userId": user_id, "cursor": cursor, "count": 20,
      "includePromotedContent": true, "withVoice": true,
   }))
}

/// The web Media filters, including `UserLiveTimeline`, use `userId`, not
/// the `rest_id` of the ordinary `MediaTimelineV2` feed.
pub fn user_media_vars(user_id: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "userId": user_id, "cursor": cursor, "count": 20,
      "includePromotedContent": false, "withClientEventToken": false,
      "withBirdwatchNotes": false, "withVoice": true,
   }))
}

pub fn user_media_v2_vars(user_id: &str, cursor: Option<&str>) -> String {
   vars(json!({ "rest_id": user_id, "cursor": cursor, "count": 20 }))
}

pub fn user_tweets_and_replies_v2_vars(user_id: &str, cursor: Option<&str>) -> String {
   vars(json!({ "rest_id": user_id, "cursor": cursor, "count": 20 }))
}

/// As Chrome sent them with `UserByScreenName` on a profile page.
pub fn user_by_screen_name_vars(screen_name: &str) -> String {
   vars(json!({ "screen_name": screen_name, "withGrokTranslatedBio": true }))
}

pub fn about_account_vars(screen_name: &str) -> String {
   vars(json!({ "screenName": screen_name }))
}

pub fn user_by_id_vars(rest_id: &str) -> String {
   json!({ "rest_id": rest_id }).to_string()
}

pub fn profile_spotlights_vars(screen_name: &str) -> String {
   json!({ "screen_name": screen_name }).to_string()
}

pub fn sidebar_user_recommendations_vars(profile_user_id: &str) -> String {
   json!({ "profileUserId": profile_user_id }).to_string()
}

pub fn user_replies_vars(user_id: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "userId": user_id,
      "cursor": cursor,
      "count": 20,
      "includePromotedContent": true,
      "withCommunity": true,
      "withVoice": true,
   }))
}

pub fn list_members_vars(list_id: &str, cursor: Option<&str>) -> String {
   list_members_vars_count(list_id, cursor, 20)
}

pub fn list_members_vars_count(list_id: &str, cursor: Option<&str>, count: u32) -> String {
   vars(json!({ "listId": list_id, "cursor": cursor, "count": count }))
}

pub fn list_ownerships_vars(user_id: &str, cursor: Option<&str>, count: u32) -> String {
   vars(json!({
      "userId": user_id,
      "count": count,
      "cursor": cursor,
      "isListMemberTargetUserId": "0",
   }))
}

pub fn list_memberships_vars(user_id: &str, cursor: Option<&str>, count: u32) -> String {
   vars(json!({
      "userId": user_id,
      "count": count,
      "cursor": cursor,
   }))
}

pub fn list_by_slug_vars(screen_name: &str, list_slug: &str) -> String {
   json!({ "screenName": screen_name, "listSlug": list_slug }).to_string()
}

pub fn tweet_edit_history_vars(tweet_id: &str) -> String {
   json!({ "tweetId": tweet_id, "withQuickPromoteEligibilityTweetFields": true }).to_string()
}

pub fn retweeters_vars(tweet_id: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "tweetId": tweet_id, "cursor": cursor, "count": 20,
      "includePromotedContent": false,
   }))
}

pub fn audio_space_vars(space_id: &str) -> String {
   json!({
      "id": space_id,
      "isMetatagsQuery": false,
      "withReplays": true,
      "withListeners": true,
   })
   .to_string()
}

pub fn broadcast_show_url(broadcast_id: &str) -> String {
   format!("https://x.com{BROADCAST_SHOW_PATH}?ids={broadcast_id}&include_events=false")
}

pub fn broadcast_vars(broadcast_id: &str) -> String {
   json!({ "id": broadcast_id }).to_string()
}

#[derive(Clone, Copy)]
pub enum StreamKind {
   Broadcast,
   Space,
}

/// Both players read the same resource. The broadcast player requests the
/// web rendition; Spaces keep their existing audio request.
pub fn live_stream_url(media_key: &str, kind: StreamKind) -> String {
   let query = match kind {
      StreamKind::Broadcast => "?client=web&use_syndication_guest_id=false&cookie_set_host=x.com",
      StreamKind::Space => "",
   };
   format!("https://x.com{LIVE_VIDEO_STREAM_PATH}{media_key}{query}")
}

pub fn community_vars(community_id: &str) -> String {
   vars(json!({ "communityId": community_id }))
}

pub fn following_vars(user_id: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "userId": user_id,
      "count": 20,
      "includePromotedContent": false,
      "withGrokTranslatedBio": false,
      "cursor": cursor,
   }))
}

/// `friends/ids`, `friends/list`, and `followers/list`. `cursor` is the
/// previous `next_cursor_str`. Ids are strings so a snowflake is not rounded.
pub fn rest_graph_url(path: &str, user_id: &str, cursor: Option<&str>, count: u32) -> String {
   let mut url = format!(
      "https://x.com{path}?user_id={user_id}&count={count}&skip_status=true&include_user_entities=false&stringify_ids=true"
   );
   if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
      url.push_str("&cursor=");
      url.push_str(
         &percent_encoding::utf8_percent_encode(cursor, percent_encoding::NON_ALPHANUMERIC)
            .to_string(),
      );
   }
   url
}

pub fn community_tweets_vars(
   community_id: &str,
   cursor: Option<&str>,
   ranking_mode: &str,
) -> String {
   vars(json!({
      "communityId": community_id,
      "cursor": cursor,
      "count": 20,
      "displayLocation": "Community",
      "rankingMode": ranking_mode,
      "withCommunity": true,
   }))
}

pub fn community_media_vars(community_id: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "communityId": community_id,
      "cursor": cursor,
      "count": 20,
      "withCommunity": true,
   }))
}

/// Posts under one hashtag of a community. `hashtag` is sent without its `#`.
pub fn community_hashtag_vars(community_id: &str, hashtag: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "communityId": community_id,
      "cursor": cursor,
      "count": 20,
      "hashtags": [hashtag],
      "withCommunity": true,
   }))
}

/// One page of a community's members or moderators. The query declares
/// `cursor`, so the first page sends it as `null` instead of leaving it out.
pub fn community_slice_vars(community_id: &str, cursor: Option<&str>) -> String {
   json!({ "communityId": community_id, "cursor": cursor }).to_string()
}

/// Prefix of every Explore tab id in the Chrome capture:
/// `Timeline:` plus the fixed bytes that precede the tab name.
const EXPLORE_TIMELINE_MARK: &[u8] = b"Timeline:\x0c\x00\xb6\x0b\x00\x01\x00\x00\x00";

/// `ExplorePage` always sends `cursor`, empty on the first page.
pub fn nfl_game_vars(game_id: &str) -> String {
   json!({ "includeRecentGames": false, "rest_id": game_id }).to_string()
}

pub fn sports_game_top_vars(game_id: &str) -> String {
   json!({ "gameId": game_id, "count": 20 }).to_string()
}

pub fn tweets_by_ids_vars(ids: &[String]) -> String {
   json!({
      "tweetIds": ids,
      "includePromotedContent": true,
      "withBirdwatchNotes": true,
      "withVoice": true,
      "withCommunity": true,
   })
   .to_string()
}

/// The schedule window Chrome sent while the Highlights page was open.
pub fn ai_trend_vars(trend_id: &str) -> String {
   json!({
      "trendId": trend_id,
      "includePromotedContent": false,
      "withBirdwatchNotes": false,
      "withVoice": false,
      "withCommunity": false,
   })
   .to_string()
}

pub fn nfl_schedule_vars() -> String {
   json!({
      "start_time": "1785556800000",
      "end_time": "1803877200000",
   })
   .to_string()
}

pub fn explore_page_vars(cursor: Option<&str>) -> String {
   json!({ "cursor": cursor.unwrap_or("") }).to_string()
}

/// Variables for one Explore tab. The cursor is omitted on the first page,
/// matching the capture.
pub fn generic_timeline_vars(timeline_id: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "timelineId": timeline_id,
      "count": 20,
      "cursor": cursor,
      "withQuickPromoteEligibilityTweetFields": true,
   }))
}

/// A page of a topic's timeline ([`super::android::HOME_KEY`]).
pub fn section_vars(tag: &str, cursor: Option<&str>) -> String {
   vars(json!({ "tag": tag, "cursor": cursor }))
}

/// Base64 timeline id for an Explore tab name (`trending`, `highlights`,
/// `for_you`). The shape is the one Chrome sent for each `/explore/tabs/` page.
pub fn explore_timeline_id(name: &str) -> Option<String> {
   if name.is_empty() || name.len() > 40 || !name.is_ascii() {
      return None;
   }
   let mut raw = Vec::with_capacity(EXPLORE_TIMELINE_MARK.len() + name.len() + 3);
   raw.extend_from_slice(EXPLORE_TIMELINE_MARK);
   let Ok(len) = u8::try_from(name.len()) else {
      return None;
   };
   raw.push(len);
   raw.extend_from_slice(name.as_bytes());
   raw.extend_from_slice(&[0, 0]);
   Some(BASE64.encode(&raw))
}

pub fn explore_timeline_name(id: &str) -> Option<String> {
   let raw = BASE64.decode(id.as_bytes()).ok()?;
   let rest = raw.strip_prefix(EXPLORE_TIMELINE_MARK)?;
   let (len, rest) = rest.split_first()?;
   let len = usize::from(*len);
   if rest.len() != len + 2 || rest.get(len..)? != [0, 0] {
      return None;
   }
   let name = str::from_utf8(rest.get(..len)?).ok()?;
   Some(name.to_owned())
}

/// `SearchTimeline`'s variables, in the order the web client writes them.
///
/// The order is on the wire: the variables go out as written, in the request
/// URL. `json!` sorts keys by name, which put `count` first where every
/// search in the Chrome recordings starts with `rawQuery` (74 of 74).
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchTimelineVars<'a> {
   raw_query:                                   &'a str,
   count:                                       u32,
   /// Left out of the first page, as the web client leaves it out.
   #[serde(skip_serializing_if = "Option::is_none")]
   cursor:                                      Option<&'a str>,
   query_source:                                &'static str,
   product:                                     &'a str,
   with_grok_translated_bio:                    bool,
   with_quick_promote_eligibility_tweet_fields: bool,
}

pub fn search_vars(raw_query: &str, cursor: Option<&str>, product: &str) -> String {
   // Chrome asks X for translated bios on the Top and People tabs and on no
   // other. In the search recordings every Top and People request sends
   // `true` (15 of 15 and 11 of 11) and every Latest, Media and Lists request
   // sends `false` (34, 8 and 6), so anything else is a shape no browser
   // produces.
   let variables = SearchTimelineVars {
      raw_query,
      count: 20,
      cursor,
      query_source: "typed_query",
      product,
      with_grok_translated_bio: matches!(product, "Top" | "People"),
      with_quick_promote_eligibility_tweet_fields: false,
   };
   serde_json::to_string(&variables).expect("strings, a number and flags always serialize")
}

/// Characters the search page's URL carries unescaped in `q=`.
///
/// The web client writes the query with `encodeURIComponent`, and the
/// browser's URL then escapes the one character of those it does not allow in
/// a query, the apostrophe: a search that has one is sent from a page whose
/// `q=` carries `%27` in the Chrome recordings.
const SEARCH_PAGE_QUERY: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
   .remove(b'-')
   .remove(b'_')
   .remove(b'.')
   .remove(b'!')
   .remove(b'~')
   .remove(b'*')
   .remove(b'(')
   .remove(b')');

#[derive(Deserialize)]
struct SearchRefVars<'a> {
   #[serde(borrow, rename = "rawQuery")]
   raw_query: Option<Cow<'a, str>>,
   #[serde(borrow)]
   product:   Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct ExploreRefVars<'a> {
   #[serde(borrow, rename = "timelineId")]
   timeline_id: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct TrendRefVars<'a> {
   #[serde(borrow, rename = "trendId")]
   trend_id: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct GameRefVars<'a> {
   #[serde(borrow)]
   rest_id: Option<Cow<'a, str>>,
   #[serde(borrow, rename = "gameId")]
   game_id: Option<Cow<'a, str>>,
}

/// The search page a `SearchTimeline` call is made from, which Chrome sends
/// as its referer. Other operations keep the client's default referer.
pub fn search_referer(endpoint: &str, variables: &str) -> Option<String> {
   if !endpoint.ends_with("/SearchTimeline") {
      return None;
   }
   let parsed: SearchRefVars<'_> = serde_json::from_str(variables).ok()?;
   let query = parsed.raw_query.as_deref()?;
   let tab = match parsed.product.as_deref()? {
      "Latest" => "&f=live",
      "People" => "&f=user",
      "Media" => "&f=media",
      "Lists" => "&f=list",
      _ => "",
   };
   Some(format!(
      "https://x.com/search?q={}&src=typed_query{tab}",
      percent_encoding::utf8_percent_encode(query, SEARCH_PAGE_QUERY)
   ))
}

/// The Explore page a tab request is made from. Chrome sends `/explore` for
/// the home of Explore and `/explore/tabs/{name}` for every other tab.
pub fn explore_referer(endpoint: &str, variables: &str) -> Option<String> {
   if endpoint.ends_with("/ExplorePage") {
      return Some("https://x.com/explore".to_owned());
   }
   if !endpoint.ends_with("/GenericTimelineById") {
      return None;
   }
   let parsed: ExploreRefVars<'_> = serde_json::from_str(variables).ok()?;
   let id = parsed.timeline_id.as_deref()?;
   let name = explore_timeline_name(id)?;
   if name == "for_you" {
      Some("https://x.com/explore".to_owned())
   } else {
      Some(format!("https://x.com/explore/tabs/{name}"))
   }
}

/// Referer for a trending story. Chrome calls `AiTrendByRestId` from
/// `/i/trending/{id}`.
pub fn trend_referer(endpoint: &str, variables: &str) -> Option<String> {
   if !endpoint.ends_with("/AiTrendByRestId") {
      return None;
   }
   let parsed: TrendRefVars<'_> = serde_json::from_str(variables).ok()?;
   let id = parsed.trend_id.as_deref()?;
   Some(format!("https://x.com/i/trending/{id}"))
}

/// Referer for the NFL game APIs, which Chrome calls from the Highlights page.
pub fn game_referer(endpoint: &str, variables: &str) -> Option<String> {
   let game_call = endpoint.ends_with("/NFLGameHydrate")
      || endpoint.ends_with("/SportsGameTopTimeline")
      || endpoint.ends_with("/TweetResultsByRestIds")
      || endpoint.ends_with("/NFLSchedule");
   if !game_call {
      return None;
   }
   let parsed: GameRefVars<'_> = serde_json::from_str(variables).ok()?;
   let id = parsed
      .rest_id
      .as_deref()
      .or(parsed.game_id.as_deref())
      .unwrap_or("2055084502741811200");
   Some(format!("https://x.com/i/nfl/game/{id}?page=highlights"))
}

/// Variables for the web client's Lists tab. `querySource` is `typed_query`
/// on this query id, and the cursor is omitted on the first page.
pub fn search_list_vars(raw_query: &str, cursor: Option<&str>) -> String {
   search_vars(raw_query, cursor, "Lists")
}

pub fn search_list_vars_count(raw_query: &str, cursor: Option<&str>, count: u32) -> String {
   let variables = SearchTimelineVars {
      raw_query,
      count,
      cursor,
      query_source: "typed_query",
      product: "Lists",
      with_grok_translated_bio: false,
      with_quick_promote_eligibility_tweet_fields: false,
   };
   serde_json::to_string(&variables).expect("strings, a number and flags always serialize")
}

/// Variables for the global community post search fallback. Not taken from a
/// capture: it sends the core search fields (the cursor is dropped on the
/// first page by [`vars`]).
pub fn global_communities_search_vars(raw_query: &str, cursor: Option<&str>) -> String {
   vars(json!({
      "rawQuery": raw_query,
      "count": 20,
      "cursor": cursor,
      "querySource": "typed_query",
   }))
}

pub fn list_by_id_vars(list_id: &str) -> String {
   json!({ "listId": list_id }).to_string()
}

pub fn list_timeline_vars(list_id: &str, cursor: Option<&str>) -> String {
   vars(json!({ "listId": list_id, "cursor": cursor, "count": 20 }))
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn broadcast_requests_match_the_web_player() {
      assert_eq!(
         broadcast_vars("2rJRYjqaenZgAn"),
         r#"{"id":"2rJRYjqaenZgAn"}"#
      );
      assert_eq!(
         live_stream_url("13_42", StreamKind::Broadcast),
         "https://x.com/i/api/1.1/live_video_stream/status/13_42?client=web&use_syndication_guest_id=false&cookie_set_host=x.com"
      );
      assert_eq!(
         live_stream_url("28_42", StreamKind::Space),
         "https://x.com/i/api/1.1/live_video_stream/status/28_42"
      );
   }

   #[test]
   fn highlights_and_livestreams_match_the_profile_capture() {
      let first: serde_json::Value =
         serde_json::from_str(&user_highlights_vars("42", None, false)).unwrap();
      assert_eq!(
         first,
         json!({
            "userId":"42", "count":20, "includePromotedContent":true, "withVoice":true
         })
      );
      let popular: serde_json::Value =
         serde_json::from_str(&user_highlights_vars("42", Some("next"), true)).unwrap();
      assert_eq!(popular["sortByMostLiked"], true);
      assert_eq!(popular["cursor"], "next");

      let live: serde_json::Value = serde_json::from_str(&user_media_vars("42", None)).unwrap();
      assert_eq!(
         live,
         json!({
            "userId":"42", "count":20, "includePromotedContent":false,
            "withClientEventToken":false, "withBirdwatchNotes":false, "withVoice":true
         })
      );
      let page: serde_json::Value =
         serde_json::from_str(&user_media_vars("42", Some("next"))).unwrap();
      assert_eq!(page["cursor"], "next");
      let profile: serde_json::Value = serde_json::from_str(&USER_PROFILE_FEATURES).unwrap();
      assert_eq!(profile["highlights_tweets_tab_ui_enabled"], true);
   }

   #[test]
   fn search_vars_match_the_chrome_capture() {
      let first: serde_json::Value =
         serde_json::from_str(&search_vars("test", None, "Latest")).unwrap();
      assert_eq!(first["rawQuery"], "test");
      assert_eq!(first["count"], 20);
      assert_eq!(first["querySource"], "typed_query");
      assert_eq!(first["product"], "Latest");
      assert_eq!(first["withGrokTranslatedBio"], false);
      assert_eq!(first["withQuickPromoteEligibilityTweetFields"], false);
      assert!(first.get("cursor").is_none());
      assert!(first.get("withDownvotePerspective").is_none());

      // Top and People are the tabs that ask for translated bios, as Chrome
      // does on every page of both and on no page of the others.
      for (product, translated) in [
         ("Top", true),
         ("People", true),
         ("Latest", false),
         ("Media", false),
         ("Lists", false),
      ] {
         let vars: serde_json::Value =
            serde_json::from_str(&search_vars("test", None, product)).unwrap();
         assert_eq!(vars["withGrokTranslatedBio"], translated, "{product}");
         assert_eq!(vars["product"], product);
      }

      let page: serde_json::Value =
         serde_json::from_str(&search_vars("test", Some("CURSOR"), "Media")).unwrap();
      assert_eq!(page["count"], 20);
      assert_eq!(page["cursor"], "CURSOR");
      assert_eq!(page["product"], "Media");
   }

   #[test]
   fn tweet_detail_vars_are_written_as_the_web_client_writes_them() {
      // As Chrome sent them on 2026-12-16, but for the two values this
      // sets its own way: the names and their order.
      assert_eq!(
         tweet_detail_vars("20", None, RANK_RELEVANCE),
         r#"{"focalTweetId":"20","referrer":"profile","with_rux_injections":false,"rankingMode":"Relevance","includePromotedContent":false,"withCommunity":true,"withQuickPromoteEligibilityTweetFields":true,"withBirdwatchNotes":true,"withVoice":true}"#
      );
      // A later page names its cursor second, and nothing else moves.
      assert_eq!(
         tweet_detail_vars("20", Some("DAAC\"x"), "Recency"),
         r#"{"focalTweetId":"20","cursor":"DAAC\"x","referrer":"profile","with_rux_injections":false,"rankingMode":"Recency","includePromotedContent":false,"withCommunity":true,"withQuickPromoteEligibilityTweetFields":true,"withBirdwatchNotes":true,"withVoice":true}"#
      );
      // The name the web client never wrote is gone.
      assert!(!tweet_detail_vars("20", None, RANK_RELEVANCE).contains("withRuxInjections"));
   }

   #[test]
   fn search_vars_are_written_in_the_web_clients_order() {
      // Chrome's own request for "lol" on the Top tab, as captured.
      assert_eq!(
         search_vars("lol", None, "Top"),
         r#"{"rawQuery":"lol","count":20,"querySource":"typed_query","product":"Top","withGrokTranslatedBio":true,"withQuickPromoteEligibilityTweetFields":false}"#
      );
      // A later page carries its cursor after the count.
      assert_eq!(
         search_vars("lol", Some("CURSOR"), "Latest"),
         r#"{"rawQuery":"lol","count":20,"cursor":"CURSOR","querySource":"typed_query","product":"Latest","withGrokTranslatedBio":false,"withQuickPromoteEligibilityTweetFields":false}"#
      );
      assert_eq!(
         search_list_vars("lol", None),
         search_vars("lol", None, "Lists")
      );
   }

   #[test]
   fn search_referer_is_the_search_page() {
      let latest = search_vars("test", None, "Latest");
      assert_eq!(
         search_referer("sWZ1gDRWJeyq091NSuyu8A/SearchTimeline", &latest).as_deref(),
         Some("https://x.com/search?q=test&src=typed_query&f=live")
      );
      let top = search_vars("cats and dogs", None, "Top");
      assert_eq!(
         search_referer("sWZ1gDRWJeyq091NSuyu8A/SearchTimeline", &top).as_deref(),
         Some("https://x.com/search?q=cats%20and%20dogs&src=typed_query")
      );
      assert!(search_referer("x/UserTweets", "{}").is_none());
   }

   #[test]
   fn explore_timeline_ids_match_the_chrome_capture() {
      assert_eq!(
         explore_timeline_id("trending").as_deref(),
         Some("VGltZWxpbmU6DAC2CwABAAAACHRyZW5kaW5nAAA=")
      );
      assert_eq!(
         explore_timeline_id("news").as_deref(),
         Some("VGltZWxpbmU6DAC2CwABAAAABG5ld3MAAA==")
      );
      assert_eq!(
         explore_timeline_id("sports").as_deref(),
         Some("VGltZWxpbmU6DAC2CwABAAAABnNwb3J0cwAA")
      );
      assert_eq!(
         explore_timeline_id("entertainment").as_deref(),
         Some("VGltZWxpbmU6DAC2CwABAAAADWVudGVydGFpbm1lbnQAAA==")
      );
      assert_eq!(
         explore_timeline_id("for_you").as_deref(),
         Some("VGltZWxpbmU6DAC2CwABAAAAB2Zvcl95b3UAAA==")
      );
      assert_eq!(
         explore_timeline_id("highlights").as_deref(),
         Some("VGltZWxpbmU6DAC2CwABAAAACmhpZ2hsaWdodHMAAA==")
      );
      assert_eq!(
         explore_timeline_name("VGltZWxpbmU6DAC2CwABAAAACHRyZW5kaW5nAAA=").as_deref(),
         Some("trending")
      );
      assert!(explore_timeline_id("").is_none());
   }

   #[test]
   fn explore_referer_is_the_explore_page() {
      assert_eq!(
         explore_referer("BMib5Px-wibex8mYlOUhmQ/ExplorePage", r#"{"cursor":""}"#).as_deref(),
         Some("https://x.com/explore")
      );
      let trending = generic_timeline_vars(
         &explore_timeline_id("highlights").expect("highlights id"),
         None,
      );
      assert_eq!(
         explore_referer("cW93hZ3nlNYbYcUROF5r5A/GenericTimelineById", &trending).as_deref(),
         Some("https://x.com/explore/tabs/highlights")
      );
      let first: serde_json::Value = serde_json::from_str(&explore_page_vars(None)).expect("vars");
      assert_eq!(first["cursor"], "");
      let page: serde_json::Value =
         serde_json::from_str(&generic_timeline_vars("ID", Some("CURSOR"))).expect("vars");
      assert_eq!(page["cursor"], "CURSOR");
      assert_eq!(page["count"], 20);
      assert!(
         serde_json::from_str::<serde_json::Value>(&generic_timeline_vars("ID", None))
            .expect("vars")
            .get("cursor")
            .is_none()
      );
   }

   #[test]
   fn referers_handle_escaped_strings_and_game_and_trend_ids() {
      let escaped = search_vars(r#"hello "world""#, None, "Latest");
      assert_eq!(
         search_referer("x/SearchTimeline", &escaped).as_deref(),
         Some("https://x.com/search?q=hello%20%22world%22&src=typed_query&f=live")
      );
      // The browser's URL escapes an apostrophe that `encodeURIComponent`
      // leaves alone.
      let apostrophe = search_vars("it's", None, "Top");
      assert_eq!(
         search_referer("x/SearchTimeline", &apostrophe).as_deref(),
         Some("https://x.com/search?q=it%27s&src=typed_query")
      );
      assert_eq!(
         trend_referer("x/AiTrendByRestId", &ai_trend_vars("12345")).as_deref(),
         Some("https://x.com/i/trending/12345")
      );
      assert_eq!(
         game_referer("x/NFLGameHydrate", &nfl_game_vars("98765")).as_deref(),
         Some("https://x.com/i/nfl/game/98765?page=highlights")
      );
      assert_eq!(
         game_referer("x/SportsGameTopTimeline", &sports_game_top_vars("54321")).as_deref(),
         Some("https://x.com/i/nfl/game/54321?page=highlights")
      );
      assert_eq!(
         game_referer("x/NFLSchedule", &nfl_schedule_vars()).as_deref(),
         Some("https://x.com/i/nfl/game/2055084502741811200?page=highlights")
      );
   }

   #[test]
   fn pre_encoded_toggles_and_features_match_form_urlencoded() {
      for toggles in [
         USER_FIELD_TOGGLES,
         USER_TWEETS_FIELD_TOGGLES,
         USER_REPOSTS_FIELD_TOGGLES,
         USER_ARTICLES_FIELD_TOGGLES,
         TWEET_DETAIL_FIELD_TOGGLES,
         TWEET_RESULTS_TOGGLES,
      ] {
         let encoded = encoded_field_toggles(toggles);
         assert!(matches!(encoded, Cow::Borrowed(_)));
         let mut qs = form_urlencoded::Serializer::new(String::new());
         qs.append_pair("fieldToggles", toggles);
         assert_eq!(format!("fieldToggles={encoded}"), qs.finish());
      }

      for features in [
         "{}",
         GQL_FEATURES,
         &USER_PROFILE_FEATURES,
         &PROFILE_FEED_FEATURES,
         &BROADCAST_FEATURES,
         USER_REPOSTS_FEATURES,
         SEARCH_FEATURES,
         USER_ORIGINALS_FEATURES,
         EXPLORE_FEATURES,
         TWEET_RESULTS_FEATURES,
         LIST_BY_ID_FEATURES,
      ] {
         let encoded = encoded_features(features);
         assert!(matches!(encoded, Cow::Borrowed(_)));
         let mut qs = form_urlencoded::Serializer::new(String::new());
         qs.append_pair("features", features);
         assert_eq!(format!("features={encoded}"), qs.finish());
      }
   }
}

/// Build the Strato translate tweet URL.
pub fn translate_url(tweet_id: &str) -> String {
   format!(
      "{STRATO_URL}/tweetId={tweet_id},destinationLanguage=None,translationSource=Some(Google),\
       feature=None,timeout=None,onlyCached=None/translation/service/translateTweet"
   )
}
