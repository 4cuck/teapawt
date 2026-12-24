//! Username and numeric id, in Postgres.
//!
//! `UserTweets` needs that id. Without it, the profile waits for
//! `UserByScreenName` to finish and only then asks for the posts. The id does
//! not change when the account posts, so the row is not a copy of the page.
//!
//! The table is the directory, and a name is read from its own row when it is
//! asked for: about 0.2 ms by primary key. Only the names used last are held
//! in memory as well. The whole table used to be. At 191 million rows that
//! was 19 GB of this process, and three and a half minutes of reading at
//! every start, to save a read that costs a thousandth of the call to X it
//! goes before. Most names are asked for once a day.

use std::{
   collections::HashMap,
   env,
   hash::{
      BuildHasher as _,
      Hasher as _,
      RandomState,
   },
   iter,
   mem::take,
   num::NonZeroUsize,
   slice,
   sync::{
      Arc,
      Mutex,
      MutexGuard,
      OnceLock,
      PoisonError,
      RwLock,
      atomic::{
         AtomicUsize,
         Ordering,
      },
   },
   time::Duration,
};

use lru::LruCache;
use tokio::{
   sync::{
      Semaphore,
      mpsc,
   },
   task::JoinHandle,
   time::{
      sleep,
      timeout,
   },
};
use tokio_postgres::{
   Client,
   NoTls,
   Statement,
};

use super::repair::{
   Probe,
   Repairs,
   describe,
};

const DEFAULT_URL: &str = "host=/var/run/postgresql user=teapot dbname=teapot";

/// Where the table is, when [`load`] was told. It is kept beside the page
/// store when there is one: both are copies of what X says, on the volume
/// set aside for that, and off the cluster the accounts are in.
static URL: OnceLock<String> = OnceLock::new();

/// The table's database: the one [`load`] was given, else the one the
/// accounts are in.
fn url() -> String {
   URL.get().cloned().unwrap_or_else(|| {
      env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap_or_else(|_| DEFAULT_URL.to_owned())
   })
}

/// A name is learned again each time it drops out of memory and is seen, and
/// nearly always its row says the same already. That row is left as it is:
/// `DO UPDATE` alone would write a new version of it every time.
const UPSERT: &str = "\
INSERT INTO user_ids (username, id)
SELECT new.username, new.id FROM unnest($1::text[], $2::text[]) AS new (username, id)
WHERE NOT EXISTS (
   SELECT FROM user_ids AS held WHERE held.username = new.username AND held.id = new.id
)
ON CONFLICT (username) DO UPDATE SET id = EXCLUDED.id";
/// Names in one such statement. A page of followers alone brings dozens, and
/// one at a time they could come faster than they are stored.
const NAMES_AT_ONCE: usize = 256;

const SELECT_ONE: &str = "SELECT id FROM user_ids WHERE username = $1";

/// How long one attempt to reopen the connection may take.
const REOPEN_PATIENCE: Duration = Duration::from_secs(5);
/// The wait before retrying names the server did not store. It doubles after a
/// failure, up to [`REOPEN_WAIT_MAX`]: recovery from a crashed backend takes a
/// few seconds, and a server down for longer is then asked that often.
const REOPEN_WAIT: Duration = Duration::from_secs(1);
const REOPEN_WAIT_MAX: Duration = Duration::from_secs(5);

/// A read by primary key answers in a fraction of a millisecond. One that
/// has not answered by now is given up on, and the profile takes the path it
/// would have taken without the row. That path costs one `UserByScreenName`,
/// about 95 ms, so giving up much sooner than that would gain nothing.
const ROW_PATIENCE: Duration = Duration::from_millis(100);
/// Where the server gives up on such a read itself, so that one stuck on the
/// disk does not hold up those queued behind it.
const ROW_TIMEOUT_MS: u32 = 200;
/// Connections that read single rows.
const ROW_READERS: usize = 4;
/// Reads under way at once over all of them, some 15 ms of work. Past that
/// the disk is stuck, and a name is not read at all: a request looks up to
/// three names, and must not wait out [`ROW_PATIENCE`] for each. A read given
/// up on still counts until the server has answered it.
const ROWS_AT_ONCE: usize = 256;

