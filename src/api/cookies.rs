//! The cookies X sets on a response, kept per account.
//!
//! A browser keeps every cookie a response hands it and sends the whole bag
//! back until X replaces or expires a value. teapot sent only `auth_token` and
//! `ct0`, so `guest_id`, `twid`, `__cuid`, `personalization_id`, `lang` and the
//! rest that X hands out during a visit were dropped on every response, and
//! the next call looked like a browser whose storage had just been cleared.
//!
//! Nothing here asks x.com for cookies. The jar fills from the responses the
//! calls in hand were already making: a `set-cookie` on any answer replaces the
//! value it names, and a value that is deleted or expired is dropped, which is
//! what a browser does with the same header.
//!
//! One cookie is not sent back everywhere: Cloudflare's `cf_clearance`. See
//! [`takes_clearance`].

use std::{
   collections::{
      BTreeMap,
      HashMap,
      HashSet,
   },
   iter,
   sync::{
      Arc,
      Mutex,
      RwLock,
   },
   time::Duration,
};

use axum::http::{
   HeaderMap,
   header,
};
use serde::Serialize;
use tokio::sync::Notify;

use crate::{
   accounts::AccountStore,
   error::Result,
   types::Session,
};

type CookieBags = HashMap<i64, BTreeMap<String, String>>;

/// Shard count for per-session cookie jars, keeping concurrent requests on
/// different accounts from contending on a single lock.
const SHARDS: usize = 64;

fn shard_for(session: i64) -> usize {
   usize::try_from(
      (session.cast_unsigned().wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) % (SHARDS as u64),
   )
   .unwrap_or_default()
}

/// How long the jar may sit dirty before it is written out.
const FLUSH_EVERY: Duration = Duration::from_secs(15);

/// The two cookies the session owns. `auth_token` is what authenticates and
/// `ct0` is the csrf token this code rotates itself: a visit that carries
/// `auth_token` alone is what makes x.com hand back a new `ct0`. Keeping a
/// second copy in the jar and sending it alongside the real one leaves X
/// answering with the value the refresh was trying to replace, so neither is
/// ever stored or replayed from here.
const SESSION_OWNED: [&str; 2] = ["auth_token", "ct0"];

/// The order Chrome sends x.com's cookies in on a logged-in visit.
///
/// A browser sends its cookies oldest first, so the order is the visit's
/// history: what the first, logged-out page load set, then what login set.
/// This is that order in a Chrome capture of a logged-in x.com, where
/// `auth_token` is the tenth cookie of fifteen and `ct0` the thirteenth.
/// `auth_token; ct0` followed by the rest by name, which is what went out
/// before, is an order no visit leaves behind.
const VISIT_ORDER: [&str; 11] = [
   "__cuid",
   "g_state",
   "guest_id",
   "guest_id_ads",
   "guest_id_marketing",
   "personalization_id",
   "gt",
   "auth_token",
   "lang",
   "twid",
   "ct0",
];

/// Cloudflare's cookies, which come last in every capture.
const CLOUDFLARE_ORDER: [&str; 2] = [CLEARANCE, "__cf_bm"];

/// Cloudflare's clearance cookie: what a browser is handed for passing the
/// JavaScript check on x.com, and what `clearance` mints for an account
/// before it searches or writes its settings.
const CLEARANCE: &str = "cf_clearance";

/// Whether a request to `uri` is sent the account's `cf_clearance`.
///
/// Only the calls it is minted for are: a search, the settings writes, and
/// Cloudflare's own challenge. Every other call goes out without it.
///
/// X's edge takes the calls that carry a clearance, from one address and
/// one browser's fingerprint, for one visitor, whichever accounts' cookies
/// they carry, and lets that visitor make about sixty calls of one query in
/// a minute. Past that it answers every such call with Cloudflare's "Error
/// 1015, you are being rate limited" page for a minute. A browser never
/// gets there. A server with dozens of accounts behind each address did, on
/// every busy query, within seconds of every ban ending: on 2026-12-16 each
/// exit was banned from each of them forty to fifty times an hour, and of
/// 47,000 such refusals in an hour, 59 were of a call that carried no
/// clearance.
///
/// Measured that day through one exit, with a query nothing else sends: with
/// the cookie, the ban came after some 85 calls at twelve a second, five
/// times out of five; without it, 1,560 calls in eighty seconds, thirty a
/// second at the end, were all answered. During a ban, an account that was
/// being refused was answered at once when the same call left the cookie
/// out, and went on being refused when it left out any other.
///
/// The cookie stays in the jar and stays fresh: it is only not sent where
/// it was never asked for.
#[must_use]
pub fn takes_clearance(uri: &str) -> bool {
   // The path alone: past the scheme and host, short of the query.
   let after_scheme = uri.split_once("://").map_or(uri, |(_, rest)| rest);
   let path = after_scheme
      .find('/')
      .map_or("/", |slash| &after_scheme[slash..]);
   let path = path.split(['?', '#']).next().unwrap_or(path);
   path.ends_with("/SearchTimeline")
      || path.ends_with("/account/settings.json")
      || path.ends_with("/search/searchSafety")
      || path.starts_with("/cdn-cgi/")
}

