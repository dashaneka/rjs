//! YouTube's player and browse APIs. Requests and downloads stay inside rjs: no
//! helper executable, JavaScript runtime, or third-party extraction service.

use std::collections::{HashSet, VecDeque};
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::future::join_all;
use regex::Regex;
use reqwest::Url;
use serde_json::{Value, json};
use sha1::{Digest, Sha1};

use super::{dimension, number, text, unique_ids};
use crate::error::fail;
use crate::{Client, Error, Format, Media, MediaKind, Platform, Profile, Result, Subtitle};

const PLAYER: &str = "https://www.youtube.com/youtubei/v1/player";
const BROWSE: &str = "https://www.youtube.com/youtubei/v1/browse";
const SW_JS_DATA: &str = "https://www.youtube.com/sw.js_data";
const ORIGIN: &str = "https://www.youtube.com";
const PLAYLIST_BATCH: usize = 4;
const VISITOR_CACHE_TTL_SECS: u64 = 6 * 3600;
// VisionOS exposes ordinary URLs without a JS challenge. Android is still
// useful for videos (including made-for-kids videos) that VisionOS refuses.
const VISION_UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15";
const WEB_CLIENT_VERSION: &str = "2.20250101.00.00";

pub(super) fn is_profile(url: &Url) -> bool {
    playlist_id(url).is_some() || is_channel_url(url)
}

pub(super) async fn extract(client: &Client, url: &Url) -> Result<Vec<Media>> {
    let id = video_id(url).ok_or_else(|| {
        fail(
            Platform::YouTube,
            "send a YouTube video, Shorts, playlist, or channel link",
        )
    })?;
    extract_video(client, &id, None).await
}

pub(super) async fn profile(client: &Client, url: &Url) -> Result<Profile> {
    let (list_id, channel_name, visitor) = if let Some(id) = playlist_id(url) {
        let visitor = ensure_visitor(client, None).await;
        (id, None, visitor)
    } else if is_channel_url(url) {
        let (channel_id, name, page_visitor) = resolve_channel(client, url).await?;
        let uploads = format!("UU{}", &channel_id[2..]);
        let visitor = match page_visitor {
            Some(v) => {
                client.set_youtube_visitor(v.clone());
                Some(v)
            }
            None => ensure_visitor(client, None).await,
        };
        (uploads, name, visitor)
    } else {
        return Err(fail(
            Platform::YouTube,
            "couldn't find a playlist or channel in this link",
        ));
    };

    let data = browse(
        client,
        json!({
            "context": {"client": web_client()},
            "browseId": format!("VL{list_id}"),
        }),
        visitor.as_deref(),
    )
    .await?;

    let mut seen = HashSet::new();
    let (ids, continuation) = collect_playlist_items(&data, &mut seen);
    let title = channel_name
        .or_else(|| text(&data, "/metadata/playlistMetadataRenderer/title"))
        .or_else(|| text(&data, "/header/pageHeaderRenderer/pageTitle"))
        .or_else(|| text(&data, "/header/playlistHeaderRenderer/title/simpleText"));
    let bio = text(&data, "/metadata/playlistMetadataRenderer/description").or_else(|| {
        text(
            &data,
            "/header/playlistHeaderRenderer/descriptionText/simpleText",
        )
    });
    let (author, post_count) = playlist_header_stats(&data);

    if title.is_none() && ids.is_empty() {
        return Err(fail(
            Platform::YouTube,
            "playlist or channel not found (it may be private, deleted, or an auto-generated Mix)",
        ));
    }

    Ok(Profile {
        platform: Platform::YouTube,
        username: title.clone().unwrap_or_else(|| list_id.clone()),
        name: author,
        bio,
        post_count: post_count.or_else(|| (!ids.is_empty()).then_some(ids.len() as u64)),
        follower_count: None,
        private: false,
        avatar: None,
        pager: super::Pager::YouTube(Pager {
            pending: VecDeque::from(ids),
            continuation,
            seen,
            visitor,
        }),
    })
}

/// Walks a YouTube playlist or channel in small parallel batches for fast throughput.
pub(crate) struct Pager {
    pending: VecDeque<String>,
    continuation: Option<String>,
    seen: HashSet<String>,
    visitor: Option<String>,
}

