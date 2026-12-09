//! HLS: a video served as a playlist (`.m3u8`) of short pieces, downloaded in
//! parallel and joined in order.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use aes::cipher::block_padding::Pkcs7;
use aes::cipher::{BlockModeDecrypt, KeyIvInit};
use futures_util::future::try_join_all;
use futures_util::{StreamExt, TryStreamExt, stream};
use reqwest::Url;
use reqwest::header::{HeaderMap, RANGE};
use tokio::fs::{self, File};
use tokio::io::{AsyncWriteExt, BufWriter};

use super::{ClipRange, DownloadOptions, Progress, RETRIES, header_map, part_path, run_ffmpeg};
use crate::{Client, Error, Format, Result};

type Decryptor = cbc::Decryptor<aes::Aes128>;

/// The qualities offered by the playlist at `url`. Each format keeps `headers`
/// for downloading later.
pub(crate) async fn formats(
    client: &Client,
    url: &str,
    headers: &[(String, String)],
) -> Result<Vec<Format>> {
    let (base, text) = fetch_playlist(client, url, &header_map(headers)).await?;
    let mut formats = variants(&text, &base);
    if formats.is_empty() {
        // Not a list of qualities but the pieces of a single one.
        formats.push(Format::hls("hls", base.as_str()));
    }
    for f in &mut formats {
        f.headers = headers.to_vec();
    }
    Ok(formats)
}

/// Downloads `format` to `dest` and returns `(path, clip_offset_secs)`.
/// When `options.clip` is set and the playlist includes `#EXTINF` durations, only
/// the segments overlapping the requested range are fetched, and `clip_offset_secs`
/// reports the start timestamp of the first downloaded segment so the caller can
/// adjust its local ffmpeg trim.
pub(super) async fn download(
    client: &Client,
    format: &Format,
    dest: &Path,
    label: &str,
    options: &DownloadOptions,
    progress: &dyn Progress,
) -> Result<(PathBuf, f64)> {
    let headers = super::request_headers(format);
    progress.phase("reading playlist…");
    let (mut base, mut text) = fetch_playlist(client, &format.url, &headers).await?;
    if let Some(best) = variants(&text, &base)
        .into_iter()
        .filter(|f| f.has_video)
        .max_by_key(|f| {
            let pixels = u64::from(f.width.unwrap_or(0)) * u64::from(f.height.unwrap_or(0));
            (pixels, f.bitrate.unwrap_or(0))
        })
    {
        (base, text) = fetch_playlist(client, &best.url, &headers).await?;
    }
    let mut playlist = parse_media(&text, &base)?;
    if playlist.segments.is_empty() {
        return Err(Error::Stream("the video's playlist is empty".into()));
    }

    let clip_offset = match options.clip {
        Some(clip) => slice_for_clip(&mut playlist, clip),
        None => 0.0,
    };

    let unique_key_urls: Vec<Url> = {
        let mut seen = HashSet::new();
        playlist
            .segments
            .iter()
            .filter_map(|s| s.key.as_ref().map(|k| k.url.clone()))
            .filter(|u| seen.insert(u.clone()))
            .collect()
    };
    let headers_ref = &headers;
    let fetched_keys = try_join_all(unique_key_urls.iter().map(|url| async move {
        let bytes = fetch_bytes(client, url, None, headers_ref).await?;
        let key_bytes: [u8; 16] = bytes
            .try_into()
            .map_err(|_| Error::Stream("the video's decryption key is invalid".into()))?;
        Ok::<_, Error>((url.clone(), key_bytes))
    }))
    .await?;
    let keys: HashMap<Url, [u8; 16]> = fetched_keys.into_iter().collect();

    progress.start_segments(label, playlist.segments.len() as u64);
    let part = part_path(dest, "part");
    let mut out = BufWriter::with_capacity(256 * 1024, File::create(&part).await?);
    let mut pieces = stream::iter(
        playlist
            .segments
            .iter()
            .map(|segment| fetch_segment(client, segment, &keys, &headers)),
    )
    .buffered(options.connections.clamp(1, 32));
    while let Some(data) = pieces.try_next().await? {
        out.write_all(&data).await?;
        progress.advance_segment(data.len() as u64);
    }
    out.flush().await?;
    drop(out);

    // Pieces with an init section are already MP4 fragments.
    if playlist.has_init {
        fs::rename(&part, dest).await?;
        return Ok((dest.to_path_buf(), clip_offset));
    }
    progress.phase("packaging into MP4…");
    let remuxed = if format.has_audio {
        match run_ffmpeg(
            &[&part],
            &["-bsf:a", "aac_adtstoasc"],
            dest,
            "converting the video to MP4",
        )
        .await
        {
            Ok(ran) => ran,
            // Non-AAC audio (e.g. MP3/AC-3) fails aac_adtstoasc; retry with a plain stream copy.
            Err(Error::Ffmpeg(_)) => {
                run_ffmpeg(&[&part], &[], dest, "converting the video to MP4").await?
            }
            Err(e) => return Err(e),
        }
    } else {
        run_ffmpeg(&[&part], &[], dest, "converting the video to MP4").await?
    };
    if remuxed {
        fs::remove_file(&part).await?;
        return Ok((dest.to_path_buf(), clip_offset));
    }
    let ts = dest.with_extension("ts");
    fs::rename(&part, &ts).await?;
    Ok((ts, clip_offset))
}

