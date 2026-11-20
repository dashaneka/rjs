mod telegram;
mod webhook;

use std::collections::HashSet;
use std::future::IntoFuture;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use reqwest::Url;
use rjs_core::{Client, DownloadOptions, NoProgress, Platform, Selection};
use telegram::{MAX_FILE_BYTES, Message, Telegram};

const HELP: &str = "Hey! Send me a post link 🌷\nI'll bring back the photos and videos as files.\n\nYouTube · TikTok · Instagram · Facebook · X · Pinterest\nUp to 3 links at once · files under 50 MB\n\n/id — your ID\n/help — a little help";

struct Config {
    token: String,
    allowed_users: HashSet<u64>,
    cookies_file: Option<PathBuf>,
    format: Option<String>,
    webhook_url: String,
    webhook_secret: String,
    port: u16,
}

fn optional_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn allowed_users(value: &str) -> Result<HashSet<u64>, String> {
    value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(|s| {
        s.parse::<u64>().ok().filter(|&id| id > 0).ok_or_else(|| "TELEGRAM_ALLOWED_USERS must contain positive numeric user IDs separated by commas".into())
    }).collect()
}

fn public_webhook_url(value: &str) -> Result<String, String> {
    let mut url = Url::parse(value).map_err(|_| "WEBHOOK_URL must be a public HTTPS URL")?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url
            .port()
            .is_some_and(|port| ![443, 80, 88, 8443].contains(&port))
    {
        return Err(
            "WEBHOOK_URL must be HTTPS, without credentials, query parameters, or fragments".into(),
        );
    }
    if url.path() == "/" {
        url.set_path("/telegram/webhook");
    }
    if url.path() != "/telegram/webhook" {
        return Err(
            "WEBHOOK_URL must end in /telegram/webhook (or be your site's base URL)".into(),
        );
    }
    Ok(url.into())
}

fn valid_secret(secret: &str) -> bool {
    (1..=256).contains(&secret.len())
        && secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

impl Config {
    fn load() -> Result<Self, String> {
        let token = optional_env("TELEGRAM_BOT_TOKEN")
            .ok_or("Set TELEGRAM_BOT_TOKEN in rjs-bot/.env first")?;
        let valid = token.split_once(':').is_some_and(|(id, secret)| {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && !secret.is_empty()
                && secret
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
        });
        if !valid {
            return Err("TELEGRAM_BOT_TOKEN must be a bot token from @BotFather".into());
        }
        let public_url = optional_env("WEBHOOK_URL").or_else(|| optional_env("RENDER_EXTERNAL_URL"))
            .ok_or("Set WEBHOOK_URL to your public HTTPS address; Render supplies RENDER_EXTERNAL_URL automatically")?;
        let webhook_secret = optional_env("TELEGRAM_WEBHOOK_SECRET")
            .ok_or("Set TELEGRAM_WEBHOOK_SECRET to a random secret first")?;
        if !valid_secret(&webhook_secret) {
            return Err(
                "TELEGRAM_WEBHOOK_SECRET must be 1-256 letters, numbers, underscores, or hyphens"
                    .into(),
            );
        }
        let port = optional_env("PORT")
            .unwrap_or_else(|| "10000".into())
            .parse::<u16>()
            .ok()
            .filter(|&port| port > 0)
            .ok_or("PORT must be a number between 1 and 65535")?;
        Ok(Self {
            token,
            allowed_users: allowed_users(
                &optional_env("TELEGRAM_ALLOWED_USERS").unwrap_or_default(),
            )?,
            cookies_file: optional_env("RJS_COOKIES_FILE").map(PathBuf::from),
            format: optional_env("RJS_FORMAT"),
            webhook_url: public_webhook_url(&public_url)?,
            webhook_secret,
            port,
        })
    }

    fn permits(&self, message: &Message) -> bool {
        message.from.as_ref().is_some_and(|user| {
            self.allowed_users.is_empty() || self.allowed_users.contains(&user.id)
        })
    }
}

fn links(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    text.split_whitespace()
        .filter_map(|word| {
            let word = word.trim_matches(|c: char| "<>\"'()[],;".contains(c));
            let candidate = if word.contains("://") {
                word.to_owned()
            } else {
                format!("https://{word}")
            };
            let url = Url::parse(&candidate).ok()?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
                || url.port().is_some()
                || Platform::detect(&url).is_none()
            {
                return None;
            }
            seen.insert(candidate.clone()).then_some(candidate)
        })
        .collect()
}

/// Each request gets its own cookie jar, so site sessions never mix between users.
fn downloader(config: &Config) -> rjs_core::Result<Client> {
    let client = Client::new()?;
    if let Some(file) = &config.cookies_file {
        client.add_cookies(&rjs_core::cookies::from_file(file)?);
    }
    Ok(client)
}

#[derive(Default)]
struct Delivery {
    sent: usize,
    failed: usize,
}

fn media_problem(error: rjs_core::Error) -> String {
    eprintln!("Media: {error}");
    match error {
        rjs_core::Error::Network(error)
            if error.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS) =>
        {
            "The site needs a little break 🌷 Try again in a few minutes.".into()
        }
        rjs_core::Error::Network(error)
            if error
                .status()
                .is_some_and(|s| matches!(s.as_u16(), 401 | 403)) =>
        {
            "The site won't let me grab this one 🥲 Try another link.".into()
        }
        rjs_core::Error::Extract { message, .. }
            if message.contains("login") || message.contains("logged-in") =>
        {
            "This one needs a login 🔒 Try a public post.".into()
        }
        rjs_core::Error::Extract { message, .. }
            if message.contains("private")
                || message.contains("deleted")
                || message.contains("removed") =>
        {
            "I can't reach this post 🥲 It may be private or gone.".into()
        }
        _ => "Couldn't grab this one 🥲 Try again or send another link.".into(),
    }
}

