//! Twitch authentication: thin adapter over the shared `twitch-auth` crate.
//!
//! Tokens live in the fleet store (`~/.local/state/argus/tokens/`), owned by
//! twitch-auth (lock + rotating refresh + atomic write). There is no local
//! token file and no local Device Code Flow: on first run
//! `twitch_auth::ensure_login` bootstraps the flow automatically, so a
//! standalone visema binary works with no hub and no CLI installed.

/// Scopes needed for the broadcaster account:
/// - channel:read:redemptions / channel:manage:redemptions -> Channel Points
///   redemptions
/// - user:read:chat -> subscribe to channel.chat.message via EventSub
/// - user:write:chat -> send messages via the Send Chat Message API
pub const BROADCASTER_SCOPES: [&str; 4] = [
    "channel:read:redemptions",
    "channel:manage:redemptions",
    "user:read:chat",
    "user:write:chat",
];

/// The bot account (dual-account mode): the scopes from the official
/// Twitch chatbot guide -- `user:bot` lets the app act as the bot user,
/// `user:read:chat` allows subscribing to `channel.chat.message` on
/// another channel, `user:write:chat` allows sending messages via the
/// Send Chat Message API.
pub const BOT_SCOPES: [&str; 3] = ["user:bot", "user:read:chat", "user:write:chat"];

/// Holds the token pair for one fleet account, delegating everything to the
/// shared twitch-auth store.
pub struct TokenManager {
    account: twitch_auth::Account,
}

impl TokenManager {
    pub fn new(account: twitch_auth::Account) -> Self {
        Self { account }
    }

    /// Returns `true` if the shared store has a token for this account.
    pub fn has_stored_tokens(&self) -> bool {
        twitch_auth::store::load(self.account).is_some()
    }

    /// Returns a usable access token, running the Device Code Flow (via the
    /// shared crate) if none is stored.
    pub async fn valid_token(&self) -> Result<String, String> {
        twitch_auth::ensure_login_async(self.account)
            .await
            .map_err(|e| e.to_string())
    }

    /// Refreshes through the shared store (lock + rotate + atomic write).
    pub async fn refresh_token(&self) -> Result<String, String> {
        twitch_auth::refresh_async(self.account)
            .await
            .map(|d| d.access_token)
            .map_err(|e| e.to_string())
    }

    /// Writes a token pair into the shared store (locked, atomic).
    pub async fn set_tokens(&self, access: String, refresh: String) {
        let account = self.account;
        if let Some(mut t) = twitch_auth::store::load(account) {
            t.access_token = access.clone();
            t.refresh_token = refresh.clone();
            let _ = twitch_auth::store::with_lock(account, || {
                twitch_auth::store::save_unlocked(account, &t)
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn broadcaster_scopes_match_python_original() {
        // The Python REQUIRED_SCOPES list, in order.
        assert_eq!(
            BROADCASTER_SCOPES,
            [
                "channel:read:redemptions",
                "channel:manage:redemptions",
                "user:read:chat",
                "user:write:chat"
            ]
        );
    }
}
