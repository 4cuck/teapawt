//! PostgreSQL cannot DELETE a row on an unreadable page. Rebuild a broken
//! primary key online, independently of the much smaller budget for copying
//! a heap. A whole-day reset requires explicit opt-in and confirmation.
//! Never turn off checksum verification or write to PostgreSQL's files.

use std::{
   env,
   sync::LazyLock,
   time::Duration,
};

use regex::Regex;
use tokio::time::timeout;
use tokio_postgres::{
   Client,
   Error,
   Transaction,
   error::SqlState,
};

const DEFAULT_MAX_MB: u64 = 512;
// An online index build reads the main heap and builds a replacement
// index. It needn't copy tens of gigabytes of out-of-line bodies.
const DEFAULT_REINDEX_MB: u64 = 32 * 1024;
const BLOCKS_PER_BATCH: u64 = 1024;
const MAX_TOAST_ROWS: usize = 8;

/// One maintenance session per database, including across Teapot processes.
/// The dedicated connection is dropped after each attempt.
pub(in crate::cache::repair) const REPAIR_LOCK: i64 = 0x5445_4150_5245_5041;

fn budget(setting: &str, default: u64) -> u64 {
   env::var(setting).map_or(default, |value| value.parse().unwrap_or_default())
}

#[derive(Clone, Copy)]
pub struct Limits {
   pub rewrite_mb: u64,
   pub reindex_mb: u64,
   pub reset_days: bool,
}

impl Limits {
   pub fn configured() -> Self {
      Self {
         rewrite_mb: budget("TEAPOT_CACHE_REPAIR_MAX_MB", DEFAULT_MAX_MB),
         reindex_mb: budget("TEAPOT_CACHE_REINDEX_MAX_MB", DEFAULT_REINDEX_MB),
         reset_days: env::var("TEAPOT_CACHE_RESET_DAMAGED_DAYS").as_deref() == Ok("1"),
      }
   }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Cache {
   Ids,
   Pages,
   Answers,
}

impl Cache {
   pub(in crate::cache::repair) const fn table(self) -> &'static str {
      match self {
         Self::Ids => "user_ids",
         Self::Pages => "first_pages",
         Self::Answers => "answers",
      }
   }
}

/// Only a single-key lookup can be replayed cheaply as the final check
/// before resetting an old partition, including a failure in its TOAST
/// data. The cache owner need not be granted access to `pg_toast`.
#[derive(Clone, Copy)]
pub enum Probe {
   Ids,
   Page(i64),
   Answer {
      kind:    i16,
      key:     i64,
      max_age: i64,
   },
   Batch,
}

impl Probe {
   pub const fn cache(self) -> Cache {
      match self {
         Self::Ids => Cache::Ids,
         Self::Page(_) => Cache::Pages,
         Self::Answer { .. } | Self::Batch => Cache::Answers,
      }
   }

   pub(in crate::cache::repair) const fn single_key(self) -> bool {
      !matches!(self, Self::Ids | Self::Batch)
   }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Damage {
   Page { block: u32, path: String },
   Index(String),
}

impl Damage {
   pub(super) fn from_error(err: &Error) -> Option<Self> {
      let db = err.as_db_error()?;
      Self::parse(db.code(), db.message())
   }

   fn parse(code: &SqlState, message: &str) -> Option<Self> {
      if *code == SqlState::DATA_CORRUPTED {
         let (block, path) = message
            .strip_prefix("invalid page in block ")?
            .strip_suffix('"')?
            .split_once(" of relation \"")?;
         if !digits(block) || path.is_empty() || path.contains('"') {
            return None;
         }
         return Some(Self::Page {
            block: block.parse().ok()?,
            path:  path.to_owned(),
         });
      }
      if *code == SqlState::INDEX_CORRUPTED {
         // An empty heap page can pass checksums but still have old
         // pointers to it from many different leaves of the same index.
         // Neither block number names a row it would be safe to delete.
         static DANGLING: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(concat!(
               r"\Aheap tid from index tuple \([0-9]+,[0-9]+\) points past end of heap page ",
               r#"line pointer array at offset [0-9]+ of block [0-9]+ in index "([a-z0-9_]+)"\z"#,
            ))
            .expect("PostgreSQL index pointer message")
         });
         if let Some(found) = DANGLING.captures(message) {
            return Some(Self::Index(found[1].to_owned()));
         }
         let (index, reason) = message
            .strip_prefix("index \"")?
            .split_once("\" contains ")?;
         let block = reason
            .strip_prefix("unexpected zero page at block ")
            .or_else(|| reason.strip_prefix("corrupted page at block "))?;
         if digits(block) {
            return Some(Self::Index(index.to_owned()));
         }
      }
      None
   }
}