/// Where a cookie goes among the others on a request. One the capture does
/// not show goes after the visit's own and before Cloudflare's.
fn place(name: &str) -> usize {
   let among = |order: &[&str]| order.iter().position(|known| *known == name);
   among(&VISIT_ORDER).unwrap_or_else(|| {
      among(&CLOUDFLARE_ORDER).map_or(VISIT_ORDER.len(), |last| VISIT_ORDER.len() + 1 + last)
   })
}

/// Every account's cookies, keyed by session id.
pub struct Jar {
   shards: Vec<RwLock<CookieBags>>,
   dirty:  Mutex<HashSet<i64>>,
   flush:  Notify,
}

impl Jar {
   pub async fn from_store(store: &AccountStore) -> Result<Arc<Self>> {
      Ok(Self::new(store.load_cookies().await?))
   }

   /// A jar that is not written out, and starts empty.
   pub(super) fn memory() -> Arc<Self> {
      Self::new(CookieBags::new())
   }

   fn new(cookies: CookieBags) -> Arc<Self> {
      let mut buckets: Vec<CookieBags> = iter::repeat_with(HashMap::new).take(SHARDS).collect();
      for (id, bag) in cookies {
         buckets[shard_for(id)].insert(id, bag);
      }
      Arc::new(Self {
         shards: buckets.into_iter().map(RwLock::new).collect(),
         dirty:  Mutex::new(HashSet::new()),
         flush:  Notify::new(),
      })
   }

   fn shard(&self, session: i64) -> &RwLock<CookieBags> {
      &self.shards[shard_for(session)]
   }

   /// Seed only unpublished accounts, leaving existing runtime jars alone.
   pub async fn seed_imports(&self, sessions: &[Session], mut cookies: CookieBags) {
      for session in sessions {
         if let Some(bag) = cookies.remove(&session.id) {
            let mut shard = self
               .shard(session.id)
               .write()
               .unwrap_or_else(std::sync::PoisonError::into_inner);
            shard.entry(session.id).or_insert(bag);
         }
      }
   }

