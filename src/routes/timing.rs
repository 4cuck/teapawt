//! One admission queue and one deadline across all routes. The permit covers
//! work up to the response head, not a visitor draining a video stream.

use std::{
   cmp::Reverse,
   collections::{
      BTreeMap,
      VecDeque,
   },
   pin::Pin,
   sync::{
      Arc,
      Mutex,
      PoisonError,
   },
   task::{
      Context,
      Poll,
   },
   time::Duration,
};

use axum::{
   body::{
      Body,
      Bytes,
   },
   extract::{
      MatchedPath,
      Request,
      State,
   },
   http::{
      Method,
      StatusCode,
   },
   middleware::Next,
   response::{
      IntoResponse as _,
      Response,
   },
};
use http_body::{
   Body as HttpBody,
   Frame,
   SizeHint,
};
use serde::Serialize;
use tokio::{
   sync::{
      OwnedSemaphorePermit,
      Semaphore,
   },
   time::{
      Instant,
      sleep_until,
   },
};

const REQUEST_LIMIT: Duration = Duration::from_secs(45);
const RECENT: Duration = Duration::from_secs(60);
pub const SAMPLES: usize = 1024;

pub struct Admission {
   slots:   Semaphore,
   // Idle sockets must not hold the permits needed to serve HTTP or run
   // their own operations. Bound them separately by the same server limit.
   sockets: Arc<Semaphore>,
   // Only route templates, never raw URLs, query strings or visitor IDs.
   recent:  Mutex<BTreeMap<String, VecDeque<Sample>>>,
}

#[derive(Clone, Copy)]
struct Sample {
   at:         Instant,
   queued:     u32,
   ready:      u32,
   total:      u32,
   timeout:    bool,
   incomplete: bool,
}

/// Each triple is p50 / p95 / p99. This live window is independent of the
/// historical search counters, which stop when a response is ready.
#[derive(Serialize)]
pub struct RouteTiming {
   pub route:      String,
   pub samples:    usize,
   pub timeouts:   usize,
   pub incomplete: usize,
   pub queue_ms:   [u32; 3],
   pub handler_ms: [u32; 3],
   pub body_ms:    [u32; 3],
   pub total_ms:   [u32; 3],
}

impl Admission {
   pub fn new(max: usize) -> Self {
      Self {
         slots:   Semaphore::new(max),
         sockets: Arc::new(Semaphore::new(max)),
         recent:  Mutex::default(),
      }
   }

   pub(super) fn try_socket(&self) -> Option<OwnedSemaphorePermit> {
      Arc::clone(&self.sockets).try_acquire_owned().ok()
   }

   fn record(&self, path: &str, sample: Sample) {
      let mut routes = self.recent.lock().unwrap_or_else(PoisonError::into_inner);
      let Some(recent) = routes.get_mut(path) else {
         routes.insert(path.to_owned(), VecDeque::from([sample]));
         return;
      };
      if recent.len() == SAMPLES {
         recent.pop_front();
      }
      recent.push_back(sample);
      drop(routes);
   }

   pub fn snapshot(&self) -> Vec<RouteTiming> {
      // Do not compute percentiles under the request-side lock.
      let routes = self
         .recent
         .lock()
         .unwrap_or_else(PoisonError::into_inner)
         .clone();
      let now = Instant::now();
      let mut rows = Vec::new();
      for (route, mut samples) in routes {
         samples.retain(|sample| now.saturating_duration_since(sample.at) < RECENT);
         if samples.is_empty() {
            continue;
         }
         let percentiles = |field: fn(&Sample) -> u32| {
            let mut values: Vec<_> = samples.iter().map(field).collect();
            values.sort_unstable();
            [50, 95, 99].map(|percent| values[(values.len() * percent).div_ceil(100) - 1])
         };
         rows.push(RouteTiming {
            route,
            samples: samples.len(),
            timeouts: samples.iter().filter(|sample| sample.timeout).count(),
            incomplete: samples.iter().filter(|sample| sample.incomplete).count(),
            queue_ms: percentiles(|sample| sample.queued),
            handler_ms: percentiles(|sample| sample.ready - sample.queued),
            body_ms: percentiles(|sample| sample.total - sample.ready),
            total_ms: percentiles(|sample| sample.total),
         });
      }
      rows.sort_by_key(|row| Reverse(row.samples));
      rows
   }
}

