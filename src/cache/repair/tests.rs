//! Integration tests only: the same disposable cluster as the ID tests.

use std::{
   env,
   fs::OpenOptions,
   io::{
      Seek as _,
      SeekFrom,
      Write as _,
   },
   path::Path,
};

use tokio::sync::Mutex;
use tokio_postgres::{
   Client,
   error::SqlState,
};

use super::{
   Cache,
   Probe,
   Repairs,
   blocks::{
      self,
      Damage,
      Limits,
   },
   describe,
   worker::connect,
};

pub(in crate::cache) static TURN: Mutex<()> = Mutex::const_new(());

pub(in crate::cache) fn isolated_url() -> String {
   let url = env::var("TEAPOT_LIMITS_DATABASE_URL").unwrap();
   assert!(url.starts_with("host=/tmp/teapot-runtime-test-"));
   url
}

// Exercise the two size limits without allocating a production-sized cache.
const LIMITS: Limits = Limits {
   rewrite_mb: 1,
   reindex_mb: 32,
   reset_days: false,
};
const RESET: Limits = Limits {
   reset_days: true,
   ..LIMITS
};

async fn attempt(
   url: &str,
   cache: Cache,
   fault: &Damage,
   limits: Limits,
   confirmation: Option<Probe>,
) -> bool {
   blocks::heal(
      connect(url).await.unwrap(),
      cache,
      fault,
      limits,
      confirmation,
   )
   .await
   .unwrap()
}

/// Inject a real checksum failure in a local, disposable test relation.
/// Require both the server's socket and its data directory to be temporary.
pub(in crate::cache) async fn damage(client: &Client, relation: &str, block: u64) {
   let row = client
      .query_one(
         "SELECT current_setting('data_directory'), pg_relation_filepath($1::text::regclass),
                 current_setting('block_size')::bigint, pg_relation_size($1::text::regclass)
          WHERE current_setting('unix_socket_directories') LIKE '/tmp/teapot-runtime-test-%'
            AND current_setting('data_checksums') = 'on'",
         &[&relation],
      )
      .await
      .unwrap();
   let dir: &str = row.get(0);
   let file: &str = row.get(1);
   assert!(dir.starts_with("/tmp/teapot-runtime-test-") || dir.starts_with("/tmp/pg_virtualenv."));
   assert!(
      file
         .strip_prefix("base/")
         .unwrap()
         .bytes()
         .all(|byte| byte.is_ascii_digit() || byte == b'/')
   );
   let size = u64::try_from(row.get::<_, i64>(2)).unwrap();
   assert!((block + 1) * size <= u64::try_from(row.get::<_, i64>(3)).unwrap());
   client
      .batch_execute("CREATE EXTENSION IF NOT EXISTS pg_buffercache; CHECKPOINT")
      .await
      .unwrap();
   client
      .execute(
         "SELECT pg_buffercache_evict_relation($1::text::regclass)",
         &[&relation],
      )
      .await
      .unwrap();
   let mut relation_file = OpenOptions::new()
      .write(true)
      .open(Path::new(dir).join(file))
      .unwrap();
   relation_file
      .seek(SeekFrom::Start(block * size + size / 2))
      .unwrap();
   relation_file.write_all(b"damaged").unwrap();
}

