//! Username and numeric id, in Postgres.
//!
//! `UserTweets` needs that id. Without it, the profile waits for
//! `UserByScreenName` to finish and only then asks for the posts. The id does
//! not change when the account posts, so the row is not a copy of the page.
//! The maps are the working copy of the table. There is no size cap: Postgres
//! is what remembers them across a restart.
//!
//! The table runs to tens of millions of rows. Reading it takes about 40
//! seconds, and the server answers meanwhile. A name asked for in that time
//! is read from its own row instead of waiting for the whole table: left to
//! the slower path, every profile opened after a restart took one
//! `UserByScreenName` longer, about 95 ms, until the last row was in. Each map
//! is split into shards behind their own locks: one map that size stops every
//! reader for seconds whenever it doubles.

use std::{
   collections::HashMap,
   env,
   future::poll_fn,
   hash::{
      BuildHasher as _,
      Hasher as _,
      RandomState,
   },
   iter,
   mem::take,
   pin::pin,
   sync::{
      Arc,
      OnceLock,
      RwLock,
   },
   time::{
      Duration,
      Instant,
   },
};

use futures_core::Stream as _;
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
   Statement,
};

use super::repair::{
   Probe,
   Repairs,
   describe,
   id_block,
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

/// Blocks of the table a load may step over before it gives up. One damaged
/// block costs the hundred or so names on it. Without stepping over it, it
/// cost every name after it: ten million of them, the day one bit of one
/// cached block was wrong.
const DAMAGED_BLOCKS_STEPPED_OVER: usize = 64;

const UPSERT: &str = "\
INSERT INTO user_ids (username, id) VALUES ($1, $2) ON CONFLICT (username) DO UPDATE SET id = \
                      EXCLUDED.id";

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
/// would have taken without the row.
const ROW_PATIENCE: Duration = Duration::from_millis(25);

/// A shard resizes alone, holding up only the names that hash to it.
const SHARDS: usize = 64;
const SHARDS_U64: u64 = SHARDS as u64;

type Names = HashMap<Box<str>, u64>;
type Ids = HashMap<u64, Box<str>>;

struct Directory {
   by_name: Vec<RwLock<Names>>,
   by_id:   Vec<RwLock<Ids>>,
}

fn directory() -> &'static Directory {
   static IDS: OnceLock<Directory> = OnceLock::new();
   IDS.get_or_init(|| {
      Directory {
         by_name: iter::repeat_with(RwLock::default).take(SHARDS).collect(),
         by_id:   iter::repeat_with(RwLock::default).take(SHARDS).collect(),
      }
   })
}

fn sender() -> &'static OnceLock<mpsc::UnboundedSender<(String, String)>> {
   static TX: OnceLock<mpsc::UnboundedSender<(String, String)>> = OnceLock::new();
   &TX
}

/// A connection of its own for single rows. The one reading the table is
/// busy with that until the last row.
struct RowReader {
   client:  Client,
   select:  Statement,
   repairs: Repairs,
}

/// Set only while the table is being read. Once the maps hold every row, a
/// name they do not have is not in the table either.
fn row_reader() -> &'static RwLock<Option<Arc<RowReader>>> {
   static READER: RwLock<Option<Arc<RowReader>>> = RwLock::new(None);
   &READER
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

pub fn get(username: &str) -> Option<String> {
   let key = username.to_lowercase();
   let names = directory().by_name[name_shard(&key)].read().ok()?;
   names.get(key.as_str()).map(u64::to_string)
}

pub fn username_for(id: &str) -> Option<String> {
   let id = id.parse::<u64>().ok()?;
   let ids = directory().by_id[id_shard(id)].read().ok()?;
   ids.get(&id).map(ToString::to_string)
}

