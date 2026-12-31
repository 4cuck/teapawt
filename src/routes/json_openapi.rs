//! OpenAPI description of the search-pass JSON API.

use serde_json::{
   Value,
   json,
};

const TOGGLES: &[&str] = &[
   "f-media",
   "f-images",
   "f-videos",
   "f-native_video",
   "f-links",
   "f-news",
   "f-quote",
   "f-replies",
   "f-spaces",
   "f-verified",
   "f-nativeretweets",
   "e-media",
   "e-images",
   "e-videos",
   "e-native_video",
   "e-links",
   "e-news",
   "e-quote",
   "e-replies",
   "e-spaces",
   "e-nativeretweets",
];

/// OpenAPI 3.1 document for `/api`. `origin` is this instance, with no path.
pub fn document(origin: &str) -> Value {
   let mut doc = json!({
      "openapi": "3.1.0",
      "info": {
         "title": "teapawt API",
         "version": env!("CARGO_PKG_VERSION"),
         "description": "Compact JSON for search, profiles, posts, replies, lists, communities, Explore, trending stories and follow graphs. A Search Pass is required: send the API key or call from a whitelisted address. HTTP reads also accept the paid_search_pass cookie. Empty fields are omitted. IDs are strings. Only /api/search can answer with X's own response using format=raw."
      },
      "servers": [{ "url": origin }],
      "security": [
         { "bearerAuth": [] },
         { "apiKey": [] },
         { "cookieAuth": [] }
      ],
      "paths": {
         "/api/ws": {
            "get": {
               "operationId": "openWebSocket",
               "summary": "Upgrade to a Search Pass WebSocket",
               "description": "Send a Search Pass key in the upgrade headers or connect from a whitelisted IP. No cookies or URL keys. Supports RFC 7692 permessage-deflate compression (server_no_context_takeover; client_no_context_takeover) when negotiated via Sec-WebSocket-Extensions, plus optional per-request compress (gzip, deflate, zstd) returning compressed binary frames. Every data GET has an x-websocket-op. Send a JSON text frame with that op, an optional string request_id, and the GET path and query parameters as top-level strings. count also accepts an integer and tweets accepts ids as an array of strings. Answers contain request_id if sent, status, body (the HTTP JSON) and retry_after in seconds when applicable. During configurable search maintenance, search requires a live key approved for /api/search. IP access alone is insufficient. Admin-only mode pauses WebSocket search for everyone. community_search and all other reads stay open in both search maintenance modes. Global API maintenance disables the socket.",
               "externalDocs": { "url": format!("{origin}/api#websocket") },
               "x-websocket-compression": {
                  "extension": "permessage-deflate",
                  "parameters": ["server_no_context_takeover", "client_no_context_takeover"],
                  "per_message": ["gzip", "deflate", "zstd"]
               },
               "x-websocket-operations": {},
               "security": [{ "bearerAuth": [] }, { "apiKey": [] }],
               "parameters": [],
               "responses": {
                  "101": { "description": "Switching Protocols. Handle control Pings with Pongs and reconnect with backoff if disconnected." },
                  "400": { "$ref": "#/components/responses/Error" },
                  "401": { "$ref": "#/components/responses/Error" },
                  "403": { "$ref": "#/components/responses/Error" },
                  "408": { "$ref": "#/components/responses/Error" },
                  "429": { "$ref": "#/components/responses/Error" },
                  "503": { "$ref": "#/components/responses/Error" }
               }
            }
         },
         "/api/search": {
            "get": operation(
               "searchTimeline",
               "SearchTimeline",
               "Search posts, people, or lists. The same filters as the search page apply. A page has up to 20 results, X's own page size, and there is no count parameter. Continue with meta.cursor. The answer to an identical compact search is reused for up to 5 minutes, or 10 for a cursor page. format=raw always asks X and answers with X's SearchTimeline response instead of this API's JSON. Each page uses one search against the pass's rolling API minute and hour limits, shared across keys, HTTP API, WebSocket, RSS and agents. Browser searches have separate limits. A shared IP limit may also apply across passes on one IPv4 address or IPv6 /64. See /search-pass for usage and upgrades. On 429, wait Retry-After seconds (retry_after on WebSocket). Only local search quota errors contain errors[0].quota.",
               search_parameters(),
               &["PostPage", "AccountPage", "ListPage", "RawSearchTimeline"],
               "Search results. Posts unless f is users or lists. With format=raw, the body X sent, on any f.",
            )
         },
         "/api/lists/{id}/tweets": {
            "get": operation(
               "listLatestTweets",
               "ListLatestTweetsTimeline",
               "Latest posts in a list.",
               with_page(vec![snowflake("id", "List id.")]),
               &["PostPage"],
               "Posts in the list.",
            )
         },
         "/api/communities/{id}/tweets": {
            "get": operation(
               "communityTweets",
               "CommunityTweetsTimeline",
               "Posts in a community. ranking=latest is the default. ranking=top asks for relevance.",
               with_page(vec![
                  snowflake("id", "Community id."),
                  json!({
                     "name": "ranking",
                     "in": "query",
                     "schema": { "type": "string", "enum": ["latest", "top"] },
                     "description": "latest is Recency. top is Relevance."
                  }),
               ]),
               &["PostPage"],
               "Posts in the community.",
            )
         },
         "/api/communities/search": {
            "get": operation(
               "communitySearch",
               "Search community posts only",
               "Opt in to the limited community results used for degraded post search. No local search quota or client budget is charged, even for cursor pages. Stays open to all active Search Pass holders during search maintenance (browser_maintenance and admin_only); global API maintenance, concurrency and upstream limits still apply. Never returns live SearchTimeline results. Use f=latest (default), top or media. Raw, people and list searches are not available here.",
               common_search_parameters(&["latest", "tweets", "top", "media"]),
               &["PostPage"],
               "Community posts in compact form with meta.notice and the applied meta.query.",
            )
         },
         "/api/explore": {
            "get": operation(
               "exploreTabs",
               "List the Explore tabs",
               "Every tab /api/explore/{tab} takes, in the order the Explore page shows them. for-you, trending, news, sports, entertainment and highlights are always listed, and X can add more.",
               vec![],
               &["ExploreTabPage"],
               "The tabs.",
            )
         },
         "/api/explore/{tab}": {
            "get": operation(
               "explore",
               "Trending topics, news and posts by Explore tab",
               "Ordered header, trend and tweet rows. Follow a trend's story_id with /api/trending/{id} when present, or search its query. Only continue when meta.cursor is present. A first page is reused for up to 10 minutes. No search quota is used.",
               with_page(vec![json!({
                  "name": "tab", "in": "path", "required": true,
                  "schema": { "type": "string", "pattern": "^[A-Za-z0-9_-]{1,40}$" },
                  "description": "A tab from /api/explore, such as for-you, trending, news, sports, entertainment or highlights.",
                  "example": "news"
               })]),
               &["ExplorePage"],
               "Explore rows in display order.",
            )
         },
         "/api/timeline": {
            "get": operation(
               "timelineSections",
               "List the timeline sections",
               "Every section /api/timeline/{section} takes, in the order the Timelines page shows them.",
               vec![],
               &["TimelineSectionPage"],
               "The sections.",
            )
         },
         "/api/timeline/{section}": {
            "get": operation(
               "timeline",
               "Posts of one section",
               "Posts X puts in a topic's timeline, such as news, nfl, ai or music. Only continue when meta.cursor is present. A first page is reused for up to 5 minutes. No search quota is used.",
               with_page(vec![json!({
                  "name": "section", "in": "path", "required": true,
                  "schema": { "type": "string", "pattern": "^[A-Za-z0-9-]{1,40}$" },
                  "description": "A section from /api/timeline.",
                  "example": "nfl"
               })]),
               &["PostPage"],
               "The section's posts.",
            )
         },
         "/api/trending/{id}": {
            "get": operation(
               "trending",
               "Trending story and posts",
               "The story and related topics are in story, with compact posts in data. Send meta.cursor as cursor with the same story id for the next page.",
               with_page(vec![json!({
                  "name": "id", "in": "path", "required": true,
                  "schema": { "type": "string", "pattern": "^[0-9]{15,19}$" },
                  "description": "A story_id from Explore or another story's related topics."
               })]),
               &["StoryPage"],
               "A trending story with a page of posts.",
            )
         },
         "/api/users/{username}": {
            "get": operation(
               "userByScreenName",
               "UserByScreenName",
               "One profile, without its posts.",
               vec![username()],
               &["AccountEnvelope"],
               "The profile.",
            )
         },
         "/api/users/id/{id}": {
            "get": operation(
               "userByRestId",
               "UserByRestId",
               "One profile looked up by numeric id.",
               vec![snowflake("id", "User id.")],
               &["AccountEnvelope"],
               "The profile.",
            )
         },
         "/api/users/{username}/tweets": {
            "get": operation(
               "userTweets",
               "User tweets",
               "Original posts from one account. Use /api/users/{username}/reposts for reposts.",
               with_page(vec![username()]),
               &["PostPage"],
               "The account's posts.",
            )
         },
         "/api/users/{username}/with_replies": {
            "get": operation(
               "userWithReplies",
               "User posts and replies",
               "Posts and replies from one account. Pass meta.cursor back unchanged.",
               with_page(vec![username()]),
               &["PostPage"],
               "The account's posts and replies.",
            )
         },
         "/api/users/{username}/reposts": {
            "get": operation(
               "userReposts",
               "User reposts",
               "Reposts from one account, ordered from newest repost to oldest. Each post is the original post plus reposted_by, repost_id and reposted_at when tweet.fields includes repost (the default). Pass meta.cursor back unchanged.",
               with_page(vec![username()]),
               &["PostPage"],
               "The account's reposts.",
            )
         },
         "/api/users/{username}/about": {
            "get": operation(
               "aboutAccount",
               "AboutAccountQuery",
               "Where X says the account is based, and the connection source.",
               vec![username()],
               &["AboutEnvelope"],
               "About this account. Fields are omitted when X did not send them.",
            )
         },
         "/api/users/{username}/recommendations": {
            "get": operation(
               "recommendations",
               "Recommended accounts",
               "Accounts suggested alongside this profile. This result is not paginated.",
               vec![username(), json!({ "$ref": "#/components/parameters/UserFields" })],
               &["AccountPage"],
               "Recommended profiles.",
            )
         },
         "/api/users/{username}/following": {
            "get": operation(
               "following",
               "Following",
               "Accounts this user follows, as profiles.",
               with_page(vec![username()]),
               &["AccountPage"],
               "Accounts they follow.",
            )
         },
         "/api/users/{username}/following/ids": {
            "get": operation(
               "friendIds",
               "1.1/friends/ids",
               "Ids of accounts this user follows. count defaults to 5000 and cannot exceed 5000.",
               with_count(with_page(vec![username()]), 5000),
               &["IdPage"],
               "Followed account ids.",
            )
         },
         "/api/users/{username}/friends": {
            "get": operation(
               "friendsList",
               "1.1/friends/list",
               "Accounts this user follows. count defaults to 20 and cannot exceed 200.",
               with_count(with_page(vec![username()]), 200),
               &["AccountPage"],
               "Accounts they follow.",
            )
         },
         "/api/users/{username}/followers": {
            "get": operation(
               "followersList",
               "1.1/followers/list",
               "Accounts that follow this user. count defaults to 20 and cannot exceed 200.",
               with_count(with_page(vec![username()]), 200),
               &["AccountPage"],
               "Accounts that follow them.",
            )
         },
         "/api/tweets/{id}": {
            "get": operation(
               "tweetDetail",
               "TweetDetail",
               "Only the focal post. Use /api/tweets/{id}/replies for its replies.",
               with_fields(vec![snowflake("id", "Post id.")]),
               &["PostEnvelope"],
               "The post.",
            )
         },
         "/api/tweets/{id}/replies": {
            "get": operation(
               "tweetReplies",
               "Replies to a post",
               "Ranked reply chains as a flat page, including nested replies but not the focal post, its ancestors or its thread continuation. Use in_reply_to_status_id for the parent. Pass meta.cursor back unchanged with the same ranking to continue.",
               with_page(vec![
                  snowflake("id", "Focal post id."),
                  json!({
                     "name": "ranking",
                     "in": "query",
                     "schema": { "type": "string", "enum": ["relevance", "recency", "likes"], "default": "relevance" }
                  }),
               ]),
               &["PostPage"],
               "One page of replies.",
            )
         },
         "/api/tweets": {
            "get": operation(
               "tweetsByIds",
               "TweetResultsByRestIds",
               "Up to 100 posts by id.",
               with_fields(vec![json!({
                  "name": "ids",
                  "in": "query",
                  "required": true,
                  "schema": { "type": "string" },
                  "description": "Comma-separated post ids.",
                  "example": "20,21"
               })]),
               &["PostPage"],
               "The posts, in the requested order when X returned them.",
            )
         },
         "/api/tweets/{id}/retweeters": {
            "get": operation(
               "retweeters",
               "Retweeters",
               "Accounts that reposted a post.",
               with_page(vec![snowflake("id", "Post id.")]),
               &["AccountPage"],
               "Accounts that reposted it.",
            )
         }
      },
      "components": components(),
   });
   insert_list_paths(doc["paths"].as_object_mut().expect("paths object"));
   // OpenAPI describes the upgrade, not the message protocol. Link each
   // socket command to the GET that defines its parameters and answer.
   for (op, path) in super::api_read_paths() {
      doc["paths"]["/api/ws"]["get"]["x-websocket-operations"][op] = Value::from(path);
      doc["paths"][path]["get"]["x-websocket-op"] = Value::from(op);
   }
   doc
}

