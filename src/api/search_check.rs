//! Verify unchecked search accounts independently of visitor traffic.

use std::time::Duration;

use ring::rand::{
   SecureRandom as _,
   SystemRandom,
};
use tokio::time::{
   Instant,
   sleep,
   sleep_until,
   timeout,
};

use super::{
   ApiClient,
   client::search_answer_is_empty,
   endpoints,
   schema::SearchTimelineData,
};
use crate::error::{
   Error,
   Result,
};

const WORDS: [&str; 40] = [
   "pets", "music", "football", "recipes", "movies", "weather", "coffee", "travel", "dogs", "cats",
   "memes", "gaming", "basketball", "art", "photography", "cars", "books", "fashion", "fitness",
   "space", "history", "gardening", "pizza", "hiking", "anime", "baking", "soccer", "nature",
   "comedy", "science", "camping", "tennis", "sneakers", "makeup", "guitar", "fishing", "beach",
   "running", "design", "christmas",
];
const CHECK_GAP: Duration = Duration::from_secs(10);
const CHECK_EVERY: Duration = Duration::from_mins(30);
const CHECK_TIMEOUT: Duration = Duration::from_secs(25);
const RECOVER_GAP: Duration = Duration::from_secs(20);

#[expect(
   clippy::multiple_inherent_impl,
   reason = "the search check is split from GraphQL endpoint methods"
)]
impl ApiClient {
   pub fn spawn_search_check(&self) {
      let client = self.clone();
      tokio::spawn(async move {
         loop {
            client.check_search_accounts().await;
            client.recover_demoted_search_accounts().await;
            // Until the next scan, an account the pool moves into a search
            // pool is checked as it arrives: it is counted out of that pool
            // and serves no search before it has been. It alone is asked.
            // The scan of every unverified account, and the demoted ones
            // tried again after it, keep to their half hour however many
            // arrive, so no account is asked the more often for it.
            let next_scan = Instant::now() + CHECK_EVERY;
            loop {
               tokio::select! {
                  () = sleep_until(next_scan) => break,
                  () = client.search_check_wakeup.notified() => break,
                  arrived = client.sessions.search_arrivals() => {
                     client.check_arrivals(arrived).await;
                  },
               }
            }
         }
      });
   }

   async fn check_search_accounts(&self) {
      let ids = self
         .sessions
         .search_audit_ids(endpoints::GRAPH_SEARCH_TIMELINE)
         .await;
      self
         .check_accounts(ids, "checking which accounts X lets search")
         .await;
   }

   /// Check the accounts the pool has just moved into a search pool, the
   /// ones of them that still wait for it: a scan, or an operator, can have
   /// got to one first, and one that is resting is left to the scan.
   async fn check_arrivals(&self, arrived: Vec<i64>) {
      let waiting = self
         .sessions
         .search_audit_ids(endpoints::GRAPH_SEARCH_TIMELINE)
         .await;
      let ids = arrived
         .into_iter()
         .filter(|id| waiting.contains(id))
         .collect();
      self
         .check_accounts(ids, "checking the accounts moved into search")
         .await;
   }

   /// Ask each of `ids` for a search, [`CHECK_GAP`] apart, and record what X
   /// answered it.
   async fn check_accounts(&self, ids: Vec<i64>, what: &'static str) {
      let api = endpoints::GRAPH_SEARCH_TIMELINE;
      if ids.is_empty() {
         return;
      }
      tracing::info!(count = ids.len(), "{what}");
      let (mut allowed, mut demoted, mut rejected, mut unknown) =
         (0_usize, 0_usize, 0_usize, 0_usize);
      for id in ids {
         match timeout(CHECK_TIMEOUT, self.search_as(id)).await {
            Ok(Ok(true)) => {
               self.sessions.mark_verified(id, api).await;
               self.sessions.record_tweet_search_ok(id, true);
               allowed += 1;
            },
            Ok(Err(Error::AccountRefused)) => {
               // `graphql_attempt` already marked the account suspended and
               // moved it to the view pool on `LatestTabSrpDenySuspendedUsers`.
               demoted += 1;
            },
            Ok(Err(Error::SearchTimelineFailed)) if self.sessions.tweet_search_healthy() => {
               self
                  .sessions
                  .demote_to_view(
                     id,
                     Some(crate::stats::Restriction::SearchBanned),
                     "Search audit failed with Internal server error",
                  )
                  .await;
               demoted += 1;
            },
            Ok(Err(Error::SessionRejected(_))) => {
               self.sessions.mark_rejected(id).await;
               rejected += 1;
            },
            _ => unknown += 1,
         }
         sleep(CHECK_GAP).await;
      }
      tracing::info!(allowed, demoted, rejected, unknown, "search check done");
   }

   async fn recover_demoted_search_accounts(&self) {
      let ids = self.sessions.demoted_search_candidates(8).await;
      if ids.is_empty() {
         return;
      }
      let mut reinstated = 0_usize;
      for id in ids {
         match timeout(CHECK_TIMEOUT, self.probe_search_capable(id)).await {
            Ok(Ok(true)) => {
               self.sessions.reinstate(id).await;
               self
                  .sessions
                  .mark_verified(id, endpoints::GRAPH_SEARCH_TIMELINE)
                  .await;
               self.sessions.record_tweet_search_ok(id, true);
               reinstated += 1;
            },
            Ok(Err(Error::AccountRefused)) => {
               // `LatestTabSrpDenySuspendedUsers`: `graphql_attempt` already
               // marked the account suspended so `demoted_search_candidates`
               // stops re-probing it.
            },
            Ok(Err(Error::SessionRejected(_))) => {
               self.sessions.mark_rejected(id).await;
               self.sessions.clear_demoted_from_search(id).await;
            },
            Ok(Err(Error::IpThrottled | Error::RateLimited)) => break,
            _ => {},
         }
         sleep(RECOVER_GAP).await;
      }
      if reinstated != 0 {
         tracing::info!(reinstated, "recovered demoted search accounts");
      }
   }

   /// The words and the tab an account is checked with. For one the register
   /// tool made this can be its first search here, so it is asked what someone
   /// might ask, on the tab the app opens, and not what every other is asked.
   pub(super) fn check_search(&self, session_id: i64) -> (&'static str, &'static str) {
      if !self.sessions.is_registered(session_id) {
         return ("news", "Latest");
      }
      let mut raw = [0_u8; 2];
      let _ = SystemRandom::new().fill(&mut raw);
      (WORDS[usize::from(u16::from_le_bytes(raw)) % WORDS.len()], "Top")
   }

   async fn search_as(&self, session_id: i64) -> Result<bool> {
      let api = self.search_probe_endpoint_for(self.sessions.is_registered(session_id));
      let session = self.sessions.acquire_id(session_id, api).await?;
      let (words, tab) = self.check_search(session_id);
      self
         .graphql_request_inner::<SearchTimelineData>(
            &session,
            api,
            &endpoints::search_vars(words, None, tab),
            endpoints::SEARCH_FEATURES,
            None,
         )
         .await
         .map(|(_, body)| !search_answer_is_empty(&body.text()))
   }
}
