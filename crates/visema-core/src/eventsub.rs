//! Twitch EventSub WebSocket client (current protocol).
//!
//! Speaks the EventSub WebSocket protocol directly
//! (`wss://eventsub.wss.twitch.tv/ws`):
//!
//! 1. connect → receive `session_welcome` (session ID at
//!    `payload.session.id`)
//! 2. subscribe via REST `POST /helix/eventsub/subscriptions` with
//!    `transport.method = "websocket"` and the session ID — there is no
//!    in-band `EVENTSUB_SUBSCRIBE` message anymore
//! 3. events arrive as `notification` messages: the event type is in
//!    `metadata.subscription_type`, the event data in `payload.event`
//!
//! `session_keepalive` messages arrive every ~10 seconds and are ignored.
//! When the connection drops, the caller reconnects and re-subscribes
//! (Twitch does not persist subscriptions across connections).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::connect_async;

const EVENTSUB_WS_URL: &str = "wss://eventsub.wss.twitch.tv/ws";
const WELCOME_TIMEOUT: Duration = Duration::from_secs(10);

/// A Channel Points redemption event
/// (`channel.channel_points_custom_reward_redemption.add`).
#[derive(Debug, Clone)]
pub struct RedemptionEvent {
    pub id: String,
    pub user_id: String,
    pub user_login: String,
    pub reward_id: String,
    pub user_input: String,
}

/// A chat message event (`channel.chat.message`).
#[derive(Debug, Clone)]
pub struct ChatEvent {
    pub chatter_user_login: String,
    pub message: String,
}

/// Events delivered to the application.
#[derive(Debug, Clone)]
pub enum EventSubEvent {
    Redemption(RedemptionEvent),
    ChatMessage(ChatEvent),
}

/// Parses a `notification` event payload into a typed event. Visible to the
/// gateway client, which receives the same `payload.event` objects over HTTP.
pub(crate) fn parse_event(subscription_type: &str, e: &serde_json::Value) -> Option<EventSubEvent> {
    match subscription_type {
        "channel.channel_points_custom_reward_redemption.add" => {
            Some(EventSubEvent::Redemption(RedemptionEvent {
                id: e.get("id")?.as_str()?.to_string(),
                user_id: e.get("user_id")?.as_str()?.to_string(),
                user_login: e.get("user_login")?.as_str()?.to_string(),
                reward_id: e.get("reward")?.get("id")?.as_str()?.to_string(),
                user_input: e
                    .get("user_input")
                    .and_then(|u| u.as_str())
                    .unwrap_or("")
                    .to_string(),
            }))
        }
        "channel.chat.message" => Some(EventSubEvent::ChatMessage(ChatEvent {
            chatter_user_login: e.get("chatter_user_login")?.as_str()?.to_string(),
            message: e
                .get("message")?
                .get("text")?
                .as_str()
                .unwrap_or("")
                .to_string(),
        })),
        _ => None,
    }
}

/// A connected EventSub session.
pub struct EventSub {
    session_id: String,
    event_rx: mpsc::UnboundedReceiver<EventSubEvent>,
    connected: Arc<AtomicBool>,
    disconnected: Arc<Notify>,
}