fn insert_list_paths(paths: &mut serde_json::Map<String, Value>) {
   paths.insert(
      "/api/lists/search".into(),
      json!({
         "get": operation(
            "listSearch",
            "Search public lists",
            "Search public lists by keyword using X's Android SearchTimelineQuery (timeline_type=Lists). Works on suspended view accounts and does not consume Search Pass tweet-search quota. count accepts 1..=100 (default 20; X returns up to ~99 per page). Continue with meta.cursor.",
            with_count(vec![
               json!({
                  "name": "q",
                  "in": "query",
                  "required": true,
                  "schema": { "type": "string", "maxLength": 512 },
                  "description": "Keyword query. At most 512 characters."
               }),
               json!({ "$ref": "#/components/parameters/Cursor" }),
            ], 100),
            &["ListPage"],
            "Public lists matching q.",
         )
      }),
   );
   paths.insert(
      "/api/lists/id/{id}".into(),
      json!({
         "get": operation(
            "listById",
            "ListByRestId",
            "Metadata for one list by numeric id, including member_count, subscriber_count, created_at, is_private, and owner metadata. No search quota is used.",
            vec![snowflake("id", "List id.")],
            &["ListEnvelope"],
            "The list.",
         )
      }),
   );
   paths.insert(
      "/api/lists/by_slug/{username}/{slug}".into(),
      json!({
         "get": operation(
            "listBySlug",
            "ListBySlug",
            "Metadata for one list by owner username and slug. No search quota is used.",
            vec![
               username(),
               json!({
                  "name": "slug",
                  "in": "path",
                  "required": true,
                  "schema": { "type": "string", "pattern": "^[A-Za-z0-9_-]{1,100}$" },
                  "description": "List slug."
               }),
            ],
            &["ListEnvelope"],
            "The list.",
         )
      }),
   );
   paths.insert(
      "/api/lists/{id}/members".into(),
      json!({
         "get": operation(
            "listMembers",
            "ListMembers",
            "Users inside a list. count accepts 1..=100 (default 20). Continue with meta.cursor. No search quota is used.",
            with_count(with_page(vec![snowflake("id", "List id.")]), 100),
            &["AccountPage"],
            "Members of the list.",
         )
      }),
   );
   paths.insert(
      "/api/users/{username}/lists".into(),
      json!({
         "get": operation(
            "userLists",
            "ListOwnerships",
            "Public lists created/owned by a user. count accepts 1..=100 (default 20). Continue with meta.cursor. No search quota is used.",
            with_count(vec![
               username(),
               json!({ "$ref": "#/components/parameters/Cursor" }),
            ], 100),
            &["ListPage"],
            "Lists owned by the user.",
         )
      }),
   );
   paths.insert(
      "/api/users/id/{id}/lists".into(),
      json!({
         "get": operation(
            "userListsById",
            "ListOwnerships by user id",
            "Public lists created/owned by a numeric user id. count accepts 1..=100 (default 20). Continue with meta.cursor. No search quota is used.",
            with_count(vec![
               snowflake("id", "User id."),
               json!({ "$ref": "#/components/parameters/Cursor" }),
            ], 100),
            &["ListPage"],
            "Lists owned by the user.",
         )
      }),
   );
   paths.insert(
      "/api/users/{username}/list_memberships".into(),
      json!({
         "get": operation(
            "listMemberships",
            "ListMemberships",
            "Public lists a user is a member of. Note: X does not expose another user's private followed/subscribed lists publicly. count accepts 1..=100 (default 20). Continue with meta.cursor. No search quota is used.",
            with_count(vec![
               username(),
               json!({ "$ref": "#/components/parameters/Cursor" }),
            ], 100),
            &["ListPage"],
            "Lists the user is a member of.",
         )
      }),
   );
   paths.insert(
      "/api/users/id/{id}/list_memberships".into(),
      json!({
         "get": operation(
            "listMembershipsById",
            "ListMemberships by user id",
            "Public lists a numeric user id is a member of. count accepts 1..=100 (default 20). Continue with meta.cursor. No search quota is used.",
            with_count(vec![
               snowflake("id", "User id."),
               json!({ "$ref": "#/components/parameters/Cursor" }),
            ], 100),
            &["ListPage"],
            "Lists the user is a member of.",
         )
      }),
   );
}