/// Retains only the segments overlapping `clip` (plus init maps and a 1-second
/// keyframe margin) when every media segment has an `#EXTINF` duration.
/// Returns the start timestamp of the first kept media segment.
fn slice_for_clip(playlist: &mut Playlist, clip: ClipRange) -> f64 {
    let media_count = playlist.segments.iter().filter(|s| !s.is_init).count();
    if media_count == 0
        || !playlist
            .segments
            .iter()
            .filter(|s| !s.is_init)
            .all(|s| s.duration.is_some_and(|d| d > 0.0))
    {
        return 0.0;
    }

    let wanted_start = clip.start.map(|s| (s - 1.0).max(0.0));
    let wanted_end = clip.end.map(|e| e + 1.0);
    let mut kept = Vec::new();
    let mut active_init: Option<Segment> = None;
    let mut pushed_init = false;
    let mut t = 0.0f64;
    let mut first_kept_time: Option<f64> = None;

    for seg in &playlist.segments {
        if seg.is_init {
            active_init = Some(seg.clone());
            pushed_init = false;
            continue;
        }
        let dur = seg.duration.unwrap_or(0.0);
        let seg_start = t;
        let seg_end = t + dur;
        t = seg_end;

        let after_start = wanted_start.is_none_or(|s| seg_end > s);
        let before_end = wanted_end.is_none_or(|e| seg_start < e);
        if after_start && before_end {
            if !pushed_init && let Some(init) = &active_init {
                kept.push(init.clone());
                pushed_init = true;
            }
            if first_kept_time.is_none() {
                first_kept_time = Some(seg_start);
            }
            kept.push(seg.clone());
        }
    }

    if kept.iter().any(|s| !s.is_init) {
        playlist.segments = kept;
        first_kept_time.unwrap_or(0.0)
    } else {
        0.0
    }
}

async fn fetch_playlist(client: &Client, url: &str, headers: &HeaderMap) -> Result<(Url, String)> {
    let mut failures: u32 = 0;
    loop {
        let result: Result<(Url, String)> = async {
            let resp = client
                .http_for(url)
                .get(url)
                .headers(headers.clone())
                .send()
                .await?
                .error_for_status()?;
            let base = resp.url().clone();
            let text = resp.text().await?;
            if !text.trim_start().starts_with("#EXTM3U") {
                return Err(Error::Stream(
                    "the video's playlist couldn't be read".into(),
                ));
            }
            Ok((base, text))
        }
        .await;
        match result {
            Ok(ok) => return Ok(ok),
            Err(e) if !e.is_retryable() || failures >= 2 => return Err(e),
            Err(_) => {
                failures += 1;
                tokio::time::sleep(Duration::from_millis(250 * u64::from(failures))).await;
            }
        }
    }
}

