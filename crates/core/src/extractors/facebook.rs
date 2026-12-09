//! Reads video and photo links from the JSON Facebook embeds in its video, reel, and photo pages,
//! falling back to Facebook's public embed plugins when datacenter IPs hit a login redirect on public posts.

use std::sync::LazyLock;

use regex::Regex;
use reqwest::Url;
use reqwest::header::ACCEPT;
use serde_json::Value;

use super::{dimension, meta, segment_after, unescape_html};
use crate::error::fail;
use crate::{Client, Format, Media, MediaKind, Platform, Result};

/// Keys that mark a video object, in the page layouts Facebook uses.
const URL_KEYS: [(&str, &str); 4] = [
    ("browser_native_sd_url", "browser_native_hd_url"),
    ("playable_url", "playable_url_quality_hd"),
    ("sd_src_no_ratelimit", "hd_src_no_ratelimit"),
    ("sd_src", "hd_src"),
];

static EMBED_IMG_SRC: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<img\b[^>]*\bsrc="([^"]+)""#).unwrap());
static EMBED_POST_LINK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"href="(https://www\.facebook\.com/[^"]*/(?:posts|videos|reel|photos)/[^"]+)""#)
        .unwrap()
});
static PHOTO_OBJ_KEYS: [&str; 2] = ["viewer_image", "photo_image"];

pub(super) async fn extract(client: &Client, url: &Url) -> Result<Vec<Media>> {
    // Share links (fb.watch, /share/v/..., /share/r/..., /share/p/...) redirect to the real page.
    let page = client.page(url.as_str()).await?;
    if !is_login_gate(&page.url) {
        let items = extract_from_page(&page.html, &page.url);
        if !items.is_empty() {
            return Ok(items);
        }
    }

    if is_story_redirect(url, &page.url) {
        return Err(fail(
            Platform::Facebook,
            "Facebook stories can only be viewed after logging in",
        ));
    }

    // Cloud/datacenter IPs often get redirected to `/login.php?next=<public_post>`.
    // Facebook's official public embed plugins render public posts without cookies.
    let target = unwrap_login_next(&page.url).unwrap_or_else(|| {
        if is_login_gate(&page.url) {
            url.clone()
        } else {
            page.url.clone()
        }
    });
    if let Some(items) = extract_via_public_embed(client, &target).await
        && !items.is_empty()
    {
        return Ok(items);
    }

    if is_login_gate(&page.url) {
        return Err(fail(
            Platform::Facebook,
            "this post can only be viewed after logging in (it may be private or restricted)",
        ));
    }

    Err(fail(
        Platform::Facebook,
        "no video or photo found (it may be private or need a login)",
    ))
}

async fn extract_via_public_embed(client: &Client, target: &Url) -> Option<Vec<Media>> {
    let clean = strip_tracking(target);
    let post_embed = fetch_embed(client, "post.php", &clean).await.ok();
    if let Some(ref html) = post_embed {
        // Sometimes the embed reveals a canonical `/<user>/posts/<id>` URL that serves full resolution.
        if let Some(canonical) = canonical_post_url(html)
            && canonical != clean
            && let Ok(canon_page) = client.page(canonical.as_str()).await
            && !is_login_gate(&canon_page.url)
        {
            let full = extract_from_page(&canon_page.html, &canon_page.url);
            if !full.is_empty() {
                return Some(full);
            }
        }
        let items = extract_from_embed_html(html, &clean);
        if !items.is_empty() {
            return Some(items);
        }
    }

    if let Ok(video_html) = fetch_embed(client, "video.php", &clean).await {
        let items = extract_from_page(&video_html, &clean);
        if !items.is_empty() {
            return Some(items);
        }
        let embed_items = extract_from_embed_html(&video_html, &clean);
        if !embed_items.is_empty() {
            return Some(embed_items);
        }
    }

    None
}

async fn fetch_embed(client: &Client, plugin: &str, target: &Url) -> Result<String> {
    let mut embed_url =
        Url::parse(&format!("https://www.facebook.com/plugins/{plugin}")).expect("valid embed URL");
    embed_url
        .query_pairs_mut()
        .append_pair("href", target.as_str())
        .append_pair("show_text", "true")
        .append_pair("width", "750");
    let resp = client
        .http_for(embed_url.as_str())
        .get(embed_url)
        .header(
            ACCEPT,
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
        )
        .header("Sec-Fetch-Dest", "iframe")
        .header("Sec-Fetch-Mode", "navigate")
        .header("Sec-Fetch-Site", "cross-site")
        .send()
        .await?
        .error_for_status()?;
    Ok(resp.text().await?)
}

