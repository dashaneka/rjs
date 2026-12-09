use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::try_join_all;
use reqwest::StatusCode;
use reqwest::header::{
    ACCEPT_ENCODING, CONTENT_ENCODING, CONTENT_RANGE, ETAG, HeaderMap, HeaderName, HeaderValue,
    IF_MATCH, IF_UNMODIFIED_SINCE, LAST_MODIFIED, RANGE,
};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};

use crate::{Client, Error, Format, Media, MediaKind, Protocol, Result, Selection, Subtitle};

pub(crate) mod hls;

/// Pieces smaller than this aren't worth a separate connection.
const MIN_PIECE: u64 = 1 << 20;
/// Cap each range HTTP request so CDNs that throttle long transfers stay fast.
const MAX_RANGE_CHUNK: u64 = 8 << 20;
const RETRIES: u32 = 5;

/// Optional time range for trimming a video or audio clip (`START-END` in seconds).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClipRange {
    pub start: Option<f64>,
    pub end: Option<f64>,
}

impl ClipRange {
    /// Parses `START-END`, `START-`, or `-END` where timestamps may be `SS`, `MM:SS`,
    /// or `HH:MM:SS` (with optional fractional seconds).
    pub fn parse(spec: &str) -> std::result::Result<Self, String> {
        let trimmed = spec.trim();
        let (raw_start, raw_end) = trimmed.split_once('-').ok_or_else(|| {
            format!("invalid clip range \"{spec}\"; expected START-END (e.g. 0:30-1:15)")
        })?;
        let start = if raw_start.trim().is_empty() {
            None
        } else {
            Some(parse_timestamp(raw_start.trim())?)
        };
        let end = if raw_end.trim().is_empty() {
            None
        } else {
            Some(parse_timestamp(raw_end.trim())?)
        };
        if start.is_none() && end.is_none() {
            return Err("clip range must specify at least a start or end time".into());
        }
        if let (Some(s), Some(e)) = (start, end)
            && e <= s
        {
            return Err(format!(
                "clip end time must be after start time in \"{spec}\""
            ));
        }
        Ok(Self { start, end })
    }
}

fn parse_timestamp(raw: &str) -> std::result::Result<f64, String> {
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(format!("invalid timestamp \"{raw}\""));
    }
    let mut total = 0.0f64;
    for (idx, part) in parts.iter().enumerate() {
        let is_last = idx + 1 == parts.len();
        let val: f64 = part
            .parse()
            .map_err(|_| format!("invalid timestamp \"{raw}\""))?;
        if !val.is_finite() || val < 0.0 || (!is_last && val.fract() != 0.0) {
            return Err(format!("invalid timestamp \"{raw}\""));
        }
        if idx > 0 && val >= 60.0 {
            return Err(format!("invalid timestamp \"{raw}\""));
        }
        total = total * 60.0 + val;
    }
    Ok(total)
}

#[derive(Debug, Clone)]
pub struct DownloadOptions {
    /// Parallel connections per file.
    pub connections: usize,
    /// Format ID or quality (see [`Media::choose`]); `None` picks the best.
    pub format: Option<String>,
    /// Leave files that already exist alone instead of downloading them again.
    pub skip_existing: bool,
    /// Name saved files using the post/video title when available.
    pub use_title: bool,
    /// Save audio only (downloads an audio stream when offered, or extracts via ffmpeg).
    pub audio_only: bool,
    /// Convert saved audio to high-quality `.mp3` via ffmpeg.
    pub mp3: bool,
    /// Prefer broadly compatible MP4 output (remuxing via ffmpeg when needed).
    pub mp4: bool,
    /// Trim the downloaded media to `START-END` via ffmpeg.
    pub clip: Option<ClipRange>,
    /// Embed title, author, and cover thumbnail metadata into the media file via ffmpeg.
    pub embed_metadata: bool,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            connections: 8,
            format: None,
            skip_existing: true,
            use_title: false,
            audio_only: false,
            mp3: false,
            mp4: false,
            clip: None,
            embed_metadata: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Saved {
    pub path: PathBuf,
    /// The file was already there and wasn't downloaded again.
    pub skipped: bool,
}

/// Receives download progress. Called from several pieces at once.
pub trait Progress: Send + Sync {
    /// A new file starts; `already` is the number of bytes already available.
    fn start(&self, _label: &str, _total: Option<u64>, _already: u64) {}
    /// A segmented (HLS) download starts with a known number of pieces.
    fn start_segments(&self, label: &str, _total_segments: u64) {
        self.start(label, None, 0);
    }
    fn advance(&self, _bytes: u64) {}
    /// One HLS segment of `bytes` finished downloading.
    fn advance_segment(&self, bytes: u64) {
        self.advance(bytes);
    }
    /// A non-download step (reading a playlist, merging streams, remuxing).
    fn phase(&self, _message: &str) {}
    /// The format actually being attempted, before its download starts.
    fn selected(&self, _format: &Format) {}
    fn note(&self, _message: &str) {}
}

pub struct NoProgress;
impl Progress for NoProgress {}

/// Coordinates progress when video and audio streams download concurrently.
struct MergeProgress<'a> {
    inner: &'a dyn Progress,
    state: Mutex<MergeState>,
    bytes: AtomicU64,
}

#[derive(Default)]
struct MergeState {
    video_total: Option<u64>,
    audio_total: Option<u64>,
    video_already: u64,
    audio_already: u64,
    started: bool,
}

struct MergeStream<'a> {
    shared: &'a MergeProgress<'a>,
    is_audio: bool,
}

impl<'a> MergeProgress<'a> {
    fn new(inner: &'a dyn Progress) -> Self {
        Self {
            inner,
            state: Mutex::new(MergeState::default()),
            bytes: AtomicU64::new(0),
        }
    }

