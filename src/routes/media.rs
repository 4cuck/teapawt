use axum::{
   Router,
   body::Body,
   extract::{
      Path,
      State,
   },
   http::{
      HeaderMap,
      StatusCode,
      Uri,
      header,
   },
   response::{
      IntoResponse as _,
      Response,
   },
   routing::get,
};
use http_body_util::Limited;
use tokio::fs;

use crate::{
   AppState,
   error::{
      Error,
      Result,
   },
   types::{
      CLOUDFLARE_VIDEO_CACHE_BYTES,
      VIDEO_CACHE_LIMIT_MESSAGE,
   },
   utils::{
      formatters,
      hmac,
   },
};

const MAX_IMAGE_BYTES: usize = 25 * 1024 * 1024;
const MAX_VIDEO_BYTES: usize = CLOUDFLARE_VIDEO_CACHE_BYTES as usize;
const MAX_GIF_BYTES: u64 = 100 * 1024 * 1024;
/// Largest playlist relayed. The recording of a three-hour Space lists 3,300
/// segments in a third of a megabyte.
const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
const PLAYLIST_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";

#[derive(Clone, Copy)]
enum MediaKind {
   Image,
   Video,
}

pub fn router() -> Router<AppState> {
   Router::new()
      .route("/pic/{url}", get(pic_proxy))
      .route("/pic/enc/{url}", get(pic_proxy_encoded))
      .route("/pic/orig/{url}", get(pic_orig_proxy))
      .route("/pic/orig/enc/{url}", get(pic_orig_proxy_encoded))
      .route("/video/{sig}/{url}", get(video_proxy))
      .route("/video/enc/{sig}/{url}", get(video_proxy_encoded))
      .route("/video/hls/{sig}/{url}", get(hls_playlist))
      .route("/video/hls/enc/{sig}/{url}", get(hls_playlist_encoded))
      .route("/gif/{sig}/{url}", get(gif_proxy))
      .route("/gif/enc/{sig}/{url}", get(gif_proxy_encoded))
}

async fn pic_proxy(State(state): State<AppState>, Path(url): Path<String>) -> Result<Response> {
   // Reject amplify_video URLs to prevent video thumbnails from being matched
   if url.contains("/amplify_video/") {
      return Err(Error::InvalidUrl("Not an image URL".into()));
   }
   proxy_image(&state, &url, false).await
}

async fn pic_proxy_encoded(
   State(state): State<AppState>,
   Path(url): Path<String>,
) -> Result<Response> {
   let decoded = formatters::base64_decode_url(&url)
      .ok_or_else(|| Error::InvalidUrl("Invalid base64 encoding".into()))?;
   if decoded.contains("/amplify_video/") {
      return Err(Error::InvalidUrl("Not an image URL".into()));
   }
   proxy_image(&state, &decoded, false).await
}

async fn pic_orig_proxy(
   State(state): State<AppState>,
   Path(url): Path<String>,
) -> Result<Response> {
   if url.contains("/amplify_video/") {
      return Err(Error::InvalidUrl("Not an image URL".into()));
   }
   proxy_image(&state, &url, true).await
}

async fn pic_orig_proxy_encoded(
   State(state): State<AppState>,
   Path(url): Path<String>,
) -> Result<Response> {
   let decoded = formatters::base64_decode_url(&url)
      .ok_or_else(|| Error::InvalidUrl("Invalid base64 encoding".into()))?;
   if decoded.contains("/amplify_video/") {
      return Err(Error::InvalidUrl("Not an image URL".into()));
   }
   proxy_image(&state, &decoded, true).await
}

async fn video_proxy(
   State(state): State<AppState>,
   req_headers: HeaderMap,
   Path((sig, url)): Path<(String, String)>,
) -> Result<Response> {
   // URL-decode the URL first
   let decoded_url = percent_encoding::percent_decode_str(&url)
      .decode_utf8()
      .map_err(|_| Error::InvalidUrl("Invalid URL encoding".into()))?
      .to_string();

   // Verify HMAC signature using utility function
   if !hmac::verify(&decoded_url, &sig, &state.config.config.hmac_key) {
      return Err(Error::HmacVerification);
   }

   proxy_video(&state, &decoded_url, &req_headers).await
}

