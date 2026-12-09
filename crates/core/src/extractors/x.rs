//! Uses X's public embed API first, falling back to the FxTwitter API when
//! syndication blocks datacenter IPs, hides sensitive/article posts, or fails.

use std::sync::LazyLock;

use regex::Regex;
use reqwest::header::USER_AGENT;
use reqwest::{StatusCode, Url};
use serde_json::Value;

use super::{dimension, number, segment_after, text, title_from_caption, unique_ids};
use crate::error::fail;
use crate::{Client, Format, Media, MediaKind, Platform, Result};

const SYNDICATION_API: &str = "https://cdn.syndication.twimg.com/tweet-result";
const FXTWITTER_API: &str = "https://api.fxtwitter.com/i/status";
const FXTWITTER_UA: &str = "rjs/0.1 (+https://github.com/dashaneka/rjs)";

static SIZE_IN_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/(\d+)x(\d+)/").unwrap());

pub(super) async fn extract(client: &Client, url: &Url) -> Result<Vec<Media>> {
    let id = segment_after(url, &["status", "statuses"])
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| fail(Platform::X, "couldn't find the post ID in this link"))?;

    let syndication = extract_syndication(client, id).await;
    match syndication {
        Ok(items) if !items.is_empty() => Ok(items),
        first => match extract_fxtwitter(client, id).await {
            Ok(items) if !items.is_empty() => Ok(items),
            Ok(_) => Ok(Vec::new()),
            Err(fx_err) => match first {
                Ok(_) => Ok(Vec::new()),
                Err(syn_err) => {
                    // Prefer the more specific deletion/visibility message when available.
                    if matches!(syn_err, crate::Error::Extract { .. }) {
                        Err(syn_err)
                    } else {
                        Err(fx_err)
                    }
                }
            },
        },
    }
}

async fn extract_syndication(client: &Client, id: &str) -> Result<Vec<Media>> {
    let token = syndication_token(id);
    let mut resp = None;
    for attempt in 0..3u32 {
        let result = client
            .http
            .get(SYNDICATION_API)
            .query(&[("id", id), ("token", &token), ("lang", "en")])
            .header(USER_AGENT, "Googlebot")
            .send()
            .await;
        match result {
            Ok(r) if r.status().is_server_error() && attempt < 2 => {
                tokio::time::sleep(std::time::Duration::from_millis(
                    200 * u64::from(attempt + 1),
                ))
                .await;
            }
            Ok(r) => {
                resp = Some(r);
                break;
            }
            Err(e) if attempt < 2 && (e.is_timeout() || e.is_connect()) => {
                tokio::time::sleep(std::time::Duration::from_millis(
                    200 * u64::from(attempt + 1),
                ))
                .await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    let resp = resp.expect("retry loop always yields a response or returns");
    if resp.status() == StatusCode::NOT_FOUND {
        return Err(fail(
            Platform::X,
            "post not found (it may be deleted or the link is wrong)",
        ));
    }
    if resp.status() == StatusCode::TOO_MANY_REQUESTS {
        return Err(fail(
            Platform::X,
            "X is limiting requests right now; try again in a few minutes",
        ));
    }
    let tweet: Value = resp.error_for_status()?.json().await?;
    if tweet["__typename"] == "TweetTombstone" {
        let tombstone = text(&tweet, "/tombstone/text/text")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let message = if tombstone.contains("deleted") {
            "this post was deleted by its author"
        } else if tombstone.contains("suspended") {
            "this account is suspended"
        } else {
            "this post can't be viewed without logging in (it may be age-restricted, private or deleted)"
        };
        return Err(fail(Platform::X, message));
    }

    let mut items = media_in(&tweet);
    if items.is_empty()
        && let Some(quoted) = tweet.get("quoted_tweet")
    {
        items = media_in(quoted);
    }

    let many = items.len() > 1;
    Ok(items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let is_photo = item["type"] == "photo";
            let formats = if is_photo {
                photo_format(item).into_iter().collect()
            } else {
                formats(item)
            };
            if formats.is_empty() {
                return None;
            }
            Some(Media {
                platform: Platform::X,
                kind: if is_photo {
                    MediaKind::Image
                } else {
                    MediaKind::Video
                },
                id: if many {
                    format!("{id}_{}", i + 1)
                } else {
                    id.to_owned()
                },
                title: title_from_caption(text(&tweet, "/text")),
                author: text(&tweet, "/user/screen_name"),
                thumbnail: text(item, "/media_url_https"),
                duration: number(item, "/video_info/duration_millis").map(|ms| ms as f64 / 1000.0),
                index: many.then_some(i + 1),
                formats,
                subtitles: Vec::new(),
            })
        })
        .collect())
}

async fn extract_fxtwitter(client: &Client, id: &str) -> Result<Vec<Media>> {
    let resp = client
        .http
        .get(format!("{FXTWITTER_API}/{id}"))
        .header(USER_AGENT, FXTWITTER_UA)
        .send()
        .await?;
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Err(fail(
            Platform::X,
            "post not found (it may be deleted or the link is wrong)",
        ));
    }
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(fail(
            Platform::X,
            "this post is from a private or protected account",
        ));
    }
    let body: Value = resp.error_for_status()?.json().await?;
    parse_fxtwitter(&body, id)
}