fn operation(
   id: &str,
   summary: &str,
   description: &str,
   parameters: Vec<Value>,
   schemas: &[&str],
   ok: &str,
) -> Value {
   let schema = if schemas.len() == 1 {
      json!({ "$ref": format!("#/components/schemas/{}", schemas[0]) })
   } else {
      json!({
         "oneOf": schemas.iter().map(|name| json!({ "$ref": format!("#/components/schemas/{name}") })).collect::<Vec<_>>()
      })
   };
   json!({
      "operationId": id,
      "summary": summary,
      "description": description,
      "parameters": parameters,
      "responses": {
         "200": {
            "description": ok,
            "content": { "application/json": { "schema": schema } }
         },
         "400": { "$ref": "#/components/responses/Error" },
         "401": { "$ref": "#/components/responses/Error" },
         "403": { "$ref": "#/components/responses/Error" },
         "404": { "$ref": "#/components/responses/Error" },
         "408": { "$ref": "#/components/responses/Error" },
         "429": { "$ref": "#/components/responses/Error" },
         "500": { "$ref": "#/components/responses/Error" },
         "503": { "$ref": "#/components/responses/Error" }
      }
   })
}

fn username() -> Value {
   json!({
      "name": "username",
      "in": "path",
      "required": true,
      "schema": { "type": "string", "pattern": "^@?[A-Za-z0-9_]{1,15}$" },
      "description": "X handle. A leading @ is accepted."
   })
}