async fn video_proxy_encoded(
   State(state): State<AppState>,
   req_headers: HeaderMap,
   Path((sig, url)): Path<(String, String)>,
) -> Result<Response> {
   let decoded = formatters::base64_decode_url(&url)
      .ok_or_else(|| Error::InvalidUrl("Invalid base64 encoding".into()))?;

   // Verify HMAC signature using utility function
   if !hmac::verify(&decoded, &sig, &state.config.config.hmac_key) {
      return Err(Error::HmacVerification);
   }

   proxy_video(&state, &decoded, &req_headers).await
}

async fn hls_playlist(
   State(state): State<AppState>,
   Path((sig, url)): Path<(String, String)>,
) -> Result<Response> {
   let decoded = percent_encoding::percent_decode_str(&url)
      .decode_utf8()
      .map_err(|_| Error::InvalidUrl("Invalid URL encoding".into()))?
      .to_string();
   relay_playlist(&state, &decoded, &sig).await
}

async fn hls_playlist_encoded(
   State(state): State<AppState>,
   Path((sig, url)): Path<(String, String)>,
) -> Result<Response> {
   let decoded = formatters::base64_decode_url(&url)
      .ok_or_else(|| Error::InvalidUrl("Invalid base64 encoding".into()))?;
   relay_playlist(&state, &decoded, &sig).await
}

/// Fetch an HLS playlist and hand it back with every address in it pointed
/// at this instance.
///
/// X's stream CDN answers `403 invalid Origin` to a request that carries any
/// origin but X's own, for the playlist and for each segment, so a player on
/// a page here cannot load either one itself. Signed links mean only a
/// playlist this instance named can be asked for.
async fn relay_playlist(state: &AppState, url: &str, sig: &str) -> Result<Response> {
   let hmac_key = &state.config.config.hmac_key;
   if !hmac::verify(&formatters::hls_signing_input(url), sig, hmac_key) {
      return Err(Error::HmacVerification);
   }
   validate_media_url(url, MediaKind::Video)?;
   if !is_playlist_url(url) {
      return Err(Error::InvalidUrl("Not a playlist URL".into()));
   }

   let response = state.http_client.get(url).await?;
   if !response.status().is_success() {
      return Err(Error::InvalidUrl(format!(
         "Playlist fetch failed: {}",
         response.status()
      )));
   }
   ensure_content_length_under(response.headers(), MAX_PLAYLIST_BYTES as u64)?;
   let bytes = response.bytes_limited(MAX_PLAYLIST_BYTES).await?;
   let playlist = str::from_utf8(&bytes)
      .ok()
      .filter(|text| text.trim_start().starts_with("#EXTM3U"))
      .ok_or_else(|| Error::InvalidUrl("upstream did not return a playlist".into()))?;

   let body = rewrite_playlist(playlist, url, hmac_key, state.config.config.base64_media);
   // A finished recording never changes. A live playlist, and a master
   // playlist that may point at one, has to be read again every few seconds.
   let cache = if playlist.contains("#EXT-X-ENDLIST") {
      "public, max-age=3600"
   } else {
      "no-store"
   };
   Response::builder()
      .status(StatusCode::OK)
      .header(header::CONTENT_TYPE, PLAYLIST_CONTENT_TYPE)
      .header(header::CACHE_CONTROL, cache)
      .body(Body::from(body))
      .map_err(|err| Error::Internal(format!("build playlist response: {err}")))
}

/// Whether `url` names an HLS playlist: its path ends in `.m3u8`.
fn is_playlist_url(url: &str) -> bool {
   url.split(['?', '#'])
      .next()
      .and_then(|path| path.rsplit_once('.'))
      .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("m3u8"))
}

