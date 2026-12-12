//! The player and relay must agree on which upstream playlists they can use.

use axum::http::Uri;

use crate::error::{
   Error,
   Result,
};

#[derive(Clone, Copy)]
pub enum MediaKind {
   Image,
   Video,
}

pub fn validate_media_url(url: &str, kind: MediaKind) -> Result<()> {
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
   let stream_host = host == "video.pscp.tv" || host.ends_with(".video.pscp.tv");
   let allowed = match kind {
      MediaKind::Image => {
         ((host == "twimg.com" || host.ends_with(".twimg.com")) && host != "video.twimg.com")
            || stream_host
      },
      MediaKind::Video => host == "video.twimg.com" || stream_host,
   };
   if allowed {
      Ok(())
   } else {
      Err(Error::InvalidUrl("media URL host is not allowed".into()))
   }
}

/// Whether `url` names an HLS playlist: its path ends in `.m3u8`.
pub fn is_playlist_url(url: &str) -> bool {
   url.split(['?', '#'])
      .next()
      .and_then(|path| path.rsplit_once('.'))
      .is_some_and(|(_, extension)| extension.eq_ignore_ascii_case("m3u8"))
}
