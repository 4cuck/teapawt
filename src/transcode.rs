use std::{
   collections::HashMap,
   io::{
      self,
      Write as _,
   },
   process::Stdio,
   sync::{
      Arc,
      Mutex,
      PoisonError,
   },
   time::Duration,
};

use bytes::Bytes;
use tempfile::NamedTempFile;
use tokio::{
   io::{
      AsyncRead,
      AsyncReadExt as _,
   },
   process::Command,
   sync::{
      OnceCell,
      Semaphore,
   },
   task::spawn_blocking,
   time::timeout,
};

use crate::api::HttpClient;

const MAX_TRANSCODE_INPUT_BYTES: usize = 100 * 1024 * 1024;
const MAX_GIF_BYTES: u64 = 100 * 1024 * 1024;
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(90);

type Conversion = Arc<OnceCell<Result<Bytes, String>>>;
type Inflight = Mutex<HashMap<String, Active>>;

#[derive(Default)]
struct Active {
   result:  Conversion,
   waiters: usize,
}

/// Only requests already waiting for the same conversion share its bytes.
/// A cancelled initializer lets the next waiter start, and a cancelled
/// last waiter leaves no entry behind.
struct Request<'a> {
   active: &'a Inflight,
   url:    &'a str,
   result: Conversion,
}

impl<'a> Request<'a> {
   fn join(active: &'a Inflight, url: &'a str) -> Self {
      let mut jobs = active.lock().unwrap_or_else(PoisonError::into_inner);
      let job = jobs.entry(url.to_owned()).or_default();
      job.waiters += 1;
      let result = Arc::clone(&job.result);
      drop(jobs);
      Self {
         active,
         url,
         result,
      }
   }
}

impl Drop for Request<'_> {
   fn drop(&mut self) {
      let mut jobs = self.active.lock().unwrap_or_else(PoisonError::into_inner);
      if let Some(job) = jobs.get_mut(self.url)
         && Arc::ptr_eq(&job.result, &self.result)
      {
         job.waiters -= 1;
         if job.waiters == 0 || job.result.initialized() {
            jobs.remove(self.url);
         }
      }
   }
}

pub struct GifTranscoder {
   http_client: HttpClient,
   semaphore:   Semaphore,
   inflight:    Inflight,
}

impl GifTranscoder {
   pub fn new(http_client: HttpClient) -> Self {
      Self {
         http_client,
         semaphore: Semaphore::new(8),
         inflight: Inflight::default(),
      }
   }

   pub async fn transcode(&self, mp4_url: &str) -> Result<Bytes, String> {
      let request = Request::join(&self.inflight, mp4_url);
      request
         .result
         .get_or_init(|| {
            async {
               self
                  .fetch_and_convert(mp4_url)
                  .await
                  .map_err(|err| err.to_string())
            }
         })
         .await
         .clone()
   }

   async fn fetch_and_convert(&self, mp4_url: &str) -> eyre::Result<Bytes> {
      let permit = self.semaphore.acquire().await?;
      let response = self
         .http_client
         .get(mp4_url)
         .await
         .map_err(|err| eyre::eyre!("Failed to fetch MP4: {err}"))?;

      let status = response.status();
      if !status.is_success() {
         drop(response);
         eyre::bail!("MP4 fetch returned {status}");
      }

      let bytes = response
         .bytes_limited(MAX_TRANSCODE_INPUT_BYTES)
         .await
         .map_err(|err| eyre::eyre!("Failed to read MP4 body: {err}"))?;
      let result = timeout(FFMPEG_TIMEOUT, convert(bytes))
         .await
         .map_err(|_| eyre::eyre!("ffmpeg gif transcode timed out"))?;
      drop(permit);
      result
   }
}

