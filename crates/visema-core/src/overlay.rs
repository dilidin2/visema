//! Overlay HTTP + WebSocket server (axum).
//!
//! Routes:
//! - `GET /overlay`   — OBS Browser Source page (position/size injected)
//! - `GET /static/*`  — overlay assets (CSS/JS, embedded at compile time)
//! - `GET /sounds/*`  — local audio library
//! - `WS  /ws`        — WebSocket endpoint for OBS Browser Sources
//! - `GET /health`    — health check
//!
//! Differences from the Python original:
//! - No module-level singleton: [`WsManager`] is constructed explicitly and
//!   shared via `Arc`.
//! - `overlay.position` and `gif.size_percent` are actually applied: they are
//!   injected into the served overlay page (the Python server never passed
//!   them to the overlay at all).
//! - The overlay assets are embedded in the binary (`include_str!`) so the
//!   app is a single file with no external assets.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::extract::ws::WebSocket;
use axum::extract::{Path as AxumPath, State, WebSocketUpgrade};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;

use crate::queue::AckSignal;

/// The overlay page source (embedded at compile time).
pub const INDEX_HTML: &str = include_str!("../../../overlay/index.html");
pub const OVERLAY_CSS: &str = include_str!("../../../overlay/overlay.css");
pub const OVERLAY_JS: &str = include_str!("../../../overlay/overlay.js");

/// Connection id → sender half of the per-connection channel.
type ConnectionMap = Arc<std::sync::Mutex<Vec<(usize, mpsc::UnboundedSender<String>)>>>;

/// Manages WebSocket connections from OBS Browser Sources and broadcasts
/// media payloads to all of them.
pub struct WsManager {
    /// Connection map. Std mutex: the lock is never held across an `await`.
    connections: ConnectionMap,
    next_id: Arc<AtomicUsize>,
    /// Ack signals owned by the media queue; the overlay's ack messages are
    /// forwarded here.
    audio_ack: AckSignal,
    gif_ack: AckSignal,
    /// Number of connected clients (mirrored into `AppState`).
    pub client_count: Arc<AtomicUsize>,
}

impl WsManager {
    pub fn new(audio_ack: AckSignal, gif_ack: AckSignal) -> Self {
        Self {
            connections: Arc::new(std::sync::Mutex::new(Vec::new())),
            next_id: Arc::new(AtomicUsize::new(1)),
            audio_ack,
            gif_ack,
            client_count: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Registers a new connection. Returns its id, the sender used by the
    /// broadcast path, and the receiver owned by the connection's writer task.
    pub fn register(
        &self,
    ) -> (
        usize,
        mpsc::UnboundedSender<String>,
        mpsc::UnboundedReceiver<String>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.connections.lock().unwrap().push((id, tx.clone()));
        let count = self.client_count.fetch_add(1, Ordering::SeqCst) + 1;
        tracing::info!("WebSocket connected (total: {count})");
        (id, tx, rx)
    }

    /// Removes a connection (idempotent).
    pub fn unregister(&self, id: usize) {
        let mut conns = self.connections.lock().unwrap();
        conns.retain(|(conn_id, _)| *conn_id != id);
        let count = self
            .client_count
            .fetch_sub(1, Ordering::SeqCst)
            .saturating_sub(1);
        tracing::info!("WebSocket disconnected (total: {count})");
    }

    /// Sends a JSON message to all connected clients.
    ///
    /// Dead connections (broken senders) are cleaned up automatically.
    pub async fn broadcast(&self, payload: &serde_json::Value) {
        let message = match serde_json::to_string(payload) {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("Failed to serialize broadcast payload: {e}");
                return;
            }
        };

        let conns = self.connections.lock().unwrap();
        if conns.is_empty() {
            let t = payload.get("type").and_then(|t| t.as_str()).unwrap_or("?");
            tracing::warn!("No WebSocket clients connected, dropping message: {t}");
            return;
        }

        let mut dead = Vec::new();
        for (id, sender) in conns.iter() {
            if sender.send(message.clone()).is_err() {
                dead.push(*id);
            }
        }
        drop(conns);

        for id in dead {
            self.unregister(id);
        }
    }

    /// Forwards an ack message from the overlay to the queue's ack signals.
    pub fn signal_ack(&self, ack_type: &str) {
        tracing::debug!("Received ack from overlay: {ack_type}");
        match ack_type {
            "audio_done" => self.audio_ack.signal(),
            "gif_done" => self.gif_ack.signal(),
            "audio_playing" => {} // informational only, no action needed
            other => tracing::debug!("Unknown ack type: {other}"),
        }
    }

    pub fn connection_count(&self) -> usize {
        self.client_count.load(Ordering::SeqCst)
    }
}

/// Injects the position/size configuration into the overlay page source.
///
/// The injected script runs after `overlay.js` has loaded (it is placed just
/// before `</body>`), so `window.visemaSetPosition` is already defined.
fn inject_overlay_config(html: &str, position: &str, size_percent: u32) -> String {
    let injection = format!(
        "<script>window.visemaSizePercent = {size_percent}; window.visemaSetPosition(\"{position}\");</script>"
    );
    html.replace("</body>", &format!("{injection}</body>"))
}

/// Serves the overlay page with `overlay.position` and `gif.size_percent`
/// injected (fix: the Python server never applied these config values).
fn overlay_page(position: &str, size_percent: u32) -> Response {
    let page = inject_overlay_config(INDEX_HTML, position, size_percent);
    (
        axum::http::StatusCode::OK,
        [("content-type", "text/html; charset=utf-8")],
        page,
    )
        .into_response()
}

/// The WebSocket endpoint handler.
async fn ws_handler(ws: WebSocketUpgrade, State(manager): State<Arc<WsManager>>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, manager))
}