   /// Flush only dirty account jars, including empty jars for deletions.
   pub fn spawn_flusher(self: &Arc<Self>, store: AccountStore) {
      let jar = Arc::clone(self);
      tokio::spawn(async move {
         loop {
            jar.flush.notified().await;
            tokio::time::sleep(FLUSH_EVERY).await;
            let ids = std::mem::take(
               &mut *jar
                  .dirty
                  .lock()
                  .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
            let pending = ids
               .into_iter()
               .map(|id| {
                  let bag = jar
                     .shard(id)
                     .read()
                     .unwrap_or_else(std::sync::PoisonError::into_inner)
                     .get(&id)
                     .cloned()
                     .unwrap_or_default();
                  (id, bag)
               })
               .collect::<CookieBags>();
            if !pending.is_empty()
               && let Err(err) = store.save_cookies(&pending).await
            {
               // Re-mark ids, not stale snapshots: the next flush will read
               // the newest jar, including changes made during this write.
               jar.dirty
                  .lock()
                  .unwrap_or_else(std::sync::PoisonError::into_inner)
                  .extend(pending.into_keys());
               jar.flush.notify_one();
               tracing::warn!("cookie jars not written; will retry: {err}");
            }
         }
      });
   }

   /// Keep the cookies an answer set. A value X deletes or expires is dropped
   /// rather than stored, so a cleared cookie stops being sent.
   pub async fn absorb(&self, session: i64, headers: &HeaderMap) {
      if headers.get(header::SET_COOKIE).is_none() {
         return;
      }
      let updates: Vec<(String, Option<String>)> = headers
         .get_all(header::SET_COOKIE)
         .iter()
         .filter_map(|value| value.to_str().ok())
         .filter_map(parse)
         .filter(|(name, _)| !SESSION_OWNED.contains(&name.as_str()))
         .collect();
      if updates.is_empty() {
         return;
      }
      let shard = self.shard(session);
      // Common case: X replays the same cookies on every response. Check under
      // a shared read lock first so unchanged cookies never take a write lock.
      {
         let bags = shard
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         let needs_write = match bags.get(&session) {
            Some(jar) => {
               updates.iter().any(|(name, cookie)| {
                  match cookie {
                     Some(value) => jar.get(name) != Some(value),
                     None => jar.contains_key(name),
                  }
               })
            },
            None => updates.iter().any(|(_, cookie)| cookie.is_some()),
         };
         if !needs_write {
            return;
         }
      }
      let mut changed = false;
      {
         let mut bags = shard
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         let jar = bags.entry(session).or_default();
         for (name, cookie) in updates {
            match cookie {
               Some(value) => {
                  if jar.get(&name) != Some(&value) {
                     jar.insert(name, value);
                     changed = true;
                  }
               },
               None => changed |= jar.remove(&name).is_some(),
            }
         }
      }
      if changed {
         self
            .dirty
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session);
         self.flush.notify_one();
      }
   }

   /// Add this account's cookies to a request for `uri` that already carries
   /// a `cookie` header, and put the whole header in the order a browser
   /// sends it ([`VISIT_ORDER`]). Values the call set itself (`auth_token`,
   /// `ct0`) win: they are the ones the session is authenticated with.
   /// `cf_clearance` is added only where [`takes_clearance`] says.
   pub async fn merge_into(&self, session: i64, uri: &str, headers: &mut HeaderMap) {
      self.merge_cookies(session, uri, headers, false);
   }

   /// Add this account's cookies to a request for `uri`, creating the `cookie`
   /// header when the request carries none of its own.
   ///
   /// X's Android app signs in with an `OAuth` 1.0a header rather than cookies,
   /// yet still replays the cookies X and Cloudflare set (`lang`, `__cf_bm`).
   pub async fn attach_into(&self, session: i64, uri: &str, headers: &mut HeaderMap) {
      self.merge_cookies(session, uri, headers, true);
   }

   fn merge_cookies(&self, session: i64, uri: &str, headers: &mut HeaderMap, create: bool) {
      let existing = headers
         .get(header::COOKIE)
         .and_then(|value| value.to_str().ok());
      if existing.is_none() && !create {
         return;
      }
      let merged = {
         let bags = self
            .shard(session)
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
         let Some(cookies) = bags.get(&session) else {
            return;
         };
         if cookies.is_empty() {
            return;
         }
         // Each cookie as its name and, where it has one, its value.
         let mut pairs: Vec<(&str, Option<&str>)> = existing.map_or_else(Vec::new, |raw| {
            raw.split(';')
               .map(str::trim)
               .filter(|pair| !pair.is_empty())
               .map(|pair| {
                  match pair.split_once('=') {
                     Some((name, value)) => (name.trim(), Some(value)),
                     None => (pair, None),
                  }
               })
               .collect()
         });
         let own = pairs.len();
         let clearance = takes_clearance(uri);
         for (name, value) in cookies {
            let already = pairs.iter().any(|&(held, _)| held == name);
            if !already
               && !SESSION_OWNED.contains(&name.as_str())
               && (clearance || name != CLEARANCE)
            {
               pairs.push((name, Some(value)));
            }
         }
         if pairs.len() == own {
            return;
         }
         // A stable sort: cookies that share a place stay as they came, the
         // request's own first and then the jar's by name.
         pairs.sort_by_key(|&(name, _)| place(name));
         let length = pairs
            .iter()
            .map(|&(name, value)| name.len() + value.map_or(0, |held| held.len() + 1) + 2)
            .sum();
         let mut merged = String::with_capacity(length);
         for &(name, value) in &pairs {
            if !merged.is_empty() {
               merged.push_str("; ");
            }
            merged.push_str(name);
            if let Some(held) = value {
               merged.push('=');
               merged.push_str(held);
            }
         }
         merged
      };
      if let Ok(value) = merged.parse() {
         headers.insert(header::COOKIE, value);
      }
   }