/// A lock for each, so that names seldom wait for one another.
const SHARDS: usize = 64;
const SHARDS_U64: u64 = SHARDS as u64;
/// Names held in memory, about 100 bytes each.
const NAMES_HELD: usize = 1 << 20;
/// Ids held for the way back, which only links by id ask for.
const IDS_HELD: usize = 1 << 17;

type Names = LruCache<Box<str>, u64>;
type Ids = LruCache<u64, Box<str>>;

/// The names used last. One that is not here may still be in the table.
struct Directory {
   by_name: Vec<Mutex<Names>>,
   by_id:   Vec<Mutex<Ids>>,
}

/// One shard's part of `held`.
const fn share(held: usize) -> NonZeroUsize {
   NonZeroUsize::new(held / SHARDS).expect("every shard holds something")
}

fn directory() -> &'static Directory {
   static IDS: OnceLock<Directory> = OnceLock::new();
   IDS.get_or_init(|| {
      Directory {
         by_name: iter::repeat_with(|| Mutex::new(Names::new(share(NAMES_HELD))))
            .take(SHARDS)
            .collect(),
         by_id:   iter::repeat_with(|| Mutex::new(Ids::new(share(IDS_HELD))))
            .take(SHARDS)
            .collect(),
      }
   })
}

fn sender() -> &'static OnceLock<mpsc::UnboundedSender<(String, String)>> {
   static TX: OnceLock<mpsc::UnboundedSender<(String, String)>> = OnceLock::new();
   &TX
}

/// A connection single rows are read on, and the read prepared on it.
struct RowReader {
   client:  Client,
   select:  Statement,
   repairs: Repairs,
}

struct RowReaders {
   /// Empty while its connection is closed.
   links: [RwLock<Option<Arc<RowReader>>>; ROW_READERS],
   /// Which connection the next read goes to.
   turn:  AtomicUsize,
   room:  Arc<Semaphore>,
}

impl RowReaders {
   fn next(&self) -> Option<Arc<RowReader>> {
      let turn = self.turn.fetch_add(1, Ordering::Relaxed);
      (0..ROW_READERS).find_map(|step| {
         self.links[(turn + step) % ROW_READERS]
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .filter(|reader| !reader.client.is_closed())
      })
   }
}

fn row_readers() -> &'static RowReaders {
   static READERS: OnceLock<RowReaders> = OnceLock::new();
   READERS.get_or_init(|| {
      RowReaders {
         links: Default::default(),
         turn:  AtomicUsize::new(0),
         room:  Arc::new(Semaphore::new(ROWS_AT_ONCE)),
      }
   })
}

fn name_shard(name: &str) -> usize {
   static SEED: OnceLock<RandomState> = OnceLock::new();
   let mut hasher = SEED.get_or_init(RandomState::new).build_hasher();
   hasher.write(name.as_bytes());
   usize::try_from(hasher.finish() % SHARDS_U64).unwrap_or_default()
}

/// Snowflake ids end in a per-millisecond sequence that is mostly zero, so
/// the low bits alone would pile ids into a few shards.
fn id_shard(id: u64) -> usize {
   usize::try_from((id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 58) % SHARDS_U64).unwrap_or_default()
}

fn names(name: &str) -> MutexGuard<'static, Names> {
   directory().by_name[name_shard(name)]
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
}

fn ids(id: u64) -> MutexGuard<'static, Ids> {
   directory().by_id[id_shard(id)]
      .lock()
      .unwrap_or_else(PoisonError::into_inner)
}

