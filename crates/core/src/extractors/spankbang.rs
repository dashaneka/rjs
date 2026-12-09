//! SpankBang: the page sets `stream_url_<quality>` variables, or gives a stream
//! key that its API swaps for the same list.

use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;
use reqwest::header::REFERER;
use serde_json::Value;

use super::{meta, unique_ids, with_referer};
use crate::download::hls;
use crate::error::fail;
use crate::{Client, Format, Media, MediaKind, Platform, Result};

const HOME: &str = "https://spankbang.com/";

static STREAM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"stream_url_([^\s=]+)\s*=\s*["']([^"']+)["']"#).unwrap());
static STREAM_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"data-streamkey\s*=\s*["']([^"']+)["']"#).unwrap());
static TITLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<h1[^>]+\btitle=["']([^"']+)["']"#).unwrap());
static DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""duration"\s*:\s*"PT(?:(\d+)H)?(?:(\d+)M)?(?:(\d+)S)?""#).unwrap()
});
static HEIGHT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(\d+)p$").unwrap());

pub(super) async fn extract(client: &Client, url: &Url) -> Result<Vec<Media>> {
    let id = video_id(url).ok_or_else(|| {
        fail(
            Platform::SpankBang,
            "couldn't find the video ID in this link",
        )
    })?;
    let home = Url::parse(HOME).expect("valid URL");
    client.set_cookie("country=US; Domain=spankbang.com; Path=/", &home);

    let page_url = format!("https://spankbang.com/{id}/video/");
    let page = client.page(&page_url).await?;
    let html = &page.html;
    if html.contains("<title>Just a moment") || html.contains("challenge-platform") {
        return Err(fail(
            Platform::SpankBang,
            "SpankBang's Cloudflare check blocked the request; try again later or from another network",
        ));
    }
    if html.contains("video_removed") {
        return Err(fail(Platform::SpankBang, "this video was removed"));
    }

    let mut streams: Vec<(String, String)> = STREAM
        .captures_iter(html)
        .map(|c| (c[1].to_owned(), c[2].to_owned()))
        .collect();
    if streams.is_empty()
        && let Some(key) = STREAM_KEY.captures(html).map(|c| c[1].to_owned())
    {
        let list: Value = client
            .http
            .post("https://spankbang.com/api/videos/stream")
            .header(REFERER, &page_url)
            .header("X-Requested-With", "XMLHttpRequest")
            .form(&[("id", key.as_str()), ("data", "0")])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        for (name, value) in list.as_object().into_iter().flatten() {
            let link = value.as_str().or_else(|| value.get(0)?.as_str());
            if let Some(link) = link {
                streams.push((name.clone(), link.to_owned()));
            }
        }
    }

    let headers = vec![("Referer".to_owned(), page_url.clone())];
    let mut formats = Vec::new();
    for (name, link) in streams {
        if !link.starts_with("http") {
            continue;
        }
        if name.starts_with("m3u8") || link.contains(".m3u8") {
            if let Ok(found) = hls::formats(client, &link, &headers).await {
                formats.extend(found);
            }
        } else if let Some(height) = parse_height(&name) {
            formats.push(Format {
                height: Some(height),
                ..Format::mp4(name, link)
            });
        }
    }
    unique_ids(&mut formats);
    if formats.is_empty() {
        return Err(fail(Platform::SpankBang, "no video found on the page"));
    }

    Ok(vec![Media {
        platform: Platform::SpankBang,
        kind: MediaKind::Video,
        id,
        title: TITLE
            .captures(html)
            .map(|c| c[1].to_owned())
            .or_else(|| meta(html, "og:title")),
        author: None,
        thumbnail: meta(html, "og:image"),
        duration: parse_iso_duration(html),
        index: None,
        formats: with_referer(formats, &page_url),
        subtitles: Vec::new(),
    }])
}

fn parse_height(name: &str) -> Option<u32> {
    if name.eq_ignore_ascii_case("4k") {
        return Some(2160);
    }
    HEIGHT.captures(name).and_then(|c| c[1].parse().ok())
}

fn parse_iso_duration(html: &str) -> Option<f64> {
    let caps = DURATION.captures(html)?;
    let h: f64 = caps
        .get(1)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0.0);
    let m: f64 = caps
        .get(2)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0.0);
    let s: f64 = caps
        .get(3)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0.0);
    let total = h * 3600.0 + m * 60.0 + s;
    (total > 0.0).then_some(total)
}

/// `/<id>/video/<title>`, `/<id>/play/…`, `/<id>/embed/`, or `/<id>-<list>/playlist/<slug>`.
fn video_id(url: &Url) -> Option<String> {
    let mut segments = url.path_segments()?.filter(|s| !s.is_empty());
    let first = segments.next()?;
    let kind = segments.next()?;
    let id = if kind == "playlist" {
        first.split_once('-')?.0
    } else if ["video", "play", "embed"].contains(&kind) {
        first
    } else {
        return None;
    };
    (!id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| id.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_video_ids() {
        let id = |s: &str| video_id(&Url::parse(s).unwrap());
        assert_eq!(
            id("https://spankbang.com/56b3d/video/a+title").as_deref(),
            Some("56b3d")
        );
        assert_eq!(
            id("https://spankbang.com/56b3d/embed/").as_deref(),
            Some("56b3d")
        );
        assert_eq!(
            id("https://spankbang.com/56b3d-abc/playlist/favorites").as_deref(),
            Some("56b3d")
        );
        assert_eq!(id("https://spankbang.com/s/abc/"), None);
        assert_eq!(parse_height("4k"), Some(2160));
        assert_eq!(parse_height("1080p"), Some(1080));
        assert_eq!(parse_height("main"), None);
    }

    #[test]
    fn reads_stream_variables() {
        let html = r#"var stream_url_480p = 'https://cdn/480.mp4'; var stream_url_m3u8 = "https://cdn/m.m3u8";"#;
        let found: Vec<(String, String)> = STREAM
            .captures_iter(html)
            .map(|c| (c[1].to_owned(), c[2].to_owned()))
            .collect();
        assert_eq!(found[0], ("480p".into(), "https://cdn/480.mp4".into()));
        assert_eq!(found[1].0, "m3u8");
    }
}