impl Pager {
    pub(crate) async fn next(&mut self, client: &Client) -> Result<Option<Vec<Media>>> {
        loop {
            if !self.pending.is_empty() {
                let mut batch_ids = Vec::with_capacity(PLAYLIST_BATCH);
                while batch_ids.len() < PLAYLIST_BATCH
                    && let Some(id) = self.pending.pop_front()
                {
                    batch_ids.push(id);
                }
                let visitor = self.visitor.as_deref();
                let resolved = join_all(
                    batch_ids
                        .iter()
                        .map(|id| extract_video(client, id, visitor)),
                )
                .await;
                let mut items = Vec::new();
                // One unavailable or private video shouldn't abort the rest of the playlist.
                for media in resolved.into_iter().flatten() {
                    items.extend(media);
                }
                return Ok(Some(items));
            }
            let Some(token) = self.continuation.take() else {
                return Ok(None);
            };
            let data = browse(
                client,
                json!({
                    "context": {"client": web_client()},
                    "continuation": token,
                }),
                self.visitor.as_deref(),
            )
            .await?;
            let (ids, next_token) = collect_playlist_items(&data, &mut self.seen);
            self.continuation = next_token;
            if ids.is_empty() {
                return Ok(None);
            }
            self.pending.extend(ids);
        }
    }
}

/// Fetches a lightweight YouTube visitor ID (`sw.js_data`, ~2.6 KB) and caches it
/// in memory and on disk (`~/.cache/rjs/youtube_visitor`, 6h TTL) so subsequent runs
/// skip the extra HTTP roundtrip completely.
async fn ensure_visitor(client: &Client, watch_fallback_id: Option<&str>) -> Option<String> {
    if let Some(cached) = client.youtube_visitor() {
        return Some(cached);
    }
    if let Some(disk_cached) = load_disk_visitor() {
        client.set_youtube_visitor(disk_cached.clone());
        return Some(disk_cached);
    }
    fetch_fresh_visitor(client, watch_fallback_id).await
}

async fn fetch_fresh_visitor(client: &Client, watch_fallback_id: Option<&str>) -> Option<String> {
    if let Ok(resp) = client.http.get(SW_JS_DATA).send().await
        && let Ok(resp) = resp.error_for_status()
        && let Ok(body) = resp.text().await
        && let Some(visitor) = visitor_from_sw_data(&body)
    {
        client.set_youtube_visitor(visitor.clone());
        save_disk_visitor(&visitor);
        return Some(visitor);
    }
    let id = watch_fallback_id?;
    let watch = format!("https://www.youtube.com/watch?v={id}&hl=en");
    let visitor = client
        .page(&watch)
        .await
        .ok()
        .and_then(|p| visitor_data(&p.html));
    if let Some(v) = &visitor {
        client.set_youtube_visitor(v.clone());
        save_disk_visitor(v);
    }
    visitor
}

fn visitor_cache_path() -> Option<std::path::PathBuf> {
    #[cfg(test)]
    {
        None
    }
    #[cfg(not(test))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
            return Some(
                std::path::PathBuf::from(xdg)
                    .join("rjs")
                    .join("youtube_visitor"),
            );
        }
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("LOCALAPPDATA"))
            .filter(|v| !v.is_empty())?;
        Some(
            std::path::PathBuf::from(home)
                .join(".cache")
                .join("rjs")
                .join("youtube_visitor"),
        )
    }
}

fn parse_cached_visitor(contents: &str, now_secs: u64) -> Option<String> {
    let (ts_raw, value) = contents.trim().split_once('\t')?;
    let ts: u64 = ts_raw.parse().ok()?;
    if now_secs.saturating_sub(ts) > VISITOR_CACHE_TTL_SECS {
        return None;
    }
    (!value.is_empty() && !value.contains(['\r', '\n'])).then(|| value.to_owned())
}

fn load_disk_visitor() -> Option<String> {
    let path = visitor_cache_path()?;
    let contents = std::fs::read_to_string(path).ok()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    parse_cached_visitor(&contents, now)
}

fn save_disk_visitor(visitor: &str) {
    let Some(path) = visitor_cache_path() else {
        return;
    };
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let payload = format!("{}\t{visitor}\n", now.as_secs());
    if std::fs::write(&tmp, payload).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
}

fn clear_disk_visitor() {
    if let Some(path) = visitor_cache_path() {
        let _ = std::fs::remove_file(path);
    }
}

fn visitor_from_sw_data(raw: &str) -> Option<String> {
    static PATTERN: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r#""(Cgt[A-Za-z0-9_%-]{10,})""#).unwrap());
    PATTERN
        .captures(raw)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
        .filter(|v| !v.contains(['\r', '\n']))
}

fn is_channel_url(url: &Url) -> bool {
    let parts: Vec<_> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    match parts.as_slice() {
        [first, ..] if first.starts_with('@') && first.len() > 1 => true,
        ["channel", id, ..] if id.starts_with("UC") && id.len() == 24 => true,
        ["c" | "user", name, ..] if !name.is_empty() => true,
        _ => false,
    }
}

