//! First pages of profiles, kept in Postgres and served from it.
//!
//! A day of this instance is a long tail: seventeen million different
//! profiles and forty million different posts, nearly all asked for once.
//! Keeping every post would not have answered them. Four in five post pages
//! are for a post nobody had asked for in the week before. But nine in ten
//! post pages are for an account whose first page was served in that week:
//! crawlers follow the links on it. Each first-page snapshot can answer
//! the profile again, a post that was on it, and that post's retweeters.
//! [`super::judge`] says when. Other responses are stored separately in
//! [`answers`].
//!
//! Healthy rows are append-only. A day's rows share a table, and when the
//! store passes its disk allowance the oldest day's table is dropped whole.
//! The exception is a damaged copy, evicted by [`crate::cache::repair`].
//!
//! The store has its own Postgres cluster, on its own volume. Nothing it
//! writes lands on the system disk, and when that cluster is away the store
//! is simply off: it is tried again, and pages come from X meanwhile.

// Beside this file, and a part of this module: it uses the connections,
// the counters and the day tables here.
#[path = "answers.rs"]
mod answers;

use std::{
   env,
   iter,
   sync::{
      Arc,
      PoisonError,
      RwLock,
      Weak,
      atomic::{
         AtomicBool,
         AtomicU64,
         AtomicUsize,
         Ordering,
      },
   },
   time::{
      Duration,
      Instant,
      SystemTime,
      UNIX_EPOCH,
   },
};

pub use answers::{
   Answer,
   FIRST_PAGE_FOR,
   GoodFor,
   KeptAnswer,
   LATER_PAGE_FOR,
   LIVE_EVENT_FOR,
   SEARCH_FIRST_FOR,
   posted,
};
use bytes::Bytes;
use time::OffsetDateTime;
use tokio::{
   sync::{
      Notify,
      OwnedSemaphorePermit,
      Semaphore,
      mpsc,
   },
   task::{
      JoinHandle,
      spawn_blocking,
   },
   time::{
      MissedTickBehavior,
      interval,
      sleep,
      timeout,
   },
};
use tokio_postgres::{
   Client,
   NoTls,
   Row,
   Statement,
   error::SqlState,
   types::{
      Json,
      ToSql,
   },
};

use super::{
   flight::{
      FlightTable,
      NegativeCache,
   },
   heard::{
      Heard,
      Said,
   },
   hot::{
      Hit,
      Hot,
      Key,
      Value,
   },
   judge::{
      self,
      Counts,
      Standing,
      Tally,
   },
   name,
   pack::{
      Page,
      UnpackError,
      squeeze_fast,
      unsqueeze,
   },
};
use crate::{
   api,
   cache::{
      ids,
      repair::{
         Cache,
         Probe,
         Repairs,
         describe,
      },
   },
   config::PageStoreConfig,
   error::Error,
   types::{
      PhotoRail,
      Timeline,
      Tweet,
      User,
   },
};

/// Where the store's database is unless `TEAPOT_STORE_DATABASE_URL` says
/// otherwise. The id directory is kept beside it; see [`ids`].
pub const DEFAULT_URL: &str = "host=/var/run/postgresql port=5433 user=teapot dbname=teapot_cache";

/// Connections that only look rows up. One connection answers its lookups
/// in turn, and a lookup is a fraction of a millisecond, or a few where the
/// row has to come from the disk.
const READERS: usize = 20;
/// How long a lookup waits for one of them to come free. All are taken for a
/// moment many times a minute. With twelve, and no wait at all, that sent
/// 8,600 lookups a minute to X, each for some 200 ms, in place of a
/// millisecond here. Readers that are stuck are not waited for: see
/// [`Stalled`].
const READER_PATIENCE: Duration = Duration::from_millis(50);
/// Pages read from X being looked at for keeping at once. One arriving
/// beyond that is not looked at: keeping must never be what a busy minute
/// waits on.
const AT_ONCE: usize = 256;
/// Rows waiting for the writer.
const QUEUE: usize = 4096;
const BATCH: usize = 256;
const FLUSH_EVERY: Duration = Duration::from_millis(500);
/// A lookup is by primary key and a request is waiting on it. One that has
/// not answered by now is given up, and X is asked as if there were no store.
const LOOKUP_PATIENCE: Duration = Duration::from_millis(250);
/// Leave time for the server's cancellation to get back to the caller.
const LOOKUP_TIMEOUT_MS: i32 = 200;
const OPEN_PATIENCE: Duration = Duration::from_secs(5);
/// The wait before opening a connection again. It doubles after a failure,
/// up to [`REOPEN_WAIT_MAX`].
const REOPEN_WAIT: Duration = Duration::from_secs(1);
const REOPEN_WAIT_MAX: Duration = Duration::from_secs(15);
const REPORT_EVERY: Duration = Duration::from_secs(60);
const UPKEEP_EVERY: Duration = Duration::from_secs(600);
/// The same complaint is logged this often at most.
const COMPLAIN_EVERY: Duration = Duration::from_secs(60);
/// A connection that fails this many times in a row is worth a line. On a
/// new database a reader fails once or twice by itself: it cannot prepare
/// its lookup until the writer has made the table.
const QUIET_FAILURES: u32 = 3;

/// One served answer in this many is also asked of X once it has been sent,
/// and the two compared. It is what the store costs in calls to know how
/// often it is wrong.
pub const AUDIT_ONE_IN: u64 = 50;

const DAY: i64 = 86_400;
/// Day tables made ahead of the day they are for.
const DAYS_AHEAD: i64 = 2;
/// A stored page that is still X's page is written again once it is this
/// old, so that an account still being asked for outlives its day's table.
const REFRESH_AFTER: i64 = 3 * DAY;
/// An account's page is not written twice within this, whatever changed.
const REWRITE_FLOOR: i64 = 60;
const HOUR: i64 = 3600;
const GIB: i64 = 1 << 30;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS first_pages (
   user_id bigint  NOT NULL,
   fetched bigint  NOT NULL,
   pinned  bigint  NOT NULL,
   posts   integer NOT NULL,
   media   integer NOT NULL,
   body    bytea   NOT NULL,
   PRIMARY KEY (user_id, fetched)
) PARTITION BY RANGE (fetched);
DO $$ BEGIN
   -- The body is compressed before it arrives. Postgres would spend time
   -- finding that out on every row.
   IF NOT EXISTS (
      SELECT FROM pg_attribute
      WHERE attrelid = 'first_pages'::regclass AND attname = 'body' AND attstorage = 'e'
   ) THEN
      ALTER TABLE first_pages ALTER COLUMN body SET STORAGE EXTERNAL;
   END IF;
END $$;
-- Every other answer from X, kept for a day. `key` is a number made from
-- what was asked; the body says what that was.
CREATE TABLE IF NOT EXISTS answers (
   kind    smallint NOT NULL,
   key     bigint   NOT NULL,
   fetched bigint   NOT NULL,
   body    bytea    NOT NULL,
   PRIMARY KEY (kind, key, fetched)
) PARTITION BY RANGE (fetched);
DO $$ BEGIN
   IF NOT EXISTS (
      SELECT FROM pg_attribute
      WHERE attrelid = 'answers'::regclass AND attname = 'body' AND attstorage = 'e'
   ) THEN
      ALTER TABLE answers ALTER COLUMN body SET STORAGE EXTERNAL;
   END IF;
END $$;
CREATE TABLE IF NOT EXISTS store_minutes (
   minute  bigint NOT NULL,
   started bigint NOT NULL,
   counts  jsonb  NOT NULL,
   PRIMARY KEY (minute, started)
);
CREATE OR REPLACE VIEW store_totals AS
   SELECT counted.key AS counter, sum(counted.value::bigint) AS total
   FROM store_minutes, jsonb_each_text(store_minutes.counts) AS counted
   GROUP BY counted.key
   ORDER BY counted.key;
-- What the store counted while it only compared its pages with X's.
DROP VIEW IF EXISTS trial_totals;
DROP TABLE IF EXISTS trial_minutes;
";

/// The newest row as of the read. Bounding the partition key lets Postgres
/// prune the empty days we create ahead of time, even with a generic plan.
const LOOKUP: &str = "\
SELECT fetched, pinned, posts, media, body FROM first_pages
WHERE user_id = $1 AND fetched <= $2 ORDER BY fetched DESC LIMIT 1";

/// A second page for an account within the same second is dropped: the two
/// are the same page.
const INSERT: &str = "\
INSERT INTO first_pages (user_id, fetched, pinned, posts, media, body)
SELECT * FROM unnest($1::bigint[], $2::bigint[], $3::bigint[], $4::integer[], $5::integer[], \
                      $6::bytea[])
ON CONFLICT DO NOTHING";

const DAY_TABLES: &str = "\
SELECT child.relname FROM pg_inherits JOIN pg_class AS child ON child.oid = pg_inherits.inhrelid \
                          WHERE pg_inherits.inhparent = 'first_pages'::regclass ORDER BY \
                          child.relname";

/// The page store, or nothing when it is switched off.
#[derive(Clone)]
pub struct PageStore(Option<Arc<Inner>>);

struct Inner {
   readers:     Vec<Arc<Link>>,
   writer:      Arc<Link>,
   repairs:     Repairs,
   /// Which reader the next lookup goes to.
   turn:        AtomicUsize,
   /// Told each time a reader comes free.
   freed:       Arc<Notify>,
   stalled:     Stalled,
   rows:        mpsc::Sender<NewRow>,
   tally:       Tally,
   room:        Arc<Semaphore>,
   max_bytes:   i64,
   /// Set while the allowance is spent and there is no older day to drop.
   full:        AtomicBool,
   /// Whether stored pages are served, or only kept.
   serve:       bool,
   /// The longest a silent account's page is served without asking X
   /// anything, in seconds. Zero leaves only the ordinary freshness window.
   quiet:       i64,
   /// What X last said about each account it has lately answered about.
   heard:       Heard,
   /// Compressed snapshots, small account records and short-lived hints.
   hot:         Hot,
   /// The longest any answer other than a first page is served for, in
   /// seconds. Nothing: such answers are neither kept nor served.
   answers_for: i64,
   /// Such answers on their way to their day's table.
   answers:     answers::WriteQueue,
   /// Served answers so far, for choosing the ones put to X afterwards.
   served:      AtomicU64,
   /// Whether 1-in-50 background accuracy audits against X are enabled.
   audit:       bool,
   /// In-flight singleflight coalescing table for uncached X fetches.
   flight:      FlightTable,
   /// Short-TTL negative cache for deterministic terminal X errors.
   negative:    NegativeCache,
}

/// One connection, and the lookups prepared on it: a first page by its
/// account, and any other answer by its key. A statement belongs to the
/// connection that prepared it, so a reopened connection replaces them all.
struct Session {
   client:       Client,
   backend:      i32,
   busy:         AtomicBool,
   lookup:       Statement,
   answer:       Statement,
   answer_batch: Statement,
}

/// Why there is no reader when every open one is on another lookup.
const BUSY: &str = "busy";

/// Readers still stuck after both the server and caller deadlines. A single
/// answer and a batch walk the same indexes, but a profile does not.
#[derive(Default)]
struct Stalled {
   pages:   Arc<AtomicUsize>,
   answers: Arc<AtomicUsize>,
}

/// One outstanding lookup per connection. Dropping a tokio-postgres query
/// future does *not* remove it from the driver's unbounded request queue.
struct Reader<'a> {
   session:  Arc<Session>,
   cache:    Cache,
   stalled:  &'a Arc<AtomicUsize>,
   freed:    &'a Arc<Notify>,
   finished: bool,
}

impl Session {
   fn release(&self, freed: &Notify) {
      self.busy.store(false, Ordering::Release);
      freed.notify_one();
   }
}

impl Drop for Reader<'_> {
   fn drop(&mut self) {
      if self.finished {
         self.session.release(self.freed);
         return;
      }

      // Also covers an enclosing request being cancelled before our timeout.
      // One protocol Sync, ordered after the abandoned query, tells us when
      // this backend really is free. Never retry the lookup on another one.
      let session = Arc::clone(&self.session);
      let stalled = Arc::clone(self.stalled);
      let freed = Arc::clone(self.freed);
      let cache = self.cache;
      tokio::spawn(async move {
         let ready = session.client.check_connection();
         tokio::pin!(ready);
         if timeout(LOOKUP_PATIENCE, &mut ready).await.is_err() {
            // A damaged B-tree walk can ignore even statement_timeout. Stop
            // sending this class of read to the rest of the pool until the
            // backend responds or disconnects. A timeout is not proof of damage.
            stalled.fetch_add(1, Ordering::AcqRel);
            tracing::error!(
               ?cache,
               pid = session.backend,
               "cache reader unresponsive; bypassing these lookups, check pg_stat_activity"
            );
            let _ = ready.await;
            if stalled.fetch_sub(1, Ordering::AcqRel) == 1 {
               tracing::info!(?cache, "resuming cache lookups");
            }
         }
         session.release(&freed);
      });
   }
}

/// A connection that is opened again whenever Postgres closes it. Empty
/// while it is closed.
#[derive(Default)]
struct Link(RwLock<Option<Arc<Session>>>);

impl Link {
   fn session(&self) -> Option<Arc<Session>> {
      self
         .0
         .read()
         .unwrap_or_else(PoisonError::into_inner)
         .clone()
   }

   fn set(&self, session: Option<Session>) {
      *self.0.write().unwrap_or_else(PoisonError::into_inner) = session.map(Arc::new);
   }
}

/// A page on its way to its day's table.
struct NewRow {
   user_id: i64,
   fetched: i64,
   counts:  Counts,
   body:    Vec<u8>,
}

#[derive(Debug)]
enum ReadFailure {
   Unavailable,
   Damaged,
}

/// The newest stored page for an account, as its row holds it.
struct Stored {
   fetched: i64,
   counts:  Counts,
   /// `None` when the body is in a format this build does not read.
   page:    Option<Page>,
}

impl Stored {
   /// From a row of [`LOOKUP`].
   fn read(row: &Row, user_id: i64, repairs: &Repairs) -> Result<Self, tokio_postgres::Error> {
      let fetched = row.try_get(0)?;
      let body = row.try_get(4)?;
      let page = Self::unpack(body, user_id);
      if matches!(page, Err(UnpackError::Corrupt)) {
         repairs.invalid_page(user_id, fetched, body);
      }
      Ok(Self {
         fetched,
         counts: Counts {
            pinned: row.try_get(1)?,
            posts:  row.try_get(2)?,
            media:  row.try_get(3)?,
         },
         page: page.ok(),
      })
   }

   fn unpack(body: &[u8], owner: i64) -> Result<Page, UnpackError> {
      let page = Page::unpack(body)?;
      if page.user.id.parse::<i64>() != Ok(owner) {
         return Err(UnpackError::Corrupt);
      }
      Ok(page)
   }
}

/// An account's stored first page, before X's account record has said what
/// it is worth.
pub struct Kept {
   /// The account the page was looked up for.
   owner:   i64,
   /// Whether the page was stored under the handle it was asked for by. An
   /// account that has taken a new handle since has not.
   named:   bool,
   page:    Box<Page>,
   counts:  Counts,
   /// When the page was read from X, in Unix seconds.
   fetched: i64,
}

impl Kept {
   /// The cursor for the page after this one, when the stored page has one.
   pub fn bottom_cursor(&self) -> Option<&str> {
      self.page.bottom.as_deref()
   }
}

/// What the store makes of a profile's first page once X's account record
/// is in hand.
pub enum FirstPage {
   /// The stored page is X's page. Nothing but the account record was
   /// asked of X.
   Stored(Box<StoredPage>),
   /// X has a newer page than the store, or the stored one is too old to
   /// serve. The account record is in hand, so only the posts are asked
   /// for, and not the photo rail either when `rail` is the stored one,
   /// kept because X's media count has not moved.
   ///
   /// `last` is the stored page, for [`PageStore::instead`] when X does not
   /// send the posts. A closed account has none: what it showed before it
   /// closed is not shown again.
   Stale {
      user: Box<User>,
      rail: Option<PhotoRail>,
      last: Option<Box<Page>>,
   },
   /// The store has nothing to go by. X is asked as if there were no store.
   Unknown,
}

/// A profile's first page as the store serves it.
pub struct StoredPage {
   /// X's account record as it is now, or as it was stored when X refused
   /// to send it.
   pub user:  User,
   pub page:  Page,
   /// When `page` was read from X, in Unix seconds.
   pub read:  i64,
   /// Set when served unasked for an account silent for a week or more.
   pub quiet: bool,
   /// Set on the answers that are to be put to X afterwards.
   pub audit: Option<Audit>,
}

/// An answer served from the store.
pub struct Served<T> {
   pub value: T,
   /// Set on the answers that are to be put to X afterwards.
   pub audit: Option<Audit>,
}

/// A served answer chosen to be put to X, and how its outcome is counted:
/// by the age of the copy it came from, and for a post by the age of the
/// post. For a profile served without asking, `post` is how long its
/// account had been silent.
#[derive(Clone, Copy, Debug)]
pub struct Audit {
   copy:    &'static str,
   post:    &'static str,
   unasked: bool,
}

impl Audit {
   /// Whether the answer was a profile served without asking X anything.
   /// What is put to X then is the question that was skipped: the account
   /// record, for [`PageStore::audited_unasked`].
   pub const fn unasked(self) -> bool {
      self.unasked
   }
}

/// The counters a post's page, or its retweeters, is counted under when the
/// store has the answer and will not give it.
struct Withheld {
   closed:  &'static str,
   unheard: &'static str,
}

const POST_WITHHELD: Withheld = Withheld {
   closed:  name::POST_CLOSED,
   unheard: name::POST_UNHEARD,
};
const REPOSTERS_WITHHELD: Withheld = Withheld {
   closed:  name::REPOSTERS_CLOSED,
   unheard: name::REPOSTERS_UNHEARD,
};

/// The counters one kind of request is counted under.
struct Wanted {
   asked:      &'static str,
   no_account: &'static str,
   no_copy:    &'static str,
}

const RECORD: Wanted = Wanted {
   asked:      name::RECORD_ASKED,
   no_account: name::RECORD_NO_ACCOUNT,
   no_copy:    name::RECORD_NO_COPY,
};
const PROFILE: Wanted = Wanted {
   asked:      name::PROFILE_ASKED,
   no_account: name::PROFILE_NO_ACCOUNT,
   no_copy:    name::PROFILE_NO_COPY,
};
const POST: Wanted = Wanted {
   asked:      name::POST_ASKED,
   no_account: name::POST_NO_ACCOUNT,
   no_copy:    name::POST_NO_COPY,
};
const REPOSTERS: Wanted = Wanted {
   asked:      name::REPOSTERS_ASKED,
   no_account: name::REPOSTERS_NO_ACCOUNT,
   no_copy:    name::REPOSTERS_NO_COPY,
};