/// The id of `username` if it is in memory. `None` says nothing about the
/// table: see [`find`].
pub fn get(username: &str) -> Option<String> {
   let key = username.to_lowercase();
   names(&key).get(&*key).map(u64::to_string)
}

/// The name last seen with `id`, if it is in memory. The table has no index
/// that way round, and the few who ask can ask X.
pub fn username_for(id: &str) -> Option<String> {
   let id = id.parse::<u64>().ok()?;
   ids(id).get(&id).map(ToString::to_string)
}

/// The id of `username`, from memory or from its row. `None` when it is not
/// stored, or when the database does not say in time.
pub async fn find(username: &str) -> Option<String> {
   if let Some(id) = get(username) {
      return Some(id);
   }
   let key = username.to_lowercase();
   let id = timeout(ROW_PATIENCE, read_row(&key)).await.ok()??;
   file_row(&key, id);
   Some(id.to_string())
}

async fn read_row(key: &str) -> Option<u64> {
   let readers = row_readers();
   let reader = readers.next()?;
   let room = Arc::clone(&readers.room).try_acquire_owned().ok()?;
   let name = key.to_owned();
   // On a task of its own: a read whose caller has gone holds its room until
   // the server is done with it.
   tokio::spawn(async move {
      let row = reader
         .client
         .query_opt(&reader.select, &[&name])
         .await
         .inspect_err(|err| {
            reader.repairs.read_error(Probe::Ids, err);
         });
      drop(room);
      cached_id(&name, row.ok()??.try_get(0).ok()?, &reader.repairs)
   })
   .await
   .ok()?
}

/// Only a readable, malformed mapping is grounds for eviction. A timeout
/// or a column type error says nothing about the contents of the row.
fn cached_id(name: &str, id: &str, repairs: &Repairs) -> Option<u64> {
   if !name.is_empty()
      && let Ok(numeric) = id.parse::<u64>()
   {
      return Some(numeric);
   }
   repairs.invalid_id(name, id);
   None
}

/// Hold a row that was read. A name learned from X while it was being read is
/// newer than the row and stays.
fn file_row(key: &str, id: u64) {
   {
      let mut names = names(key);
      if names.contains(key) {
         return;
      }
      names.put(key.into(), id);
   }
   let mut ids = ids(id);
   if !ids.contains(&id) {
      ids.put(id, key.into());
   }
}

pub fn remember(username: &str, id: &str) {
   let Ok(numeric) = id.parse::<u64>() else {
      return;
   };
   if username.is_empty() {
      return;
   }
   let key = username.to_lowercase();
   let previous = {
      let mut names = names(&key);
      if names.get(&*key) == Some(&numeric) {
         return;
      }
      names.put(key.as_str().into(), numeric)
   };
   // The name moved to another account; its old id no longer leads here.
   if let Some(old) = previous {
      let mut ids = ids(old);
      if ids.peek(&old).is_some_and(|name| **name == *key) {
         ids.pop(&old);
      }
   }
   ids(numeric).put(numeric, key.as_str().into());
   if let Some(tx) = sender().get() {
      let _ = tx.send((key, id.to_owned()));
   }
}

/// Open the directory: connections to read names on, and one to write new
/// ones on. Runs beside the server. A name asked for before it is done is
/// taken for one that is not stored.
///
/// `database` is where the table is, when it is not in the accounts'
/// database.
pub async fn open(database: Option<String>) {
   if let Some(database) = database {
      let _ = URL.set(database);
   }
   let Some(client) = connect().await else {
      return;
   };
   let (tx, rx) = mpsc::unbounded_channel();
   let _ = sender().set(tx);
   let (repairs, worker) = Repairs::queue(url());
   for link in &row_readers().links {
      tokio::spawn(keep_row_reader(link, repairs.clone()));
   }
   tokio::spawn(worker);
   tokio::spawn(write_new_ids(client, rx, repairs));
}