/// `playlist` with every address it names replaced by a signed link to this
/// instance: `/video/hls` for another playlist, `/video` for a segment.
///
/// An address that cannot be relayed (another host, plain HTTP) is left as it
/// was written. It then resolves against this instance and loads nothing,
/// which is the same outcome the CDN would give a player here.
fn rewrite_playlist(
   playlist: &str,
   playlist_url: &str,
   hmac_key: &str,
   base64_media: bool,
) -> String {
   let relay = |reference: &str| {
      let absolute = resolve_reference(playlist_url, reference)?;
      validate_media_url(&absolute, MediaKind::Video).ok()?;
      Some(if is_playlist_url(&absolute) {
         formatters::get_hls_url(&absolute, hmac_key, base64_media)
      } else {
         formatters::get_vid_url(&absolute, hmac_key, base64_media, true)
      })
   };

   let mut out = String::with_capacity(playlist.len().saturating_mul(3));
   for line in playlist.lines() {
      if line.starts_with('#') {
         // A tag names a file in a quoted attribute: the map of an fMP4
         // stream, a key, an alternate rendition.
         rewrite_uri_attributes(line, relay, &mut out);
      } else if let Some(relayed) = relay(line) {
         out.push_str(&relayed);
      } else {
         out.push_str(line);
      }
      out.push('\n');
   }
   out
}

/// Copy a tag line to `out`, relaying the value of each `URI="…"` on it.
fn rewrite_uri_attributes(line: &str, relay: impl Fn(&str) -> Option<String>, out: &mut String) {
   const MARK: &str = "URI=\"";
   let mut rest = line;
   while let Some(found) = rest.find(MARK) {
      let value_at = found + MARK.len();
      let Some(length) = rest[value_at..].find('"') else {
         break;
      };
      let value = &rest[value_at..value_at + length];
      out.push_str(&rest[..value_at]);
      match relay(value) {
         Some(relayed) => out.push_str(&relayed),
         None => out.push_str(value),
      }
      rest = &rest[value_at + length..];
   }
   out.push_str(rest);
}

/// An address written in a playlist, made absolute against the address the
/// playlist was fetched from. `None` for an empty line and for anything that
/// would not be HTTPS.
fn resolve_reference(playlist_url: &str, reference: &str) -> Option<String> {
   const SCHEME: &str = "https://";
   let reference = reference.trim();
   if reference.is_empty() {
      return None;
   }
   if reference.starts_with(SCHEME) {
      return Some(reference.to_owned());
   }
   if reference.contains("://") {
      return None;
   }
   if let Some(rest) = reference.strip_prefix("//") {
      return Some(format!("{SCHEME}{rest}"));
   }

   let base = playlist_url.split(['?', '#']).next()?;
   let after_scheme = base.strip_prefix(SCHEME)?;
   let host_len = after_scheme.find('/').unwrap_or(after_scheme.len());
   let origin = &base[..SCHEME.len() + host_len];
   if reference.starts_with('/') {
      return Some(format!("{origin}{reference}"));
   }
   // Everything up to the playlist's own file name.
   let directory = base
      .rfind('/')
      .filter(|slash| *slash >= origin.len())
      .map_or(origin, |slash| &base[..slash]);
   Some(format!("{directory}/{reference}"))
}

async fn proxy_image(state: &AppState, url: &str, original: bool) -> Result<Response> {
   if url.is_empty() || url == "/" {
      return Err(Error::InvalidUrl("Empty image URL".into()));
   }

   let full_url = if url.starts_with("http://") || url.starts_with("https://") {
      url.to_owned()
   } else if url.starts_with('/') {
      format!("https://pbs.twimg.com{url}")
   } else {
      return Err(Error::InvalidUrl("Invalid image URL".into()));
   };

   let full_url = if original {
      let separator = if full_url.contains('?') { '&' } else { '?' };
      format!("{full_url}{separator}name=orig")
   } else {
      full_url
   };
   validate_media_url(&full_url, MediaKind::Image)?;

   let response = state.http_client.get(&full_url).await?;

   if !response.status().is_success() {
      return Err(Error::InvalidUrl(format!(
         "Image fetch failed: {}",
         response.status()
      )));
   }

   let content_type = response
      .headers()
      .get(header::CONTENT_TYPE)
      .and_then(|hv| hv.to_str().ok())
      .filter(|value| value.to_ascii_lowercase().starts_with("image/"))
      .ok_or_else(|| Error::InvalidUrl("upstream did not return an image".into()))?
      .to_owned();
   ensure_content_length_under(response.headers(), MAX_IMAGE_BYTES as u64)?;

   let body = Body::new(Limited::new(response.into_body(), MAX_IMAGE_BYTES));

   Response::builder()
      .status(StatusCode::OK)
      .header(header::CONTENT_TYPE, content_type)
      .header(header::CACHE_CONTROL, "public, max-age=604800")
      .body(body)
      .map_err(|err| Error::Internal(format!("build image response: {err}")))
}

