//! Every other answer X gives, kept for a day.
//!
//! The first page of a profile is the one page worth keeping for a week:
//! X's account record says for one small call whether it has changed. There
//! is no such question to ask about the page of a post, a list of
//! retweeters, a tab, or the next page of anything. So X's answers for those
//! are kept as they come and served again on age alone:
//!
//! - **a post's page and its retweeters** for a tenth of the age the post had
//!   when X answered, and fifteen minutes at least. A post from last month is
//!   not asked about again for a day; one from an hour ago, for fifteen
//!   minutes.
//! - **the first page of a tab** for fifteen minutes.
//! - **a later page of anything** for a day. A cursor names a place in a list,
//!   and what comes after that place does not change when the account posts
//!   again.
//!
//! Never for more than a day, whatever the post's age, and less when
//! `pageStore.answerHours` says less: a post its author has deleted, or an
//! account that has gone protected, is not shown here longer than that. And
//! not at all once X has shown the account closed.
//!
//! When X fails, a copy past its route's freshness window can be used up to
//! the store's hard age limit. Keep it compressed until it is actually needed.
//!
//! This does not save much, and is not meant to be read as if it did. On the
//! day it was built 6.7% of post pages, 2.4% of retweeter lists and 4.7% of
//! later profile pages were for something already asked for that day. The
//! rest were asked for once.
//!
//! Healthy rows are only inserted, into a table for the day, and the day
//! before yesterday's table is dropped whole.

use std::{
   collections::HashMap,
   future::Future,
   marker::PhantomData,
   sync::{
      Arc,
      Mutex,
      PoisonError,
      Weak,
      atomic::Ordering,
   },
   time::Instant,
};

use bytes::Bytes;
use serde::{
   Deserialize,
   Serialize,
   de::DeserializeOwned,
};
use tokio::{
   sync::mpsc,
   task::spawn_blocking,
   time::{
      MissedTickBehavior,
      interval,
   },
};
use tokio_postgres::{
   Client,
   Row,
};

use super::{
   BATCH,
   DAY,
   FLUSH_EVERY,
   Inner,
   PageStore,
   day_table,
   due,
   now_unix,
   x_did_not_answer,
};
use crate::{
   api::{
      CommunityInfo,
      NflGame,
      ScheduledGame,
      SpaceSpeaker,
      WatchedBroadcast,
      WatchedSpace,
   },
   cache::repair::{
      Cache,
      Probe,
      describe,
   },
   error::Error,
   store::{
      flight::{
         FlightLeader,
         FlightOutcome,
         FlightRole,
         await_flight,
      },
      heard::Said,
      hot::{
         Hit,
         Key,
         Value,
      },
      name,
      pack::{
         UnpackError,
         squeeze_fast,
         unsqueeze,
      },
   },
   types::{
      AccountContext,
      Article,
      Chain,
      Conversation,
      EditHistory,
      ExploreFeed,
      ExploreTab,
      List,
      PaginatedResult,
      Timeline,
      Translation,
      TrendStory,
      Tweet,
      Tweets,
      User,
   },
};

/// Prune tomorrow's empty partitions and keep the rolling retention limit
/// independent of when yesterday's table is dropped.
pub const LOOKUP: &str = "\
SELECT fetched, body FROM answers
WHERE kind = $1 AND key = $2 AND fetched BETWEEN $3 AND $4 ORDER BY fetched DESC LIMIT 1";

/// One bounded index walk per distinct hash, not every version of every key.
pub const LOOKUP_BATCH: &str = "\
SELECT hit.fetched, hit.body, wanted.key
FROM unnest($2::bigint[]) AS wanted(key)
CROSS JOIN LATERAL (
   SELECT fetched, body FROM answers
   WHERE kind = $1 AND answers.key = wanted.key AND fetched BETWEEN $3 AND $4
   ORDER BY fetched DESC LIMIT 1
) AS hit";

const INSERT: &str = "\
INSERT INTO answers (kind, key, fetched, body)
SELECT * FROM unnest($1::smallint[], $2::bigint[], $3::bigint[], $4::bytea[])
ON CONFLICT DO NOTHING";

const DAY_TABLES: &str = "\
SELECT child.relname FROM pg_inherits JOIN pg_class AS child ON child.oid = pg_inherits.inhrelid \
                          WHERE pg_inherits.inhparent = 'answers'::regclass ORDER BY \
                          child.relname";

/// A post's page is served for this long whatever the post's age...
const POST_AT_LEAST: i64 = 15 * 60;
/// ...and beyond that for this share of the age it had when X answered.
const POST_SHARE_OF_AGE: i64 = 10;
/// The first page of a tab is served for this long.
pub const FIRST_PAGE_FOR: i64 = 15 * 60;
/// A later cursor page of any timeline or list is served for up to a day.
pub const LATER_PAGE_FOR: i64 = DAY;
/// First page of a search query (tweets, users, lists, RSS) is served for this
/// long before asking X again.
pub const SEARCH_FIRST_FOR: i64 = 5 * 60;
/// Live-ish pages (Spaces, Broadcasts, NFL game scoreboards) are served for
/// this long before asking X again.
pub const LIVE_EVENT_FOR: i64 = 5 * 60;
/// Twitter's ids have carried their time since November 2010, counted in
/// milliseconds from this one.
const ID_EPOCH_MS: i64 = 1_288_834_974_657;

/// What kind of answer a row holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
   /// A post's page: the post, what it answers, and its replies.
   Thread,
   /// A list of accounts: who reposted a post, followers, following, members.
   People,
   /// A page of posts: a tab, or a later page of a profile, list, or community.
   Posts,
   /// A single post lookup.
   Tweet,
   /// A list's header record.
   List,
   /// A post translation (Strato or Kagi).
   Translation,
   /// An account's "About this account" record.
   Context,
   /// An Explore tab feed.
   Explore,
   /// A trending story page.
   Story,
   /// An NFL schedule list.
   Schedule,
   /// A community's header record.
   Community,
   /// Discovered Explore tabs.
   ExploreTabs,
   /// A page of friend numeric IDs (`1.1/friends/ids`).
   FriendIds,
   /// A long-form X Article (`/i/article/{id}`).
   Article,
   /// A post's edit history (`/{user}/status/{id}/history`).
   EditHistory,
   /// A single account record looked up by numeric ID.
   User,
   /// A paginated list of Twitter Lists (e.g. list search).
   Lists,
   /// An X Space (`/i/spaces/{id}`).
   Space,
   /// A live or replay Broadcast (`/i/broadcasts/{id}`).
   Broadcast,
   /// An NFL game page (scoreboard + highlights/timeline tweets).
   GamePage,
}

/// The counters one kind of answer is counted under.
struct Counters {
   asked:   &'static str,
   served:  &'static str,
   no_copy: &'static str,
   too_old: &'static str,
   closed:  &'static str,
   instead: &'static str,
   kept:    &'static str,
   bytes:   &'static str,
}