impl EventSub {
    /// Connects to the EventSub WebSocket. Blocks until Twitch sends the
    /// `session_welcome` message (which carries the session ID). No
    /// authorization step is needed: subscriptions are created via REST and
    /// bound to the session with the session ID.
    pub async fn connect() -> Result<Self, String> {
        let (ws, _resp) = connect_async(EVENTSUB_WS_URL)
            .await
            .map_err(|e| format!("EventSub WebSocket connect failed: {e}"))?;
        let (_ws_tx, ws_rx) = ws.split();

        let (event_tx, event_rx) = mpsc::unbounded_channel::<EventSubEvent>();
        let session_id: Arc<std::sync::Mutex<Option<String>>> =
            Arc::new(std::sync::Mutex::new(None));
        let welcome = Arc::new(Notify::new());
        let connected = Arc::new(AtomicBool::new(true));
        let disconnected = Arc::new(Notify::new());

        // Reader task: parses incoming messages and routes them.
        {
            let sid = Arc::clone(&session_id);
            let welcome = Arc::clone(&welcome);
            let event_tx = event_tx;
            let connected = Arc::clone(&connected);
            let disconnected = Arc::clone(&disconnected);
            tokio::spawn(async move {
                let mut stream = ws_rx;
                while let Some(Ok(msg)) = stream.next().await {
                    let tokio_tungstenite::tungstenite::Message::Text(text) = msg else {
                        continue;
                    };
                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    let msg_type = v
                        .get("metadata")
                        .and_then(|m| m.get("message_type"))
                        .and_then(|t| t.as_str())
                        .unwrap_or("");
                    match msg_type {
                        "session_welcome" => {
                            let value = v
                                .get("payload")
                                .and_then(|p| p.get("session"))
                                .and_then(|s| s.get("id"))
                                .and_then(|i| i.as_str());
                            if let Some(value) = value {
                                *sid.lock().unwrap() = Some(value.to_string());
                                welcome.notify_waiters();
                            }
                        }
                        "session_keepalive" => {}
                        "notification" => {
                            let sub_type = v
                                .get("metadata")
                                .and_then(|m| m.get("subscription_type"))
                                .and_then(|t| t.as_str())
                                .unwrap_or("");
                            if let Some(e) = v.get("payload").and_then(|p| p.get("event")) {
                                if let Some(event) = parse_event(sub_type, e) {
                                    let _ = event_tx.send(event);
                                }
                            }
                        }
                        "session_close" => {
                            tracing::info!("EventSub session closed by Twitch");
                            break;
                        }
                        _ => {}
                    }
                }
                connected.store(false, Ordering::SeqCst);
                disconnected.notify_waiters();
            });
        }

        let mut this = Self {
            session_id: String::new(),
            event_rx,
            connected,
            disconnected,
        };

        // Wait for session_welcome.
        let deadline = tokio::time::Instant::now() + WELCOME_TIMEOUT;
        loop {
            if let Some(sid) = session_id.lock().unwrap().clone() {
                this.session_id = sid;
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("timeout waiting for session_welcome".into());
            }
            tokio::select! {
                _ = welcome.notified() => {}
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }

        tracing::info!("EventSub session started (session_id={})", this.session_id);
        Ok(this)
    }

    /// The session ID, used to bind REST subscriptions to this connection.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Receives the next event, or `None` when the event channel has closed
    /// (connection lost).
    pub async fn recv_event(&mut self) -> Option<EventSubEvent> {
        self.event_rx.recv().await
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    /// Waits until the connection drops.
    pub async fn wait_disconnected(&self) {
        self.disconnected.notified().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_redemption_event() {
        let e: serde_json::Value = serde_json::from_str(
            r#"{
                "id": "red-1",
                "user_id": "u-1",
                "user_login": "viewer",
                "reward": {"id": "reward-1", "title": "Show a GIF", "cost": 500},
                "status": "UNFULFILLED",
                "user_input": "https://i.giphy.com/media/x.gif",
                "redeemed_at": "2026-01-01T00:00:00Z"
            }"#,
        )
        .unwrap();
        match parse_event("channel.channel_points_custom_reward_redemption.add", &e) {
            Some(EventSubEvent::Redemption(r)) => {
                assert_eq!(r.id, "red-1");
                assert_eq!(r.user_login, "viewer");
                assert_eq!(r.reward_id, "reward-1");
                assert_eq!(r.user_input, "https://i.giphy.com/media/x.gif");
            }
            other => panic!("expected Redemption event, got {other:?}"),
        }
    }

    #[test]
    fn parses_chat_event() {
        let e: serde_json::Value = serde_json::from_str(
            r#"{
                "chatter_user_id": "u-2",
                "chatter_user_login": "chatter",
                "message": {"text": "!soundlist"},
                "broadcaster_user_id": "chan-1"
            }"#,
        )
        .unwrap();
        match parse_event("channel.chat.message", &e) {
            Some(EventSubEvent::ChatMessage(c)) => {
                assert_eq!(c.chatter_user_login, "chatter");
                assert_eq!(c.message, "!soundlist");
            }
            other => panic!("expected ChatMessage event, got {other:?}"),
        }
    }

    #[test]
    fn ignores_unknown_event_types() {
        let e: serde_json::Value = serde_json::json!({});
        assert!(parse_event("channel.follow", &e).is_none());
    }

    #[test]
    fn redemption_without_user_input_defaults_to_empty() {
        let e: serde_json::Value = serde_json::json!({
            "id": "red-2",
            "user_id": "u-3",
            "user_login": "nobody",
            "reward": {"id": "reward-2"}
        });
        match parse_event("channel.channel_points_custom_reward_redemption.add", &e) {
            Some(EventSubEvent::Redemption(r)) => assert_eq!(r.user_input, ""),
            other => panic!("expected Redemption event, got {other:?}"),
        }
    }
}