    fn stream(&'a self, is_audio: bool) -> MergeStream<'a> {
        MergeStream {
            shared: self,
            is_audio,
        }
    }
}

impl Progress for MergeStream<'_> {
    fn start(&self, _label: &str, total: Option<u64>, already: u64) {
        let mut st = self.shared.state.lock().expect("merge progress lock");
        if self.is_audio {
            st.audio_total = total;
            st.audio_already = already;
        } else {
            st.video_total = total;
            st.video_already = already;
        }
        let combined_total = match (st.video_total, st.audio_total) {
            (Some(v), Some(a)) => Some(v.saturating_add(a)),
            (Some(v), None) => Some(v),
            (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let combined_pos = st
            .video_already
            .saturating_add(st.audio_already)
            .saturating_add(self.shared.bytes.load(Ordering::Relaxed));
        st.started = true;
        drop(st);
        self.shared
            .inner
            .start("video", combined_total, combined_pos);
    }

    fn advance(&self, bytes: u64) {
        self.shared.bytes.fetch_add(bytes, Ordering::Relaxed);
        self.shared.inner.advance(bytes);
    }
}

/// Downloads the chosen (or best) format of `media` into `dir`.
pub async fn download_media(
    client: &Client,
    media: &Media,
    dir: &Path,
    options: &DownloadOptions,
    progress: &dyn Progress,
) -> Result<Saved> {
    let want_audio = (options.audio_only || options.mp3) && media.kind == MediaKind::Video;
    let selection = if want_audio && options.format.is_none() {
        match media.choose("audio") {
            Some(audio) => audio,
            None => media.select(None)?,
        }
    } else if options.mp4 && options.format.is_none() && media.kind == MediaKind::Video {
        select_mp4_friendly(media)?
    } else {
        media.select(options.format.as_deref())?
    };

    progress.selected(match selection {
        Selection::Single(format) | Selection::Merge { video: format, .. } => format,
    });

    let needs_extract_audio = want_audio
        && match selection {
            Selection::Single(f) => f.has_video,
            Selection::Merge { .. } => true,
        };
    let raw_ext = match selection {
        Selection::Single(format) => format.ext.as_str(),
        Selection::Merge { video, audio } => merged_ext(video, audio),
    };
    let final_ext = if options.mp3 && media.kind == MediaKind::Video {
        "mp3"
    } else if needs_extract_audio {
        "m4a"
    } else if options.mp4 && media.kind == MediaKind::Video {
        "mp4"
    } else {
        raw_ext
    };
    let dest = dir.join(media.file_name_with_title(final_ext, options.use_title));
    if options.skip_existing {
        // HLS downloads end up as `.ts` files when ffmpeg isn't installed.
        let mut candidates = vec![dest.clone()];
        if final_ext == raw_ext
            && matches!(selection, Selection::Single(f) if f.protocol == Protocol::Hls)
        {
            candidates.push(dest.with_extension("ts"));
        }
        for existing in candidates {
            if fs::try_exists(&existing).await? {
                return Ok(Saved {
                    path: existing,
                    skipped: true,
                });
            }
        }
    }

    let needs_post = media.kind == MediaKind::Video
        && (options.mp3
            || needs_extract_audio
            || (options.mp4 && raw_ext != "mp4")
            || options.clip.is_some()
            || options.embed_metadata);
    if needs_post {
        ensure_ffmpeg().await?;
    }

    // Fast path: when --clip is requested on direct HTTP stream(s), let ffmpeg
    // range-seek directly over HTTP so we only fetch the clipped seconds instead
    // of downloading the entire video first. Falls back automatically on error.
    if let Some(clip) = options.clip
        && media.kind == MediaKind::Video
        && try_remote_clip(
            client,
            media,
            selection,
            clip,
            &dest,
            options,
            needs_extract_audio,
            progress,
        )
        .await
    {
        return Ok(Saved {
            path: dest,
            skipped: false,
        });
    }

    let raw_dest = if final_ext == raw_ext {
        dest.clone()
    } else {
        dest.with_extension(format!("raw.{raw_ext}"))
    };

    let mut post_options = options.clone();
    let mut path = match selection {
        Selection::Single(format) => {
            let label = if format.has_audio && !format.has_video {
                "audio"
            } else {
                media.kind.name()
            };
            let (saved_path, clip_offset) =
                download_single(client, media, format, &raw_dest, label, options, progress).await?;
            if clip_offset > 0.0
                && let Some(clip) = post_options.clip.as_mut()
            {
                clip.start = clip.start.map(|s| (s - clip_offset).max(0.0));
                clip.end = clip.end.map(|e| (e - clip_offset).max(0.1));
            }
            saved_path
        }
        Selection::Merge { video, audio } => {
            ensure_ffmpeg().await?;
            // When clipping a YouTube video, prefer HLS siblings at the exact same
            // resolution so native Rust HLS slicing fetches only the 3-5 clipped
            // segments instead of downloading hundreds of megabytes.
            let (video, audio) =
                if options.clip.is_some() && media.platform == crate::Platform::YouTube {
                    let hls_video = if video.protocol == Protocol::Hls {
                        video
                    } else {
                        media
                            .formats
                            .iter()
                            .filter(|f| {
                                f.protocol == Protocol::Hls
                                    && f.has_video
                                    && !f.has_audio
                                    && video.width.is_some()
                                    && f.width == video.width
                                    && f.height == video.height
                            })
                            .max_by_key(|f| f.bitrate.unwrap_or(0))
                            .unwrap_or(video)
                    };
                    let hls_audio = if hls_video.protocol == Protocol::Hls {
                        media
                            .formats
                            .iter()
                            .filter(|f| {
                                f.protocol == Protocol::Hls
                                    && f.has_audio
                                    && !f.has_video
                                    && f.audio_language == audio.audio_language
                            })
                            .max_by_key(|f| (f.audio_default, f.bitrate.unwrap_or(0)))
                            .unwrap_or(audio)
                    } else {
                        audio
                    };
                    (hls_video, hls_audio)
                } else {
                    (video, audio)
                };
            let video_path = raw_dest.with_extension(format!("video.{}", video.ext));
            let audio_path = raw_dest.with_extension(format!("audio.{}", audio.ext));
            let download_result = if video.protocol == Protocol::Hls {
                tokio::try_join!(
                    download_single(
                        client,
                        media,
                        video,
                        &video_path,
                        "video",
                        options,
                        progress
                    ),
                    download_single(
                        client,
                        media,
                        audio,
                        &audio_path,
                        "audio",
                        options,
                        &NoProgress
                    ),
                )
            } else {
                let combined = MergeProgress::new(progress);
                let vp = combined.stream(false);
                let ap = combined.stream(true);
                tokio::try_join!(
                    download_single(client, media, video, &video_path, "video", options, &vp),
                    download_single(client, media, audio, &audio_path, "audio", options, &ap),
                )
            };
            let ((video_path, v_off), (audio_path, a_off)) = match download_result {
                Ok(paths) => paths,
                Err(e) => {
                    let _ = fs::remove_file(&video_path).await;
                    let _ = fs::remove_file(&audio_path).await;
                    return Err(e);
                }
            };
            progress.phase("stitching video & soundtrack…");
            let merged = if let Some(clip) = options.clip
                && (v_off > 0.0 || a_off > 0.0)
            {
                post_options.clip = None;
                merge_clipped(&video_path, v_off, &audio_path, a_off, clip, &raw_dest).await
            } else {
                merge(&video_path, &audio_path, &raw_dest).await
            };
            let _ = fs::remove_file(&video_path).await;
            let _ = fs::remove_file(&audio_path).await;
            if let Err(e) = merged {
                let _ = fs::remove_file(&raw_dest).await;
                return Err(e);
            }
            raw_dest
        }
    };

    let needs_post_after = media.kind == MediaKind::Video
        && (post_options.mp3
            || needs_extract_audio
            || (post_options.mp4 && raw_ext != "mp4")
            || post_options.clip.is_some()
            || post_options.embed_metadata);
    if needs_post_after {
        let post_result = post_process(
            client,
            media,
            &path,
            &dest,
            &post_options,
            needs_extract_audio,
            progress,
        )
        .await;
        if path != dest {
            let _ = fs::remove_file(&path).await;
        }
        match post_result {
            Ok(()) => path = dest,
            Err(e) => {
                if path != dest {
                    let _ = fs::remove_file(&dest).await;
                }
                return Err(e);
            }
        }
    } else if path != dest {
        fs::rename(&path, &dest).await?;
        path = dest;
    }

    Ok(Saved {
        path,
        skipped: false,
    })
}

/// Resolves direct HTTP format(s) suitable for remote HTTP range-seeking with ffmpeg.
/// If a YouTube HLS format was selected (e.g. `hls-628`), substitutes the direct HTTP
/// sibling at the exact same resolution so remote seeking avoids downloading every segment.
fn resolve_http_clip_inputs<'a>(
    media: &'a Media,
    selection: Selection<'a>,
    explicit_format: Option<&str>,
) -> Option<(Vec<&'a Format>, bool)> {
    // YouTube's googlevideo returns 200 OK to ffmpeg's open-ended Range: bytes=0-,
    // causing ffmpeg to soft-drain tens of MB. YouTube instead uses our native Rust
    // HLS segment slicer which downloads only the 3-5 clipped segments over HTTP/2.
    if media.platform == crate::Platform::YouTube {
        return None;
    }
    let find_http_video = |f: &'a Format| -> Option<&'a Format> {
        if f.protocol == Protocol::Http {
            return Some(f);
        }
        if explicit_format.is_some_and(|w| w.trim().eq_ignore_ascii_case(&f.id)) {
            return None;
        }
        media
            .formats
            .iter()
            .filter(|cand| {
                cand.protocol == Protocol::Http
                    && cand.has_video == f.has_video
                    && cand.has_audio == f.has_audio
                    && f.width.is_some()
                    && f.height.is_some()
                    && cand.width == f.width
                    && cand.height == f.height
            })
            .max_by_key(|cand| cand.bitrate.unwrap_or(0))
    };
    let find_http_audio = |f: &'a Format| -> Option<&'a Format> {
        if f.protocol == Protocol::Http {
            return Some(f);
        }
        media
            .formats
            .iter()
            .filter(|cand| {
                cand.protocol == Protocol::Http
                    && !cand.has_video
                    && cand.has_audio
                    && cand.audio_language == f.audio_language
            })
            .max_by_key(|cand| (cand.audio_default, cand.bitrate.unwrap_or(0)))
    };

    match selection {
        Selection::Single(f) => Some((vec![find_http_video(f)?], false)),
        Selection::Merge { video, audio } => {
            Some((vec![find_http_video(video)?, find_http_audio(audio)?], true))
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn try_remote_clip(
    client: &Client,
    media: &Media,
    selection: Selection<'_>,
    clip: ClipRange,
    dest: &Path,
    options: &DownloadOptions,
    needs_extract_audio: bool,
    progress: &dyn Progress,
) -> bool {
    let Some((inputs, is_merge)) =
        resolve_http_clip_inputs(media, selection, options.format.as_deref())
    else {
        return false;
    };
    let mut thumb_path: Option<PathBuf> = None;
    if options.embed_metadata
        && let Some(thumb_url) = media.thumbnail.as_deref()
        && let Ok(resp) = client.http_for(thumb_url).get(thumb_url).send().await
        && let Ok(resp) = resp.error_for_status()
        && let Ok(bytes) = resp.bytes().await
        && !bytes.is_empty()
        && !looks_like_error_page(&bytes[..bytes.len().min(512)])
    {
        let tmp = dest.with_extension("rjs-thumb.jpg");
        if fs::write(&tmp, &bytes).await.is_ok() {
            thumb_path = Some(tmp);
        }
    }

    progress.phase("seeking clip directly over HTTP…");
    let ok = match run_remote_clip_ffmpeg(
        media,
        &inputs,
        is_merge,
        clip,
        dest,
        options,
        needs_extract_audio,
        thumb_path.as_deref(),
        false,
    )
    .await
    {
        Ok(()) => true,
        Err(Error::Ffmpeg(_)) if !options.mp3 => run_remote_clip_ffmpeg(
            media,
            &inputs,
            is_merge,
            clip,
            dest,
            options,
            needs_extract_audio,
            thumb_path.as_deref(),
            true,
        )
        .await
        .is_ok(),
        Err(_) => false,
    };
    if let Some(tmp) = thumb_path {
        let _ = fs::remove_file(tmp).await;
    }
    ok
}

fn push_ffmpeg_http_input(cmd: &mut tokio::process::Command, format: &Format, clip: ClipRange) {
    cmd.args(["-seekable", "1", "-rw_timeout", "10000000"]);
    let mut extra_headers = String::new();
    for (k, v) in &format.headers {
        if k.contains(['\r', '\n']) || v.contains(['\r', '\n']) {
            continue;
        }
        if k.eq_ignore_ascii_case("user-agent") {
            cmd.args(["-user_agent", v]);
        } else {
            extra_headers.push_str(k);
            extra_headers.push_str(": ");
            extra_headers.push_str(v);
            extra_headers.push_str("\r\n");
        }
    }
    if !extra_headers.is_empty() {
        cmd.args(["-headers", &extra_headers]);
    }
    if let Some(start) = clip.start {
        cmd.args(["-ss", &format!("{start:.3}")]);
    }
    if let Some(end) = clip.end {
        let dur = end - clip.start.unwrap_or(0.0);
        if dur > 0.0 {
            cmd.args(["-t", &format!("{dur:.3}")]);
        }
    }
    cmd.arg("-i").arg(&format.url);
}

#[allow(clippy::too_many_arguments)]
async fn run_remote_clip_ffmpeg(
    media: &Media,
    inputs: &[&Format],
    is_merge: bool,
    clip: ClipRange,
    dest: &Path,
    options: &DownloadOptions,
    needs_extract_audio: bool,
    thumb: Option<&Path>,
    reencode: bool,
) -> Result<()> {
    let ext = dest.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let staged = dest.with_extension(format!("rjs-clip.{ext}"));
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.kill_on_drop(true);
    cmd.args(["-y", "-loglevel", "error"]);

    for format in inputs {
        push_ffmpeg_http_input(&mut cmd, format, clip);
    }

    let thumb_idx = inputs.len();
    let attach_cover =
        thumb.is_some() && matches!(ext, "mp4" | "m4a" | "mp3") && (!options.mp3 || !reencode);
    if attach_cover && let Some(thumb) = thumb {
        cmd.arg("-i").arg(thumb);
    }

    let audio_map = if is_merge { "1:a:0" } else { "0:a:0" };
    if options.mp3 {
        cmd.args(["-map", audio_map]);
        if attach_cover {
            cmd.args([
                "-map",
                &format!("{thumb_idx}:v:0"),
                "-c:v",
                "copy",
                "-id3v2_version",
                "3",
            ]);
        } else {
            cmd.arg("-vn");
        }
        cmd.args(["-c:a", "libmp3lame", "-q:a", "2"]);
    } else if needs_extract_audio {
        cmd.args(["-map", audio_map]);
        if attach_cover {
            cmd.args([
                "-map",
                &format!("{thumb_idx}:v:0"),
                "-c:v",
                "mjpeg",
                "-disposition:v:0",
                "attached_pic",
            ]);
        } else {
            cmd.arg("-vn");
        }
        if reencode {
            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        } else {
            cmd.args(["-c:a", "copy"]);
        }
    } else {
        if is_merge {
            cmd.args(["-map", "0:v:0", "-map", "1:a:0"]);
        } else {
            cmd.args(["-map", "0:v?", "-map", "0:a?"]);
        }
        if attach_cover {
            cmd.args([
                "-map",
                &format!("{thumb_idx}:v:0"),
                "-c:v:1",
                "mjpeg",
                "-disposition:v:1",
                "attached_pic",
            ]);
        }
        if reencode {
            if ext == "mp4" {
                cmd.args([
                    "-c:v:0", "libx264", "-preset", "fast", "-crf", "20", "-c:a", "aac", "-b:a",
                    "192k",
                ]);
            } else {
                cmd.args(["-c", "copy"]);
            }
        } else {
            cmd.args(["-c:v:0", "copy", "-c:a", "copy"]);
        }
        if ext == "mp4" {
            cmd.args(["-movflags", "+faststart"]);
        }
    }

    if options.embed_metadata {
        if let Some(title) = media.title.as_deref() {
            cmd.args(["-metadata", &format!("title={title}")]);
        }
        if let Some(author) = media.author.as_deref() {
            cmd.args(["-metadata", &format!("artist={author}")]);
        }
        cmd.args([
            "-metadata",
            &format!(
                "comment={}:{}",
                media.platform.name().to_lowercase(),
                media.id
            ),
        ]);
    }

    cmd.arg(&staged);
    let status = match tokio::time::timeout(Duration::from_secs(15), cmd.status()).await {
        Ok(res) => res,
        Err(_) => {
            let _ = fs::remove_file(&staged).await;
            return Err(Error::Ffmpeg("remote clip timed out".into()));
        }
    };
    match status {
        Ok(s) if s.success() => {
            let size = fs::metadata(&staged).await.map(|m| m.len()).unwrap_or(0);
            if size == 0 {
                let _ = fs::remove_file(&staged).await;
                return Err(Error::Ffmpeg("remote clip produced an empty file".into()));
            }
            fs::rename(&staged, dest).await?;
            Ok(())
        }
        Ok(s) => {
            let _ = fs::remove_file(&staged).await;
            Err(Error::Ffmpeg(format!("remote clip failed ({s})")))
        }
        Err(e) => {
            let _ = fs::remove_file(&staged).await;
            Err(Error::Io(e))
        }
    }
}

fn select_mp4_friendly(media: &Media) -> Result<Selection<'_>> {
    let mp4_video = media
        .formats
        .iter()
        .filter(|f| f.has_video && f.ext == "mp4")
        .max_by_key(|f| {
            let pixels = match (f.width, f.height) {
                (Some(w), Some(h)) => u64::from(w) * u64::from(h),
                (Some(s), None) | (None, Some(s)) => u64::from(s) * u64::from(s),
                (None, None) => 0,
            };
            let h264 = f
                .codec
                .as_deref()
                .is_some_and(|c| c.to_ascii_lowercase().contains("avc1") || c.contains("264"));
            (pixels, h264, f.has_audio, f.bitrate.unwrap_or(0))
        });
    if let Some(video) = mp4_video {
        if video.has_audio {
            return Ok(Selection::Single(video));
        }
        let m4a_audio = media
            .formats
            .iter()
            .filter(|f| f.has_audio && !f.has_video && f.ext == "m4a")
            .max_by_key(|f| (f.audio_default, f.bitrate.unwrap_or(0)))
            .or_else(|| {
                media
                    .formats
                    .iter()
                    .filter(|f| f.has_audio && !f.has_video)
                    .max_by_key(|f| (f.audio_default, f.bitrate.unwrap_or(0)))
            });
        return Ok(match m4a_audio {
            Some(audio) => Selection::Merge { video, audio },
            None => Selection::Single(video),
        });
    }
    media.select(None)
}

async fn post_process(
    client: &Client,
    media: &Media,
    input: &Path,
    dest: &Path,
    options: &DownloadOptions,
    needs_extract_audio: bool,
    progress: &dyn Progress,
) -> Result<()> {
    let mut thumb_path: Option<PathBuf> = None;
    if options.embed_metadata
        && let Some(thumb_url) = media.thumbnail.as_deref()
        && let Ok(resp) = client.http_for(thumb_url).get(thumb_url).send().await
        && let Ok(resp) = resp.error_for_status()
        && let Ok(bytes) = resp.bytes().await
        && !bytes.is_empty()
        && !looks_like_error_page(&bytes[..bytes.len().min(512)])
    {
        let tmp = dest.with_extension("rjs-thumb.jpg");
        if fs::write(&tmp, &bytes).await.is_ok() {
            thumb_path = Some(tmp);
        }
    }

    let phase_msg = if options.mp3 {
        "converting to MP3…"
    } else if needs_extract_audio {
        "extracting audio…"
    } else if options.clip.is_some() {
        "trimming clip…"
    } else if options.embed_metadata {
        "embedding metadata…"
    } else {
        "packaging into MP4…"
    };
    progress.phase(phase_msg);

    let result = run_post_ffmpeg(
        media,
        input,
        dest,
        options,
        needs_extract_audio,
        thumb_path.as_deref(),
        false,
    )
    .await;
    let final_result = match result {
        Ok(()) => Ok(()),
        // If stream copy fails (e.g. WebM/VP8/Opus into MP4 or non-keyframe clip), fall back to re-encoding.
        Err(Error::Ffmpeg(_)) if !options.mp3 => {
            run_post_ffmpeg(
                media,
                input,
                dest,
                options,
                needs_extract_audio,
                thumb_path.as_deref(),
                true,
            )
            .await
        }
        Err(e) => Err(e),
    };
    if let Some(tmp) = thumb_path {
        let _ = fs::remove_file(tmp).await;
    }
    final_result
}

async fn run_post_ffmpeg(
    media: &Media,
    input: &Path,
    dest: &Path,
    options: &DownloadOptions,
    needs_extract_audio: bool,
    thumb: Option<&Path>,
    reencode: bool,
) -> Result<()> {
    let ext = dest.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let staged = dest.with_extension(format!("rjs-post.{ext}"));
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.kill_on_drop(true);
    cmd.args(["-y", "-loglevel", "error"]);
    if let Some(clip) = options.clip {
        if let Some(start) = clip.start {
            cmd.args(["-ss", &format!("{start:.3}")]);
        }
        if let Some(end) = clip.end {
            cmd.args(["-to", &format!("{end:.3}")]);
        }
    }
    cmd.arg("-i").arg(input);

    let attach_cover =
        thumb.is_some() && matches!(ext, "mp4" | "m4a" | "mp3") && (!options.mp3 || !reencode);
    if attach_cover && let Some(thumb) = thumb {
        cmd.arg("-i").arg(thumb);
    }

    if options.mp3 {
        cmd.args(["-map", "0:a:0"]);
        if attach_cover {
            cmd.args(["-map", "1:v:0", "-c:v", "copy", "-id3v2_version", "3"]);
        } else {
            cmd.arg("-vn");
        }
        cmd.args(["-c:a", "libmp3lame", "-q:a", "2"]);
    } else if needs_extract_audio {
        cmd.args(["-map", "0:a:0"]);
        if attach_cover {
            cmd.args([
                "-map",
                "1:v:0",
                "-c:v",
                "mjpeg",
                "-disposition:v:0",
                "attached_pic",
            ]);
        } else {
            cmd.arg("-vn");
        }
        if reencode {
            cmd.args(["-c:a", "aac", "-b:a", "192k"]);
        } else {
            cmd.args(["-c:a", "copy"]);
        }
    } else {
        cmd.args(["-map", "0:v?", "-map", "0:a?", "-map", "0:s?"]);
        if attach_cover {
            cmd.args([
                "-map",
                "1:v:0",
                "-c:v:1",
                "mjpeg",
                "-disposition:v:1",
                "attached_pic",
            ]);
        }
        if reencode {
            if ext == "mp4" {
                cmd.args([
                    "-c:v:0", "libx264", "-preset", "fast", "-crf", "20", "-c:a", "aac", "-b:a",
                    "192k",
                ]);
            } else {
                cmd.args(["-c", "copy"]);
            }
        } else {
            cmd.args(["-c:v:0", "copy", "-c:a", "copy"]);
        }
        if ext == "mp4" {
            cmd.args(["-movflags", "+faststart"]);
        }
    }

    if options.embed_metadata {
        if let Some(title) = media.title.as_deref() {
            cmd.args(["-metadata", &format!("title={title}")]);
        }
        if let Some(author) = media.author.as_deref() {
            cmd.args(["-metadata", &format!("artist={author}")]);
        }
        cmd.args([
            "-metadata",
            &format!(
                "comment={}:{}",
                media.platform.name().to_lowercase(),
                media.id
            ),
        ]);
    }

    cmd.arg(&staged);
    let status = match tokio::time::timeout(Duration::from_secs(15), cmd.status()).await {
        Ok(res) => res,
        Err(_) => {
            let _ = fs::remove_file(&staged).await;
            return Err(Error::Ffmpeg("remote clip timed out".into()));
        }
    };
    match status {
        Ok(s) if s.success() => {
            fs::rename(&staged, dest).await?;
            Ok(())
        }
        Ok(s) => {
            let _ = fs::remove_file(&staged).await;
            Err(Error::Ffmpeg(format!("post-processing failed ({s})")))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::Ffmpeg(
            "ffmpeg is not installed; it's needed for audio extraction, clipping, or metadata"
                .into(),
        )),
        Err(e) => Err(Error::Io(e)),
    }
}

/// Embeds WebVTT subtitle files directly into `media_path` as soft subtitle tracks.
pub async fn embed_subtitles(media_path: &Path, subtitles: &[(String, PathBuf)]) -> Result<()> {
    if subtitles.is_empty() {
        return Ok(());
    }
    ensure_ffmpeg().await?;
    let ext = media_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("mp4");
    if !matches!(ext, "mp4" | "mkv" | "webm") {
        return Ok(());
    }
    let staged = media_path.with_extension(format!("rjs-subs.{ext}"));
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.kill_on_drop(true);
    cmd.args(["-y", "-loglevel", "error", "-i"]).arg(media_path);
    for (_, sub_path) in subtitles {
        cmd.arg("-i").arg(sub_path);
    }
    cmd.args(["-map", "0"]);
    for i in 0..subtitles.len() {
        cmd.args(["-map", &format!("{}:0", i + 1)]);
    }
    cmd.args(["-c:v", "copy", "-c:a", "copy"]);
    let sub_codec = if ext == "mp4" { "mov_text" } else { "webvtt" };
    cmd.args(["-c:s", sub_codec]);
    for (i, (lang, _)) in subtitles.iter().enumerate() {
        let code: String = lang.chars().take(3).collect();
        cmd.args([&format!("-metadata:s:s:{i}"), &format!("language={code}")]);
    }
    cmd.arg(&staged);
    let status = match tokio::time::timeout(Duration::from_secs(15), cmd.status()).await {
        Ok(res) => res,
        Err(_) => {
            let _ = fs::remove_file(&staged).await;
            return Err(Error::Ffmpeg("remote clip timed out".into()));
        }
    };
    match status {
        Ok(s) if s.success() => {
            fs::rename(&staged, media_path).await?;
            Ok(())
        }
        Ok(s) => {
            let _ = fs::remove_file(&staged).await;
            Err(Error::Ffmpeg(format!("embedding subtitles failed ({s})")))
        }
        Err(e) => Err(Error::Io(e)),
    }
}

/// Downloads a WebVTT subtitle file next to `media_path` as `<stem>.<lang>.vtt`.
pub async fn download_subtitle(
    client: &Client,
    subtitle: &Subtitle,
    media_path: &Path,
    skip_existing: bool,
) -> Result<Saved> {
    let lang: String = subtitle
        .lang
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let lang = if lang.is_empty() { "sub" } else { &lang };
    let stem = media_path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("video");
    let dest = media_path.with_file_name(format!("{stem}.{lang}.vtt"));
    if skip_existing && fs::try_exists(&dest).await? {
        return Ok(Saved {
            path: dest,
            skipped: true,
        });
    }

    let headers = header_map(&subtitle.headers);
    let resp = send_with_retry(|| {
        client
            .http_for(&subtitle.url)
            .get(&subtitle.url)
            .headers(headers.clone())
            .send()
    })
    .await?;
    let bytes = resp.bytes().await?;
    if bytes.is_empty() {
        return Err(Error::Stream("subtitle file was empty".into()));
    }
    let part = part_path(&dest, "part");
    fs::write(&part, &bytes).await?;
    fs::rename(&part, &dest).await?;
    Ok(Saved {
        path: dest,
        skipped: false,
    })
}

fn merged_ext(video: &Format, audio: &Format) -> &'static str {
    if video.ext == "webm" && audio.ext == "webm" {
        return "webm";
    }
    let incompat = [video.codec.as_deref(), audio.codec.as_deref()]
        .into_iter()
        .flatten()
        .any(|c| {
            let c = c.to_ascii_lowercase();
            c.contains("vp8") || c.contains("vorbis")
        });
    if incompat { "mkv" } else { "mp4" }
}

// TikTok advertises several URLs for the same encoding; YouTube often offers
// both direct HTTP and HLS streams at the exact same resolution (where one may
// return 403 while the sibling works). Retry same-quality siblings only; never
// replace a requested quality with a smaller or silent variant.
async fn download_single(
    client: &Client,
    media: &Media,
    primary: &Format,
    dest: &Path,
    label: &str,
    options: &DownloadOptions,
    progress: &dyn Progress,
) -> Result<(PathBuf, f64)> {
    let mut candidates = vec![primary];
    if media.platform == crate::Platform::TikTok {
        let mut seen = std::collections::HashSet::from([primary.url.as_str()]);
        candidates.extend(
            media
                .formats
                .iter()
                .rev()
                .filter(|f| {
                    f.width == primary.width
                        && f.height == primary.height
                        && f.codec == primary.codec
                        && f.bitrate == primary.bitrate
                        && f.has_audio == primary.has_audio
                        && f.has_video == primary.has_video
                        && f.protocol == primary.protocol
                        && f.ext == primary.ext
                        && seen.insert(f.url.as_str())
                })
                .take(3),
        );
    } else if media.platform == crate::Platform::YouTube
        && !options
            .format
            .as_deref()
            .is_some_and(|wanted| wanted.trim().eq_ignore_ascii_case(&primary.id))
    {
        let mut seen = std::collections::HashSet::from([primary.url.as_str()]);
        let mut siblings: Vec<&Format> = media
            .formats
            .iter()
            .filter(|f| {
                f.has_video == primary.has_video
                    && f.has_audio == primary.has_audio
                    && if primary.has_video {
                        primary.width.is_some()
                            && primary.height.is_some()
                            && f.width == primary.width
                            && f.height == primary.height
                    } else {
                        f.audio_language == primary.audio_language
                    }
                    && seen.insert(f.url.as_str())
            })
            .collect();
        // Prefer trying the alternate protocol (e.g. HLS if direct HTTP got 403),
        // then highest bitrate at that exact same resolution.
        siblings.sort_by_key(|f| {
            std::cmp::Reverse((f.protocol != primary.protocol, f.bitrate.unwrap_or(0)))
        });
        candidates.extend(siblings.into_iter().take(2));
    }
    if candidates.len() == 1 {
        return download_file_with_offset(client, primary, dest, label, options, progress).await;
    }
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let mut last_error = None;
    for (idx, candidate) in candidates.into_iter().enumerate() {
        if idx > 0 {
            progress.selected(candidate);
        }
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let attempt = dest
            .parent()
            .unwrap_or(Path::new("."))
            .join(format!(".rjs-mirror-{}-{id}", std::process::id()));
        fs::create_dir(&attempt).await?;
        let target = attempt.join(dest.file_name().expect("media filename"));
        let result =
            download_file_with_offset(client, candidate, &target, label, options, progress).await;
        match result {
            Ok((path, offset)) => {
                let final_path = dest.with_extension(path.extension().unwrap_or_default());
                let moved = fs::rename(&path, &final_path).await;
                let _ = fs::remove_dir_all(&attempt).await;
                moved?;
                return Ok((final_path, offset));
            }
            Err(error) => {
                let _ = fs::remove_dir_all(&attempt).await;
                let can_try_sibling = media.platform == crate::Platform::TikTok
                    || matches!(&error, Error::Network(e) if e.status() == Some(StatusCode::FORBIDDEN))
                    || matches!(&error, Error::Stream(_));
                last_error = Some(error);
                if !can_try_sibling {
                    break;
                }
            }
        }
    }
    Err(last_error.expect("at least one candidate"))
}

/// Downloads one format and returns `(saved_path, hls_clip_offset_secs)`.
async fn download_file_with_offset(
    client: &Client,
    format: &Format,
    dest: &Path,
    label: &str,
    options: &DownloadOptions,
    progress: &dyn Progress,
) -> Result<(PathBuf, f64)> {
    if format.protocol == Protocol::Hls {
        return hls::download(client, format, dest, label, options, progress).await;
    }
    let path = download_file(client, format, dest, label, options, progress).await?;
    Ok((path, 0.0))
}

/// Downloads one format and returns where it was saved (normally `dest`).
async fn download_file(
    client: &Client,
    format: &Format,
    dest: &Path,
    label: &str,
    options: &DownloadOptions,
    progress: &dyn Progress,
) -> Result<PathBuf> {
    if format.protocol == Protocol::Hls {
        return hls::download(client, format, dest, label, options, progress)
            .await
            .map(|(path, _)| path);
    }
    let mut headers = request_headers(format);
    let mut fallback_parts = None;
    let small = format.size.is_some_and(|size| size < 2 * MIN_PIECE);
    if (options.connections <= 1 || small)
        && !fs::try_exists(part_path(dest, "parts-manifest")).await?
    {
        download_whole_with_hint(
            client,
            &format.url,
            &headers,
            dest,
            label,
            format.size,
            progress,
        )
        .await?;
    } else {
        let probe = probe_range(client, &format.url, &headers).await?;
        reject_text_response(probe.headers())?;
        if probe.status() == StatusCode::OK {
            // The server ignored Range and already returned the whole response; stream it directly.
            save_response(probe, format.size, dest, label, progress).await?;
        } else {
            let total = if probe.status() == StatusCode::PARTIAL_CONTENT {
                content_range(probe.headers())
                    .filter(|&(start, end, _)| start == 0 && end == 0)
                    .map(|(_, _, total)| total)
            } else {
                None
            };
            // A validator (strong ETag or Last-Modified) pins every parallel request to
            // the same representation. Without one, use one response instead of risking
            // mixed remote versions.
            let etag = probe
                .headers()
                .get(ETAG)
                .filter(|value| {
                    value
                        .to_str()
                        .is_ok_and(|s| s.starts_with('"') && s.ends_with('"'))
                })
                .cloned();
            let last_modified = if etag.is_none() {
                probe
                    .headers()
                    .get(LAST_MODIFIED)
                    .filter(|value| !value.is_empty())
                    .cloned()
            } else {
                None
            };
            let has_validator = etag.is_some() || last_modified.is_some();
            drop(probe);
            if let Some(etag) = etag {
                headers.insert(IF_MATCH, etag);
            } else if let Some(lm) = last_modified {
                headers.insert(IF_UNMODIFIED_SINCE, lm);
            }

            match total.filter(|_| has_validator) {
                Some(total) => {
                    let result = download_pieces(
                        client,
                        &format.url,
                        &headers,
                        dest,
                        total,
                        label,
                        options,
                        progress,
                    )
                    .await;
                    if result.is_err() {
                        // Some CDNs accept the probe but ignore later range requests.
                        // Restart with a complete response; never append it to a piece.
                        headers.remove(IF_MATCH);
                        headers.remove(IF_UNMODIFIED_SINCE);
                        download_whole_with_hint(
                            client,
                            &format.url,
                            &headers,
                            dest,
                            label,
                            format.size,
                            progress,
                        )
                        .await?;
                        fallback_parts = Some(total);
                    }
                }
                None => {
                    download_whole_with_hint(
                        client,
                        &format.url,
                        &headers,
                        dest,
                        label,
                        format.size,
                        progress,
                    )
                    .await?;
                }
            }
        }
    }
    // A successful HTTP status does not guarantee a video/image body.
    let mut file = File::open(dest).await?;
    let mut prefix = [0u8; 1024];
    let n = file.read(&mut prefix).await?;
    if n == 0 || looks_like_error_page(&prefix[..n]) {
        drop(file);
        fs::remove_file(dest).await?;
        return Err(Error::InvalidMedia(
            "server returned a page instead of media",
        ));
    }
    if let Some(total) = fallback_parts {
        let count = (total / MIN_PIECE).clamp(1, options.connections.clamp(1, 32) as u64);
        for index in 0..count {
            let path = part_path(dest, &format!("part{index}of{count}"));
            match fs::remove_file(path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        for suffix in ["parts-manifest", "pwrite-state", "part"] {
            match fs::remove_file(part_path(dest, suffix)).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(dest.to_path_buf())
}

async fn probe_range(client: &Client, url: &str, headers: &HeaderMap) -> Result<reqwest::Response> {
    for attempt in 0..=2 {
        let response = client
            .http_for(url)
            .get(url)
            .headers(headers.clone())
            .header(RANGE, "bytes=0-0")
            .send()
            .await;
        let mut delay = Duration::from_millis(200 * (attempt + 1));
        let result = match response {
            Ok(response) => {
                if let Some(seconds) = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                {
                    delay = Duration::from_secs(seconds.min(2));
                }
                response.error_for_status().map_err(Error::from)
            }
            Err(error) => Err(Error::from(error)),
        };
        match result {
            Err(error) if attempt < 2 && error.is_retryable() => tokio::time::sleep(delay).await,
            result => return result,
        }
    }
    unreachable!("the last attempt returns")
}

/// Splits the file into ranges, downloads them in parallel into `.part` files,
/// then joins them. Parts are resumed only when their representation matches.
#[allow(clippy::too_many_arguments)]
async fn download_pieces(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    dest: &Path,
    total: u64,
    label: &str,
    options: &DownloadOptions,
    progress: &dyn Progress,
) -> Result<()> {
    let count = (total / MIN_PIECE).clamp(1, options.connections.clamp(1, 32) as u64);
    #[cfg(unix)]
    if count > 1 {
        return download_pieces_pwrite(client, url, headers, dest, total, count, label, progress)
            .await;
    }
    let piece = total.div_ceil(count);
    let pieces: Vec<(PathBuf, u64, u64)> = (0..count)
        .map(|i| {
            let start = i * piece;
            let end = start.saturating_add(piece).min(total) - 1;
            (part_path(dest, &format!("part{i}of{count}")), start, end)
        })
        .collect();

    // Bind saved parts to the exact representation and partitioning, without
    // storing the potentially sensitive URL itself.
    use sha2::{Digest, Sha256};
    let validator = headers
        .get(IF_MATCH)
        .or_else(|| headers.get(IF_UNMODIFIED_SINCE))
        .ok_or(Error::InvalidMedia("range download has no validator"))?;
    let mut hash = Sha256::new();
    hash.update(url.as_bytes());
    hash.update([0]);
    hash.update(validator.as_bytes());
    hash.update(total.to_be_bytes());
    hash.update(count.to_be_bytes());
    let manifest_data = hash.finalize().to_vec();
    let manifest = part_path(dest, "parts-manifest");
    let matches = match fs::metadata(&manifest).await {
        Ok(meta) if meta.len() == 32 => fs::read(&manifest)
            .await
            .ok()
            .is_some_and(|data| data == manifest_data),
        _ => false,
    };
    if !matches {
        for (path, _, _) in &pieces {
            match fs::remove_file(path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        let temporary = part_path(dest, "parts-manifest.tmp");
        fs::write(&temporary, manifest_data).await?;
        fs::rename(temporary, &manifest).await?;
    }
    let mut already = 0;
    for (path, start, end) in &pieces {
        let len = file_len(path).await;
        if len > end - start + 1 {
            fs::remove_file(path).await?;
        } else {
            already += len;
        }
    }
    progress.start(label, Some(total), already);

    try_join_all(pieces.iter().map(|(path, start, end)| {
        fetch_range(client, url, headers, path, *start, *end, total, progress)
    }))
    .await?;

    let (first, _, _) = &pieces[0];
    let joined = part_path(dest, "part");
    fs::rename(first, &joined).await?;
    let mut out = OpenOptions::new().append(true).open(&joined).await?;
    for (path, _, _) in &pieces[1..] {
        tokio::io::copy(&mut File::open(path).await?, &mut out).await?;
        fs::remove_file(path).await?;
    }
    out.flush().await?;
    fs::rename(&joined, dest).await?;
    let _ = fs::remove_file(manifest).await;
    Ok(())
}

/// Zero-copy parallel range download: pre-allocates a single output file and writes
/// all `count` parallel byte ranges directly at their exact offsets via `pwrite`
/// (`FileExt::write_all_at`), then renames atomically without copying a single byte.
#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn download_pieces_pwrite(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    dest: &Path,
    total: u64,
    count: u64,
    label: &str,
    progress: &dyn Progress,
) -> Result<()> {
    use sha2::{Digest, Sha256};

    let validator = headers
        .get(IF_MATCH)
        .or_else(|| headers.get(IF_UNMODIFIED_SINCE))
        .ok_or(Error::InvalidMedia("range download has no validator"))?;
    let mut hash = Sha256::new();
    hash.update(url.as_bytes());
    hash.update([0]);
    hash.update(validator.as_bytes());
    hash.update(total.to_be_bytes());
    hash.update(count.to_be_bytes());
    let manifest_hash: [u8; 32] = hash.finalize().into();

    let count_usize = count as usize;
    let piece = total.div_ceil(count);
    let ranges: Vec<(usize, u64, u64)> = (0..count)
        .map(|i| {
            let start = i * piece;
            let end = start.saturating_add(piece).min(total) - 1;
            (i as usize, start, end)
        })
        .collect();

    let pwrite_path = part_path(dest, "part");
    let state_path = part_path(dest, "pwrite-state");
    let expected_state_len = 32 + count_usize * 8;

    let mut written = vec![0u64; count_usize];
    let resumed = match (
        fs::metadata(&pwrite_path).await,
        fs::read(&state_path).await,
    ) {
        (Ok(meta), Ok(data))
            if meta.len() == total
                && data.len() == expected_state_len
                && data[..32] == manifest_hash =>
        {
            let mut valid = true;
            for (idx, start, end) in &ranges {
                let off = 32 + idx * 8;
                let w = u64::from_be_bytes(data[off..off + 8].try_into().unwrap());
                if w > end - start + 1 {
                    valid = false;
                    break;
                }
                written[*idx] = w;
            }
            valid
        }
        _ => false,
    };

    let std_file = if resumed {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&pwrite_path)?
    } else {
        written.fill(0);
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&pwrite_path)?;
        f.set_len(total)?;
        save_pwrite_state(&state_path, &manifest_hash, &written)?;
        f
    };

    let already: u64 = written.iter().sum();
    progress.start(label, Some(total), already);

    let shared_file = Arc::new(std_file);
    let state = Arc::new(Mutex::new(written));

    try_join_all(ranges.iter().map(|&(idx, start, end)| {
        fetch_range_pwrite(
            client,
            url,
            headers,
            Arc::clone(&shared_file),
            Arc::clone(&state),
            &state_path,
            manifest_hash,
            idx,
            start,
            end,
            total,
            progress,
        )
    }))
    .await?;

    drop(shared_file);
    fs::rename(&pwrite_path, dest).await?;
    let _ = fs::remove_file(&state_path).await;
    let _ = fs::remove_file(part_path(dest, "parts-manifest")).await;
    Ok(())
}

#[cfg(unix)]
fn save_pwrite_state(path: &Path, hash: &[u8; 32], written: &[u64]) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(32 + written.len() * 8);
    buf.extend_from_slice(hash);
    for &w in written {
        buf.extend_from_slice(&w.to_be_bytes());
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, &buf)?;
    std::fs::rename(&tmp, path)
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn fetch_range_pwrite(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    file: Arc<std::fs::File>,
    state: Arc<Mutex<Vec<u64>>>,
    state_path: &Path,
    manifest_hash: [u8; 32],
    idx: usize,
    start: u64,
    end: u64,
    total: u64,
    progress: &dyn Progress,
) -> Result<()> {
    let want = end - start + 1;
    let mut failures = 0;
    loop {
        let have = state.lock().expect("pwrite state lock")[idx];
        if have > want {
            return Err(Error::InvalidMedia(
                "downloaded range exceeds its expected size",
            ));
        }
        if have == want {
            return Ok(());
        }

        let chunk_end = end.min((start + have).saturating_add(MAX_RANGE_CHUNK - 1));
        let (result, received) = stream_range_pwrite(
            client,
            url,
            headers,
            &file,
            start + have,
            chunk_end,
            total,
            progress,
        )
        .await;
        if received > 0 {
            let mut guard = state.lock().expect("pwrite state lock");
            guard[idx] = have + received;
            let _ = save_pwrite_state(state_path, &manifest_hash, &guard);
        }
        if result.is_ok() {
            failures = 0;
            continue;
        }
        let now_have = state.lock().expect("pwrite state lock")[idx];
        if now_have == want {
            return result;
        }
        if matches!(&result, Err(Error::InvalidMedia(_)))
            || matches!(&result, Err(Error::Network(error)) if error.status().is_some())
        {
            return result;
        }
        if now_have > have {
            failures = 0;
            continue;
        }
        failures += 1;
        if failures > RETRIES {
            return result.and(Err(Error::Io(std::io::Error::other(
                "server stopped sending data before the download finished",
            ))));
        }
        tokio::time::sleep(Duration::from_millis(500 * u64::from(failures))).await;
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
async fn stream_range_pwrite(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    file: &std::fs::File,
    start: u64,
    end: u64,
    total: u64,
    progress: &dyn Progress,
) -> (Result<()>, u64) {
    use std::os::unix::fs::FileExt;

    let mut resp = match client
        .http_for(url)
        .get(url)
        .headers(headers.clone())
        .header(RANGE, format!("bytes={start}-{end}"))
        .send()
        .await
        .and_then(reqwest::Response::error_for_status)
    {
        Ok(r) => r,
        Err(e) => return (Err(e.into()), 0),
    };
    if let Err(e) = reject_text_response(resp.headers()) {
        return (Err(e), 0);
    }
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return (
            Err(Error::InvalidMedia(
                "server ignored the requested byte range",
            )),
            0,
        );
    }
    if content_range(resp.headers()) != Some((start, end, total)) {
        return (
            Err(Error::InvalidMedia(
                "server returned an inconsistent byte range",
            )),
            0,
        );
    }
    if let Err(e) = reject_encoded_response(resp.headers()) {
        return (Err(e), 0);
    }
    if let (Some(expected), Some(actual)) = (headers.get(IF_MATCH), resp.headers().get(ETAG))
        && expected != actual
    {
        return (
            Err(Error::InvalidMedia(
                "server returned a different representation",
            )),
            0,
        );
    }
    if let (Some(expected), Some(actual)) = (
        headers.get(IF_UNMODIFIED_SINCE),
        resp.headers().get(LAST_MODIFIED),
    ) && expected != actual
    {
        return (
            Err(Error::InvalidMedia(
                "server returned a different representation",
            )),
            0,
        );
    }
    let expected = end - start + 1;
    if resp
        .content_length()
        .is_some_and(|length| length != expected)
    {
        return (
            Err(Error::InvalidMedia(
                "byte range has an inconsistent content length",
            )),
            0,
        );
    }

    let mut received = 0u64;
    let mut write_offset = start;
    let mut buf = Vec::with_capacity(256 * 1024);
    let result: Result<()> = async {
        while let Some(chunk) = resp.chunk().await? {
            let chunk_len = chunk.len() as u64;
            if received + chunk_len > expected {
                return Err(Error::InvalidMedia(
                    "byte range body exceeds its expected size",
                ));
            }
            buf.extend_from_slice(&chunk);
            if buf.len() >= 256 * 1024 {
                file.write_all_at(&buf, write_offset)?;
                write_offset += buf.len() as u64;
                received += buf.len() as u64;
                buf.clear();
            }
            progress.advance(chunk_len);
        }
        if !buf.is_empty() {
            file.write_all_at(&buf, write_offset)?;
            received += buf.len() as u64;
            buf.clear();
        }
        if received != expected {
            return Err(Error::InvalidMedia("byte range body is truncated"));
        }
        Ok(())
    }
    .await;
    if !buf.is_empty() && file.write_all_at(&buf, write_offset).is_ok() {
        received += buf.len() as u64;
    }
    (result, received)
}

/// Downloads bytes `start..=end` into `path`, resuming after network errors.
#[allow(clippy::too_many_arguments)]
async fn fetch_range(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    path: &Path,
    start: u64,
    end: u64,
    total: u64,
    progress: &dyn Progress,
) -> Result<()> {
    let want = end - start + 1;
    let mut failures = 0;
    loop {
        let have = file_len(path).await;
        if have > want {
            return Err(Error::InvalidMedia(
                "downloaded range exceeds its expected size",
            ));
        }
        if have == want {
            return Ok(());
        }

        let chunk_end = end.min((start + have).saturating_add(MAX_RANGE_CHUNK - 1));
        let result = stream_range(
            client,
            url,
            headers,
            path,
            start + have,
            chunk_end,
            total,
            progress,
        )
        .await;
        if result.is_ok() {
            failures = 0;
            continue;
        }
        if file_len(path).await == want {
            return result;
        }
        if matches!(&result, Err(Error::InvalidMedia(_)))
            || matches!(&result, Err(Error::Network(error)) if error.status().is_some())
        {
            return result;
        }
        if file_len(path).await > have {
            failures = 0;
            continue;
        }
        failures += 1;
        if failures > RETRIES {
            return result.and(Err(Error::Io(std::io::Error::other(
                "server stopped sending data before the download finished",
            ))));
        }
        tokio::time::sleep(Duration::from_millis(500 * u64::from(failures))).await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_range(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    path: &Path,
    start: u64,
    end: u64,
    total: u64,
    progress: &dyn Progress,
) -> Result<()> {
    let mut resp = client
        .http_for(url)
        .get(url)
        .headers(headers.clone())
        .header(RANGE, format!("bytes={start}-{end}"))
        .send()
        .await?
        .error_for_status()?;
    reject_text_response(resp.headers())?;
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return Err(Error::InvalidMedia(
            "server ignored the requested byte range",
        ));
    }

    if content_range(resp.headers()) != Some((start, end, total)) {
        return Err(Error::InvalidMedia(
            "server returned an inconsistent byte range",
        ));
    }
    reject_encoded_response(resp.headers())?;
    if let (Some(expected), Some(actual)) = (headers.get(IF_MATCH), resp.headers().get(ETAG))
        && expected != actual
    {
        return Err(Error::InvalidMedia(
            "server returned a different representation",
        ));
    }
    if let (Some(expected), Some(actual)) = (
        headers.get(IF_UNMODIFIED_SINCE),
        resp.headers().get(LAST_MODIFIED),
    ) && expected != actual
    {
        return Err(Error::InvalidMedia(
            "server returned a different representation",
        ));
    }
    let expected = end - start + 1;
    if resp
        .content_length()
        .is_some_and(|length| length != expected)
    {
        return Err(Error::InvalidMedia(
            "byte range has an inconsistent content length",
        ));
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    let mut out = BufWriter::with_capacity(256 * 1024, file);
    let result = async {
        let mut received = 0u64;
        while let Some(chunk) = resp.chunk().await? {
            received += chunk.len() as u64;
            if received > expected {
                return Err(Error::InvalidMedia(
                    "byte range body exceeds its expected size",
                ));
            }
            out.write_all(&chunk).await?;
            progress.advance(chunk.len() as u64);
        }
        if received != expected {
            return Err(Error::InvalidMedia("byte range body is truncated"));
        }
        Ok(())
    }
    .await;
    // Keep whatever arrived before an error so the next attempt resumes from there.
    out.flush().await?;
    result
}

/// For servers that don't support byte ranges: one connection, no resume.
#[cfg_attr(not(test), allow(dead_code))]
async fn download_whole(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    dest: &Path,
    label: &str,
    progress: &dyn Progress,
) -> Result<()> {
    download_whole_with_hint(client, url, headers, dest, label, None, progress).await
}

async fn download_whole_with_hint(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    dest: &Path,
    label: &str,
    size_hint: Option<u64>,
    progress: &dyn Progress,
) -> Result<()> {
    for attempt in 0..=2 {
        match download_whole_once(client, url, headers, dest, label, size_hint, progress).await {
            Err(error) if attempt < 2 && error.is_retryable() => {
                tokio::time::sleep(Duration::from_millis(200 * (attempt + 1))).await;
            }
            result => return result,
        }
    }
    unreachable!("the last attempt returns")
}

async fn download_whole_once(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    dest: &Path,
    label: &str,
    size_hint: Option<u64>,
    progress: &dyn Progress,
) -> Result<()> {
    let resp = client
        .http_for(url)
        .get(url)
        .headers(headers.clone())
        .send()
        .await?
        .error_for_status()?;
    save_response(resp, size_hint, dest, label, progress).await
}

async fn save_response(
    mut resp: reqwest::Response,
    size_hint: Option<u64>,
    dest: &Path,
    label: &str,
    progress: &dyn Progress,
) -> Result<()> {
    reject_text_response(resp.headers())?;
    if resp.status() != StatusCode::OK {
        return Err(Error::InvalidMedia(
            "server did not return a complete response",
        ));
    }
    reject_encoded_response(resp.headers())?;
    let expected = resp.content_length();
    // Some CDNs omit Content-Length even though the extractor knows the size.
    progress.start(label, expected.or(size_hint), 0);

    let part = part_path(dest, "part");
    let mut out = BufWriter::with_capacity(256 * 1024, File::create(&part).await?);
    let mut received = 0u64;
    while let Some(chunk) = resp.chunk().await? {
        received += chunk.len() as u64;
        if expected.is_some_and(|length| received > length) {
            return Err(Error::InvalidMedia("response exceeds its expected size"));
        }
        out.write_all(&chunk).await?;
        progress.advance(chunk.len() as u64);
    }
    if expected.is_some_and(|length| received != length) {
        return Err(Error::InvalidMedia("response body is truncated"));
    }
    out.flush().await?;
    fs::rename(&part, dest).await?;
    Ok(())
}

async fn send_with_retry<F, Fut>(mut send: F) -> Result<reqwest::Response>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = std::result::Result<reqwest::Response, reqwest::Error>>,
{
    let mut failures = 0;
    loop {
        let result: Result<reqwest::Response> =
            async { Ok(send().await?.error_for_status()?) }.await;
        match result {
            Ok(resp) => return Ok(resp),
            Err(e) if permanent_http_error(&e) || failures >= RETRIES => return Err(e),
            Err(_) => {
                failures += 1;
                tokio::time::sleep(Duration::from_millis(500 * u64::from(failures))).await;
            }
        }
    }
}

fn permanent_http_error(error: &Error) -> bool {
    matches!(error, Error::Network(error) if error.status().is_some_and(|status| {
        status.is_client_error() && !matches!(status.as_u16(), 408 | 429)
    }))
}

async fn ensure_ffmpeg() -> Result<()> {
    match tokio::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
    {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::Ffmpeg(
            "ffmpeg is not installed; it's needed to join video and audio".into(),
        )),
        Err(e) => Err(Error::Io(e)),
    }
}

async fn merge(video: &Path, audio: &Path, dest: &Path) -> Result<()> {
    if run_ffmpeg(&[video, audio], &[], dest, "joining video and audio").await? {
        Ok(())
    } else {
        Err(Error::Ffmpeg(
            "ffmpeg is not installed; it's needed to join video and audio".into(),
        ))
    }
}

/// Joins video and audio streams while trimming each stream relative to its own
/// HLS slice offset so clipped HLS segments stay lip-synced to the millisecond.
async fn merge_clipped(
    video: &Path,
    video_offset: f64,
    audio: &Path,
    audio_offset: f64,
    clip: ClipRange,
    dest: &Path,
) -> Result<()> {
    let ext = dest.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let staged = dest.with_extension(format!("rjs-merge-clip.{ext}"));
    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.kill_on_drop(true);
    cmd.args(["-y", "-loglevel", "error"]);

    let duration = clip.end.map(|e| (e - clip.start.unwrap_or(0.0)).max(0.1));
    if let Some(start) = clip.start {
        cmd.args(["-ss", &format!("{:.3}", (start - video_offset).max(0.0))]);
    }
    if let Some(dur) = duration {
        cmd.args(["-t", &format!("{dur:.3}")]);
    }
    cmd.arg("-i").arg(video);

    if let Some(start) = clip.start {
        cmd.args(["-ss", &format!("{:.3}", (start - audio_offset).max(0.0))]);
    }
    if let Some(dur) = duration {
        cmd.args(["-t", &format!("{dur:.3}")]);
    }
    cmd.arg("-i").arg(audio);

    cmd.args(["-map", "0:v:0", "-map", "1:a:0", "-c", "copy"]);
    if ext == "mp4" {
        cmd.args(["-movflags", "+faststart"]);
    }
    cmd.arg(&staged);
    let status = cmd.status().await;
    match status {
        Ok(s) if s.success() => {
            fs::rename(&staged, dest).await?;
            Ok(())
        }
        Ok(s) => {
            let _ = fs::remove_file(&staged).await;
            Err(Error::Ffmpeg(format!(
                "joining clipped streams failed ({s})"
            )))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(Error::Ffmpeg(
            "ffmpeg is not installed; it's needed to join video and audio".into(),
        )),
        Err(e) => Err(Error::Io(e)),
    }
}

/// Copies the streams of `inputs` into `dest` without re-encoding. Returns
/// `false` when ffmpeg isn't installed.
async fn run_ffmpeg(inputs: &[&Path], extra: &[&str], dest: &Path, what: &str) -> Result<bool> {
    let mut command = tokio::process::Command::new("ffmpeg");
    command.kill_on_drop(true);
    command.args(["-y", "-loglevel", "error"]);
    for input in inputs {
        command.arg("-i").arg(input);
    }
    let extension = dest.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let staged = dest.with_extension(format!("rjs-ffmpeg.{extension}"));
    let status = command
        .args(["-c", "copy"])
        .args(extra)
        .arg(&staged)
        .status()
        .await;
    match status {
        Ok(status) if status.success() => {
            fs::rename(staged, dest).await?;
            Ok(true)
        }
        Ok(status) => {
            let _ = fs::remove_file(staged).await;
            Err(Error::Ffmpeg(format!("{what} failed ({status})")))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::Io(e)),
    }
}

fn reject_text_response(headers: &HeaderMap) -> Result<()> {
    let content_type = headers
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(
        content_type.as_str(),
        "text/html" | "application/xhtml+xml" | "application/json" | "text/xml" | "application/xml"
    ) {
        return Err(Error::InvalidMedia(
            "server returned a page instead of media",
        ));
    }
    Ok(())
}

fn looks_like_error_page(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    let prefix = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    [
        "<!doctype",
        "<html",
        "<head",
        "<body",
        "<?xml",
        "<error",
        "{",
        "[",
    ]
    .iter()
    .any(|start| prefix.starts_with(start))
}

fn request_headers(format: &Format) -> HeaderMap {
    header_map(&format.headers)
}

fn header_map(pairs: &[(String, String)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    // Compressed responses would break byte ranges.
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    for (name, value) in pairs {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(name, value);
        }
    }
    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    headers.remove(RANGE);
    headers.remove(IF_MATCH);
    headers.remove(IF_UNMODIFIED_SINCE);
    headers
}

fn reject_encoded_response(headers: &HeaderMap) -> Result<()> {
    if headers
        .get(CONTENT_ENCODING)
        .is_some_and(|value| value != "identity")
    {
        return Err(Error::InvalidMedia(
            "server returned encoded bytes for an identity request",
        ));
    }
    Ok(())
}

fn content_range(headers: &HeaderMap) -> Option<(u64, u64, u64)> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let (start, end, total) = (
        start.parse::<u64>().ok()?,
        end.parse::<u64>().ok()?,
        total.parse::<u64>().ok()?,
    );
    (start <= end && end < total).then_some((start, end, total))
}

/// Reads the total size from `Content-Range: bytes 0-0/12345`.
#[cfg(test)]
fn total_from_content_range(headers: &HeaderMap) -> Option<u64> {
    content_range(headers).map(|(_, _, total)| total)
}

fn part_path(dest: &Path, suffix: &str) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{suffix}"));
    dest.with_file_name(name)
}

async fn file_len(path: &Path) -> u64 {
    fs::metadata(path).await.map(|m| m.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    };

    async fn serve_once(response: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/video", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut buffer = [0; 1024];
            while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buffer).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buffer[..n]);
            }
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        (url, server)
    }

    #[tokio::test]
    async fn forbidden_range_stops_without_retry_delay() {
        let (url, server) =
            serve_once("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        let result = tokio::time::timeout(
            Duration::from_millis(400),
            fetch_range(
                &Client::new().unwrap(),
                &url,
                &HeaderMap::new(),
                Path::new("/unused-for-403-test"),
                0,
                9,
                10,
                &NoProgress,
            ),
        )
        .await
        .expect("a permanent 403 must return before the first retry delay");
        assert!(
            matches!(result, Err(Error::Network(error)) if error.status() == Some(StatusCode::FORBIDDEN))
        );
        server.await.unwrap();
    }

    #[derive(Default)]
    struct RecordedProgress {
        totals: Mutex<Vec<Option<u64>>>,
        bytes: AtomicU64,
        formats: Mutex<Vec<String>>,
        notes: Mutex<Vec<String>>,
    }

    impl Progress for RecordedProgress {
        fn start(&self, _: &str, total: Option<u64>, _: u64) {
            self.totals.lock().unwrap().push(total);
        }
        fn advance(&self, bytes: u64) {
            self.bytes.fetch_add(bytes, Ordering::Relaxed);
        }
        fn selected(&self, format: &Format) {
            self.formats.lock().unwrap().push(format.id.clone());
        }
        fn note(&self, message: &str) {
            self.notes.lock().unwrap().push(message.to_owned());
        }
    }

    fn youtube_fixture(base: &str) -> Media {
        let mut high = Format::mp4("137", format!("{base}/blocked"));
        high.width = Some(1920);
        high.height = Some(1080);
        let mut low = Format::mp4("18", format!("{base}/combined"));
        low.width = Some(640);
        low.height = Some(360);
        Media {
            platform: crate::Platform::YouTube,
            kind: crate::MediaKind::Video,
            id: "test-video1".into(),
            title: None,
            author: None,
            thumbnail: None,
            duration: None,
            index: None,
            formats: vec![high, low],
            subtitles: Vec::new(),
        }
    }

    #[tokio::test]
    async fn changing_formats_resumes_only_the_chosen_stream() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chosen = Format::mp4(
            "new",
            format!("http://{}/video-new", listener.local_addr().unwrap()),
        );
        let server = tokio::spawn(async move {
            for step in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = stream.read(&mut buffer).await.unwrap();
                    assert!(n > 0);
                    request.extend_from_slice(&buffer[..n]);
                }
                let response = if step == 0 {
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/11\r\nETag: \"v-new\"\r\nConnection: close\r\n\r\nh"
                } else {
                    assert!(
                        String::from_utf8(request)
                            .unwrap()
                            .to_ascii_lowercase()
                            .contains("range: bytes=0-10")
                    );
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: 11\r\nContent-Range: bytes 0-10/11\r\nETag: \"v-new\"\r\nConnection: close\r\n\r\nhello world"
                };
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let dir = std::env::temp_dir().join(format!(
            "rjs-choice-resume-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).await.unwrap();
        let dest = dir.join("video.mp4");
        fs::write(part_path(&dest, "parts-manifest"), [1u8; 32])
            .await
            .unwrap();
        fs::write(part_path(&dest, "part0of1"), b"wrong")
            .await
            .unwrap();
        download_file(
            &Client::new().unwrap(),
            &chosen,
            &dest,
            "video",
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(dest).await.unwrap(), b"hello world");
        server.await.unwrap();
        fs::remove_dir_all(dir).await.unwrap();
    }

    #[tokio::test]
    async fn highest_quality_is_never_replaced() {
        let (url, server) =
            serve_once("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
        let base = url.trim_end_matches("/video");
        let media = youtube_fixture(base);
        let progress = RecordedProgress::default();
        let options = DownloadOptions::default();
        let result = download_media(
            &Client::new().unwrap(),
            &media,
            Path::new("/unused-for-403-test"),
            &options,
            &progress,
        )
        .await;
        assert!(
            matches!(result, Err(Error::Network(error)) if error.status() == Some(StatusCode::FORBIDDEN))
        );
        assert!(progress.notes.lock().unwrap().is_empty());
        assert_eq!(*progress.formats.lock().unwrap(), ["137"]);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn chunked_response_keeps_known_size_and_reports_received_bytes() {
        let (url, server) = serve_once("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\nb\r\nhello world\r\n0\r\n\r\n").await;
        let mut format = Format::mp4("test", url);
        format.size = Some(11);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rjs-progress-{unique}.mp4"));
        let progress = RecordedProgress::default();
        download_whole_with_hint(
            &Client::new().unwrap(),
            &format.url,
            &HeaderMap::new(),
            &path,
            "video",
            format.size,
            &progress,
        )
        .await
        .unwrap();
        assert_eq!(*progress.totals.lock().unwrap(), [Some(11)]);
        assert_eq!(progress.bytes.load(Ordering::Relaxed), 11);
        assert_eq!(fs::read(&path).await.unwrap(), b"hello world");
        fs::remove_file(path).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn validates_ranges_and_resumes_local_http_response() {
        use std::io::Write;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/video", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for response in [
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-2/4\r\nContent-Length: 2\r\nConnection: close\r\n\r\nbc",
                "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-3/4\r\nContent-Length: 2\r\nConnection: close\r\n\r\ncd",
            ] {
                let mut socket = crate::test_http::accept(&listener).unwrap();
                crate::test_http::request(&mut socket).unwrap();
                socket.write_all(response.as_bytes()).unwrap();
            }
        });
        let path = std::env::temp_dir().join(format!("rjs-range-test-{}", std::process::id()));
        tokio::fs::write(&path, b"ab").await.unwrap();
        let client = Client::new().unwrap();
        assert!(
            stream_range(
                &client,
                &url,
                &HeaderMap::new(),
                &path,
                2,
                3,
                4,
                &NoProgress
            )
            .await
            .is_err()
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"ab");
        stream_range(
            &client,
            &url,
            &HeaderMap::new(),
            &path,
            2,
            3,
            4,
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"abcd");
        tokio::fs::remove_file(path).await.unwrap();
        server.join().unwrap();
    }

    fn local_server(
        responses: Vec<&'static str>,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/video", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for response in responses {
                let mut socket = crate::test_http::accept(&listener).unwrap();
                let data = crate::test_http::request(&mut socket).unwrap();
                requests.push(String::from_utf8_lossy(&data).to_ascii_lowercase());
                socket.write_all(response.as_bytes()).unwrap();
            }
            requests
        });
        (url, server)
    }

    fn test_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rjs-{}-{name}", std::process::id()))
    }

    #[tokio::test]
    async fn rejects_inconsistent_parallel_responses_and_truncated_whole() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-1/4\r\nContent-Length: 2\r\n\r\nab",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-2/4\r\nContent-Length: 1\r\n\r\nc",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nabcd",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-3/4\r\nETag: \"new\"\r\nContent-Length: 2\r\n\r\ncd",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nab",
        ]);
        let client = Client::new().unwrap();
        let path = test_path("bad-range");
        let mut headers = HeaderMap::new();
        headers.insert(IF_MATCH, HeaderValue::from_static("\"old\""));
        for _ in 0..4 {
            assert!(
                stream_range(&client, &url, &headers, &path, 2, 3, 4, &NoProgress)
                    .await
                    .is_err()
            );
            assert!(!path.exists());
        }
        assert!(
            download_whole(&client, &url, &HeaderMap::new(), &path, "test", &NoProgress)
                .await
                .is_err()
        );
        assert!(!path.exists());
        let _ = fs::remove_file(part_path(&path, "part")).await;
        server.join().unwrap();
    }

    #[tokio::test]
    async fn ignored_range_restarts_with_a_whole_response() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/4\r\nETag: \"v1\"\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
        ]);
        let path = test_path("fallback.mp4");
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(url.as_bytes());
        hash.update([0]);
        hash.update(b"\"v1\"");
        hash.update(4u64.to_be_bytes());
        hash.update(1u64.to_be_bytes());
        fs::write(part_path(&path, "parts-manifest"), hash.finalize().to_vec())
            .await
            .unwrap();
        fs::write(part_path(&path, "part0of1"), b"a").await.unwrap();
        let client = Client::new().unwrap();
        download_file(
            &client,
            &Format::mp4("test", &url),
            &path,
            "test",
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"wxyz");
        let requests = server.join().unwrap();
        assert!(requests[1].contains("if-match: \"v1\""));
        assert!(!requests[2].contains("if-match:"));
        assert!(!part_path(&path, "part0of1").exists());
        assert!(!part_path(&path, "parts-manifest").exists());
        fs::remove_file(&path).await.unwrap();
    }

    #[tokio::test]
    async fn fresh_single_connection_uses_one_request() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
        ]);
        let path = test_path("single.mp4");
        let options = DownloadOptions {
            connections: 1,
            ..Default::default()
        };
        download_file(
            &Client::new().unwrap(),
            &Format::mp4("test", &url),
            &path,
            "test",
            &options,
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"wxyz");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].contains("range:"));
        fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn known_small_file_avoids_probe_with_default_connections() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
        ]);
        let path = test_path("small-direct.mp4");
        let format = Format {
            size: Some(4),
            ..Format::mp4("test", url)
        };
        download_file(
            &Client::new().unwrap(),
            &format,
            &path,
            "test",
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"wxyz");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(!requests[0].contains("range:"));
        fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn probe_retries_transient_status() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 503 Service Unavailable\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/4\r\nETag: \"v1\"\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nETag: \"v1\"\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
        ]);
        let path = test_path("probe-retry.mp4");
        download_file(
            &Client::new().unwrap(),
            &Format::mp4("test", &url),
            &path,
            "test",
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"wxyz");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        assert!(requests[0].contains("range: bytes=0-0"));
        assert!(requests[1].contains("range: bytes=0-0"));
        assert!(requests[2].contains("if-match: \"v1\""));
        fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn whole_download_retries_transient_status() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
        ]);
        let path = test_path("retry.mp4");
        let options = DownloadOptions {
            connections: 1,
            ..Default::default()
        };
        download_file(
            &Client::new().unwrap(),
            &Format::mp4("test", &url),
            &path,
            "test",
            &options,
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"wxyz");
        assert_eq!(server.join().unwrap().len(), 2);
        fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn matching_manifest_resumes_partial_file() {
        use sha2::{Digest, Sha256};
        let (url, server) = local_server(vec![
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-3/4\r\nETag: \"v1\"\r\nContent-Length: 2\r\nConnection: close\r\n\r\ncd",
        ]);
        let path = test_path("resume.mp4");
        let mut hash = Sha256::new();
        hash.update(url.as_bytes());
        hash.update([0]);
        hash.update(b"\"v1\"");
        hash.update(4u64.to_be_bytes());
        hash.update(1u64.to_be_bytes());
        fs::write(part_path(&path, "parts-manifest"), hash.finalize().to_vec())
            .await
            .unwrap();
        fs::write(part_path(&path, "part0of1"), b"ab")
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(IF_MATCH, HeaderValue::from_static("\"v1\""));
        download_pieces(
            &Client::new().unwrap(),
            &url,
            &headers,
            &path,
            4,
            "test",
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"abcd");
        assert!(server.join().unwrap()[0].contains("range: bytes=2-3"));
        fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn changed_validator_discards_old_parts() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nETag: \"v2\"\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
        ]);
        let path = test_path("changed.mp4");
        fs::write(part_path(&path, "parts-manifest"), [0u8; 32])
            .await
            .unwrap();
        fs::write(part_path(&path, "part0of1"), b"ab")
            .await
            .unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(IF_MATCH, HeaderValue::from_static("\"v2\""));
        download_pieces(
            &Client::new().unwrap(),
            &url,
            &headers,
            &path,
            4,
            "test",
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"wxyz");
        assert!(server.join().unwrap()[0].contains("range: bytes=0-3"));
        fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn failed_ffmpeg_leaves_no_completed_file() {
        let input = test_path("invalid-input");
        let output = test_path("ffmpeg.mp4");
        fs::write(&input, b"not media").await.unwrap();
        let result = run_ffmpeg(&[&input], &[], &output, "test").await;
        assert!(result.is_err() || matches!(result, Ok(false)));
        assert!(!output.exists());
        assert!(!output.with_extension("rjs-ffmpeg.mp4").exists());
        fs::remove_file(input).await.unwrap();
    }

    #[test]
    fn rejects_error_responses_even_with_success_status() {
        for mime in [
            "text/html; charset=utf-8",
            "application/json",
            "application/xml",
            "text/xml",
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                reqwest::header::CONTENT_TYPE,
                HeaderValue::from_str(mime).unwrap(),
            );
            assert!(reject_text_response(&headers).is_err());
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            HeaderValue::from_static("video/mp4"),
        );
        assert!(reject_text_response(&headers).is_ok());
        assert!(reject_text_response(&HeaderMap::new()).is_ok());
    }

    #[test]
    fn detects_html_or_json_mislabeled_as_binary() {
        for body in [
            "  <!DOCTYPE html><html>blocked</html>",
            "\u{feff}<html>error</html>",
            "<?xml version=1.0?><Error>denied</Error>",
            "{\"error\":\"denied\"}",
        ] {
            assert!(looks_like_error_page(body.as_bytes()));
        }
        assert!(!looks_like_error_page(b"\x00\x00\x00\x18ftypisom"));
        assert!(!looks_like_error_page(b"\xff\xd8\xff\xe0JPEG"));
    }

    #[test]
    fn reads_total_size() {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-0/81974"));
        assert_eq!(total_from_content_range(&headers), Some(81974));
        headers.insert(CONTENT_RANGE, HeaderValue::from_static("bytes 0-0/*"));
        assert_eq!(total_from_content_range(&headers), None);
    }

    #[test]
    fn part_paths_keep_extension() {
        let path = part_path(Path::new("/tmp/a_1.mp4"), "part0of4");
        assert_eq!(path, Path::new("/tmp/a_1.mp4.part0of4"));
    }

    #[test]
    fn chooses_compatible_merged_extension() {
        let mut webm_v = Format::mp4("248", "v");
        webm_v.ext = "webm".into();
        let mut webm_a = Format::mp4("251", "a");
        webm_a.ext = "webm".into();
        assert_eq!(merged_ext(&webm_v, &webm_a), "webm");

        let mp4_v = Format::mp4("137", "v");
        assert_eq!(merged_ext(&mp4_v, &webm_a), "mp4");

        let mut vorbis_a = Format::mp4("171", "a");
        vorbis_a.ext = "webm".into();
        vorbis_a.codec = Some("vorbis".into());
        assert_eq!(merged_ext(&mp4_v, &vorbis_a), "mkv");
    }

    #[tokio::test]
    async fn server_ignoring_range_is_fetched_in_one_request() {
        let (url, server) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello world",
        )
        .await;
        let format = Format::mp4("test", url);
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rjs-single-get-{unique}.mp4"));
        download_file(
            &Client::new().unwrap(),
            &format,
            &path,
            "video",
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"hello world");
        fs::remove_file(path).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn non_hls_audio_does_not_skip_for_existing_ts_video() {
        let (url, server) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\naudio")
                .await;
        let mut audio = Format::mp4("140", url);
        audio.ext = "m4a".into();
        audio.has_video = false;
        let media = Media {
            platform: crate::Platform::YouTube,
            kind: crate::MediaKind::Video,
            id: "skip-ts-test".into(),
            title: None,
            author: None,
            thumbnail: None,
            duration: None,
            index: None,
            formats: vec![audio],
            subtitles: Vec::new(),
        };
        let dir = std::env::temp_dir().join(format!(
            "rjs-skip-ts-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).await.unwrap();
        fs::write(dir.join("youtube_skip-ts-test.ts"), b"video")
            .await
            .unwrap();
        let saved = download_media(
            &Client::new().unwrap(),
            &media,
            &dir,
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert!(!saved.skipped);
        assert_eq!(fs::read(&saved.path).await.unwrap(), b"audio");
        fs::remove_dir_all(dir).await.unwrap();
        server.await.unwrap();
    }

    #[test]
    fn parses_clip_ranges() {
        assert_eq!(
            ClipRange::parse("0:30-1:15").unwrap(),
            ClipRange {
                start: Some(30.0),
                end: Some(75.0),
            }
        );
        assert_eq!(
            ClipRange::parse("1:02:03.5-1:05:00").unwrap(),
            ClipRange {
                start: Some(3723.5),
                end: Some(3900.0),
            }
        );
        assert_eq!(
            ClipRange::parse("-45").unwrap(),
            ClipRange {
                start: None,
                end: Some(45.0),
            }
        );
        assert_eq!(
            ClipRange::parse("10-").unwrap(),
            ClipRange {
                start: Some(10.0),
                end: None,
            }
        );
        for bad in ["", "-", "30", "1:00-0:30", "1:00-1:00", "0:75-2:00", "a-b"] {
            assert!(ClipRange::parse(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn last_modified_enables_validated_range_download() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/4\r\nLast-Modified: Mon, 07 Dec 2026 09:56:43 GMT\r\nContent-Length: 1\r\nConnection: close\r\n\r\na",
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nLast-Modified: Mon, 07 Dec 2026 09:56:43 GMT\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
        ]);
        let path = test_path("last-mod.mp4");
        download_file(
            &Client::new().unwrap(),
            &Format::mp4("test", &url),
            &path,
            "test",
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&path).await.unwrap(), b"wxyz");
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].contains("if-unmodified-since: mon, 07 dec 2026 09:56:43 gmt"));
        fs::remove_file(path).await.unwrap();
    }

    #[tokio::test]
    async fn rejects_mismatched_last_modified_on_range() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-3/4\r\nLast-Modified: Tue, 08 Dec 2026 09:56:43 GMT\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz",
        ]);
        let path = test_path("bad-lm");
        let mut headers = HeaderMap::new();
        headers.insert(
            IF_UNMODIFIED_SINCE,
            HeaderValue::from_static("Mon, 07 Dec 2026 09:56:43 GMT"),
        );
        assert!(
            stream_range(
                &Client::new().unwrap(),
                &url,
                &headers,
                &path,
                0,
                3,
                4,
                &NoProgress
            )
            .await
            .is_err()
        );
        assert!(!path.exists());
        server.join().unwrap();
    }

    #[test]
    fn mp4_selection_prefers_mp4_and_m4a() {
        let mut webm_v = Format::mp4("315", "v1");
        webm_v.ext = "webm".into();
        webm_v.width = Some(3840);
        webm_v.height = Some(2160);
        webm_v.has_audio = false;

        let mut mp4_v = Format::mp4("137", "v2");
        mp4_v.ext = "mp4".into();
        mp4_v.width = Some(1920);
        mp4_v.height = Some(1080);
        mp4_v.has_audio = false;
        mp4_v.codec = Some("avc1.640028".into());

        let mut webm_a = Format::mp4("251", "a1");
        webm_a.ext = "webm".into();
        webm_a.has_video = false;
        webm_a.bitrate = Some(160000);

        let mut m4a_a = Format::mp4("140", "a2");
        m4a_a.ext = "m4a".into();
        m4a_a.has_video = false;
        m4a_a.bitrate = Some(128000);

        let media = Media {
            platform: crate::Platform::YouTube,
            kind: MediaKind::Video,
            id: "1".into(),
            title: None,
            author: None,
            thumbnail: None,
            duration: None,
            index: None,
            formats: vec![webm_v, mp4_v, webm_a, m4a_a],
            subtitles: Vec::new(),
        };
        assert!(
            matches!(select_mp4_friendly(&media).unwrap(), Selection::Merge { video, audio } if video.id == "137" && audio.id == "140")
        );
    }

    #[tokio::test]
    async fn youtube_403_retries_same_resolution_sibling_without_downgrading() {
        let (url, server) = local_server(vec![
            "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nvideo",
        ]);
        let mut primary = Format::mp4("137", format!("{url}?a=1"));
        primary.width = Some(1920);
        primary.height = Some(1080);
        primary.bitrate = Some(4_000_000);
        let mut sibling = Format::mp4("299", format!("{url}?a=2"));
        sibling.width = Some(1920);
        sibling.height = Some(1080);
        sibling.bitrate = Some(3_500_000);
        let media = Media {
            platform: crate::Platform::YouTube,
            kind: MediaKind::Video,
            id: "yt-403-sibling".into(),
            title: None,
            author: None,
            thumbnail: None,
            duration: None,
            index: None,
            formats: vec![primary, sibling],
            subtitles: Vec::new(),
        };
        let dir = std::env::temp_dir().join(format!(
            "rjs-yt-sibling-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&dir).await.unwrap();
        let saved = download_media(
            &Client::new().unwrap(),
            &media,
            &dir,
            &DownloadOptions::default(),
            &NoProgress,
        )
        .await
        .unwrap();
        assert_eq!(fs::read(&saved.path).await.unwrap(), b"video");
        fs::remove_dir_all(dir).await.unwrap();
        assert_eq!(server.join().unwrap().len(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn multi_piece_pwrite_downloads_and_assembles_without_copy() {
        use std::io::Write;
        // Build a deterministic 2.5 MiB binary payload (> 2 * MIN_PIECE so count = 2).
        let payload: Vec<u8> = (0..(2 * 1024 * 1024 + 512 * 1024))
            .map(|i| ((i * 31 + 17) % 251) as u8)
            .collect();
        let total = payload.len();
        let payload_arc = Arc::new(payload);
        let payload_srv = Arc::clone(&payload_arc);

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/big.mp4", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            // Serve 3 requests: 1 probe (0-0) + 2 parallel pieces.
            for _ in 0..3 {
                let mut socket = crate::test_http::accept(&listener).unwrap();
                let req = String::from_utf8_lossy(&crate::test_http::request(&mut socket).unwrap())
                    .to_ascii_lowercase();
                let range_line = req
                    .lines()
                    .find(|l| l.starts_with("range: bytes="))
                    .expect("range header");
                let (s, e) = range_line
                    .trim_start_matches("range: bytes=")
                    .trim()
                    .split_once('-')
                    .unwrap();
                let start: usize = s.parse().unwrap();
                let end: usize = e.parse().unwrap();
                let slice = &payload_srv[start..=end];
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nETag: \"big-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                socket.write_all(header.as_bytes()).unwrap();
                socket.write_all(slice).unwrap();
            }
        });

        let path = test_path("pwrite-big.mp4");
        let options = DownloadOptions {
            connections: 2,
            ..Default::default()
        };
        download_file(
            &Client::new().unwrap(),
            &Format::mp4("big", &url),
            &path,
            "video",
            &options,
            &NoProgress,
        )
        .await
        .unwrap();

        assert_eq!(fs::read(&path).await.unwrap(), *payload_arc);
        assert!(!part_path(&path, "part").exists());
        assert!(!part_path(&path, "pwrite-state").exists());
        fs::remove_file(&path).await.unwrap();
        server.join().unwrap();
    }
}