pub async fn damaged_body(client: &Client, partition: &str) -> tokio_postgres::Error {
   let toast: String = client
      .query_one(
         "SELECT reltoastrelid::regclass::text FROM pg_class WHERE oid = $1::text::regclass",
         &[&partition],
      )
      .await
      .unwrap()
      .get(0);
   damage(client, &toast, 0).await;
   let err = client
      .query(&format!("SELECT sha256(body) FROM ONLY {partition}"), &[])
      .await
      .unwrap_err();
   assert_eq!(err.code(), Some(&SqlState::DATA_CORRUPTED));
   err
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
async fn a_dangling_pointer_rebuilds_an_oversized_id_index_and_retries_only_missing_names() {
   let _turn = TURN.lock().await;
   let url = isolated_url();
   let client = connect(&url).await.unwrap();
   client
      .batch_execute(
         "DROP TABLE IF EXISTS user_ids;
          CREATE TABLE user_ids (username text PRIMARY KEY, id text NOT NULL);
          INSERT INTO user_ids SELECT 'probe' || n, n::text FROM generate_series(1, 25000) n",
      )
      .await
      .unwrap();
   let status = "SELECT 'user_ids'::regclass::oid, 'user_ids_pkey'::regclass::oid,
                        pg_relation_size('user_ids') + pg_relation_size('user_ids_pkey')";
   let before = client.query_one(status, &[]).await.unwrap();
   assert!(before.get::<_, i64>(2) > 1 << 20);

   // Replay the server diagnostic without depending on the B-tree page
   // split that exposes it. The concurrent build and replay are real.
   let err = client
      .batch_execute(
         "DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = 'XX002', MESSAGE =
          'heap tid from index tuple (371869,34) points past end of heap page line pointer array \
          at offset 23 of block 318578 in index \"user_ids_pkey\"'; END $$",
      )
      .await
      .unwrap_err();
   let fault = Damage::from_error(&err).unwrap();
   assert_eq!(blocks::id_block(&client, &err).await, None);
   for limits in [
      Limits {
         rewrite_mb: 0,
         ..LIMITS
      },
      Limits {
         reindex_mb: 0,
         ..LIMITS
      },
      Limits {
         reindex_mb: 1,
         ..LIMITS
      },
   ] {
      assert!(!attempt(&url, Cache::Ids, &fault, limits, None).await);
   }
   assert_eq!(
      before.get::<_, u32>(1),
      client
         .query_one(status, &[])
         .await
         .unwrap()
         .get::<_, u32>(1)
   );

   let (repairs, worker) = Repairs::with_limits(url, LIMITS);
   assert!(repairs.retry_id(&err, "missing", "77"));
   assert!(repairs.retry_id(&err, "changed", "88"));
   // Another writer won the race while the repair was queued.
   client
      .execute("INSERT INTO user_ids VALUES ('changed','99')", &[])
      .await
      .unwrap();
   drop(repairs);
   worker.await;
   let after = client.query_one(status, &[]).await.unwrap();
   // Only REINDEX CONCURRENTLY swaps in a different index OID.
   assert_eq!(before.get::<_, u32>(0), after.get::<_, u32>(0));
   assert_ne!(before.get::<_, u32>(1), after.get::<_, u32>(1));
   let row = client
      .query_one(
         "SELECT count(*), max(id) FILTER (WHERE username = 'missing'),
              max(id) FILTER (WHERE username = 'changed') FROM user_ids",
         &[],
      )
      .await
      .unwrap();
   assert_eq!(row.get::<_, i64>(0), 25_002);
   assert_eq!(row.get::<_, &str>(1), "77");
   assert_eq!(row.get::<_, &str>(2), "99");
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
async fn a_shadow_table_competing_repair_or_invalid_index_prevents_a_rebuild() {
   let _turn = TURN.lock().await;
   let url = isolated_url();
   let mut client = connect(&url).await.unwrap();
   client
      .batch_execute(
         "DROP TABLE IF EXISTS user_ids;
          CREATE TABLE user_ids (username text PRIMARY KEY, id text NOT NULL);
          INSERT INTO user_ids VALUES ('one','42'), ('two','42')",
      )
      .await
      .unwrap();
   let fault = Damage::Index("user_ids_pkey".into());
   let status = "SELECT 'public.user_ids_pkey'::regclass::oid";
   let original: u32 = client.query_one(status, &[]).await.unwrap().get(0);
   let shadow = connect(&url).await.unwrap();
   shadow
      .batch_execute("CREATE TEMP TABLE user_ids (username text PRIMARY KEY, id text NOT NULL)")
      .await
      .unwrap();
   assert!(
      !blocks::heal(shadow, Cache::Ids, &fault, LIMITS, None)
         .await
         .unwrap()
   );
   let guard = client.transaction().await.unwrap();
   guard
      .execute("SELECT pg_advisory_xact_lock($1)", &[&blocks::REPAIR_LOCK])
      .await
      .unwrap();
   assert!(!attempt(&url, Cache::Ids, &fault, LIMITS, None).await);
   guard.rollback().await.unwrap();

   // PostgreSQL keeps an invalid index after a failed concurrent build.
   let err = client
      .batch_execute("CREATE UNIQUE INDEX CONCURRENTLY incomplete ON user_ids (id)")
      .await
      .unwrap_err();
   assert_eq!(err.code(), Some(&SqlState::UNIQUE_VIOLATION));
   assert!(!attempt(&url, Cache::Ids, &fault, LIMITS, None).await);
   assert_eq!(
      original,
      client
         .query_one(status, &[])
         .await
         .unwrap()
         .get::<_, u32>(0)
   );
   client.batch_execute("DROP INDEX incomplete").await.unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable local PostgreSQL cluster"]
async fn only_correctly_bounded_answer_slices_under_an_attached_day_can_be_repaired() {
   let _turn = TURN.lock().await;
   let url = isolated_url();
   let client = connect(&url).await.unwrap();
   client
      .batch_execute(
         "DROP TABLE IF EXISTS answers;
          CREATE TABLE answers (kind smallint, key bigint, fetched bigint, body bytea NOT NULL,
                                PRIMARY KEY (kind, key, fetched)) PARTITION BY RANGE (fetched);
          CREATE TABLE answers_20000101 PARTITION OF answers
            FOR VALUES FROM (946684800) TO (946771200) PARTITION BY RANGE (fetched);
          CREATE TABLE answers_20000101_h00 PARTITION OF answers_20000101
            FOR VALUES FROM (946684800) TO (946699200);
          CREATE TABLE answers_20000101_h08 PARTITION OF answers_20000101
            FOR VALUES FROM (946699200) TO (946713600);
          INSERT INTO answers VALUES (1,1,946684801,'keep')",
      )
      .await
      .unwrap();
   let good = Damage::Index("answers_20000101_h00_pkey".into());
   let wrong_time = Damage::Index("answers_20000101_h08_pkey".into());
   assert!(!attempt(&url, Cache::Answers, &wrong_time, LIMITS, None).await);
   assert!(!attempt(&url, Cache::Pages, &good, LIMITS, None).await);
   assert!(attempt(&url, Cache::Answers, &good, LIMITS, None).await);
   let row = client
      .query_one("SELECT body FROM answers WHERE kind=1 AND key=1", &[])
      .await
      .unwrap();
   assert_eq!(row.get::<_, &[u8]>(0), b"keep");
   client
      .batch_execute("ALTER TABLE answers DETACH PARTITION answers_20000101")
      .await
      .unwrap();
   assert!(!attempt(&url, Cache::Answers, &good, LIMITS, None).await);
   client
      .batch_execute("DROP TABLE answers_20000101, answers")
      .await
      .unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable local checksummed PostgreSQL 18 cluster"]
async fn a_toast_block_costs_only_its_own_parent_rows() {
   let _turn = TURN.lock().await;
   let url = isolated_url();
   let client = connect(&url).await.unwrap();
   client
      .batch_execute(
         "DROP TABLE IF EXISTS answers;
       CREATE TABLE answers (kind smallint, key bigint, fetched bigint, body bytea NOT NULL,
                             PRIMARY KEY (kind, key, fetched)) PARTITION BY RANGE (fetched);
       CREATE TABLE answers_20261216 PARTITION OF answers FOR VALUES FROM (0) TO (10);
       ALTER TABLE answers_20261216 ALTER COLUMN body SET STORAGE EXTERNAL;
       CREATE TABLE answers_20261217 PARTITION OF answers FOR VALUES FROM (10) TO (20);
       INSERT INTO answers VALUES (1, 1, 1, 'a'), (1, 2, 1, repeat('b', 32768)::bytea),
                                  (1, 3, 1, 'c'), (1, 2, 11, 'd')",
      )
      .await
      .unwrap();
   let err = damaged_body(&client, "answers_20261216").await;
   let (repairs, worker) = Repairs::queue(url);
   repairs.read_error(Probe::Batch, &err);
   drop(repairs);
   worker.await;
   let rows = client
      .query("SELECT body FROM answers ORDER BY fetched, key", &[])
      .await
      .unwrap();
   let bodies: Vec<&[u8]> = rows.iter().map(|row| row.get(0)).collect();
   assert_eq!(bodies, [b"a", b"c", b"d"]);
}

#[tokio::test]
#[ignore = "requires a disposable local checksummed PostgreSQL 18 cluster"]
async fn a_large_day_needs_opt_in_and_a_persistent_failure_of_the_live_lookup() {
   let _turn = TURN.lock().await;
   let url = isolated_url();
   let client = connect(&url).await.unwrap();
   client
      .batch_execute(
         "DROP TABLE IF EXISTS first_pages;
       CREATE TABLE first_pages (user_id bigint, fetched bigint, pinned bigint, posts int,
          media int, body bytea NOT NULL, PRIMARY KEY (user_id, fetched)) PARTITION BY RANGE \
          (fetched);
       CREATE TABLE first_pages_20000101 PARTITION OF first_pages
          FOR VALUES FROM (946684800) TO (946771200);
       CREATE TABLE first_pages_20000102 PARTITION OF first_pages
          FOR VALUES FROM (946771200) TO (946857600);
       ALTER TABLE first_pages_20000101 ALTER COLUMN body SET STORAGE EXTERNAL;
       INSERT INTO first_pages VALUES
          (41,946684801,0,1,0,repeat('a',2097152)::bytea),
          (42,946684802,0,1,0,'keep'), (43,946771201,0,1,0,'neighbor')",
      )
      .await
      .unwrap();
   // The out-of-line body alone exceeds both 1 MiB limits. A concurrent
   // rebuild of this partition's small primary key should still fit.
   let index = Damage::Index("first_pages_20000101_pkey".into());
   let limits = Limits {
      reindex_mb: 1,
      ..LIMITS
   };
   assert!(attempt(&url, Cache::Pages, &index, limits, None).await);
   let err = damaged_body(&client, "first_pages_20000101").await;
   let fault = Damage::from_error(&err).unwrap();
   let probe = Probe::Page(41);
   assert!(!attempt(&url, Cache::Pages, &fault, LIMITS, Some(probe)).await);
   assert!(!attempt(&url, Cache::Pages, &fault, RESET, Some(Probe::Page(42))).await);
   let (repairs, worker) = Repairs::with_limits(url.clone(), RESET);
   // A burst of errors cannot count as separate attempts.
   assert!(repairs.read_error(probe, &err));
   assert!(repairs.read_error(probe, &err));
   drop(repairs);
   worker.await;

   // A replacement in a different partition makes the original report
   // stale, even though reading the old partition alone would still fail.
   client
      .batch_execute("INSERT INTO first_pages VALUES (41,946771201,0,1,0,'fresh')")
      .await
      .unwrap();
   assert!(!attempt(&url, Cache::Pages, &fault, RESET, Some(probe)).await);
   let count = "SELECT count(*) FROM first_pages_20000101";
   assert_eq!(
      client.query_one(count, &[]).await.unwrap().get::<_, i64>(0),
      2
   );
   client
      .batch_execute("DELETE FROM first_pages_20000102 WHERE user_id = 41")
      .await
      .unwrap();
   assert!(attempt(&url, Cache::Pages, &fault, RESET, Some(probe)).await);
   assert_eq!(
      client.query_one(count, &[]).await.unwrap().get::<_, i64>(0),
      0
   );
   // The neighboring day is intact, and the cleared leaf is still attached.
   client
      .batch_execute("INSERT INTO first_pages VALUES (41,946684801,0,1,0,'new')")
      .await
      .unwrap();
   let rows = client
      .query("SELECT body FROM first_pages ORDER BY user_id", &[])
      .await
      .unwrap();
   let bodies: Vec<&[u8]> = rows.iter().map(|row| row.get(0)).collect();
   assert_eq!(bodies, [b"new".as_slice(), b"neighbor"]);
}

#[tokio::test]
#[ignore = "requires a disposable local checksummed PostgreSQL 18 cluster"]
async fn a_reset_cannot_clear_today_a_misnamed_day_or_an_expired_answer() {
   let _turn = TURN.lock().await;
   let url = isolated_url();
   let client = connect(&url).await.unwrap();
   let row = client
      .query_one(
         "SELECT to_char(now() AT TIME ZONE 'UTC', 'YYYYMMDD'),
              ((now() AT TIME ZONE 'UTC')::date - date '1970-01-01')::bigint * 86400",
         &[],
      )
      .await
      .unwrap();
   let today = format!("answers_{}", row.get::<_, &str>(0));
   let start: i64 = row.get(1);
   let end = start + 86_400;
   client
      .batch_execute(&format!(
         "DROP TABLE IF EXISTS answers;
       CREATE TABLE answers (kind smallint, key bigint, fetched bigint, body bytea NOT NULL,
          PRIMARY KEY (kind, key, fetched)) PARTITION BY RANGE (fetched);
       ALTER TABLE answers ALTER COLUMN body SET STORAGE EXTERNAL;
       CREATE TABLE {today} PARTITION OF answers FOR VALUES FROM ({start}) TO ({end});
       CREATE TABLE answers_20000101 PARTITION OF answers FOR VALUES FROM (946684800) TO \
          (946771200);
       CREATE TABLE answers_20000102 PARTITION OF answers FOR VALUES FROM (0) TO (10);
       INSERT INTO answers VALUES (1,1,{start},repeat('a',2097152)::bytea),
          (1,2,946684801,repeat('b',2097152)::bytea), (1,3,1,repeat('c',2097152)::bytea)"
      ))
      .await
      .unwrap();
   for (day, key, max_age) in [
      (today.as_str(), 1, 86_400),
      ("answers_20000101", 2, 86_400),
      ("answers_20000102", 3, i64::MAX),
   ] {
      let err = damaged_body(&client, day).await;
      let fault = Damage::from_error(&err).unwrap();
      let probe = Probe::Answer {
         kind: 1,
         key,
         max_age,
      };
      assert!(!attempt(&url, Cache::Answers, &fault, RESET, Some(probe)).await);
   }
   assert_eq!(
      client
         .query_one("SELECT count(*) FROM answers", &[])
         .await
         .unwrap()
         .get::<_, i64>(0),
      3
   );
   client.batch_execute("DROP TABLE answers").await.unwrap();
}

#[tokio::test]
#[ignore = "requires a disposable local checksummed PostgreSQL 18 cluster"]
async fn encountering_a_second_bad_block_leaves_the_original_partition_in_place() {
   let _turn = TURN.lock().await;
   let url = isolated_url();
   let client = connect(&url).await.unwrap();
   client
      .batch_execute(
         "DROP TABLE IF EXISTS first_pages;
          CREATE TABLE first_pages (user_id bigint, fetched bigint, pinned bigint, posts int,
             media int, body bytea, PRIMARY KEY (user_id, fetched)) PARTITION BY RANGE (fetched);
          CREATE TABLE first_pages_20261216 PARTITION OF first_pages FOR VALUES FROM (0) TO (10);
          INSERT INTO first_pages SELECT n, 1, 0, 0, 0, 'a'::bytea FROM generate_series(1, 5000) n",
      )
      .await
      .unwrap();
   let filepath = "SELECT pg_relation_filepath('first_pages_20261216')";
   let original: String = client.query_one(filepath, &[]).await.unwrap().get(0);
   damage(&client, "first_pages_20261216", 2).await;
   damage(&client, "first_pages_20261216", 5).await;
   let err = client
      .query("SELECT body FROM first_pages", &[])
      .await
      .unwrap_err();
   let fault = Damage::from_error(&err).unwrap();
   let second = blocks::heal(
      connect(&url).await.unwrap(),
      Cache::Pages,
      &fault,
      Limits::configured(),
      None,
   )
   .await
   .unwrap_err();
   assert_eq!(second.code(), Some(&SqlState::DATA_CORRUPTED));
   assert_ne!(Damage::from_error(&second), Some(fault));
   let after: String = client.query_one(filepath, &[]).await.unwrap().get(0);
   assert_eq!(after, original);
   let kept = client
      .query(
         "SELECT user_id FROM first_pages WHERE user_id IN (1, 5000) AND fetched = 1",
         &[],
      )
      .await
      .unwrap();
   assert_eq!(kept.len(), 2);
   client
      .batch_execute("DROP TABLE first_pages")
      .await
      .unwrap();
}

#[tokio::test]
#[ignore = "requires an isolated PostgreSQL cluster on a /tmp Unix socket"]
async fn ordinary_errors_and_unrelated_relations_are_never_repaired() {
   let _turn = TURN.lock().await;
   let url = isolated_url();
   let client = connect(&url).await.unwrap();
   client
      .batch_execute(
         "CREATE TEMP TABLE unrelated (id int PRIMARY KEY); INSERT INTO unrelated VALUES (1)",
      )
      .await
      .unwrap();
   let (repairs, worker) = Repairs::queue(url.clone());
   tokio::spawn(worker);
   let err = repairs
      .write(Cache::Ids, &client, "INSERT INTO unrelated VALUES (1)", &[])
      .await
      .unwrap_err();
   assert!(describe(&err).starts_with("23505: "));
   assert_eq!(Damage::from_error(&err), None);
   let path = client
      .query_one("SELECT pg_relation_filepath('unrelated_pkey')", &[])
      .await
      .unwrap()
      .get(0);
   let damage = Damage::Page { block: 0, path };
   for cache in [Cache::Ids, Cache::Pages, Cache::Answers] {
      assert!(!attempt(&url, cache, &damage, LIMITS, None).await);
      let unrelated = Damage::Index("unrelated_pkey".into());
      assert!(!attempt(&url, cache, &unrelated, LIMITS, None).await);
   }
   assert_eq!(
      client
         .query("SELECT id FROM unrelated", &[])
         .await
         .unwrap()
         .len(),
      1
   );
}