const THREAD: Counters = Counters {
   asked:   name::THREAD_ASKED,
   served:  name::THREAD_SERVED,
   no_copy: name::THREAD_NO_COPY,
   too_old: name::THREAD_TOO_OLD,
   closed:  name::THREAD_CLOSED,
   instead: name::THREAD_INSTEAD,
   kept:    name::THREAD_KEPT,
   bytes:   name::THREAD_BYTES,
};
const PEOPLE: Counters = Counters {
   asked:   name::PEOPLE_ASKED,
   served:  name::PEOPLE_SERVED,
   no_copy: name::PEOPLE_NO_COPY,
   too_old: name::PEOPLE_TOO_OLD,
   closed:  name::PEOPLE_CLOSED,
   instead: name::PEOPLE_INSTEAD,
   kept:    name::PEOPLE_KEPT,
   bytes:   name::PEOPLE_BYTES,
};
const TAB: Counters = Counters {
   asked:   name::TAB_ASKED,
   served:  name::TAB_SERVED,
   no_copy: name::TAB_NO_COPY,
   too_old: name::TAB_TOO_OLD,
   closed:  name::TAB_CLOSED,
   instead: name::TAB_INSTEAD,
   kept:    name::TAB_KEPT,
   bytes:   name::TAB_BYTES,
};
const OTHER: Counters = Counters {
   asked:   name::OTHER_ASKED,
   served:  name::OTHER_SERVED,
   no_copy: name::OTHER_NO_COPY,
   too_old: name::OTHER_TOO_OLD,
   closed:  name::OTHER_CLOSED,
   instead: name::OTHER_INSTEAD,
   kept:    name::OTHER_KEPT,
   bytes:   name::OTHER_BYTES,
};

impl Kind {
   const fn code(self) -> i16 {
      match self {
         Self::Thread => 1,
         Self::People => 2,
         Self::Posts => 3,
         Self::Tweet => 4,
         Self::List => 5,
         Self::Translation => 6,
         Self::Context => 7,
         Self::Explore => 8,
         Self::Story => 9,
         Self::Schedule => 10,
         Self::Community => 11,
         Self::ExploreTabs => 12,
         Self::FriendIds => 13,
         Self::Article => 14,
         Self::EditHistory => 15,
         Self::User => 16,
         Self::Lists => 17,
         Self::Space => 18,
         Self::Broadcast => 19,
         Self::GamePage => 20,
      }
   }

   const fn counters(self) -> &'static Counters {
      match self {
         Self::Thread => &THREAD,
         Self::People => &PEOPLE,
         Self::Posts => &TAB,
         Self::Tweet
         | Self::List
         | Self::Translation
         | Self::Context
         | Self::Explore
         | Self::Story
         | Self::Schedule
         | Self::Community
         | Self::ExploreTabs
         | Self::FriendIds
         | Self::Article
         | Self::EditHistory
         | Self::User
         | Self::Lists
         | Self::Space
         | Self::Broadcast
         | Self::GamePage => &OTHER,
      }
   }
}

/// How long a kept answer is served for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoodFor {
   /// By the age of the post with this id; see the module.
   Post(i64),
   /// For this many seconds.
   Seconds(i64),
}

impl GoodFor {
   /// The seconds a copy made at `fetched` is served for, `at_most` at the
   /// longest.
   const fn seconds(self, fetched: i64, at_most: i64) -> i64 {
      let wanted = match self {
         Self::Post(id) => {
            let share = (fetched - posted(id)) / POST_SHARE_OF_AGE;
            if share > POST_AT_LEAST {
               share
            } else {
               POST_AT_LEAST
            }
         },
         Self::Seconds(seconds) => seconds,
      };
      if wanted > at_most { at_most } else { wanted }
   }
}

/// When the post `id` was written, in Unix seconds, by its id. An id from
/// before ids carried the time reads as the day they began to, which is old
/// enough for every purpose here.
pub const fn posted(id: i64) -> i64 {
   ((id >> 22_u32) + ID_EPOCH_MS) / 1000
}

/// An answer from X that can be kept.
pub trait Answer: Sized {
   /// The answer as it is written to a row.
   type Row: Serialize + DeserializeOwned + Send + 'static;
   const KIND: Kind;
   /// Older layouts can be used on refresh failure only, never as fresh.
   const REVISION: u8 = 0;

   fn row(&self) -> Self::Row;
   fn from_row(row: Self::Row) -> Self;

   fn usable_previous_revision(&self, _revision: u8) -> bool {
      false
   }

   /// The account the answer is about, when the answer itself says. Nothing
   /// of an account X has shown closed is served.
   fn owner(&self) -> Option<i64> {
      None
   }

   /// Whether it is an answer, and not X coming back empty-handed.
   fn is_answer(&self) -> bool {
      true
   }
}

/// A page of a list, as a row holds it.
#[derive(Deserialize, Serialize)]
#[serde(default)]
pub struct Listing<T> {
   content:   Vec<T>,
   top:       Option<String>,
   bottom:    Option<String>,
   beginning: bool,
}

// Not derived: that would ask `T: Default`, and a `User` list has no use
// for one.
impl<T> Default for Listing<T> {
   fn default() -> Self {
      Self {
         content:   Vec::new(),
         top:       None,
         bottom:    None,
         beginning: false,
      }
   }
}

impl<T: Clone + Default> Listing<T> {
   fn of(page: &PaginatedResult<T>) -> Self {
      Self {
         content:   page.content.clone(),
         top:       page.top.clone(),
         bottom:    page.bottom.clone(),
         beginning: page.beginning,
      }
   }

   fn into_page(self) -> PaginatedResult<T> {
      PaginatedResult {
         content: self.content,
         top: self.top,
         bottom: self.bottom,
         beginning: self.beginning,
         ..PaginatedResult::default()
      }
   }
}

/// A run of posts in a thread, as a row holds it.
#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Run {
   content:  Tweets,
   has_more: bool,
   cursor:   Option<String>,
}

impl Run {
   fn of(chain: &Chain) -> Self {
      Self {
         content:  chain.content.clone(),
         has_more: chain.has_more,
         cursor:   chain.cursor.clone(),
      }
   }

   fn into_chain(self) -> Chain {
      Chain {
         content:  self.content,
         has_more: self.has_more,
         cursor:   self.cursor,
      }
   }
}

/// A post's page, as a row holds it.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Thread {
   tweet:   Tweet,
   before:  Run,
   after:   Run,
   replies: Listing<Run>,
}

impl Answer for Conversation {
   type Row = Thread;

   const KIND: Kind = Kind::Thread;
   const REVISION: u8 = 1;

   fn row(&self) -> Thread {
      Thread {
         tweet:   self.tweet.clone(),
         before:  Run::of(&self.before),
         after:   Run::of(&self.after),
         replies: Listing {
            content:   self.replies.content.iter().map(Run::of).collect(),
            top:       self.replies.top.clone(),
            bottom:    self.replies.bottom.clone(),
            beginning: self.replies.beginning,
         },
      }
   }

   fn from_row(row: Thread) -> Self {
      Self {
         tweet:   row.tweet,
         before:  row.before.into_chain(),
         after:   row.after.into_chain(),
         replies: PaginatedResult {
            content: row
               .replies
               .content
               .into_iter()
               .map(Run::into_chain)
               .collect(),
            top: row.replies.top,
            bottom: row.replies.bottom,
            beginning: row.replies.beginning,
            ..PaginatedResult::default()
         },
      }
   }

   fn owner(&self) -> Option<i64> {
      self.tweet.user.id.parse().ok()
   }

   fn usable_previous_revision(&self, revision: u8) -> bool {
      // Old syndication rows could include a parent but never replies or a
      // thread continuation. Keep proven TweetDetail copies for outages.
      revision == 0
         && (!self.replies.content.is_empty()
            || !self.after.content.is_empty()
            || self.tweet.usable_previous_revision(revision))
   }

