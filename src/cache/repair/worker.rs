//! Best-effort cache eviction and rate-limited physical repair, off the
//! request path and on a connection of their own.

use std::{
   collections::HashMap,
   future::Future,
   time::{
      Duration,
      Instant,
   },
};

use ring::digest::{
   Digest,
   SHA256,
   digest,
};
use tokio::{
   sync::{
      mpsc,
      oneshot,
   },
   time::{
      sleep,
      timeout,
   },
};
use tokio_postgres::{
   Client,
   Error,
   NoTls,
   ToStatement,
   types::ToSql,
};

use super::blocks::{
   self,
   Cache,
   Damage,
   Limits,
   Probe,
};

// The server stops a concurrent index build after 20 minutes. This outer
// bound also covers a lost connection. Batch writers have a much shorter
// budget, and the sole ID writer never waits behind an index build.
const REPAIR_LIMIT: Duration = Duration::from_mins(21);
const BATCH_PATIENCE: Duration = Duration::from_secs(2);
const REPAIR_COOLDOWN: Duration = Duration::from_mins(5);

/// `tokio_postgres::Error` displays every server error as "db error".
/// Keep the primary message and SQLSTATE, not DETAIL (which can contain rows).
pub fn describe(err: &Error) -> String {
   err.as_db_error().map_or_else(
      || err.to_string(),
      |db| format!("{}: {}", db.code().code(), db.message()),
   )
}

// A key alone is not sufficient: a newer value may already have arrived,
// even under the same second's primary key. Compare bytes only on the
// exceptional path, without queueing entire bodies.
const DELETE_ID: &str = "DELETE FROM ONLY user_ids WHERE username = $1 AND id = $2";
const DELETE_PAGE: &str = "DELETE FROM first_pages
   WHERE user_id = $1 AND fetched = $2 AND pg_catalog.sha256(body) = $3";
const DELETE_ANSWER: &str = "DELETE FROM answers
   WHERE kind = $1 AND key = $2 AND fetched = $3 AND pg_catalog.sha256(body) = $4";

enum Job {
   Id(String, String),
   Page(i64, i64, Digest),
   Answer(i16, i64, i64, Digest),
}

enum Source {
   Read(Probe),
   Id(String, String),
   Batch(oneshot::Sender<bool>),
   Eviction,
}

struct Fault {
   cache:    Cache,
   damage:   Damage,
   reported: Instant,
   source:   Source,
}

/// Separate bounded queues so a long index build doesn't stop ordinary
/// row eviction. Readers never wait for either.
#[derive(Clone)]
pub struct Repairs {
   rows:   mpsc::Sender<Job>,
   faults: mpsc::Sender<Fault>,
}

impl Repairs {
   /// The ID loader starts the worker *after* its physical scan: the block
   /// numbers it resumes at must not change under it.
   pub fn queue(url: String) -> (Self, impl Future<Output = ()>) {
      Self::with_limits(url, Limits::configured())
   }

   pub(in crate::cache::repair) fn with_limits(
      url: String,
      limits: Limits,
   ) -> (Self, impl Future<Output = ()>) {
      let (rows, pending) = mpsc::channel(128);
      let (faults, reports) = mpsc::channel(128);
      let repairs = Self {
         rows,
         faults: faults.clone(),
      };
      (repairs, async move {
         tokio::join!(run(&url, pending, faults), maintain(&url, reports, limits));
      })
   }

   pub fn invalid_id(&self, name: &str, id: &str) {
      if let Ok(slot) = self.rows.try_reserve() {
         slot.send(Job::Id(name.to_owned(), id.to_owned()));
      }
   }

   pub fn invalid_page(&self, user: i64, fetched: i64, body: &[u8]) {
      if let Ok(slot) = self.rows.try_reserve() {
         slot.send(Job::Page(user, fetched, digest(&SHA256, body)));
      }
   }