fn parse_fxtwitter(body: &Value, id: &str) -> Result<Vec<Media>> {
    let code = body["code"].as_u64().unwrap_or(200);
    if code == 404 {
        return Err(fail(
            Platform::X,
            "post not found (it may be deleted or the link is wrong)",
        ));
    }
    if code == 401 || code == 403 {
        return Err(fail(
            Platform::X,
            "this post is from a private or protected account",
        ));
    }
    let tweet = body
        .get("tweet")
        .filter(|v| v.is_object())
        .ok_or_else(|| fail(Platform::X, "couldn't read this post"))?;

    let author = text(tweet, "/author/screen_name");
    let title = title_from_caption(text(tweet, "/text").or_else(|| text(tweet, "/article/title")));

    let mut media = fxtwitter_media_in(tweet, id, title.clone(), author.clone());
    if media.is_empty()
        && let Some(quote) = tweet.get("quote").filter(|v| v.is_object())
    {
        media = fxtwitter_media_in(quote, id, title.clone(), author.clone());
    }
    if media.is_empty()
        && let Some(article) = tweet.get("article").filter(|v| v.is_object())
    {
        media = fxtwitter_article_media(article, id, title, author);
    }
    Ok(media)
}

fn fxtwitter_media_in(
    tweet: &Value,
    id: &str,
    title: Option<String>,
    author: Option<String>,
) -> Vec<Media> {
    let mut raw: Vec<&Value> = tweet
        .pointer("/media/all")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().collect())
        .unwrap_or_default();
    if raw.is_empty() {
        if let Some(photos) = tweet.pointer("/media/photos").and_then(Value::as_array) {
            raw.extend(photos.iter());
        }
        if let Some(videos) = tweet.pointer("/media/videos").and_then(Value::as_array) {
            raw.extend(videos.iter());
        }
    }
    raw.retain(|item| matches!(item["type"].as_str(), Some("photo" | "video" | "gif")));

    let many = raw.len() > 1;
    raw.into_iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let item_id = if many {
                format!("{id}_{}", i + 1)
            } else {
                id.to_owned()
            };
            match item["type"].as_str()? {
                "photo" => {
                    let format = fxtwitter_photo_format(item)?;
                    Some(Media {
                        platform: Platform::X,
                        kind: MediaKind::Image,
                        id: item_id,
                        title: title.clone(),
                        author: author.clone(),
                        thumbnail: text(item, "/url"),
                        duration: None,
                        index: many.then_some(i + 1),
                        formats: vec![format],
                        subtitles: Vec::new(),
                    })
                }
                "video" | "gif" => {
                    let formats = fxtwitter_video_formats(item);
                    if formats.is_empty() {
                        return None;
                    }
                    Some(Media {
                        platform: Platform::X,
                        kind: MediaKind::Video,
                        id: item_id,
                        title: title.clone(),
                        author: author.clone(),
                        thumbnail: text(item, "/thumbnail_url"),
                        duration: item["duration"].as_f64().filter(|d| *d > 0.0),
                        index: many.then_some(i + 1),
                        formats,
                        subtitles: Vec::new(),
                    })
                }
                _ => None,
            }
        })
        .collect()
}

