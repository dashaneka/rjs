use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use tokio::sync::{Mutex, mpsc};

use crate::telegram::Update;

const REMEMBERED_UPDATES: usize = 2048;

#[derive(Default)]
struct Seen {
    ids: HashSet<i64>,
    order: VecDeque<i64>,
}

impl Seen {
    fn insert(&mut self, id: i64) {
        self.ids.insert(id);
        self.order.push_back(id);
        if self.order.len() > REMEMBERED_UPDATES
            && let Some(old) = self.order.pop_front()
        {
            self.ids.remove(&old);
        }
    }
}

#[derive(Clone)]
struct AppState {
    secret: Arc<str>,
    jobs: mpsc::Sender<Update>,
    seen: Arc<Mutex<Seen>>,
}

pub fn router(secret: String, jobs: mpsc::Sender<Update>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/telegram/webhook", post(receive))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(AppState {
            secret: secret.into(),
            jobs,
            seen: Arc::new(Mutex::new(Seen::default())),
        })
}

async fn health(State(state): State<AppState>) -> StatusCode {
    if state.jobs.is_closed() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

async fn receive(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> StatusCode {
    if headers
        .get("X-Telegram-Bot-Api-Secret-Token")
        .map(|v| v.as_bytes())
        != Some(state.secret.as_bytes())
    {
        return StatusCode::UNAUTHORIZED;
    }
    let Ok(update) = serde_json::from_slice::<Update>(&body) else {
        return StatusCode::BAD_REQUEST;
    };
    if update.message.is_none() {
        return StatusCode::OK;
    }
    // Serialize duplicate checking and enqueueing so simultaneous retries can't
    // queue the same job twice. An overloaded queue returns 503 for Telegram to retry.
    let mut seen = state.seen.lock().await;
    if seen.ids.contains(&update.update_id) {
        return StatusCode::OK;
    }
    let id = update.update_id;
    match state.jobs.try_send(update) {
        Ok(()) => {
            seen.insert(id);
            StatusCode::OK
        }
        Err(_) => StatusCode::SERVICE_UNAVAILABLE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn request(id: i64, secret: Option<&str>) -> Request<Body> {
        let mut request = Request::builder().method("POST").uri("/telegram/webhook");
        if let Some(secret) = secret {
            request = request.header("X-Telegram-Bot-Api-Secret-Token", secret);
        }
        request.body(Body::from(format!(r#"{{"update_id":{id},"message":{{"message_id":7,"chat":{{"id":42,"type":"private"}},"from":{{"id":42}},"text":"/start"}}}}"#))).unwrap()
    }

    #[tokio::test]
    async fn rejects_missing_or_wrong_secret_without_queueing() {
        let (tx, mut rx) = mpsc::channel(4);
        let app = router("secret".into(), tx);
        for secret in [None, Some("wrong")] {
            assert_eq!(
                app.clone()
                    .oneshot(request(1, secret))
                    .await
                    .unwrap()
                    .status(),
                StatusCode::UNAUTHORIZED
            );
        }
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn acknowledges_and_deduplicates_simultaneous_retries() {
        let (tx, mut rx) = mpsc::channel(4);
        let app = router("secret".into(), tx);
        let (first, retry) = tokio::join!(
            app.clone().oneshot(request(1, Some("secret"))),
            app.oneshot(request(1, Some("secret")))
        );
        assert_eq!(first.unwrap().status(), StatusCode::OK);
        assert_eq!(retry.unwrap().status(), StatusCode::OK);
        assert_eq!(rx.recv().await.unwrap().update_id, 1);
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn overloaded_queue_retries_instead_of_losing_update() {
        let (tx, mut rx) = mpsc::channel(1);
        let app = router("secret".into(), tx);
        assert_eq!(
            app.clone()
                .oneshot(request(1, Some("secret")))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(
            app.clone()
                .oneshot(request(2, Some("secret")))
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        rx.recv().await.unwrap();
        assert_eq!(
            app.oneshot(request(2, Some("secret")))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert_eq!(rx.recv().await.unwrap().update_id, 2);
    }

    #[tokio::test]
    async fn rejects_malformed_or_oversized_payloads() {
        let (tx, _rx) = mpsc::channel(1);
        let app = router("secret".into(), tx);
        for (body, status) in [
            ("invalid".to_owned(), StatusCode::BAD_REQUEST),
            ("x".repeat(65 * 1024), StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let request = Request::builder()
                .method("POST")
                .uri("/telegram/webhook")
                .header("X-Telegram-Bot-Api-Secret-Token", "secret")
                .body(Body::from(body))
                .unwrap();
            assert_eq!(app.clone().oneshot(request).await.unwrap().status(), status);
        }
    }

    #[tokio::test]
    async fn health_tracks_worker_availability() {
        let (tx, rx) = mpsc::channel(1);
        let app = router("secret".into(), tx);
        let request = || {
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap()
        };
        assert_eq!(
            app.clone().oneshot(request()).await.unwrap().status(),
            StatusCode::OK
        );
        drop(rx);
        assert_eq!(
            app.oneshot(request()).await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn duplicate_cache_stays_bounded() {
        let mut seen = Seen::default();
        for id in 0..=REMEMBERED_UPDATES as i64 {
            seen.insert(id);
        }
        assert!(!seen.ids.contains(&0));
        assert_eq!(seen.ids.len(), REMEMBERED_UPDATES);
    }
}