async fn fetch_segment(
    client: &Client,
    segment: &Segment,
    keys: &HashMap<Url, [u8; 16]>,
    headers: &HeaderMap,
) -> Result<Vec<u8>> {
    let mut data = fetch_bytes(client, &segment.url, segment.range, headers).await?;
    if let Some(key) = &segment.key {
        // Without an explicit IV, the piece's sequence number is used.
        let iv = key
            .iv
            .unwrap_or_else(|| u128::from(segment.sequence).to_be_bytes());
        let len = Decryptor::new(&keys[&key.url].into(), &iv.into())
            .decrypt_padded::<Pkcs7>(&mut data)
            .map_err(|_| Error::Stream("a piece of the video couldn't be decrypted".into()))?
            .len();
        data.truncate(len);
    }
    Ok(data)
}

/// Fetches `url` (or bytes `start..=end` of it), retrying after network errors.
async fn fetch_bytes(
    client: &Client,
    url: &Url,
    range: Option<(u64, u64)>,
    headers: &HeaderMap,
) -> Result<Vec<u8>> {
    let mut failures = 0;
    loop {
        let mut request = client
            .http_for(url.as_str())
            .get(url.clone())
            .headers(headers.clone());
        if let Some((start, end)) = range {
            request = request.header(RANGE, format!("bytes={start}-{end}"));
        }
        let result: Result<Vec<u8>> = async {
            let resp = request.send().await?.error_for_status()?;
            if let Some((start, end)) = range
                && (resp.status() != reqwest::StatusCode::PARTIAL_CONTENT
                    || !super::content_range(resp.headers()).is_some_and(
                        |(actual_start, actual_end, _)| actual_start == start && actual_end == end,
                    ))
            {
                return Err(Error::Stream(
                    "the server returned an incorrect video byte range".into(),
                ));
            }
            if range.is_none() && resp.status() != reqwest::StatusCode::OK {
                return Err(Error::Stream(
                    "the server did not return a complete video piece".into(),
                ));
            }
            super::reject_encoded_response(resp.headers())?;
            let data = resp.bytes().await?.to_vec();
            if let Some((start, end)) = range
                && data.len() as u64 != end - start + 1
            {
                return Err(Error::Stream("a video byte range was truncated".into()));
            }
            if data.is_empty() {
                return Err(Error::Stream("a piece of the video was empty".into()));
            }
            Ok(data)
        }
        .await;
        match result {
            Ok(data) => return Ok(data),
            Err(e) if super::permanent_http_error(&e) || failures >= RETRIES => return Err(e),
            Err(_) => {
                failures += 1;
                tokio::time::sleep(Duration::from_millis(500 * u64::from(failures))).await;
            }
        }
    }
}