fn snowflake(name: &str, description: &str) -> Value {
   json!({
      "name": name,
      "in": "path",
      "required": true,
      "schema": { "type": "string", "pattern": "^[0-9]{1,19}$" },
      "description": description
   })
}

fn with_fields(mut parameters: Vec<Value>) -> Vec<Value> {
   parameters.push(json!({ "$ref": "#/components/parameters/TweetFields" }));
   parameters.push(json!({ "$ref": "#/components/parameters/UserFields" }));
   parameters
}

fn with_page(parameters: Vec<Value>) -> Vec<Value> {
   let mut parameters = with_fields(parameters);
   parameters.push(json!({ "$ref": "#/components/parameters/Cursor" }));
   parameters
}

fn with_count(mut parameters: Vec<Value>, maximum: u32) -> Vec<Value> {
   parameters.push(json!({
      "name": "count",
      "in": "query",
      "schema": { "type": "integer", "minimum": 1, "maximum": maximum }
   }));
   parameters
}

fn common_search_parameters(tabs: &[&str]) -> Vec<Value> {
   let mut parameters = vec![
      json!({
         "name": "q",
         "in": "query",
         "schema": { "type": "string", "maxLength": 512 },
         "description": "Search text. X search operators (quoted phrases, OR, -filter:retweets, min_replies:N, since_id:ID, lang:CODE, url:\"...\", from:name, etc.) are passed through unchanged. Required unless from or another filter is set. At most 512 characters."
      }),
      json!({
         "name": "f",
         "in": "query",
         "schema": { "type": "string", "enum": tabs },
         "description": "Result tab, chosen on each request. latest is newest first and top is X's own ranking. latest and tweets are the same. Default latest."
      }),
      json!({ "$ref": "#/components/parameters/Cursor" }),
      json!({ "$ref": "#/components/parameters/TweetFields" }),
      json!({ "$ref": "#/components/parameters/UserFields" }),
      json!({
         "name": "from",
         "in": "query",
         "schema": { "type": "string" },
         "description": "Only posts from these accounts. Commas separate handles."
      }),
      json!({
         "name": "since",
         "in": "query",
         "schema": { "type": "string", "format": "date" },
         "description": "First day to include, YYYY-MM-DD."
      }),
      json!({
         "name": "until",
         "in": "query",
         "schema": { "type": "string", "format": "date" },
         "description": "Last day to include, YYYY-MM-DD."
      }),
      json!({
         "name": "min_faves",
         "in": "query",
         "schema": { "type": "integer", "minimum": 0 },
         "description": "Minimum likes."
      }),
      json!({
         "name": "filters",
         "in": "query",
         "schema": { "type": "string" },
         "description": "Comma-separated include filters, such as images,links. Same names as the f- toggles, without the prefix.",
         "example": "images,links"
      }),
      json!({
         "name": "exclude",
         "in": "query",
         "schema": { "type": "string" },
         "description": "Comma-separated exclude filters, such as replies,nativeretweets.",
         "example": "replies"
      }),
   ];
   for name in TOGGLES {
      let which = if name.starts_with("e-") {
         "Hide"
      } else {
         "Only"
      };
      parameters.push(json!({
         "name": name,
         "in": "query",
         "schema": { "type": "string", "enum": ["on", "true", "1", "yes"] },
         "description": format!("{which} posts matching {}.", name.split_once('-').map(|(_, rest)| rest).unwrap_or(name))
      }));
   }
   parameters
}

fn search_parameters() -> Vec<Value> {
   let mut parameters =
      common_search_parameters(&["latest", "tweets", "top", "media", "users", "lists"]);
   // Last, so a client generated from this document keeps every parameter
   // it already had in the place it had it.
   parameters.push(json!({
      "name": "format",
      "in": "query",
      "schema": { "type": "string", "enum": ["compact", "raw"], "default": "compact" },
      "description": "compact is this API's JSON: PostPage, AccountPage, or ListPage. raw is X's SearchTimeline response as it arrived, byte for byte, with nothing mapped or left out: RawSearchTimeline. A site can turn raw off, and then refuses it as invalid, or can answer it with what X sends its Android app, in the same shape but not X's own bytes; /api says which is in force. With raw, q, f, the filters, and cursor work the same, the next cursor is the value of the cursor entry whose cursorType is Bottom, and tweet.fields and user.fields are refused."
   }));
   parameters
}