async fn resolve_channel(
    client: &Client,
    url: &Url,
) -> Result<(String, Option<String>, Option<String>)> {
    let parts: Vec<_> = url
        .path_segments()
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .collect();
    if let ["channel", id, ..] = parts.as_slice()
        && id.starts_with("UC")
        && id.len() == 24
    {
        return Ok(((*id).to_owned(), None, None));
    }
    let handle_hint = parts
        .first()
        .filter(|s| s.starts_with('@'))
        .map(|s| (*s).to_owned());
    let page = client.page(url.as_str()).await?;
    let visitor = visitor_data(&page.html);
    let channel_id = extract_channel_id(&page.html).ok_or_else(|| {
        fail(
            Platform::YouTube,
            "couldn't find the channel ID on this page",
        )
    })?;
    let name = super::meta(&page.html, "og:title")
        .filter(|t| !t.is_empty() && t != "YouTube")
        .or(handle_hint);
    Ok((channel_id, name, visitor))
}

fn extract_channel_id(html: &str) -> Option<String> {
    static PATTERN: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r#""(?:externalId|channelId|browseId)"\s*:\s*"(UC[A-Za-z0-9_-]{22})""#).unwrap()
    });
    PATTERN
        .captures(html)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_owned())
}

async fn browse(client: &Client, payload: Value, visitor: Option<&str>) -> Result<Value> {
    let mut request = client
        .http
        .post(BROWSE)
        .header(reqwest::header::ORIGIN, ORIGIN)
        .header("X-Youtube-Client-Name", "1")
        .header("X-Youtube-Client-Version", WEB_CLIENT_VERSION);
    if let Some(visitor) = visitor {
        request = request.header("X-Goog-Visitor-Id", visitor);
    }
    if let Some(auth) = sapisidhash_header(client) {
        request = request
            .header(reqwest::header::AUTHORIZATION, auth)
            .header("X-Origin", ORIGIN);
    }
    Ok(request
        .json(&payload)
        .send()
        .await?
        .error_for_status()?
        .json::<Value>()
        .await?)
}

fn web_client() -> Value {
    json!({
        "clientName": "WEB",
        "clientVersion": WEB_CLIENT_VERSION,
        "hl": "en",
        "timeZone": "UTC",
        "utcOffsetMinutes": 0
    })
}

async fn extract_video(
    client: &Client,
    id: &str,
    known_visitor: Option<&str>,
) -> Result<Vec<Media>> {
    // Reuse a cached lightweight visitor session; without this header VisionOS
    // can return LOGIN_REQUIRED for public videos.
    let from_cache = known_visitor.is_none()
        && (client.youtube_visitor().is_some() || load_disk_visitor().is_some());
    let mut visitor = match known_visitor {
        Some(v) => Some(v.to_owned()),
        None => ensure_visitor(client, Some(id)).await,
    };
    let auth = sapisidhash_header(client);
    let mut last_status = None;
    let mut last_reason = None;
    let mut last_error: Option<Error> = None;
    for refresh_round in 0..2u8 {
        if refresh_round == 1 {
            if !from_cache || last_status.as_deref() != Some("LOGIN_REQUIRED") {
                break;
            }
            clear_disk_visitor();
            visitor = fetch_fresh_visitor(client, Some(id)).await;
        }
        for context in player_clients() {
            let ua = context["userAgent"].as_str().unwrap();
            let (client_number, version) = if context["clientName"] == "VISIONOS" {
                ("101", "1.02")
            } else {
                ("3", context["clientVersion"].as_str().unwrap())
            };
            let mut request = client
                .http
                .post(PLAYER)
                .header(reqwest::header::USER_AGENT, ua)
                .header(reqwest::header::ORIGIN, ORIGIN)
                .header("X-Youtube-Client-Name", client_number)
                .header("X-Youtube-Client-Version", version);
            if let Some(visitor) = &visitor {
                request = request.header("X-Goog-Visitor-Id", visitor);
            }
            if let Some(auth) = &auth {
                request = request
                    .header(reqwest::header::AUTHORIZATION, auth)
                    .header("X-Origin", ORIGIN);
            }
            let response: Value = match async {
            request
                .json(&json!({
                    "context": {"client": context}, "videoId": id,
                    "playbackContext": {"contentPlaybackContext": {"html5Preference": "HTML5_PREF_WANTS"}},
                    "contentCheckOk": true, "racyCheckOk": true
                }))
                .send()
                .await?
                .error_for_status()?
                .json::<Value>()
                .await
        }
        .await
        {
            Ok(response) => response,
            Err(error) => {
                last_error = Some(error.into());
                continue;
            }
        };
            last_status = text(&response, "/playabilityStatus/status");
            last_reason = text(&response, "/playabilityStatus/reason");
            if last_status.as_deref() != Some("OK") {
                continue;
            }
            if response["videoDetails"]["isLive"].as_bool() == Some(true) {
                return Err(fail(
                    Platform::YouTube,
                    "live streams aren't supported; try a finished video",
                ));
            }
            let mut media = read_media(&response, id, ua);
            // VisionOS can also offer higher-bitrate HLS qualities (e.g. itag 616).
            // An HLS fetch failure must not discard otherwise usable direct URLs.
            if let Some(manifest) = text(&response, "/streamingData/hlsManifestUrl")
                .filter(|url| media_url(url).is_some())
            {
                let headers = vec![("User-Agent".into(), ua.into())];
                if let Ok(formats) =
                    crate::download::hls::formats(client, &manifest, &headers).await
                {
                    let mut seen_urls = HashSet::new();
                    for format in formats {
                        if !seen_urls.insert(format.url.clone()) {
                            continue;
                        }
                        let mut format = format;
                        if format.has_video
                            && let Some(itag) = Url::parse(&format.url).ok().and_then(|u| {
                                let parts: Vec<_> = u.path_segments()?.collect();
                                parts
                                    .windows(2)
                                    .find(|p| p[0] == "itag")
                                    .map(|p| p[1].to_owned())
                            })
                        {
                            format.id = format!("hls-{itag}");
                        }
                        media.formats.push(format);
                    }
                    unique_ids(&mut media.formats);
                }
            }
            // Keep all offered resolutions. Don't mistake a first-byte probe for
            // proof that the entire download will work, or silently lower quality.
            if !media.formats.is_empty() {
                return Ok(vec![media]);
            }
        }
    }
    if last_status.is_none()
        && let Some(error) = last_error
    {
        return Err(error);
    }
    let message = match last_status.as_deref() {
        Some("LOGIN_REQUIRED") => last_reason.unwrap_or_else(|| {
            "this video needs a login or YouTube is blocking this connection".into()
        }),
        Some("UNPLAYABLE" | "ERROR") => last_reason
            .unwrap_or_else(|| "this video is unavailable, private, removed, or restricted".into()),
        _ => "YouTube didn't provide ordinary download URLs; protected or SABR-only streams aren't supported yet".into(),
    };
    Err(fail(Platform::YouTube, message))
}

