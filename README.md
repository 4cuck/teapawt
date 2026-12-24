# teapawt

A privacy-focused Twitter/X frontend written in Rust.

Public instances: [nitter.cf](https://nitter.cf), [nitter.gq](https://nitter.gq), [xitter.cf](https://xitter.cf), [xitter.gq](https://xitter.gq), [teapaw.org](https://teapaw.org), [teapawt.net](https://teapawt.net), and [teapawt.org](https://teapawt.org).

Live status for those instances: [status.d420.net](https://status.d420.net). Scraping is allowed on them. Ask the operator before scraping any other Nitter instance.

## Features

- **Privacy-focused**: No third-party JavaScript (unless optional Cloudflare Turnstile gates are configured), tracking, ads, or remote fonts
- **RSS feeds**: Subscribe to user timelines, articles (`/{username}/articles/rss`), threads, lists, and search results
- **Followers and following**: `/{username}/followers` and `/{username}/following`, linked from the counts on every profile
- **Communities**: Top, Latest, Media and About, plus members (`/i/communities/{id}/members`), moderators (`/moderators`) and the posts under a hashtag (`/hashtag/{tag}`)
- **Spaces**: `/i/spaces/{id}` shows a Space's host, speakers and state, and plays a live room or its recording
- **Embeds for other sites**: a drop-in replacement for X's `widgets.js`, see [Embedding posts on other sites](#embedding-posts-on-other-sites)
- **Browser-impersonating HTTP/3 & HTTP/2 client (`koon-core`)**: Each account deterministically presents a real desktop browser's TLS, HTTP/2, and HTTP/3 (QUIC) fingerprint (Chrome, Edge, Firefox, Safari, or Opera), including HTTP/3 over SOCKS5 `UDP ASSOCIATE` with automatic TCP/HTTP/2 fallback
- **Separate `search` and `view` account pools**: Search accounts stay isolated from profile and tweet reads, with per-account cookie jars, background NSFW/search-safety filter sync, search auditing, and live imports without restarts
- **SOCKS5 exit pool**: Stable session-to-port pinning, per-port edge-block circuit breaking, and optional fallback exits for HTML 429s
- **Account auto-buy** (optional): when the search budget ceiling stays under a threshold, buys X accounts from a configured seller and splits each delivery between the public search pool and the search-pass pool, see [Account auto-buy](#account-auto-buy)
- **Anti-DDoS gate** (optional): a Cloudflare Turnstile check that goes up by itself while a flood drains the view accounts, and is tuned, switched off, or lifted from the admin panel without a restart, see [Anti-DDoS gate](#anti-ddos-gate)
- **PostgreSQL-backed state**: Account inventory, cookie jars, per-account rate limits, sharded screen-name-to-numeric-id directory, plus optional operational telemetry (`/admin/stats`) and paid search passes (`/search-pass`). HTML pages themselves are not cached in the process
- **FxEmbed-style Discord embeds**:
  - Multiple images displayed in carousel on mobile
  - Videos play directly in the embed
  - Optional GIF transcoding (`ffmpeg` locally or an external transcoding domain)
  - Proper image dimensions for better layout
  - ActivityPub JSON endpoint for rich embeds

## Requirements

- **Rust 1.96.1+** (edition 2024), plus a C/C++ toolchain, `cmake`, and `clang`/`libclang` (required to compile BoringSSL via `koon-core` and `tikv-jemallocator`)
- **PostgreSQL** (**required** — stores accounts, cookie jars, and rate limits; `teapot` will refuse to start if PostgreSQL cannot be reached or before the initial account migration has been run)
- **Twitter/X session tokens** for API access (browser cookies `auth_token` + `ct0`, or OAuth tokens)
- **Optional**: `ffmpeg` on `PATH` for local GIF transcoding (`gifTranscoding.mode = "local"`, the default; falls back to `"off"` if missing)
- **Optional**: SOCKS5 or HTTP proxy exits if X blocks or throttles the server's own IP

## Building

```bash
cargo build --release
```

The crate and main server binary stay named `teapot` so existing configs and process managers keep working. The build produces three binaries in `target/release/`:

- `teapot` — the web server
- `import-accounts` — offline PostgreSQL account migration and import CLI
- `scrape-socks` — optional local SOCKS5 (TCP + `UDP ASSOCIATE`) forwarder for WireGuard/Mullvad exits

## Configuration and Setup

### 1. Create `config/teapot.toml`

```bash
cp config/teapot.example.toml config/teapot.toml
```

Edit `config/teapot.toml`:

- **Set `config.hmacKey`** to a unique secret of at least 32 characters (e.g. `openssl rand -hex 32`). Startup refuses empty, default, or shorter keys.
- Set `server.title` (e.g. `"teapawt"` or whatever you want shown in the navbar).
- Behind nginx or another reverse proxy / TLS terminator, set `https = true`, `publicPort = 443`, and `config.trustedProxies = ["127.0.0.1"]` (or your proxy's IP) so generated links omit the listen port and per-visitor budgets read `X-Forwarded-For` correctly.
- If `ffmpeg` is not installed and you do not want local GIF transcoding, set `mode = "off"` under `[gifTranscoding]` (otherwise startup logs an error and falls back to `"off"`).

### 2. Set up PostgreSQL

PostgreSQL is required for accounts, cookie jars, and rate limits. By default both `teapot` and `import-accounts` connect via peer auth on the local Unix socket:

```
host=/var/run/postgresql user=teapot dbname=teapot
```

Create the role and database:

```sql
CREATE ROLE teapot LOGIN;
CREATE DATABASE teapot OWNER teapot;
```

If you run `teapot` as an OS user other than `teapot`, either map that user in PostgreSQL's `pg_ident.conf`, or override the connection string with `TEAPOT_LIMITS_DATABASE_URL` (standard libpq key=value or `postgres://` URI, without TLS):

```bash
# Example using TCP + password auth
export TEAPOT_LIMITS_DATABASE_URL="postgres://teapot:your-password@127.0.0.1/teapot"

# Or using local peer auth as your current OS user (after `createdb teapot`)
export TEAPOT_LIMITS_DATABASE_URL="host=/var/run/postgresql user=$USER dbname=teapot"
```

All tables are created automatically on connect. See [PostgreSQL](#postgresql) below for the full schema breakdown.

### 3. Seed and migrate accounts into PostgreSQL

`teapot` **never reads `sessions.jsonl` at runtime** — accounts live in PostgreSQL, and the server refuses to start until the one-time offline migration has completed.

1. Create `sessions.jsonl` with your initial Twitter/X credentials (or create an empty file if you plan to import accounts with `import-accounts import` in step 3):

```bash
cp sessions.example.jsonl sessions.jsonl
# Edit sessions.jsonl with your auth_token and ct0 from browser cookies
```

Cookie sessions use `kind = "cookie"` with `auth_token` and `ct0`; OAuth sessions use `kind = "oauth"` with `oauth_token` and `oauth_secret` (give each line in `sessions.jsonl` a unique numeric `id`). Add `"pool": "search"` to any line that should belong to the dedicated search pool; omitting `"pool"` puts the account in the view pool.

2. Run the one-time migration (with `TEAPOT_LIMITS_DATABASE_URL` set if you are not using the default socket/role):

```bash
./target/release/import-accounts migrate
```

This reads `TEAPOT_SESSIONS_FILE` (default: `sessions.jsonl`) and optional `TEAPOT_COOKIES_FILE` (default: `session-cookies.json`), loads the accounts and cookie jars into PostgreSQL, and records the `legacy-v1` migration marker so `teapot` can start.

3. To add more accounts later without editing `sessions.jsonl`:

```bash
# Import into the view pool (profiles, tweets, threads, lists)
./target/release/import-accounts import view-accounts.txt view

# Import into the dedicated search pool
./target/release/import-accounts import search-accounts.txt search

# Show total / search / view account counts
./target/release/import-accounts stats

# Restore a previously demoted batch back to the search pool
./target/release/import-accounts restore-search search-accounts.txt
```

`import-accounts import` (and the live admin upload form at `/admin/import`) accepts:

- `username:...:ct0:auth_token`, `username|...|auth_token|ct0|...`, or `username----...----auth_token----ct0` lines (40-hex `auth_token`, 160-hex `ct0`)
- the same lines with the account's X app token in them, such as `username:pass:2fa:email:emailPass:2faBackup:oauthToken:oauthSecret:auth_token:ct0`. The `oauthToken` (`<user id>-<token>`) and `oauthSecret` are kept, and the account's calls as X's Android app are signed with them, as the app does. Its cookies are kept too, for the calls the app has no query for. The token must have been issued to the Android app's consumer key
- `Cookie: auth_token=...; ct0=...` headers (or bare semicolon-separated cookie pairs)
- JSON objects or arrays (`{ "auth_token": "...", "ct0": "..." }`, `{ "cookies": ... }`, or browser cookie-editor JSON exports)
- Netscape HTTP cookie files

The running `teapot` process automatically reconciles newly imported accounts from PostgreSQL without needing a restart.

**Never commit** a real `sessions.jsonl`, `config/teapot.toml`, `proxies.txt`, `session-proxies.json`, or `donations.json`. Those paths are gitignored.

## Search limits

The search gate decides who may search. **Search limits** (`/admin/stats/search-limits`) apply in every mode, including maintenance and `off`. Each allowance has two rolling caps: the last 60 seconds and the last 60 minutes. Both must have room. Browser and API usage are independent.

| Default plan | Browser (minute / hour) | API group (minute / hour) |
| --- | ---: | ---: |
| Public · live, per IP | 15 / 30 | 15 / 60 |
| Public · degraded, per IP | 300 / 3,600 | 60 / 600 |
| Standard Search Pass | 60 / 240 | 30 / 120 |
| Search Pass with one Boost pack | 120 / 480 | 60 / 240 |

Browser includes search, hashtags, profile search and quotes. The API group combines HTTP JSON (compact and raw), WebSocket, search RSS and agent search. Public API-group limits apply only to RSS and agents where permitted; JSON and WebSocket still require a pass. Public live and degraded histories are separate. Enabling [degraded search](#page-store) does not change access or pass limits.

When a free live browser search hits either cap, the 429 page shows when to retry for free, the current Search Pass price and browser allowance, and links to buy or sign in. Infinite scroll keeps the results and the next-page link in place.

Change `[searchLimits]` on the admin page, pause new purchases or restore file settings without resetting usage. Changes are saved in PostgreSQL separately from the gate. Older saved settings keep their `standard` and `boost` API limits. Missing browser and public limits use the configuration file or the defaults above.

**Search activity** shows quota decisions by plan and interface over the last minute, 15 minutes, hour or since restart. **Allowed through** means the local quota let the request proceed, not that X returned results. **Blocked by quota** means the request was stopped here with HTTP 429 and a `Retry-After` in seconds (`retry_after` on WebSocket). Minute only, Hour only and Both sum to total blocks. Shared IP is the subset where the network required a longer wait than the individual pass. A retry is another check, not another user.

**Recent search 429s** (`/admin/stats/search-limits#search-429s`) shows when and where a request was blocked. Filter by interface, trigger or pass ID. For quota blocks, the log preserves the plan, minute and hour usage, limits and wait times at the decision, including the shared IP window if enabled. Other causes such as upstream throttling, verification and WebSocket concurrency are labeled separately. The log holds at most 512 events from the last hour in memory and records route templates, not search text, keys or IP addresses. It starts empty on restart.

Searches count by page, including infinite scroll, empty results and failed fetches. **Cached Quotes pages are exempt**: after the access checks, the Quotes tab can serve a fresh cached page even when the browser allowance is exhausted. This includes cached degraded results. A miss or stale page requires quota before fetching a replacement. **Explicit community-only Search Pass API searches are also exempt**, including cursor pages. Other search routes still count cache hits. Challenges, gate and quota refusals, internal retries and non-search reads do not consume slots.

On a local quota 429, `X-Teapot-Search-Window` and the API's `errors[0].quota.window` identify `minute`, `hour` or `both`. The quota object gives the limit and wait in seconds for each window; `retry_after` is the longer wait. On WebSocket, read `body.errors[0].quota`.

For private arrangements, open **Account overrides** on the same page and find an active Search Pass by username, email or `#ID`. Set browser and API caps separately (up to 10,000/minute and 60,000/hour each) or **Set unlimited** for both. Older custom limits apply to each group until edited. The optional last day is inclusive in UTC; blank means until removed. Changes are stored on `pass_accounts` and take effect immediately, including on existing sockets. They do not reset usage, extend a pass, change billing, grant maintenance access or remove upstream and infrastructure limits. The override applies only while the pass is active. Removing it or reaching the end date restores the current plan. An existing Boost keeps its normal clock; new Boost sales are unavailable on overridden accounts.

### Search Boost packs

Active customers can buy additional capacity on `/search-pass#search-limits`. `browserBoost` and `boost` specify the **totals with one pack**. Each pack adds the difference from `browserStandard` and `standard` respectively: by default +60/minute and +240/hour for the browser, +30/minute and +120/hour for the API. The default maximum is 16 packs. A pack lasts 31 active pass days, pauses if the pass lapses, and resumes on renewal. Packs expire independently and never renew automatically or extend the base subscription.

The price per pack starts at 95% of `boostPriceCents` and rises linearly to that ceiling at `fullPriceAt` active Boost customers ($5.99 to $6.30 at 20 by default, rounded to cents, $1 minimum). At these defaults a pack adds one pass worth of capacity for less than a second $6.70 subscription. Each active buyer counts once, regardless of quantity. Pending orders and lapsed passes do not count. Set `fullPriceAt = 0` for fixed pricing. The server rechecks the offer before checkout; a changed offer must be reviewed again. Each order locks the quantity and total price. Only verified payments grant packs. Pausing sales or reducing `maxPacks` does not revoke paid packs. If concurrent paid orders exceed the cap, surplus packs extend the earliest expiring slots.

### Shared limits

An active pass shares each allowance across its keys, sessions and whitelisted addresses. A verified key takes precedence over a signed-in session, then a listed address. With `sharePassIp = true` (default), ordinary paid passes also share per-IP histories (IPv6 /64), one per group, checked against the requesting pass's limits. Switching passes on one connection does not add their allowances together. This can affect independent customers behind the same NAT and cannot link unrelated accounts on different networks. Public searches use separate IP allowances. Make sure `trustedProxies` is correctly configured.

The bounded rolling histories are per server process and start empty on restart; they store timestamps, not search terms. Requests served entirely at the CDN do not reach this limiter.

[X API pricing](https://docs.x.com/x-api/getting-started/pricing) lists $0.005 per billable post, not per request. Twenty billable posts would cost $0.10, or about 67 full pages for $6.70. The search limits above are local capacity policies, not X quotas or monthly cost guarantees.

## Search Pass: WebSocket and replies

`GET /api/tweets/{id}` returns the focal post. `GET /api/tweets/{id}/replies` returns a `data` array of reply chains flattened in display order, including nested replies. It excludes the focal post, ancestors and the separate author continuation. Use `in_reply_to_status_id` to identify direct replies. The usual `tweet.fields` and `user.fields` apply. Omit `cursor` initially; then URL-encode `meta.cursor` for the next GET, keeping `ranking` (`relevance`, `recency` or `likes`) fixed. Stop when the cursor is absent.

Connect to `wss://<instance>/api/ws` with `Authorization: Bearer <Search Pass key>` or `X-Api-Key: <Search Pass key>` in the upgrade request, or connect from a whitelisted IP. Do not put keys in the WebSocket URL. Cookies alone are not accepted. A browser must use the same origin and a whitelisted IP.

Every Search Pass data GET has a WebSocket `op`. See `/api#websocket` for the full table or `/api/openapi.json` for `x-websocket-op` on each GET and `x-websocket-operations` on `/api/ws`. Send one JSON object per text message. Use the same path and query parameter names as HTTP, all at the top level. IDs must be strings; `count` can also be an integer and `ids` can be a comma-separated string or an array of ID strings.

| HTTP GET | WebSocket example | Result |
| --- | --- | --- |
| `/api/communities/{id}/tweets` | `{"op":"community_tweets","id":"1500000000000000001","ranking":"latest"}` | One community’s posts, latest or top |
| `/api/users/{username}/with_replies` | `{"op":"user_with_replies","username":"nasa"}` | The account’s posts and replies |
| `/api/users/{username}/reposts` | `{"op":"user_reposts","username":"nasa"}` | The account’s reposts |
| `/api/communities/search?q=rust` | `{"op":"community_search","q":"rust","f":"latest"}` | Limited post search across communities |
| `/api/explore` | `{"op":"explore_tabs"}` | The tabs `explore` takes, as `tab` and `label` |
| `/api/explore/{tab}` | `{"op":"explore","tab":"news"}` | Ordered `header`, `trend` and `tweet` rows in `data` |
| `/api/timeline` | `{"op":"timeline_sections"}` | The sections `timeline` takes, as `section`, `label` and `group` |
| `/api/timeline/{section}` | `{"op":"timeline","section":"nfl"}` | Posts of one section of `/timeline` in `data` |
| `/api/trending/{id}` | `{"op":"trending","id":"1900000000000000011"}` | Story details and related topics in `story`, posts in `data` |

Use `community_search` for the community-only source behind degraded search, even when the live search allowance is exhausted or search maintenance is active. It never runs or returns a full `SearchTimeline` search. It has no local pass, shared-IP or `clientBudget` charge. Authentication, global API maintenance, concurrency and upstream limits still apply. Use `f=latest` (default), `top` or `media` and the usual post filters, fields and cursor. Responses include `meta.notice`. People, lists and `format=raw` are not supported here. This opt-in does not depend on the public degraded-search switch or change `/api/search`.

Explore always has the `for-you`, `trending`, `news`, `sports`, `entertainment` and `highlights` tabs. `/api/explore` (`explore_tabs`) also lists any X has added, from the stored tab directory, so it never calls X. On a `type: "trend"` row, use `story_id` as the `trending` ID if present; otherwise use `query` as a search seed. Keep the same ID or tab when passing `meta.cursor` back. These reads and the timeline reads above do not spend search quota.

On `search`, `f` picks the order for each request: `latest` (default) is newest first and `top` is X's ranking. On Top, X lists a matching reply under the posts it answers. Only the posts that matched are returned, except with `format=raw`. A page has up to 20 results and there is no `count`: every search asks X for 20, as X's own web client does. `q` goes to X unchanged, unless X has refused that exact string before; then `include:nativeretweets` is put in front of it. Compact answers are stored per query, tab and cursor for 5 minutes (10 for a cursor page), and a stored answer still spends one search. Letter case in the query does not separate stored answers except for `OR`, which X reads as an operator only in capitals. `format=raw` is never stored. An administrator can turn it off, and then it is refused as `invalid`.

A post X returned always has `metrics.replies`, even at 0. The other counts are left out at 0. `conversation_id` is on every post whose conversation is known, and a post that is not a reply names itself.

```json
{"op":"search","request_id":"s1","q":"rust","f":"latest"}
```

```json
{"op":"tweet","request_id":"t1","id":"20"}
```

```json
{"op":"replies","request_id":"r1","id":"20","ranking":"recency"}
```

```json
{"op":"tweets","request_id":"b1","ids":["20","21"]}
```

```json
{"op":"followers","request_id":"f1","username":"nasa","count":50,"user.fields":"verified"}
```

```json
{"op":"recommendations","request_id":"u1","username":"nasa"}
```

Answers look like `{"request_id":"r1","status":200,"body":{"data":[],"meta":{"result_count":0}}}`. `body` is the HTTP JSON, including `errors` on failure. Send `body.meta.cursor` as an unencoded string for the next socket page. Use unique `request_id` strings for concurrent reads: up to four can finish out of order. Requests are limited to 16 KiB. Each operation uses the HTTP admission pool and 45-second deadline. Open sockets are separately capped at `server.httpMaxConnections`.

Keep reading frames and let your client respond to control Pings (every 20 seconds; the server closes after 60 seconds without a Pong). Pings do not extend the operation deadline. Allow at least 60 seconds per response; [Cloudflare can disconnect a healthy socket](https://developers.cloudflare.com/network/websockets/). Reconnect with jittered exponential backoff and retry only unanswered reads. There is no replay or deduplication across connections. Respect `retry_after` in seconds on 429. Check credentials after 401. A 503 has no `retry_after`: retry `unavailable` with backoff and wait out `maintenance`.

In `browser_maintenance`, the same active account keys approved for `/api/search` can run WebSocket `search`. IP-only connections cannot use this exception. Changes to approvals take effect on open connections. `admin_only` still pauses WebSocket `search` for everyone. `community_search` and all non-search reads work in either search maintenance mode. Global `apiMaintenance` refuses upgrades, blocks reads and closes connected sockets.

### Reverse proxy and Cloudflare Tunnel

Include `ops/teapot-websocket.conf` in the Teapot `server` blocks. It expects an `upstream teapot` and this map in `http {}` (only once):

```nginx
map $http_upgrade $connection_upgrade {
    default upgrade;
    ''      close;
}
```

Forward only the verified client address. When using Cloudflare Tunnel, restrict origin access to trusted peers, configure nginx real-IP handling for them, and trust only nginx in Teapot. Never use a visitor-supplied `X-Forwarded-For` as an IP grant.

For a locally managed tunnel with `http2Origin: true`, merge the matching entries in `ops/teapot-websocket-ingress.yml` **before** the existing hostname routes. Set the service to the nginx origin; keep the existing TLS configuration, non-WebSocket routes, and final catch-all. Only `/api/ws` needs HTTP/1.1 Upgrade. Check WebSockets is on for each Cloudflare zone. Run `nginx -t` with the service's prefix and configuration, `cloudflared tunnel --config <file> ingress validate`, and `cloudflared tunnel --config <file> ingress rule https://<host>/api/ws` before rollout. Verify ordinary HTTPS paths still select the original service. Gracefully reload nginx and roll the tunnel connectors with a healthy replica where available; restarting a connector drops its long-lived connections.

## Response times

`server.httpMaxConnections` (default 100) limits requests being handled across **all routes together**. The 45-second deadline starts before waiting for a slot and ends when the response headers are ready. A timeout returns HTTP 408. Streaming the body does not hold a handler slot.

- `/admin/stats` separates **answered latency** (successful and empty search results, including admission time) from **all completed latency** (also challenges, redirects, refusals and failures). Redirects still count as successful navigation but not timed answers. The additive schema upgrade runs at startup; old minutes have no answered timing, not zero latency. The live route table shows queue, handler, body and total p50/p95/p99 for the last 60 seconds (up to 1,024 samples per route on this process). Body timing ends when the server takes the last frame or the stream ends early, not when the visitor receives it. Only route templates are recorded.
- Buffered API requests have a five-second total budget, including header attempts and body reads. The HTTP layer applies the header deadline to both GET and POST, and does not replay POST on timeout. The minute log reports failed attempts alongside successes and includes them in latency percentiles and the maximum.
- Each media client allows 24 active HTTP/1 streams per origin. Waiting for a slot is limited to 250 ms; a full queue returns 503 instead of retrying the wait. The minute log separates these waits from slow upstream headers. Media relays retain a 60-second **idle** timeout, so a progressing video can play longer.
- An unclassified upstream 403 is a terminal, non-cacheable 403 (`upstream_forbidden` in JSON). Concurrent waiters share the refusal, never its body. It cannot trigger a stale fallback. The minute log counts these denials instead of printing each response.

For Nginx, include `ops/teapot-cache-policy.conf` once in `http {}`. In the Teapot HTML, RSS, media, static and metadata locations use `proxy_hide_header Cache-Control;` and `add_header Cache-Control $teapot_page_cache always;` together. Keep private routes explicitly `no-store`. The policy prevents shared caching of errors, non-read methods, cookies and private responses. It preserves the upstream policy for HLS playlists. Validate with the running instance's own `nginx -t` before a graceful reload.

## Account Pools, Rate Limits, and Cache

- **Separate `search` and `view` pools**:
  - `view` accounts serve profiles, timelines, tweets, threads, lists, and communities. They are never used for `SearchTimeline`.
  - Paid `community_tweets` and `user_with_replies` reads prefer the dedicated `view-pass` pool and can fall back to public view capacity. The `search-pass` pool is for live `SearchTimeline` requests. The separate community-only search uses the same view accounts as the public degraded fallback.
  - `search` accounts (`"pool": "search"` or imported into `search`) serve `SearchTimeline` only and are kept out of profile/view reads, except for self-service settings writes that turn off X's sensitive-media and search-safety filters.
  - Newly added search accounts are verified by a background audit before visitor traffic uses them, so you need at least one account in the `view` pool for profiles/tweets and at least one in the `search` pool if you want search to work.
- **Search accounts take turns (round robin)**: every `SearchTimeline` call goes to the search account whose last search is the longest ago, so no account is handed a second search until every other account that can take one has been handed one. With 2,000 search accounts that is 1,999 searches on other accounts between two on the same one. This holds with search pacing on or off.
  - Any number of searches go out at once, each on a different account: the next ones in the rotation. A search does not wait for another search to be picked or answered. The only ceiling is one search in flight per account, so a search waits only when every ready account is already mid-search.
  - An account that is resting, rate limited, paced or unverified is passed over and keeps its place, so it goes first once it is back. An account that is mid-search is skipped too; it took its turn when the search was handed to it. A failed search counts as a turn, and so does a search made by the background audit.
  - The `search` and `search-pass` pools each go round their own accounts, and `GET` and `POST` searches share one rotation. Which proxy exit an account leaves through, and how much of its 15-minute window is left, do not move an account from its turn.
  - Each account's turn is saved with its limits in Postgres, so a restart goes on with the rotation where it stopped. View calls are not rotated this way: they are picked by calls left, exit speed, and warm connections.
- **`maxConcurrentReqs`** is **per account**, not global (default: `2`). An account already at its cap is skipped and another account is used immediately.
- **`clientBudget`** caps how fast one visitor IP can spend upstream X calls. Media, static assets and explicit Search Pass community-only searches are free.
- **No in-process HTML cache**: The app renders HTML per request. The CDN can cache eligible responses.
- **Page store** (optional, `[pageStore]`): a separate Postgres database caches parsed profile pages and other answers across routes. See [Page store](#page-store).
- **Search refusals, suspensions, and denylist**:
  - An empty search 404 briefly rests the account instead of permanently banning it; confirmed search refusals demote the account to the `view` pool, and a periodic background probe can reinstate demoted accounts if X allows them to search again.
  - Dead credentials are HTTP `401` or `403` with code `326`. Confirmed suspensions (`403` code `64`) leave search and retire if view reads also fail. Stale `ct0` tokens are refreshed from CSRF rejections or can be replaced from `/admin/stats`.
  - X refuses a suspended account every community call and still shows it profiles. A suspended account is never handed a community call or a list call. A community or list call X refuses (`403` code `64`) marks the account suspended without retiring it, and the request goes to another account. A refused settings write is not that mark: X refuses the write to accounts it still answers lists and communities for.
  - Queries rejected by X's Search Content Control denylist (`QueryDenylistedFailure`) are recorded in `search-denylist.json` (`TEAPOT_SEARCH_DENYLIST`) and automatically retried with `include:nativeretweets`.
- **Live GraphQL query IDs**: `teapot` fetches current GraphQL query IDs and feature flags from X's web client bundles and persists them to `graphql-ops.json` (`TEAPOT_GRAPHQL_OPS_FILE`).
- **Live GraphQL query IDs, kept without upkeep**: a new X build is read as soon as any account's homepage shows it (not at the next hourly look), a call whose operation has never been read waits briefly for the first read instead of sending the compiled id, and the Relay artifacts teapot sends (`CommunityQuery` and the community member and moderator lists) are read like the rest. The ids compiled in `src/api/endpoints.rs` are only what a first start has before that read.
- **The verb a query goes out as**: X's web client sends `SearchTimeline` as a `GET` (52 of 52 searches in the Chrome recordings of 2026-12-16 and 2026-12-18, each answered `200`), and X answers it as a `POST` too, against a window of its own. `[searchPacing].requestMode` picks: `get`, `post`, or `both`, which sends the `GET` and falls back to the `POST` on another account when the `GET` is refused, comes back empty, or is spent. This file used to say that X does not answer a cookie session's `GET` search; that has not been tried again since the request was matched to the browser's, so `both` is the mode to try it in. `ListLatestTweetsTimeline` (a list's posts) goes out as a POST: its GET comes back as an empty `404`, whichever account asks. A `POST` names its query id at the end of its body, as the web client's do.
- **Which client calls go out as**: X's web client or its Android app, switched live on `/admin/stats/pacing` or set with `[graphqlMethods].sendAs`: `web`, `android_search` (the app for searches) or `android` (the app for searches, profiles, posts, replies and reposters). The app has queries of its own on `api.x.com`. They are sent over its TLS and HTTP/2, with its headers, a guest token and a Pixel's user agent, and `teapot` turns the answers into the web client's shape. X counts them apart from the web client's: 50 calls in 15 minutes for each query, 187 for a post's page. It answers suspended accounts through them too, and those are asked first. The app is not given a profile's number of likes and media, so a profile page leaves them out. Follower lists, lists, communities, Explore, articles and Spaces stay the web client's. So do raw searches (`format=raw`), whose answer is X's own bytes, until `[graphqlMethods].rawSearches` or the same page says otherwise: `web` keeps them there, `same` sends them as the app too and answers in the web client's shape, and `off` refuses them. The two settings that hide posts from a new account are turned off as the app as well, so importing an account no longer opens x.com as a browser for it. One of them, "Hide sensitive content", has no switch in the app, which can still write it; X answers that write with nothing, so it is read back. Accounts are signed in with their web cookies, and without the proof the app sends that it runs on a real phone, which `teapot` cannot make. X answered without it on 2026-12-22 and may stop. An account refused such a call sits it out for an hour and has nothing else held against it, and nothing falls back to the web client by itself.

## Account auto-buy

Search accounts wear out, and the search budget ceiling on `/admin/stats` falls with them: it is the number of verified search accounts times X's documented 50 calls per 15 minutes. With a seller configured, `teapot` refills the pools by itself.

```toml
# config/teapot.toml
[autobuy]
apiKey  = "tsa_live_..."
baseUrl = "http://203.0.113.7:5000"
```

The seller has to speak the "Twitter Seller API v1": `X-Api-Key` authentication, `/wallet/balance`, `/stock`, and `/orders` with an `Idempotency-Key`. Everything else is set on `/admin/stats/autobuy` (**Account auto-buy** in the admin sidebar) and stored in PostgreSQL:

- **When**: the ceiling has to stay under *Buy under* (default 2,000 searches/min) for *Stay under for* minutes. Accounts are then bought until the pools hold enough for *Refill to* (2,300). Accounts already in the pools count towards that while they wait to be verified, for up to three hours, so nothing is bought twice.
- **What**: the cheapest X accounts in stock (`web`, `android`, `ios`) under *Highest price each*. Microsoft mailboxes (`email`) are never bought. A product never bought before gets a small trial order first; if its lines do not import as accounts it is blocked until an operator allows it again.
- **How much**: each order is cut to the stock, *Largest order*, the *Daily budget* (any 24 hours) and the wallet balance above *Keep in wallet*. An optional *Coupon code* (`couponCode`) is attached to each order; if the seller refuses it, the order is automatically retried without the coupon under a fresh idempotency key.
- **Where**: *Public pool share* of each delivery (default 3%) goes to the public `search` pool, the rest to `search-pass`. The share is exact over time: fractions of an account carry over to the next delivery.

The page also shows the wallet balance, the seller's stock, what was spent and bought over 24 hours, 7 days and 30 days, and every order. *Buy* places an order by hand under the same caps, and switching *Buy automatically* off leaves the buyer watching and saying what it would do.

Orders are safe to interrupt. Each is written to PostgreSQL with its idempotency key before the seller hears of it, and a request that got no clear answer is repeated under the same key, so it is charged at most once. A delivery is kept until it is imported, and accounts already in the pool are skipped. An order whose outcome stays unknown stops all buying until an operator dismisses it on the dashboard.

### X Login — signing accounts in

The same page has an **X Login** tool for accounts you already hold. Paste `username:password:2fa_secret` lines and the seller's X Login service (`/x-login/*`, same `X-Api-Key`) signs each into X and returns its `auth_token` and `ct0`, which are imported into the pools under the same *Public pool share* split. The seller charges only for logins that succeed or definitely fail (wrong password, suspended, locked, 2FA failed); our-side errors and invalid 2FA secrets are free, and the up-front reservation is refunded down to what was billed.

Each job is written to PostgreSQL with its idempotency key and the pasted lines before the seller hears of it, so a job is created at most once and survives a restart; its lines are dropped as soon as the seller has them. A job polls until the seller is done, then its successful sessions are downloaded and imported. *Cancel* stops a running job: lines already signed in are still charged and imported, the rest is refunded. The page shows the price, how many sessions have been signed in, what was captured and refunded, and every recent job.

## Anti-DDoS gate

Every profile page costs a call on one of the view accounts. When a flood spends them, the first page of a timeline has to leave `UserTweets` for a fallback timeline, and the share of first pages that had to is what the gate watches. With both keys set under `[turnstile]`, a Cloudflare check goes up in front of every visitor without a search pass while that share is at or over the trigger, and comes down again by itself.

```toml
# config/teapot.toml
[antiDdos]
enabled            = true
automatic          = true
floodPercent       = 50 # this share of first pages off UserTweets...
floodWindowMinutes = 15 # ...over this many minutes puts the check up
floodHoldMinutes   = 15 # and it stays up this long after the last flooded report
```

The share is taken over `floodWindowMinutes`, and 15 is X's rate-limit window. A pool that is being spent gets its calls back on that beat, and in the minute before it does every account is spent: judged alone, that one minute reads 99% with no flood at all. `sustainedPercent` for `sustainedMinutes` in a row is a second, lower trigger (`0` turns it off). Networks in `blockedAsns` are asked on every page, and a country in `watchedCountries` while it loads more than `surgePerMinute` pages a minute. One solved check lets an address through for `passMinutes`.

`[antiDdos]` is only where these start. They are changed on `/admin/stats/antiddos` (**Anti-DDoS** in the admin sidebar) while the site runs, and nothing there takes a restart:

- **Every setting** above is in force from the next request, the switch that turns the whole gate off included.
- **Lift the check now** takes down a check that went up by itself, for a flood or for a surging country, and starts the readings over, so the same minutes cannot put it straight back.
- **What is saved** is stored in PostgreSQL and stays in force across restarts, over the file. *Use the configuration file* forgets it.

### Feed readers

A Search Pass gets through the check on every page and every feed, by any of a signed-in browser, a whitelisted IP or an API key. A feed reader that can send neither cookies nor headers takes the key in the feed's address: `/{username}/rss?key=tpk_…`, or `&key=` after another parameter, as in `/search/rss?q=rust&key=tpk_…`. Only the RSS routes read a key there, and they answer such a request `no-store`.

That address is as good as the key, so keep it out of the access log. For Nginx, put this once in `http {}` and log `$teapot_log_args` where the format has `$args`:

```nginx
map $args $teapot_log_args {
    default $args;
    ~*tpk_  "(search pass key)";
}
```

## Proxies

### SOCKS5 exit pool

When `socksProxiesFile` is configured, API calls, script-chunk fetches, and media fetches (`/pic`, `/video`, `/gif`, round-robin across healthy exits) all leave through those exits so no upstream request uses the server's own IP. Without `socksProxiesFile`, media uses the optional HTTP `proxy` / `proxyAuth` setting (or direct).

```bash
cp proxies.example.txt proxies.txt
# one host:port:user:pass per line
```

```toml
# config/teapot.toml
socksProxiesFile   = "proxies.txt"
sessionProxiesFile = "session-proxies.json"
```

All lines in `proxies.txt` must share one hostname (different ports are the rotating exits). On startup `teapot` probes that host's A records (when there is more than one) and picks the lowest-ping IP. Each account stays on a stable port: existing pins in `sessionProxiesFile` (`{ "sessionId": port }`) are read if present (read-only), and all other or newly imported sessions deterministically map to a port from the sorted port list.

An exit that X's edge turns away (an HTML 429 that names no wait) or that responds far slower than the rest of the fleet is parked temporarily with exponential backoff while traffic continues through the remaining healthy ports. Cloudflare's rate-limit page, which does name its wait, is not the exit's doing and parks nothing (see below). Cloudflare IP blocks are written to `disabled-proxies.txt` (`TEAPOT_DISABLED_PROXIES_FILE`) and lapse automatically after 3 hours.

#### Cloudflare's rate limit on a visitor, and the clearance cookie

X's edge (Cloudflare) limits a *visitor*: the calls that carry Cloudflare's clearance cookie (`cf_clearance`, what a browser is handed for passing the JavaScript check on x.com) from one address and one browser fingerprint. Whichever accounts' cookies those calls carry, they are one visitor to it, and one visitor may ask one GraphQL query about sixty times a minute. Past that, every such call is answered for a minute with the "Error 1015 – You are being rate limited" page: an HTML `429` with a `retry-after` that counts down from 60. Calls that carry no clearance are not counted with them: through one exit, with a query nothing else was sending, the ban came after some 85 calls every time the cookie was sent, and 1,560 calls in eighty seconds were all answered when it was not.

`teapot` mints a clearance for a Chrome account before it searches or writes its settings (`searchClearance`). It is sent with a search, with those settings writes and with Cloudflare's own challenge, and with nothing else (`takes_clearance` in `src/api/cookies.rs`). Sent on every call, as it used to be, it made the dozens of Chrome accounts behind each exit one visitor asking for a post seven times a second: every exit was banned from every busy query forty to fifty times an hour, a thousand calls a minute were refused, and each refusal was taken for X refusing the account.

Should the page be met all the same, it is not held against the account: the account sits that query out for exactly as long as the page says, the call is sent again on an account behind another exit, and nothing is counted towards a longer rest or a move to another pool. The minute's log then names the query (`exit limits TweetDetail: 12 calls refused with the edge's rate-limit page, in 3 bans after 240 calls in ten seconds each; …`). With the clearance kept to where it belongs there should be no such line.

### Time zone

X's web client sends the browser's IANA time zone on every API call (`timezone: America/New_York`). `teapot` sends it for every cookie account, where the browser does in its header order. Set it to where your exits are:

```toml
# config/teapot.toml
timezone = "America/New_York"
```

For exits that are not all in one place (residential proxies, mostly), have each exit asked where it is:

```toml
timezoneFromExit = true
timezoneLookup   = "https://get.geojs.io/v1/ip/geo.json"
```

Each exit (each SOCKS5 port, and each residential sticky session) is then asked once, through itself, for the time zone of the address it leaves from, and the accounts behind it say that zone. The lookup sees only the exit's address, never an account's cookies. It is asked again every six hours, since the address behind a residential session changes; `timezone` is what an account says while its exit cannot be asked. Any service that answers a zone as plain text or as JSON under `timezone` works.

### Fallback proxies (direct mode)

When running directly without `socksProxiesFile`:

- `apiProxy` (with `proxyAuth`) is an HTTP proxy tried only after a direct request gets an HTML 429.
- `fallbackProxiesFile` accepts a list of `http://user:pass@host:port`, `socks5h://user:pass@host:port`, or `host:port:user:pass` (HTTP) exits sharing one gateway hostname. At startup `teapot` probes the gateway (requiring ≤20 ms RTT) and rotates through those exits on HTML 429s.

### Transport (`koon-core` & `scrape-socks`)

Outbound requests use `koon-core` with per-account browser profiles (Chrome, Edge, Firefox, Safari, Opera). At startup `teapot` handshakes with `x.com` to pick the newest version per engine that X accepts. API calls pre-seed `Alt-Svc` for `x.com` and `api.x.com` to negotiate **HTTP/3 (QUIC)** — including over SOCKS5 `UDP ASSOCIATE` — with automatic TCP/HTTP/2 fallback when UDP is unavailable on a proxy. Media fetches use HTTP/1.1.

The repo also includes `scrape-socks`, a local SOCKS5 forwarder supporting both TCP `CONNECT` and `UDP ASSOCIATE` (including chaining through Mullvad's in-tunnel SOCKS5 relay):

```bash
./target/release/scrape-socks /path/to/map-file
```

Map lines have the form `<port> <user> <password> <bind_ip> [via]`. It listens on `127.0.0.1` plus any addresses listed in `SCRAPE_SOCKS_LISTEN`.

## PostgreSQL

All tables are created automatically in the target database (default: `host=/var/run/postgresql user=teapot dbname=teapot`, overridden by `TEAPOT_LIMITS_DATABASE_URL`). There is no JSON fallback for accounts or rate limits — PostgreSQL must be reachable when `teapot` starts.

| Tables | Required? | Purpose |
| --- | --- | --- |
| `account_sessions`, `account_cookies`, `account_migrations`, `account_import_batches` | Yes | Account inventory, pool assignments, per-account cookie jars, migration markers, and import history |
| `session_limits` | Yes | One JSONB row per account for rate limits, refusals, suspensions, and filter flags (batched upserts) |
| `user_ids` | Best-effort | Lowercase screen name ↔ numeric id directory so profiles can request header and posts in parallel. Each name is read from its own row when asked for, and the million used last are also held in memory (memory only if the database is unavailable). With `[pageStore]` enabled it is kept in the page store's database instead, or wherever `TEAPOT_IDS_DATABASE_URL` says |
| `stats_minute_buckets`, `stats_restrictions`, `stats_account_events`, `stats_search_account_minutes` | Best-effort | 30-day operational telemetry for `/admin/stats` (optional separate DB via `TEAPOT_STATS_DATABASE_URL`) |
| `pass_accounts`, `pass_orders`, `pass_sessions`, `pass_ips`, `pass_keys`, `pass_search_limits` | Best-effort | Paid search passes and boosts (`/search-pass`), search limits, whitelisted IPs, keys and the `admin` login |
| `autobuy_settings`, `autobuy_orders`, `autobuy_products`, `autobuy_login_jobs` | Only with `[autobuy]` | Account auto-buy settings, the ledger of every order, which seller products import, and X Login jobs. Nothing is bought while this cannot be written |
| `anti_ddos_settings` | Best-effort | The Anti-DDoS settings saved on `/admin/stats/antiddos`, one JSONB row, read over `[antiDdos]` at start. Without it the gate runs on the configuration file |
| `first_pages`, `answers`, `store_minutes` | Only with `[pageStore]` | The page store, in the separate database `TEAPOT_STORE_DATABASE_URL` names. See [Page store](#page-store) |

### Page store

The store uses two sets of daily partitions. `first_pages` holds compressed snapshots of profiles, including their posts and photo rails. `answers` holds other parsed results. Reads use the newest applicable row, skipping future partitions. [Scheduled maintenance](#scheduled-cache-maintenance) can subdivide answer days and compact older profile days without changing the lookup keys or extending freshness.

- **Degraded search for free visitors.** Enable it on `/admin/stats/search-gate/maintenance#degraded-search` or set `maintenanceCacheOnly = true` under `[searchGate]`. Despite the historical name, this setting is independent of maintenance and survives mode switches. In `turnstile`, visitors still complete verification; in `off`, search is open. In `browser_maintenance` it applies when public search is allowed. It never opens a restricted mode or changes Search Pass access to live search. Free searches use a stored page for the same query, tab and cursor within `pageStore.answerHours` (at most 24 hours). Post searches can fall back to limited community results. People and lists require a cached page. If no results are available, the server returns HTTP 503 with `X-Teapot-Search: cache-miss`.
- **Memory tier.** `memoryMb` is a per-process budget in MiB, off by default. When enabled and serving, a sharded LRU holds compressed copies for at most three minutes. It charges for bytes and entry overhead, grows on demand, and does not cache HTML. Database writes invalidate the affected copy. Original timestamps, opaque keys, checksums and account visibility still apply on hits. A writer can reuse a recent comparison or a confirmed database miss; a reader never treats that hint as a negative cache entry.
- **Profile headers and reposts.** Recently verified account records can serve other tabs for three minutes without loading the entire timeline. With answer caching on, an empty first Reposts page can be remembered for 60 seconds in memory only. This requires a matching verified header, explicit public visibility, and an empty entry list followed by bottom termination. Hints, cursor-only pages and partial responses do not qualify. Empty HTML, scroll and RSS responses are always `no-store`.
- **Optional profile details.** A stored page missing thumbnails checks the cached media tab, without reading the profile again or making a media request. This lookup and cached author details share 20 ms. If the tab is unavailable, the page can show thumbnails from the author's own visible posts.
- **Batch reads.** The store looks up sets of post IDs and author records together, so waiting for a slow database does not cost a separate timeout per item.
- **The profile again**, page or feed. X is asked for the account record only (`UserByScreenName`, about a kilobyte). When its post count, media count, pinned post and handle are the ones stored with the page, the stored page is served, and `UserTweets` and `UserMedia` are not called. When one has moved, the posts are read from X and the page is stored again; the photo rail is read again only if the media count moved.
- **The profile when X is not answering.** If X refuses the account record for want of quota, or X or the way to it fails (a timeout, a status in the five hundreds), the stored page is served as it is (`profile.served_x_refused`, `profile.served_x_failed`). If the record arrives, says there is a newer page, and X then fails to send the posts, the stored page is served under the new record (`profile.served_old`). It is not served when X says the account is suspended, protected or gone, nor when this server has turned the caller away itself.
- **Headers and recently checked profiles.** After a new page or matching account record, the store can serve the profile and its header for three minutes without another check. Tabs cache their own posts separately.
- **Quiet profiles.** If the newest post or repost was at least a week old at the last check, the no-check window can extend to a fiftieth of that silence, capped by `quietHours`. With `quietHours = 24`, a week of silence gives about 3.4 hours, and fifty days gives one day. Header counts reflect the stored snapshot.
- **The page of a post that is on a stored first page**, when the post had no replies and answers no other post: that page is the post alone, and X is not asked at all. A stored reply count is gone by for a tenth of the age the post had when it was stored, and ten minutes at least.
- **That post's retweeters**, when it was stored with no reposts, on the same terms.
- **Other cached answers.** Post pages and retweeters stay fresh for a tenth of the post's age (at least 15 minutes), first pages of profile tabs/lists/communities/follows for 15 minutes, Explore feeds for 10 minutes, and most cursor pages for up to `answerHours`. On a transient failure the store can use a copy past its normal freshness window. `answerHours` (at most 24) is a rolling age limit even for that fallback. A whole partition can remain on disk longer.

An answer waiting for a batch insert is readable from the bounded write queue. It shares the writer's compressed bytes and follows the same key, age and visibility rules as a database hit. The queue entry disappears when the batch succeeds or fails. Stale results stay compressed unless needed for a fallback.

Nothing is served for an account once X has shown it protected, suspended, gone or without posts, and a post's page and its retweeters are not answered from the store once X has shown nothing of the account for a day. An account that goes protected is therefore read here for a day longer at most, or for `quietHours` if that is more. What X last said about each account is held in memory and is lost at a restart, which costs one question to X per account.

```toml
# config/teapot.toml
[pageStore]
enabled     = true
serve       = true   # false keeps pages without serving any
maxGb       = 1000
memoryMb    = 1024   # per process, 0 disables the in-memory tier
quietHours  = 24     # 0, the default, disables the extra window for quiet profiles
answerHours = 24     # 0, the default, keeps only first_pages
audit       = false  # optional background comparisons
```

The counts go to the log once a minute (`page store: ...`) and to `store_minutes`. With `audit = true`, one in fifty eligible profile, standalone post and empty retweeter results is compared with a fresh answer after serving. Audits are off by default.

```sql
-- psql "host=/var/run/postgresql port=5433 user=teapot dbname=teapot_cache"
TABLE store_totals;
-- Last 24 hours. Queue hits are already included in the *.served counts.
SELECT key, sum(value::bigint) AS total
FROM store_minutes CROSS JOIN LATERAL jsonb_each_text(counts)
WHERE minute > extract(epoch FROM now())::bigint - 86400
  AND (key LIKE 'store.lookup_failed%' OR key LIKE 'memory.%' OR key IN
       ('store.invalid_body', 'store.write_failed', 'store.coalesced', 'store.neg_served',
        'answers.written', 'answers.pending_hit', 'answers.pending_duplicate'))
GROUP BY key ORDER BY key;
-- how often a served answer differed from X's, by the age of the stored copy
SELECT * FROM store_totals WHERE counter LIKE 'audit.%';
```

Counters are named in `src/store/name.rs`. `store.lookup_failed` is broken down by `.offline`, `.busy` (all connected readers occupied), `.stalled` (reads temporarily bypassed), `.timeout`, `.query` and `.row`. A checksum, decode or key failure counts as `store.invalid_body`. `answers.pending_duplicate` counts writes skipped while an equal or newer version was already queued. Some counters also have age buckets (`.copy_1h`, `.copy_6h`, `.copy_1d`, `.copy_3d`, `.copy_7d`, `.copy_older`).

The store needs a database of its own, by default `host=/var/run/postgresql port=5433 user=teapot dbname=teapot_cache`. Give it a Postgres cluster of its own on a volume it may fill: it grows by about a hundred gigabytes a day on a busy instance, and its write-ahead log goes where its cluster is. Healthy rows are append-only. A day's pages share a table, and past `maxGb` the oldest day's table is dropped whole. When the database cannot be reached the store is off and is tried again; pages come from X meanwhile.

### Automatic cache recovery

Each page-store reader runs one lookup at a time. PostgreSQL gets a 200 ms statement timeout inside the caller's 250 ms budget. The writer has a 500 ms lock timeout. Stricter server limits are preserved. If a caller gives up, the reader stays out of rotation until PostgreSQL responds or disconnects.

If the reader still hasn't responded after another 250 ms, Teapot logs its PostgreSQL PID and bypasses database reads for that cache (`first_pages` or `answers`, including batches). The other cache and memory hits remain available. Reads resume when the stalled backends respond or disconnect. A damaged index walk can ignore cancellation; if `.stalled` persists, inspect the logged PID in `pg_stat_activity` and check the PostgreSQL log for checksum failures. Restarting Teapot alone cannot repair an index.

Malformed ID mappings and damaged profile or answer bodies are misses. A background worker deletes only the matching key and bad value (including the fetch time and a digest for compressed bodies). A replacement that wins the race survives. Unfamiliar formats, older revisions, visibility checks, timeouts, permission failures and ordinary database errors do not trigger deletion. Database errors include the PostgreSQL SQLSTATE and primary message.

PostgreSQL cannot delete a row from a page it cannot read. For specific `XX001` or `XX002` errors on PostgreSQL 14+, Teapot checks the file or index against the catalog. Only its own `public.user_ids`, attached daily `public.first_pages_YYYYMMDD` and `public.answers_YYYYMMDD` leaves, and correctly bounded four-hour `answers_YYYYMMDD_hHH` leaves qualify. Subdivided days are never whole-day reset targets.

- **Broken primary key.** This includes `heap tid from index tuple … points past end of heap page line pointer array`. The worker runs `REINDEX INDEX CONCURRENTLY` on that index and verifies its replacement. Its separate 32 GiB limit counts the main table and primary index, not out-of-line bodies (TOAST). The ID writer continues during the build. After success, queued ID retries fill missing names without overwriting newer mappings. A rebuild cannot restore missing rows. The application refuses further builds on a table with invalid indexes. The scheduled checker can safely remove recognized leftovers.
- **Unreadable heap or TOAST page.** For a checksummed table or partition up to 512 MiB including indexes and TOAST, Teapot stages readable rows and restores them in a transaction. It omits at most one confirmed heap block or eight rows affected by one TOAST block. A second bad block or failed verification aborts the rewrite. This can pause writes and briefly block reads.
- **Larger tables.** By default Teapot keeps readable data. The ID loader can skip unreadable heap blocks. A fresh profile can supersede a damaged snapshot; answer partitions expire normally. Large ID heap damage needs [operator recovery](#recovering-a-damaged-page-store).

`TEAPOT_CACHE_RESET_DAMAGED_DAYS=1` is an optional last resort. It can discard **all rows, including healthy ones, in one oversized, closed UTC day**. Two single-key lookups must report the same bad block at least five minutes apart. The worker checks the partition bounds, replays the lookup under lock and requires the same error before `TRUNCATE ONLY`. A replacement or expired answer that makes the lookup succeed cancels the reset. This never resets `user_ids`, today or a future partition.

Physical repairs use a separate connection and a database-wide advisory lock. Repeated reports have a five-minute cooldown per cache per process, with separate cooldowns for named indexes and file errors. Repairs need temporary disk and WAL space. Keep checksums enabled and investigate recurring faults even if the cache is serving again.

### Pages that are bad only in memory

PostgreSQL reads its files through the kernel's page cache. On a host with failing RAM, a cached page can fail its checksum while the file is fine. Every read of it then fails until the kernel drops the copy, often hours later. `teapot-page-healer.service` (`ops/heal_page_cache.py`) follows the server logs and compares each page PostgreSQL refuses with the disk:

- **Only the copy is wrong.** It takes those 4 KB of RAM out of use until the next boot, drops the copy and lets PostgreSQL read the page again. It deletes no rows and never writes to a database file.
- **The disk is wrong too.** It logs `also damaged on disk` and leaves the page to the repairs above.

`/var/lib/teapot-page-healer/bad-ram.tsv` lists each wrong bit with its physical address. The service retires these pages again after a reboot. The list is also evidence for whoever owns the host. Delete it once the RAM has been replaced.

The unit watches the cache and the main cluster. To change that, set `CLUSTERS` in `/etc/default/teapot-page-healer` to a space-separated list of `DATA_DIR=LOG`, or only `DATA_DIR` where PostgreSQL's logging collector is on. The service runs as root because finding and retiring RAM requires it.

It cannot fix the RAM, or see a row that changed in PostgreSQL's own buffers, where no checksum applies. Replace the RAM, or keep the kernel away from the bad range: `memmap=4G%0x1380000000-1+2` in `/etc/default/grub.d/`, then `update-grub` and a reboot, reserves 4 GB from that address. This form has no `$` for GRUB to swallow. Choose the range from the list, with room on both sides.

### Scheduled cache maintenance

`ops/maintain_page_store.py` is a separate operator job, not a web permission. The supplied systemd units target **only** the local PostgreSQL 18 `teapot_cache` database on port 5433, owned by the non-superuser `teapot` role. They require Python 3, psycopg2 2.9+, `amcheck` installed in `pg_catalog`, checksums, fsync, full-page writes and the default tablespace. The maintenance connection uses local peer authentication as `postgres` for preflight and `bt_index_check`; changes run as `teapot`. Do not grant the web process superuser access. The jobs share the application's repair lock. Timeout, permission, disk and identity failures stop work, not trigger a reset.

| Job | UTC schedule | Behavior |
| --- | --- | --- |
| `check` | Every six hours at :10, plus jitter | Check primary B-trees, uniqueness and heap coverage for the attached leaves, local IDs and minute counters. After two matching index faults, rebuild **one** key concurrently, then verify the replacement. No reindex on heap errors, stalls or timeouts. |
| `expire` | :06 and :36 each hour | Prepare three days ahead, converting only empty future leaves. Each UTC day contains six four-hour ranges. Drop a slice only after its upper bound is at least 24 hours plus five minutes old. Legacy days and the outer parents still expire via Teapot. |
| `compact` | 03:12 plus jitter | Consider one unmarked profile day closed for at least 48 hours (up to 96 GiB). When at least 10% of rows have been superseded, stage the newest per account across days, verify the index and compare the retained bodies, copy late inserts and swap atomically. Don't remove a lone fallback because of age. |

`check` and `compact` read an unreadable page again, up to four times two seconds apart, because its copy may be bad only in memory. A page that stays unreadable still fails the job.

`check` and the manual `clean` job only remove invalid `_ccnew`/`_ccold` copies matching the primary key after checking dependencies, index definition and build locks. A confirmed ID rebuild blocked by duplicates gets one retry after reconciling **at most eight** pairs with identical, valid IDs, rechecked under lock. Conflicting IDs or larger sets require operator review. Rewrites do not include detached recovery copies. An interrupted compaction can leave an unattached `_compact` table. The next run removes it, but only while the day it was copied from is still attached. Never drop a quarantine copy on a timer.

The web and systemd processes have separate environments. Set `TEAPOT_CACHE_MAX_GIB` in `/etc/default/teapot-cache-maintenance` to match `pageStore.maxGb` (unit default 1000). The scheduled reindex ceiling is 65536 MiB of heap + primary key, subject to free-space and database-size checks; override with `TEAPOT_CACHE_REINDEX_MAX_MB`. In the job environment, `TEAPOT_CACHE_REPAIR_MAX_MB=0` rejects `--apply`; `TEAPOT_CACHE_REINDEX_MAX_MB=0` rejects mutating index jobs. Without `--apply` the CLI is read-only. Even read-only verification generates I/O; schedule it away from peak load.

```sh
make -C ops test  # private disposable PostgreSQL 18, requires pg_virtualenv
sudo make -C ops install
sudo -u postgres /usr/bin/python3 -I /usr/local/libexec/teapot-cache-maintenance check
sudo make -C ops enable
systemctl list-timers 'teapot-cache-*'
journalctl -u 'teapot-cache-maintenance@*' -u teapot-page-healer --since today
# To stop future jobs without interrupting an in-flight operation:
sudo make -C ops disable
```

Alert on failed units, increasing `pg_stat_database.checksum_failures` or persistent `.stalled` counters. `amcheck` is not a full scan of out-of-line bodies or a memory diagnostic. If the host lacks ECC, keep verified backups on another device, check NVMe health and current **and previous** kernel logs (`journalctl _TRANSPORT=kernel`), and schedule multiple offline memory-test passes. A short live memory test or clean SMART counters cannot rule out intermittent RAM, controller or kernel problems. Never run filesystem repair on a mounted database volume or disable page verification.

### Daily backup

`teapot-backup.timer` saves one file a day to `/var/backups/teapot` at 05:20 UTC and keeps 60 days. It holds the accounts, passes, orders and settings from the `teapot` database, plus `config/teapot.toml` and the other local files (listed in `ops/backup.sh`). Usage statistics, the username directory and the page cache are left out. Each file is read back from the disk and decoded before it counts. A failed run is retried after a minute and never deletes an older file.

The files hold cookies, keys and password hashes. Only root can read them. Keep a copy on another machine, and keep that one private too.

```sh
systemctl start teapot-backup.service   # one more, now
journalctl -u teapot-backup --since today
# Restore next to the live database. Skip createuser if the role exists.
mkdir -m 700 /root/restore && tar -xzf /var/backups/teapot/teapot-YYYY-MM-DD.tar.gz -C /root/restore
sudo -u postgres createuser teapot
sudo -u postgres createdb -O teapot teapot_restored
sudo -u postgres pg_restore --exit-on-error -d teapot_restored < /root/restore/teapot.dump
```

To switch to it, stop Teapot, rename the two databases, put the local files back and start Teapot.

### Recovering a damaged page store

PostgreSQL page checksum failures are storage integrity incidents, distinct from an invalid compressed body. Keep checksums enabled. Preserve the original cluster and verified backups, check the storage path and RAM, and use a separate healthy target. Reindexing cannot repair a damaged heap or TOAST data.

1. Provision an empty, checksummed database named `teapot_cache_rebuild_<suffix>` owned by the Teapot role, with room for the ID table, index, temporary sort files, WAL and the configured store size. Prefer a verified restored copy of `user_ids` as the source. Use PostgreSQL 14+.
2. Set `TEAPOT_RECOVERY_SOURCE` and `TEAPOT_RECOVERY_TARGET` to explicit libpq connection settings (prefer service names). Run `python3 ops/rebuild_page_store.py --stage` with `psycopg2` installed. The source uses a read-only consistent snapshot. The target creates only `user_ids`, checks its row count and ID format, builds a primary key and commits only on success. No runtime configuration or existing tables are changed.
3. The default is to stop at the first unreadable block. Only with acceptable mapping loss and no clean backup, `--allow-missing-blocks N` permits skipping up to N explicitly identified corrupt `user_ids` heap blocks (maximum 64). Other failures abort. Retain the block report. Changes after the snapshot are not included.
4. Verify the staged directory and target health. In a maintenance window, change `TEAPOT_STORE_DATABASE_URL` and any explicit `TEAPOT_IDS_DATABASE_URL` to the replacement, then restart Teapot. The app creates clean page and answer partitions; snapshots start cold. Check lookup failures, PostgreSQL checksums and route latency. Keep the old database isolated for recovery and retain the previous configuration for rollback.

### Environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `TEAPOT_CONF_FILE` | `config/teapot.toml` | Path to configuration file |
| `TEAPOT_LIMITS_DATABASE_URL` | `host=/var/run/postgresql user=teapot dbname=teapot` | PostgreSQL connection string for accounts, limits, user IDs, and passes (and stats unless overridden) |
| `TEAPOT_STATS_DATABASE_URL` | *(falls back to `TEAPOT_LIMITS_DATABASE_URL`)* | Optional separate PostgreSQL connection string for telemetry |
| `TEAPOT_STORE_DATABASE_URL` | `host=/var/run/postgresql port=5433 user=teapot dbname=teapot_cache` | PostgreSQL connection string for the page store, used only with `[pageStore] enabled = true` |
| `TEAPOT_IDS_DATABASE_URL` | *(the page store's database when `[pageStore]` is enabled, else `TEAPOT_LIMITS_DATABASE_URL`)* | PostgreSQL connection string for the `user_ids` directory |
| `TEAPOT_CACHE_REPAIR_MAX_MB` | `512` | Maximum total MiB for a transactional cache rewrite. `0` disables all physical repairs, including concurrent reindexing and day resets, but keeps malformed-row eviction. |
| `TEAPOT_CACHE_REINDEX_MAX_MB` | `32768` | Maximum heap plus primary index MiB for a concurrent rebuild. `0` disables reindexing. |
| `TEAPOT_CACHE_RESET_DAMAGED_DAYS` | `0` | Only `1` allows clearing an oversized closed cache day after repeated, confirmed physical damage. |
| `TEAPOT_SESSIONS_FILE` | `sessions.jsonl` | Legacy sessions file read by `import-accounts migrate` |
| `TEAPOT_COOKIES_FILE` | `session-cookies.json` | Optional legacy cookies file read by `import-accounts migrate` |
| `TEAPOT_GRAPHQL_OPS_FILE` | `graphql-ops.json` | Persisted GraphQL query IDs and feature switches |
| `TEAPOT_SEARCH_DENYLIST` | `search-denylist.json` | Persisted denylisted search query rewrites |
| `TEAPOT_DISABLED_PROXIES_FILE` | `disabled-proxies.txt` | Temporarily disabled (Cloudflare-banned) SOCKS5 exit ports |
| `RUST_LOG` | `teapot=info,tower_http=info` | Tracing log filter |
| `SCRAPE_SOCKS_LISTEN` | `127.0.0.1` | Additional listen IPs for `scrape-socks` |

Donation providers can also be configured via environment variables instead of `config/teapot.toml`: `STRIPE_SECRET_KEY`, `STRIPE_WEBHOOK_SECRET`, `PAYGATE_API_ENDPOINT`, `PAYGATE_CHECKOUT_DOMAIN`, `PAYGATE_CARDS`, `PAYGATE_ADD_FEES`, `PAYGATE_CARD_EMAIL`, `PAYGATE_CALLBACK_PUBLIC_KEY`, `PAYGATE_WALLET_EVM` (plus optional `PAYGATE_WALLET_BTC`, `PAYGATE_WALLET_BITCOINCASH`, `PAYGATE_WALLET_XMR`, `PAYGATE_WALLET_LTC`, `PAYGATE_WALLET_DOGE`, `PAYGATE_WALLET_SOLANA`, `PAYGATE_WALLET_ZEC`, `PAYGATE_WALLET_TRC20`, `PAYGATE_WALLET_TON`, `PAYGATE_WALLET_XRP`), `LZT_ACCESS_TOKEN`, `LZT_MERCHANT_ID`, `LZT_SECRET_KEY`, and `LZT_CURRENCY`.

### Admin and operational routes

- `/import` — public pool totals and recent import batch counts (`/pool-counts` returns JSON)
- `/admin/import` — live account upload form (requires signing in via `/search-pass/login` as the `admin` account in `pass_accounts`)
- `/admin/stats` — operational dashboard, search account health, out/unverified account inspector, live probes, pool switching, and `ct0` replacement (same `admin` login)
- `/admin/stats/search-limits` — [search limits](#search-limits), account overrides, quota activity by tier and interface, and Search Boost pricing and sales (same `admin` login)
- `/admin/stats/autobuy` — account auto-buy: wallet balance, seller stock, spend, orders, its settings, and the **X Login** tool for signing `username:password:2fa_secret` lines into `auth_token`/`ct0` (same `admin` login)
- `/admin/stats/antiddos` — Anti-DDoS gate: what it is doing and why, every setting, the switch that turns it off, and the lift of a check that is up, all without a restart (same `admin` login)
- `/.health`, `/.sessions` — JSON debug endpoints when `config.enableDebug = true` and `config.debugToken` (≥32 chars) is sent as `Authorization: Bearer <token>`

## Getting Twitter Sessions

To use the Twitter/X API, you need session tokens from a logged-in account:

1. Log into Twitter/X in your browser
2. Open Developer Tools (F12) → Application (or Storage) → Cookies
3. Copy the values of `auth_token` and `ct0`
4. Add them to `sessions.jsonl` and run `./target/release/import-accounts migrate` (for initial setup), or import them later with `./target/release/import-accounts import <file> <search|view>` or `/admin/import`

## Project Structure

```
teapawt/
├── src/
│   ├── main.rs            # Server entry point and middleware stack
│   ├── config.rs          # Configuration loading and validation
│   ├── accounts.rs        # PostgreSQL account store, cookie jars, import parser
│   ├── account_repair.rs  # One-time startup state repairs
│   ├── stats.rs           # PostgreSQL operational telemetry store
│   ├── passes/            # Paid search pass store, checkout, IP whitelist
│   ├── autobuy/           # Buys search accounts from a seller when the pools run low
│   ├── donations.rs       # Stripe / PayGate / LZT donation ledger
│   ├── paygate.rs         # PayGate.to crypto & card checkout + RSA callback verification
│   ├── pressure.rs        # Pool-pressure detector for automatic Anti-DDoS gate
│   ├── gate.rs            # Anti-DDoS settings in force: config file, admin-panel overrides in Postgres
│   ├── transcode.rs       # Local/external GIF transcoding
│   ├── translation.rs     # Kagi Translate integration
│   ├── error.rs           # Error types and HTTP error pages
│   ├── types/             # Data structures (User, Tweet, Timeline, Session, Prefs)
│   ├── api/               # X API client, koon-core HTTP/3 client, SOCKS5 pool, parsers
│   ├── cache/             # Sharded Postgres-backed user-id store and cache recovery
│   ├── store/             # Page store: first pages of profiles in Postgres, served in place of calls to X
│   ├── routes/            # HTTP route handlers (pages, search, RSS, embeds, admin)
│   ├── views/             # Maud HTML templates
│   ├── utils/             # Utilities (HMAC, host routing, formatters)
│   └── bin/
│       ├── import-accounts.rs  # Offline PostgreSQL account migration/import CLI
│       └── scrape-socks.rs     # Local SOCKS5 (TCP + UDP ASSOCIATE) forwarder
├── vendor/
│   └── xitter-txid/       # Patched transaction-id crate
├── public/                # Static assets (CSS, JS, fonts, icons, logo)
├── config/                # teapot.example.toml
├── proxies.example.txt    # Dummy SOCKS5 list
├── sessions.example.jsonl # Example session JSONL
└── Cargo.toml
```

## Embed Improvements

teapawt includes FxEmbed-style improvements for Discord embeds:

### Multiple Images

Discord can display all images from a tweet in a carousel. This works via an ActivityPub JSON endpoint at `/users/{username}/statuses/{id}` that returns media attachments.

### Video and GIF Playback

Videos can be played directly in Discord embeds using `twitter:player` meta tags:

- `twitter:player` - Embed URL
- `twitter:player:stream` - Direct MP4 URL
- `twitter:player:width/height` - Dimensions

Twitter MP4 "GIFs" can be transcoded for inline Discord playback via `[gifTranscoding]` (local `ffmpeg` or an external transcoding domain). Teapot leaves media caching to the CDN. Concurrent requests for the same GIF share one conversion, then the result is discarded. Local mode uses a temporary, seekable MP4 input and reads the GIF directly from `ffmpeg`. The old `cacheDir` and `cacheMaxMb` TOML settings are ignored; existing files are not read or removed.

### Image Dimensions

All images include `og:image:width` and `og:image:height` meta tags for proper layout.

## Embedding posts on other sites

`/js/widgets.js` stands in for X's `platform.twitter.com/widgets.js`. A page that already carries X's embed markup only has to load the script from an instance instead, and every `<blockquote class="twitter-tweet">` on it becomes a frame of that instance. X's script is not loaded and nothing is requested from x.com. Images and video inside the frame still come from X's media CDN (`twimg.com`): media proxying is a per-visitor preference, off by default, and a frame on another site does not carry the visitor's preferences.

```html
<blockquote class="twitter-tweet" data-theme="dark">
  <a href="https://twitter.com/jack/status/20"></a>
</blockquote>
<script async src="https://your.instance/js/widgets.js" charset="utf-8"></script>
```

- `/oembed?url=https://your.instance/jack/status/20` returns this markup, already pointed at the instance.
- `class="twitter-video"` frames only the post's video. `data-width` and `data-align` are honoured. `data-theme` takes `light`, `dark`, or the name of any theme from Preferences.
- `twttr.widgets.load()`, `twttr.widgets.createTweet(id, element, options)`, `twttr.widgets.createVideo(…)`, `twttr.ready(…)` and `twttr.events.bind("rendered", …)` work as they do with X's script.
- Without the script, frame `/{username}/status/{id}/embed` or `/i/videos/tweet/{id}` in an `<iframe>` directly. Add `?theme=` to choose the theme. The frame reports its height to the parent page with `postMessage(["resizeIframe", { h }], "*")`.

Those two embed pages are the only ones sent with `frame-ancestors *`. Every other page still refuses to be framed.

## Spaces and stream relaying

X's stream CDN refuses any request that carries another site's `Origin`, so a browser on an instance cannot load a Space's audio from it. The Space page therefore plays through the instance: `/video/hls/{sig}/{url}` fetches the playlist and rewrites every address in it to a signed `/video/…` link, and the segments are relayed through that route. Links are signed with `config.hmacKey`, so only playlists and segments the instance itself named can be requested.

Two things follow for operators. Space audio counts against the instance's bandwidth: about 50 MB for each hour a visitor listens. And a live playlist is answered with `Cache-Control: no-store`, which a CDN in front of the instance has to respect, or listeners stop receiving new segments. A finished recording's playlist is cacheable for an hour.

## Donate

Running the public instance costs money for servers, bandwidth and the
accounts and exits that keep it working. If nitter.cf is useful to you,
donations help keep it online. Nothing is required.

| Coin | Address |
| ---- | ------- |
| BTC  | `bc1qtm4rep7kyp2p28hlkfktpnd0j7uew47vnt2mev` |
| LTC  | `ltc1q9xlaysse0mpfwf025esd69kt9zu3md22gh23du` |
| ETH  | `0x6abA18D203520c8F90ca63eE7426a7bC345D98e6` |
| SOL  | `E5ekoiauCR8yiNp451dmuPzhUxo84P5x3m9WJBK5kxZe` |
| XRP  | `r3jYXNdMk2Vz5hXhKCKE9re8uz93JQFG1r` |
| DOGE | `DSBq5jRWkiwmEh1G7zBwmQDgRkvRr61fmb` |
| XMR  | `85CTwq5wGjWZw5GgzgwZPrHyZxpLXMK5oZSSSk5j4x9w1bpqzisaWAUZYaAPfh6rP2MZJcaFqF1XmEzkw6YCqJSS2Txu6Z8` |

## License

[GNU Affero General Public License v3.0](LICENSE)