impl PageStore {
   /// Start the store when `[pageStore]` enables it. Does not wait for
   /// Postgres: until its connections are open, X is asked as before.
   pub fn open(config: &PageStoreConfig) -> Self {
      if !config.enabled {
         return Self(None);
      }
      let url = database_url();
      let max_bytes = i64::try_from(config.max_gb)
         .unwrap_or(i64::MAX)
         .saturating_mul(GIB);
      // No page is served past `PROFILE_SERVED_FOR`, asked about or not.
      let quiet = i64::try_from(config.quiet_hours)
         .unwrap_or(i64::MAX)
         .saturating_mul(HOUR)
         .min(judge::PROFILE_SERVED_FOR);
      // Yesterday's partition can contain rows nearly two days old. The
      // lookup enforces this rolling limit independently of table upkeep.
      let answers_for = i64::try_from(config.answer_hours)
         .unwrap_or(i64::MAX)
         .saturating_mul(HOUR)
         .min(DAY);
      if config.serve {
         tracing::info!(
            max_gb = config.max_gb,
            memory_mib = config.memory_mb,
            quiet_hours = quiet / HOUR,
            answer_hours = answers_for / HOUR,
            "page store on: profiles, single posts and empty retweeter lists are answered from \
             stored first pages, and every other page from X's own answer while that is recent"
         );
      } else {
         tracing::info!(
            max_gb = config.max_gb,
            "page store on, keeping only: pageStore.serve is off, so every page comes from X"
         );
      }
      Self::start(
         &url,
         max_bytes,
         config.serve,
         quiet,
         answers_for,
         config.audit,
         config.memory_mb,
      )
   }

   /// A store on the database at `url` that may grow to `max_bytes`, serves
   /// a silent account's page for up to `quiet` seconds unasked, and any
   /// other answer of X's for up to `answers_for` seconds.
   fn start(
      url: &str,
      max_bytes: i64,
      serve: bool,
      quiet: i64,
      answers_for: i64,
      audit: bool,
      memory_mb: u32,
   ) -> Self {
      let writer = Arc::new(Link::default());
      tokio::spawn(keep_open(url.to_owned(), Arc::downgrade(&writer), true));
      let readers = iter::repeat_with(|| {
         let reader = Arc::new(Link::default());
         tokio::spawn(keep_open(url.to_owned(), Arc::downgrade(&reader), false));
         reader
      })
      .take(READERS)
      .collect();
      let (rows, queue) = mpsc::channel(QUEUE);
      let (kept_answers, answers_queue) = answers::WriteQueue::new(QUEUE);
      let (repairs, worker) = Repairs::queue(url.to_owned());
      tokio::spawn(worker);
      let inner = Arc::new(Inner {
         readers,
         writer,
         repairs,
         turn: AtomicUsize::new(0),
         freed: Arc::default(),
         stalled: Stalled::default(),
         rows,
         tally: Tally::default(),
         room: Arc::new(Semaphore::new(AT_ONCE)),
         max_bytes,
         full: AtomicBool::new(false),
         serve,
         quiet,
         heard: Heard::default(),
         hot: Hot::new(if serve { memory_mb } else { 0 }),
         answers_for,
         answers: kept_answers,
         served: AtomicU64::new(0),
         audit,
         flight: FlightTable::default(),
         negative: NegativeCache::default(),
      });
      tokio::spawn(run_writer(Arc::downgrade(&inner), queue));
      tokio::spawn(answers::run_writer(
         Arc::downgrade(&inner),
         answers_queue,
      ));
      tokio::spawn(run_upkeep(Arc::downgrade(&inner)));
      Self(Some(inner))
   }

   /// The store, when it serves.
   fn serving(&self) -> Option<&Inner> {
      self.0.as_deref().filter(|inner| inner.serve)
   }

   /// The first page stored for `handle`, for a request that wants that
   /// account's first page of posts. `None` when there is none to go by:
   /// X is asked as if there were no store.
   ///
   /// What it is worth is not known until X's account record has been read;
   /// see [`judge`](Self::judge).
   pub async fn profile(&self, handle: &str) -> Option<Kept> {
      self.serving()?.held(handle, &PROFILE).await
   }

   /// `kept` as the answer, without asking X anything, while X is not likely
   /// to have another page yet. Otherwise `kept` is handed back to be
   /// [`judge`](Self::judge)d.
   ///
   /// X vouched for the page when it sent it, and again each time its
   /// account record has matched the page since. The freshness window is
   /// shared across hostnames. A quiet account's page is served for longer;
   /// see [`judge::unasked_for`].
   pub fn unasked(&self, kept: Kept) -> Result<FirstPage, Kept> {
      let Some(inner) = self.serving() else {
         return Err(kept);
      };
      let now = now_unix();
      let Some(settled) = inner.settled(&kept, now) else {
         return Err(kept);
      };
      let (quiet, audit) = match settled {
         Settled::Fresh => {
            inner.tally.add(name::PROFILE_SERVED_FRESH);
            (false, None)
         },
         Settled::Quiet { silent } => {
            let bucket = judge::copy_age(now - kept.fetched);
            inner.tally.sorted(name::PROFILE_SERVED_QUIET, bucket);
            inner.tally.also(name::PROFILE_SERVED_QUIET, silent);
            (true, inner.audit_unasked(bucket, silent))
         },
      };
      Ok(FirstPage::Stored(Box::new(StoredPage {
         user: kept.page.user.clone(),
         page: *kept.page,
         read: kept.fetched,
         quiet,
         audit,
      })))
   }

   /// The account record for `handle`, for a request that wants the record
   /// and not the first page of posts: the header over another tab, a feed
   /// of one, the record itself. `None` when X has to be asked for it.
   ///
   /// Prefer a verified header by itself. Otherwise fall back to a stored
   /// profile when it could itself be served unasked.
   pub async fn account(&self, handle: &str) -> Option<User> {
      let inner = self.serving()?;
      let owner = inner.resolve(handle, &RECORD).await?;
      if let Some(user) = inner.header(owner, handle, now_unix()) {
         inner.tally.add(name::RAM_HEADER);
         inner.tally.add(name::RECORD_SERVED);
         return Some(user);
      }
      let kept = inner.held_for(handle, owner, &RECORD).await?;
      let now = now_unix();
      inner.settled(&kept, now)?;
      if let Some(checked) = inner.last_held(&kept, now) {
         inner.save_header(&kept.page.user, checked, now);
      }
      inner.tally.add(name::RECORD_SERVED);
      Some(kept.page.user)
   }

   /// Only a live account lookup can establish a new freshness window. A
   /// partial author embedded in a post is not an account lookup.
   pub fn remember_header(&self, user: &User) {
      let Some(inner) = self.serving() else { return };
      let now = now_unix();
      if user.suspended || user.protected {
         if let Ok(owner) = user.id.parse() {
            inner.close(owner, now);
         }
         return;
      }
      inner.save_header(user, now, now);
   }

   pub fn header_error(&self, handle: &str, error: &Error) {
      if no_such_account(error)
         && let Some(inner) = self.serving()
         && let Some(id) = ids::get(handle).and_then(|raw| raw.parse().ok())
      {
         inner.close(id, now_unix());
      }
   }

   /// HTML and RSS can start a request with only a directory hint. Never
   /// infer visibility or current handle ownership from that hint.
   pub fn empty_reposts(&self, owner: i64, handle: &str) -> bool {
      let Some(inner) = self.serving().filter(|store| store.answers_for > 0) else {
         return false;
      };
      let now = now_unix();
      let Some(hit) = inner.hot.get(Key::EmptyReposts(owner), now) else {
         return false;
      };
      if !matches!(hit.value, Value::EmptyReposts)
         || inner.heard.word(owner).is_some_and(|word| {
            word.at >= hit.fetched && word.at <= now && word.said != Said::Holds
         })
         || inner.header(owner, handle, now).is_none()
      {
         return false;
      }
      inner.tally.add(name::RAM_EMPTY_REPOSTS);
      true
   }

   /// A separate short-lived marker, never a persisted empty timeline. Use
   /// the start of the fetch so a later invalidation wins over a slow reply.
   pub fn note_reposts(&self, owner: i64, handle: &str, confirmed_empty: bool, started: Instant) {
      let Some(inner) = self.serving().filter(|store| store.answers_for > 0) else {
         return;
      };
      let key = Key::EmptyReposts(owner);
      let now = now_unix();
      if confirmed_empty
         && !inner
            .heard
            .word(owner)
            .is_some_and(|w| w.said == Said::Closed)
         && inner.header(owner, handle, now).is_some()
      {
         inner.hot.put(key, now, now, Value::EmptyReposts, started);
      } else {
         inner.hot.invalidate(key);
      }
   }

   /// Whether `kept` is still X's page, by the account record X has just
   /// sent. What the record said is remembered: see [`Heard`].
   pub fn judge(&self, kept: Kept, user: User) -> FirstPage {
      let Some(inner) = self.serving() else {
         return FirstPage::Unknown;
      };
      let now = now_unix();
      let age = now - kept.fetched;
      let bucket = judge::copy_age(age);
      let standing = Standing::of(&kept.page.user, kept.counts, age, &user);
      if said(standing) == Said::Closed {
         inner.close(kept.owner, now);
      } else {
         inner.heard.say(kept.owner, said(standing), now);
      }
      let user = Box::new(user);
      match standing {
         Standing::Moved => {
            inner.tally.add(name::PROFILE_MOVED);
            FirstPage::Unknown
         },
         Standing::Closed => {
            inner.tally.add(name::PROFILE_CLOSED);
            FirstPage::Stale {
               user,
               rail: None,
               last: None,
            }
         },
         Standing::Current => {
            inner.tally.sorted(name::PROFILE_SERVED, bucket);
            FirstPage::Stored(Box::new(StoredPage {
               user:  *user,
               page:  *kept.page,
               read:  kept.fetched,
               quiet: false,
               audit: inner.audit(bucket, ""),
            }))
         },
         Standing::TooOld => {
            inner.tally.sorted(name::PROFILE_TOO_OLD, bucket);
            FirstPage::Stale {
               user,
               rail: kept.page.rail.clone(),
               last: kept.named.then_some(kept.page),
            }
         },
         Standing::Changed { rail_stands } => {
            inner.tally.sorted(name::PROFILE_CHANGED, bucket);
            let rail = kept.page.rail.clone().filter(|_| rail_stands);
            if rail.is_some() {
               inner.tally.add(name::PROFILE_CHANGED_RAIL_KEPT);
            }
            FirstPage::Stale {
               user,
               rail,
               last: kept.named.then_some(kept.page),
            }
         },
      }
   }

   /// `kept`, served as it is because X sent `error` and no account record:
   /// it refused for want of quota, or it failed, or the way to it did. An
   /// account's last known page is a better answer than X's failure.
   ///
   /// `None` when the error is to be the answer. That is when X says the
   /// account is not there to show, after which nothing stored for it is
   /// served from here on; when the refusal is this server's own, of a
   /// caller that has spent its allowance; and when X has shown the account
   /// closed since the page was read.
   pub fn without_record(&self, kept: Kept, error: &Error) -> Option<FirstPage> {
      let inner = self.0.as_deref()?;
      let now = now_unix();
      if no_such_account(error) {
         inner.close(kept.owner, now);
         return None;
      }
      if !inner.serve || !kept.named || !x_did_not_answer(error) {
         return None;
      }
      if matches!(inner.word_since(&kept, now), Some((Said::Closed, _))) {
         return None;
      }
      inner.tally.add(if error.is_upstream_limit() {
         name::PROFILE_SERVED_X_REFUSED
      } else {
         name::PROFILE_SERVED_X_FAILED
      });
      Some(FirstPage::Stored(Box::new(StoredPage {
         user:  kept.page.user.clone(),
         page:  *kept.page,
         read:  kept.fetched,
         quiet: false,
         audit: None,
      })))
   }

   /// The stored page, to be served in place of the newer one X's account
   /// record promised and X then failed to send with `error`. It is a post
   /// or two behind, under a header that is up to date, and that is a better
   /// answer than X's failure.
   ///
   /// `None` when the error is to be the answer: there is no stored page to
   /// serve, or the error is not a failure of X's.
   pub fn instead(&self, last: Option<Box<Page>>, error: &Error) -> Option<Page> {
      let inner = self.serving()?;
      let page = last.filter(|_| x_did_not_answer(error))?;
      inner.tally.add(name::PROFILE_SERVED_OLD);
      Some(*page)
   }

   /// The post `post_id` of `handle`, when its own page would show that post
   /// and nothing else. X is not asked at all.
   ///
   /// `handle` is the one in the address, which is all a request has to find
   /// the author by before X is asked.
   pub async fn post_alone(&self, handle: &str, post_id: &str) -> Option<Served<Tweet>> {
      let inner = self.serving()?;
      let post_id = post_id.parse::<i64>().ok()?;
      let kept = inner.held(handle, &POST).await?;
      let now = now_unix();
      let age = now - kept.fetched;
      let bucket = judge::copy_age(age);
      let Some(post) = judge::find(&kept.page, post_id) else {
         inner.tally.sorted(name::POST_ABSENT, bucket);
         return None;
      };
      // Under another handle the post's own links are to a page that is no
      // longer its page.
      if !kept.named || !judge::stands_alone(post) || judge::needs_its_own_call(post) {
         inner.tally.sorted(name::POST_NEEDS_X, bucket);
         return None;
      }
      if !judge::still_counts(age, judge::age_when_read(kept.fetched, post)) {
         inner.tally.sorted(name::POST_TOO_OLD, bucket);
         return None;
      }
      if let Some(why) = inner.withheld(&kept, now, &POST_WITHHELD) {
         inner.tally.sorted(why, bucket);
         return None;
      }
      let post_bucket = judge::post_age(kept.fetched, post);
      inner.tally.sorted(name::POST_SERVED, bucket);
      inner.tally.also(name::POST_SERVED, post_bucket);
      // On its own page a post is not marked as its author's pinned post.
      let post = Tweet {
         pinned: false,
         ..post.clone()
      };
      Some(Served {
         value: post,
         audit: inner.audit(bucket, post_bucket),
      })
   }

   /// `Some` when the post `post_id` of `handle` was stored with no reposts,
   /// recently enough that its list of reposters is still empty. X is not
   /// asked at all.
   pub async fn no_reposters(&self, handle: &str, post_id: &str) -> Option<Served<()>> {
      let inner = self.serving()?;
      let post_id = post_id.parse::<i64>().ok()?;
      let kept = inner.held(handle, &REPOSTERS).await?;
      let now = now_unix();
      let age = now - kept.fetched;
      let bucket = judge::copy_age(age);
      let Some(post) = judge::find(&kept.page, post_id) else {
         inner.tally.sorted(name::REPOSTERS_ABSENT, bucket);
         return None;
      };
      if !kept.named || !judge::has_no_reposts(post) {
         inner.tally.sorted(name::REPOSTERS_NEEDS_X, bucket);
         return None;
      }
      if !judge::still_counts(age, judge::age_when_read(kept.fetched, post)) {
         inner.tally.sorted(name::REPOSTERS_TOO_OLD, bucket);
         return None;
      }
      if let Some(why) = inner.withheld(&kept, now, &REPOSTERS_WITHHELD) {
         inner.tally.sorted(why, bucket);
         return None;
      }
      inner.tally.sorted(name::REPOSTERS_SERVED, bucket);
      Some(Served {
         value: (),
         audit: inner.audit(bucket, judge::post_age(kept.fetched, post)),
      })
   }

   /// What X sent when a served profile was put to it: `live`, or `None` if
   /// X did not answer. A stand-in timeline's page is no answer either: it
   /// is not the page the served one is a copy of.
   ///
   /// X's page is handed on to be kept, with the served page's rail, so a
   /// page found out of date is replaced by the audit that found it.
   pub fn audited_profile(
      &self,
      audit: Audit,
      served: &Page,
      user: &User,
      live: Option<&Timeline>,
   ) {
      let Some(inner) = self.0.as_deref() else {
         return;
      };
      let Some(live) = live.filter(|timeline| api::from_user_tweets(timeline)) else {
         inner.tally.add(name::AUDIT_UNANSWERED);
         return;
      };
      let same = judge::same_posts(served, &Page::new(user, live, None)).newest;
      inner.tally.sorted(
         if same {
            name::AUDIT_PROFILE_SAME
         } else {
            name::AUDIT_PROFILE_DIFFERS
         },
         audit.copy,
      );
      self.keep_first_page(user, live, served.rail.as_ref());
   }

   /// What X sent when a profile served without asking was put to it: the
   /// account record that was not asked for, or the reason there was none.
   ///
   /// What it said is remembered like any other answer, so a page found out
   /// of date is asked about, and read again, by the next request for it.
   ///
   /// `true` when the record is of an open account and a number on it has
   /// moved. That does not say the page was wrong: the posts are to be read
   /// and handed to [`audited_unasked_posts`](Self::audited_unasked_posts).
   pub fn audited_unasked(
      &self,
      audit: Audit,
      served: &Page,
      record: &Result<User, Error>,
   ) -> bool {
      let Some(inner) = self.0.as_deref() else {
         return false;
      };
      let Ok(owner) = served.user.id.parse::<i64>() else {
         return false;
      };
      let stored = Counts::of(&served.user);
      let said = match *record {
         Ok(ref user) => said(Standing::of(&served.user, stored, 0, user)),
         Err(ref gone) if no_such_account(gone) => Said::Closed,
         Err(_) => {
            inner.tally.add(name::AUDIT_UNANSWERED);
            return false;
         },
      };
      inner.heard.say(owner, said, now_unix());
      let verdict = if said == Said::Holds {
         name::AUDIT_QUIET_RIGHT
      } else {
         // A few an hour, and each is what the rule for serving unasked has
         // to be judged by.
         tracing::info!(
            handle = %served.user.username,
            ?stored,
            now = ?record.as_ref().ok().map(Counts::of),
            closed = said == Said::Closed,
            copy = audit.copy,
            silent = audit.post,
            "page store served a profile without asking, and X's account record no longer \
             matches it"
         );
         name::AUDIT_QUIET_WRONG
      };
      inner.tally.sorted(verdict, audit.copy);
      inner.tally.also(verdict, audit.post);
      said == Said::Changed
   }

   /// X's first page of posts for a profile that was served without asking
   /// and whose account record had moved: whether the posts served were
   /// still X's posts. `None` if X did not answer, which leaves it unknown.
   ///
   /// X's page is handed on to be kept, so the stored one is replaced at
   /// once.
   pub fn audited_unasked_posts(
      &self,
      audit: Audit,
      served: &Page,
      user: &User,
      live: Option<&Timeline>,
   ) {
      let Some(inner) = self.0.as_deref() else {
         return;
      };
      let Some(live) = live.filter(|timeline| api::from_user_tweets(timeline)) else {
         return;
      };
      let verdict = if judge::same_posts(served, &Page::new(user, live, None)).all {
         name::AUDIT_QUIET_POSTS_SAME
      } else {
         name::AUDIT_QUIET_POSTS_DIFFER
      };
      inner.tally.sorted(verdict, audit.copy);
      inner.tally.also(verdict, audit.post);
      self.keep_first_page(user, live, served.rail.as_ref());
   }