fn sapisidhash_header(client: &Client) -> Option<String> {
    let site = Url::parse(ORIGIN).ok()?;
    let sapisid = client
        .cookie(&site, "__Secure-3PAPISID")
        .or_else(|| client.cookie(&site, "SAPISID"))?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs();
    Some(sapisidhash(&sapisid, ORIGIN, now))
}

fn sapisidhash(sapisid: &str, origin: &str, timestamp: u64) -> String {
    let digest = Sha1::digest(format!("{timestamp} {sapisid} {origin}").as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("SAPISIDHASH {timestamp}_{hex}")
}

fn player_clients() -> Vec<Value> {
    let mut contexts = vec![json!({
        "clientName": "VISIONOS", "clientVersion": "1.02",
        "deviceMake": "Apple", "deviceModel": "RealityDevice17,1",
        "userAgent": VISION_UA, "osName": "visionOS", "osVersion": "26.5.23O471",
        "hl": "en", "timeZone": "UTC", "utcOffsetMinutes": 0
    })];
    for version in ["20.10.38", "21.26.364"] {
        contexts.push(json!({
            "clientName": "ANDROID", "clientVersion": version,
            "androidSdkVersion": 30,
            "userAgent": format!("com.google.android.youtube/{version} (Linux; U; Android 11) gzip"),
            "osName": "Android", "osVersion": "11", "hl": "en",
            "timeZone": "UTC", "utcOffsetMinutes": 0
        }));
    }
    contexts
}

fn visitor_data(html: &str) -> Option<String> {
    // Decode JSON escapes rather than copying the raw HTML string into a header.
    static PATTERN: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r#""(?:VISITOR_DATA|visitorData)"\s*:\s*("(?:\\.|[^"\\])*")"#).unwrap()
    });
    PATTERN.captures_iter(html).find_map(|c| {
        let value: String = serde_json::from_str(c.get(1)?.as_str()).ok()?;
        (!value.is_empty() && !value.contains(['\r', '\n'])).then_some(value)
    })
}

fn is_valid_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn video_id(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    let parts: Vec<_> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let id = if host == "youtu.be" || host.ends_with(".youtu.be") {
        if parts.len() != 1 {
            return None;
        }
        parts[0].to_owned()
    } else {
        match parts.as_slice() {
            ["watch"] => url
                .query_pairs()
                .find(|(key, _)| key == "v")?
                .1
                .into_owned(),
            ["shorts" | "embed" | "live" | "v", id] => (*id).to_owned(),
            _ => return None,
        }
    };
    is_valid_video_id(&id).then_some(id)
}

