//! Chat command listener for `!gif`, `!sound`, and `!soundlist`.
//!
//! Receives chat messages via EventSub (`channel.chat.message`) and responds
//! using the Send Chat Message API — no IRC dependency, unified under
//! EventSub just like redemption handling.

use std::sync::Arc;
use tokio::sync::RwLock;

use crate::chat_sender::ChatSender;
use crate::config::CommandsConfig;
use crate::eventsub::ChatEvent;
use crate::validator::SoundsIndex;

/// Handles chat commands received via EventSub.
pub struct ChatHandler {
    /// Shared chat output channel (sender swappable at runtime when the
    /// user toggles dual-account mode).
    sender: Arc<ChatSender>,
    target_channel_id: String,
    commands: CommandsConfig,
    sounds: Arc<RwLock<SoundsIndex>>,
}

impl ChatHandler {
    pub fn new(
        sender: Arc<ChatSender>,
        target_channel_id: String,
        commands: CommandsConfig,
        sounds: Arc<RwLock<SoundsIndex>>,
    ) -> Self {
        Self {
            sender,
            target_channel_id,
            commands,
            sounds,
        }
    }

    /// Parses a chat message and, if it is a known command, responds in chat.
    /// Regular chat is ignored.
    pub async fn on_chat_message(&self, event: &ChatEvent) {
        tracing::debug!(
            "Chat message from {}: {}",
            event.chatter_user_login,
            event.message
        );
        let message_text = event.message.trim();

        // Quick check: skip messages that don't start with !
        let Some(rest) = message_text.strip_prefix('!') else {
            return;
        };

        // Extract command and arguments (Python:
        // re.match(r"^!(\w+)(?:\s+(.*))?$", ..., re.IGNORECASE)).
        let (command, _args) = match rest.find(char::is_whitespace) {
            Some(i) => (rest[..i].to_lowercase(), rest[i..].trim()),
            None => (rest.to_lowercase(), ""),
        };
        // \w+ in the original is word characters only.
        if command.is_empty()
            || !command
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return;
        }

        match command.as_str() {
            "gif" => {
                self.respond(&event.chatter_user_login, &self.commands.gif_response)
                    .await
            }
            "sound" => {
                self.respond(&event.chatter_user_login, &self.commands.sound_response)
                    .await
            }
            "soundlist" => self.handle_soundlist(&event.chatter_user_login).await,
            // Unknown command — ignore silently.
            _ => {}
        }
    }

    /// Sends a response to chat, pinging the sender.
    async fn respond(&self, sender_login: &str, response: &str) {
        let message = format!("@{sender_login}: {}", response.trim());
        self.sender.send(&self.target_channel_id, &message).await;
    }

    /// Handles the `!soundlist` command.
    async fn handle_soundlist(&self, sender_login: &str) {
        let names = {
            let index = self.sounds.read().await;
            index.names()
        };

        if names.is_empty() {
            self.respond(sender_login, "🔊 No audio files in the list!")
                .await;
            return;
        }

        if self.commands.soundlist_response != "auto" {
            self.respond(sender_login, &self.commands.soundlist_response)
                .await;
            return;
        }

        let sound_list = names.join(", ");
        self.respond(sender_login, &format!("🔊 Available sounds: {sound_list}"))
            .await;
    }
}

#[cfg(test)]
mod tests {
    /// Checks the command-parsing rules without a live Helix client.
    fn parse(message: &str) -> Option<String> {
        let message_text = message.trim();
        let rest = message_text.strip_prefix('!')?;
        let command = match rest.find(char::is_whitespace) {
            Some(i) => rest[..i].to_lowercase(),
            None => rest.to_lowercase(),
        };
        if command.is_empty()
            || !command
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return None;
        }
        Some(command)
    }

    #[test]
    fn parses_known_commands_case_insensitively() {
        assert_eq!(parse("!gif"), Some("gif".into()));
        assert_eq!(parse("!GIF"), Some("gif".into()));
        assert_eq!(parse("!sound"), Some("sound".into()));
        assert_eq!(parse("!soundlist"), Some("soundlist".into()));
        assert_eq!(parse("!SoundList extra args"), Some("soundlist".into()));
    }

    #[test]
    fn rejects_non_commands() {
        assert_eq!(parse("hello"), None);
        assert_eq!(parse("!"), None);
        assert_eq!(parse("!-bad"), None);
        assert_eq!(parse("!bad cmd"), Some("bad".into())); // unknown but valid word
    }
}
