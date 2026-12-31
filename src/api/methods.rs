//! Which verb each GraphQL query goes out as.
//!
//! X answers a query whether its variables arrive in the query string of a
//! `GET` or in the JSON body of a `POST`. Its own web client sends every one
//! of these as a `GET`, so that is what goes out unless an operator chooses
//! otherwise on `/admin/stats/pacing`: a `POST`, or both, one call each way
//! in turn.
//!
//! What the choice changes was measured on 2026-12-15 by sending each query
//! both ways, with the same variables, on six view-clean accounts, each
//! through its own exit, as its own browser, signing its own transaction ids:
//!
//! * Every query here was answered as a `POST` with the answer its `GET` got.
//! * X counts the two verbs against separate 15-minute windows. An account
//!   whose `GET` window for `TweetDetail` read 0 of 300 was answered the
//!   `POST`, at 299 of 300.
//! * Eleven queries have a `POST` window of their own, the size of their `GET`
//!   window. Every other query draws its `POST`s from one window of
//!   [`SHARED_POST_WINDOW`] calls that all of them share: nine different
//!   queries in a row took it from 186 to 178 on one account.
//! * Spending that shared window on one query (187 answered, the 188th a `429
//!   Rate limit exceeded` carrying `x-rate-limit-*` headers) refused the `POST`
//!   of another query on it at once, and left alone both the first query's
//!   `GET` and the `POST` of a query with a window of its own.
//! * `UserResultByIdQuery` and `UserWithProfileTweetsAndRepliesQueryV2` are
//!   answered an empty 404 as a `GET` that carries a transaction id, with 499
//!   of 500 calls left, and answered in full as a `POST` that carries one.
//!   Their `GET` is answered without a transaction id, which is how the client
//!   gets it today: once refused, then repeated without.
//!
//! The pool goes by two of these findings. It keeps the window of a query's
//! `GET` and the window of its `POST` apart, under the endpoint and under the
//! endpoint with `post:` in front, so an account with nothing left one way
//! is passed over for that way and still handed the call the other way. And
//! it keeps a single window for all the `POST`s that share one
//! ([`crate::types::window_key`]), so an account that spent it on one query
//! is not asked for another of them only to be refused.
//!
//! That shared window is not the `POST`s' alone. It is the one X counts any
//! call in that it has given no window of its own, and the windows the pool
//! had on record the same day show two more calls in it: translating a
//! post, and the search-safety write of the filter sync. The pool keeps
//! those under the same key, so a translation is not sent on an account
//! whose `POST`s spent the window, nor the other way about.
//!
//! What X does not keep apart is its refusals. An account it answers a bare
//! 429, with no window and no body, is refused the query the other way too,
//! so the rest that follows is the query's and not the verb's
//! (`rest_key` in [`crate::types`]). With every query sent both ways and
//! the rest kept per verb, bare 429s ran at 234 a minute. Kept per query
//! they ran at 105, against 239 with every query posted.
//!
//! Which queries share that window is written down twice, here for the page
//! and in [`crate::types::has_own_post_window`] for the pool, and a test
//! holds the two together. The sizes are X's and X can move them. They are
//! kept here for the operator to read: the pool takes each window's size
//! from X's own headers, and [`RequestMethods::unexpected_post_window`] is
//! how the log says so when an answer names a window this list does not
//! expect.
//!
//! `SearchTimeline` is not listed. Its verb is the request mode on the same
//! page, which can also send both and keeps a window for each.
//!
//! All of this is of the web client's queries. Calls can go out as X's Android
//! app instead, for searches or for everything the app has a query for
//! ([`SendAs`]), and a call that does has no verb to choose.

use std::{
   array,
   sync::{
      Arc,
      PoisonError,
      RwLock,
      atomic::{
         AtomicI32,
         AtomicU32,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
   },
};

use serde::{
   Deserialize,
   Serialize,
};

/// Calls per account per 15 minutes in the window X keeps for every `POST`
/// it has not given a window of its own. Post translation draws on it too.
pub const SHARED_POST_WINDOW: u16 = 187;

/// What went out as a `POST` before the verb could be chosen: on 2026-12-01
/// each of 17 accounts got an empty 404 for this `GET` and was answered the
/// `POST`.
const DEFAULT_POST: &[&str] = &["ListLatestTweetsTimeline"];

/// Where a query is used, for grouping the list an operator reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
   Profiles,
   ProfileTabs,
   Posts,
   Lists,
   Communities,
   Explore,
   Live,
}

impl Group {
   pub const ALL: [Self; 7] = [
      Self::Profiles,
      Self::ProfileTabs,
      Self::Posts,
      Self::Lists,
      Self::Communities,
      Self::Explore,
      Self::Live,
   ];

   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Profiles => "Profiles",
         Self::ProfileTabs => "Profile tabs",
         Self::Posts => "Posts",
         Self::Lists => "Lists",
         Self::Communities => "Communities",
         Self::Explore => "Explore and sports",
         Self::Live => "Spaces and broadcasts",
      }
   }
}

/// X's 15-minute window for the `POST` form of a query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostWindow {
   /// A window of its own, of this many calls.
   Own(u16),
   /// [`SHARED_POST_WINDOW`] calls, across every query that has no window
   /// of its own.
   Shared,
}

/// One GraphQL query a cookie session sends, and what was measured of it.
#[derive(Clone, Copy, Debug)]
pub struct Operation {
   /// The operation name, the last segment of its path.
   pub name:            &'static str,
   pub group:           Group,
   /// What the site asks it for.
   pub serves:          &'static str,
   /// Calls per account per 15 minutes as a `GET`. `None` where X's answer
   /// named no window.
   pub get_window:      Option<u16>,
   pub post_window:     PostWindow,
   /// X answers its `GET` an empty 404 when the request carries a
   /// transaction id, so that call is repeated without one. Its `POST` is
   /// answered with one.
   pub get_refuses_tid: bool,
}