fn playlist_id(url: &Url) -> Option<String> {
    let parts: Vec<_> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    if parts.as_slice() != ["playlist"] {
        return None;
    }
    let list = url
        .query_pairs()
        .find(|(key, _)| key == "list")?
        .1
        .into_owned();
    (!list.is_empty()
        && list
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)))
    .then_some(list)
}

/// Extracts ordered video IDs and the next continuation token from a `browse`
/// playlist response, supporting both newer `lockupViewModel` and classic
/// `playlistVideoRenderer` payloads.
fn collect_playlist_items(
    value: &Value,
    seen: &mut HashSet<String>,
) -> (Vec<String>, Option<String>) {
    let mut ids = Vec::new();
    let mut continuation = None;
    walk_playlist(value, seen, &mut ids, &mut continuation);
    (ids, continuation)
}

fn walk_playlist(
    value: &Value,
    seen: &mut HashSet<String>,
    ids: &mut Vec<String>,
    continuation: &mut Option<String>,
) {
    match value {
        Value::Object(map) => {
            if let Some(vm) = map.get("lockupViewModel")
                && vm["contentType"].as_str() == Some("LOCKUP_CONTENT_TYPE_VIDEO")
                && let Some(id) = text(vm, "/contentId")
                && is_valid_video_id(&id)
                && seen.insert(id.clone())
            {
                ids.push(id);
            }
            if let Some(renderer) = map.get("playlistVideoRenderer")
                && let Some(id) = text(renderer, "/videoId")
                && is_valid_video_id(&id)
                && seen.insert(id.clone())
            {
                ids.push(id);
            }
            if continuation.is_none()
                && let Some(cont) = map
                    .get("continuationItemViewModel")
                    .or_else(|| map.get("continuationItemRenderer"))
            {
                *continuation = find_continuation_token(cont);
            }
            for child in map.values() {
                walk_playlist(child, seen, ids, continuation);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_playlist(item, seen, ids, continuation);
            }
        }
        _ => {}
    }
}

fn find_continuation_token(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            if let Some(token) = map
                .get("continuationCommand")
                .and_then(|c| c.get("token"))
                .and_then(Value::as_str)
                .filter(|t| !t.is_empty())
            {
                return Some(token.to_owned());
            }
            map.values().find_map(find_continuation_token)
        }
        Value::Array(items) => items.iter().find_map(find_continuation_token),
        _ => None,
    }
}

/// Pulls author name and total video count from `pageHeaderViewModel` metadata rows.
fn playlist_header_stats(data: &Value) -> (Option<String>, Option<u64>) {
    let mut texts = Vec::new();
    if let Some(rows) = data.pointer(
        "/header/pageHeaderRenderer/content/pageHeaderViewModel/metadata/contentMetadataViewModel/metadataRows",
    ) {
        collect_content_strings(rows, &mut texts);
    }
    let author = texts
        .iter()
        .find_map(|t| t.strip_prefix("by ").map(str::trim))
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| text(data, "/header/playlistHeaderRenderer/ownerText/runs/0/text"));
    let count = texts.iter().find_map(|t| parse_video_count(t)).or_else(|| {
        text(
            data,
            "/header/playlistHeaderRenderer/numVideosText/runs/0/text",
        )
        .and_then(|t| t.replace(',', "").parse().ok())
    });
    (author, count)
}

fn collect_content_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            if let Some(s) = map.get("content").and_then(Value::as_str) {
                out.push(s.to_owned());
            }
            for child in map.values() {
                collect_content_strings(child, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_content_strings(item, out);
            }
        }
        _ => {}
    }
}

fn parse_video_count(text: &str) -> Option<u64> {
    let number = text
        .strip_suffix(" videos")
        .or_else(|| text.strip_suffix(" video"))?;
    number.trim().replace(',', "").parse().ok()
}

fn read_media(response: &Value, id: &str, ua: &str) -> Media {
    let streaming = &response["streamingData"];
    let formats = ["formats", "adaptiveFormats"]
        .into_iter()
        .flat_map(|key| streaming[key].as_array().into_iter().flatten())
        .filter_map(|format| read_format(format, ua))
        .collect();
    let subtitles = read_subtitles(response, ua);
    Media {
        platform: Platform::YouTube,
        kind: MediaKind::Video,
        id: id.into(),
        title: text(response, "/videoDetails/title"),
        author: text(response, "/videoDetails/author"),
        thumbnail: response
            .pointer("/videoDetails/thumbnail/thumbnails")
            .and_then(Value::as_array)
            .and_then(|list| list.last())
            .and_then(|t| text(t, "/url")),
        duration: number(response, "/videoDetails/lengthSeconds").map(|n| n as f64),
        index: None,
        formats,
        subtitles,
    }
}