async fn gif_proxy(
   State(state): State<AppState>,
   Path((sig, url)): Path<(String, String)>,
) -> Result<Response> {
   // Strip .gif suffix added for Discord's image proxy extension detection
   let raw_url = url.strip_suffix(".gif").unwrap_or(&url);
   let decoded_url = percent_encoding::percent_decode_str(raw_url)
      .decode_utf8()
      .map_err(|_| Error::InvalidUrl("Invalid URL encoding".into()))?
      .to_string();

   if !hmac::verify(&decoded_url, &sig, &state.config.config.hmac_key) {
      return Err(Error::HmacVerification);
   }
   validate_media_url(&decoded_url, MediaKind::Video)?;

   serve_gif(&state, &decoded_url).await
}

async fn gif_proxy_encoded(
   State(state): State<AppState>,
   Path((sig, url)): Path<(String, String)>,
) -> Result<Response> {
   let raw_url = url.strip_suffix(".gif").unwrap_or(&url);
   let decoded = formatters::base64_decode_url(raw_url)
      .ok_or_else(|| Error::InvalidUrl("Invalid base64 encoding".into()))?;

   if !hmac::verify(&decoded, &sig, &state.config.config.hmac_key) {
      return Err(Error::HmacVerification);
   }
   validate_media_url(&decoded, MediaKind::Video)?;

   serve_gif(&state, &decoded).await
}

async fn serve_gif(state: &AppState, mp4_url: &str) -> Result<Response> {
   let transcoder = state
      .gif_transcoder
      .as_ref()
      .ok_or_else(|| Error::Internal("GIF transcoding not enabled".into()))?;

   match transcoder.get_or_transcode(mp4_url).await {
      Ok(path) => {
         let meta = fs::metadata(&path)
            .await
            .map_err(|err| Error::Internal(format!("stat cached GIF: {err}")))?;
         if meta.len() > MAX_GIF_BYTES {
            return Err(Error::Internal("cached GIF exceeds response limit".into()));
         }
         let bytes = fs::read(&path)
            .await
            .map_err(|err| Error::Internal(format!("read cached GIF: {err}")))?;

         Ok((
            StatusCode::OK,
            [
               (header::CONTENT_TYPE, "image/gif".to_owned()),
               (header::CACHE_CONTROL, "public, max-age=604800".to_owned()),
            ],
            bytes,
         )
            .into_response())
      },
      Err(err) => {
         tracing::warn!("GIF transcode failed, falling back to MP4 proxy: {err}");
         // Fall back to proxying the MP4 directly
         proxy_video(state, mp4_url, &HeaderMap::new()).await
      },
   }
}