const fn op(
   name: &'static str,
   group: Group,
   serves: &'static str,
   get_window: Option<u16>,
   post_window: PostWindow,
) -> Operation {
   Operation {
      name,
      group,
      serves,
      get_window,
      post_window,
      get_refuses_tid: false,
   }
}

/// Every GraphQL query `client_endpoints.rs` and `probe.rs` send from a
/// cookie session, other than `SearchTimeline`, in the order the page lists
/// them. A set of these is one bit each in memory and their names where it
/// is saved, so an entry can be added or moved without touching what an
/// operator saved.
pub const OPERATIONS: &[Operation] = &[
   op(
      "ProfileSpotlightsQuery",
      Group::Profiles,
      "Screen name to user id",
      Some(500),
      PostWindow::Shared,
   ),
   Operation {
      get_refuses_tid: true,
      ..op(
         "UserResultByIdQuery",
         Group::Profiles,
         "Profile header",
         Some(500),
         PostWindow::Shared,
      )
   },
   op(
      "AboutAccountQuery",
      Group::Profiles,
      "About this account",
      Some(50),
      PostWindow::Own(50),
   ),
   op(
      "SidebarUserRecommendations",
      Group::Profiles,
      "Related profiles",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "UserByScreenName",
      Group::Profiles,
      "Account probe after a settings refusal",
      Some(150),
      PostWindow::Own(150),
   ),
   op(
      "Following",
      Group::Profiles,
      "Following list",
      Some(500),
      PostWindow::Own(500),
   ),
   op(
      "Followers",
      Group::Profiles,
      "Followers list",
      Some(50),
      PostWindow::Own(50),
   ),
   Operation {
      get_refuses_tid: true,
      ..op(
         "UserWithProfileTweetsAndRepliesQueryV2",
         Group::ProfileTabs,
         "Tweets & Replies tab, and the profile posts fallback",
         Some(500),
         PostWindow::Own(500),
      )
   },
   op(
      "UserOriginalsTimeline",
      Group::ProfileTabs,
      "Posts filter, and the profile posts fallback",
      Some(250),
      PostWindow::Own(250),
   ),
   op(
      "UserRepliesTimeline",
      Group::ProfileTabs,
      "Tweets & Replies fallback, with replies alone",
      Some(50),
      PostWindow::Own(50),
   ),
   op(
      "UserRepostsTimeline",
      Group::ProfileTabs,
      "Reposts tab",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "UserHighlightsTweets",
      Group::ProfileTabs,
      "Highlights filter",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "UserArticlesTweets",
      Group::ProfileTabs,
      "Articles tab",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "MediaTimelineV2",
      Group::ProfileTabs,
      "Media tab",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "UserLiveTimeline",
      Group::ProfileTabs,
      "Livestreams filter",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "TweetDetail",
      Group::Posts,
      "Post page and its replies",
      Some(300),
      PostWindow::Own(300),
   ),
   op(
      "TweetResultsByRestIds",
      Group::Posts,
      "Posts by id",
      Some(500),
      PostWindow::Own(500),
   ),
   op(
      "TweetEditHistory",
      Group::Posts,
      "Edit history",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "Retweeters",
      Group::Posts,
      "Reposted-by list",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "ListByRestId",
      Group::Lists,
      "List header",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "ListBySlug",
      Group::Lists,
      "List by owner and slug",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "ListLatestTweetsTimeline",
      Group::Lists,
      "List posts",
      Some(500),
      PostWindow::Own(500),
   ),
   op(
      "ListMembers",
      Group::Lists,
      "List members",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "ListSearch",
      Group::Lists,
      "List search (Android SearchTimelineQuery, suspended view accounts)",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "PeopleSearch",
      Group::Profiles,
      "People search (Android SearchTimelineQuery, suspended view accounts)",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "ListOwnerships",
      Group::Lists,
      "Lists owned by a user",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "ListMemberships",
      Group::Lists,
      "Lists a user is a member of",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "CommunityQuery",
      Group::Communities,
      "Community header",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "CommunityTweetsTimeline",
      Group::Communities,
      "Community posts",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "CommunityMediaTimeline",
      Group::Communities,
      "Community media",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "CommunityHashtagsTimeline",
      Group::Communities,
      "Community posts under a hashtag",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "membersSliceTimeline_Query",
      Group::Communities,
      "Community members",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "moderatorsSliceTimeline_Query",
      Group::Communities,
      "Community moderators",
      Some(500),
      PostWindow::Shared,
   ),
   // 50 per account per window is what X reported to the suspended accounts
   // that first called these on 2026-12-16.
   op(
      "GlobalCommunitiesPostSearchTimeline",
      Group::Communities,
      "Degraded search fallback (Top), served by suspended accounts",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "GlobalCommunitiesLatestPostSearchTimeline",
      Group::Communities,
      "Degraded search fallback (Latest), served by suspended accounts",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "ExplorePage",
      Group::Explore,
      "Explore home",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "GenericTimelineById",
      Group::Explore,
      "Explore tabs",
      Some(500),
      PostWindow::Own(500),
   ),
   op(
      "AiTrendByRestId",
      Group::Explore,
      "Trending story",
      Some(100),
      PostWindow::Shared,
   ),
   op(
      "NFLSchedule",
      Group::Explore,
      "Sports schedule",
      Some(2000),
      PostWindow::Shared,
   ),
   op(
      "NFLGameHydrate",
      Group::Explore,
      "Game score and teams",
      Some(50),
      PostWindow::Shared,
   ),
   op(
      "SportsGameTopTimeline",
      Group::Explore,
      "Game highlights",
      Some(1500),
      PostWindow::Shared,
   ),
   op(
      "AudioSpaceById",
      Group::Live,
      "Space page and space cards",
      Some(500),
      PostWindow::Shared,
   ),
   op(
      "BroadcastQuery",
      Group::Live,
      "Broadcast page and broadcast cards",
      None,
      PostWindow::Shared,
   ),
];

