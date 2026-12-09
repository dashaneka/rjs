//! Pornhub and its sister sites YouPorn and RedTube, which share a player. The
//! page lists the video's sources; a link in that list returns an MP4 per quality.

use std::sync::LazyLock;

use futures_util::future::join_all;
use regex::Regex;
use reqwest::Url;
use serde_json::Value;

use super::{dimension, json, meta, number, segment_after, text, unique_ids, with_referer};
use crate::download::hls;
use crate::error::fail;
use crate::{Client, Format, Media, MediaKind, Platform, Result};

static FLASHVARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"var\s+flashvars_\d+\s*=\s*").unwrap());
static DEFINITIONS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?s)mediaDefinitions?["']?\s*:\s*"#).unwrap());

pub(super) async fn extract(client: &Client, url: &Url, platform: Platform) -> Result<Vec<Media>> {
    let id = video_id(url, platform)
        .ok_or_else(|| fail(platform, "couldn't find the video ID in this link"))?;
    let host = preferred_host(url, platform);
    let cookie_domain = base_domain(&host);
    let page_url = match platform {
        Platform::Pornhub => format!("https://{host}/view_video.php?viewkey={id}"),
        Platform::YouPorn => format!("https://{host}/watch/{id}/"),
        _ => format!("https://{host}/{id}"),
    };
    let home = format!("https://{host}/");
    let home_url = Url::parse(&home).expect("valid URL");
    // What the site's age check sets once a visitor confirms they're an adult.
    for cookie in [
        "age_verified",
        "accessAgeDisclaimerPH",
        "accessAgeDisclaimerUK",
        "accessPH",
    ] {
        client.set_cookie(
            &format!("{cookie}=1; Domain={cookie_domain}; Path=/"),
            &home_url,
        );
    }
    client.set_cookie(
        &format!("platform=pc; Domain={cookie_domain}; Path=/"),
        &home_url,
    );

    let page = client.page(&page_url).await?;
    let html = &page.html;
    if html.contains(r#"class="geoBlocked""#) || html.contains("unavailable in your country") {
        return Err(fail(platform, "this video isn't available in your country"));
    }

    let flashvars: Value = parse_flashvars(html).unwrap_or(Value::Null);
    let definitions = match flashvars["mediaDefinitions"].as_array() {
        Some(list) => list.clone(),
        None => parse_definitions(html).unwrap_or_default(),
    };

    let headers = vec![("Referer".to_owned(), home.clone())];
    let mut formats = Vec::new();
    let mut remote_tasks = Vec::new();
    for definition in definitions
        .iter()
        .filter(|d| matches!(d["format"].as_str(), Some("mp4" | "hls")))
    {
        let kind = definition["format"].as_str().unwrap_or_default();
        let Some(link) = text(definition, "/videoUrl").and_then(|u| home_url.join(&u).ok()) else {
            continue;
        };
        // Without a single numeric quality, the link either points straight at an
        // HLS master playlist or returns a JSON list of qualities.
        if number(definition, "/quality").is_some() {
            if let Some(f) = source_format(definition, &home_url) {
                formats.push(f);
            }
        } else {
            remote_tasks.push((kind.to_owned(), link));
        }
    }

    // Fetch all MP4 JSON lists and HLS master playlists concurrently so HLS-only
    // 1080p/4K qualities are never skipped when lower-res MP4s exist.
    let home_ref = &home;
    let headers_ref = &headers;
    let home_url_ref = &home_url;
    let resolved = join_all(remote_tasks.into_iter().map(|(kind, link)| async move {
        let mut found = Vec::new();
        if kind == "hls" && link.path().ends_with(".m3u8") {
            if let Ok(list) = hls::formats(client, link.as_str(), headers_ref).await {
                found.extend(list);
            }
        } else if let Ok(Value::Array(list)) = json(client, link.as_str(), home_ref).await {
            found.extend(list.iter().filter_map(|s| source_format(s, home_url_ref)));
        } else if kind == "hls"
            && let Ok(list) = hls::formats(client, link.as_str(), headers_ref).await
        {
            found.extend(list);
        }
        found
    }))
    .await;
    for list in resolved {
        formats.extend(list);
    }
    unique_ids(&mut formats);
    if formats.is_empty() {
        return Err(fail(
            platform,
            "no video found on the page (it may be removed, private or need a login)",
        ));
    }

    let duration = number(&flashvars, "/video_duration")
        .or_else(|| meta(html, "video:duration")?.parse().ok())
        .or_else(|| meta(html, "og:video:duration")?.parse().ok());
    let author = text(&flashvars, "/video_uploader")
        .or_else(|| text(&flashvars, "/author"))
        .or_else(|| meta(html, "author"));
    Ok(vec![Media {
        platform,
        kind: MediaKind::Video,
        id,
        title: text(&flashvars, "/video_title")
            .or_else(|| meta(html, "og:title"))
            .or_else(|| meta(html, "twitter:title")),
        author,
        thumbnail: text(&flashvars, "/image_url").or_else(|| meta(html, "og:image")),
        duration: duration.map(|s| s as f64),
        index: None,
        formats: with_referer(formats, &home),
        subtitles: Vec::new(),
    }])
}

fn preferred_host(url: &Url, platform: Platform) -> String {
    let default_host = match platform {
        Platform::Pornhub => "www.pornhub.com",
        Platform::YouPorn => "www.youporn.com",
        _ => "www.redtube.com",
    };
    let Some(host) = url.host_str().map(str::to_ascii_lowercase) else {
        return default_host.into();
    };
    // Preserve mirror domains (e.g. pornhub.org, pornhub.net, regional subdomains)
    // while normalizing mobile/embed hosts onto the same mirror.
    if let Some(rest) = host
        .strip_prefix("m.")
        .or_else(|| host.strip_prefix("embed."))
    {
        return format!("www.{rest}");
    }
    host
}

fn base_domain(host: &str) -> String {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.len() >= 2 {
        format!("{}.{}", parts[parts.len() - 2], parts[parts.len() - 1])
    } else {
        host.to_owned()
    }
}

fn parse_flashvars(html: &str) -> Option<Value> {
    FLASHVARS.find_iter(html).find_map(|m| {
        serde_json::Deserializer::from_str(&html[m.end()..])
            .into_iter::<Value>()
            .next()?
            .ok()
            .filter(Value::is_object)
    })
}

fn parse_definitions(html: &str) -> Option<Vec<Value>> {
    DEFINITIONS.find_iter(html).find_map(|m| {
        serde_json::Deserializer::from_str(&html[m.end()..])
            .into_iter::<Vec<Value>>()
            .next()?
            .ok()
    })
}

fn source_format(source: &Value, home: &Url) -> Option<Format> {
    let url = home.join(&text(source, "/videoUrl")?).ok()?;
    let height = dimension(source, "/quality");
    let id = height.map_or_else(|| "mp4".into(), |h| format!("{h}p"));
    let format = if source["format"] == "hls" || url.path().ends_with(".m3u8") {
        Format::hls(format!("hls-{id}"), url.as_str())
    } else {
        Format::mp4(id, url.as_str())
    };
    Some(Format {
        width: dimension(source, "/width"),
        height: dimension(source, "/height").or(height),
        ..format
    })
}

/// Pornhub: `view_video.php?viewkey=<id>` or `/embed/<id>`; YouPorn: `/watch/<id>/`;
/// RedTube: `/<id>` or `embed.redtube.com/?id=<id>`.
fn video_id(url: &Url, platform: Platform) -> Option<String> {
    let query = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let segment = |after: &[&str]| segment_after(url, after).map(str::to_owned);
    let found = match platform {
        Platform::Pornhub => query("viewkey").or_else(|| segment(&["embed", "shorties"])),
        Platform::YouPorn => segment(&["watch", "embed"]),
        _ => query("id").or_else(|| {
            url.path_segments()?
                .find(|s| !s.is_empty())
                .map(str::to_owned)
        }),
    };
    found.filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric()))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn finds_video_ids() {
        let id = |s: &str, p| video_id(&Url::parse(s).unwrap(), p);
        assert_eq!(
            id(
                "https://www.pornhub.com/view_video.php?viewkey=6a9c7dfdccea2&t=1",
                Platform::Pornhub
            )
            .as_deref(),
            Some("6a9c7dfdccea2")
        );
        assert_eq!(
            id("https://www.pornhub.com/embed/ph5a1", Platform::Pornhub).as_deref(),
            Some("ph5a1")
        );
        assert_eq!(
            id("https://www.pornhub.org/shorties/ph999", Platform::Pornhub).as_deref(),
            Some("ph999")
        );
        assert_eq!(
            preferred_host(
                &Url::parse("https://www.pornhub.org/view_video.php?viewkey=abc").unwrap(),
                Platform::Pornhub
            ),
            "www.pornhub.org"
        );
        assert_eq!(
            preferred_host(
                &Url::parse("https://embed.redtube.com/?id=42").unwrap(),
                Platform::RedTube
            ),
            "www.redtube.com"
        );
        let fv = parse_flashvars(
            r#"<script>var flashvars_123 = {"video_title":"a }; b","mediaDefinitions":[]}; var x = 1;</script>"#,
        )
        .unwrap();
        assert_eq!(fv["video_title"], "a }; b");
        assert_eq!(
            id(
                "https://www.youporn.com/watch/191017841/some-title/",
                Platform::YouPorn
            )
            .as_deref(),
            Some("191017841")
        );
        assert_eq!(
            id("https://www.redtube.com/191397851", Platform::RedTube).as_deref(),
            Some("191397851")
        );
        assert_eq!(
            id(
                "https://embed.redtube.com/?id=42&bgcolor=000",
                Platform::RedTube
            )
            .as_deref(),
            Some("42")
        );
    }

    #[test]
    fn reads_sources() {
        let home = Url::parse("https://www.redtube.com/").unwrap();
        let mp4 = source_format(
            &json!({"format": "mp4", "quality": "720", "videoUrl": "https://cdn/720P_4000K.mp4?x"}),
            &home,
        )
        .unwrap();
        assert_eq!((mp4.id.as_str(), mp4.height), ("720p", Some(720)));
        let hls = source_format(
            &json!({"format": "hls", "quality": "1080", "videoUrl": "/media/1080/master.m3u8"}),
            &home,
        )
        .unwrap();
        assert_eq!(hls.id, "hls-1080p");
        assert_eq!(hls.url, "https://www.redtube.com/media/1080/master.m3u8");
    }
}