   pub fn invalid_answer(&self, kind: i16, key: i64, fetched: i64, body: &[u8]) {
      if let Ok(slot) = self.rows.try_reserve() {
         slot.send(Job::Answer(kind, key, fetched, digest(&SHA256, body)));
      }
   }

   /// Whether this is a storage error, even if the queue is full. A live
   /// profile can supersede an unreadable snapshot in an older partition.
   pub fn read_error(&self, probe: Probe, err: &Error) -> bool {
      let Some(damage) = Damage::from_error(err) else {
         return false;
      };
      let _ = self.faults.try_send(Fault {
         cache: probe.cache(),
         damage,
         reported: Instant::now(),
         source: Source::Read(probe),
      });
      true
   }

   /// One failed name must not hold up all the other names being learned.
   pub fn retry_id(&self, err: &Error, username: &str, id: &str) -> bool {
      let Some(damage) = Damage::from_error(err) else {
         return false;
      };
      self
         .faults
         .try_send(Fault {
            cache: Cache::Ids,
            damage,
            reported: Instant::now(),
            source: Source::Id(username.to_owned(), id.to_owned()),
         })
         .is_ok()
   }

   /// Retry an insert-on-conflict batch once if the repair finishes quickly.
   pub async fn write<S>(
      &self,
      cache: Cache,
      client: &Client,
      statement: &S,
      params: &[&(dyn ToSql + Sync)],
   ) -> Result<u64, Error>
   where
      S: ToStatement + Sync + ?Sized,
   {
      let err = match client.execute(statement, params).await {
         Ok(count) => return Ok(count),
         Err(err) => err,
      };
      let Some(damage) = Damage::from_error(&err) else {
         return Err(err);
      };
      let (done, completed) = oneshot::channel();
      let job = Fault {
         cache,
         damage,
         reported: Instant::now(),
         source: Source::Batch(done),
      };
      if self.faults.try_send(job).is_ok()
         && matches!(timeout(BATCH_PATIENCE, completed).await, Ok(Ok(true)))
      {
         return client.execute(statement, params).await;
      }
      Err(err)
   }
}

pub(in crate::cache::repair) async fn connect(url: &str) -> Result<Client, Error> {
   let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
   tokio::spawn(connection);
   client
      .batch_execute("SET lock_timeout = '500ms'; SET statement_timeout = '2s'")
      .await?;
   Ok(client)
}

/// Row jobs can reuse a connection. The session holding the maintenance
/// lock is never put here, even when there are many IDs to retry.
async fn row_client<'a>(url: &str, connection: &'a mut Option<Client>) -> Option<&'a Client> {
   if connection.as_ref().is_none_or(Client::is_closed) {
      match timeout(Duration::from_secs(5), connect(url)).await {
         Ok(Ok(client)) => *connection = Some(client),
         Ok(Err(err)) => {
            tracing::warn!("cache repair connection unavailable: {}", describe(&err));
            sleep(Duration::from_secs(1)).await;
            return None;
         },
         Err(_) => {
            tracing::warn!("cache repair connection timed out");
            return None;
         },
      }
   }
   connection.as_ref()
}

async fn run(url: &str, mut jobs: mpsc::Receiver<Job>, faults: mpsc::Sender<Fault>) {
   let mut connection = None;
   while let Some(job) = jobs.recv().await {
      if let Some(client) = row_client(url, &mut connection).await {
         handle(client, job, &faults).await;
      }
   }
}