   /// A later page of replies comes without the post. A first page without
   /// one, or with one that is not to be seen, is X saying there is none.
   fn is_answer(&self) -> bool {
      if self.tweet.id == 0 {
         !self.replies.content.is_empty()
      } else {
         self.tweet.is_answer()
      }
   }
}

impl Answer for PaginatedResult<User> {
   type Row = Listing<User>;

   const KIND: Kind = Kind::People;

   fn row(&self) -> Listing<User> {
      Listing::of(self)
   }

   fn from_row(row: Listing<User>) -> Self {
      row.into_page()
   }
}

impl Answer for Timeline {
   type Row = Listing<Tweets>;

   const KIND: Kind = Kind::Posts;

   fn row(&self) -> Listing<Tweets> {
      Listing::of(self)
   }

   fn from_row(row: Listing<Tweets>) -> Self {
      row.into_page()
   }

   /// X answers some timelines with nothing when there is something. An
   /// empty page is asked for again and not kept.
   fn is_answer(&self) -> bool {
      self.content.iter().any(|group| !group.is_empty())
   }
}

impl Answer for Tweet {
   type Row = Self;

   const KIND: Kind = Kind::Tweet;
   const REVISION: u8 = 1;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn owner(&self) -> Option<i64> {
      self.user.id.parse().ok()
   }

   fn usable_previous_revision(&self, revision: u8) -> bool {
      // Before bookmarks and source tracking, only these counts distinguish
      // a full result from a preview. New posts can legitimately have zeros.
      revision == 0 && (self.stats.retweets > 0 || self.stats.quotes > 0 || self.stats.views > 0)
   }

   fn is_answer(&self) -> bool {
      self.available && self.id > 0 && !self.syndicated
   }
}

impl Answer for List {
   type Row = Self;

   const KIND: Kind = Kind::List;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      !self.id.is_empty()
   }
}

impl Answer for Translation {
   type Row = Self;

   const KIND: Kind = Kind::Translation;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      !self.text.is_empty()
   }
}

impl Answer for AccountContext {
   type Row = Self;

   const KIND: Kind = Kind::Context;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }
}

impl Answer for ExploreFeed {
   type Row = Self;

   const KIND: Kind = Kind::Explore;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      !self.items.is_empty()
   }
}

impl Answer for TrendStory {
   type Row = Self;

   const KIND: Kind = Kind::Story;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      !self.id.is_empty()
   }
}

impl Answer for Vec<ScheduledGame> {
   type Row = Self;

   const KIND: Kind = Kind::Schedule;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      !self.is_empty()
   }
}

impl Answer for CommunityInfo {
   type Row = Self;

   const KIND: Kind = Kind::Community;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      !self.id.is_empty()
   }
}

impl Answer for Vec<ExploreTab> {
   type Row = Self;

   const KIND: Kind = Kind::ExploreTabs;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      !self.is_empty()
   }
}

impl Answer for (Vec<String>, Option<String>) {
   type Row = Self;

   const KIND: Kind = Kind::FriendIds;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }
}

impl Answer for Article {
   type Row = Self;

   const KIND: Kind = Kind::Article;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn owner(&self) -> Option<i64> {
      self.user.id.parse().ok()
   }

   fn is_answer(&self) -> bool {
      !self.title.is_empty() || !self.paragraphs.is_empty()
   }
}

impl Answer for EditHistory {
   type Row = Self;

   const KIND: Kind = Kind::EditHistory;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn owner(&self) -> Option<i64> {
      self.latest.user.id.parse().ok()
   }

   fn is_answer(&self) -> bool {
      self.latest.id > 0
   }
}

impl Answer for User {
   type Row = Self;

   const KIND: Kind = Kind::User;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn owner(&self) -> Option<i64> {
      self.id.parse().ok()
   }

   fn is_answer(&self) -> bool {
      !self.id.is_empty() && !self.username.is_empty()
   }
}

impl Answer for PaginatedResult<List> {
   type Row = Listing<List>;

   const KIND: Kind = Kind::Lists;

   fn row(&self) -> Listing<List> {
      Listing::of(self)
   }

   fn from_row(row: Listing<List>) -> Self {
      row.into_page()
   }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SpeakerRow {
   username: String,
   name:     String,
   avatar:   String,
   verified: bool,
   role:     String,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
pub struct SpaceRow {
   id:          String,
   title:       String,
   state:       String,
   status_line: String,
   host:        String,
   listeners:   i64,
   replays:     i64,
   replay:      bool,
   started:     Option<i64>,
   ended:       Option<i64>,
   speakers:    Vec<SpeakerRow>,
   m3u8:        String,
}

impl Answer for WatchedSpace {
   type Row = SpaceRow;

   const KIND: Kind = Kind::Space;

   fn row(&self) -> SpaceRow {
      SpaceRow {
         id:          self.id.clone(),
         title:       self.title.clone(),
         state:       self.state.clone(),
         status_line: self.status_line.clone(),
         host:        self.host.clone(),
         listeners:   self.listeners,
         replays:     self.replays,
         replay:      self.replay,
         started:     self.started.map(time::OffsetDateTime::unix_timestamp),
         ended:       self.ended.map(time::OffsetDateTime::unix_timestamp),
         speakers:    self
            .speakers
            .iter()
            .map(|speaker| SpeakerRow {
               username: speaker.username.clone(),
               name:     speaker.name.clone(),
               avatar:   speaker.avatar.clone(),
               verified: speaker.verified,
               role:     speaker.role.to_owned(),
            })
            .collect(),
         m3u8:        self.m3u8.clone(),
      }
   }

   fn from_row(row: SpaceRow) -> Self {
      Self {
         id:          row.id,
         title:       row.title,
         state:       row.state,
         status_line: row.status_line,
         host:        row.host,
         listeners:   row.listeners,
         replays:     row.replays,
         replay:      row.replay,
         started:     row
            .started
            .and_then(|ts| time::OffsetDateTime::from_unix_timestamp(ts).ok()),
         ended:       row
            .ended
            .and_then(|ts| time::OffsetDateTime::from_unix_timestamp(ts).ok()),
         speakers:    row
            .speakers
            .into_iter()
            .map(|speaker| SpaceSpeaker {
               username: speaker.username,
               name:     speaker.name,
               avatar:   speaker.avatar,
               verified: speaker.verified,
               role:     match speaker.role.as_str() {
                  "Host" => "Host",
                  "Co-host" => "Co-host",
                  _ => "",
               },
            })
            .collect(),
         m3u8:        row.m3u8,
      }
   }

   fn is_answer(&self) -> bool {
      !self.id.is_empty()
   }
}

impl Answer for WatchedBroadcast {
   type Row = Self;

   const KIND: Kind = Kind::Broadcast;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      // A scheduled broadcast can start at any moment. Only keep a page
      // without a playlist if the host ended it without a recording.
      !self.id.is_empty()
         && (!self.m3u8.is_empty() || (self.state.eq_ignore_ascii_case("ended") && !self.replay))
   }
}

impl Answer for (NflGame, Vec<Tweet>) {
   type Row = Self;

   const KIND: Kind = Kind::GamePage;

   fn row(&self) -> Self {
      self.clone()
   }

   fn from_row(row: Self) -> Self {
      row
   }