/// How many operations a choice has room for: a bit each in a `u64`.
const SLOTS: usize = 64;

const _: () = assert!(
   !OPERATIONS.is_empty() && OPERATIONS.len() <= SLOTS,
   "a set of operations is the bits of a u64"
);

fn index_of(name: &str) -> Option<usize> {
   OPERATIONS
      .iter()
      .position(|operation| operation.name == name)
}

/// How a cookie session sends one query.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Verb {
   /// Variables in the query string, as X's own web client sends it.
   #[default]
   Get,
   /// Variables in a JSON body.
   Post,
   /// One call as a `POST` and the next as a `GET`, each counted against its
   /// own window. A call goes the other way when its turn's way has no
   /// account free, and every call does while it has no account left.
   Both,
}

impl Verb {
   pub const ALL: [Self; 3] = [Self::Get, Self::Post, Self::Both];

   /// The value the form on `/admin/stats/pacing` carries for it.
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Get => "get",
         Self::Post => "post",
         Self::Both => "both",
      }
   }

   /// As an operator reads it.
   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Get => "GET",
         Self::Post => "POST",
         Self::Both => "Both",
      }
   }
}

/// Which of X's clients the calls of cookie sessions go out as.
///
/// X's Android app asks queries of its own on `api.x.com`
/// ([`super::android`]). Where a call goes out as the app's, the verbs here
/// and the search request mode say nothing: the app has one way to ask each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SendAs {
   /// The web client, for every call.
   #[default]
   Web,
   /// The Android app for searches, and the web client for the rest.
   AndroidSearch,
   /// The Android app for every call it has a query of its own for, and the
   /// web client for the few it has none for.
   Android,
}

impl SendAs {
   pub const ALL: [Self; 3] = [Self::Web, Self::AndroidSearch, Self::Android];

   /// The value the form on `/admin/stats/pacing` carries for it, which is
   /// also how it is saved and written in the configuration file.
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Web => "web",
         Self::AndroidSearch => "android_search",
         Self::Android => "android",
      }
   }

   /// As an operator reads it.
   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Web => "Web client for everything",
         Self::AndroidSearch => "Android app for searches",
         Self::Android => "Android app for everything it can ask",
      }
   }

   /// Whether the call `operation` goes out as the app's, if it has a query
   /// for it.
   #[must_use]
   pub fn covers(self, operation: &str) -> bool {
      match self {
         Self::Web => false,
         Self::AndroidSearch => {
            matches!(operation, "SearchTimeline" | "ListSearch" | "PeopleSearch")
         },
         Self::Android => true,
      }
   }
}

/// What a raw search is given: one the API is asked for with `format=raw`,
/// which is answered with X's body and not with a page read from it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RawSearches {
   /// X's answer to its web client, byte for byte, whichever client the other
   /// searches go out as.
   #[default]
   Web,
   /// The answer to the client the other searches go out as. The Android
   /// app's is put in the web client's shape, and is not X's own bytes.
   Same,
   /// A refusal. X is not asked.
   Off,
}

impl RawSearches {
   pub const ALL: [Self; 3] = [Self::Web, Self::Same, Self::Off];

   /// The value the form on `/admin/stats/pacing` carries for it, which is
   /// also how it is saved and written in the configuration file.
   #[must_use]
   pub const fn as_str(self) -> &'static str {
      match self {
         Self::Web => "web",
         Self::Same => "same",
         Self::Off => "off",
      }
   }

   /// As an operator reads it.
   #[must_use]
   pub const fn label(self) -> &'static str {
      match self {
         Self::Web => "Web client, X's exact bytes",
         Self::Same => "Same client as other searches",
         Self::Off => "Off",
      }
   }
}

/// What the body of a raw search is while a [`SendAs`] and a [`RawSearches`]
/// are in force together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RawBody {
   /// X's own bytes.
   Exact,
   /// X's answer to its Android app, in the web client's shape.
   Reshaped,
   /// There is none: the search is refused.
   Refused,
}

/// The verb of every operation.
///
/// A bit each for the operations sent as a `POST` and for the ones sent both
/// ways. One with neither goes out as a `GET`, and none has both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verbs {
   post: u64,
   both: u64,
}

impl Verbs {
   /// Every query as `verb`.
   #[must_use]
   pub const fn all(verb: Verb) -> Self {
      let every = u64::MAX >> (SLOTS - OPERATIONS.len());
      match verb {
         Verb::Get => Self { post: 0, both: 0 },
         Verb::Post => {
            Self {
               post: every,
               both: 0,
            }
         },
         Verb::Both => {
            Self {
               post: 0,
               both: every,
            }
         },
      }
   }

   /// What goes out when nobody has chosen: [`DEFAULT_POST`] as a `POST`
   /// and every other query as a `GET`.
   #[must_use]
   pub fn defaults() -> Self {
      Self::all(Verb::Get).with(DEFAULT_POST, Verb::Post).0
   }