fn extract_from_page(html: &str, url: &Url) -> Vec<Media> {
    let (title, author) = meta(html, "og:title")
        .map(|t| split_title(&t))
        .unwrap_or_default();

    let wanted = video_id(url);
    let videos = video_objects(html);
    if let Some(video) = select_video(&videos, wanted.as_deref()) {
        let formats = video_formats_from_object(video);
        if !formats.is_empty() {
            return vec![Media {
                platform: Platform::Facebook,
                kind: MediaKind::Video,
                id: video["id"]
                    .as_str()
                    .map(str::to_owned)
                    .or(wanted)
                    .unwrap_or_else(|| "video".into()),
                title,
                author,
                thumbnail: None,
                duration: None,
                index: None,
                formats,
                subtitles: Vec::new(),
            }];
        }
    }

    let progressive = progressive_formats(html);
    if !progressive.is_empty() {
        return vec![Media {
            platform: Platform::Facebook,
            kind: MediaKind::Video,
            id: wanted.unwrap_or_else(|| "video".into()),
            title,
            author,
            thumbnail: None,
            duration: None,
            index: None,
            formats: progressive,
            subtitles: Vec::new(),
        }];
    }

    if let Some(og_video) = meta(html, "og:video:secure_url")
        .or_else(|| meta(html, "og:video:url"))
        .or_else(|| meta(html, "og:video"))
        .filter(|u| u.starts_with("http"))
    {
        return vec![Media {
            platform: Platform::Facebook,
            kind: MediaKind::Video,
            id: wanted.unwrap_or_else(|| "video".into()),
            title,
            author,
            thumbnail: None,
            duration: None,
            index: None,
            formats: vec![Format::mp4("video", og_video)],
            subtitles: Vec::new(),
        }];
    }

    photo_media(html, url, title, author)
}

fn select_video<'a>(videos: &'a [Value], wanted: Option<&str>) -> Option<&'a Value> {
    match wanted {
        Some(id) => videos.iter().find(|v| v["id"].as_str() == Some(id)),
        None => videos.first(),
    }
}

fn extract_from_embed_html(html: &str, url: &Url) -> Vec<Media> {
    let from_json = extract_from_page(html, url);
    if !from_json.is_empty() {
        return from_json;
    }

    let mut imgs: Vec<String> = Vec::new();
    for cap in EMBED_IMG_SRC.captures_iter(html) {
        let src = unescape_html(&cap[1]);
        if is_embed_post_image(&src) && !imgs.contains(&src) {
            imgs.push(src);
        }
    }
    if imgs.is_empty() {
        return Vec::new();
    }
    let id = post_id(url).unwrap_or_else(|| "photo".into());
    let many = imgs.len() > 1;
    imgs.into_iter()
        .take(20)
        .enumerate()
        .map(|(i, img_url)| Media {
            platform: Platform::Facebook,
            kind: MediaKind::Image,
            id: if many {
                format!("{id}_{}", i + 1)
            } else {
                id.clone()
            },
            title: None,
            author: None,
            thumbnail: Some(img_url.clone()),
            duration: None,
            index: many.then_some(i + 1),
            formats: vec![Format::image("orig", img_url)],
            subtitles: Vec::new(),
        })
        .collect()
}

fn canonical_post_url(embed_html: &str) -> Option<Url> {
    let raw = EMBED_POST_LINK
        .captures(embed_html)
        .map(|c| unescape_html(&c[1]))?;
    let mut parsed = Url::parse(&raw).ok()?;
    parsed.set_query(None);
    parsed.set_fragment(None);
    Some(parsed)
}

fn unwrap_login_next(url: &Url) -> Option<Url> {
    if !is_login_gate(url) {
        return None;
    }
    let next = url
        .query_pairs()
        .find(|(k, _)| k == "next")
        .map(|(_, v)| v.into_owned())?;
    Url::parse(&next).ok()
}

fn strip_tracking(url: &Url) -> Url {
    let mut cleaned = url.clone();
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(k, _)| !matches!(k.as_ref(), "rdid" | "share_url" | "ref" | "mibextid"))
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    if kept.is_empty() {
        cleaned.set_query(None);
    } else {
        let mut pairs = cleaned.query_pairs_mut();
        pairs.clear();
        for (k, v) in kept {
            pairs.append_pair(&k, &v);
        }
    }
    cleaned
}

