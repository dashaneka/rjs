use std::path::Path;
use std::time::Duration;

use reqwest::multipart::{Form, Part};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};

/// Telegram's hosted API allows document uploads of up to 50 MB.
pub const MAX_FILE_BYTES: u64 = 50_000_000;

#[derive(Clone)]
pub struct Telegram {
    http: reqwest::Client,
    base: String,
}

#[derive(Debug)]
pub struct ApiError {
    pub code: Option<u16>,
    pub message: String,
    pub retry_after: Option<u64>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)?;
        if let Some(code) = self.code {
            write!(f, " (HTTP {code})")?;
        }
        if let Some(seconds) = self.retry_after {
            write!(f, "; retry after {seconds}s")?;
        }
        Ok(())
    }
}

impl std::error::Error for ApiError {}

impl From<reqwest::Error> for ApiError {
    fn from(error: reqwest::Error) -> Self {
        // Telegram puts the token in the URL. Never include it in errors or logs.
        Self {
            code: error.status().map(|s| s.as_u16()),
            message: error.without_url().to_string(),
            retry_after: None,
        }
    }
}

impl From<std::io::Error> for ApiError {
    fn from(error: std::io::Error) -> Self {
        Self {
            code: None,
            message: error.to_string(),
            retry_after: None,
        }
    }
}

#[derive(Deserialize)]
struct Envelope<T> {
    ok: bool,
    result: Option<T>,
    description: Option<String>,
    error_code: Option<u16>,
    parameters: Option<Parameters>,
}

#[derive(Deserialize)]
struct Parameters {
    retry_after: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct Update {
    pub update_id: i64,
    pub message: Option<Message>,
}

#[derive(Debug, Deserialize)]
pub struct Message {
    pub message_id: i64,
    pub chat: Chat,
    pub from: Option<User>,
    pub text: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Chat {
    pub id: i64,
    #[serde(rename = "type")]
    pub kind: String,
}

#[derive(Debug, Deserialize)]
pub struct User {
    pub id: u64,
}

fn reply(message: &Message) -> Value {
    json!({"message_id": message.message_id, "allow_sending_without_reply": true})
}

impl Telegram {
    pub fn new(token: &str) -> Result<Self, ApiError> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(180))
                .build()?,
            base: format!("https://api.telegram.org/bot{token}"),
        })
    }

    async fn decode<T: DeserializeOwned>(response: reqwest::Response) -> Result<T, ApiError> {
        let status = response.status();
        let envelope: Envelope<T> = response.json().await?;
        if envelope.ok && status.is_success() {
            envelope.result.ok_or_else(|| ApiError {
                code: None,
                message: "Telegram returned no result".into(),
                retry_after: None,
            })
        } else {
            Err(ApiError {
                code: envelope.error_code.or(Some(status.as_u16())),
                message: envelope
                    .description
                    .unwrap_or_else(|| "Telegram request failed".into()),
                retry_after: envelope.parameters.and_then(|p| p.retry_after),
            })
        }
    }

    async fn call<T: DeserializeOwned>(&self, method: &str, body: Value) -> Result<T, ApiError> {
        let response = self
            .http
            .post(format!("{}/{method}", self.base))
            .json(&body)
            .send()
            .await?;
        Self::decode(response).await
    }

    pub async fn check(&self) -> Result<(), ApiError> {
        self.call::<Value>("getMe", json!({})).await?;
        Ok(())
    }

    pub async fn register_webhook(&self, url: &str, secret: &str) -> Result<(), ApiError> {
        self.call::<bool>(
            "setWebhook",
            json!({
                "url": url, "secret_token": secret, "max_connections": 1,
                "allowed_updates": ["message"], "drop_pending_updates": false
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn say(&self, message: &Message, text: &str) -> Result<(), ApiError> {
        self.call::<Value>(
            "sendMessage",
            json!({
                "chat_id": message.chat.id,
                "text": text.chars().take(4000).collect::<String>(),
                "reply_parameters": reply(message),
                "link_preview_options": {"is_disabled": true}
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn document(&self, message: &Message, path: &Path) -> Result<(), ApiError> {
        let form = Form::new()
            .text("chat_id", message.chat.id.to_string())
            .text("reply_parameters", reply(message).to_string())
            .text("disable_content_type_detection", "true")
            .part("document", Part::file(path).await?);
        let response = self
            .http
            .post(format!("{}/sendDocument", self.base))
            .multipart(form)
            .send()
            .await?;
        Self::decode::<Value>(response).await?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(crate) async fn mock(body: &'static str) -> (Telegram, tokio::task::JoinHandle<String>) {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut data = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let n = socket.read(&mut buffer).await.unwrap();
                assert!(n > 0);
                data.extend_from_slice(&buffer[..n]);
                if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&data[..end]);
                    let length: usize = headers
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")?
                                .trim()
                                .parse()
                                .ok()
                        })
                        .unwrap_or(0);
                    if data.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            String::from_utf8_lossy(&data).into_owned()
        });
        (
            Telegram {
                http: reqwest::Client::builder().no_proxy().build().unwrap(),
                base: format!("http://{addr}/botTEST"),
            },
            server,
        )
    }

    fn message() -> Message {
        Message {
            message_id: 7,
            chat: Chat {
                id: 42,
                kind: "private".into(),
            },
            from: Some(User { id: 42 }),
            text: None,
        }
    }

    #[tokio::test]
    async fn registers_webhook_without_discarding_pending_messages() {
        let (api, server) = mock(r#"{"ok":true,"result":true}"#).await;
        api.register_webhook("https://example.com/telegram/webhook", "test-secret")
            .await
            .unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /botTEST/setWebhook "));
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["url"], "https://example.com/telegram/webhook");
        assert_eq!(body["secret_token"], "test-secret");
        assert_eq!(body["drop_pending_updates"], false);
        assert_eq!(body["allowed_updates"], json!(["message"]));
    }

    #[tokio::test]
    async fn reports_api_errors_and_retry_delay() {
        let (api, server) = mock(r#"{"ok":false,"error_code":429,"description":"Too Many Requests","parameters":{"retry_after":12}}"#).await;
        let error = api.say(&message(), "hello").await.unwrap_err();
        assert_eq!(error.code, Some(429));
        assert_eq!(error.retry_after, Some(12));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn uploads_original_file_as_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        tokio::fs::write(&path, b"original-file-bytes")
            .await
            .unwrap();
        let (api, server) = mock(r#"{"ok":true,"result":{}}"#).await;
        api.document(&message(), &path).await.unwrap();
        let request = server.await.unwrap();
        assert!(request.starts_with("POST /botTEST/sendDocument "));
        assert!(request.contains("filename=\"photo.jpg\""));
        assert!(request.contains("original-file-bytes"));
        assert!(request.contains("allow_sending_without_reply"));
    }

    #[tokio::test]
    async fn transport_errors_do_not_expose_token() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let api = Telegram {
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            base: format!("http://{addr}/botSECRET_TOKEN"),
        };
        let error = api.check().await.unwrap_err();
        assert!(!format!("{error:?}").contains("SECRET_TOKEN"));
    }
}