/// The qualities listed by a master playlist; empty for any other playlist.
fn variants(text: &str, base: &Url) -> Vec<Format> {
    let mut formats = Vec::new();
    let mut ids = HashSet::new();
    // An AUDIO group with a URI is a separate stream, even when the variant's
    // CODECS attribute lists both video and audio codecs.
    let audio_groups: HashSet<String> = text
        .lines()
        .filter_map(|line| {
            let attrs = attributes(line.trim().strip_prefix("#EXT-X-MEDIA:")?);
            (attrs.get("TYPE").map(String::as_str) == Some("AUDIO") && attrs.contains_key("URI"))
                .then(|| attrs.get("GROUP-ID").cloned())
                .flatten()
        })
        .collect();
    let mut lines = text.lines().map(str::trim);
    while let Some(line) = lines.next() {
        let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") else {
            continue;
        };
        let attrs = attributes(attrs);
        let Some(uri) = lines
            .by_ref()
            .find(|l| !l.is_empty() && !l.starts_with('#'))
        else {
            break;
        };
        let Ok(url) = base.join(uri) else {
            continue;
        };
        let size = attrs.get("RESOLUTION").and_then(|r| r.split_once('x'));
        let width = size.and_then(|(w, _)| w.parse().ok());
        let height = size.and_then(|(_, h)| h.parse().ok());
        let bitrate: Option<u64> = attrs.get("BANDWIDTH").and_then(|b| b.parse().ok());
        let kbps = bitrate.unwrap_or(0) / 1000;
        let mut id = match width.zip(height) {
            Some((w, h)) => format!("hls-{}p", u32::min(w, h)),
            None => format!("hls-{kbps}k"),
        };
        if !ids.insert(id.clone()) {
            id = format!("{id}-{kbps}k");
            ids.insert(id.clone());
        }
        formats.push(Format {
            width,
            height,
            bitrate,
            codec: attrs.get("CODECS").cloned(),
            has_audio: !attrs
                .get("AUDIO")
                .is_some_and(|group| audio_groups.contains(group)),
            ..Format::hls(id, url.as_str())
        });
    }
    for line in text.lines() {
        let Some(raw) = line.trim().strip_prefix("#EXT-X-MEDIA:") else {
            continue;
        };
        let attrs = attributes(raw);
        if attrs.get("TYPE").map(String::as_str) != Some("AUDIO") {
            continue;
        }
        let Some(url) = attrs.get("URI").and_then(|uri| base.join(uri).ok()) else {
            continue;
        };
        let group = attrs.get("GROUP-ID").map(String::as_str).unwrap_or("audio");
        let base_id = match attrs.get("LANGUAGE").filter(|l| !l.is_empty()) {
            Some(lang) => format!("hls-audio-{group}-{lang}"),
            None => format!("hls-audio-{group}"),
        };
        let mut id = base_id.clone();
        if !ids.insert(id.clone()) {
            let mut n = 2;
            while !ids.insert(format!("{base_id}-{n}")) {
                n += 1;
            }
            id = format!("{base_id}-{n}");
        }
        formats.push(Format {
            has_video: false,
            has_audio: true,
            ext: "m4a".into(),
            audio_language: attrs.get("LANGUAGE").cloned(),
            audio_default: attrs.get("DEFAULT").is_some_and(|v| v == "YES")
                || attrs
                    .get("NAME")
                    .is_some_and(|v| v.ends_with(" - original")),
            ..Format::hls(id, url.as_str())
        });
    }
    formats
}

struct Playlist {
    /// The MP4 header that fragmented-MP4 pieces need in front of them.
    has_init: bool,
    segments: Vec<Segment>,
}

#[derive(Clone)]
struct Segment {
    url: Url,
    /// Bytes `start..=end` of `url`, when pieces are parts of one file.
    range: Option<(u64, u64)>,
    key: Option<Key>,
    sequence: u64,
    duration: Option<f64>,
    is_init: bool,
}

#[derive(Clone)]
struct Key {
    url: Url,
    iv: Option<[u8; 16]>,
}