fn fxtwitter_article_media(
    article: &Value,
    id: &str,
    title: Option<String>,
    author: Option<String>,
) -> Vec<Media> {
    let mut urls = Vec::new();
    if let Some(cover) = article
        .pointer("/cover_media/media_info/original_img_url")
        .and_then(Value::as_str)
    {
        urls.push((
            cover.to_owned(),
            dimension(article, "/cover_media/media_info/original_img_width"),
            dimension(article, "/cover_media/media_info/original_img_height"),
        ));
    }
    if let Some(entities) = article["media_entities"].as_array() {
        for entity in entities {
            if let Some(u) = entity
                .pointer("/media_info/original_img_url")
                .and_then(Value::as_str)
                && !urls.iter().any(|(existing, _, _)| existing == u)
            {
                urls.push((
                    u.to_owned(),
                    dimension(entity, "/media_info/original_img_width"),
                    dimension(entity, "/media_info/original_img_height"),
                ));
            }
        }
    }
    let many = urls.len() > 1;
    urls.into_iter()
        .enumerate()
        .map(|(i, (url, width, height))| Media {
            platform: Platform::X,
            kind: MediaKind::Image,
            id: if many {
                format!("{id}_{}", i + 1)
            } else {
                id.to_owned()
            },
            title: title.clone(),
            author: author.clone(),
            thumbnail: Some(url.clone()),
            duration: None,
            index: many.then_some(i + 1),
            formats: vec![Format {
                width,
                height,
                ..original_image_format(&url)
            }],
            subtitles: Vec::new(),
        })
        .collect()
}

fn fxtwitter_photo_format(photo: &Value) -> Option<Format> {
    let url = photo["url"].as_str()?;
    Some(Format {
        width: dimension(photo, "/width"),
        height: dimension(photo, "/height"),
        ..original_image_format(url)
    })
}

fn original_image_format(url: &str) -> Format {
    let base_no_query = url.split(['?', '#']).next().unwrap_or(url);
    if let Some((base, ext)) = base_no_query
        .rsplit_once('.')
        .filter(|(_, ext)| !ext.is_empty() && !ext.contains('/'))
    {
        let normalized_ext = if ext.eq_ignore_ascii_case("jpeg") {
            "jpg"
        } else {
            ext
        };
        let orig_url = if url.contains("pbs.twimg.com/") {
            format!("{base}?format={ext}&name=orig")
        } else {
            url.to_owned()
        };
        return Format {
            ext: normalized_ext.to_ascii_lowercase(),
            ..Format::image("orig", orig_url)
        };
    }
    Format::image("orig", url)
}

fn fxtwitter_video_formats(video: &Value) -> Vec<Format> {
    let has_audio = video["type"] != "gif";
    let fallback_w = dimension(video, "/width");
    let fallback_h = dimension(video, "/height");
    let mut mp4s = Vec::new();
    let mut hls = Vec::new();

    if let Some(list) = video["formats"].as_array() {
        for f in list {
            let Some(url) = f["url"].as_str() else {
                continue;
            };
            let container = f["container"].as_str().unwrap_or("");
            let size_in_url = SIZE_IN_URL.captures(url);
            let side = |i| size_in_url.as_ref()?.get(i)?.as_str().parse().ok();
            let width = dimension(f, "/width").or_else(|| side(1)).or(fallback_w);
            let height = dimension(f, "/height").or_else(|| side(2)).or(fallback_h);
            let bitrate = number(f, "/bitrate");
            let size = number(f, "/size");
            let codec = text(f, "/codec");
            if container == "m3u8" || url.contains(".m3u8") {
                hls.push(Format {
                    width,
                    height,
                    bitrate,
                    size,
                    has_audio,
                    codec,
                    ..Format::hls("hls", url)
                });
            } else if container.is_empty() || container == "mp4" {
                let id = match height {
                    Some(h) => format!("{h}p"),
                    None => format!("mp4-{}", bitrate.unwrap_or(0) / 1000),
                };
                mp4s.push(Format {
                    width,
                    height,
                    bitrate,
                    size,
                    has_audio,
                    codec,
                    ..Format::mp4(id, url)
                });
            }
        }
    }

    if !mp4s.is_empty() {
        unique_ids(&mut mp4s);
        return mp4s;
    }
    if let Some(url) = video["url"].as_str() {
        if url.contains(".m3u8") {
            hls.push(Format {
                width: fallback_w,
                height: fallback_h,
                has_audio,
                ..Format::hls("hls", url)
            });
        } else {
            let id = match fallback_h {
                Some(h) => format!("{h}p"),
                None => "mp4".into(),
            };
            return vec![Format {
                width: fallback_w,
                height: fallback_h,
                size: number(video, "/filesize"),
                has_audio,
                ..Format::mp4(id, url)
            }];
        }
    }
    unique_ids(&mut hls);
    hls
}