fn local_problem(error: impl std::fmt::Display) -> String {
    eprintln!("Local file: {error}");
    "A little snag on my side 🥲 Please try again.".into()
}

fn telegram_problem(error: telegram::ApiError) -> String {
    eprintln!("Telegram upload: {error}");
    "Couldn't send this file 🥲 Please try again in a moment.".into()
}

async fn download_link(
    api: &Telegram,
    client: &Client,
    config: &Config,
    message: &Message,
    link: &str,
) -> Result<Delivery, String> {
    if rjs_core::is_profile(link) {
        return Err("One post at a time, please 🌷 Send a post or pin link.".into());
    }
    let items = rjs_core::extract(client, link)
        .await
        .map_err(media_problem)?;
    let dir = tempfile::tempdir().map_err(local_problem)?;
    let options = DownloadOptions {
        format: config.format.clone(),
        ..Default::default()
    };
    if items.len() > 20 {
        api.say(message, "Lots of goodies here ✨ I'll send the first 20.")
            .await
            .map_err(telegram_problem)?;
    }
    let mut delivery = Delivery::default();
    for item in items.iter().take(20) {
        let result: Result<(), String> = async {
            let selection = item
                .select(options.format.as_deref())
                .map_err(media_problem)?;
            let known_size = match selection {
                Selection::Single(f) => f.size,
                Selection::Merge { video, audio } => {
                    video.size.zip(audio.size).map(|(v, a)| v.saturating_add(a))
                }
            };
            if known_size.is_some_and(|size| size > MAX_FILE_BYTES) {
                return Err(
                    "This one's over Telegram's 50 MB limit 🐘 Try a smaller video.".into(),
                );
            }
            let saved = rjs_core::download_media(client, item, dir.path(), &options, &NoProgress)
                .await
                .map_err(media_problem)?;
            let size = tokio::fs::metadata(&saved.path)
                .await
                .map_err(local_problem)?
                .len();
            if size > MAX_FILE_BYTES {
                tokio::fs::remove_file(&saved.path)
                    .await
                    .map_err(local_problem)?;
                return Err(
                    "This one's over Telegram's 50 MB limit 🐘 Try a smaller video.".into(),
                );
            }
            api.document(message, &saved.path)
                .await
                .map_err(telegram_problem)?;
            tokio::fs::remove_file(saved.path)
                .await
                .map_err(local_problem)?;
            Ok(())
        }
        .await;
        match result {
            Ok(()) => delivery.sent += 1,
            Err(error) => {
                delivery.failed += 1;
                api.say(message, &error).await.map_err(telegram_problem)?;
            }
        }
    }
    // TempDir removes partial files when requests fail or are cancelled, too.
    Ok(delivery)
}