fn components() -> Value {
   let mut schemas = serde_json::Map::new();
   schemas.insert(
      "Failure".into(),
      json!({
         "type": "object",
         "required": ["errors"],
         "properties": {
            "errors": { "type": "array", "items": { "$ref": "#/components/schemas/FailureItem" } }
         }
      }),
   );
   schemas.insert(
      "FailureItem".into(),
      json!({
         "type": "object",
         "required": ["code", "message"],
         "properties": {
            "code": { "type": "string" },
            "message": { "type": "string" },
            "quota": { "$ref": "#/components/schemas/SearchQuota" }
         }
      }),
   );
   schemas.insert("SearchQuota".into(), json!({
      "type": "object",
      "description": "Present only on local search quota 429s. The attempt did not spend a search.",
      "required": ["window", "shared_ip", "retry_after", "minute", "hour"],
      "properties": {
         "window": { "type": "string", "enum": ["minute", "hour", "both"] },
         "shared_ip": { "type": "boolean", "description": "A shared IP window was full." },
         "retry_after": { "type": "integer", "minimum": 1, "description": "Longest wait across both windows, in seconds." },
         "minute": { "$ref": "#/components/schemas/SearchQuotaWindow" },
         "hour": { "$ref": "#/components/schemas/SearchQuotaWindow" }
      }
   }));
   schemas.insert("SearchQuotaWindow".into(), json!({
      "type": "object",
      "required": ["limit", "retry_after"],
      "properties": {
         "limit": { "type": "integer", "minimum": 1 },
         "retry_after": { "type": "integer", "minimum": 0, "description": "Seconds until this window has room. Zero means it was not full." }
      }
   }));
   schemas.insert("Meta".into(), json!({
      "type": "object",
      "required": ["result_count"],
      "properties": {
         "result_count": { "type": "integer", "minimum": 0 },
         "cursor": { "type": "string" },
         "query": { "type": "string", "description": "The search text after filters were applied." },
         "notice": { "type": "string", "description": "Explains limited community results or a cached fallback during an upstream outage." }
      }
   }));
   schemas.insert("PostPage".into(), page_schema("Post"));
   schemas.insert(
      "Topic".into(),
      json!({
         "type": "object",
         "required": ["name"],
         "properties": {
            "name": { "type": "string" },
            "query": { "type": "string" },
            "story_id": { "type": "string", "pattern": "^[0-9]{15,19}$" },
            "category": { "type": "string" },
            "detail": { "type": "string" },
            "image": { "type": "string" }
         }
      }),
   );
   schemas.insert(
      "ExploreTab".into(),
      json!({
         "type": "object",
         "required": ["tab", "label"],
         "properties": {
            "tab": { "type": "string", "description": "Send it as tab to /api/explore/{tab}." },
            "label": { "type": "string", "description": "The name to show for it." }
         }
      }),
   );
   schemas.insert("ExploreTabPage".into(), page_schema("ExploreTab"));
   schemas.insert(
      "TimelineSection".into(),
      json!({
         "type": "object",
         "required": ["section", "label", "group"],
         "properties": {
            "section": { "type": "string", "description": "Send it as section to /api/timeline/{section}." },
            "label": { "type": "string", "description": "The name to show for it." },
            "group": { "type": "string", "description": "The heading it is listed under." }
         }
      }),
   );
   schemas.insert("TimelineSectionPage".into(), page_schema("TimelineSection"));
   schemas.insert("ExploreRow".into(), json!({
      "oneOf": [
         {
            "type": "object", "required": ["type", "title"],
            "properties": { "type": { "const": "header" }, "title": { "type": "string" } }
         },
         {
            "allOf": [{ "$ref": "#/components/schemas/Topic" }],
            "type": "object", "required": ["type"], "properties": { "type": { "const": "trend" } }
         },
         {
            "allOf": [{ "$ref": "#/components/schemas/Post" }],
            "type": "object", "required": ["type"], "properties": { "type": { "const": "tweet" } }
         }
      ]
   }));
   schemas.insert("ExplorePage".into(), page_schema("ExploreRow"));
   schemas.insert(
      "StoryPage".into(),
      json!({
         "allOf": [{ "$ref": "#/components/schemas/PostPage" }],
         "type": "object",
         "required": ["story"],
         "properties": {
            "story": {
               "type": "object",
               "required": ["id"],
               "properties": {
                  "id": { "type": "string" },
                  "title": { "type": "string" },
                  "summary": { "type": "string" },
                  "updated": { "type": "string" },
                  "related": { "type": "array", "items": { "$ref": "#/components/schemas/Topic" } }
               }
            }
         }
      }),
   );
   schemas.insert("AccountPage".into(), page_schema("Account"));
   schemas.insert("ListPage".into(), page_schema("List"));
   schemas.insert(
      "IdPage".into(),
      json!({
         "type": "object",
         "required": ["data", "meta"],
         "properties": {
            "data": { "type": "array", "items": { "type": "string" } },
            "meta": { "$ref": "#/components/schemas/Meta" }
         }
      }),
   );
   schemas.insert("RawSearchTimeline".into(), raw_search_schema());
   schemas.insert("PostEnvelope".into(), envelope("Post"));
   schemas.insert("AccountEnvelope".into(), envelope("Account"));
   schemas.insert("ListEnvelope".into(), envelope("List"));
   schemas.insert("AboutEnvelope".into(), envelope("About"));
   schemas.insert("Account".into(), account_schema());
   schemas.insert("Post".into(), post_schema());
   schemas.insert(
      "Metrics".into(),
      json!({
         "type": "object",
         "description": "replies is sent for every post X returned, even at 0. The other counts are omitted at zero. A post that is unavailable can have none.",
         "properties": {
            "replies": { "type": "integer", "minimum": 0 },
            "reposts": { "type": "integer" },
            "likes": { "type": "integer" },
            "bookmarks": { "type": "integer" },
            "quotes": { "type": "integer" },
            "views": { "type": "integer" }
         }
      }),
   );
   schemas.insert(
      "Media".into(),
      json!({
         "type": "object",
         "required": ["type", "url"],
         "properties": {
            "type": { "type": "string", "enum": ["photo", "video", "gif"] },
            "url": { "type": "string" },
            "preview_url": { "type": "string" },
            "width": { "type": "integer" },
            "height": { "type": "integer" },
            "alt": { "type": "string" },
            "duration_ms": { "type": "integer" },
            "variants": {
               "type": "array",
               "description": "Present when tweet.fields includes variants.",
               "items": { "$ref": "#/components/schemas/Variant" }
            }
         }
      }),
   );
   schemas.insert(
      "Variant".into(),
      json!({
         "type": "object",
         "required": ["content_type", "url"],
         "properties": {
            "content_type": { "type": "string" },
            "url": { "type": "string" },
            "bitrate": { "type": "integer" },
            "height": { "type": "integer" }
         }
      }),
   );
   schemas.insert("Entity".into(), json!({
      "type": "object",
      "required": ["type", "start", "end"],
      "properties": {
         "type": { "type": "string", "enum": ["url", "mention", "hashtag", "symbol"] },
         "start": { "type": "integer", "description": "Where the entity starts in text, counted in characters (Unicode code points), not bytes." },
         "end": { "type": "integer", "description": "Where it ends, counted the same way." },
         "text": { "type": "string", "description": "A mention's display name." },
         "url": { "type": "string", "description": "The full address of a link. For a mention, the profile path, such as /jack." }
      }
   }));
   schemas.insert(
      "Card".into(),
      json!({
         "type": "object",
         "required": ["type"],
         "properties": {
            "type": { "type": "string" },
            "url": { "type": "string" },
            "title": { "type": "string" },
            "description": { "type": "string" },
            "image": { "type": "string" }
         }
      }),
   );
   schemas.insert(
      "Poll".into(),
      json!({
         "type": "object",
         "required": ["options", "votes"],
         "properties": {
            "options": { "type": "array", "items": { "$ref": "#/components/schemas/Choice" } },
            "votes": { "type": "integer" },
            "ends_at": { "type": "string", "format": "date-time" }
         }
      }),
   );
   schemas.insert(
      "Choice".into(),
      json!({
         "type": "object",
         "required": ["label", "votes"],
         "properties": {
            "label": { "type": "string" },
            "votes": { "type": "integer" }
         }
      }),
   );
   schemas.insert(
      "List".into(),
      json!({
         "type": "object",
         "required": ["id", "list_id", "name", "member_count", "subscriber_count"],
         "properties": {
            "id": { "type": "string" },
            "list_id": { "type": "string" },
            "name": { "type": "string" },
            "description": { "type": "string" },
            "username": { "type": "string" },
            "members": { "type": "integer" },
            "subscribers": { "type": "integer" },
            "member_count": { "type": "integer" },
            "subscriber_count": { "type": "integer" },
            "created_at": { "type": "string", "format": "date-time" },
            "is_private": { "type": "boolean" },
            "owner": {
               "type": "object",
               "properties": {
                  "user_id": { "type": "string" },
                  "username": { "type": "string" },
                  "name": { "type": "string" },
                  "verified": { "type": "boolean" },
                  "verified_type": { "type": "string" },
                  "followers_count": { "type": "integer" }
               }
            }
         }
      }),
   );
   schemas.insert(
      "About".into(),
      json!({
         "type": "object",
         "properties": {
            "account_based_in": { "type": "string" },
            "connection_source": { "type": "string" },
            "location_accurate": { "type": "boolean" }
         }
      }),
   );

   json!({
      "securitySchemes": {
         "bearerAuth": {
            "type": "http",
            "scheme": "bearer",
            "description": "Search-pass API key. The token is tpk_ plus 64 hex digits. Create it on /search-pass. It is shown once."
         },
         "apiKey": {
            "type": "apiKey",
            "in": "header",
            "name": "X-Api-Key",
            "description": "The same API key, without the Bearer prefix."
         },
         "cookieAuth": {
            "type": "apiKey",
            "in": "cookie",
            "name": "paid_search_pass",
            "description": "Session cookie from signing in on /search-pass/login."
         }
      },
      "parameters": {
         "Cursor": {
            "name": "cursor",
            "in": "query",
            "schema": { "type": "string" },
            "description": "meta.cursor from the previous page. The server leaves it out when there is no further page. A page of posts can be empty and still have one."
         },
         "TweetFields": {
            "name": "tweet.fields",
            "in": "query",
            "schema": { "type": "string" },
            "description": "Comma-separated post fields. The default is created_at, lang, author, metrics, reply, media, quote, repost, sensitive. id and text are always included. Naming fields replaces the default. all selects every field. Extra names: entities, card, poll, source, location, note, history, variants, labels.",
            "example": "created_at,author,metrics"
         },
         "UserFields": {
            "name": "user.fields",
            "in": "query",
            "schema": { "type": "string" },
            "description": "Comma-separated profile fields added to id, username, and name: verified, avatar, banner, bio, location, website, followers, following, posts, likes, media, joined, pinned, protected, suspended. all selects every field. Profile lookups already return the full profile.",
            "example": "verified,followers"
         }
      },
      "responses": {
         "Error": {
            "description": "The call did not return results. code is pass_required (401), invalid (400), blocked (400 or 403), not_found (404), suspended (403), protected (403), upstream_forbidden (403), timeout (408), rate_limited (429), maintenance (503, search or global API maintenance), unavailable (503), or error (500).",
            "headers": {
               "Retry-After": {
                  "description": "Seconds to wait before calling again. Sent with 429.",
                  "schema": { "type": "integer" }
               },
               "X-Teapot-Search-Window": {
                  "description": "The full rolling window(s) on a local search quota 429.",
                  "schema": { "type": "string", "enum": ["minute", "hour", "both"] }
               }
            },
            "content": {
               "application/json": {
                  "schema": { "$ref": "#/components/schemas/Failure" }
               }
            }
         }
      },
      "schemas": schemas,
   })
}