fn is_login_gate(url: &Url) -> bool {
    let path = url.path();
    path.starts_with("/login") || path.starts_with("/checkpoint")
}

fn is_story_redirect(original: &Url, final_url: &Url) -> bool {
    if original.path().contains("/stories/") || final_url.path().contains("/stories/") {
        return true;
    }
    final_url
        .query_pairs()
        .any(|(k, v)| k == "next" && v.contains("/stories/"))
}

fn video_formats_from_object(video: &Value) -> Vec<Format> {
    let mut formats = Vec::new();
    for (sd, hd) in URL_KEYS {
        for (name, key) in [("sd", sd), ("hd", hd)] {
            if let Some(url) = video[key].as_str().filter(|u| !u.is_empty()) {
                formats.push(Format::mp4(name, url));
            }
        }
        if !formats.is_empty() {
            break;
        }
    }
    formats
}

/// Extracts modern Facebook `progressive_url` objects (`videoDeliveryResponseFragment`).
fn progressive_formats(html: &str) -> Vec<Format> {
    let mut sd = Vec::new();
    let mut hd = Vec::new();
    let mut seen = Vec::new();
    for (pos, _) in html.match_indices("\"progressive_url\":") {
        let Some(obj) = enclosing_object(html, pos, "progressive_url") else {
            continue;
        };
        let Some(url) = obj["progressive_url"]
            .as_str()
            .filter(|u| u.starts_with("http"))
        else {
            continue;
        };
        if seen.iter().any(|u: &String| u == url) {
            continue;
        }
        seen.push(url.to_owned());
        let quality = obj
            .pointer("/metadata/quality")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let format = Format {
            width: dimension(&obj, "/width"),
            height: dimension(&obj, "/height"),
            ..Format::mp4(if quality == "HD" { "hd" } else { "sd" }, url)
        };
        if quality == "HD" {
            hd.push(format);
        } else {
            sd.push(format);
        }
    }
    // Put SD before HD so higher quality wins ties in both `rjs-core` and bots.
    sd.extend(hd);
    sd
}

/// Parses the JSON object value immediately following `"<key>":` in Facebook's Relay payloads.
fn value_object_after(html: &str, key_end: usize) -> Option<Value> {
    let rest = html.get(key_end..)?.trim_start();
    if !rest.starts_with('{') {
        return None;
    }
    serde_json::Deserializer::from_str(rest)
        .into_iter::<Value>()
        .next()
        .and_then(std::result::Result::ok)
}

fn photo_media(html: &str, url: &Url, title: Option<String>, author: Option<String>) -> Vec<Media> {
    let mut candidates: Vec<(String, Option<u32>, Option<u32>)> = Vec::new();
    for key in PHOTO_OBJ_KEYS {
        let needle = format!("\"{key}\":");
        for (pos, _) in html.match_indices(&needle) {
            let Some(img) = value_object_after(html, pos + needle.len()) else {
                continue;
            };
            if let Some(uri) = img["uri"].as_str().filter(|u| is_content_image(u))
                && !candidates.iter().any(|(u, _, _)| u == uri)
            {
                candidates.push((
                    uri.to_owned(),
                    dimension(&img, "/width"),
                    dimension(&img, "/height"),
                ));
            }
        }
        if !candidates.is_empty() {
            break;
        }
    }
    if candidates.is_empty()
        && let Some(og) = meta(html, "og:image").filter(|u| is_content_image(u))
    {
        candidates.push((og, None, None));
    }
    if candidates.is_empty() {
        return Vec::new();
    }
    let id = post_id(url).unwrap_or_else(|| "photo".into());
    let many = candidates.len() > 1;
    candidates
        .into_iter()
        .take(20)
        .enumerate()
        .map(|(i, (img_url, width, height))| Media {
            platform: Platform::Facebook,
            kind: MediaKind::Image,
            id: if many {
                format!("{id}_{}", i + 1)
            } else {
                id.clone()
            },
            title: title.clone(),
            author: author.clone(),
            thumbnail: Some(img_url.clone()),
            duration: None,
            index: many.then_some(i + 1),
            formats: vec![Format {
                width,
                height,
                ..Format::image("orig", img_url)
            }],
            subtitles: Vec::new(),
        })
        .collect()
}