   /// This choice with `names` sent as `verb`, and the names that are no
   /// operation here. A name is matched exactly: X's are case-sensitive.
   pub fn with<I>(mut self, names: I, verb: Verb) -> (Self, Vec<String>)
   where
      I: IntoIterator,
      I::Item: AsRef<str>,
   {
      let mut unknown = Vec::new();
      for name in names {
         let name = name.as_ref().trim();
         match index_of(name) {
            Some(index) => self.put(index, verb),
            None if name.is_empty() => {},
            None => unknown.push(name.to_owned()),
         }
      }
      (self, unknown)
   }

   /// The choice two lists of names make: `post` as a `POST`, `both` both
   /// ways, and every other query as a `GET`. A name on both lists goes out
   /// both ways. Returned with the names that are no operation here.
   pub fn from_names<P, B>(post: P, both: B) -> (Self, Vec<String>)
   where
      P: IntoIterator,
      P::Item: AsRef<str>,
      B: IntoIterator,
      B::Item: AsRef<str>,
   {
      let (verbs, mut unknown) = Self::all(Verb::Get).with(post, Verb::Post);
      let (verbs, more) = verbs.with(both, Verb::Both);
      unknown.extend(more);
      (verbs, unknown)
   }

   const fn put(&mut self, index: usize, verb: Verb) {
      let bit = 1 << index;
      self.post &= !bit;
      self.both &= !bit;
      match verb {
         Verb::Get => {},
         Verb::Post => self.post |= bit,
         Verb::Both => self.both |= bit,
      }
   }

   const fn at(self, index: usize) -> Verb {
      if (self.both >> index) & 1 == 1 {
         Verb::Both
      } else if (self.post >> index) & 1 == 1 {
         Verb::Post
      } else {
         Verb::Get
      }
   }

   /// The verb `name` goes out as. A name that is no operation here is not
   /// one this choice can move, so it is a `GET`.
   #[must_use]
   pub fn verb(self, name: &str) -> Verb {
      index_of(name).map_or(Verb::Get, |index| self.at(index))
   }

   /// The operations sent as `verb`, in the order of [`OPERATIONS`].
   pub fn operations(self, verb: Verb) -> impl Iterator<Item = &'static Operation> {
      OPERATIONS
         .iter()
         .enumerate()
         .filter(move |&(index, _)| self.at(index) == verb)
         .map(|(_, operation)| operation)
   }

   /// Their names, as saved and as written in the configuration file.
   #[must_use]
   pub fn names(self, verb: Verb) -> Vec<&'static str> {
      self
         .operations(verb)
         .map(|operation| operation.name)
         .collect()
   }

   /// How many operations are sent as `verb`.
   #[must_use]
   pub const fn count(self, verb: Verb) -> usize {
      match verb {
         Verb::Get => OPERATIONS.len() - (self.post | self.both).count_ones() as usize,
         Verb::Post => self.post.count_ones() as usize,
         Verb::Both => self.both.count_ones() as usize,
      }
   }

   /// How many queries send `POST`s that draw on the one window X keeps for
   /// those without a window of their own, whether as a `POST` or both ways.
   /// Two or more are spending the same [`SHARED_POST_WINDOW`] calls.
   #[must_use]
   pub fn sharing_a_window(self) -> usize {
      OPERATIONS
         .iter()
         .enumerate()
         .filter(|&(index, operation)| {
            self.at(index) != Verb::Get && operation.post_window == PostWindow::Shared
         })
         .count()
   }

   /// How many of those go out as a `POST` and no other way. Once every
   /// account has spent the shared window they are turned away until it
   /// resets, where one sent both ways goes on as a `GET`.
   #[must_use]
   pub fn only_on_the_shared_window(self) -> usize {
      self
         .operations(Verb::Post)
         .filter(|operation| operation.post_window == PostWindow::Shared)
         .count()
   }
}

impl Default for Verbs {
   fn default() -> Self {
      Self::defaults()
   }
}

/// How long what the pool held for one verb of a query is gone by before
/// the pool is read again.
///
/// A query sent both ways starts on the verb that still has an account, and
/// reading the pool for that on every call would read all of it each time
/// one verb had none: thousands of accounts, for every call, for as long as
/// a window stays spent. The reading goes stale two ways. A verb that just
/// ran out is found out by the call that is turned away, which says so with
/// [`RequestMethods::note_budget`] and goes out the other way. A verb whose
/// windows have reset waits this long for its calls back.
const LOOK_EVERY: Duration = Duration::from_secs(2);

/// What is known of whether any account has a window left for one verb of a
/// query.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Budget {
   /// The pool was read within [`LOOK_EVERY`], and this is what it held.
   Seen(bool),
   /// It is time to read the pool again, and this caller is the one to do
   /// it and to say what it found with [`RequestMethods::note_budget`].
   /// Every other caller goes by the last reading until it has.
   Look,
}

#[derive(Debug)]
struct Live {
   verbs:       RwLock<Verbs>,
   /// The place of the [`SendAs`] in force in [`SendAs::ALL`].
   send_as:     AtomicUsize,
   /// The place of the [`RawSearches`] in force in [`RawSearches::ALL`].
   raw:         AtomicUsize,
   /// Calls made of each operation, so that one sent both ways alternates.
   turns:       [AtomicU32; SLOTS],
   /// For each operation's `GET` and its `POST`: when the pool was last read
   /// for an account with that window left, and what it held. Milliseconds
   /// since `started` and one, a bit up, over the answer in the low bit.
   /// Zero until the first reading.
   looks:       [[AtomicU64; 2]; SLOTS],
   started:     Instant,
   /// Operations whose `POST` X answered against a window that is not the
   /// one listed for them. Each is said once.
   drifted:     AtomicU64,
   /// The size X last named for a query listed on the shared window, when
   /// it was not that window's.
   shared_size: AtomicI32,
}