fn read_subtitles(response: &Value, ua: &str) -> Vec<Subtitle> {
    let Some(tracks) = response
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    tracks
        .iter()
        .filter_map(|track| {
            let lang = text(track, "/languageCode")?;
            let url = subtitle_vtt_url(&text(track, "/baseUrl")?)?;
            let auto = track["kind"].as_str() == Some("asr")
                || text(track, "/vssId").is_some_and(|v| v.starts_with("a."));
            let name = text(track, "/name/simpleText").or_else(|| {
                let joined: String = track
                    .pointer("/name/runs")?
                    .as_array()?
                    .iter()
                    .filter_map(|r| r["text"].as_str())
                    .collect();
                (!joined.is_empty()).then_some(joined)
            });
            Some(Subtitle {
                lang,
                name,
                url,
                auto,
                headers: vec![("User-Agent".into(), ua.into())],
            })
        })
        .collect()
}

/// Validates a YouTube caption URL and forces `fmt=vtt` so Android's `fmt=srv3` XML
/// is always requested as standard WebVTT instead.
fn subtitle_vtt_url(raw: &str) -> Option<String> {
    let mut parsed = Url::parse(raw).ok()?;
    let host = parsed.host_str()?;
    if parsed.scheme() != "https"
        || (host != "youtube.com" && !host.ends_with(".youtube.com"))
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .filter(|(k, _)| k != "fmt")
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    {
        let mut query = parsed.query_pairs_mut();
        query.clear();
        for (k, v) in pairs {
            query.append_pair(&k, &v);
        }
        query.append_pair("fmt", "vtt");
    }
    Some(parsed.into())
}