   fn is_answer(&self) -> bool {
      !self.0.id.is_empty()
   }
}

/// What a row's body holds: the answer, the key it was asked under, and the
/// account it is about when that is known.
#[derive(Deserialize, Serialize)]
struct Envelope<R> {
   /// Rows are found by a number made from the key. Two keys can make the
   /// same number, and this says which one the row is for.
   key:      String,
   owner:    Option<i64>,
   #[serde(default)]
   revision: u8,
   value:    R,
}

/// A kept answer.
pub enum KeptAnswer<T> {
   /// It will do as X's answer now.
   Good(T),
   /// Not fresh. Only [`PageStore::answer_instead`] can use this copy.
   Old(Stale<T>),
}

/// Most refreshes succeed. Do not expand a potentially large thread or
/// timeline while waiting, or trust the author's visibility from before
/// the refresh. `T` ties these bytes to the kind we looked up.
#[derive(Clone)]
pub struct Stale<T> {
   key:     String,
   owner:   Option<i64>,
   fetched: i64,
   body:    Vec<u8>,
   kind:    PhantomData<fn() -> T>,
}

/// An answer on its way to its day's table.
pub struct NewAnswer {
   kind:    i16,
   key:     i64,
   fetched: i64,
   body:    Vec<u8>,
}

/// Still compressed. A failed read isn't evidence that a key has no copy.
enum AnswerRow {
   Pending(Arc<NewAnswer>),
   Memory(i64, Bytes),
   Stored(Row, Instant),
   Missing,
   Failed,
}

/// An index into the existing write queue, not a second cache with its own
/// TTL. The writer and readers share the same compressed bytes. At most
/// one batch plus the bounded channel can be visible here.
pub(super) struct WriteQueue {
   sender:  mpsc::Sender<Arc<NewAnswer>>,
   pending: Mutex<HashMap<(i16, i64), Arc<NewAnswer>>>,
}

impl WriteQueue {
   pub(super) fn new(capacity: usize) -> (Self, mpsc::Receiver<Arc<NewAnswer>>) {
      let (sender, receiver) = mpsc::channel(capacity);
      let queue = Self {
         sender,
         pending: Mutex::default(),
      };
      (queue, receiver)
   }

   fn get(&self, key: (i16, i64)) -> Option<Arc<NewAnswer>> {
      self
         .pending
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .get(&key)
         .cloned()
   }

   /// `Ok(false)` if the same or a newer snapshot is already queued.
   fn enqueue(&self, row: NewAnswer) -> Result<bool, ()> {
      let key = (row.kind, row.key);
      let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
      if pending
         .get(&key)
         .is_some_and(|old| old.fetched >= row.fetched)
      {
         return Ok(false);
      }
      let row = Arc::new(row);
      self.sender.try_send(Arc::clone(&row)).map_err(drop)?;
      pending.insert(key, row);
      Ok(true)
   }

   /// A failed batch must disappear too. An older batch finishing must not
   /// erase a replacement that arrived while the insert was in progress.
   fn finished(&self, rows: &[Arc<NewAnswer>]) {
      let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
      for row in rows {
         let key = (row.kind, row.key);
         if pending
            .get(&key)
            .is_some_and(|current| Arc::ptr_eq(current, row))
         {
            pending.remove(&key);
         }
      }
   }
}

/// The number a key's rows are found by: FNV-1a over its bytes. Written out
/// here so that it is the same number in every build.
fn number(key: &str) -> i64 {
   let mut hash = 0xCBF2_9CE4_8422_2325_u64;
   for byte in key.bytes() {
      hash ^= u64::from(byte);
      hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
   }
   hash.cast_signed()
}

impl PageStore {
   /// X's answer kept under `key`, when there is one: good to serve as it
   /// is for as long as `good` says, and after that only if X fails.
   ///
   /// `owner` is the account the answer is about when the caller knows it
   /// and the answer does not say.
   pub async fn answer<T: Answer>(
      &self,
      key: &str,
      owner: Option<i64>,
      good: GoodFor,
   ) -> Option<KeptAnswer<T>> {
      let inner = self.serving().filter(|inner| inner.answers_for > 0)?;
      let kind = T::KIND.code();
      let hash = number(key);
      let row = if let Some(row) = inner.local_answer(kind, hash) {
         row
      } else {
         inner.read_answer(kind, hash).await
      };
      inner.answer_from::<T>(key, owner, good, hash, Some(&row))
   }

   /// Check for a write that finished packing while another fallback was
   /// being tried. Never goes back to Postgres.
   pub(crate) fn pending_answer<T>(
      &self,
      key: &str,
      owner: Option<i64>,
      good: GoodFor,
   ) -> Option<KeptAnswer<T>>
   where
      T: Answer,
   {
      let inner = self.serving().filter(|inner| inner.answers_for > 0)?;
      inner.answer_from::<T>(key, owner, good, number(key), None)
   }

   /// One local read for any number of (key, owner, freshness) requests of
   /// the same kind. Share bytes by hash, never decisions: even duplicates
   /// can have different owners or freshness windows. Classify in input order
   /// as consumed, so an unused fallback is neither unpacked nor counted.
   pub(crate) async fn answers_batch<T>(
      &self,
      requests: &[(impl AsRef<str> + Sync, Option<i64>, GoodFor)],
   ) -> impl Iterator<Item = Option<KeptAnswer<T>>>
   where
      T: Answer,
   {
      let inner = self.serving().filter(|inner| inner.answers_for > 0);
      let kind = T::KIND.code();
      let mut rows = HashMap::new();
      if let Some(inner) = inner {
         rows.reserve(requests.len());
         let mut needed = Vec::with_capacity(requests.len());
         for request in requests {
            let hash = number(request.0.as_ref());
            rows.entry(hash).or_insert_with(|| {
               inner.local_answer(kind, hash).unwrap_or_else(|| {
                  needed.push(hash);
                  AnswerRow::Missing
               })
            });
         }
         if let &[hash] = needed.as_slice() {
            rows.insert(hash, inner.read_answer(kind, hash).await);
         } else if !needed.is_empty() && inner.fill_answers(kind, &needed, &mut rows).await.is_err()
         {
            for hash in needed {
               rows.insert(hash, AnswerRow::Failed);
            }
         }
      }
      requests.iter().map(move |request| {
         let inner = inner?;
         let key = request.0.as_ref();
         let hash = number(key);
         inner.answer_from::<T>(key, request.1, request.2, hash, rows.get(&hash))
      })
   }

   /// Keep `value`, X's answer under `key` just now. Returns at once: it is
   /// packed beside the request.
   pub fn keep_answer<T: Answer>(&self, key: &str, owner: Option<i64>, value: &T) {
      self.queue_answer(key, owner, value, None);
   }

   /// Hand off the in-flight slot to the packer until the row is readable
   /// from the queue. The caller does not wait for compression or Postgres.
   fn queue_answer<T: Answer>(
      &self,
      key: &str,
      owner: Option<i64>,
      value: &T,
      leader: Option<FlightLeader>,
   ) {
      let slot = self.0.as_ref().and_then(|inner| {
         if inner.answers_for == 0 || !value.is_answer() {
            return None;
         }
         if inner.full.load(Ordering::Relaxed) {
            inner.tally.add(name::FULL);
            return None;
         }
         inner.room().map(|permit| (Arc::clone(inner), permit))
      });
      let Some((inner, room)) = slot else {
         if let Some(leader) = leader {
            leader.finish_value(|| value.row());
         }
         return;
      };
      let fetched = now_unix();
      let envelope = Envelope {
         key:      key.to_owned(),
         owner:    value.owner().or(owner),
         revision: T::REVISION,
         value:    value.row(),
      };
      let counters = T::KIND.counters();
      let kind = T::KIND.code();
      spawn_blocking(move || {
         if let Some(packed) = squeeze_fast(&envelope) {
            let bytes = packed.body.len() as u64;
            let row = NewAnswer {
               kind,
               key: number(&envelope.key),
               fetched,
               body: packed.body,
            };
            match inner.answers.enqueue(row) {
               Ok(true) => {
                  inner.tally.add(counters.kept);
                  inner.tally.add_n(counters.bytes, bytes);
               },
               Ok(false) => inner.tally.add(name::PENDING_DUPLICATE),
               Err(()) => inner.tally.add(name::WRITE_FAILED),
            }
         } else {
            inner.tally.add(name::WRITE_FAILED);
         }
         if let Some(leader) = leader {
            leader.finish_value(|| &envelope.value);
         }
         drop(room);
      });
   }

