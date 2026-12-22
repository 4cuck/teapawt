//! Upstream events that happen hundreds of times a minute. The per-minute
//! report prints counts so warnings and errors are not buried under them.
//! Unclassified 403s are counted only, with no per-request log.

use std::{
   fmt::Write as _,
   sync::atomic::{
      AtomicU64,
      Ordering,
   },
   time::Duration,
};

#[derive(Debug, Clone, Copy)]
pub enum Event {
   /// API headers missed their deadline.
   HeaderStall,
   /// The first connection answered after all.
   LateHeaders,
   /// Neither connection answered in time.
   StalledTwice,
   /// Media headers missed their deadline.
   MediaStall,
   /// Local HTTP/1 stream capacity, separate from a slow media server.
   MediaQueued,
   MediaWaitMs,
   MediaQueueTimeout,
   BodyTimeout,
   /// X refused an account a call with a bare 429 and the account rests.
   Bare429,
   /// X's edge refused a call with a 429 of its own: its rate-limit page,
   /// which is never the account's doing, or an address it turned away.
   Edge429,
   /// An answer came with a `backoff-policy` header, which X's web client
   /// obeys by holding its calls back.
   BackoffAsked,
   /// A 429 carrying the account's own window.
   Account429,
   /// An upstream 403 with no more specific classification.
   UpstreamForbidden,
   /// X refused an account a call it made as X's Android app. Many a minute
   /// say that X no longer takes the web client's cookies from the app.
   AppRefused,
   /// A call moved to another account.
   SessionRetry,
   /// X answered a search with an empty page or an empty 404.
   SearchEmpty,
   /// A search account answered nothing while another account got results.
   SearchRested,
   /// X failed a search on its own side and said so in the answer.
   SearchFailed,
   /// X refused a search as a bad request: its cursor or its query.
   SearchRejected,
   /// A successful metadata request does not imply successful playback.
   BroadcastInvalidMetadata,
   BroadcastMissingKey,
   BroadcastStatusFailed,
   BroadcastMissingPlaylist,
   BroadcastReady,
}

impl Event {
   const ALL: [Self; 24] = [
      Self::HeaderStall,
      Self::LateHeaders,
      Self::StalledTwice,
      Self::MediaStall,
      Self::MediaQueued,
      Self::MediaWaitMs,
      Self::MediaQueueTimeout,
      Self::BodyTimeout,
      Self::Bare429,
      Self::Edge429,
      Self::BackoffAsked,
      Self::Account429,
      Self::UpstreamForbidden,
      Self::AppRefused,
      Self::SessionRetry,
      Self::SearchEmpty,
      Self::SearchRested,
      Self::SearchFailed,
      Self::SearchRejected,
      Self::BroadcastInvalidMetadata,
      Self::BroadcastMissingKey,
      Self::BroadcastStatusFailed,
      Self::BroadcastMissingPlaylist,
      Self::BroadcastReady,
   ];

   const fn label(self) -> &'static str {
      match self {
         Self::HeaderStall => "header stalls",
         Self::LateHeaders => "late headers",
         Self::StalledTwice => "stalled twice",
         Self::MediaStall => "media stalls",
         Self::MediaQueued => "media slot waits",
         Self::MediaWaitMs => "ms queued for media slots",
         Self::MediaQueueTimeout => "media slot timeouts",
         Self::BodyTimeout => "body timeouts",
         Self::Bare429 => "bare 429s",
         Self::Edge429 => "edge 429s",
         Self::BackoffAsked => "answers asking for backoff",
         Self::Account429 => "account 429s",
         Self::UpstreamForbidden => "unclassified 403s",
         Self::AppRefused => "calls refused as the Android app",
         Self::SessionRetry => "session retries",
         Self::SearchEmpty => "empty searches",
         Self::SearchRested => "searches rested",
         Self::SearchFailed => "searches X failed",
         Self::SearchRejected => "searches X rejected",
         Self::BroadcastInvalidMetadata => "invalid broadcast metadata responses",
         Self::BroadcastMissingKey => "broadcasts missing a media key",
         Self::BroadcastStatusFailed => "broadcast status requests failed",
         Self::BroadcastMissingPlaylist => "broadcasts missing a usable playlist",
         Self::BroadcastReady => "broadcast playlists resolved",
      }
   }
}

/// Counts since the last report, by [`Event`].
pub struct LogEvents([AtomicU64; Event::ALL.len()]);

impl LogEvents {
   const fn new() -> Self {
      Self([const { AtomicU64::new(0) }; Event::ALL.len()])
   }

   fn note(&self, event: Event) {
      self.0[event as usize].fetch_add(1, Ordering::Relaxed);
   }

   /// `"12 header stalls, 3 bare 429s"`, leaving out what did not happen, and
   /// the counts reset. `None` when nothing happened.
   fn report(&self) -> Option<String> {
      let mut line = String::new();
      for (event, count) in Event::ALL
         .into_iter()
         .map(|event| (event, self.0[event as usize].swap(0, Ordering::Relaxed)))
         .filter(|&(_, count)| count > 0)
      {
         let separator = if line.is_empty() { "" } else { ", " };
         let _ = write!(line, "{separator}{count} {}", event.label());
      }
      (!line.is_empty()).then_some(line)
   }
}

/// Shared by every client, the media one included.
static EVENTS: LogEvents = LogEvents::new();

pub fn note(event: Event) {
   EVENTS.note(event);
}

pub fn media_wait(wait: Duration) {
   note(Event::MediaQueued);
   let millis = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX);
   EVENTS.0[Event::MediaWaitMs as usize].fetch_add(millis, Ordering::Relaxed);
}

pub fn report() -> Option<String> {
   EVENTS.report()
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn every_event_has_its_own_counter() {
      for (index, event) in Event::ALL.into_iter().enumerate() {
         assert_eq!(event as usize, index, "{event:?}");
      }
   }

   #[test]
   fn a_report_lists_what_happened_and_resets() {
      let events = LogEvents::new();
      assert_eq!(events.report(), None);
      events.note(Event::HeaderStall);
      events.note(Event::HeaderStall);
      events.note(Event::Bare429);
      assert_eq!(
         events.report().as_deref(),
         Some("2 header stalls, 1 bare 429s")
      );
      assert_eq!(events.report(), None);
   }

   #[test]
   fn upstream_denials_report_only_a_count_and_reset_each_minute() {
      let events = LogEvents::new();
      events.note(Event::UpstreamForbidden);
      events.note(Event::UpstreamForbidden);
      assert_eq!(events.report().as_deref(), Some("2 unclassified 403s"));
      assert_eq!(events.report(), None);
   }

   #[test]
   fn broadcast_reports_separate_status_failures_from_missing_playlists() {
      let events = LogEvents::new();
      events.note(Event::BroadcastMissingKey);
      events.note(Event::BroadcastStatusFailed);
      events.note(Event::BroadcastMissingPlaylist);
      events.note(Event::BroadcastReady);
      events.note(Event::BroadcastReady);
      assert_eq!(
         events.report().as_deref(),
         Some(
            "1 broadcasts missing a media key, 1 broadcast status requests failed, 1 broadcasts \
             missing a usable playlist, 2 broadcast playlists resolved"
         )
      );
      assert_eq!(events.report(), None);
   }

   #[test]
   fn a_rejected_search_is_counted_apart_from_a_failed_one() {
      let events = LogEvents::new();
      events.note(Event::SearchFailed);
      events.note(Event::SearchRejected);
      events.note(Event::SearchRejected);
      assert_eq!(
         events.report().as_deref(),
         Some("1 searches X failed, 2 searches X rejected")
      );
   }
}