fn parse_media(text: &str, base: &Url) -> Result<Playlist> {
    let bad = |what: &str| Error::Stream(format!("the video's playlist has {what}"));
    let mut playlist = Playlist {
        has_init: false,
        segments: Vec::new(),
    };
    let mut sequence = 0;
    let mut key = None;
    let mut pending_range = None;
    let mut pending_duration: Option<f64> = None;
    // Where the previous byte range ended, for ranges that continue from it.
    let mut last_end: Option<(Url, u64)> = None;

    for line in text.lines().map(str::trim) {
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            sequence = value
                .parse()
                .map_err(|_| bad("an invalid media sequence"))?;
        } else if let Some(value) = line.strip_prefix("#EXT-X-KEY:") {
            let attrs = attributes(value);
            key = match attrs.get("METHOD").map(String::as_str) {
                Some("NONE") => None,
                None => return Err(bad("a key without a method")),
                Some("AES-128") => {
                    if attrs.get("KEYFORMAT").is_some_and(|v| v != "identity") {
                        return Err(bad("an unsupported key format"));
                    }
                    let uri = attrs
                        .get("URI")
                        .ok_or_else(|| bad("a key without a link"))?;
                    Some(Key {
                        url: base.join(uri).map_err(|_| bad("a bad key link"))?,
                        iv: attrs
                            .get("IV")
                            .map(|iv| parse_iv(iv).ok_or_else(|| bad("an invalid key IV")))
                            .transpose()?,
                    })
                }
                Some(other) => {
                    return Err(Error::Stream(format!(
                        "the video is protected with {other}, which rjs can't decrypt"
                    )));
                }
            };
        } else if let Some(value) = line.strip_prefix("#EXT-X-MAP:") {
            let attrs = attributes(value);
            let uri = attrs
                .get("URI")
                .ok_or_else(|| bad("a header without a link"))?;
            let url = base.join(uri).map_err(|_| bad("a bad header link"))?;
            let range = attrs
                .get("BYTERANGE")
                .map(|r| parse_range(r).ok_or_else(|| bad("an invalid header range")))
                .transpose()?
                .map(|(len, offset)| {
                    let start = offset.unwrap_or(0);
                    start
                        .checked_add(len - 1)
                        .map(|end| (start, end))
                        .ok_or_else(|| bad("an overflowing header range"))
                })
                .transpose()?;
            if key.as_ref().is_some_and(|k: &Key| k.iv.is_none()) {
                return Err(bad("an encrypted header without an explicit IV"));
            }
            playlist.has_init = true;
            playlist.segments.push(Segment {
                url,
                range,
                key: key.clone(),
                sequence: 0,
                duration: None,
                is_init: true,
            });
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            let secs = value.split(',').next().unwrap_or("").trim();
            pending_duration = secs
                .parse::<f64>()
                .ok()
                .filter(|d| d.is_finite() && *d > 0.0);
        } else if let Some(value) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_range = Some(parse_range(value).ok_or_else(|| bad("an invalid byte range"))?);
        } else if !line.is_empty() && !line.starts_with('#') {
            let url = base.join(line).map_err(|_| bad("a bad link"))?;
            let range = pending_range
                .take()
                .map(|(len, offset)| {
                    let start = match offset {
                        Some(start) => start,
                        None => match &last_end {
                            Some((prev, end)) if *prev == url => end
                                .checked_add(1)
                                .ok_or_else(|| bad("an overflowing byte range"))?,
                            _ => return Err(bad("a byte range without a preceding range")),
                        },
                    };
                    let end = start
                        .checked_add(len - 1)
                        .ok_or_else(|| bad("an overflowing byte range"))?;
                    Ok((start, end))
                })
                .transpose()?;
            last_end = range.map(|(_, end)| (url.clone(), end));
            playlist.segments.push(Segment {
                url,
                range,
                key: key.clone(),
                sequence,
                duration: pending_duration.take(),
                is_init: false,
            });
            sequence = sequence
                .checked_add(1)
                .ok_or_else(|| bad("an overflowing media sequence"))?;
        }
    }
    if pending_range.is_some() {
        return Err(bad("a byte range without a segment"));
    }
    if text.lines().any(|l| l.starts_with("#EXT-X-STREAM-INF:")) {
        return Err(bad("an unresolved master playlist"));
    }
    Ok(playlist)
}

/// `length[@offset]`, with a non-zero length.
fn parse_range(value: &str) -> Option<(u64, Option<u64>)> {
    let (len, offset) = match value.split_once('@') {
        Some((len, offset)) => (len, Some(offset.trim().parse().ok()?)),
        None => (value, None),
    };
    let len: u64 = len.trim().parse().ok().filter(|&n| n > 0)?;
    Some((len, offset))
}

fn parse_iv(value: &str) -> Option<[u8; 16]> {
    let hex = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))?;
    u128::from_str_radix(hex, 16).ok().map(u128::to_be_bytes)
}