   /// `old`, a kept answer too old to serve by itself, served because X
   /// sent `error` in place of a newer one. `None` when the error is to be
   /// the answer: there is no copy, or the error is not a failure of X's.
   pub fn answer_instead<T: Answer>(&self, old: Option<Stale<T>>, error: &Error) -> Option<T> {
      let inner = self.serving()?;
      let old = old.filter(|_| x_did_not_answer(error))?;
      let (value, _) = inner.decode_answer::<T>(&old.key, old.owner, old.fetched, &old.body)?;
      inner.tally.add(T::KIND.counters().instead);
      Some(value)
   }

   /// Serve a fresh kept answer for `key`, or run `fetch` (coalescing
   /// concurrent misses with singleflight and honoring short-TTL negative
   /// cache entries), keep its answer on success, and fall back to an expired
   /// copy if X refuses or fails.
   pub async fn fetch_answer<T, F, Fut>(
      &self,
      key: &str,
      owner: Option<i64>,
      good: GoodFor,
      fetch: F,
   ) -> Result<T, Error>
   where
      T: Answer,
      F: FnOnce() -> Fut,
      Fut: Future<Output = Result<T, Error>>,
   {
      self.fetch_answer_if(key, owner, good, |_| true, fetch)
         .await
   }

   /// Like [`Self::fetch_answer`], but only writes the result to Postgres when
   /// `should_keep(&value)` returns `true` (used e.g. for search results so an
   /// occasional empty upstream response is never cached while non-empty pages
   /// are shared and cached).
   pub async fn fetch_answer_if<T, P, F, Fut>(
      &self,
      key: &str,
      owner: Option<i64>,
      good: GoodFor,
      should_keep: P,
      fetch: F,
   ) -> Result<T, Error>
   where
      T: Answer,
      P: FnOnce(&T) -> bool,
      F: FnOnce() -> Fut,
      Fut: Future<Output = Result<T, Error>>,
   {
      let answer = self.answer::<T>(key, owner, good).await;
      self.fetch_after_lookup(key, owner, answer, should_keep, fetch)
         .await
   }

   /// Continue a single or batched lookup for this key without reading it
   /// again. Only here can a miss start a fetch.
   pub(crate) async fn fetch_after_lookup<T, Fut>(
      &self,
      key: &str,
      owner: Option<i64>,
      answer: Option<KeptAnswer<T>>,
      should_keep: impl FnOnce(&T) -> bool,
      fetch: impl FnOnce() -> Fut,
   ) -> Result<T, Error>
   where
      T: Answer,
      Fut: Future<Output = Result<T, Error>>,
   {
      let old = match answer {
         Some(KeptAnswer::Good(value)) => return Ok(value),
         Some(KeptAnswer::Old(value)) => Some(value),
         None => None,
      };
      let Some(inner) = self.serving().filter(|inner| inner.answers_for > 0) else {
         return match fetch().await {
            Ok(value) => {
               if should_keep(&value) {
                  self.keep_answer(key, owner, &value);
               }
               Ok(value)
            },
            Err(err) => self.answer_instead(old, &err).ok_or(err),
         };
      };

      let flight_key = format!("{}|{key}", T::KIND.code());
      if let Some(neg) = inner.negative.get(&flight_key, now_unix()) {
         inner.tally.add(name::NEG_SERVED);
         return Err(neg);
      }

      let leader = match inner.flight.enter(flight_key.clone()) {
         FlightRole::Leader(leader) => Some(leader),
         FlightRole::Follower(rx) => {
            if let Some(outcome) = await_flight(rx).await {
               inner.tally.add(name::COALESCED);
               return match outcome {
                  FlightOutcome::Bytes(bytes) => {
                     if let Ok(row) = serde_json::from_slice::<T::Row>(&bytes) {
                        Ok(T::from_row(row))
                     } else {
                        fetch().await
                     }
                  },
                  FlightOutcome::Err(shared) => {
                     let err = shared.into_error();
                     self.answer_instead(old, &err).ok_or(err)
                  },
               };
            }
            // Leader was cancelled before finishing; fall through and fetch.
            None
         },
      };

      match fetch().await {
         Ok(value) => {
            inner.negative.clear(&flight_key);
            if should_keep(&value) {
               self.queue_answer(key, owner, &value, leader);
            } else if let Some(leader) = leader {
               leader.finish_value(|| value.row());
            }
            Ok(value)
         },
         Err(err) => {
            inner.negative.put(&flight_key, &err, now_unix());
            if let Some(leader) = leader {
               leader.finish_error(&err);
            }
            self.answer_instead(old, &err).ok_or(err)
         },
      }
   }

   /// Look up a cached terminal X error for `key` (profiles / account records).
   pub fn negative_get(&self, key: &str) -> Option<Error> {
      let inner = self.serving()?;
      let err = inner.negative.get(key, now_unix())?;
      inner.tally.add(name::NEG_SERVED);
      Some(err)
   }

   /// Remember a deterministic terminal X error for `key` (transient errors
   /// are ignored automatically).
   pub fn negative_put(&self, key: &str, err: &Error) {
      if let Some(inner) = self.serving() {
         inner.negative.put(key, err, now_unix());
      }
   }

   /// Clear any negative cache entry for `key` after a successful X fetch.
   pub fn negative_clear(&self, key: &str) {
      if let Some(inner) = self.serving() {
         inner.negative.clear(key);
      }
   }

   /// Coalesce concurrent upstream fetches for any `Serialize + DeserializeOwned`
   /// value (used for uncached profile first pages and account-record lookups).
   pub async fn coalesce<T, F, Fut>(&self, key: &str, fetch: F) -> Result<T, Error>
   where
      T: Serialize + DeserializeOwned,
      F: FnOnce() -> Fut,
      Fut: Future<Output = Result<T, Error>>,
   {
      let Some(inner) = self.serving() else {
         return fetch().await;
      };
      let leader = match inner.flight.enter(key.to_owned()) {
         FlightRole::Leader(leader) => Some(leader),
         FlightRole::Follower(rx) => {
            if let Some(outcome) = await_flight(rx).await {
               inner.tally.add(name::COALESCED);
               return match outcome {
                  FlightOutcome::Bytes(bytes) => {
                     if let Ok(value) = serde_json::from_slice::<T>(&bytes) {
                        Ok(value)
                     } else {
                        fetch().await
                     }
                  },
                  FlightOutcome::Err(shared) => Err(shared.into_error()),
               };
            }
            None
         },
      };
      match fetch().await {
         Ok(value) => {
            if let Some(leader) = leader {
               leader.finish_value(|| &value);
            }
            Ok(value)
         },
         Err(err) => {
            if let Some(leader) = leader {
               leader.finish_error(&err);
            }
            Err(err)
         },
      }
   }
}

impl Inner {
   fn local_answer(&self, kind: i16, hash: i64) -> Option<AnswerRow> {
      if let Some(row) = self.answers.get((kind, hash)) {
         return Some(AnswerRow::Pending(row));
      }
      let now = now_unix();
      let Hit {
         fetched,
         value: Value::Answer(body),
      } = self.hot.get(Key::Answer(kind, hash), now)?
      else {
         return None;
      };
      (now - fetched <= self.answers_for).then_some(AnswerRow::Memory(fetched, body))
   }