/// The verbs in force, read on every GraphQL request and replaced whole when
/// an operator saves another choice, with what the request path keeps per
/// operation to act on them.
#[derive(Clone, Debug)]
#[expect(
   clippy::module_name_repetitions,
   reason = "RequestMethods says what it holds where it is held, outside this module"
)]
pub struct RequestMethods {
   live: Arc<Live>,
}

/// A time since the start as it is kept in [`Live::looks`]: never zero, and
/// with room for the bit below it.
fn stamp(since_start: Duration) -> u64 {
   u64::try_from(since_start.as_millis())
      .unwrap_or(u64::MAX)
      .min(u64::MAX >> 2)
      + 1
}

impl RequestMethods {
   #[must_use]
   pub fn new(verbs: Verbs) -> Self {
      Self {
         live: Arc::new(Live {
            verbs:       RwLock::new(verbs),
            send_as:     AtomicUsize::new(0),
            raw:         AtomicUsize::new(0),
            turns:       array::from_fn(|_| AtomicU32::new(0)),
            looks:       array::from_fn(|_| [AtomicU64::new(0), AtomicU64::new(0)]),
            started:     Instant::now(),
            drifted:     AtomicU64::new(0),
            shared_size: AtomicI32::new(0),
         }),
      }
   }

   /// The verb a cookie session sends `operation` as.
   #[must_use]
   pub fn verb(&self, operation: &str) -> Verb {
      self.current().verb(operation)
   }

   #[must_use]
   pub fn current(&self) -> Verbs {
      *self
         .live
         .verbs
         .read()
         .unwrap_or_else(PoisonError::into_inner)
   }

   pub fn set(&self, verbs: Verbs) {
      *self
         .live
         .verbs
         .write()
         .unwrap_or_else(PoisonError::into_inner) = verbs;
   }

   /// Which client calls go out as.
   #[must_use]
   pub fn send_as(&self) -> SendAs {
      SendAs::ALL
         .get(self.live.send_as.load(Ordering::Relaxed))
         .copied()
         .unwrap_or_default()
   }

   pub fn set_send_as(&self, send_as: SendAs) {
      let place = SendAs::ALL
         .iter()
         .position(|&listed| listed == send_as)
         .unwrap_or_default();
      self.live.send_as.store(place, Ordering::Relaxed);
   }

   /// What a raw search is given.
   #[must_use]
   pub fn raw_searches(&self) -> RawSearches {
      RawSearches::ALL
         .get(self.live.raw.load(Ordering::Relaxed))
         .copied()
         .unwrap_or_default()
   }

   pub fn set_raw_searches(&self, raw: RawSearches) {
      let place = RawSearches::ALL
         .iter()
         .position(|&listed| listed == raw)
         .unwrap_or_default();
      self.live.raw.store(place, Ordering::Relaxed);
   }

   /// What the body of a raw search is now.
   #[must_use]
   pub fn raw_body(&self) -> RawBody {
      match self.raw_searches() {
         RawSearches::Off => RawBody::Refused,
         RawSearches::Same if self.send_as().covers("SearchTimeline") => RawBody::Reshaped,
         RawSearches::Web | RawSearches::Same => RawBody::Exact,
      }
   }

   /// Whether this call of a query sent both ways starts as a `POST`. Every
   /// other one does, operation by operation, so each of a query's two
   /// windows takes half its calls whatever else is being asked for.
   #[must_use]
   pub fn post_turn(&self, operation: &str) -> bool {
      index_of(operation).is_some_and(|index| {
         self.live.turns[index]
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(2)
      })
   }

   /// What is known of whether any account has a window left for the `GET`
   /// of `operation`, or for its `POST`.
   #[must_use]
   pub fn budget(&self, operation: &str, post: bool) -> Budget {
      self.budget_at(operation, post, self.live.started.elapsed())
   }

   /// [`Self::budget`] by the caller's clock, as time since this was made.
   fn budget_at(&self, operation: &str, post: bool, now: Duration) -> Budget {
      // Nothing is kept for a name that is no operation here, and nothing
      // sends one both ways.
      let Some(index) = index_of(operation) else {
         return Budget::Seen(true);
      };
      let cell = &self.live.looks[index][usize::from(post)];
      let seen = cell.load(Ordering::Relaxed);
      let now = stamp(now);
      if seen != 0 && now.saturating_sub(seen >> 1) < stamp(LOOK_EVERY) - 1 {
         return Budget::Seen(seen & 1 == 1);
      }
      // Whoever moves the time on first is the one to read the pool. The
      // rest go by the last reading meanwhile, and by a window being there
      // before there has been one.
      let held = if seen == 0 { 1 } else { seen & 1 };
      match cell.compare_exchange(
         seen,
         (now << 1) | held,
         Ordering::Relaxed,
         Ordering::Relaxed,
      ) {
         Ok(_) => Budget::Look,
         Err(current) => Budget::Seen(current & 1 == 1),
      }
   }

   /// What the pool held for one verb of `operation` when it was read, or
   /// when a call was turned away for want of an account.
   pub fn note_budget(&self, operation: &str, post: bool, has: bool) {
      self.note_budget_at(operation, post, has, self.live.started.elapsed());
   }

   fn note_budget_at(&self, operation: &str, post: bool, has: bool, now: Duration) {
      if let Some(index) = index_of(operation) {
         self.live.looks[index][usize::from(post)]
            .store((stamp(now) << 1) | u64::from(has), Ordering::Relaxed);
      }
   }