/// Splits `KEY=value,KEY="quoted, value"` lists.
fn attributes(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut rest = s;
    while let Some((key, after)) = rest.split_once('=') {
        let (value, next) = match after.strip_prefix('"') {
            Some(quoted) => {
                let end = quoted.find('"').unwrap_or(quoted.len());
                (&quoted[..end], quoted.get(end + 1..).unwrap_or_default())
            }
            None => {
                let end = after.find(',').unwrap_or(after.len());
                (&after[..end], &after[end..])
            }
        };
        out.insert(key.trim().to_owned(), value.to_owned());
        rest = next.trim_start_matches(',');
    }
    out
}

#[cfg(test)]
mod tests {
    use aes::cipher::BlockModeEncrypt;

    use super::*;

    #[tokio::test]
    async fn fetches_valid_local_http_byte_range() {
        use std::io::Write;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = Url::parse(&format!("http://{}/piece", listener.local_addr().unwrap())).unwrap();
        let server = std::thread::spawn(move || {
            let mut socket = crate::test_http::accept(&listener).unwrap();
            let request = crate::test_http::request(&mut socket).unwrap();
            assert!(
                String::from_utf8_lossy(&request)
                    .to_ascii_lowercase()
                    .contains("range: bytes=1-2")
            );
            socket.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-2/4\r\nContent-Length: 2\r\nConnection: close\r\n\r\nbc").unwrap();
        });
        assert_eq!(
            fetch_bytes(
                &Client::new().unwrap(),
                &url,
                Some((1, 2)),
                &HeaderMap::new()
            )
            .await
            .unwrap(),
            b"bc"
        );
        server.join().unwrap();
    }

    #[test]
    fn preserves_map_changes_and_rejects_implicit_range_without_predecessor() {
        let playlist = parse_media(
            "#EXTM3U\n#EXT-X-MAP:URI=\"a.mp4\"\na.m4s\n#EXT-X-MAP:URI=\"b.mp4\"\nb.m4s\n",
            &base(),
        )
        .unwrap();
        assert_eq!(playlist.segments.len(), 4);
        assert!(playlist.segments[2].url.path().ends_with("b.mp4"));
        assert!(parse_media("#EXTM3U\n#EXT-X-BYTERANGE:3\na.m4s\n", &base()).is_err());
    }

    fn base() -> Url {
        Url::parse("https://cdn.example/v/master.m3u8?t=1").unwrap()
    }

    #[test]
    fn reads_qualities() {
        let text = "#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=1280000,RESOLUTION=854x480,CODECS=\"avc1.4d401f,mp4a.40.2\"\n\
            480p/index.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080\n\
            https://other.example/1080.m3u8\n";
        let formats = variants(text, &base());
        assert_eq!(formats.len(), 2);
        assert_eq!(formats[0].id, "hls-480p");
        assert_eq!(formats[0].url, "https://cdn.example/v/480p/index.m3u8");
        assert_eq!(formats[0].codec.as_deref(), Some("avc1.4d401f,mp4a.40.2"));
        assert_eq!(
            (formats[1].width, formats[1].height),
            (Some(1920), Some(1080))
        );
        assert!(variants("#EXTM3U\n#EXTINF:4,\na.ts\n", &base()).is_empty());
    }

