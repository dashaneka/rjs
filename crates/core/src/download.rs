use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::future::try_join_all;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE};
use tokio::fs::{self, File, OpenOptions};
use tokio::io::{AsyncWriteExt, BufWriter};

use crate::{Client, Error, Format, Media, Protocol, Result, Selection, Subtitle};

pub(crate) mod hls;

/// Pieces smaller than this aren't worth a separate connection.
const MIN_PIECE: u64 = 1 << 20;
const RETRIES: u32 = 5;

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
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            connections: 8,
            format: None,
            skip_existing: true,
            use_title: false,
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
    /// A new file starts; `already` bytes were kept from an earlier, interrupted run.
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

/// Downloads the chosen (or best) format of `media` into `dir`.
pub async fn download_media(
    client: &Client,
    media: &Media,
    dir: &Path,
    options: &DownloadOptions,
    progress: &dyn Progress,
) -> Result<Saved> {
    let selection = media.select(options.format.as_deref())?;
    progress.selected(match selection {
        Selection::Single(format) | Selection::Merge { video: format, .. } => format,
    });
    let dest = dir.join(media.file_name_with_title(
        match selection {
            Selection::Single(format) => &format.ext,
            Selection::Merge { video, audio } => merged_ext(video, audio),
        },
        options.use_title,
    ));
    if options.skip_existing {
        // HLS downloads end up as `.ts` files when ffmpeg isn't installed.
        let mut candidates = vec![dest.clone()];
        if matches!(selection, Selection::Single(f) if f.protocol == Protocol::Hls) {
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

    let path = match selection {
        Selection::Single(format) => {
            let label = if format.has_audio && !format.has_video {
                "audio"
            } else {
                media.kind.name()
            };
            download_file(client, format, &dest, label, options, progress).await?
        }
        Selection::Merge { video, audio } => {
            ensure_ffmpeg().await?;
            let video_path = dest.with_extension(format!("video.{}", video.ext));
            let audio_path = dest.with_extension(format!("audio.{}", audio.ext));
            let video_path =
                download_file(client, video, &video_path, "video", options, progress).await?;
            let audio_path =
                match download_file(client, audio, &audio_path, "audio", options, progress).await {
                    Ok(path) => path,
                    Err(e) => {
                        let _ = fs::remove_file(&video_path).await;
                        return Err(e);
                    }
                };
            progress.phase("stitching video & soundtrack…");
            let merged = merge(&video_path, &audio_path, &dest).await;
            let _ = fs::remove_file(&video_path).await;
            let _ = fs::remove_file(&audio_path).await;
            if let Err(e) = merged {
                let _ = fs::remove_file(&dest).await;
                return Err(e);
            }
            dest
        }
    };
    Ok(Saved {
        path,
        skipped: false,
    })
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
        return hls::download(client, format, dest, label, options, progress).await;
    }
    let headers = request_headers(format);

    let probe = send_with_retry(|| {
        client
            .http_for(&format.url)
            .get(&format.url)
            .headers(headers.clone())
            .header(RANGE, "bytes=0-0")
            .send()
    })
    .await?;
    if probe.status() == StatusCode::PARTIAL_CONTENT {
        let total = total_from_content_range(probe.headers());
        drop(probe);
        match total {
            Some(total) => {
                download_pieces(
                    client, format, &headers, dest, total, label, options, progress,
                )
                .await?;
            }
            None => download_whole(client, format, &headers, dest, label, progress).await?,
        }
    } else {
        // The server ignored Range and already returned the whole response; stream it directly.
        save_response(probe, format, dest, label, progress).await?;
    }
    Ok(dest.to_path_buf())
}

/// Splits the file into ranges, downloads them in parallel into `.part` files,
/// then joins them. Existing `.part` files from an interrupted run are resumed.
#[allow(clippy::too_many_arguments)]
async fn download_pieces(
    client: &Client,
    format: &Format,
    headers: &HeaderMap,
    dest: &Path,
    total: u64,
    label: &str,
    options: &DownloadOptions,
    progress: &dyn Progress,
) -> Result<()> {
    let prefix = resume_prefix(format, total);
    let count = (total / MIN_PIECE).clamp(1, options.connections.max(1) as u64);
    let piece = total.div_ceil(count);
    let pieces: Vec<(PathBuf, u64, u64)> = (0..count)
        .map(|i| {
            let start = i * piece;
            let end = (start + piece).min(total) - 1;
            (
                part_path(dest, &format!("{prefix}-part{i}of{count}")),
                start,
                end,
            )
        })
        .collect();

    let mut already = 0;
    for (path, start, end) in &pieces {
        already += file_len(path).await.min(end - start + 1);
    }
    progress.start(label, Some(total), already);

    try_join_all(pieces.iter().map(|(path, start, end)| {
        fetch_range(client, &format.url, headers, path, *start, *end, progress)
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
    Ok(())
}

/// Signed URLs can expire without changing the underlying format.
fn resume_prefix(format: &Format, total: u64) -> String {
    let mut identity = std::collections::hash_map::DefaultHasher::new();
    (
        &format.id,
        &format.ext,
        format.width,
        format.height,
        &format.codec,
        total,
    )
        .hash(&mut identity);
    format!("stream-{:016x}", identity.finish())
}

/// Downloads bytes `start..=end` into `path`, resuming after network errors.
async fn fetch_range(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    path: &Path,
    start: u64,
    end: u64,
    progress: &dyn Progress,
) -> Result<()> {
    let want = end - start + 1;
    let mut failures = 0;
    loop {
        let have = file_len(path).await;
        if have > want {
            OpenOptions::new()
                .write(true)
                .open(path)
                .await?
                .set_len(want)
                .await?;
        }
        if have >= want {
            return Ok(());
        }

        let result = stream_range(client, url, headers, path, start + have, end, progress).await;
        // A refused or missing signed stream won't improve by repeating the
        // identical request. Keep retries for timeouts, rate limits and 5xx.
        if result.as_ref().is_err_and(permanent_http_error) {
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

async fn stream_range(
    client: &Client,
    url: &str,
    headers: &HeaderMap,
    path: &Path,
    start: u64,
    end: u64,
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
    if resp.status() != StatusCode::PARTIAL_CONTENT {
        return Err(Error::Io(std::io::Error::other(
            "server ignored the requested byte range",
        )));
    }

    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .await?;
    let mut out = BufWriter::with_capacity(256 * 1024, file);
    let result = async {
        while let Some(chunk) = resp.chunk().await? {
            out.write_all(&chunk).await?;
            progress.advance(chunk.len() as u64);
        }
        Ok(())
    }
    .await;
    // Keep whatever arrived before an error so the next attempt resumes from there.
    out.flush().await?;
    result
}

/// For servers that don't support byte ranges: one connection, no resume.
async fn download_whole(
    client: &Client,
    format: &Format,
    headers: &HeaderMap,
    dest: &Path,
    label: &str,
    progress: &dyn Progress,
) -> Result<()> {
    let resp = send_with_retry(|| {
        client
            .http_for(&format.url)
            .get(&format.url)
            .headers(headers.clone())
            .send()
    })
    .await?;
    save_response(resp, format, dest, label, progress).await
}

async fn save_response(
    mut resp: reqwest::Response,
    format: &Format,
    dest: &Path,
    label: &str,
    progress: &dyn Progress,
) -> Result<()> {
    // Some CDNs omit Content-Length even though the extractor knows the size.
    progress.start(label, resp.content_length().or(format.size), 0);

    let part = part_path(dest, "part");
    let mut out = BufWriter::with_capacity(256 * 1024, File::create(&part).await?);
    while let Some(chunk) = resp.chunk().await? {
        out.write_all(&chunk).await?;
        progress.advance(chunk.len() as u64);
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

/// Copies the streams of `inputs` into `dest` without re-encoding. Returns
/// `false` when ffmpeg isn't installed.
async fn run_ffmpeg(inputs: &[&Path], extra: &[&str], dest: &Path, what: &str) -> Result<bool> {
    let mut command = tokio::process::Command::new("ffmpeg");
    command.args(["-y", "-loglevel", "error"]);
    for input in inputs {
        command.arg("-i").arg(input);
    }
    let status = command
        .args(["-c", "copy"])
        .args(extra)
        .arg(dest)
        .status()
        .await;
    match status {
        Ok(status) if status.success() => Ok(true),
        Ok(status) => Err(Error::Ffmpeg(format!("{what} failed ({status})"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::Io(e)),
    }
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
    headers
}

/// Reads the total size from `Content-Range: bytes 0-0/12345`.
fn total_from_content_range(headers: &HeaderMap) -> Option<u64> {
    let value = headers.get(CONTENT_RANGE)?.to_str().ok()?;
    value.rsplit_once('/')?.1.parse().ok().filter(|&n| n > 0)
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
            format!("http://{}/video", listener.local_addr().unwrap()),
        );
        let old = Format::mp4("old", chosen.url.clone());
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
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/11\r\nConnection: close\r\n\r\nh"
                } else {
                    assert!(
                        String::from_utf8(request)
                            .unwrap()
                            .to_ascii_lowercase()
                            .contains("range: bytes=3-10")
                    );
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: 8\r\nContent-Range: bytes 3-10/11\r\nConnection: close\r\n\r\nlo world"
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
        let old_part = part_path(&dest, &format!("{}-part0of1", resume_prefix(&old, 11)));
        let chosen_part = part_path(&dest, &format!("{}-part0of1", resume_prefix(&chosen, 11)));
        fs::write(&old_part, b"wrong bytes").await.unwrap();
        fs::write(&chosen_part, b"hel").await.unwrap();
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
        assert_eq!(fs::read(old_part).await.unwrap(), b"wrong bytes");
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
        download_whole(
            &Client::new().unwrap(),
            &format,
            &HeaderMap::new(),
            &path,
            "video",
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
}