async fn proxy_video(state: &AppState, url: &str, req_headers: &HeaderMap) -> Result<Response> {
   validate_media_url(url, MediaKind::Video)?;

   // Forward Range header to upstream for seeking support
   let mut upstream_headers = HeaderMap::new();
   if let Some(range) = req_headers.get(header::RANGE) {
      upstream_headers.insert(header::RANGE, range.clone());
   }

   let response = state
      .http_client
      .get_with_headers(url, &upstream_headers)
      .await?;

   let upstream_status = response.status();
   if !upstream_status.is_success() && upstream_status != StatusCode::PARTIAL_CONTENT {
      return Err(Error::InvalidUrl(format!(
         "Video fetch failed: {upstream_status}"
      )));
   }

   let resp_headers = response.headers();
   if upstream_object_length(resp_headers).is_some_and(|length| length > MAX_VIDEO_BYTES as u64) {
      return Err(Error::InvalidUrl(VIDEO_CACHE_LIMIT_MESSAGE.to_owned()));
   }

   let content_type = resp_headers
      .get(header::CONTENT_TYPE)
      .and_then(|hv| hv.to_str().ok())
      .unwrap_or("video/mp4");

   let status = if upstream_status == StatusCode::PARTIAL_CONTENT {
      StatusCode::PARTIAL_CONTENT
   } else {
      StatusCode::OK
   };

   let mut builder = Response::builder()
      .status(status)
      .header(header::CONTENT_TYPE, content_type)
      .header(header::CACHE_CONTROL, "public, max-age=604800")
      .header(header::ACCEPT_RANGES, "bytes");

   if let Some(cl) = resp_headers.get(header::CONTENT_LENGTH) {
      builder = builder.header(header::CONTENT_LENGTH, cl);
   }
   if let Some(cr) = resp_headers.get(header::CONTENT_RANGE) {
      builder = builder.header(header::CONTENT_RANGE, cr);
   }

   let body = Body::new(Limited::new(response.into_body(), MAX_VIDEO_BYTES));

   builder
      .body(body)
      .map_err(|err| Error::Internal(format!("build video response: {err}")))
}

fn validate_media_url(url: &str, kind: MediaKind) -> Result<()> {
   let uri = url
      .parse::<Uri>()
      .map_err(|err| Error::InvalidUrl(format!("invalid media URL: {err}")))?;
   if uri.scheme_str() != Some("https") {
      return Err(Error::InvalidUrl("media URL must use HTTPS".into()));
   }
   let host = uri
      .host()
      .ok_or_else(|| Error::InvalidUrl("media URL is missing host".into()))?
      .to_ascii_lowercase();
   let allowed = match kind {
      MediaKind::Image => {
         (is_twimg_host(&host) && host != "video.twimg.com") || is_pscp_image_host(&host)
      },
      MediaKind::Video => host == "video.twimg.com" || is_pscp_image_host(&host),
   };
   if allowed {
      Ok(())
   } else {
      Err(Error::InvalidUrl("media URL host is not allowed".into()))
   }
}

fn is_twimg_host(host: &str) -> bool {
   host == "twimg.com" || host.ends_with(".twimg.com")
}

fn is_pscp_image_host(host: &str) -> bool {
   host == "video.pscp.tv" || host.ends_with(".video.pscp.tv")
}

/// Full object size: the total from `Content-Range`, otherwise
/// `Content-Length`.
fn upstream_object_length(headers: &HeaderMap) -> Option<u64> {
   headers
      .get(header::CONTENT_RANGE)
      .and_then(|value| value.to_str().ok())
      .and_then(|raw| raw.rsplit_once('/'))
      .map(|(_, total)| total.trim())
      .filter(|total| *total != "*")
      .and_then(|total| total.parse().ok())
      .or_else(|| {
         headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse().ok())
      })
}

fn ensure_content_length_under(headers: &HeaderMap, max_bytes: u64) -> Result<()> {
   let Some(value) = headers.get(header::CONTENT_LENGTH) else {
      return Ok(());
   };
   let length = value
      .to_str()
      .ok()
      .and_then(|value| value.parse::<u64>().ok())
      .ok_or_else(|| Error::InvalidUrl("invalid upstream Content-Length".into()))?;
   if length > max_bytes {
      return Err(Error::InvalidUrl(
         "upstream media response is too large".into(),
      ));
   }
   Ok(())
}

#[cfg(test)]
mod tests {
   use super::*;