fn account_schema() -> Value {
   json!({
      "type": "object",
      "required": ["id", "username"],
      "properties": {
         "id": { "type": "string" },
         "username": { "type": "string" },
         "name": { "type": "string" },
         "verified": { "type": "string", "enum": ["blue", "business", "government"] },
         "avatar_url": { "type": "string" },
         "banner_url": { "type": "string" },
         "bio": { "type": "string" },
         "location": { "type": "string" },
         "website": { "type": "string" },
         "followers": { "type": "integer" },
         "following": { "type": "integer" },
         "posts": { "type": "integer" },
         "likes": { "type": "integer" },
         "media": { "type": "integer" },
         "joined_at": { "type": "string", "format": "date-time" },
         "pinned_tweet_id": { "type": "string" },
         "protected": { "type": "boolean" },
         "suspended": { "type": "boolean" }
      }
   })
}

fn post_schema() -> Value {
   json!({
      "type": "object",
      "required": ["id", "text"],
      "properties": {
         "id": { "type": "string" },
         "text": { "type": "string" },
         "created_at": { "type": "string", "format": "date-time" },
         "lang": { "type": "string" },
         "author": { "$ref": "#/components/schemas/Account" },
         "metrics": { "$ref": "#/components/schemas/Metrics" },
         "reply_to": { "type": "array", "items": { "type": "string" } },
         "in_reply_to_status_id": { "type": "string", "description": "The post this one answers. Omitted when it is not a reply." },
         "conversation_id": { "type": "string", "description": "The post that started the conversation. A post that is not a reply names itself." },
         "sensitive": { "type": "boolean" },
         "unavailable": { "type": "string" },
         "pinned": { "type": "boolean" },
         "reposted_by": { "$ref": "#/components/schemas/Account" },
         "repost_id": { "type": "string" },
         "reposted_at": { "type": "string", "format": "date-time" },
         "quote": { "$ref": "#/components/schemas/Post" },
         "media": { "type": "array", "items": { "$ref": "#/components/schemas/Media" } },
         "entities": { "type": "array", "items": { "$ref": "#/components/schemas/Entity" } },
         "card": { "$ref": "#/components/schemas/Card" },
         "poll": { "$ref": "#/components/schemas/Poll" },
         "source": { "type": "string" },
         "location": { "type": "string" },
         "note": { "type": "string" },
         "history": { "type": "array", "items": { "type": "string" } },
         "paid_promotion": { "type": "boolean" },
         "ai_generated": { "type": "boolean" }
      }
   })
}