/// Open `link`'s connection, and open it again each time Postgres closes it.
async fn keep_row_reader(link: &'static RwLock<Option<Arc<RowReader>>>, repairs: Repairs) -> ! {
   let hold = |reader| *link.write().unwrap_or_else(PoisonError::into_inner) = reader;
   let mut wait = REOPEN_WAIT;
   loop {
      match open_row_reader(repairs.clone()).await {
         Ok((reader, driver)) => {
            hold(Some(Arc::new(reader)));
            wait = REOPEN_WAIT;
            let _ = driver.await;
            hold(None);
            tracing::warn!("postgres user-id row connection closed; opening another");
         },
         // Once for each time the server goes away, not at every try.
         Err(err) if wait == REOPEN_WAIT => {
            tracing::warn!("postgres user-id row connection not opened: {err}");
         },
         Err(_) => {},
      }
      sleep(wait).await;
      wait = (wait * 2).min(REOPEN_WAIT_MAX);
   }
}

async fn open_row_reader(repairs: Repairs) -> Result<(RowReader, JoinHandle<()>), String> {
   timeout(REOPEN_PATIENCE, async {
      let (client, connection) = tokio_postgres::connect(&url(), NoTls).await?;
      // A connection answers nothing until it is driven.
      let driver = tokio::spawn(async move {
         let _ = connection.await;
      });
      client
         .batch_execute(&format!("SET statement_timeout = {ROW_TIMEOUT_MS}"))
         .await?;
      let select = client.prepare(SELECT_ONE).await?;
      Ok::<_, tokio_postgres::Error>((
         RowReader {
            client,
            select,
            repairs,
         },
         driver,
      ))
   })
   .await
   .map_err(|_| "no answer".to_owned())?
   .map_err(|err| describe(&err))
}

/// The table's connection, with the table created if it was not there.
async fn connect() -> Option<tokio_postgres::Client> {
   let url = url();
   let (client, connection) = match tokio_postgres::connect(&url, NoTls).await {
      Ok(connected) => connected,
      Err(err) => {
         tracing::warn!("user ids staying in this process only: {}", describe(&err));
         return None;
      },
   };
   tokio::spawn(async move {
      if let Err(err) = connection.await {
         tracing::warn!("postgres user-id connection closed: {err}");
      }
   });
   if let Err(err) = client
      .batch_execute(
         "CREATE TABLE IF NOT EXISTS user_ids (
            username text PRIMARY KEY,
            id text NOT NULL
         )",
      )
      .await
   {
      tracing::warn!("user id table was not created: {}", describe(&err));
      return None;
   }
   Some(client)
}

/// The connection new ids are written on, and the upsert prepared on it. A
/// statement belongs to the connection that prepared it, so a fresh connection
/// replaces both.
struct IdWriter {
   client: Client,
   upsert: Statement,
}

impl IdWriter {
   async fn prepare(client: Client) -> Result<Self, tokio_postgres::Error> {
      let upsert = client.prepare(UPSERT).await?;
      Ok(Self { client, upsert })
   }

   /// A new connection, if the server is giving any out.
   async fn reopen() -> Option<Self> {
      let url = url();
      let opened = timeout(REOPEN_PATIENCE, async {
         let (client, connection) = tokio_postgres::connect(&url, NoTls).await?;
         tokio::spawn(async move {
            if let Err(err) = connection.await {
               tracing::warn!("postgres user-id connection closed: {err}");
            }
         });
         Self::prepare(client).await
      })
      .await;
      match opened {
         Ok(Ok(writer)) => {
            tracing::info!("postgres user-id connection reopened");
            Some(writer)
         },
         Ok(Err(err)) => {
            tracing::warn!(
               "postgres user-id connection not reopened: {}",
               describe(&err)
            );
            None
         },
         Err(_) => {
            tracing::warn!("postgres user-id connection not reopened: no answer");
            None
         },
      }
   }