fn digits(text: &str) -> bool {
   !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// Even the read-only startup skip must not mistake an index or TOAST
/// block number for a position in the ID heap.
pub async fn id_block(client: &Client, err: &Error) -> Option<u64> {
   let Damage::Page { block, path } = Damage::from_error(err)? else {
      return None;
   };
   let row = client
      .query_one(
         "SELECT pg_relation_filepath('user_ids') = $1 AND
                 pg_relation_size('user_ids') / current_setting('block_size')::int > $2",
         &[&path, &i64::from(block)],
      )
      .await
      .ok()?;
   row.try_get::<_, bool>(0).ok()?.then_some(u64::from(block))
}

// Names in errors are never SQL identifiers. Match the physical file against
// the owner's actual cache table or an attached leaf, its primary key and
// its TOAST relation. The optional four-hour answer slices must match both
// levels of UTC bounds, not just a name in public. In particular, user_ids
// may share a database with accounts, limits and payments.
const CANDIDATES: &str = "
SELECT c.oid, c.relname, pg_relation_filepath(c.oid),
       pk.relname, pg_relation_filepath(pk.oid), pg_relation_filepath(t.oid), pk.oid
FROM pg_class c
JOIN pg_index i ON i.indrelid = c.oid AND i.indisprimary
JOIN pg_class pk ON pk.oid = i.indexrelid AND pk.relname = c.relname || '_pkey'
LEFT JOIN pg_class t ON t.oid = c.reltoastrelid
WHERE c.relnamespace = 'public'::regnamespace AND c.relowner = current_user::regrole
  AND pk.relnamespace = c.relnamespace AND pk.relkind = 'i' AND pk.relowner = c.relowner
  AND i.indisvalid AND i.indisready AND i.indislive
  AND c.relkind = 'r' AND c.relpersistence = 'p'
  AND NOT (c.relrowsecurity OR c.relhasrules OR c.relhastriggers OR c.relhassubclass)
  AND ARRAY(SELECT a.attname::text
            FROM unnest(i.indkey) WITH ORDINALITY k(num, pos)
            JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = k.num
            WHERE k.pos <= i.indnkeyatts ORDER BY k.pos) =
      CASE $1::text
        WHEN 'user_ids' THEN ARRAY['username']
        WHEN 'first_pages' THEN ARRAY['user_id','fetched']
        WHEN 'answers' THEN ARRAY['kind','key','fetched']
      END
  AND current_setting('server_version_num')::int >= 140000
  AND current_setting('ignore_checksum_failure') = 'off'
  AND current_setting('zero_damaged_pages') = 'off'
  AND (
     ($1::text = 'user_ids' AND c.relname = 'user_ids' AND NOT c.relispartition
         AND NOT EXISTS (SELECT FROM pg_inherits WHERE inhrelid = c.oid))
     OR ($1 IN ('first_pages', 'answers') AND c.relispartition
         AND c.relname ~ ('^' || $1 || '_[0-9]{8}$')
         AND EXISTS (SELECT FROM pg_inherits JOIN pg_class p ON p.oid = inhparent
                     WHERE inhrelid = c.oid AND inhparent = to_regclass('public.' || $1)
                       AND NOT inhdetachpending
                       AND p.relkind = 'p' AND NOT p.relispartition AND p.relowner = c.relowner
                       AND pg_get_partkeydef(p.oid) = 'RANGE (fetched)'))
     OR ($1 = 'answers' AND c.relispartition AND EXISTS (
         SELECT FROM pg_inherits leaf
         JOIN pg_class d ON d.oid = leaf.inhparent
         JOIN pg_inherits day_link ON day_link.inhrelid = d.oid
         JOIN pg_class root ON root.oid = day_link.inhparent
         CROSS JOIN LATERAL regexp_matches(c.relname,
             '^answers_([0-9]{8})_h(00|04|08|12|16|20)$') AS m(parts)
         CROSS JOIN LATERAL (SELECT (to_date(parts[1], 'YYYYMMDD') - date '1970-01-01')::bigint
             * 86400 AS start_day, parts[2]::int * 3600 AS seconds) AS span
         WHERE leaf.inhrelid = c.oid
           AND NOT leaf.inhdetachpending AND NOT day_link.inhdetachpending
           AND root.oid = to_regclass('public.answers') AND root.relowner = c.relowner
           AND root.relkind = 'p' AND NOT root.relispartition
           AND d.relowner = c.relowner AND d.relnamespace = c.relnamespace
           AND d.relispartition AND d.relkind = 'p' AND d.relname = 'answers_' || parts[1]
           AND pg_get_partkeydef(d.oid) = 'RANGE (fetched)'
           AND pg_get_partkeydef(root.oid) = 'RANGE (fetched)'
           AND pg_get_expr(d.relpartbound,d.oid) = format('FOR VALUES FROM (%L) TO (%L)',
               start_day, start_day + 86400)
           AND pg_get_expr(c.relpartbound,c.oid) = format('FOR VALUES FROM (%L) TO (%L)',
               start_day + seconds, start_day + seconds + 14400)))
  )";

#[derive(Debug, Eq, PartialEq)]
enum Part {
   Heap(u32),
   Toast(u32),
   Index,
}

#[derive(Debug, Eq, PartialEq)]
struct Target {
   oid:   u32,
   index: u32,
   table: String,
   part:  Part,
}

async fn locate(client: &Client, cache: Cache, damage: &Damage) -> Result<Option<Target>, Error> {
   for row in client.query(CANDIDATES, &[&cache.table()]).await? {
      let part = match *damage {
         Damage::Page { ref path, block } => {
            if path == row.try_get::<_, &str>(2)? {
               Part::Heap(block)
            } else if path == row.try_get::<_, &str>(4)? {
               Part::Index
            } else if Some(path.as_str()) == row.try_get(5)? {
               Part::Toast(block)
            } else {
               continue;
            }
         },
         Damage::Index(ref name) if name == row.try_get::<_, &str>(3)? => Part::Index,
         Damage::Index(_) => continue,
      };
      return Ok(Some(Target {
         oid: row.try_get(0)?,
         index: row.try_get(6)?,
         table: row.try_get(1)?,
         part,
      }));
   }
   Ok(None)
}

/// Resolve the caller's search path before switching to `pg_catalog`. An
/// identically named table in another schema isn't our public cache.
async fn acquire(client: &Client, cache: Cache) -> Result<bool, Error> {
   let locked = client
      .query_one(
         "SELECT CASE WHEN pg_catalog.to_regclass($2) = pg_catalog.to_regclass('public.' || $2)
                      THEN pg_catalog.pg_try_advisory_lock($1) ELSE false END",
         &[&REPAIR_LOCK, &cache.table()],
      )
      .await?
      .try_get::<_, bool>(0)?;
   if !locked {
      tracing::warn!(
         table = cache.table(),
         "cache repair busy or outside public schema"
      );
      return Ok(false);
   }
   client
      .batch_execute(
         "SET search_path = pg_catalog; SET row_security = off; SET synchronous_commit = on",
      )
      .await?;
   Ok(true)
}

/// A fresh connection owns the session lock and maintenance settings. In
/// particular, a cancelled task cannot return a locked session to a pool.
pub async fn heal(
   mut client: Client,
   cache: Cache,
   damage: &Damage,
   limits: Limits,
   confirmation: Option<Probe>,
) -> Result<bool, Error> {
   if limits.rewrite_mb == 0 {
      tracing::warn!("automatic cache relation repair is disabled");
      return Ok(false);
   }
   if !acquire(&client, cache).await? {
      return Ok(false);
   }
   let Some(target) = locate(&client, cache, damage).await? else {
      tracing::error!("no matching, plain, owned cache relation; automatic repair refused");
      return Ok(false);
   };
   if target.part == Part::Index {
      return reindex(&client, cache, damage, &target, limits.reindex_mb).await;
   }
   timeout(
      Duration::from_secs(120),
      repair_data(&mut client, cache, damage, &target, limits, confirmation),
   )
   .await
   .unwrap_or_else(|_| {
      tracing::error!(table = target.table, "cache rewrite timed out");
      Ok(false)
   })
}

/// A failed concurrent build can leave an invalid copy; don't accumulate
/// one more on every retry. Measure only what a primary key rebuild reads.
async fn reindex_size(
   client: &Client,
   damage: &Damage,
   target: &Target,
   max_mb: u64,
) -> Result<Option<i64>, Error> {
   let table = target.table.as_str();
   let size = client
      .query_one(
         "SELECT pg_relation_size($1::oid) + pg_relation_size($2::oid),
              pg_relation_size($2::oid) / current_setting('block_size')::int,
              EXISTS (SELECT FROM pg_index WHERE indrelid = $1::oid
                      AND NOT (indisvalid AND indisready AND indislive))",
         &[&target.oid, &target.index],
      )
      .await?;
   let bytes = size.try_get::<_, i64>(0)?;
   let blocks = size.try_get::<_, i64>(1)?;
   if size.try_get::<_, bool>(2)? {
      tracing::error!(
         table,
         "cache table already has an invalid index; reindex refused"
      );
      return Ok(None);
   }
   if bytes <= 0 || bytes.cast_unsigned() > max_mb.saturating_mul(1 << 20) {
      tracing::warn!(table, bytes, max_mb, "cache index rebuild outside budget");
      return Ok(None);
   }
   if matches!(*damage, Damage::Page { block, path: _ } if i64::from(block) >= blocks) {
      return Ok(None);
   }
   Ok(Some(bytes))
}

/// `CONCURRENTLY` must be a standalone command, not in the transaction or
/// under the write lock used to replace a heap. Never fall back to blocking
/// `REINDEX`.
async fn reindex(
   client: &Client,
   cache: Cache,
   damage: &Damage,
   target: &Target,
   max_mb: u64,
) -> Result<bool, Error> {
   let table = target.table.as_str();
   let Some(bytes) = reindex_size(client, damage, target, max_mb).await? else {
      return Ok(false);
   };
   client
      .batch_execute(
         "SET statement_timeout = '20min'; SET lock_timeout = '30s';
       SET max_parallel_maintenance_workers = 1; SET maintenance_work_mem = '256MB'",
      )
      .await?;
   if locate(client, cache, damage).await?.as_ref() != Some(target) {
      return Ok(false);
   }
   tracing::warn!(
      table,
      bytes,
      "rebuilding damaged cache primary key concurrently"
   );
   client
      .batch_execute(&format!("REINDEX INDEX CONCURRENTLY public.{table}_pkey"))
      .await?;
   // The old file no longer names the index. Revalidate the new index by
   // its expected name, including ownership, key columns and validity.
   let index = Damage::Index(format!("{table}_pkey"));
   let replaced = locate(client, cache, &index)
      .await?
      .is_some_and(|new| new.oid == target.oid && new.index != target.index);
   if replaced {
      tracing::warn!(table, "rebuilt damaged cache primary key");
   } else {
      tracing::error!(table, "cache index replacement was not verified");
   }
   Ok(replaced)
}

/// Check size before locking the table, and again under lock. A large day
/// should not stall its writers just to find out it cannot be copied.
async fn repair_data(
   client: &mut Client,
   cache: Cache,
   damage: &Damage,
   target: &Target,
   limits: Limits,
   confirmation: Option<Probe>,
) -> Result<bool, Error> {
   let table = target.table.as_str();
   let budget = limits.rewrite_mb.saturating_mul(1 << 20);
   let bytes = client
      .query_one("SELECT pg_total_relation_size($1::oid)", &[&target.oid])
      .await?
      .try_get::<_, i64>(0)?;
   let large = bytes.cast_unsigned() > budget;
   // Operator-managed slices may expire, but are not whole-day reset targets.
   let reset = confirmation.filter(|probe| {
      limits.reset_days && !table.contains("_h") && probe.single_key() && probe.cache() == cache
   });
   if large && reset.is_none() {
      tracing::warn!(
         table,
         bytes,
         max_mb = limits.rewrite_mb,
         "cache too large to rewrite; retaining readable data"
      );
      return Ok(false);
   }

   let tx = client.transaction().await?;
   tx.batch_execute(
      "SET TRANSACTION ISOLATION LEVEL READ COMMITTED; SET LOCAL statement_timeout = '60s'",
   )
   .await?;
   // Do not block readers while confirming an error. The optional reset
   // only upgrades the lock if it can do so immediately.
   tx.batch_execute(&format!(
      "LOCK TABLE ONLY public.{table} IN SHARE ROW EXCLUSIVE MODE NOWAIT"
   ))
   .await?;
   if locate(tx.client(), cache, damage).await?.as_ref() != Some(target) {
      return Ok(false);
   }
   let size = tx
      .query_one(
         "SELECT pg_total_relation_size(oid), pg_relation_size(oid) / \
          current_setting('block_size')::int,
              pg_relation_size(reltoastrelid) / current_setting('block_size')::int,
              current_setting('data_checksums') = 'on'
       FROM pg_class WHERE oid = $1::oid",
         &[&target.oid],
      )
      .await?;
   let blocks = size.try_get::<_, i64>(1)?.cast_unsigned();
   let in_range = match target.part {
      Part::Heap(block) => u64::from(block) < blocks,
      Part::Toast(block) => i64::from(block) < size.try_get::<_, i64>(2)?,
      Part::Index => false,
   };
   if !size.try_get::<_, bool>(3)? || !in_range || blocks == 0 {
      tracing::error!(
         table,
         "cannot verify cache data blocks, automatic rewrite refused"
      );
      return Ok(false);
   }
   if size.try_get::<_, i64>(0)?.cast_unsigned() > budget {
      return match reset {
         Some(probe) if large => reset_day(tx, target, damage, probe).await,
         _ => Ok(false),
      };
   }
   rewrite(tx, target, blocks, damage).await
}

/// Last resort, explicitly enabled. Only reset a closed UTC day whose
/// actual bounds match its name. TRUNCATE ONLY keeps the partition attached
/// with its original bounds, grants and indexes. Never target `user_ids`.
async fn reset_day(
   mut tx: Transaction<'_>,
   target: &Target,
   damage: &Damage,
   probe: Probe,
) -> Result<bool, Error> {
   let table = target.table.as_str();
   let closed = tx
      .query_one(
         "WITH leaf AS (
          SELECT to_date(right(relname::text, 8), 'YYYYMMDD') AS day,
                 pg_get_expr(relpartbound, oid) AS bounds
          FROM pg_class WHERE oid = $1::oid AND relispartition
       )
       SELECT day < (now() AT TIME ZONE 'UTC')::date AND
              bounds = format('FOR VALUES FROM (%L) TO (%L)',
                              (day - date '1970-01-01')::bigint * 86400,
                              (day + 1 - date '1970-01-01')::bigint * 86400)
       FROM leaf",
         &[&target.oid],
      )
      .await?
      .try_get::<_, bool>(0)?;
   if !closed {
      return Ok(false);
   }

   // Replay the live lookup through the parent, not just the suspect leaf:
   // today's replacement or an expired answer makes the report stale.
   // Hashing forces PostgreSQL to read the out-of-line body too.
   tx.batch_execute("SET LOCAL statement_timeout = '1s'")
      .await?;
   let check = tx.transaction().await?;
   let result = match probe {
      Probe::Page(user) => {
         check
            .query_opt(
               "SELECT sha256(body) FROM public.first_pages
          WHERE user_id = $1 AND fetched <= floor(extract(epoch FROM \
                statement_timestamp()))::bigint
          ORDER BY fetched DESC LIMIT 1",
               &[&user],
            )
            .await
      },
      Probe::Answer { kind, key, max_age } => {
         check
            .query_opt(
               "SELECT sha256(body) FROM public.answers
          WHERE kind = $1 AND key = $2
            AND fetched BETWEEN floor(extract(epoch FROM statement_timestamp()))::bigint - $3
                            AND floor(extract(epoch FROM statement_timestamp()))::bigint
          ORDER BY fetched DESC LIMIT 1",
               &[&kind, &key, &max_age],
            )
            .await
      },
      Probe::Batch | Probe::Ids => return Ok(false),
   };
   check.rollback().await?;
   match result {
      Ok(_) => return Ok(false),
      Err(err) if Damage::from_error(&err).as_ref() == Some(damage) => {},
      Err(err) => return Err(err),
   }
   tx.batch_execute(&format!(
      "LOCK TABLE ONLY public.{table} IN ACCESS EXCLUSIVE MODE NOWAIT;
       TRUNCATE ONLY public.{table}"
   ))
   .await?;
   tx.commit().await?;
   tracing::warn!(
      table,
      ?damage,
      "discarded one persistently unreadable cache day"
   );
   Ok(true)
}