/// What `format=raw` answers with. The body is X's, so only its outline is
/// written down: enough to find the results and the cursor, and no promise
/// about the rest.
fn raw_search_schema() -> Value {
   let open = json!({ "type": "object", "additionalProperties": true });
   json!({
      "type": "object",
      "description": "X's SearchTimeline response, passed on byte for byte when a search is called with format=raw, unless the site answers raw searches as X's Android app (see format). The shape is X's and X changes it without notice, so only its outline is described here. The results are the entries in data.search_by_raw_query.search_timeline.timeline.instructions. The cursor entry whose cursorType is Bottom holds the next page's cursor as value; on a later page X can send that entry in a TimelineReplaceEntry instruction. The last page carries a TimelineTerminateTimeline instruction whose direction is Bottom or TopAndBottom, with or without results on it; X usually still sends a cursor there, a new token each time. Nothing is deduplicated or dropped. Fields about the viewer, such as favorited and following, describe the account the search ran on.",
      "required": ["data"],
      "additionalProperties": true,
      "properties": {
         "data": {
            "type": "object",
            "additionalProperties": true,
            "properties": {
               "search_by_raw_query": {
                  "type": "object",
                  "additionalProperties": true,
                  "properties": {
                     "search_timeline": {
                        "type": "object",
                        "additionalProperties": true,
                        "properties": {
                           "timeline": {
                              "type": "object",
                              "additionalProperties": true,
                              "properties": {
                                 "instructions": { "type": "array", "items": open }
                              }
                           }
                        }
                     }
                  }
               }
            }
         },
         "errors": {
            "type": "array",
            "description": "X's own errors for single fields it could not fill, when it sent them beside data. A call that fails as a whole does not answer with this: it answers with Failure and a status that is not 200.",
            "items": open
         }
      }
   })
}

fn page_schema(item: &str) -> Value {
   json!({
      "type": "object",
      "required": ["data", "meta"],
      "properties": {
         "data": {
            "type": "array",
            "items": { "$ref": format!("#/components/schemas/{item}") }
         },
         "meta": { "$ref": "#/components/schemas/Meta" }
      }
   })
}