async fn handle_ws(socket: WebSocket, manager: Arc<WsManager>) {
    let (mut sink, mut stream) = socket.split();

    let (id, _broadcast_tx, mut rx) = manager.register();

    // Writer task: drains the per-connection channel onto the socket.
    // (axum 0.8's `Message::Text` carries `Utf8Bytes`.)
    tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if sink
                .send(axum::extract::ws::Message::Text(msg.into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });

    // Reader loop: handles ack messages from the overlay.
    while let Some(Ok(msg)) = stream.next().await {
        match msg {
            axum::extract::ws::Message::Text(text) => {
                match serde_json::from_str::<serde_json::Value>(&text) {
                    Ok(v) => {
                        if let Some(ack) = v.get("ack").and_then(|a| a.as_str()) {
                            manager.signal_ack(ack);
                        }
                    }
                    Err(_) => {
                        let preview: String = text.chars().take(200).collect();
                        tracing::warn!("Invalid JSON from WebSocket client: {preview}");
                    }
                }
            }
            axum::extract::ws::Message::Close(_) => break,
            _ => {}
        }
    }

    manager.unregister(id);
    tracing::debug!("WebSocket client disconnected");
}

/// Builds the overlay router.
pub fn router(
    manager: Arc<WsManager>,
    sounds_dir: PathBuf,
    position: String,
    size_percent: u32,
) -> Router {
    Router::new()
        .route(
            "/overlay",
            get(move || {
                let position = position.clone();
                async move { overlay_page(&position, size_percent) }
            }),
        )
        .route("/health", get(health))
        .route(
            "/static/{file}",
            get(|AxumPath(file): AxumPath<String>| async move {
                match file.as_str() {
                    "overlay.css" => (
                        axum::http::StatusCode::OK,
                        [("content-type", "text/css; charset=utf-8")],
                        OVERLAY_CSS,
                    )
                        .into_response(),
                    "overlay.js" => (
                        axum::http::StatusCode::OK,
                        [("content-type", "text/javascript; charset=utf-8")],
                        OVERLAY_JS,
                    )
                        .into_response(),
                    _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route(
            "/sounds/{file}",
            get(move |AxumPath(file): AxumPath<String>| {
                let sounds_dir = sounds_dir.clone();
                async move {
                    // Reject path traversal.
                    if file.contains("..") || file.contains('/') {
                        return axum::http::StatusCode::FORBIDDEN.into_response();
                    }
                    let path = sounds_dir.join(&file);
                    let Some(content_type) = sound_content_type(&file) else {
                        return axum::http::StatusCode::NOT_FOUND.into_response();
                    };
                    match std::fs::read(&path) {
                        Ok(bytes) => (
                            axum::http::StatusCode::OK,
                            [("content-type", content_type)],
                            bytes,
                        )
                            .into_response(),
                        Err(_) => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        )
        .route("/ws", get(ws_handler))
        .with_state(manager)
}

fn sound_content_type(file: &str) -> Option<&'static str> {
    let ext = file.rsplit('.').next()?.to_lowercase();
    Some(match ext.as_str() {
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        _ => return None,
    })
}

async fn health(State(manager): State<Arc<WsManager>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "status": "ok",
        "websocket_clients": manager.connection_count(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlay_page_injects_position_and_size() {
        let html = inject_overlay_config(INDEX_HTML, "bottom-left", 60);
        assert!(html.contains("window.visemaSizePercent = 60"));
        assert!(html.contains("window.visemaSetPosition(\"bottom-left\")"));
        assert!(html.contains("</body>"));
    }

    #[test]
    fn sound_content_type_mapping() {
        assert_eq!(sound_content_type("boom.mp3"), Some("audio/mpeg"));
        assert_eq!(sound_content_type("airhorn.ogg"), Some("audio/ogg"));
        assert_eq!(sound_content_type("sad.wav"), Some("audio/wav"));
        assert_eq!(sound_content_type("evil.exe"), None);
    }

    #[tokio::test]
    async fn broadcast_reaches_registered_connections() {
        let manager = Arc::new(WsManager::new(AckSignal::new(), AckSignal::new()));
        let (id, _tx, mut rx) = manager.register();
        let (id2, _tx2, mut rx2) = manager.register();
        assert_eq!(manager.connection_count(), 2);

        manager
            .broadcast(&serde_json::json!({"type": "gif", "url": "x"}))
            .await;

        // Both connections' writer channels received the message.
        assert_eq!(
            rx.recv().await.as_deref(),
            Some(r#"{"type":"gif","url":"x"}"#)
        );
        assert_eq!(
            rx2.recv().await.as_deref(),
            Some(r#"{"type":"gif","url":"x"}"#)
        );

        manager.unregister(id);
        manager.unregister(id2);
        assert_eq!(manager.connection_count(), 0);
    }

    #[tokio::test]
    async fn broadcast_with_no_clients_is_dropped() {
        let manager = Arc::new(WsManager::new(AckSignal::new(), AckSignal::new()));
        // Must not panic or hang when nobody is connected.
        manager
            .broadcast(&serde_json::json!({"type": "gif", "url": "x"}))
            .await;
    }

    #[tokio::test]
    async fn ack_forwarding() {
        let audio_ack = AckSignal::new();
        let gif_ack = AckSignal::new();
        let manager = Arc::new(WsManager::new(audio_ack.clone(), gif_ack.clone()));

        let baseline = audio_ack.arm();
        manager.signal_ack("audio_done");
        assert!(
            audio_ack
                .wait_since(baseline, std::time::Duration::from_secs(1))
                .await
        );

        let baseline = gif_ack.arm();
        manager.signal_ack("gif_done");
        assert!(
            gif_ack
                .wait_since(baseline, std::time::Duration::from_secs(1))
                .await
        );
    }
}