   /// X answered a `POST` of `operation` against a window of `limit` calls.
   /// `Some` when that is not the window it is listed under here, with the
   /// size that was expected, the first time it is seen.
   ///
   /// The pool keeps one record for the `POST`s listed on the shared window,
   /// so the list has to be right: a query X has since given a window of its
   /// own would be held back by the others' spending, and one that joined
   /// the shared window would spend it unseen. Either shows in the size X
   /// names. This only says so. The list is compiled in
   /// ([`crate::types::has_own_post_window`]), and correcting it is a
   /// change to it.
   ///
   /// A query on the shared window is said once, and the shared window
   /// changing size is said once for all of them and not once each.
   #[must_use]
   pub fn unexpected_post_window(&self, operation: &str, limit: i32) -> Option<u16> {
      if limit <= 0 {
         return None;
      }
      let index = index_of(operation)?;
      let shared = i32::from(SHARED_POST_WINDOW);
      let expected = match OPERATIONS[index].post_window {
         PostWindow::Shared if limit != shared => SHARED_POST_WINDOW,
         // A window of its own the size of the shared one cannot be told
         // from it by size.
         PostWindow::Own(calls) if limit == shared && calls != SHARED_POST_WINDOW => calls,
         PostWindow::Shared | PostWindow::Own(_) => return None,
      };
      let bit = 1 << index;
      if self.live.drifted.fetch_or(bit, Ordering::Relaxed) & bit != 0 {
         return None;
      }
      if expected == SHARED_POST_WINDOW
         && self.live.shared_size.swap(limit, Ordering::Relaxed) == limit
      {
         return None;
      }
      Some(expected)
   }
}

impl Default for RequestMethods {
   fn default() -> Self {
      Self::new(Verbs::defaults())
   }
}

#[cfg(test)]
mod tests {
   use std::collections::{
      BTreeMap,
      BTreeSet,
   };

   use regex::Regex;

   use super::*;

   #[test]
   fn every_operation_is_listed_once_under_a_group() {
      let names: BTreeSet<&str> = OPERATIONS.iter().map(|operation| operation.name).collect();
      assert_eq!(names.len(), OPERATIONS.len(), "a name is listed twice");
      for operation in OPERATIONS {
         assert!(Group::ALL.contains(&operation.group), "{}", operation.name);
         assert!(!operation.serves.is_empty(), "{}", operation.name);
         assert!(index_of(operation.name).is_some());
      }
      // The search query's verb is the request mode, not this list.
      assert!(index_of("SearchTimeline").is_none());
   }

   /// A query added to the client has to be listed here too, or the page
   /// that sets its verb would not show it. The client's source is read for
   /// the endpoint constants it sends, and each is looked up by the name in
   /// its path.
   #[test]
   fn every_query_the_client_sends_can_be_set() {
      let constants: BTreeMap<String, String> = Regex::new(
         r#"pub const (GRAPH_[A-Z0-9_]+): &str =\s*"(?:post:)?[^"/]+/([A-Za-z0-9_]+)";"#,
      )
      .unwrap()
      .captures_iter(include_str!("endpoints.rs"))
      .map(|caps| (caps[1].to_owned(), caps[2].to_owned()))
      .collect();
      assert!(constants.len() > 30, "the endpoint constants were not read");

      let sent = Regex::new("endpoints::(GRAPH_[A-Z0-9_]+)").unwrap();
      let mut seen = BTreeSet::new();
      for source in [
         include_str!("client_endpoints.rs"),
         include_str!("probe.rs"),
      ] {
         for caps in sent.captures_iter(source) {
            // `GRAPH_SEARCH_LISTS` is an alias of the search query.
            let Some(name) = constants.get(&caps[1]) else {
               assert_eq!(&caps[1], "GRAPH_SEARCH_LISTS", "an endpoint with no path");
               continue;
            };
            if name == "SearchTimeline" {
               continue;
            }
            assert!(
               index_of(name).is_some(),
               "{name} is sent by the client and missing from OPERATIONS"
            );
            seen.insert(name.clone());
         }
      }
      for operation in OPERATIONS {
         assert!(
            seen.contains(operation.name),
            "{} is listed and the client no longer sends it",
            operation.name
         );
      }
   }

   /// The pool keeps one window for the `POST`s that share one, and reads
   /// which those are from its own list. It has to be this one.
   #[test]
   fn the_pool_and_the_page_agree_on_which_posts_share_a_window() {
      use crate::{
         api::endpoints,
         types::{
            SHARED_WINDOW_KEY,
            has_own_post_window,
            window_key,
         },
      };

      for operation in OPERATIONS {
         let own = matches!(operation.post_window, PostWindow::Own(_));
         assert_eq!(
            has_own_post_window(operation.name),
            own,
            "{}",
            operation.name
         );
         let post = format!("post:anyId/{}", operation.name);
         assert_eq!(
            window_key(&post) == SHARED_WINDOW_KEY,
            !own,
            "{}",
            operation.name
         );
         // A GET is never counted in it.
         assert_eq!(window_key(&post["post:".len()..]), &post["post:".len()..]);
      }
      // The search query has a POST window of its own too, and no row here.
      assert!(has_own_post_window("SearchTimeline"));

      // The two calls X counts in the shared window that are no query are
      // named in the pool by the keys the client makes them under.
      for shared in [endpoints::STRATO_TRANSLATE, endpoints::SEARCH_SAFETY] {
         assert_eq!(window_key(shared), SHARED_WINDOW_KEY, "{shared}");
      }
      for own in [
         endpoints::ACCOUNT_SETTINGS,
         endpoints::VERIFY_CREDENTIALS,
         endpoints::GRAPH_SEARCH_TIMELINE,
         endpoints::GRAPH_SEARCH_TIMELINE_POST,
      ] {
         assert_eq!(window_key(own), own);
      }
   }