/// Never forward signed media requests outside YouTube's media hosts.
fn media_url(url: &str) -> Option<Url> {
    let parsed = Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    (parsed.scheme() == "https"
        && (host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
        && parsed.username().is_empty()
        && parsed.password().is_none())
    .then_some(parsed)
}

fn read_format(value: &Value, ua: &str) -> Option<Format> {
    if value["drmFamilies"]
        .as_array()
        .is_some_and(|v| !v.is_empty())
    {
        return None;
    }
    let url = text(value, "/url")?;
    media_url(&url)?;
    let mime = text(value, "/mimeType")?;
    let container = mime.split(';').next()?.trim();
    let ext = match container {
        "video/mp4" => "mp4",
        "audio/mp4" => "m4a",
        "video/webm" | "audio/webm" => "webm",
        _ => return None,
    };
    let mut format = Format::mp4(number(value, "/itag")?.to_string(), url);
    let track = &value["audioTrack"];
    format.audio_language =
        text(track, "/id").map(|id| id.split('.').next().unwrap_or(&id).to_owned());
    format.audio_default = track["audioIsDefault"].as_bool().unwrap_or(false);
    if let Some(track_id) = text(track, "/id") {
        // Keep the default track's familiar itag; name alternate languages
        // separately, so selecting an ID never chooses the first duplicate.
        if !format.audio_default {
            format.id.push('-');
            format.id.push_str(&track_id);
        }
    }
    if value["isDrc"].as_bool() == Some(true) {
        format.id.push_str("-drc");
    }
    format.ext = ext.into();
    format.width = dimension(value, "/width");
    format.height = dimension(value, "/height");
    format.bitrate = number(value, "/bitrate");
    format.size = number(value, "/contentLength");
    format.has_video = container.starts_with("video/");
    format.has_audio = container.starts_with("audio/")
        || value["audioQuality"].is_string()
        || number(value, "/audioChannels").is_some();
    format.codec = mime
        .split("codecs=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .map(str::to_owned);
    format.headers.push(("User-Agent".into(), ua.into()));
    Some(format)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_session_visitor_data_and_decodes_json_escapes() {
        assert_eq!(
            visitor_data(r#"ytcfg.set({"VISITOR_DATA":"guest\u003d"});"#).as_deref(),
            Some("guest=")
        );
        assert_eq!(
            visitor_data(r#"{"visitorData":"guest-session"}"#).as_deref(),
            Some("guest-session")
        );
        assert_eq!(
            visitor_data(r#"{"VISITOR_DATA":"","visitorData":"valid"}"#).as_deref(),
            Some("valid")
        );
        assert!(visitor_data(r#"{"VISITOR_DATA":"bad\nheader"}"#).is_none());
        assert!(visitor_data("<html>consent page</html>").is_none());
    }

    #[test]
    fn audio_tracks_have_unique_ids_and_default_audio_beats_louder_dubs() {
        let audio = |track, default, bitrate| {
            json!({
                "itag": 251, "url": "https://r1.googlevideo.com/audio",
                "mimeType": "audio/webm; codecs=\"opus\"", "bitrate": bitrate,
                "audioTrack": {"id": track, "audioIsDefault": default}
            })
        };
        let response = json!({"streamingData": {"adaptiveFormats": [
            audio("en-US.4", true, 128000), audio("fr.10", false, 160000),
            {"itag":137,"url":"https://r1.googlevideo.com/video", "mimeType":"video/mp4", "width":1920,"height":1080}
        ]}});
        let media = read_media(&response, "jNQXAC9IVRw", "test-agent");
        assert_eq!(media.formats[0].id, "251");
        assert_eq!(media.formats[1].id, "251-fr.10");
        assert_eq!(media.formats[0].audio_language.as_deref(), Some("en-US"));
        assert!(
            matches!(media.best(), Some(crate::Selection::Merge { audio, .. }) if audio.id == "251")
        );
        assert!(
            matches!(media.choose("137+251-fr.10"), Some(crate::Selection::Merge { audio, .. }) if audio.audio_language.as_deref() == Some("fr"))
        );
    }

    #[test]
    fn reads_video_short_embed_and_replay_links() {
        for url in [
            "https://youtu.be/jNQXAC9IVRw?t=2",
            "https://www.youtube.com/watch?v=jNQXAC9IVRw&list=PL123",
            "https://m.youtube.com/shorts/jNQXAC9IVRw",
            "https://www.youtube-nocookie.com/embed/jNQXAC9IVRw",
            "https://youtube.com/live/jNQXAC9IVRw",
        ] {
            assert_eq!(
                video_id(&Url::parse(url).unwrap()).as_deref(),
                Some("jNQXAC9IVRw")
            );
        }
        for url in [
            "https://youtube.com/playlist?list=PL123",
            "https://youtube.com/@name",
            "https://youtube.com/watch?v=bad",
            "https://youtu.be/jNQXAC9IVRw/extra",
        ] {
            assert!(video_id(&Url::parse(url).unwrap()).is_none());
        }
    }

    #[test]
    fn detects_playlist_links_and_extracts_items_and_continuation() {
        assert_eq!(
            playlist_id(&Url::parse("https://www.youtube.com/playlist?list=PLabc_123").unwrap())
                .as_deref(),
            Some("PLabc_123")
        );
        assert!(
            playlist_id(
                &Url::parse("https://www.youtube.com/watch?v=jNQXAC9IVRw&list=PL1").unwrap()
            )
            .is_none()
        );

        let browse = json!({
            "header": {"pageHeaderRenderer": {"content": {"pageHeaderViewModel": {
                "metadata": {"contentMetadataViewModel": {"metadataRows": [
                    {"metadataParts": [{"text": {"content": "by Lex Fridman"}}, {"text": {"content": "1,234 videos"}}]}
                ]}}
            }}}},
            "contents": [
                {"lockupViewModel": {"contentType": "LOCKUP_CONTENT_TYPE_VIDEO", "contentId": "0VH1Lim8gL8"}},
                {"playlistVideoRenderer": {"videoId": "O5xeyoRL95U"}},
                {"lockupViewModel": {"contentType": "LOCKUP_CONTENT_TYPE_VIDEO", "contentId": "0VH1Lim8gL8"}},
                {"continuationItemViewModel": {"command": {"continuationCommand": {"token": "NEXT_PAGE"}}}}
            ]
        });
        let mut seen = HashSet::new();
        let (ids, cont) = collect_playlist_items(&browse, &mut seen);
        assert_eq!(ids, ["0VH1Lim8gL8", "O5xeyoRL95U"]);
        assert_eq!(cont.as_deref(), Some("NEXT_PAGE"));
        let (author, count) = playlist_header_stats(&browse);
        assert_eq!(author.as_deref(), Some("Lex Fridman"));
        assert_eq!(count, Some(1234));
    }

    #[test]
    fn reads_caption_tracks_and_forces_vtt_format() {
        let response = json!({
            "captions": {"playerCaptionsTracklistRenderer": {"captionTracks": [
                {
                    "baseUrl": "https://www.youtube.com/api/timedtext?v=jNQXAC9IVRw&lang=en&fmt=srv3",
                    "name": {"runs": [{"text": "English"}]},
                    "vssId": ".en",
                    "languageCode": "en"
                },
                {
                    "baseUrl": "https://www.youtube.com/api/timedtext?v=jNQXAC9IVRw&lang=es",
                    "name": {"simpleText": "Spanish (auto-generated)"},
                    "vssId": "a.es",
                    "kind": "asr",
                    "languageCode": "es"
                },
                {
                    "baseUrl": "https://evil.example/api/timedtext?v=1",
                    "languageCode": "fr"
                }
            ]}}
        });
        let subs = read_subtitles(&response, "test-ua");
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].lang, "en");
        assert!(!subs[0].auto);
        assert_eq!(subs[0].name.as_deref(), Some("English"));
        assert!(subs[0].url.contains("fmt=vtt"));
        assert!(!subs[0].url.contains("fmt=srv3"));
        assert_eq!(subs[1].lang, "es");
        assert!(subs[1].auto);
        assert!(subs[1].url.contains("fmt=vtt"));
    }

    #[test]
    fn reads_muxed_and_separate_streams_for_quality_selection() {
        let response = json!({"videoDetails":{"lengthSeconds":"19"}, "streamingData": {
            "formats":[{"itag":18,"url":"https://r1.googlevideo.com/videoplayback?sig=abc", "mimeType":"video/mp4; codecs=\"avc1, mp4a\"", "width":640,"height":360,"audioQuality":"AUDIO_QUALITY_LOW"}],
            "adaptiveFormats":[{"itag":137,"url":"https://r1.googlevideo.com/high", "mimeType":"video/mp4; codecs=\"avc1\"", "width":1920,"height":1080,"contentLength":"2000"},
                {"itag":140,"url":"https://r1.googlevideo.com/audio", "mimeType":"audio/mp4; codecs=\"mp4a\"", "bitrate":128000,"contentLength":"500"}]
        }});
        let media = read_media(&response, "jNQXAC9IVRw", "test-agent");
        assert_eq!(media.duration, Some(19.0));
        assert_eq!(media.formats.len(), 3);
        assert_eq!(media.formats[1].size, Some(2000));
        assert_eq!(media.formats[2].ext, "m4a");
        assert!(matches!(media.best(), Some(crate::Selection::Merge { .. })));
        assert!(matches!(
            media.choose("360"),
            Some(crate::Selection::Single(_))
        ));
        assert_eq!(
            media.formats[0].headers,
            [("User-Agent".into(), "test-agent".into())]
        );
    }

    #[test]
    fn skips_protected_cipher_missing_urls_and_foreign_hosts() {
        let base = json!({"itag":18,"url":"https://r1.googlevideo.com/video","mimeType":"video/mp4","audioQuality":"low"});
        for replacement in [
            json!({"url":"http://r1.googlevideo.com/video"}),
            json!({"url":"https://googlevideo.com.evil.test/video"}),
            json!({"drmFamilies":["WIDEVINE"]}),
            json!({"url":null,"signatureCipher":"s=secret"}),
            json!({"mimeType":"application/unknown"}),
        ] {
            let mut value = base.clone();
            value
                .as_object_mut()
                .unwrap()
                .extend(replacement.as_object().unwrap().clone());
            assert!(read_format(&value, "ua").is_none());
        }
        assert!(read_format(&base, "ua").is_some());
    }

    #[test]
    fn builds_sapisidhash_header() {
        let header = sapisidhash("secret", "https://www.youtube.com", 1_700_000_000);
        assert!(header.starts_with("SAPISIDHASH 1700000000_"));
        assert_eq!(header.len(), "SAPISIDHASH 1700000000_".len() + 40);
    }

    #[test]
    fn detects_channel_urls_and_extracts_ids() {
        for url in [
            "https://www.youtube.com/@mkbhd",
            "https://www.youtube.com/@mkbhd/videos",
            "https://www.youtube.com/channel/UCBJycsmduvYEL83R_U4JriQ",
            "https://www.youtube.com/c/BlenderFoundation",
            "https://www.youtube.com/user/marquesbrownlee",
        ] {
            assert!(is_channel_url(&Url::parse(url).unwrap()), "{url}");
            assert!(is_profile(&Url::parse(url).unwrap()), "{url}");
        }
        assert!(!is_channel_url(
            &Url::parse("https://www.youtube.com/watch?v=jNQXAC9IVRw").unwrap()
        ));
        assert_eq!(
            extract_channel_id(r#"{"externalId":"UCBJycsmduvYEL83R_U4JriQ"}"#).as_deref(),
            Some("UCBJycsmduvYEL83R_U4JriQ")
        );
        assert_eq!(
            visitor_from_sw_data(r#")]}'\n[[["Cgtfc0NIUjRXMXFodyjsu-LYBjIK"]]]"#).as_deref(),
            Some("Cgtfc0NIUjRXMXFodyjsu-LYBjIK")
        );
        assert_eq!(
            parse_cached_visitor("1000\tCgtabc123\n", 2000).as_deref(),
            Some("Cgtabc123")
        );
        assert!(
            parse_cached_visitor("1000\tCgtabc123\n", 1000 + VISITOR_CACHE_TTL_SECS + 1).is_none()
        );
    }
}