   /// What X sent when a post served alone was put to it: whether X's page
   /// was the post alone too, or `None` if X did not answer.
   pub fn audited_post(&self, audit: Audit, alone: Option<bool>) {
      let Some(inner) = self.0.as_deref() else {
         return;
      };
      let Some(alone) = alone else {
         inner.tally.add(name::AUDIT_UNANSWERED);
         return;
      };
      let verdict = if alone {
         name::AUDIT_POST_RIGHT
      } else {
         name::AUDIT_POST_WRONG
      };
      inner.tally.sorted(verdict, audit.copy);
      inner.tally.also(verdict, audit.post);
   }

   /// What X sent when an empty list of reposters was put to it: whether
   /// X's list was empty too, or `None` if X did not answer.
   pub fn audited_reposters(&self, audit: Audit, empty: Option<bool>) {
      let Some(inner) = self.0.as_deref() else {
         return;
      };
      let Some(empty) = empty else {
         inner.tally.add(name::AUDIT_UNANSWERED);
         return;
      };
      let verdict = if empty {
         name::AUDIT_REPOSTERS_RIGHT
      } else {
         name::AUDIT_REPOSTERS_WRONG
      };
      inner.tally.sorted(verdict, audit.copy);
      inner.tally.also(verdict, audit.post);
   }

   /// A first page of posts X has just answered, for the profile page or for
   /// a feed, to be kept. `rail` is the photo rail when the page was read
   /// with one.
   ///
   /// Returns at once. The page is copied and looked at beside the request.
   pub fn keep_first_page(&self, user: &User, timeline: &Timeline, rail: Option<&PhotoRail>) {
      let Some(inner) = self.0.as_ref() else {
         return;
      };
      let Ok(user_id) = user.id.parse::<i64>() else {
         return;
      };
      inner.tally.add(name::LIVE);
      // Asked first: a protected or suspended account, and one that has
      // never posted, have no timeline at all, of either kind.
      if user.protected || user.suspended || !timeline.has_posts() {
         inner.tally.add(name::LIVE_NO_POSTS);
         // Whatever is stored for it, X no longer shows.
         inner.close(user_id, now_unix());
         return;
      }
      if !api::from_user_tweets(timeline) {
         inner.tally.add(name::LIVE_STAND_IN);
         return;
      }
      let Some(room) = inner.room() else {
         return;
      };
      let page = Page::new(user, timeline, rail);
      let inner = Arc::clone(inner);
      tokio::spawn(async move {
         inner.keep_if_new(user_id, page, now_unix()).await;
         drop(room);
      });
   }

   /// The photo rail stored on `handle`'s first page, when there is one and
   /// the handle has not moved or closed. Used by profile sub-tabs so they
   /// avoid a redundant `UserMedia` call.
   pub async fn photo_rail(&self, handle: &str) -> Option<PhotoRail> {
      let inner = self.serving()?;
      let user_id = account(handle).await?;
      let stored = inner.lookup(user_id, now_unix()).await.ok()??;
      let page = stored.page?;
      if !page.user.username.eq_ignore_ascii_case(handle) {
         return None;
      }
      let now = now_unix();
      if matches!(
         inner.heard.word(user_id),
         Some(word) if word.said == Said::Closed && word.at >= stored.fetched && word.at <= now
      ) {
         return None;
      }
      page.rail.filter(|rail| !rail.is_empty())
   }

   /// The photo rail a served page was stored without, now that it has been
   /// read: `page`, read from X at `read`, is kept again with it, so the
   /// next reader of this profile is not sent to X for the rail as well.
   pub fn keep_with_rail(&self, read: i64, page: &Page) {
      let Some(inner) = self.0.as_ref() else {
         return;
      };
      let Ok(user_id) = page.user.id.parse::<i64>() else {
         return;
      };
      let Some(room) = inner.room() else {
         return;
      };
      let counts = Counts::of(&page.user);
      let page = page.clone();
      let inner = Arc::clone(inner);
      tokio::spawn(async move {
         // One second on from the row it replaces, so that it is the newer of
         // the two and still says when the posts were read.
         inner.keep_async(user_id, counts, page, read + 1).await;
         drop(room);
      });
   }
}

/// The store's database.
pub fn database_url() -> String {
   env::var("TEAPOT_STORE_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned())
}

/// The account a handle names, from the id directory. Nothing is asked of X
/// for it: a request answered from the store asks X nothing either.
async fn account(handle: &str) -> Option<i64> {
   ids::find(handle).await?.parse().ok()
}

/// What X's account record said of a stored page, as it is remembered.
const fn said(standing: Standing) -> Said {
   // Too old to serve is X's page all the same.
   if matches!(standing, Standing::Current | Standing::TooOld) {
      Said::Holds
   } else if matches!(standing, Standing::Moved | Standing::Closed) {
      Said::Closed
   } else {
      Said::Changed
   }
}

/// Whether X's refusal says the account itself is not there to show, as
/// against X not answering.
const fn no_such_account(error: &Error) -> bool {
   matches!(
      *error,
      Error::UserNotFound(_) | Error::UserSuspended(_) | Error::ProtectedUser(_)
   )
}

/// Whether `error` leaves the question unanswered: X refused for want of
/// quota, or X or the way to it failed. The others are answers. X said the
/// account or the page is not there, or this server turned the caller away
/// itself, and a stored page is not to be served round that.
fn x_did_not_answer(error: &Error) -> bool {
   // X's own failures come with a status in the five hundreds. With any
   // other status X may be saying something about the account.
   if let Error::TwitterApi(ref said) = *error {
      return said.starts_with("Status 5");
   }
   matches!(
      *error,
      Error::RateLimited
         | Error::IpThrottled
         | Error::TransientUpstream
         | Error::SearchTimelineFailed
         | Error::Http(_)
         | Error::SessionRejected(_)
         | Error::AccountRefused
         | Error::NoSessions
         | Error::NoTransactionId
         | Error::NotAttested
         | Error::Json(_)
         | Error::Io(_)
         | Error::Internal(_)
   )
}

/// Why a stored page may be served without asking X anything.
enum Settled {
   /// X vouched for it within the ordinary freshness window.
   Fresh,
   /// Its account had been silent long enough, and for `silent`, sorted as
   /// [`judge::silence`] sorts it.
   Quiet { silent: &'static str },
}

impl Inner {
   fn close(&self, owner: i64, now: i64) {
      self.heard.say(owner, Said::Closed, now);
      self.hot.invalidate(Key::Header(owner));
      self.hot.invalidate(Key::EmptyReposts(owner));
      self.hot.invalidate(Key::Page(owner));
   }

   fn save_header(&self, user: &User, checked: i64, now: i64) {
      if !self.hot.enabled()
         || user.protected
         || user.suspended
         || user.username.is_empty()
         || !(0..judge::FRESH_FOR).contains(&(now - checked))
      {
         return;
      }
      let Ok(owner) = user.id.parse::<i64>() else {
         return;
      };
      if owner <= 0 || self.closed_since(owner, checked, now) {
         return;
      }
      let started = Instant::now();
      if let Some(packed) = squeeze_fast(user) {
         self.hot.put(
            Key::Header(owner),
            now,
            checked,
            Value::Header(Bytes::from(packed.body)),
            started,
         );
      }
   }

   fn header(&self, owner: i64, handle: &str, now: i64) -> Option<User> {
      let key = Key::Header(owner);
      let Hit {
         fetched,
         value: Value::Header(body),
      } = self.hot.get(key, now)?
      else {
         return None;
      };
      if self.heard.word(owner).is_some_and(|word| {
         word.at <= now && (word.at > fetched || (word.at == fetched && word.said == Said::Closed))
      }) {
         return None;
      }
      let Ok(user) = unsqueeze::<User>(&body) else {
         self.hot.invalidate(key);
         self.tally.add(name::INVALID_BODY);
         return None;
      };
      (user.id.parse::<i64>() == Ok(owner)
         && user.username.eq_ignore_ascii_case(handle)
         && !user.protected
         && !user.suspended)
         .then_some(user)
   }

   /// Leave to look at one more page read from X, or `None`, counted, when
   /// enough are being looked at already.
   fn room(&self) -> Option<OwnedSemaphorePermit> {
      let room = Arc::clone(&self.room).try_acquire_owned().ok();
      if room.is_none() {
         self.tally.add(name::SHED);
      }
      room
   }

   /// Whether the answer being served is one of those put to X afterwards:
   /// one in [`AUDIT_ONE_IN`], only when `pageStore.audit` is enabled.
   fn chosen(&self) -> bool {
      self.audit
         && self
            .served
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(AUDIT_ONE_IN)
   }

   fn audit(&self, copy: &'static str, post: &'static str) -> Option<Audit> {
      self.chosen().then_some(Audit {
         copy,
         post,
         unasked: false,
      })
   }

   /// The audit of a profile served without asking X anything, counted by
   /// how long its account had been `silent` as well.
   fn audit_unasked(&self, copy: &'static str, silent: &'static str) -> Option<Audit> {
      self.chosen().then_some(Audit {
         copy,
         post: silent,
         unasked: true,
      })
   }

   /// Whether `kept` may be served without asking X anything, and why.
   fn settled(&self, kept: &Kept, now: i64) -> Option<Settled> {
      // A page stored under another handle links every post to that handle.
      let known = self.last_held(kept, now).filter(|_| kept.named)?;
      let since = now - known;
      let newest = judge::newest(&kept.page);
      if now - kept.fetched > judge::PROFILE_SERVED_FOR
         || since > judge::unasked_for(newest, known, self.quiet)
      {
         return None;
      }
      Some(if since <= judge::FRESH_FOR {
         Settled::Fresh
      } else {
         Settled::Quiet {
            silent: judge::silence(judge::silent_for(newest, known)),
         }
      })
   }

   /// What X last said about `kept`'s account since the page was read, if
   /// it has said anything.
   ///
   /// A word from the very second the page was read in is about the page
   /// before it, which was read again because of that word. Unless the word
   /// is that the account has closed: X sent posts and a closed account in
   /// one second, and the one to go by is the one that withholds.
   ///
   /// A word dated after `now` is no answer X gave.
   fn word_since(&self, kept: &Kept, now: i64) -> Option<(Said, i64)> {
      self
         .heard
         .word(kept.owner)
         .filter(|word| {
            let since =
               word.at > kept.fetched || (word.at == kept.fetched && word.said == Said::Closed);
            since && word.at <= now
         })
         .map(|word| (word.said, word.at))
   }

   /// When `kept` was last known to be X's page: when it was read, or when
   /// X's account record last matched it. `None` when X has said since that
   /// it is not.
   fn last_held(&self, kept: &Kept, now: i64) -> Option<i64> {
      match self.word_since(kept, now) {
         Some((said, at)) => (said == Said::Holds).then_some(at),
         None => Some(kept.fetched),
      }
   }

   /// The counter a post on `kept` is counted under when its answer is not
   /// to be given: X has shown the account closed since the page was read,
   /// or has shown nothing of it for [`judge::POSTS_UNASKED_FOR`].
   fn withheld(&self, kept: &Kept, now: i64, counters: &Withheld) -> Option<&'static str> {
      let shown_open = match self.word_since(kept, now) {
         Some((Said::Closed, _)) => return Some(counters.closed),
         Some((Said::Holds | Said::Changed, at)) => at,
         None => kept.fetched,
      };
      (now - shown_open > judge::POSTS_UNASKED_FOR).then_some(counters.unheard)
   }

   /// How long a word from X is worth holding: no page is served unasked,
   /// and no post served, on a word older than this.
   fn remembered_for(&self) -> i64 {
      self.quiet.max(judge::POSTS_UNASKED_FOR)
   }

   /// The readable page stored for `handle`, counted under `wanted`.
   async fn held(&self, handle: &str, wanted: &Wanted) -> Option<Kept> {
      let user_id = self.resolve(handle, wanted).await?;
      self.held_for(handle, user_id, wanted).await
   }

   async fn resolve(&self, handle: &str, wanted: &Wanted) -> Option<i64> {
      self.tally.add(wanted.asked);
      let Some(user_id) = account(handle).await else {
         self.tally.add(wanted.no_account);
         return None;
      };
      Some(user_id)
   }

   async fn held_for(&self, handle: &str, user_id: i64, wanted: &Wanted) -> Option<Kept> {
      let stored = self.lookup(user_id, now_unix()).await.ok()?;
      let kept = stored.and_then(|stored| {
         let page = Box::new(stored.page?);
         Some(Kept {
            owner: user_id,
            named: page.user.username.eq_ignore_ascii_case(handle),
            page,
            counts: stored.counts,
            fetched: stored.fetched,
         })
      });
      if kept.is_none() {
         self.tally.add(wanted.no_copy);
      }
      kept
   }

   /// Keep `live`, a page X has just sent, unless the stored one is the same
   /// page and recent.
   async fn keep_if_new(&self, user_id: i64, mut live: Page, now: i64) {
      let counts = Counts::of(&live.user);
      // The request just read this key. Use its comparison evidence only
      // when a write is unambiguous; retain the full comparison if it could
      // preserve a rail, avoid a duplicate or hit the rewrite floor.
      if let Some(previous) = self.hot.get(Key::Page(user_id), now) {
         let action = match previous.value {
            Value::NoPage => Some(name::NEW),
            Value::Page {
               counts: old,
               has_rail,
               ..
            } if now - previous.fetched >= REWRITE_FLOOR
               && !old.agree(counts)
               && (!has_rail || live.rail.is_some() || !old.media_agrees(counts)) =>
            {
               Some(name::REPLACED)
            },
            _ => None,
         };
         if let Some(action) = action {
            self.tally.add(name::WRITE_HINT);
            self.tally.add(action);
            self.keep_async(user_id, counts, live, now).await;
            return;
         }
      }
      let stored = match self.lookup(user_id, now).await {
         Ok(stored) => stored,
         // Don't let one unreadable snapshot in a large old day prevent
         // this account from ever getting a fresh copy in today's table.
         Err(ReadFailure::Damaged) => {
            self.tally.add(name::REPLACED);
            self.keep_async(user_id, counts, live, now).await;
            return;
         },
         Err(ReadFailure::Unavailable) => return,
      };
      let Some(stored) = stored else {
         self.tally.add(name::NEW);
         self.keep_async(user_id, counts, live, now).await;
         return;
      };
      let age = now - stored.fetched;
      let Some(copy) = stored.page else {
         self.tally.add(name::REPLACED);
         self.keep_async(user_id, counts, live, now).await;
         return;
      };
      // A page read without its rail, for a feed, does not cost the stored
      // page the rail it was read with while the media count stands.
      if live.rail.is_none() && stored.counts.media_agrees(counts) {
         live.rail.clone_from(&copy.rail);
      }
      let gained_rail = live.rail.is_some() && copy.rail.is_none();
      // A page stored under the handle the account had before is not the
      // page any more: every post on it links to that handle.
      let still_the_page = stored.counts.agree(counts)
         && copy.user.username == live.user.username
         && judge::same_posts(&copy, &live).all
         && !gained_rail;
      if age < REWRITE_FLOOR || (still_the_page && age < REFRESH_AFTER) {
         if still_the_page {
            // X has just sent the stored page again.
            self.heard.say(user_id, Said::Holds, now);
         }
         self.tally.add(name::KEPT);
         return;
      }
      self.tally.add(if still_the_page {
         name::REFRESHED
      } else {
         name::REPLACED
      });
      self.keep_async(user_id, counts, live, now).await;
   }

   /// A reader for one lookup, as soon as there is one.
   async fn reader(&self, cache: Cache) -> Result<Reader<'_>, ReadFailure> {
      let free = async {
         loop {
            // Listening before looking, so that a reader that comes free in
            // between is not missed.
            let freed = self.freed.notified();
            match self.free_reader(cache) {
               Err(BUSY) => freed.await,
               found => return found,
            }
         }
      };
      timeout(READER_PATIENCE, free)
         .await
         .unwrap_or(Err(BUSY))
         .map_err(|reason| {
            self.tally.sorted(name::LOOKUP_FAILED, reason);
            ReadFailure::Unavailable
         })
   }

   /// Skip disconnected and occupied readers. Never pipeline more requests
   /// behind one whose server-side progress is unknown.
   fn free_reader(&self, cache: Cache) -> Result<Reader<'_>, &'static str> {
      let stalled = match cache {
         Cache::Pages => &self.stalled.pages,
         Cache::Answers => &self.stalled.answers,
         Cache::Ids => unreachable!("the ID directory uses its own connection"),
      };
      if stalled.load(Ordering::Acquire) != 0 {
         return Err("stalled");
      }
      let turn = self.turn.fetch_add(1, Ordering::Relaxed) % self.readers.len();
      let mut reason = "offline";
      for session in self.readers[turn..]
         .iter()
         .chain(&self.readers[..turn])
         .filter_map(|link| link.session())
         .filter(|session| !session.client.is_closed())
      {
         if !session.busy.swap(true, Ordering::Acquire) {
            return Ok(Reader {
               session,
               cache,
               stalled,
               freed: &self.freed,
               finished: false,
            });
         }
         reason = BUSY;
      }
      Err(reason)
   }

   /// One timeout budget per lookup, even for a whole batch of keys.
   async fn read<T>(
      &self,
      probe: Probe,
      query: impl AsyncFnOnce(&Session) -> Result<T, tokio_postgres::Error>,
   ) -> Result<T, ReadFailure> {
      let mut reader = self.reader(probe.cache()).await?;
      let result = timeout(LOOKUP_PATIENCE, query(&reader.session)).await;
      reader.finished = result.is_ok();
      drop(reader);
      match result {
         Ok(Ok(value)) => Ok(value),
         Ok(Err(err)) if err.code() != Some(&SqlState::QUERY_CANCELED) => {
            tracing::debug!(cache = ?probe.cache(), "cache lookup failed: {}", describe(&err));
            self.tally.sorted(name::LOOKUP_FAILED, "query");
            if self.repairs.read_error(probe, &err) {
               Err(ReadFailure::Damaged)
            } else {
               Err(ReadFailure::Unavailable)
            }
         },
         Ok(Err(_)) | Err(_) => {
            self.tally.sorted(name::LOOKUP_FAILED, "timeout");
            Err(ReadFailure::Unavailable)
         },
      }
   }

   async fn read_one(
      &self,
      probe: Probe,
      statement: fn(&Session) -> &Statement,
      params: &[&(dyn ToSql + Sync)],
   ) -> Result<Option<Row>, ReadFailure> {
      self
         .read(probe, async |session| {
            session.client.query_opt(statement(session), params).await
         })
         .await
   }

   /// The newest stored page for `user_id` at `now`.
   async fn lookup(&self, user_id: i64, now: i64) -> Result<Option<Stored>, ReadFailure> {
      let key = Key::Page(user_id);
      if let Some(Hit {
         fetched,
         value: Value::Page { counts, body, .. },
      }) = self.hot.get(key, now)
      {
         if let Ok(page) = Stored::unpack(&body, user_id) {
            self.tally.add(name::RAM_PAGE);
            return Ok(Some(Stored {
               fetched,
               counts,
               page: Some(page),
            }));
         }
         self.hot.invalidate(key);
         self.tally.add(name::INVALID_BODY);
      }
      let started = Instant::now();
      let Some(row) = self
         .read_one(Probe::Page(user_id), |session| &session.lookup, &[
            &user_id, &now,
         ])
         .await?
      else {
         self.hot.put(key, now, now, Value::NoPage, started);
         return Ok(None);
      };
      let invalid = |_| {
         self.tally.sorted(name::LOOKUP_FAILED, "row");
         ReadFailure::Unavailable
      };
      let stored = Stored::read(&row, user_id, &self.repairs).map_err(invalid)?;
      if let Some(page) = &stored.page {
         if self.hot.enabled() {
            let body: &[u8] = row.try_get(4).map_err(invalid)?;
            let value = Value::Page {
               counts:   stored.counts,
               has_rail: page.rail.is_some(),
               body:     Bytes::copy_from_slice(body),
            };
            self.hot.put(key, now, stored.fetched, value, started);
         }
      } else {
         self.tally.add(name::INVALID_BODY);
      }
      Ok(Some(stored))
   }

   /// Pack `page` off the async runtime threads and hand it to the writer.
   async fn keep_async(&self, user_id: i64, counts: Counts, page: Page, fetched: i64) {
      if self.full.load(Ordering::Relaxed) {
         self.tally.add(name::FULL);
         return;
      }
      let Some(packed) = spawn_blocking(move || page.pack()).await.ok().flatten() else {
         self.tally.add(name::WRITE_FAILED);
         return;
      };
      self.enqueue(user_id, counts, packed, fetched);
   }

   /// Pack `page` and hand it to the writer, as read from X at `fetched`.
   #[cfg(test)]
   fn keep(&self, user_id: i64, counts: Counts, page: &Page, fetched: i64) {
      if self.full.load(Ordering::Relaxed) {
         self.tally.add(name::FULL);
         return;
      }
      let Some(packed) = page.pack() else {
         return;
      };
      self.enqueue(user_id, counts, packed, fetched);
   }

   fn enqueue(&self, user_id: i64, counts: Counts, packed: super::pack::Packed, fetched: i64) {
      self.tally.add(name::PACKED);
      self.tally.add_n(name::BYTES, packed.body.len() as u64);
      self.tally.add_n(name::BYTES_JSON, packed.json as u64);
      let row = NewRow {
         user_id,
         fetched,
         counts,
         body: packed.body,
      };
      if self.rows.try_send(row).is_err() {
         self.tally.add(name::WRITE_FAILED);
      }
   }

   /// Insert a batch. A batch that fails is dropped: every row in it is a
   /// page X will send again.
   async fn write(&self, batch: &mut Batch, complained: &mut Option<Instant>) {
      let rows = batch.user_ids.len() as u64;
      let outcome = match self.writer.session() {
         Some(session) => {
            self
               .repairs
               .write(Cache::Pages, &session.client, INSERT, &[
                  &batch.user_ids,
                  &batch.fetched,
                  &batch.pinned,
                  &batch.posts,
                  &batch.media,
                  &batch.bodies,
               ])
               .await
               .map_err(|error| describe(&error))
         },
         None => Err("no connection".to_owned()),
      };
      // Also fence ambiguous outcomes: a lost acknowledgement might still
      // have committed. The next read must select the newest actual row.
      for &owner in &batch.user_ids {
         self.hot.invalidate(Key::Page(owner));
      }
      match outcome {
         Ok(written) => self.tally.add_n(name::WRITTEN, written),
         Err(error) => {
            self.tally.add_n(name::WRITE_FAILED, rows);
            if due(complained) {
               tracing::warn!(rows, "page store did not write a batch: {error}");
            }
         },
      }
      *batch = Batch::default();
   }

   /// Write the last minute's counts to `store_minutes` and to the log.
   async fn report(&self, started: i64, now: i64) {
      let counts = self.tally.take();
      if counts.is_empty() {
         return;
      }
      tracing::info!(
         memory_bytes = self.hot.used(),
         page_hits = counts.get(name::RAM_PAGE).copied().unwrap_or_default(),
         answer_hits = counts.get(name::RAM_ANSWER).copied().unwrap_or_default(),
         header_hits = counts.get(name::RAM_HEADER).copied().unwrap_or_default(),
         repost_empty_hits = counts
            .get(name::RAM_EMPTY_REPOSTS)
            .copied()
            .unwrap_or_default(),
         writer_reads_saved = counts.get(name::WRITE_HINT).copied().unwrap_or_default(),
         "page store: {}",
         judge::summary(&counts)
      );
      let Some(session) = self.writer.session() else {
         return;
      };
      let minute = now.div_euclid(60) * 60;
      if let Err(error) = session
         .client
         .execute(
            "INSERT INTO store_minutes (minute, started, counts) VALUES ($1, $2, $3) ON CONFLICT \
             DO NOTHING",
            &[&minute, &started, &Json(&counts)],
         )
         .await
      {
         tracing::warn!(
            "page store did not record a minute of its counts: {}",
            describe(&error)
         );
      }
   }

   /// Make the coming days' tables, and drop the oldest day while the store
   /// is over its allowance. `false` when Postgres could not be asked.
   async fn upkeep(&self, now: i64) -> bool {
      let Some(session) = self.writer.session() else {
         return false;
      };
      match self.tend(&session.client, now).await {
         Ok(()) => true,
         Err(error) => {
            tracing::warn!("page store upkeep did not finish: {}", describe(&error));
            false
         },
      }
   }

   async fn tend(&self, client: &Client, now: i64) -> Result<(), tokio_postgres::Error> {
      make_day_tables(client, now).await?;
      answers::tend(client, now).await?;
      let today = day_table(now).name;
      loop {
         let size: i64 = client
            .query_one("SELECT pg_database_size(current_database())", &[])
            .await?
            .try_get(0)?;
         if size <= self.max_bytes {
            self.full.store(false, Ordering::Relaxed);
            return Ok(());
         }
         let oldest = client
            .query(DAY_TABLES, &[])
            .await?
            .first()
            .map(|row| row.try_get::<_, String>(0))
            .transpose()?
            .filter(|table| is_day_table(table) && *table < today);
         let Some(oldest) = oldest else {
            if let Some(dropped) = answers::drop_oldest_before(client, now).await? {
               tracing::info!(
                  table = dropped,
                  size_gb = size / GIB,
                  allowed_gb = self.max_bytes / GIB,
                  "page store was over its allowance and dropped an older answers day"
               );
               continue;
            }
            // Today's tables alone are over the allowance. Nothing more is
            // written until the allowance is raised or the day turns.
            if !self.full.swap(true, Ordering::Relaxed) {
               tracing::error!(
                  size_gb = size / GIB,
                  allowed_gb = self.max_bytes / GIB,
                  "page store is over its allowance with no older day to drop; it has stopped \
                   writing. Raise pageStore.maxGb"
               );
            }
            return Ok(());
         };
         client
            .batch_execute(&format!("DROP TABLE IF EXISTS {oldest}"))
            .await?;
         tracing::info!(
            table = oldest,
            size_gb = size / GIB,
            allowed_gb = self.max_bytes / GIB,
            "page store was over its allowance and dropped its oldest day"
         );
      }
   }
}