   #[cfg(test)]
   async fn cookies_for(&self, session: i64) -> BTreeMap<String, String> {
      self.snapshot(session).await
   }

   pub async fn snapshot(&self, session: i64) -> BTreeMap<String, String> {
      self
         .shard(session)
         .read()
         .unwrap_or_else(std::sync::PoisonError::into_inner)
         .get(&session)
         .cloned()
         .unwrap_or_default()
   }
}

#[derive(Serialize)]
pub struct EditorCookie {
   pub name:      String,
   pub value:     String,
   pub domain:    &'static str,
   pub path:      &'static str,
   pub secure:    bool,
   #[serde(rename = "httpOnly")]
   pub http_only: bool,
   #[serde(rename = "sameSite")]
   pub same_site: &'static str,
   pub session:   bool,
}

pub(super) fn export_cookies(
   cookies: BTreeMap<String, String>,
   auth_token: String,
   ct0: String,
) -> Vec<EditorCookie> {
   let ct0_entry = (!ct0.is_empty()).then(|| ("ct0".to_owned(), ct0));
   std::iter::once(("auth_token".to_owned(), auth_token))
      .chain(ct0_entry)
      .chain(
         cookies
            .into_iter()
            .filter(|(name, _)| !SESSION_OWNED.contains(&name.as_str())),
      )
      .map(|(name, value)| {
         EditorCookie {
            http_only: name == "auth_token",
            name,
            value,
            domain: ".x.com",
            path: "/",
            secure: true,
            same_site: "no_restriction",
            session: true,
         }
      })
      .collect()
}

/// `name=value; Path=/; Max-Age=0` → the name, and the value to keep, or
/// `None` when X is telling the browser to drop it.
fn parse(line: &str) -> Option<(String, Option<String>)> {
   let mut parts = line.split(';');
   let pair = parts.next()?.trim();
   let (name, value) = pair.split_once('=')?;
   let name = name.trim();
   if name.is_empty() {
      return None;
   }
   let gone = value.trim().eq_ignore_ascii_case("deleted")
      || parts.any(|attr| {
         attr.trim().split_once('=').is_some_and(|(key, val)| {
            key.trim().eq_ignore_ascii_case("max-age") && val.trim() == "0"
         })
      });
   Some((name.to_owned(), (!gone).then(|| value.trim().to_owned())))
}

#[cfg(test)]
mod tests {
   use super::*;

   /// A call a visitor's page is read with, and a search.
   const VIEW: &str = "https://x.com/i/api/graphql/abc/TweetDetail?variables=%7B%7D";
   const SEARCH: &str = "https://x.com/i/api/graphql/abc/SearchTimeline?variables=%7B%7D";

   fn header_map(pairs: &[&str]) -> HeaderMap {
      let mut headers = HeaderMap::new();
      for line in pairs {
         headers.append(header::SET_COOKIE, line.parse().unwrap());
      }
      headers
   }

   #[tokio::test]
   async fn a_response_replaces_the_value_it_names() {
      let jar = Jar::new(HashMap::new());
      jar.absorb(7, &header_map(&["guest_id=v1%3D1; Path=/; Domain=.x.com"]))
         .await;
      jar.absorb(7, &header_map(&["guest_id=v1%3D2; Path=/; Domain=.x.com"]))
         .await;
      assert_eq!(jar.cookies_for(7).await["guest_id"], "v1%3D2");
   }

   #[tokio::test]
   async fn a_deleted_cookie_stops_being_kept() {
      let jar = Jar::new(HashMap::new());
      jar.absorb(7, &header_map(&["att=1; Path=/", "gt=2; Path=/"]))
         .await;
      jar.absorb(7, &header_map(&["att=deleted; Path=/; Max-Age=0"]))
         .await;
      let held = jar.cookies_for(7).await;
      assert!(!held.contains_key("att"));
      assert_eq!(held["gt"], "2");
   }