async fn rewrite(
   mut tx: Transaction<'_>,
   target: &Target,
   blocks: u64,
   damage: &Damage,
) -> Result<bool, Error> {
   let table = target.table.as_str();
   let (copied, omitted) = stage(&mut tx, target, blocks, damage).await?;
   if omitted == 0 {
      // A second read succeeded. Leave the original untouched.
      tx.rollback().await?;
      return Ok(true);
   }
   if copied == 0 && blocks > 1 {
      tracing::error!(
         table,
         "refusing to replace a multi-block cache with no survivors"
      );
      return Ok(false);
   }

   let restored = restore(&tx, target).await?;
   if restored != copied {
      tracing::error!(table, copied, restored, "cache repair verification failed");
      return Ok(false);
   }
   tx.commit().await?;
   tracing::warn!(table, restored, omitted, part = ?target.part, "rebuilt damaged cache relation");
   Ok(true)
}

/// Preserve the locked table's identity, indexes, grants and partition
/// bounds. ONLY, no CASCADE. The caller verifies the row count before commit.
async fn restore(tx: &Transaction<'_>, target: &Target) -> Result<u64, Error> {
   let table = target.table.as_str();
   tx.batch_execute(&format!("TRUNCATE ONLY public.{table}"))
      .await?;
   tx.execute(
      &format!("INSERT INTO public.{table} SELECT * FROM pg_temp.cache_survivors"),
      &[],
   )
   .await
}