struct Timer {
   admission: Arc<Admission>,
   path:      Option<MatchedPath>,
   start:     Instant,
   admitted:  Option<Instant>,
   ready:     Option<Instant>,
   timeout:   bool,
   complete:  bool,
}

impl Drop for Timer {
   fn drop(&mut self) {
      // Also runs if a queued request, handler or response body is dropped.
      let at = Instant::now();
      let elapsed =
         |end: Instant| u32::try_from((end - self.start).as_millis()).unwrap_or(u32::MAX);
      let ready = self.ready.unwrap_or(at);
      self.admission.record(
         self
            .path
            .as_ref()
            .map_or("(unmatched)", MatchedPath::as_str),
         Sample {
            at,
            queued: elapsed(self.admitted.unwrap_or(ready)),
            ready: elapsed(ready),
            total: elapsed(at),
            timeout: self.timeout,
            incomplete: !self.complete,
         },
      );
   }
}

pub async fn admit(
   State(admission): State<Arc<Admission>>,
   request: Request,
   next: Next,
) -> Response {
   let head = request.method() == Method::HEAD;
   let mut timer = Timer {
      start: Instant::now(),
      admission,
      path: request.extensions().get::<MatchedPath>().cloned(),
      admitted: None,
      ready: None,
      timeout: false,
      complete: false,
   };
   let response = tokio::select! {
      biased;
      () = sleep_until(timer.start + REQUEST_LIMIT) => {
         if timer.path.as_ref().is_some_and(|path| super::json_api::owns(path.as_str())) {
            super::json_api::request_timeout()
         } else {
            let mut response = StatusCode::REQUEST_TIMEOUT.into_response();
            super::import::no_store(response.headers_mut());
            response
         }
      },
      response = async {
         let _permit = timer.admission.slots.acquire().await.expect("admission never closes");
         timer.admitted = Some(Instant::now());
         next.run(request).await
      } => response,
   };
   timer.ready = Some(Instant::now());
   timer.timeout = response.status() == StatusCode::REQUEST_TIMEOUT;
   if head || response.body().is_end_stream() {
      timer.complete = true;
      return response;
   }
   response.map(|inner| {
      Body::new(TimedBody {
         inner,
         timer: Some(timer),
      })
   })
}

/// Observe the last frame handed to the HTTP server, without buffering,
/// changing content length, or holding an admission slot while streaming.
struct TimedBody {
   inner: Body,
   timer: Option<Timer>,
}

impl HttpBody for TimedBody {
   type Data = Bytes;
   type Error = axum::Error;

   fn poll_frame(
      mut self: Pin<&mut Self>,
      cx: &mut Context<'_>,
   ) -> Poll<Option<Result<Frame<Bytes>, axum::Error>>> {
      let frame = Pin::new(&mut self.inner).poll_frame(cx);
      if let Poll::Ready(ref result) = frame {
         let failed = matches!(result, Some(Err(_)));
         if (failed || result.is_none() || self.inner.is_end_stream())
            && let Some(mut timer) = self.timer.take()
         {
            timer.complete = !failed;
         }
      }
      frame
   }

   fn is_end_stream(&self) -> bool {
      self.inner.is_end_stream()
   }

   fn size_hint(&self) -> SizeHint {
      self.inner.size_hint()
   }
}

#[cfg(test)]
mod tests {
   use axum::{
      Router,
      body::to_bytes,
      middleware,
      routing::get,
   };
   use tokio::time::{
      advance,
      sleep,
      timeout,
   };
   use tower::ServiceExt as _;

   use super::*;

   fn request(url: &str) -> Request {
      Request::builder().uri(url).body(Body::empty()).unwrap()
   }