   #[test]
   fn broadcast_thumbnail_hosts_are_allowed() {
      validate_media_url(
         "https://prod-fastly-us-east-1.video.pscp.tv/Transcoding/v1/live_thumbnail/latest.jpg",
         MediaKind::Image,
      )
      .unwrap();
      assert!(
         validate_media_url(
            "https://prod-fastly-us-east-1.video.pscp.tv.evil.example/latest.jpg",
            MediaKind::Image,
         )
         .is_err()
      );
      assert!(
         validate_media_url("https://video.twimg.com/path/video.mp4", MediaKind::Image).is_err()
      );
   }

   #[test]
   fn object_length_prefers_content_range_total() {
      let mut headers = HeaderMap::new();
      headers.insert(
         header::CONTENT_RANGE,
         header::HeaderValue::from_static("bytes 0-1/1657096439"),
      );
      headers.insert(
         header::CONTENT_LENGTH,
         header::HeaderValue::from_static("2"),
      );
      assert_eq!(upstream_object_length(&headers), Some(1_657_096_439));
      assert!(upstream_object_length(&headers).unwrap() > MAX_VIDEO_BYTES as u64);
   }

   const KEY: &str = "0123456789abcdef0123456789abcdef";
   /// Where the recording of a Space is served from.
   const RECORDING: &str = "https://prod-fastly-a.video.pscp.tv/Transcoding/v1/hls/k3y/non_transcode/\
                            us-east-1/periscope-replay-direct-prod-us-east-1-public/audio-space/\
                            playlist_16716831974508267708.m3u8?type=replay";
   const RECORDING_DIR: &str = "https://prod-fastly-a.video.pscp.tv/Transcoding/v1/hls/k3y/\
                                non_transcode/us-east-1/\
                                periscope-replay-direct-prod-us-east-1-public/audio-space";

   /// The signature in a `/video/{sig}/…` or `/video/hls/{sig}/…` link.
   fn signature(link: &str) -> &str {
      let mut parts = link.trim_start_matches("/video/").split('/');
      match parts.next() {
         Some("hls") => parts.next().unwrap_or_default(),
         first => first.unwrap_or_default(),
      }
   }

   #[test]
   fn references_resolve_against_the_playlist_address() {
      assert_eq!(
         resolve_reference(RECORDING, "chunk_1729902262666992939_0_a.aac"),
         Some(format!("{RECORDING_DIR}/chunk_1729902262666992939_0_a.aac"))
      );
      assert_eq!(
         resolve_reference(RECORDING, "/Transcoding/v1/hls/k3y/master.m3u8").as_deref(),
         Some("https://prod-fastly-a.video.pscp.tv/Transcoding/v1/hls/k3y/master.m3u8")
      );
      assert_eq!(
         resolve_reference(RECORDING, "https://video.twimg.com/a/b.m3u8").as_deref(),
         Some("https://video.twimg.com/a/b.m3u8")
      );
      assert_eq!(
         resolve_reference(RECORDING, "//prod-fastly-b.video.pscp.tv/x.ts").as_deref(),
         Some("https://prod-fastly-b.video.pscp.tv/x.ts")
      );
      assert_eq!(
         resolve_reference("https://video.pscp.tv", "a.ts").as_deref(),
         Some("https://video.pscp.tv/a.ts")
      );
      assert_eq!(
         resolve_reference(RECORDING, "http://plain.example/x.ts"),
         None
      );
      assert_eq!(
         resolve_reference(RECORDING, "ftp://plain.example/x.ts"),
         None
      );
      assert_eq!(resolve_reference(RECORDING, "  "), None);
   }

   #[test]
   fn playlists_are_told_from_segments_by_their_path() {
      assert!(is_playlist_url(RECORDING));
      assert!(is_playlist_url("https://video.pscp.tv/a/master.m3u8"));
      assert!(!is_playlist_url("https://video.pscp.tv/a/chunk_1.aac"));
      assert!(!is_playlist_url(
         "https://video.pscp.tv/a/chunk_1.ts?next=pl.m3u8"
      ));
   }