   /// Store every pending name. `false` when the connection closed first: the
   /// names it was on, and the names not sent yet, stay pending.
   async fn store(&self, pending: &mut HashMap<String, String>, repairs: &Repairs) -> bool {
      let mut names = take(pending).into_iter();
      loop {
         let batch = names.by_ref().take(NAMES_AT_ONCE).collect::<Vec<_>>();
         if batch.is_empty() {
            return true;
         }
         // One name the server refuses fails the whole statement. The others
         // are not to be lost with it.
         if self.upsert(&batch).await.is_err() && !self.store_each(&batch, repairs).await {
            pending.extend(batch);
            pending.extend(names);
            return false;
         }
      }
   }

   async fn upsert(&self, names: &[(String, String)]) -> Result<u64, tokio_postgres::Error> {
      let (usernames, ids): (Vec<&str>, Vec<&str>) = names
         .iter()
         .map(|(username, id)| (username.as_str(), id.as_str()))
         .unzip();
      self.client.execute(&self.upsert, &[&usernames, &ids]).await
   }

   /// Store `names` one by one. `false` when the connection has closed. A name
   /// the server refused because of physical damage goes to the repair worker.
   /// Other refusals are dropped, or the same error would repeat forever.
   async fn store_each(&self, names: &[(String, String)], repairs: &Repairs) -> bool {
      for name in names {
         if let Err(err) = self.upsert(slice::from_ref(name)).await {
            if self.client.is_closed() {
               return false;
            }
            let (username, id) = name;
            if !repairs.retry_id(&err, username, id) {
               tracing::warn!(username, "user id was not stored: {}", describe(&err));
            }
         }
      }
      true
   }
}

/// Keep every name the server has not stored yet.
///
/// PostgreSQL closes every session when it restarts, and when it recovers
/// from one crashed backend. The writer used to keep the closed client: after
/// one such recovery every new id was logged and forgotten, until this
/// process was restarted as well.
async fn write_new_ids(
   client: Client,
   mut rx: mpsc::UnboundedReceiver<(String, String)>,
   repairs: Repairs,
) {
   let mut writer = match IdWriter::prepare(client).await {
      Ok(writer) => Some(writer),
      Err(err) => {
         tracing::warn!("user id writer not prepared: {}", describe(&err));
         None
      },
   };
   // One row per name: a handle learned twice in one batch keeps the later id.
   let mut pending: HashMap<String, String> = HashMap::new();
   // The last batch did not reach the server.
   let mut unsent = false;
   let mut wait = REOPEN_WAIT;
   loop {
      if pending.is_empty() {
         let Some((username, id)) = rx.recv().await else {
            break;
         };
         pending.insert(username, id);
      } else if unsent {
         // The server has just closed its sessions, or is still down. Sending
         // again immediately would reconnect without pause.
         sleep(wait).await;
      }
      while let Ok((username, id)) = rx.try_recv() {
         pending.insert(username, id);
      }
      let closed = rx.is_closed();
      if writer
         .as_ref()
         .is_none_or(|current| current.client.is_closed())
      {
         writer = IdWriter::reopen().await;
      }
      let sent = if let Some(ref current) = writer {
         current.store(&mut pending, &repairs).await
      } else {
         false
      };
      if sent {
         unsent = false;
         wait = REOPEN_WAIT;
      } else {
         unsent = true;
         wait = (wait * 2).min(REOPEN_WAIT_MAX);
      }
      if closed {
         break;
      }
   }
}

#[cfg(test)]
mod tests {
   use std::{
      collections::HashMap,
      time::{
         Duration,
         Instant,
      },
   };

   use tokio::{
      sync::mpsc,
      time::{
         sleep,
         timeout,
      },
   };
   use tokio_postgres::{
      Client,
      NoTls,
   };

