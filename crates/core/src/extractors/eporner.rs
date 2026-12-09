//! Eporner: the page carries a hash that, reshuffled the way its player does,
//! unlocks a JSON list of MP4s.

use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;

use super::{json, meta, segment_after, unique_ids, with_referer};
use crate::download::hls;
use crate::error::fail;
use crate::{Client, Format, Media, MediaKind, Platform, Result};

const HOME: &str = "https://www.eporner.com/";

static HASH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"hash\s*[:=]\s*["']([0-9a-f]{32})"#).unwrap());
static LABEL: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:(\d+)p|\b(4k)\b)(?:[^@]*@(\d+)fps)?").unwrap());
static DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""duration"\s*:\s*"PT(?:(\d+)H)?(?:(\d+)M)?(?:(\d+)S)?""#).unwrap()
});
static UPLOADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""author"\s*:\s*\{\s*"@type"\s*:\s*"Person"\s*,\s*"name"\s*:\s*"([^"]+)""#)
        .unwrap()
});

pub(super) async fn extract(client: &Client, url: &Url) -> Result<Vec<Media>> {
    let page = client.page(url.as_str()).await?;
    let id = video_id(&page.url)
        .or_else(|| video_id(url))
        .ok_or_else(|| fail(Platform::Eporner, "couldn't find the video ID in this link"))?;
    let hash = HASH
        .captures(&page.html)
        .map(|c| player_hash(&c[1]))
        .ok_or_else(|| fail(Platform::Eporner, "couldn't find the video on the page"))?;

    let api = format!(
        "https://www.eporner.com/xhr/video/{id}?hash={hash}&device=generic&domain=www.eporner.com&fallback=false"
    );
    let video = json(client, &api, HOME).await?;
    if video["available"] == false {
        let message = video["message"]
            .as_str()
            .unwrap_or("this video isn't available");
        return Err(fail(Platform::Eporner, message));
    }

    let mut formats: Vec<Format> = video["sources"]["mp4"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(label, source)| {
            let src = source["src"].as_str().filter(|s| s.starts_with("http"))?;
            let (height, fps, id) = parse_quality_label(label)?;
            let bitrate = source["bitrate"]
                .as_u64()
                .or_else(|| fps.map(|f| u64::from(f) * 1000));
            Some(Format {
                height: Some(height),
                bitrate,
                ..Format::mp4(id, src)
            })
        })
        .collect();

    // Also inspect HLS sources (some videos expose 4K/60fps via HLS).
    let headers = vec![("Referer".to_owned(), HOME.to_owned())];
    for (_, source) in video["sources"]["hls"].as_object().into_iter().flatten() {
        if let Some(src) = source["src"].as_str().filter(|s| s.starts_with("http"))
            && let Ok(found) = hls::formats(client, src, &headers).await
        {
            formats.extend(found);
        }
    }
    unique_ids(&mut formats);
    if formats.is_empty() {
        return Err(fail(Platform::Eporner, "no video found on the page"));
    }

    let duration = parse_iso_duration(&page.html);
    let author = UPLOADER
        .captures(&page.html)
        .map(|c| c[1].trim().to_owned())
        .filter(|s| !s.is_empty());

    Ok(vec![Media {
        platform: Platform::Eporner,
        kind: MediaKind::Video,
        id,
        title: meta(&page.html, "og:title"),
        author,
        thumbnail: meta(&page.html, "og:image"),
        duration,
        index: None,
        formats: with_referer(formats, HOME),
        subtitles: Vec::new(),
    }])
}

fn parse_quality_label(label: &str) -> Option<(u32, Option<u32>, String)> {
    let caps = LABEL.captures(label)?;
    let height: u32 = if let Some(h) = caps.get(1) {
        h.as_str().parse().ok()?
    } else if caps.get(2).is_some() {
        2160
    } else {
        return None;
    };
    let fps: Option<u32> = caps.get(3).and_then(|m| m.as_str().parse().ok());
    let id = match fps {
        Some(f) => format!("{height}p{f}"),
        None => format!("{height}p"),
    };
    Some((height, fps, id))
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

/// `/video-<id>/<title>/`, `/hd-porn/<id>/<title>/` or `/embed/<id>/`.
fn video_id(url: &Url) -> Option<String> {
    let id = segment_after(url, &["hd-porn", "embed"])
        .map(str::to_owned)
        .or_else(|| {
            url.path_segments()?
                .find_map(|s| s.strip_prefix("video-"))
                .map(str::to_owned)
        })?;
    Some(id).filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// The player sends the page's 32-digit hex hash as four base-36 numbers.
fn player_hash(hex: &str) -> String {
    (0..4)
        .filter_map(|i| u32::from_str_radix(hex.get(i * 8..i * 8 + 8)?, 16).ok())
        .map(base36)
        .collect()
}

fn base36(mut n: u32) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    loop {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.reverse();
    String::from_utf8(out).expect("ASCII digits")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_video_ids() {
        let id = |s: &str| video_id(&Url::parse(s).unwrap());
        assert_eq!(
            id("https://www.eporner.com/video-AbC123/some-title/").as_deref(),
            Some("AbC123")
        );
        assert_eq!(
            id("https://www.eporner.com/hd-porn/95008/Title/").as_deref(),
            Some("95008")
        );
        assert_eq!(id("https://www.eporner.com/"), None);
    }

    #[test]
    fn reshuffles_hash_like_the_player() {
        assert_eq!(base36(0), "0");
        assert_eq!(base36(u32::MAX), "1z141z3");
        assert_eq!(
            player_hash("0000000aFFFFFFFF0000002400000000"),
            "a1z141z3100"
        );
    }

    #[test]
    fn parses_4k_and_60fps_labels_and_iso_duration() {
        assert_eq!(
            parse_quality_label("2160p (4K)@60fps"),
            Some((2160, Some(60), "2160p60".into()))
        );
        assert_eq!(
            parse_quality_label("4K@60fps"),
            Some((2160, Some(60), "2160p60".into()))
        );
        assert_eq!(
            parse_quality_label("1080p"),
            Some((1080, None, "1080p".into()))
        );
        assert_eq!(
            parse_iso_duration(r#"{"duration":"PT1H02M35S"}"#),
            Some(3755.0)
        );
    }
}