fn is_content_image(url: &str) -> bool {
    if !url.starts_with("http") {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    if lower.contains("rsrc.php")
        || lower.contains("static.xx.fbcdn.net")
        || lower.contains("fb_icon")
        || lower.contains("facebook.com/images/")
    {
        return false;
    }
    lower.contains("fbcdn.net") || lower.contains("fbsbx.com")
}

fn is_embed_post_image(url: &str) -> bool {
    if !is_content_image(url) {
        return false;
    }
    let lower = url.to_ascii_lowercase();
    // Skip tiny author profile avatars in embed headers (`t39.30808-1` / `s50x50`).
    !lower.contains("_s50x50_")
        && !lower.contains("_s40x40_")
        && !lower.contains("_p50x50_")
        && !lower.contains("/t39.30808-1/")
        && !lower.contains("/t1.30497-1/")
}

fn post_id(url: &Url) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| matches!(k.as_ref(), "fbid" | "story_fbid"))
        .map(|(_, v)| v.into_owned())
        .or_else(|| segment_after(url, &["photos", "posts"]).map(str::to_owned))
        .filter(|id| !id.is_empty())
}

fn video_id(url: &Url) -> Option<String> {
    let from_query = url
        .query_pairs()
        .find(|(k, _)| k == "v")
        .map(|(_, v)| v.into_owned());
    from_query
        .or_else(|| segment_after(url, &["videos", "reel"]).map(str::to_owned))
        .filter(|id| id.bytes().all(|b| b.is_ascii_digit()))
}

/// Finds every JSON object in the page that holds video links. The page also embeds
/// other suggested videos, so callers pick the one matching the requested ID.
fn video_objects(html: &str) -> Vec<Value> {
    let mut found: Vec<Value> = Vec::new();
    for (sd_key, _) in URL_KEYS {
        let needle = format!("\"{sd_key}\":");
        for (pos, _) in html.match_indices(&needle) {
            if let Some(obj) = enclosing_object(html, pos, sd_key)
                && !obj["id"]
                    .as_str()
                    .is_some_and(|id| found.iter().any(|f| f["id"].as_str() == Some(id)))
            {
                found.push(obj);
            }
        }
    }
    found
}

/// Walks back from `pos` to the `{` that opens the object containing `key`.
fn enclosing_object(html: &str, pos: usize, key: &str) -> Option<Value> {
    let mut end = pos;
    for _ in 0..512 {
        let start = html[..end].rfind('{')?;
        let parsed = serde_json::Deserializer::from_str(&html[start..])
            .into_iter::<Value>()
            .next();
        if let Some(Ok(obj)) = parsed
            && obj.get(key).is_some()
        {
            return Some(obj);
        }
        end = start;
    }
    None
}