   fn router(admission: &Arc<Admission>) -> Router {
      Router::new()
         .route(
            "/first",
            get(|| async { sleep(Duration::from_secs(25)).await }),
         )
         .route(
            "/{id}",
            get(|| {
               async {
                  sleep(Duration::from_secs(21)).await;
                  "second"
               }
            }),
         )
         .layer(middleware::from_fn_with_state(Arc::clone(admission), admit))
   }

   #[tokio::test(start_paused = true)]
   async fn separate_routes_share_capacity_and_queue_time_uses_the_handler_deadline() {
      let admission = Arc::new(Admission::new(1));
      let app = router(&admission);
      let start = Instant::now();
      let (first, second) = tokio::join!(
         biased;
         app.clone().oneshot(request("/first")),
         app.oneshot(request("/alice?never=recorded")),
      );
      assert_eq!(first.unwrap().status(), StatusCode::OK);
      assert_eq!(second.unwrap().status(), StatusCode::REQUEST_TIMEOUT);
      assert_eq!(start.elapsed(), REQUEST_LIMIT);
      let rows = admission.snapshot();
      let queued = rows.iter().find(|row| row.route == "/{id}").unwrap();
      assert_eq!(queued.queue_ms, [25_000; 3]);
      assert_eq!(queued.handler_ms, [20_000; 3]);
      assert_eq!(queued.timeouts, 1);
      assert_eq!(admission.slots.available_permits(), 1);
   }

   #[tokio::test(start_paused = true)]
   async fn timeout_can_expire_entirely_in_queue() {
      let admission = Arc::new(Admission::new(1));
      let _hold = admission.slots.acquire().await.unwrap();
      let response = router(&admission).oneshot(request("/first")).await.unwrap();
      assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
      let rows = admission.snapshot();
      assert_eq!(rows[0].queue_ms, [45_000; 3]);
      assert_eq!(rows[0].handler_ms, [0; 3]);
   }

   #[tokio::test(start_paused = true)]
   async fn queued_api_timeouts_keep_the_error_envelope_and_cancellations_are_visible() {
      let admission = Arc::new(Admission::new(1));
      let _hold = admission.slots.acquire().await.unwrap();
      let app = Router::new()
         .route("/api/search", get(|| async { "unreachable" }))
         .layer(middleware::from_fn_with_state(
            Arc::clone(&admission),
            admit,
         ));
      let cancelled = app.clone().oneshot(request("/api/search?q=test"));
      timeout(Duration::from_secs(1), cancelled)
         .await
         .unwrap_err();
      let response = app.oneshot(request("/api/search?q=test")).await.unwrap();
      assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
      assert_eq!(response.headers()["cache-control"], "private, no-store");
      let body = to_bytes(response.into_body(), 1024).await.unwrap();
      let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
      assert_eq!(json["errors"][0]["code"], "timeout");
      let rows = admission.snapshot();
      assert_eq!(rows[0].route, "/api/search");
      assert_eq!(rows[0].timeouts, 1);
      assert_eq!(rows[0].incomplete, 1);
      assert_eq!(rows[0].queue_ms, [1000, 45_000, 45_000]);
   }

   #[tokio::test(start_paused = true)]
   async fn bodies_release_slots_at_headers_but_are_timed_until_drained_or_dropped() {
      let admission = Arc::new(Admission::new(1));
      let app = router(&admission);
      let response = app.clone().oneshot(request("/alice")).await.unwrap();
      assert_eq!(admission.slots.available_permits(), 1);
      assert_eq!(response.body().size_hint().exact(), Some(6));
      advance(Duration::from_secs(2)).await;
      assert_eq!(to_bytes(response.into_body(), 16).await.unwrap(), "second");
      drop(app.oneshot(request("/bob")).await.unwrap());
      let rows = admission.snapshot();
      assert_eq!(rows.len(), 1);
      assert_eq!(rows[0].samples, 2);
      assert_eq!(rows[0].incomplete, 1);
      assert_eq!(rows[0].body_ms, [0, 2000, 2000]);
      assert_eq!(rows[0].total_ms, [21_000, 23_000, 23_000]);
      advance(RECENT).await;
      assert!(admission.snapshot().is_empty());
   }
}