   #[test]
   fn a_recording_is_pointed_at_this_instance_segment_by_segment() {
      // One line of it ends the way a Windows tool would have written it.
      let playlist = concat!(
         "#EXTM3U\n",
         "#EXT-X-PLAYLIST-TYPE:VOD\n",
         "#EXT-X-TARGETDURATION:4\n",
         "#EXT-X-VERSION:6\n",
         "#EXT-X-PROGRAM-DATE-TIME:2024-10-26T00:24:22.635Z\n",
         "#EXTINF:3.093,\n",
         "chunk_1_a.aac\r\n",
         "#EXTINF:2.902,\n",
         "chunk_2_a.aac\n",
         "#EXT-X-ENDLIST\n",
      );
      let relayed = rewrite_playlist(playlist, RECORDING, KEY, false);
      let lines: Vec<&str> = relayed.lines().collect();
      assert_eq!(lines.len(), playlist.lines().count());
      assert_eq!(lines[0], "#EXTM3U");
      assert_eq!(lines[5], "#EXTINF:3.093,");
      assert_eq!(lines[9], "#EXT-X-ENDLIST");

      let first = format!("{RECORDING_DIR}/chunk_1_a.aac");
      assert_eq!(lines[6], formatters::get_vid_url(&first, KEY, false, true));
      assert!(lines[6].starts_with("/video/"));
      assert!(!lines[6].starts_with("/video/hls/"));
      // The link is one `/video` accepts for exactly that segment.
      assert!(hmac::verify(&first, signature(lines[6]), KEY));
      let second = format!("{RECORDING_DIR}/chunk_2_a.aac");
      assert!(hmac::verify(&second, signature(lines[8]), KEY));

      // With base64 links on, the relayed ones are base64 too.
      let encoded = rewrite_playlist(playlist, RECORDING, KEY, true);
      assert!(
         encoded
            .lines()
            .nth(6)
            .is_some_and(|line| line.starts_with("/video/enc/"))
      );
   }

   #[test]
   fn a_master_playlist_keeps_its_renditions_as_playlists() {
      let playlist = concat!(
         "#EXTM3U\n",
         "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"audio\",URI=\"audio/pl.m3u8\"\n",
         "#EXT-X-STREAM-INF:BANDWIDTH=64000\n",
         "/Transcoding/v1/hls/k3y/variant.m3u8?type=live\n",
         "#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"\n",
         "http://plain.example/seg.ts\n",
         "https://elsewhere.example/seg.ts\n",
      );
      let relayed = rewrite_playlist(playlist, RECORDING, KEY, false);
      let lines: Vec<&str> = relayed.lines().collect();

      let rendition = format!("{RECORDING_DIR}/audio/pl.m3u8");
      assert_eq!(
         lines[1],
         format!(
            "#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"audio\",URI=\"{}\"",
            formatters::get_hls_url(&rendition, KEY, false)
         )
      );
      let variant =
         "https://prod-fastly-a.video.pscp.tv/Transcoding/v1/hls/k3y/variant.m3u8?type=live";
      assert_eq!(lines[3], formatters::get_hls_url(variant, KEY, false));
      assert!(lines[3].starts_with("/video/hls/"));
      let init = format!("{RECORDING_DIR}/init.mp4");
      assert_eq!(
         lines[4],
         format!(
            "#EXT-X-MAP:URI=\"{}\",BYTERANGE=\"720@0\"",
            formatters::get_vid_url(&init, KEY, false, true)
         )
      );
      // Plain HTTP and hosts that are not X's stream CDN are never relayed.
      assert_eq!(lines[5], "http://plain.example/seg.ts");
      assert_eq!(lines[6], "https://elsewhere.example/seg.ts");
   }

   #[test]
   fn a_playlist_signature_is_not_a_video_signature() {
      let link = formatters::get_hls_url(RECORDING, KEY, false);
      let sig = signature(&link);
      assert!(hmac::verify(
         &formatters::hls_signing_input(RECORDING),
         sig,
         KEY
      ));
      assert!(!hmac::verify(RECORDING, sig, KEY));
      let video = formatters::get_vid_url(RECORDING, KEY, false, true);
      assert!(!hmac::verify(
         &formatters::hls_signing_input(RECORDING),
         signature(&video),
         KEY
      ));
   }
}