   #[tokio::test]
   async fn the_session_cookies_win_over_the_jar() {
      let jar = Jar::new(HashMap::new());
      jar.absorb(
         7,
         &header_map(&["twid=u%3D42; Path=/", "ct0=stale; Path=/"]),
      )
      .await;
      let mut headers = HeaderMap::new();
      headers.insert(header::COOKIE, "auth_token=t; ct0=fresh".parse().unwrap());
      jar.merge_into(7, VIEW, &mut headers).await;
      let sent = headers[header::COOKIE].to_str().unwrap();
      assert_eq!(sent, "auth_token=t; twid=u%3D42; ct0=fresh");
   }

   #[tokio::test]
   async fn cookies_go_out_in_the_order_chrome_sends_them() {
      let jar = Jar::new(HashMap::new());
      // Handed out in no particular order, as they are over many answers.
      jar.absorb(
         7,
         &header_map(&[
            "twid=u%3D42; Path=/",
            "__cf_bm=bm; Path=/",
            "lang=en; Path=/",
            "guest_id_marketing=m; Path=/",
            "cf_clearance=cl; Path=/",
            "personalization_id=p; Path=/",
            "guest_id_ads=a; Path=/",
            "__cuid=u; Path=/",
            "guest_id=g; Path=/",
         ]),
      )
      .await;
      let mut headers = HeaderMap::new();
      headers.insert(header::COOKIE, "auth_token=t; ct0=c".parse().unwrap());
      jar.merge_into(7, SEARCH, &mut headers).await;
      // The same cookies in the Chrome capture's order: the logged-out visit's
      // first, `auth_token` after them, `ct0` late and Cloudflare's last.
      assert_eq!(
         headers[header::COOKIE].to_str().unwrap(),
         "__cuid=u; guest_id=g; guest_id_ads=a; guest_id_marketing=m; personalization_id=p; \
          auth_token=t; lang=en; twid=u%3D42; ct0=c; cf_clearance=cl; __cf_bm=bm"
      );
   }

   #[tokio::test]
   async fn the_clearance_cookie_goes_only_where_it_was_minted_for() {
      let jar = Jar::new(HashMap::new());
      jar.absorb(
         7,
         &header_map(&[
            "guest_id=g; Path=/",
            "cf_clearance=cl; Path=/",
            "__cf_bm=bm; Path=/",
         ]),
      )
      .await;
      let sent_to = |uri: &'static str| {
         let jar = &jar;
         async move {
            let mut headers = HeaderMap::new();
            headers.insert(header::COOKIE, "auth_token=t; ct0=c".parse().unwrap());
            jar.merge_into(7, uri, &mut headers).await;
            headers[header::COOKIE].to_str().unwrap().to_owned()
         }
      };
      let with = "guest_id=g; auth_token=t; ct0=c; cf_clearance=cl; __cf_bm=bm";
      let without = "guest_id=g; auth_token=t; ct0=c; __cf_bm=bm";

      // A search, as a GET and as a POST, and the settings an account writes.
      for uri in [
         SEARCH,
         "https://x.com/i/api/graphql/abc/SearchTimeline",
         "https://api.x.com/1.1/account/settings.json",
         "https://api.x.com/1.1/account/settings.json?include_mention_filter=true",
         "https://x.com/i/api/1.1/strato/column/User/42/search/searchSafety",
         "https://x.com/cdn-cgi/challenge-platform/h/b/jsd/oneshot/abc/def",
      ] {
         assert!(takes_clearance(uri), "{uri}");
         assert_eq!(sent_to(uri).await, with, "{uri}");
      }
      // Everything a visitor's page is read with goes without it: every
      // other cookie as before, Cloudflare's other one included.
      for uri in [
         VIEW,
         "https://x.com/i/api/graphql/abc/UserResultByIdQuery?variables=%7B%7D",
         "https://x.com/i/api/graphql/abc/MediaTimelineV2",
         "https://x.com/i/api/graphql/abc/UserByScreenName?variables=SearchTimeline",
         "https://x.com/i/api/graphql/abc/SearchTimelineV2Other",
         "https://x.com/i/api/1.1/strato/column/None/tweetId=1,destinationLanguage=None",
         "https://api.x.com/1.1/account/verify_credentials.json",
         "https://x.com/",
         "https://x.com",
         "https://x.com/home",
         "x.com/i/api/graphql/abc/TweetDetail",
      ] {
         assert!(!takes_clearance(uri), "{uri}");
         assert_eq!(sent_to(uri).await, without, "{uri}");
      }