// A TID is a block number and a 16-bit offset within it. Half-open ranges
// let us isolate a bad TOAST value down to a single *parent* row. Its TOAST
// block number has no relationship to the parent heap block number.
fn tid(position: u64) -> String {
   format!("({},{})", position >> 16, position & 0xFFFF)
}

async fn stage(
   tx: &mut Transaction<'_>,
   target: &Target,
   blocks: u64,
   damage: &Damage,
) -> Result<(u64, usize), Error> {
   let table = target.table.as_str();
   tx.batch_execute(&format!(
      "SET LOCAL enable_seqscan = off;
       SET LOCAL enable_indexscan = off;
       SET LOCAL enable_indexonlyscan = off;
       SET LOCAL enable_bitmapscan = off;
       SET LOCAL enable_tidscan = on;
       SET LOCAL max_parallel_workers_per_gather = 0;
       CREATE TEMP TABLE cache_survivors (LIKE public.{table} INCLUDING STORAGE) ON COMMIT DROP"
   ))
   .await?;
   let copy = tx
      .prepare(&format!(
         "INSERT INTO pg_temp.cache_survivors SELECT * FROM ONLY public.{table}
       WHERE ctid >= $1::text::tid AND ctid < $2::text::tid"
      ))
      .await?;
   let mut copied = 0;
   let mut omitted = 0;
   let mut start = 0;
   while start < blocks {
      let end = (start + BLOCKS_PER_BATCH).min(blocks);
      let mut ranges = vec![(start << 16, end << 16)];
      while let Some((lo, hi)) = ranges.pop() {
         if lo == hi {
            continue;
         }
         // Roll back the *entire* failed range before retrying its halves.
         // Any different error, even a second bad block, aborts the repair.
         let part = tx.transaction().await?;
         match part.execute(&copy, &[&tid(lo), &tid(hi)]).await {
            Ok(count) => {
               part.commit().await?;
               copied += count;
            },
            Err(err) if Damage::from_error(&err).as_ref() == Some(damage) => {
               part.rollback().await?;
               match target.part {
                  Part::Heap(block)
                     if omitted == 0 && (lo..hi).contains(&(u64::from(block) << 16)) =>
                  {
                     omitted += 1;
                     let bad = u64::from(block) << 16;
                     ranges.push((bad + (1 << 16), hi));
                     ranges.push((lo, bad));
                  },
                  Part::Toast(_) if hi - lo > 1 => {
                     let mid = lo.midpoint(hi);
                     ranges.push((mid, hi));
                     ranges.push((lo, mid));
                  },
                  Part::Toast(_) if omitted < MAX_TOAST_ROWS => omitted += 1,
                  _ => return Err(err),
               }
            },
            Err(err) => return Err(err),
         }
      }
      start = end;
   }
   Ok((copied, omitted))
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn a_dangling_heap_pointer_identifies_the_index_not_a_heap_page() {
      let message = "heap tid from index tuple (371869,34) points past end of heap page line \
                     pointer array at offset 23 of block 318578 in index \"user_ids_pkey\"";
      assert_eq!(
         Damage::parse(&SqlState::INDEX_CORRUPTED, message),
         Some(Damage::Index("user_ids_pkey".into()))
      );
      for code in [
         SqlState::DATA_CORRUPTED,
         SqlState::INTERNAL_ERROR,
         SqlState::UNIQUE_VIOLATION,
      ] {
         assert_eq!(Damage::parse(&code, message), None);
      }
      for malformed in [
         message.replace("371869", "-1"),
         message.replace("offset 23", "offset x"),
         message.replace("user_ids_pkey", "other.user_ids_pkey"),
         format!("{message} extra"),
      ] {
         assert_eq!(Damage::parse(&SqlState::INDEX_CORRUPTED, &malformed), None);
      }
   }

   #[test]
   fn only_a_specific_storage_error_identifies_a_repair_candidate() {
      let page = "invalid page in block 543090 of relation \"base/344441908/443001107\"";
      assert_eq!(
         Damage::parse(&SqlState::DATA_CORRUPTED, page),
         Some(Damage::Page {
            block: 543_090,
            path:  "base/344441908/443001107".into(),
         })
      );
      for code in [
         SqlState::UNIQUE_VIOLATION,
         SqlState::QUERY_CANCELED,
         SqlState::INSUFFICIENT_PRIVILEGE,
         SqlState::DISK_FULL,
         SqlState::INTERNAL_ERROR,
      ] {
         assert_eq!(Damage::parse(&code, page), None);
      }
      for message in [
         "canceling statement due to statement timeout",
         "invalid page in block  of relation",
         "invalid page in block -1 of relation \"base/1/2\"",
         "invalid page in block 12 of relation \"base/1/2\" extra",
      ] {
         assert_eq!(Damage::parse(&SqlState::DATA_CORRUPTED, message), None);
      }
      let index = "index \"user_ids_pkey\" contains unexpected zero page at block 16";
      assert_eq!(
         Damage::parse(&SqlState::INDEX_CORRUPTED, index),
         Some(Damage::Index("user_ids_pkey".into()))
      );
      assert_eq!(Damage::parse(&SqlState::DATA_CORRUPTED, index), None);
   }
}