   async fn read_answer(&self, kind: i16, hash: i64) -> AnswerRow {
      let at = now_unix();
      let oldest = at - self.answers_for;
      let probe = Probe::Answer {
         kind,
         key: hash,
         max_age: self.answers_for,
      };
      let started = Instant::now();
      match self
         .read_one(probe, |session| &session.answer, &[
            &kind, &hash, &oldest, &at,
         ])
         .await
      {
         Ok(Some(row)) => AnswerRow::Stored(row, started),
         Ok(None) => AnswerRow::Missing,
         Err(_) => AnswerRow::Failed,
      }
   }

   async fn fill_answers(
      &self,
      kind: i16,
      hashes: &[i64],
      rows: &mut HashMap<i64, AnswerRow>,
   ) -> Result<(), ()> {
      let session = self.reader()?;
      let at = now_unix();
      let oldest = at - self.answers_for;
      let statement = &session.answer_batch;
      let started = Instant::now();
      let stored = self
         .read(
            Probe::Batch,
            session
               .client
               .query(statement, &[&kind, &hashes, &oldest, &at]),
         )
         .await
         .map_err(drop)?;
      for row in stored {
         let hash = row
            .try_get(2)
            .map_err(|_| self.tally.sorted(name::LOOKUP_FAILED, "row"))?;
         rows.insert(hash, AnswerRow::Stored(row, started));
      }
      Ok(())
   }

   fn answer_from<T>(
      &self,
      key: &str,
      owner: Option<i64>,
      good: GoodFor,
      hash: i64,
      stored: Option<&AnswerRow>,
   ) -> Option<KeptAnswer<T>>
   where
      T: Answer,
   {
      // Packing may have finished during the read, even if the query failed.
      let pending = self
         .answers
         .get((T::KIND.code(), hash))
         .map(AnswerRow::Pending);
      let row = pending.as_ref().or(stored)?;
      let counters = T::KIND.counters();
      self.tally.add(counters.asked);
      match row {
         AnswerRow::Pending(row) => {
            let hit = self.classify_answer::<T>(key, owner, good, row.fetched, &row.body);
            if matches!(hit, Some(KeptAnswer::Good(_))) {
               self.tally.add(name::PENDING_HIT);
            }
            hit
         },
         AnswerRow::Memory(fetched, body) => {
            let hit = self.classify_answer::<T>(key, owner, good, *fetched, body);
            if matches!(hit, Some(KeptAnswer::Good(_))) {
               self.tally.add(name::RAM_ANSWER);
            } else if hit.is_none() {
               self.hot.invalidate(Key::Answer(T::KIND.code(), hash));
            }
            hit
         },
         AnswerRow::Stored(row, started) => {
            let (Ok(fetched), Ok(body)) = (row.try_get(0), row.try_get::<_, &[u8]>(1)) else {
               self.tally.sorted(name::LOOKUP_FAILED, "row");
               return None;
            };
            let hit = self.classify_answer::<T>(key, owner, good, fetched, body);
            if self.hot.enabled() && matches!(hit, Some(KeptAnswer::Good(_))) {
               self.hot.put(
                  Key::Answer(T::KIND.code(), hash),
                  now_unix(),
                  fetched,
                  Value::Answer(Bytes::copy_from_slice(body)),
                  *started,
               );
            }
            hit
         },
         AnswerRow::Missing => {
            self.tally.add(counters.no_copy);
            None
         },
         AnswerRow::Failed => None,
      }
   }

   /// The writer's pending rows and Postgres rows follow identical rules.
   fn classify_answer<T: Answer>(
      &self,
      key: &str,
      owner: Option<i64>,
      good: GoodFor,
      fetched: i64,
      body: &[u8],
   ) -> Option<KeptAnswer<T>> {
      let counters = T::KIND.counters();
      let age = now_unix() - fetched;
      if !(0..=self.answers_for).contains(&age) {
         self.tally.add(counters.no_copy);
         return None;
      }
      if age <= good.seconds(fetched, self.answers_for)
         && let (value, true) = self.decode_answer::<T>(key, owner, fetched, body)?
      {
         self.tally.add(counters.served);
         return Some(KeptAnswer::Good(value));
      }
      self.tally.add(counters.too_old);
      Some(KeptAnswer::Old(Stale {
         key: key.to_owned(),
         owner,
         fetched,
         body: body.to_vec(),
         kind: PhantomData,
      }))
   }

   /// Check the envelope and its owner at the point of use, including after
   /// an unsuccessful refresh. The key hash alone never authorizes a hit.
   /// The flag says whether the stored fields are current.
   fn decode_answer<T: Answer>(
      &self,
      key: &str,
      owner: Option<i64>,
      fetched: i64,
      body: &[u8],
   ) -> Option<(T, bool)> {
      let counters = T::KIND.counters();
      let now = now_unix();
      if !(now - self.answers_for..=now).contains(&fetched) {
         return None;
      }
      let envelope = match unsqueeze::<Envelope<T::Row>>(body) {
         Ok(row) if row.key == key => row,
         other => {
            // A genuine hash collision is a miss for this caller, but a
            // perfectly usable answer for the other key. Keep that row.
            let hash = number(key);
            let corrupt = match other {
               Ok(row) => number(&row.key) != hash,
               Err(err) => err == UnpackError::Corrupt,
            };
            if corrupt {
               self
                  .repairs
                  .invalid_answer(T::KIND.code(), hash, fetched, body);
            }
            self.tally.add(name::INVALID_BODY);
            self.tally.add(counters.no_copy);
            return None;
         },
      };
      let about = envelope.owner.or(owner);
      if about.is_some_and(|account| self.closed_since(account, fetched, now)) {
         self.tally.add(counters.closed);
         return None;
      }
      let value = T::from_row(envelope.value);
      let current = envelope.revision == T::REVISION;
      if !value.is_answer() || (!current && !value.usable_previous_revision(envelope.revision)) {
         self.tally.add(counters.no_copy);
         return None;
      }
      Some((value, current))
   }