/// A day's table and the seconds it covers.
struct DayTable {
   name:  String,
   start: i64,
   end:   i64,
}

/// The table for the day, in UTC, that `unix` falls in.
fn day_table(unix: i64) -> DayTable {
   let start = unix.div_euclid(DAY) * DAY;
   let date = OffsetDateTime::from_unix_timestamp(start)
      .unwrap_or(OffsetDateTime::UNIX_EPOCH)
      .date();
   DayTable {
      name: format!(
         "first_pages_{:04}{:02}{:02}",
         date.year(),
         u8::from(date.month()),
         date.day()
      ),
      start,
      end: start + DAY,
   }
}

/// Whether `table` is named as [`day_table`] names one. Only such a name is
/// ever put into a `DROP TABLE`.
fn is_day_table(table: &str) -> bool {
   table
      .strip_prefix("first_pages_")
      .is_some_and(|date| date.len() == 8 && date.bytes().all(|digit| digit.is_ascii_digit()))
}

/// Today's table and the next [`DAYS_AHEAD`] days', so a row never arrives
/// for a day that has none.
async fn make_day_tables(client: &Client, now: i64) -> Result<(), tokio_postgres::Error> {
   for ahead in 0..=DAYS_AHEAD {
      let day = day_table(now + ahead * DAY);
      client
         .batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {} PARTITION OF first_pages FOR VALUES FROM ({}) TO ({})",
            day.name, day.start, day.end
         ))
         .await?;
   }
   Ok(())
}

/// Rows for one insert, a column each.
#[derive(Default)]
struct Batch {
   user_ids: Vec<i64>,
   fetched:  Vec<i64>,
   pinned:   Vec<i64>,
   posts:    Vec<i32>,
   media:    Vec<i32>,
   bodies:   Vec<Vec<u8>>,
}

impl Batch {
   fn push(&mut self, row: NewRow) {
      self.user_ids.push(row.user_id);
      self.fetched.push(row.fetched);
      self.pinned.push(row.counts.pinned);
      self.posts.push(row.counts.posts);
      self.media.push(row.counts.media);
      self.bodies.push(row.body);
   }
}

/// Whether to log a complaint now, at most once in [`COMPLAIN_EVERY`].
fn due(complained: &mut Option<Instant>) -> bool {
   if complained.is_some_and(|at| at.elapsed() < COMPLAIN_EVERY) {
      return false;
   }
   *complained = Some(Instant::now());
   true
}

fn now_unix() -> i64 {
   SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .map_or(0, |elapsed| {
         i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
      })
}

/// Open `link`'s connection, and open it again each time Postgres closes it.
/// Ends once the store is dropped.
///
/// The writer's connection makes the tables before it is used. A reader's
/// cannot prepare its lookup until they exist, and tries again until they do.
async fn keep_open(url: String, link: Weak<Link>, writer: bool) {
   let mut wait = REOPEN_WAIT;
   let mut complained = None;
   let mut failures = 0_u32;
   while link.strong_count() > 0 {
      match open(&url, writer).await {
         Ok((session, driver)) => {
            if !put(&link, Some(session)) {
               return;
            }
            wait = REOPEN_WAIT;
            failures = 0;
            // Ends when Postgres closes the connection, or when the store is
            // dropped and its session with it.
            let _ = driver.await;
            if !put(&link, None) {
               return;
            }
            if due(&mut complained) {
               tracing::warn!("page store connection closed; opening another");
            }
         },
         Err(error) => {
            failures += 1;
            if failures >= QUIET_FAILURES && due(&mut complained) {
               tracing::warn!("page store connection not opened: {error}");
            }
         },
      }
      sleep(wait).await;
      wait = (wait * 2).min(REOPEN_WAIT_MAX);
   }
}

/// Set what `link` holds. `false` once the store is dropped and there is no
/// link left to hold it.
fn put(link: &Weak<Link>, session: Option<Session>) -> bool {
   link.upgrade().map(|store| store.set(session)).is_some()
}

async fn open(url: &str, writer: bool) -> Result<(Session, JoinHandle<()>), String> {
   let (client, connection) = timeout(OPEN_PATIENCE, tokio_postgres::connect(url, NoTls))
      .await
      .map_err(|_| "no answer".to_owned())?
      .map_err(|error| describe(&error))?;
   // A connection answers nothing until it is driven.
   let driver = tokio::spawn(async move {
      let _ = connection.await;
   });
   let prepared = async {
      // Bound the work in PostgreSQL itself on every reconnect. Keep any
      // stricter operator limit. The writer needs time for DDL, but should
      // not wait indefinitely for a stuck reader's table lock.
      let (setting, millis) = if writer {
         ("lock_timeout", 500)
      } else {
         ("statement_timeout", LOOKUP_TIMEOUT_MS)
      };
      let backend = client
         .query_one(
            "SELECT pg_backend_pid(), set_config(name, least(nullif(setting::int, 0), \
             $2::int)::text, false) FROM pg_catalog.pg_settings WHERE name = $1",
            &[&setting, &millis],
         )
         .await?
         .try_get(0)?;
      if writer {
         client.batch_execute(SCHEMA).await?;
         make_day_tables(&client, now_unix()).await?;
         answers::tend(&client, now_unix()).await?;
      }
      let lookup = client.prepare(LOOKUP).await?;
      let answer = client.prepare(answers::LOOKUP).await?;
      let answer_batch = client.prepare(answers::LOOKUP_BATCH).await?;
      Ok::<_, tokio_postgres::Error>(Session {
         client,
         backend,
         busy: AtomicBool::new(false),
         lookup,
         answer,
         answer_batch,
      })
   }
   .await;
   match prepared {
      Ok(session) => Ok((session, driver)),
      Err(error) => {
         driver.abort();
         Err(describe(&error))
      },
   }
}

async fn run_writer(store: Weak<Inner>, mut queue: mpsc::Receiver<NewRow>) {
   let mut ticker = interval(FLUSH_EVERY);
   ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
   let mut batch = Batch::default();
   let mut complained = None;
   loop {
      let closed = tokio::select! {
         _ = ticker.tick() => false,
         row = queue.recv() => match row {
            Some(row) => {
               batch.push(row);
               if batch.user_ids.len() < BATCH {
                  continue;
               }
               false
            },
            None => true,
         },
      };
      if !batch.user_ids.is_empty() {
         let Some(inner) = store.upgrade() else {
            return;
         };
         inner.write(&mut batch, &mut complained).await;
      }
      if closed {
         return;
      }
   }
}

async fn run_upkeep(store: Weak<Inner>) {
   let started = now_unix();
   let mut ticker = interval(REPORT_EVERY);
   ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
   let mut tended: Option<Instant> = None;
   let mut forgot = Instant::now();
   loop {
      ticker.tick().await;
      let Some(inner) = store.upgrade() else {
         return;
      };
      let now = now_unix();
      inner.report(started, now).await;
      if tended.is_none_or(|at| at.elapsed() >= UPKEEP_EVERY) && inner.upkeep(now).await {
         tended = Some(Instant::now());
      }
      if forgot.elapsed() >= UPKEEP_EVERY {
         forgot = Instant::now();
         // Millions of words, a lock at a time: not on a thread that is
         // answering requests.
         let left = spawn_blocking(move || {
            let words = inner.heard.forget(now - inner.remembered_for(), now);
            let neg = inner.negative.prune(now);
            (words, neg)
         })
         .await;
         let (words, neg) = left.unwrap_or((0, 0));
         tracing::debug!(
            words,
            neg,
            "page store forgot what X said long ago"
         );
      }
   }
}

#[cfg(test)]
mod tests {
   use std::collections::BTreeMap;

   use futures_util::future::join_all;
   use tokio::sync::Mutex;

   use super::*;
   use crate::{
      cache::repair::damaged_body,
      types::{
         AccountContext,
         GalleryPhoto,
         TweetStats,
      },
   };

   #[test]
   fn a_day_table_is_named_for_its_utc_day_and_covers_exactly_that_day() {
      // 2026-12-10T09:30:00Z
      let day = day_table(1_796_895_000);
      assert_eq!(day.name, "first_pages_20261210");
      assert_eq!(day.start, 1_796_860_800);
      assert_eq!(day.end - day.start, DAY);
      assert_eq!(day_table(day.start).name, day.name);
      assert_eq!(day_table(day.end - 1).name, day.name);
      assert_eq!(day_table(day.end).name, "first_pages_20261211");
   }

   #[test]
   fn day_tables_sort_by_date_which_is_how_the_oldest_is_found() {
      let earlier = day_table(1_796_895_000 - 40 * DAY).name;
      let later = day_table(1_796_895_000).name;
      assert!(earlier < later, "{earlier} {later}");
   }

   #[test]
   fn only_a_day_tables_name_may_be_dropped() {
      assert!(is_day_table("first_pages_20261210"));
      assert!(!is_day_table("first_pages"));
      assert!(!is_day_table("first_pages_2026121"));
      assert!(!is_day_table(
         "first_pages_20261210; DROP TABLE store_minutes"
      ));
      assert!(!is_day_table("store_minutes"));
   }

   #[tokio::test]
   async fn a_store_that_is_switched_off_keeps_nothing_and_serves_nothing() {
      let store = PageStore::open(&PageStoreConfig::default());
      assert!(store.0.is_none());
      store.keep_first_page(&User::default(), &Timeline::default(), None);
      assert!(store.profile("someone").await.is_none());
      assert!(store.post_alone("someone", "1").await.is_none());
      assert!(store.no_reposters("someone", "1").await.is_none());
      let requests = [("tweet|1", None, GoodFor::Post(1)); 2];
      let answers = store
         .answers_batch::<Tweet>(&requests)
         .await
         .collect::<Vec<_>>();
      assert!(matches!(answers.as_slice(), [None, None]));
   }

   /// The tests below empty one database and close its connections. They
   /// take turns.
   static TURN: Mutex<()> = Mutex::const_new(());

   /// The address of a Postgres database that may be emptied, or `None`
   /// when the test is not being run against one.
   fn scratch() -> Option<String> {
      let url = env::var("TEAPOT_STORE_TEST_DATABASE_URL").ok()?;
      assert!(
         url.contains("test"),
         "refusing to run against a database not named for testing"
      );
      Some(url)
   }

   async fn emptied(url: &str) -> Client {
      let (client, connection) = tokio_postgres::connect(url, NoTls).await.unwrap();
      tokio::spawn(connection);
      client
         .batch_execute(
            "DROP VIEW IF EXISTS store_totals; DROP TABLE IF EXISTS first_pages, answers, \
             store_minutes",
         )
         .await
         .unwrap();
      client
   }

   /// A store on `url`, started as the server starts one, once its
   /// connections are open and its tables made. It asks X about every
   /// account once a page's freshness window is over.
   async fn opened(url: &str, max_bytes: i64, serve: bool) -> PageStore {
      opened_quiet(url, max_bytes, serve, 0).await
   }