   const NOBODY: [&str; 0] = [];

   fn posting(names: &[&str]) -> Verbs {
      let (verbs, unknown) = Verbs::from_names(names, NOBODY);
      assert!(unknown.is_empty(), "{unknown:?}");
      verbs
   }

   #[test]
   fn the_list_timeline_alone_is_posted_until_someone_chooses() {
      let defaults = Verbs::defaults();
      assert_eq!(defaults.names(Verb::Post), vec!["ListLatestTweetsTimeline"]);
      assert_eq!(defaults.count(Verb::Both), 0);
      assert_eq!(defaults.count(Verb::Get), OPERATIONS.len() - 1);
      assert_eq!(defaults, Verbs::default());
      assert_eq!(defaults.verb("ListLatestTweetsTimeline"), Verb::Post);
      assert_eq!(
         Verbs::all(Verb::Get).verb("ListLatestTweetsTimeline"),
         Verb::Get
      );
   }

   #[test]
   fn every_query_can_be_sent_the_same_way() {
      for verb in Verb::ALL {
         let all = Verbs::all(verb);
         assert_eq!(all.count(verb), OPERATIONS.len(), "{verb:?}");
         assert_eq!(all.names(verb).len(), OPERATIONS.len(), "{verb:?}");
         for other in Verb::ALL {
            if other != verb {
               assert_eq!(all.count(other), 0, "{verb:?} {other:?}");
            }
         }
         for operation in OPERATIONS {
            assert_eq!(all.verb(operation.name), verb, "{}", operation.name);
         }
         // A name that is no operation here is not moved by any choice.
         assert_eq!(all.verb("SearchTimeline"), Verb::Get);
         assert_eq!(all.verb("NoSuchQuery"), Verb::Get);
      }
      assert_eq!(
         Verb::ALL.map(Verb::as_str),
         ["get", "post", "both"],
         "the form's values"
      );
   }

   #[test]
   fn a_choice_is_read_from_names_and_written_back_in_listed_order() {
      let (verbs, unknown) = Verbs::from_names(
         [
            "TweetDetail",
            " UserResultByIdQuery ",
            "TweetDetail",
            "",
            "tweetdetail",
            "NoSuchQuery",
            "Followers",
         ],
         ["Retweeters", "Followers", "AlsoNoQuery"],
      );
      assert_eq!(unknown, vec!["tweetdetail", "NoSuchQuery", "AlsoNoQuery"]);
      assert_eq!(verbs.names(Verb::Post), vec![
         "UserResultByIdQuery",
         "TweetDetail"
      ]);
      // On both lists, it goes out both ways.
      assert_eq!(verbs.names(Verb::Both), vec!["Followers", "Retweeters"]);
      assert_eq!(verbs.count(Verb::Post), 2);
      assert_eq!(verbs.count(Verb::Both), 2);
      assert_eq!(verbs.count(Verb::Get), OPERATIONS.len() - 4);
      assert_eq!(verbs.verb("TweetDetail"), Verb::Post);
      assert_eq!(verbs.verb("Followers"), Verb::Both);
      assert_eq!(verbs.verb("Following"), Verb::Get);
      assert_eq!(verbs.verb("NoSuchQuery"), Verb::Get);
      assert_eq!(
         Verbs::from_names(verbs.names(Verb::Post), verbs.names(Verb::Both)),
         (verbs, Vec::new())
      );

      // Set again, an operation has the verb it was given last.
      let (moved, _) = verbs.with(["TweetDetail", "Retweeters"], Verb::Get);
      assert_eq!(moved.names(Verb::Post), vec!["UserResultByIdQuery"]);
      assert_eq!(moved.names(Verb::Both), vec!["Followers"]);
   }

   #[test]
   fn the_shared_window_counts_only_queries_without_their_own() {
      let own = posting(&["TweetDetail", "Following", "ListLatestTweetsTimeline"]);
      assert_eq!(own.sharing_a_window(), 0);
      assert_eq!(own.only_on_the_shared_window(), 0);

      let mixed = posting(&["TweetDetail", "Retweeters", "MediaTimelineV2"]);
      assert_eq!(mixed.sharing_a_window(), 2);
      assert_eq!(mixed.only_on_the_shared_window(), 2);

      // Sent both ways, a query still spends the shared window with its
      // POSTs, and has its GET to go on with when that is gone.
      let (both, _) = mixed.with(["Retweeters", "AudioSpaceById"], Verb::Both);
      assert_eq!(both.sharing_a_window(), 3);
      assert_eq!(both.only_on_the_shared_window(), 1);
      assert_eq!(Verbs::all(Verb::Both).only_on_the_shared_window(), 0);
      assert_eq!(
         Verbs::all(Verb::Post).only_on_the_shared_window(),
         Verbs::all(Verb::Both).sharing_a_window()
      );

      for operation in OPERATIONS {
         if let PostWindow::Own(calls) = operation.post_window {
            // Where X keeps a POST window apart, it is the GET window's size.
            assert_eq!(Some(calls), operation.get_window, "{}", operation.name);
         }
      }
   }

