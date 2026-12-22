//! Video preview playback for `tapelib-desktop`: plays local proxies directly via GStreamer, or
//! streams authenticated live fragmented-MP4 previews from `tapelib-server`.

use std::path::PathBuf;

use tapelib_core::id::ContentId;
pub use tapelib_media_gstreamer::player::{PreviewPlayer, PreviewSource, VideoFrame};

use crate::config::DesktopConfig;
use crate::session::{Error, Result, Session};

/// Starts a [`PreviewPlayer`] for `content`, preferring an existing local proxy file on disk
/// (zero network, instant seek) and falling back to an authenticated live fragmented-MP4 stream
/// from `tapelib-server` (`GET /v1/contents/{cid}/stream?quality=480p&start=...`).
///
/// Returns `(player, source_label)`.
pub fn start_clip_preview(
    cfg: DesktopConfig,
    content: ContentId,
    local_proxy: Option<PathBuf>,
    start_s: f64,
    max_width: u32,
    muted: bool,
) -> Result<(PreviewPlayer, &'static str)> {
    if let Some(path) = local_proxy
        && path.is_file()
    {
        let player = PreviewPlayer::start(
            PreviewSource::File {
                path,
                start_s: start_s.max(0.0),
            },
            max_width,
            muted,
        )
        .map_err(|e| Error::Other(e.to_string()))?;
        return Ok((player, "Local proxy"));
    }

    let session = Session::connect(cfg)?;
    let reader = session.open_preview_stream(content, "480p", start_s.max(0.0))?;
    let player = PreviewPlayer::start(
        PreviewSource::Stream {
            reader,
            start_offset_s: start_s.max(0.0),
        },
        max_width,
        muted,
    )
    .map_err(|e| Error::Other(e.to_string()))?;
    Ok((player, "Live 480p"))
}