   use super::{
      IdWriter,
      NAMES_AT_ONCE,
      ROW_PATIENCE,
      ROWS_AT_ONCE,
      Repairs,
      SHARDS,
      connect,
      file_row,
      find,
      get,
      id_shard,
      keep_row_reader,
      remember,
      row_readers,
      username_for,
      write_new_ids,
   };
   use crate::cache::repair::tests::{
      TURN,
      damage,
      isolated_url,
   };

   /// Open the connections single rows are read on, on this test's runtime.
   async fn reading(repairs: &Repairs) {
      let links = &row_readers().links;
      for link in links {
         tokio::spawn(keep_row_reader(link, repairs.clone()));
      }
      let open = || {
         links.iter().all(|link| {
            let reader = link.read().unwrap();
            reader.as_ref().is_some_and(|open| !open.client.is_closed())
         })
      };
      for _ in 0..400 {
         if open() {
            return;
         }
         sleep(Duration::from_millis(25)).await;
      }
      assert!(open(), "the row connections did not open");
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn a_name_is_read_from_its_own_row_and_then_held() {
      let _turn = TURN.lock().await;
      let client = connect().await.unwrap();
      client
         .batch_execute("TRUNCATE user_ids; INSERT INTO user_ids VALUES ('rowread', '7101')")
         .await
         .unwrap();
      let (repairs, worker) = Repairs::queue(isolated_url());
      tokio::spawn(worker);
      reading(&repairs).await;

      assert_eq!(get("RowRead"), None);
      assert_eq!(find("RowRead").await.as_deref(), Some("7101"));
      assert_eq!(username_for("7101").as_deref(), Some("rowread"));
      assert_eq!(find("NotInTheTable").await, None);

      // With as many reads under way as there may be, one more is not made
      // and not waited for.
      let room = u32::try_from(ROWS_AT_ONCE).unwrap();
      let stuck = row_readers().room.acquire_many(room).await.unwrap();
      client
         .batch_execute("INSERT INTO user_ids VALUES ('laterrow', '7102')")
         .await
         .unwrap();
      let asked = Instant::now();
      assert_eq!(find("LaterRow").await, None);
      assert!(asked.elapsed() < ROW_PATIENCE / 2);
      drop(stuck);
      assert_eq!(find("LaterRow").await.as_deref(), Some("7102"));

      // Held: the row is not read again.
      client.batch_execute("TRUNCATE user_ids").await.unwrap();
      assert_eq!(find("rowread").await.as_deref(), Some("7101"));
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn a_name_learned_again_does_not_rewrite_its_row() {
      let _turn = TURN.lock().await;
      let client = connect().await.unwrap();
      client
         .batch_execute("TRUNCATE user_ids; INSERT INTO user_ids VALUES ('again', '1')")
         .await
         .unwrap();
      let row = async || {
         let row = client
            .query_one(
               "SELECT id, xmin::text, xmax::text FROM user_ids WHERE username = 'again'",
               &[],
            )
            .await
            .unwrap();
         [0, 1, 2].map(|column| row.get::<_, String>(column))
      };
      let writer = IdWriter::prepare(connect().await.unwrap()).await.unwrap();
      let (repairs, _worker) = Repairs::queue(isolated_url());
      let learn = async |id: &str| {
         let mut pending = HashMap::from([("again".to_owned(), id.to_owned())]);
         assert!(writer.store(&mut pending, &repairs).await);
      };

      let before = row().await;
      learn("1").await;
      assert_eq!(row().await, before, "neither written nor locked");
      learn("2").await;
      assert_eq!(row().await[0], "2", "a handle another account has taken");
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn many_names_are_stored_at_once_and_one_refused_costs_only_itself() {
      let _turn = TURN.lock().await;
      let client = connect().await.unwrap();
      client
         .batch_execute("TRUNCATE user_ids; INSERT INTO user_ids VALUES ('many7', 'old')")
         .await
         .unwrap();
      let writer = IdWriter::prepare(connect().await.unwrap()).await.unwrap();
      let (repairs, _worker) = Repairs::queue(isolated_url());
      let last = NAMES_AT_ONCE * 2 + 3;
      let mut pending = (1..=last)
         .map(|n| (format!("many{n}"), n.to_string()))
         .collect::<HashMap<_, _>>();
      // Text the server does not take, in a batch with names it does.
      pending.insert("refused\0".to_owned(), "1".to_owned());
      assert!(writer.store(&mut pending, &repairs).await);
      assert!(pending.is_empty());

      let row = client
         .query_one(
            "SELECT count(*), count(*) FILTER (WHERE username = 'many' || id) FROM user_ids",
            &[],
         )
         .await
         .unwrap();
      let stored = i64::try_from(last).unwrap();
      assert_eq!(
         (row.get::<_, i64>(0), row.get::<_, i64>(1)),
         (stored, stored)
      );
   }

   #[tokio::test]
   #[ignore = "requires a disposable local checksummed PostgreSQL 18 cluster"]
   async fn a_failed_upsert_rebuilds_the_bad_index_and_retries_the_name() {
      let _turn = TURN.lock().await;
      let url = isolated_url();
      let client = connect().await.unwrap();
      client
         .batch_execute("TRUNCATE user_ids; INSERT INTO user_ids VALUES ('existing', '42')")
         .await
         .unwrap();
      let path = || client.query_one("SELECT pg_relation_filepath('user_ids_pkey')", &[]);
      let original: String = path().await.unwrap().get(0);
      damage(&client, "user_ids_pkey", 0).await;
      let writer = IdWriter::prepare(connect().await.unwrap()).await.unwrap();
      let (repairs, worker) = Repairs::queue(url);
      let mut pending = HashMap::from([("newname".to_owned(), "43".to_owned())]);
      assert!(writer.store(&mut pending, &repairs).await);
      drop(repairs);
      worker.await;
      assert_ne!(original, path().await.unwrap().get::<_, &str>(0));
      let rows = client
         .query("SELECT id FROM user_ids ORDER BY id", &[])
         .await
         .unwrap();
      assert_eq!(
         rows
            .iter()
            .map(|row| row.get::<_, &str>(0))
            .collect::<Vec<_>>(),
         ["42", "43"]
      );
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn malformed_ids_are_evicted_unless_already_replaced() {
      let _turn = TURN.lock().await;
      let client = connect().await.unwrap();
      client
         .batch_execute(
            "TRUNCATE user_ids;
             INSERT INTO user_ids VALUES ('broken', 'no'), ('fresh', 'bad'), ('sound', '42')",
         )
         .await
         .unwrap();
      let (repairs, worker) = Repairs::queue(isolated_url());
      reading(&repairs).await;
      assert_eq!(find("broken").await, None);
      assert_eq!(find("fresh").await, None);
      assert_eq!(find("sound").await.as_deref(), Some("42"));
      client
         .execute("UPDATE user_ids SET id = '43' WHERE username = 'fresh'", &[
         ])
         .await
         .unwrap();
      tokio::spawn(worker);

      let mut left = Vec::new();
      for _ in 0..200 {
         left = client
            .query("SELECT id FROM user_ids ORDER BY id", &[])
            .await
            .unwrap()
            .iter()
            .map(|row| row.get::<_, String>(0))
            .collect();
         if left.len() == 2 {
            break;
         }
         sleep(Duration::from_millis(25)).await;
      }
      assert_eq!(left, ["42", "43"]);
   }

   #[test]
   fn an_id_is_found_again_without_storing_posts() {
      remember("IdMapProbe", "99");
      assert_eq!(get("idmapprobe").as_deref(), Some("99"));
      assert_eq!(username_for("99").as_deref(), Some("idmapprobe"));
      remember("NotAnId", "abc");
      assert_eq!(get("notanid"), None);
   }

   #[test]
   fn a_handle_taken_by_another_account_leaves_its_old_id() {
      remember("PassedOn", "7001");
      remember("passedon", "7002");
      assert_eq!(get("PassedOn").as_deref(), Some("7002"));
      assert_eq!(username_for("7002").as_deref(), Some("passedon"));
      assert_eq!(username_for("7001"), None);
   }

   #[test]
   fn a_row_is_held_and_does_not_undo_a_newer_name() {
      file_row("rowahead", 6001);
      assert_eq!(get("RowAhead").as_deref(), Some("6001"));
      assert_eq!(username_for("6001").as_deref(), Some("rowahead"));

      // X has since said the handle belongs to another account.
      remember("RowMoved", "6003");
      file_row("rowmoved", 6002);
      assert_eq!(get("rowmoved").as_deref(), Some("6003"));
      assert_eq!(username_for("6002"), None);
   }

   #[tokio::test]
   async fn a_name_is_not_found_while_no_connection_is_open() {
      assert_eq!(find("NeverStoredAnywhere").await, None);
   }

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
   async fn a_closed_connection_is_reopened_and_the_id_is_stored() {
      let _turn = TURN.lock().await;
      let url = isolated_url();
      let client = connect().await.unwrap();
      let (tx, rx) = mpsc::unbounded_channel();
      let (repairs, worker) = Repairs::queue(url.clone());
      tokio::spawn(worker);
      tokio::spawn(write_new_ids(client, rx, repairs));
      let (checker, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
      tokio::spawn(connection);
      let writer = other_backend(&checker).await;

      tx.send(("reopenprobe".to_owned(), "1".to_owned())).unwrap();
      stored(&checker, "1").await;

      checker
         .batch_execute(&format!("SELECT pg_terminate_backend({writer})"))
         .await
         .unwrap();
      gone(&checker, writer).await;
      tx.send(("reopenprobe".to_owned(), "2".to_owned())).unwrap();
      stored(&checker, "2").await;
   }

   /// The id currently stored for `reopenprobe`, once it is `want`.
   async fn stored(checker: &Client, want: &str) {
      let found = timeout(Duration::from_secs(20), async {
         loop {
            let id = checker
               .query_opt("SELECT id FROM user_ids WHERE username = 'reopenprobe'", &[
               ])
               .await
               .ok()
               .flatten()
               .and_then(|row| row.try_get::<_, String>(0).ok());
            if id.as_deref() == Some(want) {
               break;
            }
            sleep(Duration::from_millis(50)).await;
         }
      })
      .await;
      assert!(found.is_ok(), "user id was not {want} within 20s");
   }

   async fn other_backend(checker: &Client) -> i32 {
      let rows = checker
         .query(
            "SELECT pid FROM pg_stat_activity WHERE backend_type = 'client backend' AND pid <> \
             pg_backend_pid()",
            &[],
         )
         .await
         .unwrap();
      assert_eq!(rows.len(), 1, "expected the writer connection alone");
      rows[0].get(0)
   }

   /// `pg_terminate_backend` has been carried out: that session is gone, and
   /// this connection, which was not the one terminated, still answers.
   async fn gone(checker: &Client, pid: i32) {
      let found = timeout(Duration::from_secs(5), async {
         loop {
            if let Ok(gone) = checker
               .query_opt("SELECT 1 FROM pg_stat_activity WHERE pid = $1", &[&pid])
               .await
               && gone.is_none()
            {
               break;
            }
            sleep(Duration::from_millis(20)).await;
         }
      })
      .await;
      assert!(found.is_ok(), "terminated backend {pid} was still running");
   }

   #[test]
   fn snowflake_ids_spread_over_every_shard() {
      // Ids minted a millisecond apart, each with a zero sequence.
      let base = 441_000_000_000_u64 << 22;
      let mut used = [false; SHARDS];
      for step in 0..4096_u64 {
         used[id_shard(base + (step << 22))] = true;
      }
      assert!(used.iter().all(|&shard| shard), "{used:?}");
   }
}