      // A call that brings a clearance of its own keeps it: the challenge's
      // own steps carry the one they were just handed.
      let mut headers = HeaderMap::new();
      headers.insert(
         header::COOKIE,
         "auth_token=t; ct0=c; cf_clearance=own".parse().unwrap(),
      );
      jar.merge_into(7, VIEW, &mut headers).await;
      assert_eq!(
         headers[header::COOKIE].to_str().unwrap(),
         "guest_id=g; auth_token=t; ct0=c; cf_clearance=own; __cf_bm=bm"
      );
      // And the cookie is still the account's to send where it is wanted.
      assert_eq!(jar.cookies_for(7).await["cf_clearance"], "cl");
   }

   #[tokio::test]
   async fn a_cookie_the_capture_does_not_show_goes_before_cloudflares() {
      let jar = Jar::new(HashMap::new());
      jar.absorb(
         7,
         &header_map(&["kdt=k; Path=/", "__cf_bm=bm; Path=/", "att=a; Path=/"]),
      )
      .await;
      let mut headers = HeaderMap::new();
      headers.insert(header::COOKIE, "auth_token=t; ct0=c".parse().unwrap());
      jar.merge_into(7, VIEW, &mut headers).await;
      assert_eq!(
         headers[header::COOKIE].to_str().unwrap(),
         "auth_token=t; ct0=c; att=a; kdt=k; __cf_bm=bm"
      );
   }

   #[tokio::test]
   async fn an_account_keeps_its_own_bag() {
      let jar = Jar::new(HashMap::new());
      jar.absorb(1, &header_map(&["twid=u%3D1"])).await;
      jar.absorb(2, &header_map(&["twid=u%3D2"])).await;
      assert_eq!(jar.cookies_for(1).await["twid"], "u%3D1");
      assert_eq!(jar.cookies_for(2).await["twid"], "u%3D2");
   }

   #[tokio::test]
   async fn the_csrf_pair_is_never_kept_or_replayed() {
      let jar = Jar::new(HashMap::new());
      // A refresh visit sends `auth_token` alone so x.com hands back a new
      // ct0; replaying a stored one is what made every refresh fail.
      jar.absorb(
         7,
         &header_map(&["auth_token=t; Path=/", "ct0=stale; Path=/"]),
      )
      .await;
      assert!(jar.cookies_for(7).await.is_empty());

      let mut headers = HeaderMap::new();
      headers.insert(header::COOKIE, "auth_token=t".parse().unwrap());
      jar.merge_into(7, VIEW, &mut headers).await;
      assert_eq!(headers[header::COOKIE].to_str().unwrap(), "auth_token=t");
   }

   #[tokio::test]
   async fn attach_into_creates_cookie_header_for_oauth_app_calls() {
      let jar = Jar::new(HashMap::new());
      jar.absorb(
         7,
         &header_map(&["__cf_bm=bm; Path=/", "lang=en; Path=/"]),
      )
      .await;
      // Browser `merge_into` still skips requests that carry no Cookie header.
      let mut web_headers = HeaderMap::new();
      jar.merge_into(7, VIEW, &mut web_headers).await;
      assert!(!web_headers.contains_key(header::COOKIE));
      // App `attach_into` creates `cookie: lang=en; __cf_bm=bm` in order.
      let mut app_headers = HeaderMap::new();
      jar.attach_into(7, VIEW, &mut app_headers).await;
      assert_eq!(
         app_headers[header::COOKIE].to_str().unwrap(),
         "lang=en; __cf_bm=bm"
      );
   }

   #[test]
   fn export_cookies_allows_missing_ct0_so_operator_can_refresh_in_browser() {
      let mut bag = BTreeMap::new();
      bag.insert("lang".to_owned(), "en".to_owned());
      let exported = export_cookies(bag, "auth-only".to_owned(), String::new());
      let names: Vec<&str> = exported.iter().map(|c| c.name.as_str()).collect();
      assert_eq!(names, vec!["auth_token", "lang"]);

      let with_ct0 = export_cookies(BTreeMap::new(), "a".to_owned(), "c".to_owned());
      let names: Vec<&str> = with_ct0.iter().map(|c| c.name.as_str()).collect();
      assert_eq!(names, vec!["auth_token", "ct0"]);
   }
}