   /// A store that serves a silent account's page for up to `quiet` seconds
   /// without asking X.
   async fn opened_quiet(url: &str, max_bytes: i64, serve: bool, quiet: i64) -> PageStore {
      connected(
         PageStore::start(url, max_bytes, serve, quiet, 0, true, 0),
         url,
      )
      .await
   }

   /// A store that also keeps X's other answers, and serves them for up to
   /// `answers_for` seconds.
   async fn opened_answers(url: &str, answers_for: i64) -> PageStore {
      connected(
         PageStore::start(url, i64::MAX, true, 0, answers_for, true, 0),
         url,
      )
      .await
   }

   /// `store`, once its connections are open and its tables made.
   async fn connected(store: PageStore, url: &str) -> PageStore {
      let inner = store.0.as_deref().unwrap();
      let ready = || {
         inner.writer.session().is_some()
            && inner
               .readers
               .iter()
               .all(|reader| reader.session().is_some())
      };
      for _ in 0..400 {
         if ready() {
            break;
         }
         sleep(Duration::from_millis(25)).await;
      }
      assert!(ready(), "the store did not connect to {url}");
      store
   }

   /// An account of its own for each test: the id directory is one for the
   /// whole process.
   fn owner(id: i64, posts: i64) -> User {
      User {
         id: id.to_string(),
         username: format!("StoreTest{id}"),
         tweets: posts,
         media: 4,
         ..User::default()
      }
   }

   /// A post by account `author`, `age` seconds old now.
   fn post(author: i64, id: i64, replies: i64, reposts: i64, age: i64) -> Tweet {
      Tweet {
         id,
         available: true,
         text: format!("post {id}"),
         user: owner(author, 0),
         time: OffsetDateTime::from_unix_timestamp(now_unix() - age).ok(),
         stats: TweetStats {
            replies,
            retweets: reposts,
            ..TweetStats::default()
         },
         ..Tweet::default()
      }
   }

   /// `UserTweets`' own answer has a top cursor. A stand-in's has none.
   fn timeline(posts: Vec<Tweet>) -> Timeline {
      Timeline {
         content: posts.into_iter().map(|post| vec![post]).collect(),
         top: Some("newer".to_owned()),
         bottom: Some("older".to_owned()),
         ..Timeline::default()
      }
   }

   /// Everything counted from now until each of `counters` has been counted
   /// at least once.
   async fn counted(store: &PageStore, counters: &[&str]) -> BTreeMap<String, u64> {
      let inner = store.0.as_deref().unwrap();
      let mut seen = BTreeMap::<String, u64>::new();
      let all = |so_far: &BTreeMap<String, u64>| {
         counters.iter().all(|&counter| so_far.contains_key(counter))
      };
      for _ in 0..400 {
         for (counter, count) in inner.tally.take() {
            *seen.entry(counter).or_default() += count;
         }
         if all(&seen) {
            break;
         }
         sleep(Duration::from_millis(25)).await;
      }
      assert!(all(&seen), "not all of {counters:?} were counted: {seen:?}");
      seen
   }