/// Page titles look like `2.8M views · 1.2K reactions | <title> | <page name>`.
fn split_title(full: &str) -> (Option<String>, Option<String>) {
    let parts: Vec<&str> = full.split(" | ").map(str::trim).collect();
    let (title, author) = match parts.as_slice() {
        [_stats, middle @ .., page] if !middle.is_empty() => (middle.join(" | "), Some(*page)),
        [only] => (only.to_string(), None),
        [title, page] => (title.to_string(), Some(*page)),
        _ => (String::new(), None),
    };
    let author = author.filter(|a| *a != "Facebook").map(str::to_owned);
    let title = Some(title).filter(|t| !t.is_empty() && t != "Facebook");
    (title, author)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_video_id() {
        let id = |s: &str| video_id(&Url::parse(s).unwrap());
        assert_eq!(
            id("https://www.facebook.com/watch/?v=101").as_deref(),
            Some("101")
        );
        assert_eq!(
            id("https://www.facebook.com/page/videos/202/").as_deref(),
            Some("202")
        );
        assert_eq!(
            id("https://www.facebook.com/reel/303").as_deref(),
            Some("303")
        );
        assert_eq!(id("https://www.facebook.com/page").as_deref(), None);
    }

    #[test]
    fn cleans_page_title() {
        let raw = "9.8K views &#xb7; 342 reactions | Let the &#x201c;Slapathon&#x201d; begin &amp; go | Beast Camp";
        let (title, author) = split_title(&unescape_html(raw));
        assert_eq!(
            title.as_deref(),
            Some("Let the \u{201c}Slapathon\u{201d} begin & go")
        );
        assert_eq!(author.as_deref(), Some("Beast Camp"));

        let (title, author) = split_title("1K views · 5 reactions | How to share | Facebook");
        assert_eq!((title.as_deref(), author), (Some("How to share"), None));
    }

    #[test]
    fn does_not_select_suggested_video_for_known_id() {
        let videos = video_objects(
            r#"<script>{"videos":[{"id":"2","playable_url":"https://v/2"}]}</script>"#,
        );
        assert!(select_video(&videos, Some("1")).is_none());
        assert!(select_video(&videos, None).is_some());
    }

    #[test]
    fn retains_distinct_videos_without_ids() {
        let videos = video_objects(
            r#"<script>{"videos":[{"playable_url":"https://v/1"},{"playable_url":"https://v/2"}]}</script>"#,
        );
        assert_eq!(videos.len(), 2);
    }

    #[test]
    fn finds_objects_in_page() {
        let html = r#"<script>{"a":{"x":{"y":1},"browser_native_sd_url":"https:\/\/v\/sd1","browser_native_hd_url":"https:\/\/v\/hd1","id":"1"}}</script>
            <script>{"b":[{"browser_native_sd_url":"https:\/\/v\/sd2","browser_native_hd_url":null,"id":"2"}]}</script>"#;
        let objs = video_objects(html);
        assert_eq!(objs.len(), 2);
        assert_eq!(objs[0]["browser_native_hd_url"], "https://v/hd1");
        assert_eq!(objs[1]["id"], "2");
    }

    #[test]
    fn detects_story_login_redirect() {
        let orig = Url::parse("https://www.facebook.com/share/19ak3QAGb4/").unwrap();
        let redir = Url::parse(
            "https://www.facebook.com/login.php?next=https%3A%2F%2Fwww.facebook.com%2Fstories%2F123%2Fabc%2F",
        )
        .unwrap();
        assert!(is_login_gate(&redir));
        assert!(is_story_redirect(&orig, &redir));
    }

    #[test]
    fn extracts_progressive_urls_and_deep_viewer_images() {
        let html = r#"<script>{"progressive_urls":[{"progressive_url":"https:\/\/video.fbcdn.net\/sd.mp4","metadata":{"quality":"SD"}},{"progressive_url":"https:\/\/video.fbcdn.net\/hd.mp4","metadata":{"quality":"HD"}}]}</script>"#;
        let formats = progressive_formats(html);
        assert_eq!(formats.len(), 2);
        assert_eq!(formats[0].id, "sd");
        assert_eq!(formats[1].id, "hd");

        // Deeply nested Relay payload where walking backwards would fail.
        let deep = format!(
            "{}\"viewer_image\":{{\"height\":4032,\"width\":3024,\"uri\":\"https:\\/\\/scontent.xx.fbcdn.net\\/v\\/t51.82787-15\\/pic1.jpg\"}}}}",
            "{\"x\":".repeat(100)
        );
        let url =
            Url::parse("https://www.facebook.com/story.php?story_fbid=122291&id=6155").unwrap();
        let photos = photo_media(&deep, &url, None, None);
        assert_eq!(photos.len(), 1);
        assert_eq!(photos[0].kind, MediaKind::Image);
        assert_eq!(photos[0].formats[0].width, Some(3024));
        assert_eq!(photos[0].formats[0].height, Some(4032));
    }

    #[test]
    fn extracts_public_embed_images_and_skips_avatars() {
        let embed = r#"
            <a href="https://www.facebook.com/alice/posts/999?ref=embed_post">post</a>
            <img src="https://scontent.xx.fbcdn.net/v/t39.30808-1/avatar.jpg?stp=cp0_dst-jpg_s50x50_tt6" />
            <img class="scaledImageFitWidth img" src="https://scontent.xx.fbcdn.net/v/t51.82787-15/1_n.jpg?stp=dst-jpg_p394x394&amp;oh=1" />
            <img class="scaledImageFitWidth img" src="https://scontent.xx.fbcdn.net/v/t51.82787-15/2_n.jpg?stp=dst-jpg_s350x350&amp;oh=2" />
        "#;
        assert_eq!(
            canonical_post_url(embed).unwrap().as_str(),
            "https://www.facebook.com/alice/posts/999"
        );
        let url = Url::parse("https://www.facebook.com/story.php?story_fbid=999&id=1").unwrap();
        let items = extract_from_embed_html(embed, &url);
        assert_eq!(items.len(), 2);
        assert!(
            items[0].formats[0]
                .url
                .contains("1_n.jpg?stp=dst-jpg_p394x394&oh=1")
        );
    }
}
