//! Shared application state, readable from the bot tasks and from any
//! external frontend.
//!
//! Mutations (e.g. clearing the queue) go through the same public methods
//! the bot uses.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::RwLock;

use crate::config::Config;
use crate::overlay::WsManager;
use crate::queue::MediaQueue;
use crate::validator::SoundsIndex;

/// Connection status of one account or the EventSub session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConnStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Failed,
}

impl ConnStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConnStatus::Disconnected => "disconnected",
            ConnStatus::Connecting => "connecting",
            ConnStatus::Connected => "connected",
            ConnStatus::Failed => "failed",
        }
    }
}

/// Status of one Twitch account (broadcaster or bot).
#[derive(Debug, Clone, Default)]
pub struct AccountInfo {
    pub name: Option<String>,
    pub id: Option<String>,
    pub status: ConnStatus,
}

/// A single entry in the rolling event log.
#[derive(Debug, Clone)]
pub struct LogEntry {
    /// Local time, `HH:MM:SS`.
    pub time: String,
    /// `info`, `warn` or `error`.
    pub level: String,
    pub message: String,
}

/// Maximum number of entries kept in the rolling event log.
const MAX_LOG_ENTRIES: usize = 200;

/// Shared application state.
pub struct AppState {
    pub broadcaster: Arc<RwLock<AccountInfo>>,
    /// Present only in dual-account mode (`--bot` or enabled at runtime).
    pub bot: Arc<RwLock<Option<AccountInfo>>>,
    /// `true` while dual-account mode is active. Doubles as the double-click
    /// guard for mode-switch calls.
    pub bot_mode: Arc<AtomicBool>,
    pub eventsub_status: Arc<RwLock<ConnStatus>>,
    /// Number of overlay WebSocket clients currently connected.
    pub overlay_clients: Arc<AtomicUsize>,
    /// The overlay WebSocket manager (queue broadcasts go through it).
    pub ws_manager: Arc<WsManager>,
    pub queue: Arc<MediaQueue>,
    pub sounds: Arc<RwLock<SoundsIndex>>,
    /// Rolling log of redemptions, cancellations and chat responses. Std mutex:
    /// [`AppState::log`] is synchronous.
    pub events: Arc<std::sync::Mutex<VecDeque<LogEntry>>>,
    /// Set while a Device Code Flow is running (code + URL).
    pub started_at: Instant,
    pub config: Config,
    /// XDG config directory (token files and the rewards registry live here).
    pub config_dir: PathBuf,
}

impl AppState {
    /// The XDG config directory.
    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    /// Appends an entry to the rolling event log (capped at 200 entries).
    pub fn log(&self, level: &str, message: &str) {
        let time = chrono::Local::now().format("%H:%M:%S").to_string();
        let mut events = self.events.lock().unwrap();
        events.push_back(LogEntry {
            time,
            level: level.to_string(),
            message: message.to_string(),
        });
        if events.len() > MAX_LOG_ENTRIES {
            let excess = events.len() - MAX_LOG_ENTRIES;
            events.drain(..excess);
        }
    }

    /// Uptime as a human-readable string (`H:MM:SS`).
    pub fn uptime(&self) -> String {
        let secs = self.started_at.elapsed().as_secs();
        format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conn_status_strings() {
        assert_eq!(ConnStatus::Disconnected.as_str(), "disconnected");
        assert_eq!(ConnStatus::Connecting.as_str(), "connecting");
        assert_eq!(ConnStatus::Connected.as_str(), "connected");
        assert_eq!(ConnStatus::Failed.as_str(), "failed");
    }
}