   /// A time in the past may fall in yesterday, which has no table of its
   /// own until one is made for it.
   async fn day_made(checker: &Client, unix: i64) {
      let day = day_table(unix);
      checker
         .batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {} PARTITION OF first_pages FOR VALUES FROM ({}) TO ({})",
            day.name, day.start, day.end
         ))
         .await
         .unwrap();
   }

   /// Hand `timeline` over as X's first page for `user` and wait until it is
   /// written.
   async fn kept(store: &PageStore, user: &User, timeline: &Timeline, rail: Option<&PhotoRail>) {
      ids::remember(&user.username, &user.id);
      store.keep_first_page(user, timeline, rail);
      counted(store, &[name::WRITTEN]).await;
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn damaged_copies_are_evicted_without_losing_other_versions_or_replacements() {
      let Some(url) = scratch() else { return };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_answers(&url, HOUR).await;
      let inner = store.0.as_deref().unwrap();
      let now = now_unix();
      day_made(&checker, now - 1).await;
      let page = Page::new(&owner(401, 1), &Timeline::default(), None);
      let valid = page.pack().unwrap().body;
      let mut damaged = valid.clone();
      *damaged.last_mut().unwrap() ^= 1;
      let mut unknown = valid.clone();
      unknown[0] = 2;
      checker
         .execute(
            "INSERT INTO first_pages VALUES
               (401, $1, 0, 1, 0, $2), (401, $3, 0, 1, 0, $4), (402, $3, 0, 1, 0, $5)",
            &[&(now - 1), &valid, &now, &damaged, &unknown],
         )
         .await
         .unwrap();
      // A delayed cleanup of replaced bytes under the very same primary
      // key must not remove the good row. Unknown formats also survive.
      inner.repairs.invalid_page(401, now - 1, &damaged);
      for id in [401, 402] {
         assert!(inner.lookup(id, now).await.unwrap().unwrap().page.is_none());
      }

      for (key, id) in [("tweet|41", 41), ("tweet|42", 42)] {
         store.keep_answer(key, None, &post(401, id, 0, 0, DAY));
         counted(&store, &[name::ANSWERS_WRITTEN]).await;
      }
      checker
         .execute(
            "UPDATE answers SET body = set_byte(body, length(body) - 1,
                                                get_byte(body, length(body) - 1) # 1)",
            &[],
         )
         .await
         .unwrap();
      let requests = [
         ("tweet|41", None, GoodFor::Seconds(HOUR)),
         ("tweet|42", None, GoodFor::Seconds(-1)),
      ];
      let mut hits = store.answers_batch::<Tweet>(&requests).await;
      assert!(matches!(hits.next(), Some(None)));
      let Some(Some(KeptAnswer::Old(old))) = hits.next() else {
         return fail("a stale answer must not be unpacked before fallback");
      };
      assert!(
         store
            .answer_instead(Some(old), &Error::TransientUpstream)
            .is_none()
      );

      timeout(Duration::from_secs(5), async {
         loop {
            let row = checker
               .query_one(
                  "SELECT (SELECT count(*) FROM first_pages), (SELECT count(*) FROM answers)",
                  &[],
               )
               .await
               .unwrap();
            if (row.get::<_, i64>(0), row.get::<_, i64>(1)) == (2, 0) {
               break;
            }
            sleep(Duration::from_millis(20)).await;
         }
      })
      .await
      .unwrap();
      let older = inner.lookup(401, now).await.unwrap().unwrap();
      assert_eq!(older.fetched, now - 1);
      assert!(older.page.is_some());
      assert!(inner.lookup(402, now).await.unwrap().is_some());
      store.keep_answer("tweet|41", None, &post(401, 41, 0, 0, DAY));
      counted(&store, &[name::ANSWERS_WRITTEN]).await;
      assert!(matches!(
         store
            .answer::<Tweet>("tweet|41", None, GoodFor::Seconds(HOUR))
            .await,
         Some(KeptAnswer::Good(_))
      ));
   }

   #[tokio::test]
   #[ignore = "requires a disposable local checksummed PostgreSQL 18 store"]
   async fn a_fresh_profile_supersedes_an_unreadable_snapshot_even_without_a_rewrite() {
      let Some(url) = scratch().filter(|url| url.starts_with("host=/tmp/teapot-runtime-test-"))
      else {
         return;
      };
      let _turn = TURN.lock().await;
      let mut checker = emptied(&url).await;
      let store = opened(&url, i64::MAX, true).await;
      let inner = store.0.as_deref().unwrap();
      let now = now_unix();
      let old = day_table(now - DAY).name;
      day_made(&checker, now - DAY).await;
      checker
         .batch_execute(&format!(
            "ALTER TABLE {old} ALTER COLUMN body SET STORAGE EXTERNAL;
             INSERT INTO first_pages VALUES (403, {}, 0, 1, 0, repeat('x',32768)::bytea)",
            now - DAY
         ))
         .await
         .unwrap();
      let _ = damaged_body(&checker, &old).await;

      // Allow reads but prevent maintenance on the damaged leaf while
      // the writer compares the fresh page and commits it to today's leaf.
      let guard = checker.transaction().await.unwrap();
      guard
         .batch_execute(&format!("LOCK TABLE ONLY {old} IN ROW EXCLUSIVE MODE"))
         .await
         .unwrap();
      assert!(matches!(
         inner.lookup(403, now).await,
         Err(ReadFailure::Damaged)
      ));
      let owner = owner(403, 2);
      let posts = timeline(vec![post(403, 43, 0, 0, DAY)]);
      inner
         .keep_if_new(403, Page::new(&owner, &posts, None), now)
         .await;
      counted(&store, &[name::REPLACED, name::WRITTEN]).await;
      let stored = inner.lookup(403, now).await.unwrap().unwrap();
      assert_eq!(stored.fetched, now);
      assert_eq!(stored.page.unwrap().user.tweets, 2);
      guard.rollback().await.unwrap();
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn compare_warm_header_read_cost_and_database_turns() {
      let Some(url) = scratch() else { return };
      let _turn = TURN.lock().await;
      emptied(&url).await;
      let user = owner(304, 25);
      let posts = timeline((1..=25).map(|id| post(304, id, 0, 0, DAY)).collect());
      let plain = opened(&url, i64::MAX, true).await;
      kept(&plain, &user, &posts, None).await;
      let cached = connected(
         PageStore::start(&url, i64::MAX, true, 0, DAY, false, 8),
         &url,
      ).await;
      for (label, store, expected) in [("postgres", &plain, 500), ("memory", &cached, 0)] {
         let inner = store.0.as_deref().unwrap();
         assert_eq!(store.account(&user.username).await.unwrap().tweets, 25);
         let before = inner.turn.load(Ordering::Relaxed);
         let start = Instant::now();
         for _ in 0..500 {
            assert_eq!(store.account(&user.username).await.unwrap().tweets, 25);
         }
         let elapsed = start.elapsed();
         let queries = inner.turn.load(Ordering::Relaxed) - before;
         assert_eq!(queries, expected);
         eprintln!("{label}: 500 warm headers in {elapsed:?}, {queries} database reads");
      }
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn hot_headers_and_first_pages_avoid_reads_and_honor_closure_and_commits() {
      let Some(url) = scratch() else { return };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = connected(
         PageStore::start(&url, i64::MAX, true, 0, DAY, false, 8),
         &url,
      )
      .await;
      let inner = store.0.as_deref().unwrap();
      let turns = || inner.turn.load(Ordering::Relaxed);
      let user = owner(301, 10);
      ids::remember(&user.username, &user.id);
      store.remember_header(&user);
      assert_eq!(store.account("storetest301").await.unwrap().tweets, 10);
      assert!(inner.header(301, "another", now_unix()).is_none());
      assert_eq!(turns(), 0);
      assert!(store.profile(&user.username).await.is_none());
      let reads = turns();
      let posts = timeline(vec![post(301, 21, 0, 0, DAY)]);
      let now = now_unix();
      day_made(&checker, now - 120).await;
      // A confirmed absence can be used by a writer, never as a read hit.
      inner
         .keep_if_new(301, Page::new(&user, &posts, None), now)
         .await;
      let writes = counted(&store, &[name::WRITTEN]).await;
      assert_eq!(writes[name::WRITE_HINT], 1);
      assert_eq!(turns(), reads);
      assert!(store.profile(&user.username).await.is_some());
      let after_commit = turns();
      assert_eq!(after_commit, reads + 1);
      assert!(store.profile(&user.username).await.is_some());
      assert_eq!(turns(), after_commit);

      // A changed profile with no rail to recover needs no second read.
      let original = owner(302, 10);
      ids::remember(&original.username, &original.id);
      inner.keep(
         302,
         Counts::of(&original),
         &Page::new(&original, &posts, None),
         now - 120,
      );
      counted(&store, &[name::WRITTEN]).await;
      let old = store.profile(&original.username).await.unwrap();
      let changed = owner(302, 11);
      assert!(matches!(
         store.judge(old, changed.clone()),
         FirstPage::Stale { .. }
      ));
      let before_write = turns();
      inner
         .keep_if_new(302, Page::new(&changed, &posts, None), now_unix())
         .await;
      let changed_writes = counted(&store, &[name::WRITTEN]).await;
      assert_eq!(changed_writes[name::WRITE_HINT], 1);
      assert_eq!(turns(), before_write);
      assert_eq!(
         store.profile(&changed.username).await.unwrap().counts.posts,
         11
      );
      assert_eq!(turns(), before_write + 1);

      // A speculative fetch by id cannot establish that the handle is
      // still public or still belongs to this account.
      let handle = &user.username;
      inner.hot.invalidate(Key::Header(301));
      store.note_reposts(301, handle, true, Instant::now());
      store.remember_header(&user);
      assert!(!store.empty_reposts(301, handle));
      store.note_reposts(301, "another", true, Instant::now());
      assert!(!store.empty_reposts(301, handle));
      store.note_reposts(301, handle, true, Instant::now());
      assert!(store.empty_reposts(301, "storetest301"));
      assert!(!store.empty_reposts(301, "another"));
      let slow = Instant::now();
      store.note_reposts(301, handle, false, Instant::now());
      store.note_reposts(301, handle, true, slow);
      assert!(!store.empty_reposts(301, handle));
      store.note_reposts(301, handle, true, Instant::now());
      assert!(store.empty_reposts(301, handle));
      store.header_error(&user.username, &Error::UserNotFound("gone".into()));
      assert!(!store.empty_reposts(301, handle));
      assert!(store.account(&user.username).await.is_none());
      assert!(!served_unasked(&store, &user.username).await);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn hot_answers_share_batch_hits_and_never_bypass_expiry_or_visibility() {
      let Some(url) = scratch() else { return };
      let _turn = TURN.lock().await;
      emptied(&url).await;
      let store = connected(
         PageStore::start(&url, i64::MAX, true, 0, HOUR, false, 8),
         &url,
      )
      .await;
      let inner = store.0.as_deref().unwrap();
      let key = "tweet|700";
      let good = GoodFor::Seconds(60);
      store.keep_answer(key, None, &post(303, 700, 0, 0, DAY));
      counted(&store, &[name::ANSWERS_WRITTEN]).await;
      assert!(matches!(
         store.answer::<Tweet>(key, None, good).await,
         Some(KeptAnswer::Good(_))
      ));
      let reads = inner.turn.load(Ordering::Relaxed);
      let keys = [(key, None, good), (key, None, GoodFor::Seconds(-1))];
      let mut batch = store.answers_batch::<Tweet>(&keys).await;
      assert!(matches!(batch.next(), Some(Some(KeptAnswer::Good(tweet))) if tweet.id == 700));
      let Some(Some(KeptAnswer::Old(stale))) = batch.next() else {
         return fail("expected a stale answer, not a fresh hit");
      };
      assert!(
         store
            .answer_instead(Some(stale.clone()), &Error::UpstreamForbidden)
            .is_none()
      );
      inner.heard.say(303, Said::Closed, now_unix());
      assert!(
         store
            .answer_instead(Some(stale), &Error::TransientUpstream)
            .is_none()
      );
      assert!(store.answer::<Tweet>(key, None, good).await.is_none());
      assert_eq!(inner.turn.load(Ordering::Relaxed), reads);
      assert_eq!(inner.tally.take()[name::RAM_ANSWER], 1);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_profile_whose_numbers_hold_is_served_and_one_that_posted_is_sent_to_x() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      emptied(&url).await;
      let store = opened(&url, i64::MAX, true).await;
      let user = owner(101, 100);
      let rail = vec![GalleryPhoto {
         url: "media/a.jpg".to_owned(),
         ..GalleryPhoto::default()
      }];
      let posts = timeline(vec![post(101, 9, 0, 0, DAY), post(101, 8, 2, 5, 2 * DAY)]);

      kept(&store, &user, &posts, Some(&rail)).await;

      // An account the directory knows that has no stored page: X is asked
      // as if there were no store.
      ids::remember("StoreTest998", "998");
      assert!(store.profile("StoreTest998").await.is_none());

      // The same three numbers: the stored page is served, rail and all.
      let judged = |now: User| {
         let asked = &store;
         let handle = user.username.clone();
         async move { asked.judge(asked.profile(&handle).await.unwrap(), now) }
      };
      let FirstPage::Stored(served) = judged(user.clone()).await else {
         return fail("a page whose numbers hold was not served");
      };
      let ids_served = served.page.posts().map(|post| post.id).collect::<Vec<_>>();
      assert_eq!(ids_served, [9, 8]);
      assert_eq!(served.page.rail.as_ref().unwrap()[0].url, "media/a.jpg");
      assert_eq!(served.page.bottom.as_deref(), Some("older"));
      assert_eq!(served.user.tweets, 100);

      // A new post without media: X is asked for the posts, not for the rail.
      let posted = User {
         tweets: 101,
         ..user.clone()
      };
      let FirstPage::Stale {
         rail: kept_rail,
         user: changed,
         last: page_before,
      } = judged(posted).await
      else {
         return fail("a profile that posted was not sent to X");
      };
      assert_eq!(changed.tweets, 101);
      assert_eq!(kept_rail.unwrap()[0].url, "media/a.jpg");
      // The stored page goes with it, rail and all, in case X does not send
      // the newer one.
      let before = page_before.unwrap();
      assert_eq!(before.posts().map(|post| post.id).collect::<Vec<_>>(), [
         9, 8
      ]);
      assert!(before.rail.is_some());

      // New media: the rail is asked for as well.
      let photographed = User {
         tweets: 101,
         media: 5,
         ..user.clone()
      };
      let FirstPage::Stale {
         rail: lost_rail,
         user: shot,
         last: page_shot,
      } = judged(photographed).await
      else {
         return fail("a profile with new media was not sent to X");
      };
      assert_eq!(shot.media, 5);
      assert!(lost_rail.is_none());
      assert!(page_shot.is_some());

      // The handle now names another account: the store has nothing to say.
      assert!(matches!(judged(owner(999, 100)).await, FirstPage::Unknown));

      let counts = counted(&store, &[name::PROFILE_MOVED]).await;
      assert_eq!(counts["profile.asked"], 5);
      assert_eq!(counts["profile.no_copy"], 1);
      assert_eq!(counts["profile.served"], 1);
      assert_eq!(counts["profile.served.copy_1h"], 1);
      assert_eq!(counts["profile.changed"], 2);
      assert_eq!(counts["profile.changed_rail_kept"], 1);
      assert_eq!(counts["profile.moved"], 1);

      // An account the id directory has never seen.
      assert!(store.profile("NobodyTheDirectoryKnows").await.is_none());
      assert_eq!(
         counted(&store, &[name::PROFILE_NO_ACCOUNT]).await["profile.no_account"],
         1
      );
   }

   /// A test's way out of a branch that must not be reached.
   fn fail(what: &str) {
      assert!(what.is_empty(), "{what}");
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_post_stored_alone_is_served_alone_and_only_while_its_age_allows() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened(&url, i64::MAX, true).await;
      let user = owner(102, 100);
      let pinned = Tweet {
         pinned: true,
         ..post(102, 7, 0, 0, 90 * DAY)
      };
      let repost = Tweet {
         retweet: Some(Box::new(post(555, 50, 0, 0, DAY))),
         ..post(102, 60, 0, 0, DAY)
      };
      kept(
         &store,
         &user,
         &timeline(vec![
            pinned,
            post(102, 9, 0, 0, 30 * DAY),
            post(102, 8, 2, 5, 30 * DAY),
            repost,
         ]),
         None,
      )
      .await;

      // No replies and a month old: the page is the post, and X is not asked.
      let served = store.post_alone("StoreTest102", "9").await.unwrap();
      assert_eq!(served.value.id, 9);
      assert_eq!(served.value.text, "post 9");
      // The pin is served too, without its pin.
      let pin = store.post_alone("StoreTest102", "7").await.unwrap();
      assert!(!pin.value.pinned);
      // Replies need X. So does a post that is not on the page, a repost,
      // the post a repost reposts, and an id that is no id.
      assert!(store.post_alone("StoreTest102", "8").await.is_none());
      assert!(store.post_alone("StoreTest102", "1").await.is_none());
      assert!(store.post_alone("StoreTest102", "60").await.is_none());
      assert!(store.post_alone("StoreTest102", "50").await.is_none());
      assert!(store.post_alone("StoreTest102", "nine").await.is_none());

      // Its retweeters: nobody had reposted 9, five accounts had reposted 8.
      assert!(store.no_reposters("StoreTest102", "9").await.is_some());
      assert!(store.no_reposters("StoreTest102", "8").await.is_none());

      let counts = counted(&store, &[name::REPOSTERS_NEEDS_X]).await;
      assert_eq!(counts["post.asked"], 6);
      assert_eq!(counts["post.served"], 2);
      assert_eq!(counts["post.served.copy_1h"], 2);
      assert_eq!(counts["post.served.post_older"], 2);
      assert_eq!(counts["post.needs_x"], 1);
      assert_eq!(counts["post.absent"], 3);
      assert_eq!(counts["reposters.served"], 1);

      // A post an hour old when the page was read is alone for ten minutes.
      // The same page read two hours ago no longer says so.
      let fresh = owner(103, 5);
      ids::remember(&fresh.username, &fresh.id);
      let inner = store.0.as_deref().unwrap();
      let page = Page::new(&fresh, &timeline(vec![post(103, 20, 0, 0, 3 * 3600)]), None);
      let read = now_unix() - 2 * 3600;
      day_made(&checker, read).await;
      inner.keep(103, Counts::of(&fresh), &page, read);
      counted(&store, &[name::WRITTEN]).await;
      assert!(store.post_alone("StoreTest103", "20").await.is_none());
      assert!(store.no_reposters("StoreTest103", "20").await.is_none());
      let late = counted(&store, &[name::REPOSTERS_TOO_OLD]).await;
      assert_eq!(late["post.too_old.copy_6h"], 1);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_page_read_within_the_minute_is_served_without_asking_x_anything() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened(&url, i64::MAX, true).await;
      let inner = store.0.as_deref().unwrap();

      let young = owner(108, 10);
      kept(
         &store,
         &young,
         &timeline(vec![post(108, 9, 0, 0, DAY)]),
         None,
      )
      .await;
      let just_read = store.profile(&young.username).await.unwrap();
      let Ok(FirstPage::Stored(served)) = store.unasked(just_read) else {
         return fail("a page read a moment ago was not served");
      };
      assert_eq!(served.user.id, "108");
      assert!(served.audit.is_none());
      assert_eq!(
         counted(&store, &[name::PROFILE_SERVED_FRESH]).await["profile.served_fresh"],
         1
      );

      // One read two minutes ago is handed back, to be put to X's account
      // record like any other: this store asks about every account, however
      // long it has been silent, and this one has been for a year.
      let older = owner(109, 10);
      ids::remember(&older.username, &older.id);
      let read = now_unix() - 2 * judge::FRESH_FOR;
      day_made(&checker, read).await;
      let page = Page::new(&older, &timeline(vec![post(109, 9, 0, 0, 365 * DAY)]), None);
      inner.keep(109, Counts::of(&older), &page, read);
      counted(&store, &[name::WRITTEN]).await;
      assert!(!served_unasked(&store, &older.username).await);

      // X's account record matches it: the page is vouched for again, and
      // for the minute after that it is served without asking.
      assert!(matches!(
         put_to(&store, &older.username, &older).await,
         FirstPage::Stored(_)
      ));
      assert!(served_unasked(&store, &older.username).await);
      let counts = counted(&store, &[name::PROFILE_SERVED_FRESH]).await;
      assert_eq!(counts["profile.served_fresh"], 1);
      assert_eq!(counts["profile.served"], 1);
      assert!(!counts.contains_key(name::PROFILE_SERVED_QUIET));
   }

   /// Account `id`'s first page as X sent it `ago` seconds ago: one post,
   /// numbered 9, with no replies and no reposts, `silent` seconds old now.
   async fn read_ago(store: &PageStore, checker: &Client, id: i64, silent: i64, ago: i64) -> User {
      let user = owner(id, 10);
      ids::remember(&user.username, &user.id);
      let read = now_unix() - ago;
      day_made(checker, read).await;
      let page = Page::new(&user, &timeline(vec![post(id, 9, 0, 0, silent)]), None);
      store
         .0
         .as_deref()
         .unwrap()
         .keep(id, Counts::of(&user), &page, read);
      counted(store, &[name::WRITTEN]).await;
      user
   }

   /// Whether `handle`'s stored page is served without asking X anything.
   async fn served_unasked(store: &PageStore, handle: &str) -> bool {
      let found = store.profile(handle).await.unwrap();
      store.unasked(found).is_ok()
   }

   /// What the store makes of `handle`'s stored page once `record`, X's
   /// account record, is in hand.
   async fn put_to(store: &PageStore, handle: &str, record: &User) -> FirstPage {
      let found = store.profile(handle).await.unwrap();
      store.judge(found, record.clone())
   }

   /// What the store hands on when it sends a profile to X for its posts,
   /// or `None` when it does not send it: the account record, the rail that
   /// still stands, and the stored page to fall back on.
   fn sent_to_x(page: FirstPage) -> Option<(User, Option<PhotoRail>, Option<Box<Page>>)> {
      match page {
         FirstPage::Stale { user, rail, last } => Some((*user, rail, last)),
         FirstPage::Stored(_) | FirstPage::Unknown => None,
      }
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_silent_account_s_page_is_served_without_asking_x_and_a_busy_one_s_is_not() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      // A day at the longest.
      let store = opened_quiet(&url, i64::MAX, true, DAY).await;

      // Silent for a hundred days: a fiftieth is two days, and the store
      // allows one. Read an hour ago.
      let long = read_ago(&store, &checker, 110, 100 * DAY, HOUR).await;
      // Silent for eight days: 3.8 hours. Read three hours ago, and four.
      let week = read_ago(&store, &checker, 111, 8 * DAY, 3 * HOUR).await;
      let week_late = read_ago(&store, &checker, 112, 8 * DAY, 4 * HOUR).await;
      // Posted five days ago, which is within the week: read ten minutes
      // ago, and asked about all the same.
      let busy = read_ago(&store, &checker, 113, 5 * DAY, 600).await;
      // Silent for a year, and read two days ago: past the day allowed.
      let old = read_ago(&store, &checker, 114, 365 * DAY, 2 * DAY).await;

      let found = store.profile(&long.username).await.unwrap();
      let Ok(FirstPage::Stored(served)) = store.unasked(found) else {
         return fail("the page of an account silent for a hundred days was put to X");
      };
      // The account record is the stored one: X was not asked for another.
      assert_eq!(served.user.id, "110");
      assert_eq!(
         served.page.posts().map(|post| post.id).collect::<Vec<_>>(),
         [9]
      );
      assert!(served_unasked(&store, &week.username).await);
      assert!(!served_unasked(&store, &week_late.username).await);
      assert!(!served_unasked(&store, &busy.username).await);
      assert!(!served_unasked(&store, &old.username).await);

      let counts = counted(&store, &[name::PROFILE_SERVED_QUIET]).await;
      assert_eq!(counts["profile.asked"], 5);
      assert_eq!(counts["profile.served_quiet"], 2);
      assert_eq!(counts["profile.served_quiet.copy_6h"], 2);
      assert_eq!(counts["profile.served_quiet.silent_30d"], 1);
      assert_eq!(counts["profile.served_quiet.silent_1y"], 1);
      assert!(!counts.contains_key(name::PROFILE_SERVED_FRESH));
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn x_s_word_for_a_page_starts_its_wait_again_and_x_s_word_against_it_ends_the_wait() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_quiet(&url, i64::MAX, true, DAY).await;
      let inner = store.0.as_deref().unwrap();

      // Three accounts silent for a year, each read two days ago, which is
      // longer than this store serves any page unasked. One that posted
      // eight days ago, read six hours ago.
      let user = read_ago(&store, &checker, 115, 365 * DAY, 2 * DAY).await;
      let other = read_ago(&store, &checker, 126, 365 * DAY, 2 * DAY).await;
      let dated_ahead = read_ago(&store, &checker, 124, 365 * DAY, 2 * DAY).await;
      let young = read_ago(&store, &checker, 123, 8 * DAY, 6 * HOUR).await;
      assert!(!served_unasked(&store, &user.username).await);

      // X is asked, and its account record matches the page. The page is
      // X's page as of now, and is served unasked again.
      assert!(matches!(
         put_to(&store, &user.username, &user).await,
         FirstPage::Stored(_)
      ));
      assert_eq!(
         inner.heard.word(115).map(|heard| heard.said),
         Some(Said::Holds)
      );
      assert!(served_unasked(&store, &user.username).await);

      // A match an hour ago does as well: a year's silence earns the day.
      inner.heard.say(126, Said::Holds, now_unix() - HOUR);
      assert!(served_unasked(&store, &other.username).await);
      // Eight days' silence earns 3.8 hours, and a match five hours ago is
      // past that.
      inner.heard.say(123, Said::Holds, now_unix() - 5 * HOUR);
      assert!(!served_unasked(&store, &young.username).await);
      // A word that claims to be from tomorrow is nobody's answer.
      inner.heard.say(124, Said::Holds, now_unix() + DAY);
      assert!(!served_unasked(&store, &dated_ahead.username).await);

      let counts = counted(&store, &[name::PROFILE_SERVED_QUIET]).await;
      assert_eq!(counts["profile.served_fresh"], 1);
      assert_eq!(counts["profile.served_quiet"], 1);
      assert_eq!(counts["profile.served_quiet.copy_3d"], 1);
      // A year, less the hour since X vouched for the page.
      assert_eq!(counts["profile.served_quiet.silent_1y"], 1);

      // The account posts. X's record says so the next time it is asked for,
      // and from then the page is put to X however silent it had been.
      let posted = User {
         tweets: 11,
         ..user.clone()
      };
      let Some((record, ..)) = sent_to_x(put_to(&store, &user.username, &posted).await) else {
         return fail("a profile that posted was not sent to X");
      };
      assert_eq!(record.tweets, 11);
      assert!(!served_unasked(&store, &user.username).await);

      // X's new page is read and kept, and is the page again.
      kept(
         &store,
         &posted,
         &timeline(vec![post(115, 10, 0, 0, 60), post(115, 9, 0, 0, 365 * DAY)]),
         None,
      )
      .await;
      assert!(served_unasked(&store, &user.username).await);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_post_is_not_served_once_x_has_shown_its_account_closed_or_nothing_of_it_for_a_day() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_quiet(&url, i64::MAX, true, DAY).await;
      let inner = store.0.as_deref().unwrap();

      // Each account has a year-old post that stands alone, which its age
      // would have served for a month.
      let open = read_ago(&store, &checker, 116, 365 * DAY, HOUR).await;
      let unheard = read_ago(&store, &checker, 117, 365 * DAY, 2 * DAY).await;
      let protecting = read_ago(&store, &checker, 118, 365 * DAY, HOUR).await;
      let deleting = read_ago(&store, &checker, 119, 365 * DAY, HOUR).await;
      let suspended = read_ago(&store, &checker, 120, 365 * DAY, HOUR).await;
      let reopened = read_ago(&store, &checker, 128, 365 * DAY, HOUR).await;

      // Read an hour ago: X showed the account open then.
      assert!(store.post_alone(&open.username, "9").await.is_some());
      assert!(store.no_reposters(&open.username, "9").await.is_some());
      // So it did for one it had shown closed the hour before that.
      inner.heard.say(128, Said::Closed, now_unix() - 2 * HOUR);
      assert!(store.post_alone(&reopened.username, "9").await.is_some());

      // Read two days ago, and nothing from X since: X is asked.
      assert!(store.post_alone(&unheard.username, "9").await.is_none());
      assert!(store.no_reposters(&unheard.username, "9").await.is_none());
      // X's account record an hour ago showed it open, with a new post: the
      // old one is served again.
      inner.heard.say(117, Said::Changed, now_unix() - HOUR);
      assert!(store.post_alone(&unheard.username, "9").await.is_some());

      // The account goes protected. X's record says so when the profile is
      // asked for, and from then nothing of it is served: not its posts,
      // not their retweeters, and not the profile unasked.
      let locked = User {
         protected: true,
         ..protecting.clone()
      };
      let Some((record, rail, _)) = sent_to_x(put_to(&store, &protecting.username, &locked).await)
      else {
         return fail("a profile that went protected was not sent to X");
      };
      assert!(record.protected);
      assert!(rail.is_none());
      assert!(store.post_alone(&protecting.username, "9").await.is_none());
      assert!(
         store
            .no_reposters(&protecting.username, "9")
            .await
            .is_none()
      );
      assert!(!served_unasked(&store, &protecting.username).await);

      // X sends a first page with no posts on it: they were deleted.
      store.keep_first_page(&deleting, &Timeline::default(), None);
      assert!(store.post_alone(&deleting.username, "9").await.is_none());

      // X answers the question about the account by saying it is suspended:
      // that is the answer, and nothing stored for it is served from then.
      let asked_about = store.profile(&suspended.username).await.unwrap();
      let gone = Error::UserSuspended("suspended".to_owned());
      assert!(store.without_record(asked_about, &gone).is_none());
      assert!(store.post_alone(&suspended.username, "9").await.is_none());
      // A refusal for want of quota says nothing about the account.
      let unanswered = store.profile(&open.username).await.unwrap();
      assert!(
         store
            .without_record(unanswered, &Error::RateLimited)
            .is_some()
      );
      assert!(store.post_alone(&open.username, "9").await.is_some());

      let counts = counted(&store, &[name::POST_CLOSED]).await;
      assert_eq!(counts["post.served"], 4);
      assert_eq!(counts["reposters.served"], 1);
      assert_eq!(counts["post.unheard"], 1);
      assert_eq!(counts["post.unheard.copy_3d"], 1);
      assert_eq!(counts["reposters.unheard"], 1);
      assert_eq!(counts["post.closed"], 3);
      assert_eq!(counts["post.closed.copy_6h"], 3);
      assert_eq!(counts["reposters.closed"], 1);
      assert_eq!(counts["profile.closed"], 1);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_profile_served_unasked_is_put_to_x_s_account_record_afterwards() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_quiet(&url, i64::MAX, true, DAY).await;
      let inner = store.0.as_deref().unwrap();
      let user = read_ago(&store, &checker, 121, 365 * DAY, HOUR).await;
      let vetted = read_ago(&store, &checker, 125, 600, 2 * HOUR).await;
      let last_said = || inner.heard.word(121).map(|heard| heard.said);

      // The first answer a store serves is one of those put to X.
      let found = store.profile(&user.username).await.unwrap();
      let Ok(FirstPage::Stored(served)) = store.unasked(found) else {
         return fail("the page of an account silent for a year was put to X");
      };
      let Some(audit) = served.audit else {
         return fail("the first answer served was not chosen to be put to X");
      };
      assert!(audit.unasked());
      assert_eq!(last_said(), None);

      // X's record still matches the page: it was right, and X has vouched
      // for it again.
      assert!(!store.audited_unasked(audit, &served.page, &Ok(user.clone())));
      assert_eq!(last_said(), Some(Said::Holds));
      // X does not answer: nothing is learned.
      assert!(!store.audited_unasked(audit, &served.page, &Err(Error::RateLimited)));
      assert_eq!(last_said(), Some(Said::Holds));
      // A number has moved: the next request is put to X, and so are the
      // posts, which say whether the page that was served was wrong.
      let posted = User {
         tweets: 11,
         ..user.clone()
      };
      assert!(store.audited_unasked(audit, &served.page, &Ok(posted.clone())));
      assert_eq!(last_said(), Some(Said::Changed));
      assert!(!served_unasked(&store, &user.username).await);
      // They are the posts that were served: the account had replied to
      // someone, which moves its count and not its page. What X sent is
      // kept all the same, for its numbers.
      let same_posts = timeline(vec![post(121, 9, 0, 0, 365 * DAY)]);
      store.audited_unasked_posts(audit, &served.page, &posted, Some(&same_posts));
      let first = counted(&store, &[name::WRITTEN]).await;
      assert_eq!(first["audit.quiet_right"], 1);
      assert_eq!(first["audit.quiet_right.copy_6h"], 1);
      assert_eq!(first["audit.quiet_right.silent_1y"], 1);
      assert_eq!(first["audit.unanswered"], 1);
      assert_eq!(first["audit.quiet_wrong"], 1);
      assert_eq!(first["audit.quiet_wrong.silent_1y"], 1);
      assert_eq!(first["audit.quiet_posts_same"], 1);
      assert_eq!(first["store.replaced"], 1);

      // X does not send the posts: nothing is counted.
      store.audited_unasked_posts(audit, &served.page, &posted, None);
      // They are other posts: the page that was served was out of date.
      let new_posts = timeline(vec![post(121, 10, 0, 0, 60), post(121, 9, 0, 0, 365 * DAY)]);
      store.audited_unasked_posts(audit, &served.page, &posted, Some(&new_posts));
      let second = counted(&store, &[name::KEPT]).await;
      assert_eq!(second["audit.quiet_posts_differ"], 1);
      assert_eq!(second["audit.quiet_posts_differ.silent_1y"], 1);
      assert!(!second.contains_key(name::AUDIT_QUIET_POSTS_SAME));

      // X says the account is suspended: wrong, and nothing of it is served,
      // though its posts were read this very second.
      let gone = Err(Error::UserSuspended("suspended".to_owned()));
      assert!(!store.audited_unasked(audit, &served.page, &gone));
      assert_eq!(last_said(), Some(Said::Closed));
      assert!(store.post_alone(&user.username, "9").await.is_none());
      let third = counted(&store, &[name::POST_CLOSED]).await;
      assert_eq!(third["audit.quiet_wrong"], 1);

      // A profile served on the strength of X's account record is not one
      // of these: it is checked against X's posts.
      let mut audits = Vec::new();
      for _ in 0..AUDIT_ONE_IN {
         if let FirstPage::Stored(page) = put_to(&store, &vetted.username, &vetted).await {
            audits.extend(page.audit);
         }
      }
      assert_eq!(audits.len(), 1);
      assert!(!audits[0].unasked());
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_page_stored_under_an_account_s_old_handle_is_put_to_x() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_quiet(&url, i64::MAX, true, DAY).await;
      let user = read_ago(&store, &checker, 122, 365 * DAY, HOUR).await;
      // The account has a new handle, and the directory has heard of it.
      let renamed = User {
         username: "StoreTestRenamed122".to_owned(),
         ..user.clone()
      };
      ids::remember(&renamed.username, &renamed.id);

      // Its posts link to the old handle: nothing is served without X.
      assert!(!served_unasked(&store, &renamed.username).await);
      assert!(store.post_alone(&renamed.username, "9").await.is_none());
      assert!(store.no_reposters(&renamed.username, "9").await.is_none());
      // X's record carries the new handle: the posts are read again, though
      // every number on the record is what it was.
      let Some((record, ..)) = sent_to_x(put_to(&store, &renamed.username, &renamed).await) else {
         return fail("a profile under a new handle was not sent to X");
      };
      assert_eq!(record.username, "StoreTestRenamed122");
      // ...and what X sends is kept, under the new handle, though the posts
      // are the same posts.
      store.keep_first_page(
         &renamed,
         &timeline(vec![post(122, 9, 0, 0, 365 * DAY)]),
         None,
      );
      let counts = counted(&store, &[name::WRITTEN]).await;
      assert_eq!(counts["post.needs_x"], 1);
      assert_eq!(counts["reposters.needs_x"], 1);
      assert_eq!(counts["profile.changed"], 1);
      assert_eq!(counts["store.replaced"], 1);

      assert!(served_unasked(&store, &renamed.username).await);
      assert!(store.post_alone(&renamed.username, "9").await.is_some());
   }

   /// The account the store serves when X sends `error` and no record for
   /// `handle`, or `None` when the error is the answer.
   async fn served_without_record(
      store: &PageStore,
      handle: &str,
      error: &Error,
   ) -> Option<String> {
      let found = store.profile(handle).await.unwrap();
      let FirstPage::Stored(page) = store.without_record(found, error)? else {
         return None;
      };
      assert!(page.audit.is_none());
      Some(page.user.id)
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn the_stored_page_is_served_when_x_fails_and_not_when_x_says_the_account_is_gone() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened(&url, i64::MAX, true).await;
      let user = read_ago(&store, &checker, 130, 600, HOUR).await;
      let handle = user.username.clone();
      let own = Some("130".to_owned());

      // X refuses for want of quota, or X or the way to it fails: the reader
      // gets the page the store has.
      let stalled = Error::Internal("API headers stalled".to_owned());
      let down = Error::TwitterApi("Status 503 Service Unavailable: ".to_owned());
      assert_eq!(
         served_without_record(&store, &handle, &Error::RateLimited).await,
         own
      );
      assert_eq!(served_without_record(&store, &handle, &stalled).await, own);
      assert_eq!(served_without_record(&store, &handle, &down).await, own);
      // A status that is not X failing may be X saying something about the
      // account, and this server turning a caller away is its own answer.
      let odd = Error::TwitterApi("Status 400 Bad Request: ".to_owned());
      assert_eq!(served_without_record(&store, &handle, &odd).await, None);
      assert_eq!(
         served_without_record(&store, &handle, &Error::ClientBudgetExhausted).await,
         None
      );

      // X has a newer page, by its account record, and then does not send
      // it: the stored page is served in its place.
      let posted = User {
         tweets: 11,
         ..user.clone()
      };
      let Some((_, _, last)) = sent_to_x(put_to(&store, &handle, &posted).await) else {
         return fail("a profile that posted was not sent to X");
      };
      let gone = Error::UserSuspended("suspended".to_owned());
      assert!(store.instead(None, &Error::RateLimited).is_none());
      assert!(store.instead(last.clone(), &gone).is_none());
      let old_page = store.instead(last, &stalled).unwrap();
      assert_eq!(old_page.posts().map(|post| post.id).collect::<Vec<_>>(), [
         9
      ]);

      let counts = counted(&store, &[name::PROFILE_SERVED_OLD]).await;
      assert_eq!(counts["profile.served_x_refused"], 1);
      assert_eq!(counts["profile.served_x_failed"], 2);
      assert_eq!(counts["profile.served_old"], 1);

      // An account that has closed has no stored page to fall back on.
      let locked = User {
         protected: true,
         ..user.clone()
      };
      let Some((_, _, none_to_show)) = sent_to_x(put_to(&store, &handle, &locked).await) else {
         return fail("a profile that went protected was not sent to X");
      };
      assert!(none_to_show.is_none());
      // ...and from then on X's failure is the answer for it.
      assert_eq!(
         served_without_record(&store, &handle, &Error::RateLimited).await,
         None
      );

      // X says an account is not there: nothing stored for it is served,
      // then or afterwards.
      let other = read_ago(&store, &checker, 133, 600, HOUR).await;
      let missing = Error::UserNotFound("no such user".to_owned());
      assert_eq!(
         served_without_record(&store, &other.username, &missing).await,
         None
      );
      assert_eq!(
         served_without_record(&store, &other.username, &stalled).await,
         None
      );
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn another_tab_s_header_comes_from_the_store_on_the_terms_a_page_is_served_unasked() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_quiet(&url, i64::MAX, true, DAY).await;

      // Two accounts silent for a year, each read an hour ago, and one that
      // posted five days ago, read ten minutes ago.
      let quiet = read_ago(&store, &checker, 131, 365 * DAY, HOUR).await;
      let closing = read_ago(&store, &checker, 134, 365 * DAY, HOUR).await;
      let busy = read_ago(&store, &checker, 132, 5 * DAY, 600).await;

      // Silent for a year: the stored record will do.
      let record = store.account(&quiet.username).await.unwrap();
      assert_eq!(record.id, "131");
      assert_eq!(record.tweets, 10);

      // Posted within the week: X is asked.
      assert!(store.account(&busy.username).await.is_none());
      // X's account record has just matched its page: for the minute after
      // that the stored record will do for it too.
      assert!(matches!(
         put_to(&store, &busy.username, &busy).await,
         FirstPage::Stored(_)
      ));
      assert!(store.account(&busy.username).await.is_some());

      // An account with no stored page, and one the directory does not
      // know: X is asked.
      ids::remember("StoreTest997", "997");
      assert!(store.account("StoreTest997").await.is_none());
      assert!(store.account("NobodyTheDirectoryKnows2").await.is_none());

      // An account X has shown closed since: X is asked, and says so.
      let locked = User {
         protected: true,
         ..closing.clone()
      };
      assert!(sent_to_x(put_to(&store, &closing.username, &locked).await).is_some());
      assert!(store.account(&closing.username).await.is_none());

      let counts = counted(&store, &[name::RECORD_NO_ACCOUNT]).await;
      assert_eq!(counts["record.asked"], 6);
      assert_eq!(counts["record.served"], 2);
      assert_eq!(counts["record.no_copy"], 1);
      assert_eq!(counts["record.no_account"], 1);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_store_that_only_keeps_serves_nothing() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      emptied(&url).await;
      let store = opened(&url, i64::MAX, false).await;
      let user = owner(104, 100);
      kept(
         &store,
         &user,
         &timeline(vec![post(104, 9, 0, 0, 30 * DAY)]),
         None,
      )
      .await;
      assert!(store.profile(&user.username).await.is_none());
      assert!(store.post_alone(&user.username, "9").await.is_none());
      assert!(store.no_reposters(&user.username, "9").await.is_none());
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn what_x_sends_is_kept_once_and_again_only_when_it_has_changed() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened(&url, i64::MAX, true).await;
      let inner = store.0.as_deref().unwrap();
      let user = owner(105, 100);
      let first = timeline(vec![post(105, 9, 0, 0, DAY), post(105, 8, 2, 5, DAY)]);
      // Every time below is today or later: those days have tables.
      let read = now_unix();
      let later = read + 2 * 3600;

      // A stand-in's page and an empty one are not kept. UserTweets' own is.
      let stand_in = Timeline {
         top: None,
         bottom: Some("originals:older".to_owned()),
         ..first.clone()
      };
      store.keep_first_page(&user, &stand_in, None);
      store.keep_first_page(&user, &Timeline::default(), None);
      inner
         .keep_if_new(105, Page::new(&user, &first, None), read)
         .await;
      let counts = counted(&store, &[name::WRITTEN]).await;
      assert_eq!(counts["live.stand_in"], 1);
      assert_eq!(counts["live.no_posts"], 1);
      assert_eq!(counts["store.new"], 1);

      // The same page two hours on: nothing is written.
      inner
         .keep_if_new(105, Page::new(&user, &first, None), later)
         .await;
      let untouched = inner.tally.take();
      assert_eq!(untouched["store.kept"], 1);
      assert!(!untouched.contains_key("store.packed"));
      // X has sent the stored page again, which vouches for it as of then.
      assert_eq!(
         inner.heard.word(105).map(|heard| (heard.said, heard.at)),
         Some((Said::Holds, later))
      );

      // A new post: the page is written again, and the newest row is found.
      let posted = User {
         tweets: 101,
         ..user.clone()
      };
      let second = timeline(vec![
         post(105, 10, 0, 0, 60),
         post(105, 9, 0, 0, DAY),
         post(105, 8, 2, 5, DAY),
      ]);
      inner
         .keep_if_new(105, Page::new(&posted, &second, None), later + 120)
         .await;
      assert_eq!(counted(&store, &[name::WRITTEN]).await["store.replaced"], 1);
      let newest = inner.lookup(105, later + 120).await.unwrap().unwrap();
      assert_eq!(newest.counts.posts, 101);
      assert_eq!(newest.fetched, later + 120);
      // The same prepared lookup can still read the earlier snapshot.
      assert_eq!(inner.lookup(105, later).await.unwrap().unwrap().fetched, read);
      let rows: i64 = checker
         .query_one("SELECT count(*) FROM first_pages WHERE user_id = 105", &[])
         .await
         .unwrap()
         .get(0);
      assert_eq!(rows, 2);

      // The same page read for the profile, with its rail: kept for the rail.
      let rail = vec![GalleryPhoto::default()];
      inner
         .keep_if_new(105, Page::new(&posted, &second, Some(&rail)), later + 600)
         .await;
      counted(&store, &[name::WRITTEN]).await;
      // Read again for a feed, without one: the stored rail stands, and
      // nothing is written.
      inner
         .keep_if_new(105, Page::new(&posted, &second, None), later + 1200)
         .await;
      assert_eq!(inner.tally.take()["store.kept"], 1);
      assert!(
         inner
            .lookup(105, later + 1200)
            .await
            .unwrap()
            .unwrap()
            .page
            .unwrap()
            .rail
            .is_some()
      );

      // A minute of counts lands in the table they are read from.
      inner.tally.add(name::POST_ASKED);
      inner.report(read, read).await;
      let total: i64 = checker
         .query_one(
            "SELECT total::bigint FROM store_totals WHERE counter = 'post.asked'",
            &[],
         )
         .await
         .unwrap()
         .get(0);
      assert_eq!(total, 1);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn one_served_answer_in_fifty_is_put_to_x_and_what_x_says_is_counted() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      emptied(&url).await;
      let store = opened(&url, i64::MAX, true).await;
      let user = owner(106, 100);
      let posts = timeline(vec![post(106, 9, 0, 0, 30 * DAY)]);
      kept(&store, &user, &posts, None).await;

      let mut audits = Vec::new();
      for _ in 0..AUDIT_ONE_IN * 2 {
         audits.extend(store.post_alone(&user.username, "9").await.unwrap().audit);
      }
      assert_eq!(audits.len(), 2);

      store.audited_post(audits[0], Some(true));
      store.audited_post(audits[1], Some(false));
      store.audited_post(audits[1], None);
      store.audited_reposters(audits[0], Some(false));
      // X's page for the profile: the same newest post, then a newer one.
      let served = Page::new(&user, &posts, None);
      store.audited_profile(audits[0], &served, &user, Some(&posts));
      let newer = timeline(vec![post(106, 10, 0, 0, 60), post(106, 9, 0, 0, 30 * DAY)]);
      store.audited_profile(audits[0], &served, &user, Some(&newer));
      store.audited_profile(audits[0], &served, &user, None);
      let counts = counted(&store, &[name::AUDIT_PROFILE_DIFFERS]).await;
      assert_eq!(counts["audit.post_right.copy_1h"], 1);
      assert_eq!(counts["audit.post_right.post_older"], 1);
      assert_eq!(counts["audit.post_wrong"], 1);
      assert_eq!(counts["audit.reposters_wrong"], 1);
      assert_eq!(counts["audit.profile_same"], 1);
      assert_eq!(counts["audit.profile_differs"], 1);
      assert_eq!(counts["audit.unanswered"], 2);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn over_its_allowance_the_store_drops_its_oldest_day_and_never_today() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      // An allowance of nothing: every day but today has to go.
      let store = opened(&url, 0, true).await;
      let inner = store.0.as_deref().unwrap();
      let now = now_unix();
      let old = day_table(now - 3 * DAY);
      checker
         .batch_execute(&format!(
            "CREATE TABLE {} PARTITION OF first_pages FOR VALUES FROM ({}) TO ({})",
            old.name, old.start, old.end
         ))
         .await
         .unwrap();

      assert!(inner.upkeep(now).await);

      let left = checker
         .query(DAY_TABLES, &[])
         .await
         .unwrap()
         .iter()
         .map(|row| row.get::<_, String>(0))
         .collect::<Vec<_>>();
      assert!(!left.contains(&old.name), "{left:?}");
      assert!(left.contains(&day_table(now).name), "{left:?}");
      // With only today left and still over, the store stops writing.
      assert!(inner.full.load(Ordering::Relaxed));
      let user = owner(107, 1);
      inner.keep(
         107,
         Counts::of(&user),
         &Page::new(&user, &timeline(vec![post(107, 1, 0, 0, DAY)]), None),
         now,
      );
      assert_eq!(inner.tally.take()["store.full"], 1);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_connection_postgres_closed_is_opened_again() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened(&url, i64::MAX, true).await;
      let inner = store.0.as_deref().unwrap();
      assert!(inner.lookup(1, now_unix()).await.unwrap().is_none());

      checker
         .batch_execute(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = \
             current_database() AND pid <> pg_backend_pid()",
         )
         .await
         .unwrap();

      let mut reopened = false;
      for _ in 0..400 {
         reopened = inner.lookup(1, now_unix()).await.is_ok();
         if reopened {
            break;
         }
         sleep(Duration::from_millis(25)).await;
      }
      assert!(reopened, "the reader was not reopened");
      let session = inner
         .readers
         .iter()
         .filter_map(|link| link.session())
         .find(|session| !session.client.is_closed())
         .unwrap();
      let timeout_ms: i32 = session
         .client
         .query_one(
            "SELECT setting::int FROM pg_settings WHERE name = 'statement_timeout'",
            &[],
         )
         .await
         .unwrap()
         .get(0);
      assert!((1..=LOOKUP_TIMEOUT_MS).contains(&timeout_ms));
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn kept_answers_are_served_by_age_withheld_when_closed_and_used_when_x_fails() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_answers(&url, DAY).await;
      let inner = store.0.as_deref().unwrap();

      let post_id = ((now_unix() - 30 * DAY) * 1000 - 1_288_834_974_657) << 22_u32;
      let conv = crate::types::Conversation {
         tweet: post(201, post_id, 5, 2, 30 * DAY),
         ..crate::types::Conversation::default()
      };
      let key = format!("thread|{post_id}|Relevance|");
      assert!(
         store
            .answer::<crate::types::Conversation>(&key, Some(201), GoodFor::Post(post_id))
            .await
            .is_none()
      );
      store.keep_answer(&key, Some(201), &conv);
      counted(&store, &[name::ANSWERS_WRITTEN]).await;

      // Fresh hit within GoodFor::Post.
      let Some(KeptAnswer::Good(hit)) = store
         .answer::<crate::types::Conversation>(&key, Some(201), GoodFor::Post(post_id))
         .await
      else {
         return fail("kept conversation was not served as Good");
      };
      assert_eq!(hit.tweet.id, post_id);

      // Too old for GoodFor::Seconds(0) -> Old, which can be served when X fails
      // but not when X says the post is gone.
      let Some(KeptAnswer::Old(old)) = store
         .answer::<crate::types::Conversation>(&key, Some(201), GoodFor::Seconds(-1))
         .await
      else {
         return fail("expired conversation was not returned as Old");
      };
      assert!(
         store
            .answer_instead(Some(old.clone()), &Error::TweetNotFound("gone".into()))
            .is_none()
      );
      assert!(
         store
            .answer_instead(Some(old.clone()), &Error::RateLimited)
            .is_some()
      );

      // A closure that arrives during a refresh also blocks the stale fallback.
      inner.heard.say(201, Said::Closed, now_unix());
      assert!(
         store
            .answer_instead(Some(old), &Error::RateLimited)
            .is_none()
      );
      assert!(
         store
            .answer::<crate::types::Conversation>(&key, Some(201), GoodFor::Post(post_id))
            .await
            .is_none()
      );

      // fetch_answer serves fresh, stores on miss, and falls back to Old on X failure.
      let list = crate::types::List {
         id: "99".to_owned(),
         name: "Tech".to_owned(),
         ..crate::types::List::default()
      };
      let fetched = store
         .fetch_answer("list_meta|99", None, GoodFor::Seconds(3600), || async {
            Ok(list.clone())
         })
         .await
         .unwrap();
      assert_eq!(fetched.name, "Tech");
      counted(&store, &[name::ANSWERS_WRITTEN]).await;

      let served_again = store
         .fetch_answer::<crate::types::List, _, _>(
            "list_meta|99",
            None,
            GoodFor::Seconds(3600),
            || async { Err(Error::RateLimited) },
         )
         .await
         .unwrap();
      assert_eq!(served_again.name, "Tech");

      // Old answers partitions older than yesterday are dropped by tend().
      let ancient = now_unix() - 3 * DAY;
      let day = day_table(ancient);
      let ancient_table = day.name.replacen("first_pages_", "answers_", 1);
      checker
         .batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {ancient_table} PARTITION OF answers FOR VALUES FROM ({}) TO ({})",
            day.start, day.end
         ))
         .await
         .unwrap();
      assert!(inner.upkeep(now_unix()).await);
      let remaining: Vec<String> = checker
         .query(
            "SELECT child.relname FROM pg_inherits JOIN pg_class AS child ON child.oid = pg_inherits.inhrelid WHERE pg_inherits.inhparent = 'answers'::regclass",
            &[],
         )
         .await
         .unwrap()
         .into_iter()
         .map(|row| row.get(0))
         .collect();
      assert!(!remaining.contains(&ancient_table), "{remaining:?}");
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn old_threads_are_refreshed_and_only_full_copies_survive_a_failed_refresh() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_answers(&url, DAY).await;
      let key = "thread|420|Likes|";
      let good = GoodFor::Post(420);
      let mut page = crate::types::Conversation {
         tweet: post(210, 420, 360, 740, DAY),
         ..crate::types::Conversation::default()
      };
      page.tweet.stats.bookmarks = 110;
      page.tweet.stats.views = 184_854;
      page.replies.content.push(crate::types::Chain {
         content: vec![post(211, 421, 0, 0, DAY)],
         ..crate::types::Chain::default()
      });
      store.keep_answer(key, None, &page);
      counted(&store, &[name::ANSWERS_WRITTEN]).await;
      let refresh = |good| {
         store.fetch_answer::<crate::types::Conversation, _, _>(key, None, good, || {
            async { Err(Error::NoSessions) }
         })
      };
      let stale = refresh(GoodFor::Seconds(-1)).await.unwrap();
      assert_eq!(stale.replies.content[0].content[0].id, 421);
      assert_eq!(stale.tweet.stats.bookmarks, 110);

      // A previous build wrote both full and partial results with no revision.
      let mut legacy = serde_json::json!({"key":key, "owner":210, "value":page.row()});
      legacy["value"]["tweet"]["stats"]
         .as_object_mut()
         .unwrap()
         .remove("bookmarks");
      let body = squeeze_fast(&legacy).unwrap().body;
      checker
         .execute("UPDATE answers SET body = $1", &[&body])
         .await
         .unwrap();
      assert!(matches!(
         store
            .answer::<crate::types::Conversation>(key, None, good)
            .await,
         Some(KeptAnswer::Old(_))
      ));
      let old = refresh(good).await.unwrap();
      assert_eq!(old.tweet.stats.retweets, 740);
      assert_eq!(old.replies.content.len(), 1);

      legacy["value"]["replies"]["content"] = serde_json::json!([]);
      legacy["value"]["tweet"]["stats"] = serde_json::json!({"replies":344, "likes":3821});
      let body = squeeze_fast(&legacy).unwrap().body;
      checker
         .execute("UPDATE answers SET body = $1", &[&body])
         .await
         .unwrap();
      assert!(matches!(refresh(good).await, Err(Error::NoSessions)));
      assert!(matches!(
         refresh(GoodFor::Seconds(-1)).await,
         Err(Error::NoSessions)
      ));
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn one_answer_read_preserves_order_and_judges_each_copy_separately() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_answers(&url, HOUR).await;
      let inner = store.0.as_deref().unwrap();
      let a = "about|a|opaque";
      let b = "about|b";
      for (key, location) in [(a, "A"), (b, "B")] {
         let context = AccountContext {
            account_based_in: location.to_owned(),
            ..AccountContext::default()
         };
         store.keep_answer(key, None, &context);
         counted(&store, &[name::ANSWERS_WRITTEN]).await;
      }

      // Only the middle version has a readable envelope. The other two
      // exercise both the age predicate and LIMIT 1 *per key*.
      answers::tend(&checker, now_unix() - DAY).await.unwrap();
      checker
         .batch_execute(
            "INSERT INTO answers (kind, key, fetched, body)
             SELECT kind, key, fetched + delta, 'bad'::bytea FROM answers
             CROSS JOIN (VALUES (-60), (3600)) AS versions(delta)",
         )
         .await
         .unwrap();

      let good = GoodFor::Seconds(HOUR);
      let requests = [
         (b, None, good),
         ("absent", None, good),
         (a, None, good),
         (a, None, GoodFor::Seconds(-1)),
         (b, Some(209), good),
      ];
      let turn = inner.turn.load(Ordering::Relaxed);
      let mut hits = store.answers_batch::<AccountContext>(&requests).await;
      inner.heard.say(209, Said::Closed, now_unix());
      assert!(matches!(hits.next(), Some(Some(KeptAnswer::Good(c))) if c.account_based_in == "B"));
      assert!(matches!(hits.next(), Some(None)));
      assert!(matches!(hits.next(), Some(Some(KeptAnswer::Good(c))) if c.account_based_in == "A"));
      let old = hits.next().unwrap();
      assert!(matches!(old, Some(KeptAnswer::Old(_))));
      assert!(matches!(hits.next(), Some(None)));
      assert!(hits.next().is_none());
      let fallback = store
         .fetch_after_lookup(a, None, old, |_| true, || async { Err(Error::RateLimited) })
         .await
         .unwrap();
      assert_eq!(fallback.account_based_in, "A");
      assert_eq!(inner.turn.load(Ordering::Relaxed), turn + 1);
      let counts = inner.tally.take();
      assert_eq!(counts[name::OTHER_ASKED], 5);
      assert_eq!(counts[name::OTHER_SERVED], 2);
      assert_eq!(counts[name::OTHER_NO_COPY], 1);
      assert_eq!(counts[name::OTHER_TOO_OLD], 1);
      assert_eq!(counts[name::OTHER_CLOSED], 1);
      assert_eq!(counts[name::OTHER_INSTEAD], 1);
      assert!(!counts.contains_key(name::INVALID_BODY));

      // Give both hashes the same valid body. Only the matching opaque key
      // may use it, and neither may use it beyond the rolling retention limit.
      let keys = [(a, None, good), (b, None, good)];
      checker
         .batch_execute(
            "UPDATE answers SET body =
                (SELECT body FROM answers WHERE body <> 'bad'::bytea LIMIT 1)",
         )
         .await
         .unwrap();
      let hits = store.answers_batch::<AccountContext>(&keys).await;
      assert_eq!(hits.flatten().count(), 1);
      assert_eq!(inner.tally.take()[name::INVALID_BODY], 1);
      checker
         .execute("UPDATE answers SET fetched = fetched - $1", &[&(3 * HOUR)])
         .await
         .unwrap();
      let mut expired = store.answers_batch::<AccountContext>(&keys).await;
      assert!(expired.all(|hit| hit.is_none()));
      assert_eq!(inner.tally.take()[name::OTHER_NO_COPY], 2);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_hundred_blocked_keys_spend_one_lookup_budget() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_answers(&url, HOUR).await;
      let inner = store.0.as_deref().unwrap();
      let requests = (1..=100)
         .map(|id| (format!("tweet|{id}"), None, GoodFor::Post(id)))
         .collect::<Vec<_>>();
      checker
         .batch_execute("BEGIN; LOCK TABLE answers IN ACCESS EXCLUSIVE MODE")
         .await
         .unwrap();
      let turn = inner.turn.load(Ordering::Relaxed);
      let read = timeout(LOOKUP_PATIENCE * 4, store.answers_batch::<Tweet>(&requests)).await;
      // The backend itself must be free *before* we release the lock.
      let session = inner.readers[turn % READERS].session().unwrap();
      let ready = timeout(LOOKUP_PATIENCE, session.client.check_connection()).await;
      checker.batch_execute("ROLLBACK").await.unwrap();
      assert!(matches!(ready, Ok(Ok(()))));
      let misses = read
         .expect("the batch exceeded a single slow lookup")
         .filter(Option::is_none);
      assert_eq!(misses.count(), 100);
      assert_eq!(inner.turn.load(Ordering::Relaxed), turn + 1);
      let counts = inner.tally.take();
      assert_eq!(counts["store.lookup_failed.timeout"], 1);
      assert_eq!(counts[name::OTHER_ASKED], 100);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn abandoned_answer_reads_stay_isolated_until_postgres_drains() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_answers(&url, HOUR).await;
      let inner = store.0.as_deref().unwrap();
      let blocked = [0, 1].map(|i| inner.readers[i].session().unwrap());
      // Simulate two backends that outlive statement_timeout, without
      // corrupting an index or actually making PostgreSQL spin.
      for session in &blocked {
         session
            .client
            .batch_execute("SET statement_timeout = '10s'")
            .await
            .unwrap();
      }
      checker
         .batch_execute("BEGIN; LOCK TABLE answers IN ACCESS EXCLUSIVE MODE")
         .await
         .unwrap();
      let good = GoodFor::Seconds(HOUR);
      let requests = [("tweet|1", None, good), ("tweet|2", None, good)];
      let (miss, cancelled) = tokio::join!(
         store.answer::<Tweet>("tweet|3", None, good),
         timeout(LOOKUP_PATIENCE / 4, store.answers_batch::<Tweet>(&requests))
      );
      assert!(miss.is_none());
      assert!(cancelled.is_err());
      timeout(Duration::from_secs(2), async {
         while inner.stalled.answers.load(Ordering::Acquire) != 2 {
            sleep(Duration::from_millis(10)).await;
         }
      })
      .await
      .unwrap();

      // Neither kind of answer retries on a fresh reader. A profile can
      // still use the pool, even when the next reader in turn is stuck.
      inner.turn.store(0, Ordering::Relaxed);
      assert!(store.answer::<Tweet>("tweet|4", None, good).await.is_none());
      assert!(
         store
            .answers_batch::<Tweet>(&requests)
            .await
            .all(|row| row.is_none())
      );
      assert_eq!(inner.turn.load(Ordering::Relaxed), 0);
      assert!(inner.lookup(5, now_unix()).await.is_ok());
      let counts = inner.tally.take();
      assert_eq!(counts["store.lookup_failed.timeout"], 1);
      assert_eq!(counts["store.lookup_failed.stalled"], 2);

      checker.batch_execute("ROLLBACK").await.unwrap();
      timeout(Duration::from_secs(2), async {
         while blocked.iter().any(|s| s.busy.load(Ordering::Acquire)) {
            sleep(Duration::from_millis(10)).await;
         }
      })
      .await
      .unwrap();
      assert_eq!(inner.stalled.answers.load(Ordering::Acquire), 0);
      inner.turn.store(0, Ordering::Relaxed);
      assert!(store.answer::<Tweet>("tweet|5", None, good).await.is_none());
      assert!(!inner.tally.take().contains_key(name::LOOKUP_FAILED));
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_lookup_waits_for_a_taken_reader_but_not_for_long() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      emptied(&url).await;
      let store = opened_answers(&url, HOUR).await;
      let inner = store.0.as_deref().unwrap();
      let mut taken = Vec::new();
      while let Ok(reader) = inner.free_reader(Cache::Pages) {
         taken.push(reader);
      }
      assert_eq!(taken.len(), READERS);

      // None comes free: the request goes on to X, and is told why.
      assert!(matches!(
         inner.lookup(5, now_unix()).await,
         Err(ReadFailure::Unavailable)
      ));
      assert_eq!(inner.tally.take()["store.lookup_failed.busy"], 1);

      // Many more wait than there are readers, and one reader answers all.
      let waiting = (0..50).map(|id| inner.lookup(id, now_unix()));
      let give_back = |mut reader: Reader<'_>| {
         reader.finished = true;
         drop(reader);
      };
      let free_one = async {
         sleep(READER_PATIENCE / 10).await;
         give_back(taken.pop().unwrap());
      };
      let (found, ()) = tokio::join!(join_all(waiting), free_one);
      assert!(found.iter().all(Result::is_ok));
      assert!(!inner.tally.take().contains_key(name::LOOKUP_FAILED));
      taken.into_iter().for_each(give_back);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_failed_batch_still_shares_one_flight_and_its_negative_result() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      emptied(&url).await;
      let store = opened_answers(&url, HOUR).await;
      let inner = store.0.as_deref().unwrap();
      for reader in &inner.readers {
         reader.set(None);
      }
      let key = "tweet|902";
      let request = (key, None, GoodFor::Post(902));
      let requests = [request, request, request, ("unused", None, GoodFor::Post(903))];
      let mut hits = store.answers_batch::<Tweet>(&requests).await;
      let mut refresh = || {
         store.fetch_after_lookup(key, None, hits.next().unwrap(), |_| true, || async {
            tokio::task::yield_now().await;
            Err(Error::TweetNotFound("gone".to_owned()))
         })
      };
      let (first, follower) = tokio::join!(refresh(), refresh());
      for result in [first, follower, refresh().await] {
         assert!(matches!(result, Err(Error::TweetNotFound(_))));
      }
      let counts = inner.tally.take();
      assert_eq!(counts[name::LOOKUP_FAILED], 1);
      assert_eq!(counts["store.lookup_failed.offline"], 1);
      assert!(!counts.contains_key(name::OTHER_NO_COPY));
      assert_eq!(counts[name::OTHER_ASKED], 3);
      assert_eq!(counts[name::COALESCED], 1);
      assert_eq!(counts[name::NEG_SERVED], 1);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn a_pending_answer_is_readable_before_commit_and_still_checks_visibility() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_answers(&url, DAY).await;
      let inner = store.0.as_deref().unwrap();
      let key = "tweet|900";
      let good = GoodFor::Seconds(60);

      // Allow reads, but prevent the writer from finishing until we release it.
      checker
         .batch_execute("BEGIN; LOCK TABLE answers IN SHARE MODE")
         .await
         .unwrap();
      let first = store
         .fetch_answer(key, None, good, || async { Ok(post(208, 900, 0, 0, DAY)) })
         .await
         .unwrap();
      // The next caller can arrive before the packer has even started.
      let second = store
         .fetch_answer::<Tweet, _, _>(key, None, good, || {
            async { panic!("refetched an answer during compression") }
         })
         .await
         .unwrap();
      assert_eq!(first.id, second.id);
      counted(&store, &[name::OTHER_KEPT]).await;
      let hit = store
         .fetch_answer::<Tweet, _, _>(key, None, good, || {
            async { panic!("refetched an answer that was queued for writing") }
         })
         .await
         .unwrap();
      assert_eq!(hit.id, 900);
      assert_eq!(inner.tally.take()[name::PENDING_HIT], 1);

      let turn = inner.turn.load(Ordering::Relaxed);
      let queued = [(key, None, good); 2];
      let mut hits = store.answers_batch::<Tweet>(&queued).await;
      assert!(matches!(hits.next(), Some(Some(KeptAnswer::Good(t))) if t.id == 900));
      drop(hits);
      assert!(store.pending_answer::<Tweet>("missing", None, good).is_none());
      assert_eq!(inner.turn.load(Ordering::Relaxed), turn);
      assert_eq!(inner.tally.take()[name::PENDING_HIT], 1);

      // A second answer becomes visible after the SQL snapshot but before
      // the batch is consumed. Neither copy has committed yet.
      let mixed = [
         ("tweet|901", None, good),
         (key, None, good),
         ("missing", None, good),
      ];
      let mut hits = store.answers_batch::<Tweet>(&mixed).await;
      store.keep_answer("tweet|901", None, &post(209, 901, 0, 0, DAY));
      counted(&store, &[name::OTHER_KEPT]).await;
      assert!(matches!(hits.next(), Some(Some(KeptAnswer::Good(t))) if t.id == 901));
      assert!(matches!(hits.next(), Some(Some(KeptAnswer::Good(t))) if t.id == 900));
      assert!(matches!(hits.next(), Some(None)));
      assert_eq!(inner.turn.load(Ordering::Relaxed), turn + 1);
      assert_eq!(inner.tally.take()[name::PENDING_HIT], 2);

      inner.heard.say(208, Said::Closed, now_unix());
      assert!(store.answer::<Tweet>(key, None, good).await.is_none());
      assert_eq!(inner.tally.take()[name::OTHER_CLOSED], 1);
      checker.batch_execute("COMMIT").await.unwrap();
      counted(&store, &[name::ANSWERS_WRITTEN]).await;
      assert!(store.answer::<Tweet>(key, None, good).await.is_none());
      assert_eq!(inner.tally.take()[name::OTHER_CLOSED], 1);
   }

   #[tokio::test]
   #[ignore = "requires TEAPOT_STORE_TEST_DATABASE_URL, a Postgres database that may be emptied"]
   async fn disconnected_readers_are_skipped_and_stale_rows_are_checked_only_when_needed() {
      let Some(url) = scratch() else {
         return;
      };
      let _turn = TURN.lock().await;
      let checker = emptied(&url).await;
      let store = opened_answers(&url, HOUR).await;
      let inner = store.0.as_deref().unwrap();
      let key = "list_meta|8";
      let list = crate::types::List {
         id: "8".to_owned(),
         ..crate::types::List::default()
      };
      store.keep_answer(key, None, &list);
      counted(&store, &[name::ANSWERS_WRITTEN]).await;

      // A single disconnected reader must not turn its share of hits into misses.
      inner.readers[0].set(None);
      inner.turn.store(0, Ordering::Relaxed);
      assert!(matches!(
         store
            .answer::<crate::types::List>(key, None, GoodFor::Seconds(HOUR))
            .await,
         Some(KeptAnswer::Good(_))
      ));
      assert!(!inner.tally.take().contains_key(name::LOOKUP_FAILED));

      // A corrupt, stale body is never unpacked on the refresh path; if it
      // is actually needed as a fallback it still has to pass validation.
      checker
         .execute("UPDATE answers SET body = 'bad'::bytea", &[])
         .await
         .unwrap();
      let Some(KeptAnswer::Old(old)) = store
         .answer::<crate::types::List>(key, None, GoodFor::Seconds(-1))
         .await
      else {
         return fail("expected a deferred fallback");
      };
      assert!(!inner.tally.take().contains_key(name::INVALID_BODY));
      assert!(
         store
            .answer_instead(Some(old), &Error::TransientUpstream)
            .is_none()
      );
      assert_eq!(inner.tally.take()[name::INVALID_BODY], 1);

      // Only rows inside the rolling window qualify, even if the next day
      // has already been created or yesterday's table has not been dropped.
      let now = now_unix();
      let day = day_table(now - HOUR - 1);
      let table = day.name.replacen("first_pages_", "answers_", 1);
      checker
         .batch_execute(&format!(
            "CREATE TABLE IF NOT EXISTS {table} PARTITION OF answers FOR VALUES FROM ({}) TO ({})",
            day.start, day.end
         ))
         .await
         .unwrap();
      for fetched in [now - HOUR - 1, now + HOUR] {
         checker
            .execute("UPDATE answers SET fetched = $1", &[&fetched])
            .await
            .unwrap();
         assert!(
            store
               .answer::<crate::types::List>(key, None, GoodFor::Seconds(-1))
               .await
               .is_none()
         );
      }
      assert_eq!(inner.tally.take()[name::OTHER_NO_COPY], 2);
   }
}