fn envelope(item: &str) -> Value {
   json!({
      "type": "object",
      "required": ["data"],
      "properties": {
         "data": { "$ref": format!("#/components/schemas/{item}") }
      }
   })
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn local_quota_details_are_optional_and_match_the_window_header() {
      let doc = document("https://teapot.test");
      let components = &doc["components"];
      let item = &components["schemas"]["FailureItem"];
      assert_eq!(item["required"], json!(["code", "message"]));
      assert_eq!(
         item["properties"]["quota"]["$ref"],
         "#/components/schemas/SearchQuota"
      );
      let windows = &components["schemas"]["SearchQuota"]["properties"]["window"]["enum"];
      assert_eq!(windows, &json!(["minute", "hour", "both"]));
      assert_eq!(
         windows,
         &components["responses"]["Error"]["headers"]["X-Teapot-Search-Window"]["schema"]["enum"]
      );
   }

   #[test]
   fn the_spec_names_every_pass_endpoint() {
      let doc = document("https://xitter.cf");
      assert_eq!(doc["openapi"], "3.1.0");
      assert_eq!(doc["servers"][0]["url"], "https://xitter.cf");
      assert_eq!(
         doc["components"]["schemas"]["Post"]["properties"]["id"]["type"],
         "string"
      );
      let paths = doc["paths"].as_object().unwrap();
      for path in [
         "/api/ws",
         "/api/search",
         "/api/lists/{id}/tweets",
         "/api/communities/{id}/tweets",
         "/api/communities/search",
         "/api/explore",
         "/api/explore/{tab}",
         "/api/trending/{id}",
         "/api/users/{username}",
         "/api/users/id/{id}",
         "/api/users/{username}/tweets",
         "/api/users/{username}/with_replies",
         "/api/users/{username}/reposts",
         "/api/users/{username}/about",
         "/api/users/{username}/recommendations",
         "/api/users/{username}/following",
         "/api/users/{username}/following/ids",
         "/api/users/{username}/friends",
         "/api/users/{username}/followers",
         "/api/tweets/{id}",
         "/api/tweets/{id}/replies",
         "/api/tweets",
         "/api/tweets/{id}/retweeters",
      ] {
         assert!(paths.contains_key(path), "{path}");
         assert!(paths[path]["get"]["operationId"].is_string());
      }
      let ws = &paths["/api/ws"]["get"];
      assert!(ws["responses"]["101"].is_object());
      assert_eq!(
         ws["x-websocket-compression"],
         json!({
            "extension": "permessage-deflate",
            "parameters": ["server_no_context_takeover", "client_no_context_takeover"],
            "per_message": ["gzip", "deflate", "zstd"]
         })
      );
      assert_eq!(
         ws["security"],
         json!([{ "bearerAuth": [] }, { "apiKey": [] }])
      );
      let operations = ws["x-websocket-operations"].as_object().unwrap();
      assert_eq!(operations.len(), 32);
      assert_eq!(paths.len(), operations.len() + 1);
      assert!(ws.get("x-websocket-op").is_none());
      for (op, path) in operations {
         let read = &paths[path.as_str().unwrap()]["get"];
         assert_eq!(read["x-websocket-op"], op.as_str());
         assert!(read["responses"]["200"].is_object());
      }
      assert_eq!(operations["user_reposts"], "/api/users/{username}/reposts");
      let reposts = &paths["/api/users/{username}/reposts"]["get"];
      assert_eq!(parameter_names(reposts), [
         "username",
         "TweetFields",
         "UserFields",
         "Cursor"
      ]);
      assert_eq!(
         reposts["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
         "#/components/schemas/PostPage"
      );
      assert_eq!(
         doc["components"]["schemas"]["Post"]["properties"]["reposted_at"],
         json!({ "type": "string", "format": "date-time" })
      );
      assert_eq!(operations["community_search"], "/api/communities/search");
      let community = &paths["/api/communities/search"]["get"];
      assert_eq!(
         community["parameters"][1]["schema"]["enum"],
         json!(["latest", "tweets", "top", "media"])
      );
      assert!(!parameter_names(community).contains(&"format"));
      assert_eq!(operations["explore_tabs"], "/api/explore");
      let tabs = &paths["/api/explore"]["get"];
      assert!(parameter_names(tabs).is_empty());
      assert_eq!(
         tabs["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
         "#/components/schemas/ExploreTabPage"
      );
      assert_eq!(
         doc["components"]["schemas"]["ExploreTabPage"]["properties"]["data"]["items"]["$ref"],
         "#/components/schemas/ExploreTab"
      );
      assert!(doc["components"]["schemas"]["ExploreTab"].is_object());
      for (op, path, key, schema) in [
         ("explore", "/api/explore/{tab}", "tab", "ExplorePage"),
         ("trending", "/api/trending/{id}", "id", "StoryPage"),
         ("timeline", "/api/timeline/{section}", "section", "PostPage"),
      ] {
         assert_eq!(operations[op], path);
         let read = &paths[path]["get"];
         assert_eq!(parameter_names(read), [
            key,
            "TweetFields",
            "UserFields",
            "Cursor"
         ]);
         assert_eq!(
            read["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
            format!("#/components/schemas/{schema}")
         );
         assert!(doc["components"]["schemas"][schema].is_object());
      }
      let suggested = &paths["/api/users/{username}/recommendations"]["get"];
      assert_eq!(parameter_names(suggested), ["username", "UserFields"]);
      assert_eq!(
         suggested["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
         "#/components/schemas/AccountPage"
      );
      let replies = &paths["/api/tweets/{id}/replies"]["get"];
      assert_eq!(parameter_names(replies), [
         "id",
         "ranking",
         "TweetFields",
         "UserFields",
         "Cursor"
      ]);
      assert_eq!(
         replies["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
         "#/components/schemas/PostPage"
      );
      let search = &paths["/api/search"]["get"]["parameters"];
      let names = search
         .as_array()
         .unwrap()
         .iter()
         .filter_map(|item| item["name"].as_str())
         .collect::<Vec<_>>();
      assert!(names.contains(&"q"));
      assert!(names.contains(&"f-images"));
      assert!(names.contains(&"e-replies"));
      assert!(names.contains(&"filters"));
   }

   /// The names of an operation's parameters, written out or referenced.
   fn parameter_names(operation: &Value) -> Vec<&str> {
      operation["parameters"]
         .as_array()
         .unwrap()
         .iter()
         .filter_map(|item| {
            item["name"]
               .as_str()
               .or_else(|| item["$ref"].as_str()?.rsplit('/').next())
         })
         .collect()
   }

   #[test]
   fn a_raw_search_is_added_after_what_was_already_described() {
      let doc = document("https://xitter.cf");
      let search = &doc["paths"]["/api/search"]["get"];

      // Optional, compact unless raw is named, and after every parameter a
      // generated client already has.
      let names = parameter_names(search);
      assert_eq!(names[..5], [
         "q",
         "f",
         "Cursor",
         "TweetFields",
         "UserFields"
      ]);
      assert_eq!(names.last(), Some(&"format"));
      let format = search["parameters"].as_array().unwrap().last().unwrap();
      assert_eq!(format["schema"]["enum"], json!(["compact", "raw"]));
      assert_eq!(format["schema"]["default"], "compact");
      assert!(format.get("required").is_none());

      // The compact answers keep their places, and raw is one more.
      let answers = search["responses"]["200"]["content"]["application/json"]["schema"]["oneOf"]
         .as_array()
         .unwrap()
         .iter()
         .filter_map(|schema| schema["$ref"].as_str())
         .collect::<Vec<_>>();
      assert_eq!(answers, [
         "#/components/schemas/PostPage",
         "#/components/schemas/AccountPage",
         "#/components/schemas/ListPage",
         "#/components/schemas/RawSearchTimeline",
      ]);

      // `data` is an object in X's body and a list in every compact page, so
      // one body fits one of them.
      let schemas = &doc["components"]["schemas"];
      assert_eq!(schemas["RawSearchTimeline"]["required"], json!(["data"]));
      assert_eq!(
         schemas["RawSearchTimeline"]["properties"]["data"]["type"],
         "object"
      );
      for page in ["PostPage", "AccountPage", "ListPage"] {
         assert_eq!(schemas[page]["properties"]["data"]["type"], "array");
      }

      // Search is the one call that takes it.
      for (path, item) in doc["paths"].as_object().unwrap() {
         assert_eq!(
            parameter_names(&item["get"]).contains(&"format"),
            path == "/api/search",
            "{path}"
         );
      }
   }
}
