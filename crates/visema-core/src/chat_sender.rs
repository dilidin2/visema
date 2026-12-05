//! Shared chat output channel.
//!
//! Holds the Helix client + sender user ID used to send messages to chat.
//! Swappable at runtime when the user toggles dual-account mode: in
//! single-account mode responses go out as the broadcaster, in dual-account
//! mode they go out as the bot (mirroring the Python original).

use std::sync::Arc;

use tokio::sync::RwLock;

use crate::helix::Helix;

/// The account currently used to send chat messages
/// (client + sender user ID).
pub struct ChatSender {
    inner: RwLock<(Arc<Helix>, String)>,
}

impl ChatSender {
    pub fn new(helix: Arc<Helix>, sender_id: String) -> Arc<Self> {
        Arc::new(Self {
            inner: RwLock::new((helix, sender_id)),
        })
    }

    /// Sends a message to chat with the currently configured sender.
    pub async fn send(&self, broadcaster_id: &str, message: &str) {
        let (helix, sender_id) = {
            let guard = self.inner.read().await;
            (Arc::clone(&guard.0), guard.1.clone())
        };
        if let Err(e) = helix
            .send_chat_message(broadcaster_id, &sender_id, message)
            .await
        {
            tracing::warn!("Failed to send chat message: {e}");
        }
    }

    /// Switches the sender (used when toggling dual-account mode).
    pub async fn set_sender(&self, helix: Arc<Helix>, sender_id: String) {
        let mut guard = self.inner.write().await;
        *guard = (helix, sender_id);
    }
}