   #[test]
   fn the_choice_in_force_is_replaced_whole_for_every_holder() {
      let live = RequestMethods::default();
      let held_by_the_client = live.clone();
      assert_eq!(
         held_by_the_client.verb("ListLatestTweetsTimeline"),
         Verb::Post
      );
      assert_eq!(held_by_the_client.verb("TweetDetail"), Verb::Get);
      assert_eq!(held_by_the_client.verb("SearchTimeline"), Verb::Get);

      let (chosen, _) = Verbs::from_names(["TweetDetail"], ["Followers"]);
      live.set(chosen);
      assert_eq!(held_by_the_client.verb("TweetDetail"), Verb::Post);
      assert_eq!(held_by_the_client.verb("Followers"), Verb::Both);
      assert_eq!(
         held_by_the_client.verb("ListLatestTweetsTimeline"),
         Verb::Get
      );
      assert_eq!(held_by_the_client.current(), chosen);
   }

   #[test]
   fn a_query_sent_both_ways_takes_turns_of_its_own() {
      let live = RequestMethods::default();
      let held_by_the_pool = live.clone();
      // POST first, then GET, whatever other queries are asked for between.
      assert!(live.post_turn("TweetDetail"));
      assert!(live.post_turn("Followers"));
      assert!(live.post_turn("Retweeters"));
      assert!(!live.post_turn("TweetDetail"));
      assert!(live.post_turn("TweetDetail"));
      assert!(!live.post_turn("Followers"));
      assert!(!live.post_turn("TweetDetail"));
      // The turns are the handle's, whoever holds a copy of it.
      assert!(!held_by_the_pool.post_turn("Retweeters"));
      assert!(live.post_turn("Retweeters"));
      // No turn is kept for a name that is no operation here.
      assert!(!live.post_turn("SearchTimeline"));
      assert!(!live.post_turn("SearchTimeline"));
   }

   #[test]
   fn the_pool_is_read_for_a_verb_once_and_gone_by_until_it_is_due_again() {
      let live = RequestMethods::default();
      let at = Duration::from_millis;
      let (get, post) = (false, true);

      // Nobody has looked: the first to ask is the one to, and the rest go
      // by there being a window until it has.
      assert_eq!(live.budget_at("TweetDetail", post, at(0)), Budget::Look);
      assert_eq!(
         live.budget_at("TweetDetail", post, at(1)),
         Budget::Seen(true)
      );
      // Each verb, and each query, is read for itself.
      assert_eq!(live.budget_at("TweetDetail", get, at(1)), Budget::Look);
      assert_eq!(live.budget_at("Followers", post, at(1)), Budget::Look);

      // It held none, and that is gone by until it is due.
      live.note_budget_at("TweetDetail", post, false, at(2));
      assert_eq!(
         live.budget_at("TweetDetail", post, at(3)),
         Budget::Seen(false)
      );
      let due = Duration::from_millis(2) + LOOK_EVERY;
      assert_eq!(
         live.budget_at("TweetDetail", post, due.saturating_sub(at(1))),
         Budget::Seen(false)
      );
      // Due: one caller looks, and the others keep to the last reading.
      assert_eq!(live.budget_at("TweetDetail", post, due), Budget::Look);
      assert_eq!(
         live.budget_at("TweetDetail", post, due + at(1)),
         Budget::Seen(false)
      );
      live.note_budget_at("TweetDetail", post, true, due + at(2));
      assert_eq!(
         live.budget_at("TweetDetail", post, due + at(3)),
         Budget::Seen(true)
      );

      // A call turned away says so at once, without waiting to be due.
      live.note_budget_at("TweetDetail", post, false, due + at(4));
      assert_eq!(
         live.budget_at("TweetDetail", post, due + at(5)),
         Budget::Seen(false)
      );
      // The GET's reading was never touched by any of it.
      live.note_budget_at("TweetDetail", get, true, due + at(5));
      assert_eq!(
         live.budget_at("TweetDetail", get, due + at(6)),
         Budget::Seen(true)
      );

      // Nothing is kept for a name that is no operation here.
      assert_eq!(
         live.budget_at("SearchTimeline", post, at(0)),
         Budget::Seen(true)
      );
      live.note_budget_at("SearchTimeline", post, false, at(0));
      assert_eq!(
         live.budget_at("SearchTimeline", post, at(1)),
         Budget::Seen(true)
      );
   }

   #[test]
   fn a_window_x_names_that_is_not_the_one_listed_is_said_once() {
      let live = RequestMethods::default();
      let shared = i32::from(SHARED_POST_WINDOW);

      // What was measured is what is listed.
      assert_eq!(live.unexpected_post_window("Retweeters", shared), None);
      assert_eq!(live.unexpected_post_window("TweetDetail", 300), None);
      // A window of its own of another size is still its own.
      assert_eq!(live.unexpected_post_window("TweetDetail", 150), None);
      // No window named, or a name that is no operation here.
      assert_eq!(live.unexpected_post_window("Retweeters", 0), None);
      assert_eq!(live.unexpected_post_window("SearchTimeline", 50), None);

      // A query listed with its own window answers with the shared one's.
      assert_eq!(
         live.unexpected_post_window("TweetDetail", shared),
         Some(300)
      );
      assert_eq!(live.unexpected_post_window("TweetDetail", shared), None);

      // A query listed on the shared window answers with another size:
      // said for the first, and not again for the others that say the same.
      assert_eq!(
         live.unexpected_post_window("Retweeters", 500),
         Some(SHARED_POST_WINDOW)
      );
      assert_eq!(live.unexpected_post_window("Retweeters", 500), None);
      assert_eq!(live.unexpected_post_window("MediaTimelineV2", 500), None);
      // Another size again is other news.
      assert_eq!(
         live.unexpected_post_window("AudioSpaceById", 50),
         Some(SHARED_POST_WINDOW)
      );
      assert_eq!(live.unexpected_post_window("AudioSpaceById", 50), None);
   }
}
