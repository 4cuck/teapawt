//! Documentation for the search-pass JSON API.

use maud::{
   Markup,
   html,
};

use crate::{
   api::methods::RawBody,
   config::SearchGateMode,
};

/// The docs page. `open` means the visitor has a Search Pass.
pub fn render(origin: &str, open: bool, search_gate: SearchGateMode) -> Markup {
   render_with_api_maintenance(origin, open, search_gate, false, RawBody::Exact)
}

/// The docs page with global API maintenance notice support. `raw` is what a
/// search with `format=raw` is given now.
pub fn render_with_api_maintenance(
   origin: &str,
   open: bool,
   search_gate: SearchGateMode,
   api_maintenance: bool,
   raw: RawBody,
) -> Markup {
   let search_restricted = matches!(
      search_gate,
      SearchGateMode::BrowserMaintenance | SearchGateMode::AdminOnly
   );
   let socket_origin = origin.replacen("http", "ws", 1);
   let example = if search_restricted {
      "/api/users/nasa"
   } else {
      "/api/search?q=rust&f=latest&f-images=on"
   };
   html! {
       div class="overlay-panel api-doc" {
           h1 { "API" }
           @if api_maintenance {
               p class="pass-notice is-info" {
                   strong { "API maintenance: " }
                   "All JSON API endpoints ("
                   code { "/api/*" }
                   ", "
                   code { "/mcp" }
                   ", and "
                   code { "/a2a" }
                   ") are temporarily in maintenance mode. WebSockets are offline. Only administrators can call the HTTP API; public browser pages remain available."
               }
           } @else if search_gate == SearchGateMode::BrowserMaintenance {
               p class="pass-notice is-info" {
                   "During search maintenance, WebSocket search and "
                   code { "/api/search" }
                   " require an API key from an approved, active Search Pass account. "
                   a href="/search" { "Browser search" }
                   " requires Turnstile. All other API endpoints, including "
                   code { "/api/communities/search" }
                   " and WebSocket "
                   code { "community_search" }
                   ", work normally."
               }
           } @else if search_gate == SearchGateMode::AdminOnly {
               p class="pass-notice is-info" {
                   "Search maintenance is active: "
                   code { "/api/search" }
                   " is restricted to administrators. WebSocket search is paused for everyone. All other API endpoints, including "
                   code { "/api/communities/search" }
                   ", tweet and reply reads, work normally."
               }
           }
           p {
               "Compact JSON for search, trending topics, profiles, and posts. "
               "A page of results is the posts themselves, without the HTML chrome, so a client downloads much less than "
               a href="/search" { "/search" }
               ". The machine-readable description is "
               a href="/api/openapi.json" { "OpenAPI" }
               ". A search can also answer with X's own response, unchanged: see Raw search below."
           }
           @if open && !search_restricted && !api_maintenance {
               p class="pass-notice is-good" {
                   "This browser's Search Pass can call the HTTP endpoints below."
               }
           } @else if open && !api_maintenance {
               p class="pass-notice is-good" {
                   "This browser's Search Pass can call the non-search HTTP endpoints below."
               }
           } @else if !open {
               p class="pass-notice is-info" {
                   "A search pass is required. "
                   a href="/search-pass" { "Get one" }
                   ", or "
                   a href="/search-pass/login" { "sign in" }
                   ". A whitelisted address can call with no cookie."
               }
           }

           h2 { "Authentication" }
           p {
               "Create a key on "
               a href="/search-pass" { "the search pass page" }
               ". It is 256 random bits, shown once. Send it on each HTTP request or once in the WebSocket handshake:"
           }
           pre { code { "curl -sS --compressed \\\n  -H 'Authorization: Bearer tpk_…' \\\n  '" (origin) (example) "'" } }
           p {
               "A key works on every domain of this site, over HTTP and WebSocket, for as long as its pass is active. "
               "It has no time window or list of allowed searches of its own."
           }
           p {
               code { "X-Api-Key: tpk_…" }
               " is the same key. "
               @if search_gate == SearchGateMode::BrowserMaintenance {
                   "Cookies and whitelisted addresses still authenticate other HTTP reads, including "
                   code { "/api/communities/search" }
                   ". Keys do not bypass Turnstile on the browser search page."
               } @else if search_gate == SearchGateMode::AdminOnly {
                   "Cookies and whitelisted addresses still authenticate other HTTP reads, including "
                   code { "/api/communities/search" }
                   ". "
                   code { "/api/search" }
                   " is restricted to administrators during search maintenance."
               } @else {
                   "A signed-in browser can use the "
                   code { "paid_search_pass" }
                   " cookie for HTTP reads, and a whitelisted address needs neither. "
                   "The same key unlocks "
                   a href="/search" { "/search" }
                   " and search RSS."
               }
           }
           p {
               "A feed reader that cannot send headers can have the key at the end of an RSS address: "
               code { (origin) "/nasa/rss?key=tpk_…" }
               ", or "
               code { "&key=" }
               " after another parameter. Only RSS addresses take it there; the JSON API and WebSocket need the header. "
               "Anyone with that address has the key, so keep it private."
           }
           p {
               "Responses are "
               code { "application/json" }
               " and "
               code { "Cache-Control: private, no-store" }
               ". Ask for gzip with "
               code { "Accept-Encoding" }
               " and the body is compressed. Empty fields are left out. Post ids are strings, so they stay exact in JavaScript. "
               "Text is as X sends it: links are "
               code { "t.co" }
               " links, and most posts arrive with "
               code { "&amp;" }
               ", "
               code { "&lt;" }
               " and "
               code { "&gt;" }
               " escaped."
           }

           h2 id="websocket" { "WebSocket" }
           p {
               "Connect to " code { (socket_origin) "/api/ws" } ". Send "
               code { "Authorization: Bearer tpk_…" } " or " code { "X-Api-Key: tpk_…" }
               " in the upgrade headers, or connect from a whitelisted IP. Cookies alone do not work. Never put keys in the WebSocket URL or a message. Browser clients must be same-origin and use a whitelisted IP."
           }
           p {
               "Every Search Pass data endpoint works on this connection. Send one JSON object per text message (up to 16 KiB). Set "
               code { "op" } " from the table below. Put path parameters like " code { "username" }
               ", " code { "id" } " or " code { "tab" } " and query parameters like " code { "user.fields" }
               " at the top level. Use strings, including for IDs. " code { "count" }
               " also accepts an integer. For a batch of up to 100 posts, send "
               code { "ids" } " as a comma-separated string or an array of ID strings."
           }
           pre { code {
               r#"{"op":"search","request_id":"s1","q":"rust","f":"latest"}"# "\n"
               r#"{"op":"tweet","request_id":"t1","id":"20","tweet.fields":"id,text"}"# "\n"
               r#"{"op":"replies","request_id":"r1","id":"20"}"# "\n"
               r#"{"op":"replies","request_id":"r2","id":"20","cursor":"NEXT_CURSOR"}"# "\n"
               r#"{"op":"tweets","request_id":"b1","ids":["20","21"]}"# "\n"
               r#"{"op":"user","request_id":"u1","username":"nasa"}"# "\n"
               r#"{"op":"user_with_replies","request_id":"u2","username":"nasa"}"# "\n"
               r#"{"op":"user_reposts","request_id":"u3","username":"nasa"}"# "\n"
               r#"{"op":"community_tweets","request_id":"c1","id":"1500000000000000001","ranking":"latest"}"# "\n"
               r#"{"op":"community_search","request_id":"c2","q":"rust","f":"latest"}"# "\n"
               r#"{"op":"explore_tabs","request_id":"e0"}"# "\n"
               r#"{"op":"explore","request_id":"e1","tab":"news"}"# "\n"
               r#"{"op":"trending","request_id":"e2","id":"1900000000000000011"}"# "\n"
               r#"{"op":"timeline_sections","request_id":"s0"}"# "\n"
               r#"{"op":"timeline","request_id":"s2","section":"nfl"}"# "\n"
               r#"{"op":"followers","request_id":"f1","username":"nasa","count":50,"user.fields":"verified"}"#
           } }
           table {
               thead { tr { th scope="col" { "WebSocket op" } th scope="col" { "Equivalent HTTP read" } } }
               tbody {
                   @for (op, path) in crate::routes::api_read_paths() {
                       tr {
                           td { code { (op) } }
                           td { code { "GET " (path) } }
                       }
                   }
               }
           }
           p {
               "Each answer has the HTTP " code { "status" } " and the same JSON " code { "body" }
               ". Up to four requests can be in flight per socket. Answers may arrive out of order; give each request a unique "
               code { "request_id" } " to match it. If you omit it, wait for one answer before sending the next request."
           }
           pre { code {
               r#"{"request_id":"r1","status":200,"body":{"data":[],"meta":{"result_count":0}}}"#
           } }
           p {
               "For paginated results, send " code { "body.meta.cursor" } " back as "
               code { "cursor" } " without URL encoding, keeping the other parameters unchanged. Stop when absent. "
               "For machine-readable operation names see " code { "x-websocket-op" } " on each data GET in "
               a href="/api/openapi.json" { "OpenAPI" } "."
           }
           p {
               strong { "Compression: " }
               "Clients that offer " code { "Sec-WebSocket-Extensions: permessage-deflate" }
               " automatically receive RFC 7692 compressed text frames ("
               code { "server_no_context_takeover; client_no_context_takeover" }
               "). Clients without RFC 7692 support (or preferring Zstandard) can also include "
               code { "\"compress\": \"zstd\"" } ", " code { "\"gzip\"" } ", or " code { "\"deflate\"" }
               " in any request object to receive that answer as a compressed binary frame containing the same JSON envelope."
           }
           p {
               "Keep reading while a request runs. The server sends a WebSocket Ping every 20 seconds and closes after 60 seconds without a Pong. Most libraries answer automatically. A Ping is not a result and does not extend the 45-second request deadline, including queue time."
           }
           p {
               "Cloudflare or a network restart can still disconnect you. Allow at least 60 seconds for each answer. On disconnect, reconnect with exponential backoff and jitter; resend only unanswered reads. There is no automatic replay. For 408, retry with backoff. For 429, wait "
               code { "retry_after" } " seconds. A 503 has no " code { "retry_after" } ": retry " code { "unavailable" }
               " with backoff and wait out " code { "maintenance" } ". For 401, check the pass or key before reconnecting."
           }
           p {
               "During configurable search maintenance, use a key from an active account approved for "
               code { "/api/search" } " to run " code { "search" } ". A whitelisted IP alone is not enough. "
               "Approvals and revocations take effect on open connections. Admin-only mode pauses WebSocket "
               code { "search" } " for everyone. "
               code { "community_search" } " and all other reads still work in either search mode. Global API maintenance blocks upgrades and closes existing connections."
           }

           h2 { "Search" }
           p {
               "Each " code { "/api/search" } " page, including raw results and cursor pages, uses one search from the pass’s rolling API minute and hour limits. "
               "HTTP API, WebSocket, RSS and agent searches share this allowance across all keys and whitelisted addresses. Browser searches have separate limits. "
               "When IP sharing is enabled, passes on the same IP (IPv6 /64) also share a network limit for each allowance. Other reads do not use search quota. "
               a href="#community-search" { "Community-only search" } " remains available when you reach either cap. "
               a href="/search-pass#search-limits" { "View usage or buy Search Boost packs" }
               ". "
               (super::contact::higher_search_limits())
           }
           p {
               "On a search quota 429, " code { "errors[0].quota.window" }
               " is " code { "minute" } ", " code { "hour" } " or " code { "both" } ". "
               code { "quota.minute" } " and " code { "quota.hour" } " each give the limit and "
               code { "retry_after" } " in seconds (0 if that window has room). "
               code { "quota.shared_ip" } " indicates a full shared IP window. Wait for "
               code { "Retry-After" } " on HTTP or " code { "retry_after" } " on WebSocket before retrying. "
               "The WebSocket error is in " code { "body.errors[0]" } ". Other 429s omit " code { "quota" } "."
           }
           p {
               code { "GET /api/search?q=QUERY" }
               " — "
               code { "q" }
               " is required (512 characters at most) unless "
               code { "from" }
               " is set. "
               code { "f" }
               " is "
               code { "latest" }
               " (the default; "
               code { "tweets" }
               " is the same), "
               code { "top" }
               ", "
               code { "media" }
               ", "
               code { "users" }
               ", or "
               code { "lists" }
               ". "
               code { "f=media" }
               " keeps posts that have an image, video, GIF, poll image, or link-card image."
           }
           p {
               code { "latest" } " is newest first and " code { "top" } " is X's own ranking. Choose one on each request. "
               "A page has up to 20 results, X's own page size, and there is no " code { "count" } " parameter here. "
               "The answer to an identical compact search is reused for up to 5 minutes, or 10 for a cursor page. "
               "To hear from X sooner, change the query, for example with a newer " code { "since_id:" }
               @if raw != RawBody::Refused {
                   ", or use " code { "format=raw" }
               }
               "."
           }
           p {
               "The search page's filters work here too. "
               code { "from" }
               ", "
               code { "since" }
               " ("
               code { "YYYY-MM-DD" }
               "), "
               code { "until" }
               ", and "
               code { "min_faves" }
               ". "
               "Include toggles, value "
               code { "on" }
               " (also "
               code { "true" }
               ", "
               code { "1" }
               ", or "
               code { "yes" }
               "): "
               code { "f-media" }
               ", "
               code { "f-images" }
               ", "
               code { "f-videos" }
               ", "
               code { "f-native_video" }
               ", "
               code { "f-links" }
               ", "
               code { "f-news" }
               ", "
               code { "f-quote" }
               ", "
               code { "f-replies" }
               ", "
               code { "f-spaces" }
               ", "
               code { "f-verified" }
               ", "
               code { "f-nativeretweets" }
               ". "
               "Exclude toggles use "
               code { "e-" }
               " and the same names ("
               code { "e-replies" }
               ", "
               code { "e-nativeretweets" }
               ", "
               code { "e-media" }
               ", and the rest). "
               "A comma list does the same job: "
               code { "filters=images,links" }
               " and "
               code { "exclude=replies" }
               ". "
               "X search operators inside "
               code { "q" }
               " are passed through unchanged, including quoted phrases, "
               code { "OR" }
               ", "
               code { "-filter:retweets" }
               ", "
               code { "min_replies:" }
               ", "
               code { "since_id:" }
               ", "
               code { "lang:" }
               ", and "
               code { "url:\"...\"" }
               ". "
               "Checking both include and exclude for one name keeps the exclude."
           }
           p {
               "Pass "
               code { "meta.cursor" }
               " back as "
               code { "cursor" }
               " for the next page. It is left out when there is no further page. "
               "A page of posts can be empty and still have a cursor: every post on it was filtered out, and there are more behind it. "
               "Stop when the cursor is gone, or after two empty pages in a row. "
               "Live searches prefer the search-pass accounts."
           }
           pre { code {
"{
  \"data\": [{
    \"id\": \"20\",
    \"text\": \"just setting up my twttr\",
    \"created_at\": \"2006-03-21T20:50:14Z\",
    \"lang\": \"en\",
    \"author\": {\"id\": \"12\", \"username\": \"jack\", \"name\": \"jack\"},
    \"metrics\": {\"replies\": 3, \"reposts\": 1, \"likes\": 2},
    \"conversation_id\": \"20\"
  }],
  \"meta\": {\"result_count\": 1, \"cursor\": \"…\"}
}"
           } }

           h2 id="community-search" { "Community-only search" }
           p {
               code { "GET /api/communities/search?q=rust&f=latest" } " or WebSocket "
               code { "community_search" } " searches across communities. No community ID is needed. "
               "This is the limited post source used for degraded search. It never switches to full search. "
               "Pages use no local search quota or client budget, even with a cursor, and stay available to all active Search Pass holders during search maintenance. Pass authentication, global API maintenance, concurrency and upstream limits still apply."
           }
           p {
               "Use the same filters, fields and pagination as post search. Set " code { "f" }
               " to " code { "latest" } " (default), " code { "top" } " or " code { "media" }
               ". Results may be cached or incomplete; " code { "meta.notice" } " identifies them. "
               "Raw responses, people and lists are unavailable. For one community’s timeline use " code { "community_tweets" } " with its ID."
           }

           (raw_section(origin, raw))

           h2 id="timelines" { "Timelines by section" }
           p {
               code { "GET /api/timeline/{section}" } " or WebSocket " code { "timeline" } " reads the posts of one section of the "
               a href="/timeline" { "Timelines page" } ", such as " code { "news" } ", " code { "nfl" } ", " code { "ai" }
               " or " code { "music" } ". " code { "GET /api/timeline" } " or WebSocket " code { "timeline_sections" }
               " lists every one. A first page is reused for up to 5 minutes. Send " code { "meta.cursor" }
               " as " code { "cursor" } " for the next. None of this uses search quota."
           }

           h2 id="trending" { "Trending topics, news and stories" }
           p {
               code { "GET /api/explore/{tab}" } " or WebSocket " code { "explore" } " reads one tab of the "
               a href="/explore" { "Explore page" } ": " code { "for-you" } ", " code { "trending" } ", " code { "news" }
               ", " code { "sports" } ", " code { "entertainment" } " or " code { "highlights" } ". "
               code { "GET /api/explore" } " or WebSocket " code { "explore_tabs" }
               " lists every tab, including any that X has added. "
               "A first page is reused for up to 10 minutes. None of this uses search quota."
           }
           pre { code {
"{
  \"data\": [
    {\"type\": \"header\", \"title\": \"Today's News\"},
    {
      \"type\": \"trend\",
      \"name\": \"Winter Solstice Marks the Shortest Day\",
      \"query\": \"Winter Solstice Marks the Shortest Day\",
      \"story_id\": \"1900000000000000011\",
      \"category\": \"News\",
      \"detail\": \"77K posts · 1 day ago\",
      \"image\": \"https://pbs.twimg.com/…\"
    }
  ],
  \"meta\": {\"result_count\": 2}
}"
           } }
           p {
               "Rows come in the order the page shows them. The " code { "type" } " of each is "
               code { "header" } " (section title), " code { "trend" }
               " (topic name, query and optional " code { "story_id" } ") or " code { "tweet" } " (compact post)."
           }
           p {
               "Send a " code { "story_id" } " as " code { "id" } " to "
               code { "GET /api/trending/{id}" } " or WebSocket " code { "trending" } ". "
               "Read the title, summary and related topics in " code { "story" } " and posts in "
               code { "data" } ". Both reads accept " code { "tweet.fields" } " and " code { "user.fields" }
               ". Continue with " code { "meta.cursor" } " only if present."
           }

           h2 { "Profiles and posts" }
           p { "Each path is the compact form of the X call named beside it. The same " code { "cursor" } ", " code { "tweet.fields" } ", and " code { "user.fields" } " parameters apply." }
           ul {
               li { code { "GET /api/search" } " — SearchTimeline." }
               li { code { "GET /api/lists/{id}/tweets" } " — ListLatestTweetsTimeline." }
               li { code { "GET /api/communities/{id}/tweets?ranking=latest" } " — CommunityTweetsTimeline. " code { "ranking=top" } " is the relevance order." }
               li { code { "GET /api/users/{username}" } " — UserByScreenName." }
               li { code { "GET /api/users/id/{id}" } " — UserByRestId." }
               li { code { "GET /api/users/{username}/tweets" } " — original posts from that account (no reposts)." }
               li { code { "GET /api/users/{username}/with_replies" } " — posts and replies from one account, including conversation context." }
               li { code { "GET /api/users/{username}/reposts" } " — UserRepostsTimeline. Each post includes " code { "reposted_by" } ", " code { "repost_id" } " and " code { "reposted_at" } " when " code { "repost" } " is selected (included by default)." }
               li { code { "GET /api/users/{username}/about" } " — AboutAccountQuery." }
               li { code { "GET /api/users/{username}/recommendations" } " — suggested accounts, with optional " code { "user.fields" } " and no cursor." }
               li { code { "GET /api/users/{username}/following" } " — Following." }
               li { code { "GET /api/users/{username}/following/ids?count=5000" } " — 1.1/friends/ids. Ids only, up to 5000." }
               li { code { "GET /api/users/{username}/friends?count=200" } " — 1.1/friends/list." }
               li { code { "GET /api/users/{username}/followers?count=200" } " — 1.1/followers/list." }
               li { code { "GET /api/tweets/{id}" } " — the focal post only, as " code { "{ \"data\": { … } }" } "." }
               li { code { "GET /api/tweets/{id}/replies?cursor=…" } " — a page of replies to that post." }
               li { code { "GET /api/tweets?ids=1,2,3" } " — TweetResultsByRestIds, up to 100 ids." }
               li { code { "GET /api/tweets/{id}/retweeters" } " — Retweeters." }
           }
           p {
               "For replies, omit " code { "cursor" } " on the first request. Pass "
               code { "meta.cursor" } " back until it is absent. Keep the same "
               code { "ranking" } " (default " code { "relevance" } ", or " code { "recency" } " or " code { "likes" } ")."
           }
           pre { code { "curl -sS --compressed \\\n  -H 'Authorization: Bearer tpk_…' \\\n  '" (origin) "/api/tweets/20/replies?ranking=recency'" } }
           p {
               "The reply chains shown on the status page are flattened into " code { "data" }
               ", including nested replies. The focal post, earlier posts and the author's separate thread continuation are excluded. To keep only direct replies, match "
               code { "in_reply_to_status_id" } " to the requested id. Include " code { "reply" } " if selecting fields."
           }
           p {
               "A repost is the original post plus "
               code { "reposted_by" }
               ", "
               code { "repost_id" }
               " and "
               code { "reposted_at" }
               ". A quote is nested once, without its own quote or video variant list. "
               code { "metrics.replies" }
               " is sent for every post X returned, even at 0. Other missing metric counts are zero. "
               code { "protected" }
               " and "
               code { "suspended" }
               " are present only when true. "
               "The posts and the follow lists of a suspended or protected account answer 403. "
               "Media URLs point at the CDN. "
               code { "entities.start" }
               " and "
               code { "entities.end" }
               " count characters (Unicode code points, not bytes) into "
               code { "text" }
               "."
           }

           h2 { "Fields" }
           p {
               "Omit "
               code { "tweet.fields" }
               " for the small default: "
               code { "created_at" }
               ", "
               code { "lang" }
               ", "
               code { "author" }
               ", "
               code { "metrics" }
               ", "
               code { "reply" }
               ", "
               code { "media" }
               ", "
               code { "quote" }
               ", "
               code { "repost" }
               ", "
               code { "sensitive" }
               ". "
               code { "id" }
               " and "
               code { "text" }
               " are always included. "
               "Naming fields replaces that default, as on X's recent search. "
               code { "tweet.fields=all" }
               " asks for every field."
           }
           p { "Extra tweet fields:" }
           table {
               thead { tr { th { "Name" } th { "Adds" } } }
               tbody {
                   tr { td { code { "entities" } } td { "Mentions, hashtags, symbols, and links, each with where it sits in the text. A link has its full " code { "url" } "." } }
                   tr { td { code { "card" } } td { "Link preview: title, description, image." } }
                   tr { td { code { "poll" } } td { "Choices, votes, and end time." } }
                   tr { td { code { "source" } } td { "Client the post was sent from." } }
                   tr { td { code { "location" } } td { "Place name on the post." } }
                   tr { td { code { "note" } } td { "Community note text." } }
                   tr { td { code { "history" } } td { "Edit-history ids, when there is more than one." } }
                   tr { td { code { "variants" } } td { "Every video format. Implies " code { "media" } "." } }
                   tr { td { code { "labels" } } td { "Paid promotion and AI-generated flags." } }
                   tr { td { code { "reply" } } td { code { "reply_to" } ", " code { "in_reply_to_status_id" } ", " code { "conversation_id" } ". A post that is not a reply names itself as the conversation." } }
                   tr { td { code { "repost" } } td { code { "reposted_by" } ", " code { "repost_id" } ", " code { "reposted_at" } "." } }
               }
           }
           p {
               "On a post, "
               code { "author" }
               " is "
               code { "id" }
               ", "
               code { "username" }
               ", and "
               code { "name" }
               ". "
               code { "user.fields" }
               " adds "
               code { "verified" }
               ", "
               code { "avatar" }
               ", "
               code { "banner" }
               ", "
               code { "bio" }
               ", "
               code { "location" }
               ", "
               code { "website" }
               ", "
               code { "followers" }
               ", "
               code { "following" }
               ", "
               code { "posts" }
               ", "
               code { "likes" }
               ", "
               code { "media" }
               ", "
               code { "joined" }
               ", "
               code { "pinned" }
               ", "
               code { "protected" }
               ", "
               code { "suspended" }
               ". "
               code { "user.fields=all" }
               " selects those. "
               "A list of accounts (user search, following, followers, friends, retweeters) already includes verification, the avatar, the bio, counts, location, and website. "
               code { "GET /api/users/{username}" }
               " returns the full profile."
           }
           pre { code { (origin) "/api/search?q=rust&tweet.fields=created_at,author,metrics&user.fields=verified,followers" } }

           h2 { "Errors" }
           p { "Every failure has the same shape, and it is JSON on every path listed above." }
           pre { code { "{ \"errors\": [{ \"code\": \"pass_required\", \"message\": \"A search pass is required.\" }] }" } }
           table {
               thead { tr { th { "Code" } th { "Status" } th { "When" } } }
               tbody {
                   tr { td { code { "pass_required" } } td { "401" } td { "No paid pass on this request, or an API key that was not accepted: mistyped, revoked, or on a pass that has run out." } }
                   tr { td { code { "invalid" } } td { "400" } td { "A missing or malformed parameter, an unknown field, a bad username or id, or a query or cursor X would not take. The message says which." } }
                   tr { td { code { "blocked" } } td { "400 / 403" } td { "X will not run that search, or the WebSocket origin is not allowed." } }
                   tr { td { code { "not_found" } } td { "404" } td { "No such account or post." } }
                   tr { td { code { "suspended" } } td { "403" } td { "The account is suspended." } }
                   tr { td { code { "protected" } } td { "403" } td { "The account's posts are private." } }
                   tr { td { code { "upstream_forbidden" } } td { "403" } td { "X denied access without specifying a reason." } }
                   tr { td { code { "timeout" } } td { "408" } td { "The request exceeded 45 seconds, including queue time." } }
                   tr { td { code { "rate_limited" } } td { "429" } td { "Search quota, fetch budget, socket concurrency or upstream capacity reached. " code { "Retry-After" } " says how many seconds to wait." } }
                   tr { td { code { "maintenance" } } td { "503" } td { "Search requires an approved key or is paused. Global API maintenance also blocks other reads. Wait before retrying." } }
                   tr { td { code { "unavailable" } } td { "503" } td { "X returned nothing for this call. Try it again." } }
                   tr { td { code { "error" } } td { "500" } td { "The call failed on this side." } }
               }
           }
       }
   }
}