async fn convert(mp4: Bytes) -> eyre::Result<Bytes> {
   // MP4s with metadata at the end need seekable input. This private
   // scratch file is removed on return, error, timeout or cancellation.
   let input = spawn_blocking(move || {
      let mut file = NamedTempFile::new()?;
      file.write_all(&mp4)?;
      Ok::<_, io::Error>(file)
   })
   .await??;
   let mut child = Command::new("ffmpeg")
      .kill_on_drop(true)
      .args(["-nostdin", "-loglevel", "error", "-threads", "2", "-i"])
      .arg(input.path())
      .args([
         "-filter_complex_threads",
         "2",
         "-filter_complex",
         "[0:v]fps=15,scale=480:-1:flags=lanczos,split[a][b];[a]palettegen=stats_mode=diff[p];\
          [b][p]paletteuse=dither=bayer:bayer_scale=5",
         "-threads",
         "2",
         "-f",
         "gif",
         "pipe:1",
      ])
      .stdin(Stdio::null())
      .stdout(Stdio::piped())
      .stderr(Stdio::piped())
      .spawn()?;
   // Drain both pipes concurrently. Stop ffmpeg as soon as either cap is
   // exceeded; never write the resulting GIF to disk.
   let stdout = child.stdout.take().expect("piped ffmpeg stdout");
   let stderr = child.stderr.take().expect("piped ffmpeg stderr");
   let (gif, errors, status) = tokio::try_join!(
      read_limited(stdout, MAX_GIF_BYTES),
      read_limited(stderr, 64 * 1024),
      child.wait()
   )?;
   if !status.success() || gif.is_empty() {
      eyre::bail!(
         "ffmpeg gif transcode failed: {status}: {}",
         String::from_utf8_lossy(&errors)
      );
   }
   Ok(gif)
}

async fn read_limited(pipe: impl AsyncRead + Unpin, limit: u64) -> io::Result<Bytes> {
   let mut data = Vec::new();
   pipe.take(limit + 1).read_to_end(&mut data).await?;
   if data.len() as u64 > limit {
      return Err(io::Error::other("ffmpeg output exceeds size limit"));
   }
   Ok(Bytes::from(data))
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn only_overlapping_requests_share_a_conversion() {
      let active = Inflight::default();
      let first = Request::join(&active, "url");
      let waiter = Request::join(&active, "url");
      assert!(Arc::ptr_eq(&first.result, &waiter.result));
      drop(first); // cancelled; the other request can finish the job
      let last = Request::join(&active, "url");
      assert!(Arc::ptr_eq(&last.result, &waiter.result));
      waiter.result.set(Ok(Bytes::from_static(b"gif"))).unwrap();
      drop(waiter);
      assert!(active.lock().unwrap().is_empty());
      let next = Request::join(&active, "url");
      assert!(!next.result.initialized());
      drop(last); // must not remove the next request's new conversion
      assert_eq!(active.lock().unwrap().len(), 1);
      drop(next);
      assert!(active.lock().unwrap().is_empty());
   }

   #[tokio::test]
   async fn output_is_bounded_while_reading_the_pipe() {
      assert_eq!(read_limited(&b"123"[..], 3).await.unwrap(), b"123"[..]);
      let err = read_limited(&b"1234"[..], 3).await.unwrap_err();
      assert_eq!(err.to_string(), "ffmpeg output exceeds size limit");
   }

   #[tokio::test]
   #[ignore = "requires ffmpeg with lavfi and MPEG-4 support"]
   async fn ffmpeg_returns_a_gif_on_stdout() {
      let source = Command::new("ffmpeg")
         .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=32x32:d=0.2",
            "-c:v",
            "mpeg4",
            "-movflags",
            "frag_keyframe+empty_moov",
            "-f",
            "mp4",
            "pipe:1",
         ])
         .output()
         .await
         .unwrap();
      assert!(
         source.status.success(),
         "{}",
         String::from_utf8_lossy(&source.stderr)
      );
      let bytes = convert(source.stdout.into()).await.unwrap();
      assert!(bytes.starts_with(b"GIF89a"));
      assert!(bytes.ends_with(b";"));
      let err = convert(Bytes::from_static(b"not video")).await.unwrap_err();
      assert!(err.to_string().contains("ffmpeg gif transcode failed"));
   }
}