async fn handle(client: &Client, job: Job, faults: &mpsc::Sender<Fault>) {
   let (cache, result) = match job {
      Job::Id(name, id) => (Cache::Ids, client.execute(DELETE_ID, &[&name, &id]).await),
      Job::Page(user, fetched, checksum) => {
         let deleted = client
            .execute(DELETE_PAGE, &[&user, &fetched, &checksum.as_ref()])
            .await;
         (Cache::Pages, deleted)
      },
      Job::Answer(kind, key, fetched, checksum) => {
         let deleted = client
            .execute(DELETE_ANSWER, &[&kind, &key, &fetched, &checksum.as_ref()])
            .await;
         (Cache::Answers, deleted)
      },
   };
   match result {
      Ok(0) => {},
      Ok(_) => tracing::warn!(table = cache.table(), "evicted a malformed cache row"),
      Err(err) => {
         tracing::warn!(
            table = cache.table(),
            "cache eviction failed: {}",
            describe(&err)
         );
         if let Some(damage) = Damage::from_error(&err) {
            let _ = faults.try_send(Fault {
               cache,
               damage,
               reported: Instant::now(),
               source: Source::Eviction,
            });
         }
      },
   }
}

struct Attempt {
   at:            Instant,
   damage:        Damage,
   healed:        bool,
   single_lookup: bool,
}

/// Coalesce queued reports using the time of the error, not the time it
/// finally reaches the worker. A refused heap rewrite must not suppress
/// a named index repair for the same cache.
async fn maintain(url: &str, mut reports: mpsc::Receiver<Fault>, limits: Limits) {
   let mut last = HashMap::<_, Attempt>::new();
   let mut retries = None;
   while let Some(fault) = reports.recv().await {
      let key = (fault.cache, matches!(fault.damage, Damage::Index(_)));
      let previous = last.get(&key);
      let same = previous.is_some_and(|attempt| attempt.damage == fault.damage);
      let healed = if let Some(attempt) = previous
         && fault.reported.saturating_duration_since(attempt.at) < REPAIR_COOLDOWN
      {
         same && attempt.healed
      } else {
         // A failed batch, writer or eviction cannot authorize a reset.
         // Require two independent single-key failures of the same block,
         // separated by the cooldown, before the final locked recheck.
         let lookup = match fault.source {
            Source::Read(probe) if probe.single_key() => Some(probe),
            _ => None,
         };
         let confirmation = lookup.filter(|_| {
            same && previous.is_some_and(|attempt| attempt.single_lookup && !attempt.healed)
         });
         let healed = repair_once(url, &fault, limits, confirmation).await;
         last.insert(key, Attempt {
            at: Instant::now(),
            damage: fault.damage,
            healed,
            single_lookup: lookup.is_some(),
         });
         healed
      };
      match fault.source {
         Source::Batch(done) => {
            let _ = done.send(healed);
         },
         Source::Id(name, id) if healed => {
            if let Some(client) = row_client(url, &mut retries).await
               && let Err(err) = retry_id(client, &name, &id).await
            {
               tracing::warn!("user id retry failed: {}", describe(&err));
            }
         },
         _ => {},
      }
   }
}

/// A newer upsert might have beaten this retry. Only fill the hole left by
/// the failed insert. Never feed a rejected retry back into maintenance.
async fn retry_id(client: &Client, name: &str, id: &str) -> Result<(), Error> {
   client
      .execute(
         "INSERT INTO public.user_ids (username, id) VALUES ($1, $2) ON CONFLICT (username) DO \
          NOTHING",
         &[&name, &id],
      )
      .await?;
   Ok(())
}

async fn repair_once(
   url: &str,
   fault: &Fault,
   limits: Limits,
   confirmation: Option<Probe>,
) -> bool {
   let table = fault.cache.table();
   tracing::error!(
      table,
      damage = ?fault.damage,
      "PostgreSQL cache damage; check storage and RAM"
   );
   let repair = async {
      let client = connect(url).await?;
      blocks::heal(client, fault.cache, &fault.damage, limits, confirmation).await
   };
   match timeout(REPAIR_LIMIT, repair).await {
      Ok(Ok(healed)) => healed,
      Ok(Err(err)) => {
         tracing::error!(table, "cache repair failed: {}", describe(&err));
         false
      },
      Err(_) => {
         tracing::error!(table, "cache repair timed out");
         false
      },
   }
}