/// How to ask for X's own answer, for as long as there is one to ask for.
fn raw_section(origin: &str, raw: RawBody) -> Markup {
   if raw == RawBody::Refused {
      return html! {
       h2 { "Raw search" }
       p {
           "Raw search is turned off on this site. A search with "
           code { "format=raw" }
           " is refused as "
           code { "invalid" }
           ". Leave "
           code { "format" }
           " out for the compact format the rest of this page describes."
       }
      };
   }
   html! {
       h2 { "Raw search" }
       p {
           "A client that already reads X's own JSON can have it. Add "
           code { "format=raw" }
           " to "
           code { "GET /api/search" }
           " and the answer is X's "
           code { "SearchTimeline" }
           @if raw == RawBody::Reshaped {
               " response as its Android app gets it, put in the shape X's web client gets. It is not X's own bytes. What X does not give the app is missing, such as the sizes of a picture and the conversation a reply belongs to, and an author's numbers of posts, likes and media are "
               code { "-1" }
               ". "
           } @else {
               " response as it arrived: the same JSON, byte for byte, with nothing mapped, renamed, or left out. "
           }
           "Without "
           code { "format" }
           ", or with "
           code { "format=compact" }
           ", a search answers in the compact format the rest of this page describes."
       }
       pre { code { "curl -sS --compressed \\\n  -H 'Authorization: Bearer tpk_…' \\\n  '" (origin) "/api/search?q=rust&f=latest&format=raw'" } }
       p {
           code { "q" }
           ", "
           code { "f" }
           ", the filters, and "
           code { "cursor" }
           " work as they do above, on every tab. The results are under "
           code { "data.search_by_raw_query.search_timeline.timeline.instructions" }
           ". The cursor for the next page is in there too: the cursor entry whose "
           code { "cursorType" }
           " is "
           code { "Bottom" }
           " holds it as "
           code { "value" }
           ". On a later page X can send that entry in a "
           code { "TimelineReplaceEntry" }
           " instruction instead of among the entries. Send the value back as "
           code { "cursor" }
           ". It is the same token as "
           code { "meta.cursor" }
           ", so one format can carry on from the other."
       }
       p {
           "The last page carries a "
           code { "TimelineTerminateTimeline" }
           " instruction whose "
           code { "direction" }
           " is "
           code { "Bottom" }
           " or "
           code { "TopAndBottom" }
           ". It can come with the last results or on an empty page after them, so read that page and stop. "
           "Do not wait for the cursor to disappear or repeat: X usually sends one on the last page too, and it is a new token each time. "
           "If the instruction never comes, stop after two pages in a row with no results."
       }
       p { "A first page, cut down to the parts named above:" }
       pre { code {
"{
  \"data\": {\"search_by_raw_query\": {\"search_timeline\": {\"timeline\": {
    \"instructions\": [{
      \"type\": \"TimelineAddEntries\",
      \"entries\": [
        {
          \"entryId\": \"tweet-20\",
          \"content\": {\"itemContent\": {\"tweet_results\": {\"result\": {
            \"rest_id\": \"20\",
            \"legacy\": {\"full_text\": \"just setting up my twttr\", …},
            …
          }}}}
        },
        {
          \"entryId\": \"cursor-bottom-0\",
          \"content\": {\"cursorType\": \"Bottom\", \"value\": \"…\"}
        }
      ]
    }]
  }}}}
}"
       } }
       p {
           "Nothing is taken out on the way. Promoted entries, X's own prompts, every repost of one post, and the posts X shows above a matching reply on Top arrive as X listed them, and "
           code { "f=media" }
           " is X's Media tab as it is. "
           code { "tweet.fields" }
           " and "
           code { "user.fields" }
           " choose from the compact format, so a call that sends either with "
           code { "format=raw" }
           " is refused as "
           code { "invalid" }
           ". Fields about the viewer, such as "
           code { "favorited" }
           " and "
           code { "following" }
           ", describe the account the search ran on, not you."
       }
       p {
           "The shape is X's, and X changes it without notice. "
           "A call that fails still answers in the error shape below, with a status that is not 200. "
           "When X could not fill one field of a page, its own "
           code { "errors" }
           " array arrives beside "
           code { "data" }
           ", under a 200. "
           "Only " code { "/api/search" } " supports " code { "format=raw" } "."
       }
   }
}