/// Photos and videos attached directly, or a video inside a card (the preview box used by ads and links).
fn media_in(tweet: &Value) -> Vec<Value> {
    let wanted = |m: &&Value| {
        ["video", "animated_gif", "photo"]
            .iter()
            .any(|t| m["type"] == *t)
    };

    let direct: Vec<Value> = tweet["mediaDetails"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(wanted)
        .cloned()
        .collect();
    if !direct.is_empty() {
        return direct;
    }

    let Some(card) = tweet
        .pointer("/card/binding_values/unified_card/string_value")
        .and_then(Value::as_str)
        .and_then(|s| serde_json::from_str::<Value>(s).ok())
    else {
        return Vec::new();
    };
    card["media_entities"]
        .as_object()
        .into_iter()
        .flat_map(|entities| entities.values())
        .filter(wanted)
        .cloned()
        .collect()
}

/// Photo URLs look like `https://pbs.twimg.com/media/<name>.jpg`; `name=orig` asks for the uploaded original.
fn photo_format(photo: &Value) -> Option<Format> {
    let mut url = Url::parse(photo["media_url_https"].as_str()?).ok()?;
    let path = url.path();
    let (base, ext) = path.rsplit_once('.')?;
    let base = base.to_owned();
    let ext = ext.to_owned();
    if ext.is_empty() || ext.contains('/') {
        return None;
    }
    url.set_path(&base);
    url.set_query(None);
    url.query_pairs_mut()
        .append_pair("format", &ext)
        .append_pair("name", "orig");
    Some(Format {
        ext: if ext == "jpeg" { "jpg".into() } else { ext },
        width: dimension(photo, "/original_info/width"),
        height: dimension(photo, "/original_info/height"),
        ..Format::image("orig", url.to_string())
    })
}

fn formats(video: &Value) -> Vec<Format> {
    let has_audio = video["type"] != "animated_gif";
    let variants = video
        .pointer("/video_info/variants")
        .and_then(Value::as_array);
    let mut mp4s: Vec<Format> = variants
        .into_iter()
        .flatten()
        .filter(|v| v["content_type"] == "video/mp4")
        .filter_map(|v| {
            let url = v["url"].as_str()?;
            let size = SIZE_IN_URL.captures(url);
            let side = |i| size.as_ref()?.get(i)?.as_str().parse().ok();
            let (width, height) = (side(1), side(2));
            let bitrate = number(v, "/bitrate");
            Some(Format {
                width,
                height,
                bitrate,
                has_audio,
                ..Format::mp4(
                    match height {
                        Some(h) => format!("{h}p"),
                        None => format!("mp4-{}", bitrate.unwrap_or(0) / 1000),
                    },
                    url,
                )
            })
        })
        .map(|mut f| {
            if f.width.is_none() {
                f.width = dimension(video, "/original_info/width");
                f.height = dimension(video, "/original_info/height");
            }
            f
        })
        .collect();
    if !mp4s.is_empty() {
        unique_ids(&mut mp4s);
        return mp4s;
    }
    let mut hls: Vec<Format> = variants
        .into_iter()
        .flatten()
        .filter(|v| v["content_type"] == "application/x-mpegURL")
        .filter_map(|v| {
            let url = v["url"].as_str()?;
            Some(Format {
                width: dimension(video, "/original_info/width"),
                height: dimension(video, "/original_info/height"),
                has_audio,
                ..Format::hls("hls", url)
            })
        })
        .collect();
    unique_ids(&mut hls);
    hls
}

/// Official embed token formula used by X's widgets.js: `((id / 1e15) * PI)` in base-36,
/// stripping `'0'` and `'.'`.
fn syndication_token(id: &str) -> String {
    let Ok(n) = id.parse::<f64>() else {
        return "1".into();
    };
    let val = (n / 1e15) * std::f64::consts::PI;
    let int_part = val.trunc() as u64;
    let mut frac = val.fract();
    let mut out = String::new();
    let mut digits = Vec::new();
    let mut rem = int_part;
    while rem > 0 {
        digits.push(char::from_digit((rem % 36) as u32, 36).unwrap());
        rem /= 36;
    }
    for d in digits.into_iter().rev() {
        if d != '0' {
            out.push(d);
        }
    }
    for _ in 0..10 {
        frac *= 36.0;
        let d = (frac.trunc() as u32).min(35);
        frac -= f64::from(d);
        let ch = char::from_digit(d, 36).unwrap();
        if ch != '0' {
            out.push(ch);
        }
    }
    if out.is_empty() { "1".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(s: &str) -> Option<String> {
        segment_after(&Url::parse(s).unwrap(), &["status", "statuses"]).map(str::to_owned)
    }

    #[test]
    fn finds_post_id() {
        assert_eq!(
            id("https://x.com/user/status/123?s=20").as_deref(),
            Some("123")
        );
        assert_eq!(
            id("https://twitter.com/i/web/status/456").as_deref(),
            Some("456")
        );
        assert_eq!(id("https://x.com/user").as_deref(), None);
    }

    #[test]
    fn photo_query_does_not_become_part_of_extension() {
        let photo = serde_json::json!({"media_url_https": "https://pbs.twimg.com/media/photo.jpg?name=small"});
        let format = photo_format(&photo).unwrap();
        assert_eq!(format.ext, "jpg");
        assert_eq!(
            format.url,
            "https://pbs.twimg.com/media/photo?format=jpg&name=orig"
        );
    }

    #[test]
    fn reads_original_photo() {
        let photo = serde_json::json!({
            "type": "photo",
            "media_url_https": "https://pbs.twimg.com/media/CGMNYZvW0AIVoom.png",
            "original_info": { "width": 480, "height": 758 }
        });
        let f = photo_format(&photo).unwrap();
        assert_eq!(
            f.url,
            "https://pbs.twimg.com/media/CGMNYZvW0AIVoom?format=png&name=orig"
        );
        assert_eq!(
            (f.ext.as_str(), f.width, f.has_video),
            ("png", Some(480), false)
        );
    }

    #[test]
    fn reads_variants() {
        let video: Value = serde_json::json!({
            "type": "video",
            "video_info": { "variants": [
                { "content_type": "application/x-mpegURL", "url": "https://v/pl.m3u8" },
                { "content_type": "video/mp4", "bitrate": 832000, "url": "https://v/vid/540x540/a.mp4" },
                { "content_type": "video/mp4", "bitrate": 1200000, "url": "https://v/vid/540x540/b.mp4" },
            ]}
        });
        let f = formats(&video);
        assert_eq!(f.len(), 2);
        assert_eq!(
            (f[0].width, f[0].height, f[0].id.as_str()),
            (Some(540), Some(540), "540p")
        );
        assert_eq!(f[1].id, "540p-1200k");
    }

    #[test]
    fn parses_fxtwitter_photos_and_videos() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "hello world",
                "author": { "screen_name": "alice" },
                "media": {
                    "all": [
                        {
                            "type": "photo",
                            "url": "https://pbs.twimg.com/media/Abc123.jpg?name=orig",
                            "width": 1200,
                            "height": 900
                        },
                        {
                            "type": "video",
                            "url": "https://video.twimg.com/ext_tw_video/1/vid/1280x720/hi.mp4",
                            "width": 1280,
                            "height": 720,
                            "duration": 12.5,
                            "formats": [
                                {
                                    "container": "mp4",
                                    "codec": "h264",
                                    "bitrate": 832000,
                                    "width": 640,
                                    "height": 360,
                                    "url": "https://video.twimg.com/ext_tw_video/1/vid/640x360/lo.mp4"
                                },
                                {
                                    "container": "mp4",
                                    "codec": "h264",
                                    "bitrate": 2176000,
                                    "width": 1280,
                                    "height": 720,
                                    "url": "https://video.twimg.com/ext_tw_video/1/vid/1280x720/hi.mp4"
                                }
                            ]
                        }
                    ]
                }
            }
        });
        let items = parse_fxtwitter(&payload, "999").unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].kind, MediaKind::Image);
        assert_eq!(
            items[0].formats[0].url,
            "https://pbs.twimg.com/media/Abc123?format=jpg&name=orig"
        );
        assert_eq!(items[1].kind, MediaKind::Video);
        assert_eq!(items[1].formats.len(), 2);
        assert_eq!(items[1].formats[1].height, Some(720));
    }

    #[test]
    fn parses_fxtwitter_article_cover() {
        let payload = serde_json::json!({
            "code": 200,
            "tweet": {
                "text": "",
                "author": { "screen_name": "writer" },
                "media": {},
                "article": {
                    "title": "Deep dive",
                    "cover_media": {
                        "media_info": {
                            "original_img_url": "https://pbs.twimg.com/media/CoverImg.png",
                            "original_img_width": 1600,
                            "original_img_height": 900
                        }
                    },
                    "media_entities": []
                }
            }
        });
        let items = parse_fxtwitter(&payload, "555").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, MediaKind::Image);
        assert_eq!(items[0].title.as_deref(), Some("Deep dive"));
        assert_eq!(
            items[0].formats[0].url,
            "https://pbs.twimg.com/media/CoverImg?format=png&name=orig"
        );
    }

    #[test]
    fn computes_nonempty_syndication_token() {
        let tok = syndication_token("2128114750601252992");
        assert!(!tok.is_empty());
        assert!(!tok.contains('0'));
        assert!(!tok.contains('.'));
    }
}