   /// Whether X has shown `account` closed since `fetched`.
   pub(super) fn closed_since(&self, account: i64, fetched: i64, now: i64) -> bool {
      self
         .heard
         .word(account)
         .is_some_and(|word| word.said == Said::Closed && word.at >= fetched && word.at <= now)
   }
}

/// Writes kept answers, a batch at a time, until the store is dropped. A
/// batch that fails is dropped: every row in it is an answer X will give
/// again.
pub async fn run_writer(store: Weak<Inner>, mut queue: mpsc::Receiver<Arc<NewAnswer>>) {
   let mut ticker = interval(FLUSH_EVERY);
   ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
   let mut batch = Vec::with_capacity(BATCH);
   let mut complained = None;
   loop {
      let closed = tokio::select! {
         _ = ticker.tick() => false,
         row = queue.recv() => match row {
            Some(row) => {
               batch.push(row);
               if batch.len() < BATCH {
                  continue;
               }
               false
            },
            None => true,
         },
      };
      if !batch.is_empty() {
         let Some(inner) = store.upgrade() else {
            return;
         };
         let rows = batch.len() as u64;
         let outcome = match inner.writer.session() {
            Some(session) => {
               let kinds: Vec<_> = batch.iter().map(|row| row.kind).collect();
               let keys: Vec<_> = batch.iter().map(|row| row.key).collect();
               let fetched: Vec<_> = batch.iter().map(|row| row.fetched).collect();
               let bodies: Vec<_> = batch.iter().map(|row| row.body.as_slice()).collect();
               inner
                  .repairs
                  .write(Cache::Answers, &session.client, INSERT, &[
                     &kinds, &keys, &fetched, &bodies,
                  ])
                  .await
                  .map_err(|error| describe(&error))
            },
            None => Err("no connection".to_owned()),
         };
         // Retire the old committed version before removing the pending
         // one, even if the connection was lost during the write.
         for row in &batch {
            inner.hot.invalidate(Key::Answer(row.kind, row.key));
         }
         inner.answers.finished(&batch);
         batch.clear();
         match outcome {
            Ok(written) => inner.tally.add_n(name::ANSWERS_WRITTEN, written),
            Err(error) => {
               inner.tally.add_n(name::WRITE_FAILED, rows);
               if due(&mut complained) {
                  tracing::warn!(rows, "page store did not write a batch of answers: {error}");
               }
            },
         }
      }
      if closed {
         return;
      }
   }
}

/// The name of the answers table for the day `unix` falls in.
fn day_name(unix: i64) -> String {
   day_table(unix)
      .name
      .replacen("first_pages_", "answers_", 1)
}

/// Whether `table` is named as [`day_name`] names one. Only such a name is
/// ever put into a `DROP TABLE`.
fn is_day_name(table: &str) -> bool {
   table
      .strip_prefix("answers_")
      .is_some_and(|date| date.len() == 8 && date.bytes().all(|digit| digit.is_ascii_digit()))
}

/// Make today's table and the next days', and drop every table older than
/// yesterday's: no answer is served past a day.
pub async fn tend(client: &Client, now: i64) -> Result<(), tokio_postgres::Error> {
   for ahead in 0..=super::DAYS_AHEAD {
      let day = day_table(now + ahead * DAY);
      client
         .batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {} PARTITION OF answers FOR VALUES FROM ({}) TO ({})",
            day_name(day.start),
            day.start,
            day.end
         ))
         .await?;
   }
   let oldest_kept = day_name(now - DAY);
   for row in client.query(DAY_TABLES, &[]).await? {
      let table: String = row.try_get(0)?;
      if is_day_name(&table) && table < oldest_kept {
         client
            .batch_execute(&format!("DROP TABLE IF EXISTS {table}"))
            .await?;
         tracing::info!(table, "page store dropped a day of answers older than a day");
      }
   }
   Ok(())
}

/// Drop the oldest `answers_*` partition strictly older than today (`now`),
/// returning its name if one was dropped. Used when the store is over `maxGb`
/// and no older `first_pages_*` partitions remain to drop.
pub async fn drop_oldest_before(
   client: &Client,
   now: i64,
) -> Result<Option<String>, tokio_postgres::Error> {
   let today = day_name(now);
   let oldest = client
      .query(DAY_TABLES, &[])
      .await?
      .first()
      .map(|row| row.try_get::<_, String>(0))
      .transpose()?
      .filter(|table| is_day_name(table) && *table < today);
   let Some(oldest) = oldest else {
      return Ok(None);
   };
   client
      .batch_execute(&format!("DROP TABLE IF EXISTS {oldest}"))
      .await?;
   Ok(Some(oldest))
}

#[cfg(test)]
mod tests {
   use time::OffsetDateTime;

   use super::*;

   #[test]
   fn only_the_newest_queued_row_is_visible_until_its_own_batch_finishes() {
      let (queue, mut receiver) = WriteQueue::new(1);
      let row = |fetched| {
         NewAnswer {
            kind: 1,
            key: 42,
            fetched,
            body: vec![7],
         }
      };
      assert_eq!(queue.enqueue(row(10)), Ok(true));
      assert_eq!(queue.enqueue(row(10)), Ok(false));
      assert_eq!(queue.enqueue(row(9)), Ok(false));
      assert_eq!(queue.enqueue(row(11)), Err(()));
      let first = receiver.try_recv().unwrap();
      assert!(Arc::ptr_eq(&first, &queue.get((1, 42)).unwrap()));
      assert!(queue.get((2, 42)).is_none());

      assert_eq!(queue.enqueue(row(11)), Ok(true));
      queue.finished(&[first]);
      assert_eq!(queue.get((1, 42)).unwrap().fetched, 11);
      let second = receiver.try_recv().unwrap();
      queue.finished(&[second]);
      assert!(queue.get((1, 42)).is_none());
      drop(receiver);
      assert_eq!(queue.enqueue(row(12)), Err(()));
      assert!(queue.get((1, 42)).is_none());
   }

   fn post(id: i64, text: &str) -> Tweet {
      Tweet {
         id,
         available: true,
         text: text.to_owned(),
         user: User {
            id: "77".to_owned(),
            username: "someone".to_owned(),
            ..User::default()
         },
         time: OffsetDateTime::from_unix_timestamp(1_796_000_000).ok(),
         ..Tweet::default()
      }
   }

   /// An id for a post written at `unix`.
   const fn id_at(unix: i64) -> i64 {
      (unix * 1000 - ID_EPOCH_MS) << 22_u32
   }

   #[test]
   fn a_post_s_id_says_when_it_was_written() {
      // https://x.com/NFLFilms/status/2130772765930119301
      // 2026-12-09T21:13:09Z
      let written = posted(2_130_772_765_930_119_301);
      assert_eq!(written, 1_796_850_789);
      assert_eq!(posted(id_at(1_796_000_000)), 1_796_000_000);
      // An id from before ids carried the time: 2010, near enough.
      assert_eq!(posted(20), ID_EPOCH_MS / 1000);
   }

   #[test]
   fn a_post_s_page_is_served_for_a_tenth_of_the_post_s_age_and_never_past_the_most_allowed() {
      let fetched = 1_796_900_000;
      let aged = |seconds: i64| GoodFor::Post(id_at(fetched - seconds));
      // An hour old when X answered: fifteen minutes, the least.
      assert_eq!(aged(3600).seconds(fetched, DAY), POST_AT_LEAST);
      // A day old: 2.4 hours.
      assert_eq!(aged(DAY).seconds(fetched, DAY), DAY / 10);
      // A month old: three days by its age, and a day is the most.
      assert_eq!(aged(30 * DAY).seconds(fetched, DAY), DAY);
      // ...or six hours, where the configuration says so.
      assert_eq!(aged(30 * DAY).seconds(fetched, 6 * 3600), 6 * 3600);
      // A fixed time is held to the most allowed as well.
      assert_eq!(GoodFor::Seconds(600).seconds(fetched, DAY), 600);
      assert_eq!(GoodFor::Seconds(7 * DAY).seconds(fetched, DAY), DAY);
   }

   #[test]
   fn a_key_s_number_is_the_same_in_every_build_and_differs_between_keys() {
      // FNV-1a's own test values.
      assert_eq!(number(""), 0xCBF2_9CE4_8422_2325_u64.cast_signed());
      assert_eq!(number("a"), 0xAF63_DC4C_8601_EC8C_u64.cast_signed());
      assert_eq!(number("foobar"), 0x8594_4171_F739_67E8_u64.cast_signed());
      assert_ne!(number("thread|1|Relevance|"), number("thread|1|Likes|"));
   }