/// The id stored for `username`, read from its own row while the table is
/// still loading. `None` once it has loaded: [`get`] is the whole answer then.
pub async fn from_table(username: &str) -> Option<String> {
   let reader = row_reader().read().ok()?.clone()?;
   let key = username.to_lowercase();
   let row = timeout(
      ROW_PATIENCE,
      reader.client.query_opt(&reader.select, &[&key]),
   )
   .await
   .ok()?
   .inspect_err(|err| {
      reader.repairs.read_error(Probe::Ids, err);
   })
   .ok()??;
   let id = cached_id(&key, row.try_get(0).ok()?, &reader.repairs)?;
   file_row(&key, id);
   Some(id.to_string())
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

/// Keep a row read ahead of the table. A name learned from X since the start
/// is newer than its row and stays, as it does when the table is adopted.
fn file_row(key: &str, id: u64) {
   let directory = directory();
   let Ok(mut names) = directory.by_name[name_shard(key)].write() else {
      return;
   };
   if names.contains_key(key) {
      return;
   }
   names.insert(key.into(), id);
   drop(names);
   if let Ok(mut ids) = directory.by_id[id_shard(id)].write() {
      ids.entry(id).or_insert_with(|| key.into());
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
   let shard = &directory().by_name[name_shard(&key)];
   if shard
      .read()
      .ok()
      .is_some_and(|names| names.get(key.as_str()) == Some(&numeric))
   {
      return;
   }
   let previous = {
      let Ok(mut names) = shard.write() else {
         return;
      };
      match names.insert(key.as_str().into(), numeric) {
         Some(stored) if stored == numeric => return,
         previous => previous,
      }
   };
   // The name moved to another account; its old id no longer leads here.
   if let Some(old) = previous
      && let Ok(mut ids) = directory().by_id[id_shard(old)].write()
      && ids.get(&old).is_some_and(|name| **name == *key)
   {
      ids.remove(&old);
   }
   if let Ok(mut ids) = directory().by_id[id_shard(numeric)].write() {
      ids.insert(numeric, key.as_str().into());
   }
   if let Some(tx) = sender().get() {
      let _ = tx.send((key, id.to_owned()));
   }
}

/// Read every id already stored, then keep new ones as they show up. Runs
/// beside the server; names remembered meanwhile are kept over the rows.
///
/// `database` is where the table is, when it is not in the accounts'
/// database.
pub async fn load(database: Option<String>) {
   if let Some(database) = database {
      let _ = URL.set(database);
   }
   let Some(client) = connect().await else {
      return;
   };

   // Queued from here on, so a name learned while the table is read is
   // written once the writer starts.
   let (tx, rx) = mpsc::unbounded_channel();
   let _ = sender().set(tx);
   let (repairs, worker) = Repairs::queue(url());

   // Single rows are answered beside the table read, until the maps hold
   // them all.
   let reader = open_row_reader(repairs.clone()).await;
   if let Ok(mut slot) = row_reader().write() {
      *slot = reader;
   }

   let started = Instant::now();
   let (names, ids, count) = read_table(&client, &repairs).await;
   adopt(names, ids);
   if let Ok(mut slot) = row_reader().write() {
      *slot = None;
   }
   tracing::info!(
      count,
      secs = started.elapsed().as_secs_f32(),
      "loaded user ids from postgres"
   );
   tokio::spawn(worker);
   tokio::spawn(write_new_ids(client, rx, repairs));
}

/// The connection single rows are read on while the table loads. Without one
/// a name waits for the table as before.
async fn open_row_reader(repairs: Repairs) -> Option<Arc<RowReader>> {
   let url = url();
   let (client, connection) = match tokio_postgres::connect(&url, NoTls).await {
      Ok(connected) => connected,
      Err(err) => {
         tracing::warn!(
            "user ids wait for the whole table, no second connection: {}",
            describe(&err)
         );
         return None;
      },
   };
   tokio::spawn(async move {
      if let Err(err) = connection.await {
         tracing::warn!("postgres user-id row connection closed: {err}");
      }
   });
   match client.prepare(SELECT_ONE).await {
      Ok(select) => {
         Some(Arc::new(RowReader {
            client,
            select,
            repairs,
         }))
      },
      Err(err) => {
         tracing::warn!(
            "user ids wait for the whole table, row read not prepared: {}",
            describe(&err)
         );
         None
      },
   }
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

/// Every stored row, sharded the way the directory is.
async fn read_table(client: &Client, repairs: &Repairs) -> (Vec<Names>, Vec<Ids>, usize) {
   let mut table = Table::sized(row_estimate(client).await);
   read_in_order(client).await;
   let mut resume_at: Option<u64> = None;
   // Read on from the block after a damaged one. A block before the point
   // already reached would mean the server did not read in order.
   while let Err(err) = table.read(client, resume_at, repairs).await {
      tracing::warn!(
         count = table.count,
         "user ids were not all read: {}",
         describe(&err)
      );
      repairs.read_error(Probe::Ids, &err);
      let Some(block) = id_block(client, &err).await else {
         break;
      };
      if resume_at.is_some_and(|from| block < from) || !table.step_over(block) {
         break;
      }
      resume_at = Some(block + 1);
   }
   (table.names, table.ids, table.count)
}

/// One process reading from the first block to the last, so that when a
/// block cannot be read, every block before it has been.
async fn read_in_order(client: &tokio_postgres::Client) {
   if let Err(err) = client
      .batch_execute("SET max_parallel_workers_per_gather = 0; SET synchronize_seqscans = off")
      .await
   {
      tracing::warn!("user ids are read in whatever order the server chooses: {err}");
   }
}

/// The rows read so far.
struct Table {
   names:        Vec<Names>,
   ids:          Vec<Ids>,
   count:        usize,
   /// Damaged blocks stepped over.
   stepped_over: usize,
}

impl Table {
   /// Empty, with room for `rows`, so the shards do not double over and
   /// over while filling.
   fn sized(rows: usize) -> Self {
      let per_shard = rows / SHARDS + rows / SHARDS / 8;
      Self {
         names:        iter::repeat_with(|| Names::with_capacity(per_shard))
            .take(SHARDS)
            .collect(),
         ids:          iter::repeat_with(|| Ids::with_capacity(per_shard))
            .take(SHARDS)
            .collect(),
         count:        0,
         stepped_over: 0,
      }
   }

   /// Whether the read may go on past damaged block `block`: it may, until
   /// [`DAMAGED_BLOCKS_STEPPED_OVER`] have been.
   fn step_over(&mut self, block: u64) -> bool {
      if self.stepped_over == DAMAGED_BLOCKS_STEPPED_OVER {
         tracing::warn!(
            stepped_over = self.stepped_over,
            "user ids: too many damaged blocks, stopping there"
         );
         return false;
      }
      self.stepped_over += 1;
      tracing::warn!(
         block,
         "user ids: stepping over a block the server could not read"
      );
      true
   }

   /// Read the table from block `from` to its end, or from its start.
   async fn read(
      &mut self,
      client: &Client,
      from: Option<u64>,
      repairs: &Repairs,
   ) -> Result<(), tokio_postgres::Error> {
      let query = from.map_or_else(
         || "SELECT username, id FROM user_ids".to_owned(),
         |block| format!("SELECT username, id FROM user_ids WHERE ctid >= '({block},0)'::tid"),
      );
      let rows = client.query_raw(&query, iter::empty::<&str>()).await?;
      let mut rows = pin!(rows);
      while let Some(row) = poll_fn(|cx| rows.as_mut().poll_next(cx)).await {
         let row = row?;
         let (Ok(username), Ok(id)) = (row.try_get::<_, &str>(0), row.try_get::<_, &str>(1)) else {
            continue;
         };
         let Some(id) = cached_id(username, id, repairs) else {
            continue;
         };
         self.names[name_shard(username)].insert(username.into(), id);
         self.ids[id_shard(id)].insert(id, username.into());
         self.count += 1;
      }
      Ok(())
   }
}

/// Postgres's own count from its last analyze, which costs no table scan.
async fn row_estimate(client: &tokio_postgres::Client) -> usize {
   client
      .query_one(
         "SELECT reltuples::bigint FROM pg_class WHERE oid = 'user_ids'::regclass",
         &[],
      )
      .await
      .ok()
      .and_then(|row| usize::try_from(row.get::<_, i64>(0)).ok())
      .unwrap_or(0)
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
   /// name it was on, and the names not sent yet, stay pending. A name the
   /// server refused because of physical damage goes to the repair worker.
   /// Other refusals are dropped, or the same error would repeat forever.
   async fn store(&self, pending: &mut HashMap<String, String>, repairs: &Repairs) -> bool {
      let mut names = take(pending).into_iter();
      while let Some((username, id)) = names.next() {
         if let Err(err) = self.client.execute(&self.upsert, &[&username, &id]).await {
            if self.client.is_closed() {
               pending.insert(username, id);
               pending.extend(names);
               return false;
            }
            if !repairs.retry_id(&err, &username, &id) {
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

/// Swap the maps read from the table in, one shard at a time. Anything the
/// live shard learned while the table was read is newer and is kept.
fn adopt(names: Vec<Names>, ids: Vec<Ids>) {
   let directory = directory();
   for (live, mut loaded) in directory.by_name.iter().zip(names) {
      let Ok(mut live) = live.write() else {
         continue;
      };
      loaded.extend(live.drain());
      *live = loaded;
   }
   for (live, mut loaded) in directory.by_id.iter().zip(ids) {
      let Ok(mut live) = live.write() else {
         continue;
      };
      loaded.extend(live.drain());
      *live = loaded;
   }
}

#[cfg(test)]
mod tests {
   use std::{
      collections::HashMap,
      iter,
      time::Duration,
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
      Ids,
      Names,
      Repairs,
      SHARDS,
      adopt,
      connect,
      file_row,
      from_table,
      get,
      id_shard,
      name_shard,
      read_table,
      remember,
      username_for,
      write_new_ids,
   };
   use crate::cache::repair::tests::{
      TURN,
      damage,
      isolated_url,
   };

   #[tokio::test]
   #[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket, entered as its \
               superuser"]
   async fn a_block_the_server_cannot_read_costs_only_the_names_on_it() {
      let _turn = TURN.lock().await;
      let url = isolated_url();
      let (setup, connection) = tokio_postgres::connect(&url, NoTls).await.unwrap();
      tokio::spawn(connection);
      setup
         .batch_execute(
            "DROP TABLE IF EXISTS user_ids;
             CREATE TABLE user_ids (username text PRIMARY KEY, id text NOT NULL);
             INSERT INTO user_ids SELECT 'damagetest' || n, n::text FROM generate_series(1, 20000) \
             AS n;",
         )
         .await
         .unwrap();
      // Counted before anything is damaged. Reading the rows also sets their
      // hint bits, which is the last change the server has to write out.
      let on_the_block: i64 = setup
         .query_one(
            "SELECT count(*) FILTER (WHERE ctid >= '(5,0)' AND ctid < '(6,0)') FROM user_ids",
            &[],
         )
         .await
         .unwrap()
         .get(0);
      assert!(on_the_block > 0);
      damage(&setup, "user_ids", 5).await;
      assert!(
         setup
            .query_one("SELECT count(*) FROM user_ids", &[])
            .await
            .is_err(),
         "the block was not damaged"
      );

      let client = connect().await.unwrap();
      let (repairs, worker) = Repairs::queue(url);
      let (names, _, count) = read_table(&client, &repairs).await;

      assert_eq!(i64::try_from(count).unwrap(), 20_000 - on_the_block);
      // The first name and the last are on blocks either side of it.
      for kept in ["damagetest1", "damagetest20000"] {
         assert!(names[name_shard(kept)].contains_key(kept), "{kept}");
      }

      drop(repairs);
      worker.await;
      // A fresh, ordinary full scan can now read through the old fault.
      let restored: i64 = setup
         .query_one("SELECT count(*) FROM user_ids", &[])
         .await
         .unwrap()
         .get(0);
      assert_eq!(restored, 20_000 - on_the_block);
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
      let url = isolated_url();
      let client = connect().await.unwrap();
      client
         .batch_execute(
            "TRUNCATE user_ids;
             INSERT INTO user_ids VALUES ('broken', 'no'), ('fresh', 'bad'), ('', '10'), ('ok', \
             '42')",
         )
         .await
         .unwrap();
      let (repairs, worker) = Repairs::queue(url);
      let (names, _, count) = read_table(&client, &repairs).await;
      assert_eq!(count, 1);
      assert_eq!(names[name_shard("ok")]["ok"], 42);
      client
         .execute("UPDATE user_ids SET id = '43' WHERE username = 'fresh'", &[
         ])
         .await
         .unwrap();
      drop(repairs);
      worker.await;
      let rows = client
         .query("SELECT id FROM user_ids ORDER BY id", &[])
         .await
         .unwrap();
      let ids: Vec<&str> = rows.iter().map(|row| row.get(0)).collect();
      assert_eq!(ids, ["42", "43"]);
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
   fn rows_read_from_the_table_do_not_undo_a_name_learned_meanwhile() {
      remember("MovedHandle", "5001");
      let mut names = iter::repeat_with(Names::new)
         .take(SHARDS)
         .collect::<Vec<_>>();
      let mut ids = iter::repeat_with(Ids::new).take(SHARDS).collect::<Vec<_>>();
      for (name, id) in [("movedhandle", 4000_u64), ("tableonly", 4001)] {
         names[name_shard(name)].insert(name.into(), id);
         ids[id_shard(id)].insert(id, name.into());
      }
      adopt(names, ids);
      assert_eq!(get("MovedHandle").as_deref(), Some("5001"));
      assert_eq!(get("tableonly").as_deref(), Some("4001"));
      assert_eq!(username_for("4001").as_deref(), Some("tableonly"));
   }

   #[test]
   fn a_row_read_ahead_of_the_table_is_kept_and_does_not_undo_a_newer_name() {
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
   async fn no_row_is_read_once_the_table_is_in() {
      // The reader is only set while the table loads; without it a miss in
      // the maps is the answer and nothing is asked of Postgres.
      assert_eq!(from_table("NeverStoredAnywhere").await, None);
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