    #[test]
    fn external_audio_groups_are_separate_streams_not_silent_muxed_videos() {
        let manifest = "#EXTM3U\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"sound\",LANGUAGE=\"en\",DEFAULT=NO,NAME=\"English (descriptive)\",URI=\"desc.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"sound\",LANGUAGE=\"en\",DEFAULT=YES,NAME=\"English - original\",URI=\"english.m3u8\"\n\
            #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"sound\",LANGUAGE=\"fr\",DEFAULT=NO,URI=\"french.m3u8\"\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4000000,RESOLUTION=1920x1080,CODECS=\"avc1,mp4a\",AUDIO=\"sound\"\n\
            video.m3u8\n";
        let formats = variants(manifest, &base());
        assert_eq!(formats.len(), 4);
        assert!(formats[0].has_video && !formats[0].has_audio);
        assert!(!formats[1].has_video && formats[1].has_audio && !formats[1].audio_default);
        assert_eq!(formats[1].id, "hls-audio-sound-en");
        assert!(!formats[2].has_video && formats[2].has_audio && formats[2].audio_default);
        assert_eq!(formats[2].id, "hls-audio-sound-en-2");
        assert_eq!(formats[2].audio_language.as_deref(), Some("en"));
        assert_eq!(formats[2].url, "https://cdn.example/v/english.m3u8");
        assert_eq!(formats[3].url, "https://cdn.example/v/french.m3u8");
    }

    #[test]
    fn reads_pieces_keys_and_ranges() {
        let text = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:7\n\
            #EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
            #EXTINF:4,\na.ts\n\
            #EXT-X-KEY:METHOD=NONE\n\
            #EXT-X-BYTERANGE:100@0\n#EXTINF:4,\nall.ts\n\
            #EXT-X-BYTERANGE:50\n#EXTINF:4,\nall.ts\n";
        let playlist = parse_media(text, &base()).unwrap();
        let s = &playlist.segments;
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].sequence, 7);
        assert_eq!(
            s[0].key.as_ref().unwrap().url.as_str(),
            "https://cdn.example/v/key.bin"
        );
        assert!(s[1].key.is_none());
        assert_eq!(s[1].range, Some((0, 99)));
        assert_eq!(s[2].range, Some((100, 149)));
        assert!(parse_media("#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"k\"\n", &base()).is_err());
    }

    #[test]
    fn decrypts_with_sequence_number_iv() {
        let key = [7u8; 16];
        let iv = u128::from(3u64).to_be_bytes();
        let mut buf = b"piece of video".to_vec();
        let len = buf.len();
        buf.resize(len + 16, 0);
        let encrypted = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &iv.into())
            .encrypt_padded::<Pkcs7>(&mut buf, len)
            .unwrap()
            .to_vec();

        let segment = Segment {
            url: base(),
            range: None,
            key: Some(Key {
                url: base(),
                iv: None,
            }),
            sequence: 3,
            duration: None,
            is_init: false,
        };
        let mut data = encrypted;
        let k = segment.key.as_ref().unwrap();
        let iv =
            k.iv.unwrap_or_else(|| u128::from(segment.sequence).to_be_bytes());
        let plain = Decryptor::new(&key.into(), &iv.into())
            .decrypt_padded::<Pkcs7>(&mut data)
            .unwrap();
        assert_eq!(plain, b"piece of video");
    }

    #[test]
    fn splits_attributes() {
        let a = attributes(
            r#"METHOD=AES-128,URI="https://k/a,b",IV=0x00000000000000000000000000000001"#,
        );
        assert_eq!(a["URI"], "https://k/a,b");
        assert_eq!(parse_iv(&a["IV"]).unwrap()[15], 1);
    }

    #[test]
    fn slices_hls_segments_to_requested_clip() {
        let text = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4\"\n\
            #EXTINF:5.0,\ns0.m4s\n\
            #EXTINF:5.0,\ns1.m4s\n\
            #EXTINF:5.0,\ns2.m4s\n\
            #EXTINF:5.0,\ns3.m4s\n\
            #EXTINF:5.0,\ns4.m4s\n";
        let mut playlist = parse_media(text, &base()).unwrap();
        let offset = slice_for_clip(
            &mut playlist,
            ClipRange {
                start: Some(11.0),
                end: Some(18.0),
            },
        );
        assert_eq!(offset, 10.0);
        let names: Vec<_> = playlist
            .segments
            .iter()
            .map(|s| s.url.path().rsplit('/').next().unwrap())
            .collect();
        assert_eq!(names, ["init.mp4", "s2.m4s", "s3.m4s"]);
    }
}