   #[test]
   fn a_post_s_page_comes_back_from_its_row_as_it_went_in() {
      let mut page = Conversation {
         tweet:   post(9, "the post"),
         before:  Chain {
            content:  vec![post(7, "what it answers")],
            has_more: true,
            cursor:   Some("up".to_owned()),
         },
         after:   Chain {
            content: vec![post(10, "its own next")],
            ..Chain::default()
         },
         replies: PaginatedResult {
            content: vec![
               Chain {
                  content:  vec![post(11, "a reply"), post(12, "a reply to that")],
                  has_more: false,
                  cursor:   Some("more of this".to_owned()),
               },
               Chain {
                  content: vec![post(13, "another")],
                  ..Chain::default()
               },
            ],
            bottom: Some("more replies".to_owned()),
            beginning: true,
            ..PaginatedResult::default()
         },
      };
      page.tweet.stats.bookmarks = 110;
      let packed = squeeze_fast(&Envelope {
         key:      "thread|9|Relevance|".to_owned(),
         owner:    page.owner(),
         revision: Conversation::REVISION,
         value:    page.row(),
      })
      .unwrap();
      let envelope = unsqueeze::<Envelope<Thread>>(&packed.body).unwrap();
      assert_eq!(envelope.key, "thread|9|Relevance|");
      assert_eq!(envelope.owner, Some(77));
      assert_eq!(envelope.revision, Conversation::REVISION);
      let back = Conversation::from_row(envelope.value);
      assert_eq!(back.tweet.text, "the post");
      assert_eq!(back.tweet.stats.bookmarks, 110);
      assert_eq!(back.before.content[0].id, 7);
      assert!(back.before.has_more);
      assert_eq!(back.before.cursor.as_deref(), Some("up"));
      assert_eq!(back.after.content[0].id, 10);
      let replies = back
         .replies
         .content
         .iter()
         .map(|chain| chain.content.iter().map(|reply| reply.id).collect::<Vec<_>>())
         .collect::<Vec<_>>();
      assert_eq!(replies, [vec![11, 12], vec![13]]);
      assert_eq!(back.replies.content[0].cursor.as_deref(), Some("more of this"));
      assert_eq!(back.replies.bottom.as_deref(), Some("more replies"));
      assert!(back.replies.beginning);
   }

   #[test]
   fn previews_are_not_answers_but_genuine_zero_counts_are() {
      let mut page = Conversation {
         tweet: post(9, "the post"),
         ..Conversation::default()
      };
      assert!(page.tweet.is_answer());
      assert!(page.is_answer());
      page.tweet.syndicated = true;
      assert!(!page.tweet.is_answer());
      assert!(!page.is_answer());
      page.tweet.stats.replies = 344;
      page.tweet.stats.likes = 3821;
      // In-flight sharing round-trips through the row type, not the envelope.
      let bytes = serde_json::to_vec(&page.row()).unwrap();
      let shared = Conversation::from_row(serde_json::from_slice(&bytes).unwrap());
      assert!(shared.tweet.syndicated);
      assert!(!shared.is_answer());
   }

   #[test]
   fn only_proven_full_pre_upgrade_rows_can_cover_an_outage() {
      let old: Envelope<Thread> = serde_json::from_str(
         r#"{"key":"thread|9|Likes|","owner":77,"value":{
            "tweet":{"id":9,"available":true,"stats":{"replies":344,"likes":3821}},
            "before":{"content":[{"id":8}]}
         }}"#,
      )
      .unwrap();
      let mut page = Conversation::from_row(old.value);
      assert_eq!(page.tweet.stats.bookmarks, 0);
      assert_ne!(old.revision, Conversation::REVISION);
      assert!(!page.tweet.usable_previous_revision(old.revision));
      assert!(!page.usable_previous_revision(old.revision));
      page.replies.content.push(Chain {
         content: vec![post(10, "a reply")],
         ..Chain::default()
      });
      assert!(page.usable_previous_revision(old.revision));
      page.replies.content.clear();
      page.tweet.stats.views = 185_114;
      assert!(page.tweet.usable_previous_revision(old.revision));
      assert!(page.usable_previous_revision(old.revision));
   }

   #[test]
   fn a_list_of_accounts_and_a_page_of_posts_come_back_as_they_went_in() {
      let people = PaginatedResult {
         content: vec![User {
            id: "5".to_owned(),
            username: "reposter".to_owned(),
            ..User::default()
         }],
         bottom: Some("next".to_owned()),
         ..PaginatedResult::default()
      };
      let listed = PaginatedResult::<User>::from_row(people.row());
      assert_eq!(listed.content[0].username, "reposter");
      assert_eq!(listed.bottom.as_deref(), Some("next"));
      assert!(people.is_answer());
      // Nobody reposted it: that is an answer too.
      assert!(PaginatedResult::<User>::default().is_answer());

      let posts = Timeline {
         content: vec![vec![post(3, "one")], vec![post(2, "two"), post(1, "three")]],
         top: Some("newer".to_owned()),
         bottom: Some("older".to_owned()),
         ..Timeline::default()
      };
      let paged = Timeline::from_row(posts.row());
      assert_eq!(paged.content.len(), 2);
      assert_eq!(paged.content[1][1].text, "three");
      assert_eq!(paged.top.as_deref(), Some("newer"));
      assert_eq!(paged.bottom.as_deref(), Some("older"));
      assert!(posts.is_answer());
      // X came back with nothing: asked again, not kept.
      assert!(!Timeline::default().is_answer());
   }

   #[test]
   fn only_an_unrecorded_broadcast_can_be_kept_without_a_playlist() {
      let mut broadcast = WatchedBroadcast {
         id: "1Example".to_owned(),
         state: "Running".to_owned(),
         ..WatchedBroadcast::default()
      };
      assert!(!broadcast.is_answer());
      "Ended".clone_into(&mut broadcast.state);
      assert!(broadcast.is_answer());
      broadcast.replay = true;
      assert!(!broadcast.is_answer());
      "https://video.pscp.tv/replay.m3u8".clone_into(&mut broadcast.m3u8);
      assert!(broadcast.is_answer());
   }

   #[test]
   fn a_page_without_its_post_is_kept_only_as_a_later_page_of_replies() {
      let later_page = Conversation {
         replies: PaginatedResult {
            content: vec![Chain {
               content: vec![post(11, "a reply")],
               ..Chain::default()
            }],
            ..PaginatedResult::default()
         },
         ..Conversation::default()
      };
      assert!(later_page.is_answer());
      assert_eq!(later_page.owner(), None);
      assert!(!Conversation::default().is_answer());
      let gone = Conversation {
         tweet: Tweet {
            available: false,
            ..post(9, "")
         },
         ..Conversation::default()
      };
      assert!(!gone.is_answer());
   }

   #[test]
   fn only_an_answers_table_s_name_may_be_dropped() {
      // 2026-12-10T09:30:00Z
      assert_eq!(day_name(1_796_895_000), "answers_20261210");
      assert!(is_day_name("answers_20261210"));
      assert!(!is_day_name("answers"));
      assert!(!is_day_name("first_pages_20261210"));
      assert!(!is_day_name("answers_20261210; DROP TABLE first_pages"));
      assert!(day_name(1_796_895_000 - DAY) < day_name(1_796_895_000));
   }
}