async fn handle(
    api: &Telegram,
    config: &Config,
    message: Message,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    if message.chat.kind != "private" {
        return Ok(());
    }
    let text = message.text.as_deref().unwrap_or("").trim();
    let command = text
        .split_whitespace()
        .next()
        .unwrap_or("")
        .split('@')
        .next()
        .unwrap_or("");
    if command == "/id" {
        if let Some(user) = &message.from {
            api.say(&message, &format!("Your ID: {} 🌷", user.id))
                .await?;
        }
        return Ok(());
    }
    if !config.permits(&message) {
        api.say(
            &message,
            "This little bot is private 🔒 Ask its owner for access.",
        )
        .await?;
        return Ok(());
    }
    if matches!(command, "/start" | "/help") {
        api.say(&message, HELP).await?;
        return Ok(());
    }
    let links = links(text);
    if links.is_empty() {
        api.say(
            &message,
            "Got a post link for me? 🌷 Send it here, or tap /help.",
        )
        .await?;
        return Ok(());
    }
    if links.len() > 3 {
        api.say(&message, "Up to 3 links at a time, please 🌷")
            .await?;
        return Ok(());
    }
    let client = match downloader(config) {
        Ok(client) => client,
        Err(error) => {
            api.say(&message, &media_problem(error)).await?;
            return Ok(());
        }
    };
    api.say(&message, "On it! Getting your files 🌷").await?;
    let mut total = Delivery::default();
    // Bound the entire message to ten minutes, including multiple links.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    for link in links {
        match tokio::time::timeout_at(
            deadline,
            download_link(api, &client, config, &message, &link),
        )
        .await
        {
            Ok(Ok(delivery)) => {
                total.sent += delivery.sent;
                total.failed += delivery.failed;
            }
            Ok(Err(error)) => {
                total.failed += 1;
                api.say(&message, &error).await?;
            }
            Err(_) => {
                api.say(
                    &message,
                    "This is taking too long 🥲 Try fewer links or a smaller video.",
                )
                .await?;
                return Ok(());
            }
        }
    }
    if total.sent > 0 {
        api.say(
            &message,
            if total.failed == 0 {
                "All yours ✨"
            } else {
                "Sent what I could 🌷"
            },
        )
        .await?;
    }
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("install SIGTERM handler");
        tokio::select! { _ = tokio::signal::ctrl_c() => {}, _ = terminate.recv() => {} }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Works from either the repository root or inside rjs-bot.
    let env_path = if std::path::Path::new("rjs-bot/.env").exists() {
        "rjs-bot/.env"
    } else {
        ".env"
    };
    match dotenvy::from_path(env_path) {
        Ok(_) => {}
        Err(dotenvy::Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err("Couldn't parse .env; check its KEY=value lines".into()),
    }
    let config = Arc::new(Config::load()?);
    let _ = downloader(&config)?;
    let api = Telegram::new(&config.token)?;
    api.check().await?;
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", config.port)).await?;
    let (jobs, mut receiver) = tokio::sync::mpsc::channel::<telegram::Update>(32);
    let app = webhook::router(config.webhook_secret.clone(), jobs);
    api.register_webhook(&config.webhook_url, &config.webhook_secret)
        .await?;
    println!(
        "rjs-bot webhook is ready on port {}. Health check: /health",
        config.port
    );
    let worker = async move {
        while let Some(update) = receiver.recv().await {
            if let Some(message) = update.message
                && let Err(error) = handle(&api, &config, message).await
            {
                eprintln!("Request failed: {error}");
            }
        }
    };
    // The core downloader's futures need not be Send. Drive the HTTP server and
    // worker together; dropping the worker on shutdown cleans up active files.
    tokio::select! {
        result = axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).into_future() => { result?; },
        _ = worker => return Err("Download worker stopped unexpectedly".into()),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> std::process::ExitCode {
    match run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("rjs-bot: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_public_webhook_url_and_secret() {
        assert_eq!(
            public_webhook_url("https://bot.onrender.com").unwrap(),
            "https://bot.onrender.com/telegram/webhook"
        );
        assert_eq!(
            public_webhook_url("https://bot.onrender.com/telegram/webhook").unwrap(),
            "https://bot.onrender.com/telegram/webhook"
        );
        for value in [
            "http://example.com",
            "https://user:pass@example.com",
            "https://example.com?token=oops",
            "https://example.com/wrong",
            "https://example.com:9000",
        ] {
            assert!(public_webhook_url(value).is_err());
        }
        assert!(valid_secret("random-secret_123"));
        for value in ["", "has spaces", "contains:colon"] {
            assert!(!valid_secret(value));
        }
        assert!(!valid_secret(&"x".repeat(257)));
    }

    #[tokio::test]
    async fn webhook_start_delivers_friendly_reply_to_telegram() {
        use axum::body::Body;
        use axum::http::{Request, StatusCode};
        use tower::ServiceExt;
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let app = webhook::router("test-secret".into(), tx);
        let request = Request::builder().method("POST").uri("/telegram/webhook")
            .header("X-Telegram-Bot-Api-Secret-Token", "test-secret")
            .body(Body::from(r#"{"update_id":9,"message":{"message_id":7,"chat":{"id":42,"type":"private"},"from":{"id":42},"text":"/start"}}"#)).unwrap();
        assert_eq!(app.oneshot(request).await.unwrap().status(), StatusCode::OK);
        let (api, server) = telegram::tests::mock(r#"{"ok":true,"result":{}}"#).await;
        let config = Config {
            token: "".into(),
            allowed_users: HashSet::from([42]),
            cookies_file: None,
            format: None,
            webhook_url: "https://example.com/telegram/webhook".into(),
            webhook_secret: "test-secret".into(),
            port: 10000,
        };
        handle(&api, &config, rx.recv().await.unwrap().message.unwrap())
            .await
            .unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /botTEST/sendMessage "));
        let body: serde_json::Value =
            serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["chat_id"], 42);
        assert_eq!(body["text"], HELP);
        assert_eq!(body["reply_parameters"]["message_id"], 7);
    }

    #[test]
    fn accepts_supported_links_and_deduplicates() {
        assert_eq!(
            links(
                "Here: <https://x.com/a/status/123> https://x.com/a/status/123 www.tiktok.com/@a/video/1"
            ),
            [
                "https://x.com/a/status/123",
                "https://www.tiktok.com/@a/video/1"
            ]
        );
    }

    #[test]
    fn rejects_other_hosts_schemes_credentials_and_ports() {
        assert!(links("https://notx.com/a https://localhost/file ftp://x.com/a https://x.com:1234/a https://user:pass@x.com/a").is_empty());
    }

    #[test]
    fn validates_allowed_user_ids() {
        assert_eq!(
            allowed_users("42, 123,42").unwrap(),
            HashSet::from([42, 123])
        );
        assert!(allowed_users("").unwrap().is_empty());
        for value in ["0", "abc", "-123"] {
            assert!(allowed_users(value).is_err());
        }
    }

    #[test]
    fn enforces_user_allowlist() {
        let config = Config {
            token: "".into(),
            allowed_users: HashSet::from([42]),
            cookies_file: None,
            format: None,
            webhook_url: "https://example.com/telegram/webhook".into(),
            webhook_secret: "test-secret".into(),
            port: 10000,
        };
        let mut message = Message {
            message_id: 1,
            chat: telegram::Chat {
                id: 1,
                kind: "private".into(),
            },
            from: Some(telegram::User { id: 7 }),
            text: None,
        };
        assert!(!config.permits(&message));
        message.from = Some(telegram::User { id: 42 });
        assert!(config.permits(&message));
    }
}
