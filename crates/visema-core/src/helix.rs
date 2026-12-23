//! Minimal Twitch Helix REST API client.
//!
//! Endpoints used:
//! - `GET   /helix/users`       — resolve the authenticated user
//! - `GET   /helix/channel_points/custom_rewards` — list channel custom rewards
//! - `POST  /helix/channel_points/custom_rewards` — create a custom reward
//! - `PATCH /helix/channel_points/custom_rewards/redemptions` — fulfil/cancel
//!   redemptions
//! - `POST  /helix/chat/messages` — send a chat message
//! - `POST  /helix/eventsub/subscriptions` — bind a subscription to an
//!   EventSub WebSocket session
//!
//! Note: Twitch renamed the Channel Points rewards endpoints from
//! `/helix/rewards` to `/helix/channel_points/custom_rewards` (2026); in the
//! new API `broadcaster_id`/`reward_id`/redemption `id` are query
//! parameters, not body fields.
//!
//! Every request carries the `Authorization: Bearer <token>` and
//! `Client-Id` headers. On HTTP 401 the access token is refreshed once and
//! the request retried.

use std::sync::Arc;

use crate::auth::TokenManager;

const API_BASE: &str = "https://api.twitch.tv/helix";

/// A Twitch user (subset of the Helix response).
#[derive(Debug, Clone)]
pub struct User {
    pub login: String,
    pub id: String,
}

/// A channel custom reward (subset of the Helix response).
#[derive(Debug, Clone)]
pub struct Reward {
    pub id: String,
    pub title: String,
    pub cost: u32,
}

/// Redemption status values accepted by `PATCH /helix/rewards`.
pub mod redemption_status {
    pub const FULFILLED: &str = "FULFILLED";
    pub const CANCELED: &str = "CANCELED";
}

enum CallError {
    /// HTTP 401 — recoverable by refreshing the token.
    Unauthorized,
    Other(String),
}

impl std::fmt::Debug for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Unauthorized => write!(f, "Unauthorized (401)"),
            CallError::Other(msg) => write!(f, "Other({msg})"),
        }
    }
}

/// Helix API client bound to one account's token manager.
pub struct Helix {
    http: reqwest::Client,
    client_id: String,
    tokens: Arc<TokenManager>,
}

impl Helix {
    pub fn new(client_id: String, tokens: Arc<TokenManager>) -> Self {
        Self {
            http: reqwest::Client::new(),
            client_id,
            tokens,
        }
    }

    pub fn tokens(&self) -> &Arc<TokenManager> {
        &self.tokens
    }

    /// Executes a Helix request, refreshing the token once on HTTP 401.
    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, String> {
        let token = self.tokens.valid_token().await?;
        match self.do_call(&token, method.clone(), path, body).await {
            Ok(v) => Ok(v),
            Err(CallError::Unauthorized) => {
                tracing::warn!("Helix 401 on {path} — refreshing token and retrying once");
                let token = self.tokens.refresh_token().await?;
                self.do_call(&token, method, path, body)
                    .await
                    .map_err(|e| match e {
                        CallError::Unauthorized => "still unauthorized after token refresh".into(),
                        CallError::Other(msg) => msg,
                    })
            }
            Err(CallError::Other(msg)) => Err(msg),
        }
    }

    async fn do_call(
        &self,
        token: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<&serde_json::Value>,
    ) -> Result<serde_json::Value, CallError> {
        let url = format!("{API_BASE}{path}");
        let mut req = self
            .http
            .request(method, &url)
            .bearer_auth(token)
            .header("Client-Id", self.client_id.as_str());
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| CallError::Other(format!("request failed: {e}")))?;

        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(CallError::Unauthorized);
        }
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            return Err(CallError::Other(format!("HTTP {status}: {text}")));
        }

        // 204 No Content (e.g. successful chat message) has no body.
        if resp.content_length() == Some(0) {
            return Ok(serde_json::Value::Null);
        }
        resp.json::<serde_json::Value>()
            .await
            .map_err(|e| CallError::Other(format!("response is not valid JSON: {e}")))
    }

    /// Resolves the authenticated user (`GET /helix/users` with no params).
    pub async fn get_me(&self) -> Result<User, String> {
        let v = self.call(reqwest::Method::GET, "/users", None).await?;
        let user = v
            .get("data")
            .and_then(|d| d.get(0))
            .ok_or("no user in /helix/users response")?;
        let login = user
            .get("login")
            .and_then(|l| l.as_str())
            .ok_or("no login in user response")?
            .to_string();
        let id = user
            .get("id")
            .and_then(|i| i.as_str())
            .ok_or("no id in user response")?
            .to_string();
        Ok(User { login, id })
    }

    /// Lists the channel's custom rewards.
    pub async fn get_rewards(&self, broadcaster_id: &str) -> Result<Vec<Reward>, String> {
        let path = format!("/channel_points/custom_rewards?broadcaster_id={broadcaster_id}");
        let v = self.call(reqwest::Method::GET, &path, None).await?;
        let mut rewards = Vec::new();
        if let Some(items) = v.get("data").and_then(|d| d.as_array()) {
            for item in items {
                let id = match item.get("id").and_then(|i| i.as_str()) {
                    Some(s) => s.to_string(),
                    None => continue,
                };
                let title = match item.get("title").and_then(|t| t.as_str()) {
                    Some(s) => s.to_string(),
                    None => continue,
                };
                let cost = item.get("cost").and_then(|c| c.as_u64()).unwrap_or(0) as u32;
                rewards.push(Reward { id, title, cost });
            }
        }
        Ok(rewards)
    }

    /// Creates a custom reward. Returns the new reward ID.
    pub async fn create_reward(
        &self,
        broadcaster_id: &str,
        title: &str,
        cost: u32,
        prompt: &str,
    ) -> Result<String, String> {
        let path = format!("/channel_points/custom_rewards?broadcaster_id={broadcaster_id}");
        let body = serde_json::json!({
            "title": title,
            "cost": cost,
            "prompt": prompt,
            "is_enabled": true,
            "is_user_input_required": true,
            "should_redemptions_skip_request_queue": false,
        });
        let v = self.call(reqwest::Method::POST, &path, Some(&body)).await?;
        let id = v
            .get("data")
            .and_then(|d| d.get(0))
            .and_then(|r| r.get("id"))
            .and_then(|i| i.as_str())
            .ok_or("no reward id in create response")?
            .to_string();
        Ok(id)
    }

    /// Updates the status of a redemption (`FULFILLED` or `CANCELED`).
    pub async fn update_redemption_status(
        &self,
        broadcaster_id: &str,
        reward_id: &str,
        redemption_id: &str,
        status: &str,
    ) -> Result<(), String> {
        let path = format!(
            "/channel_points/custom_rewards/redemptions?broadcaster_id={broadcaster_id}\
             &reward_id={reward_id}&id={redemption_id}"
        );
        let body = serde_json::json!({ "status": status });
        self.call(reqwest::Method::PATCH, &path, Some(&body))
            .await?;
        Ok(())
    }

    /// Creates an EventSub subscription bound to a WebSocket session
    /// (`POST /helix/eventsub/subscriptions`, transport = websocket).
    /// Returns the subscription ID.
    pub async fn create_eventsub_websocket_subscription(
        &self,
        event_type: &str,
        condition: &serde_json::Value,
        session_id: &str,
    ) -> Result<String, String> {
        let body = serde_json::json!({
            "type": event_type,
            "version": "1",
            "condition": condition,
            "transport": {
                "method": "websocket",
                "session_id": session_id,
            },
        });
        let v = self
            .call(
                reqwest::Method::POST,
                "/eventsub/subscriptions",
                Some(&body),
            )
            .await?;
        let id = v
            .get("data")
            .and_then(|d| d.get(0))
            .and_then(|s| s.get("id"))
            .and_then(|i| i.as_str())
            .ok_or("no subscription id in response")?
            .to_string();
        Ok(id)
    }

    /// Deletes one subscription by id (`DELETE /helix/eventsub/subscriptions?id=...`).
    ///
    /// Only ever called with an id this process recorded as its own: deleting
    /// a subscription that looks abandoned cuts the live feed of every other
    /// bot listening to the same channel.
    pub async fn delete_eventsub_subscription(&self, id: &str) -> Result<(), String> {
        let path = format!("/eventsub/subscriptions?id={id}");
        self.call(reqwest::Method::DELETE, &path, None).await?;
        Ok(())
    }

    /// Sends a message to the channel chat (Send Chat Message API).
    pub async fn send_chat_message(
        &self,
        broadcaster_id: &str,
        sender_id: &str,
        message: &str,
    ) -> Result<(), String> {
        let body = serde_json::json!({
            "broadcaster_id": broadcaster_id,
            "sender_id": sender_id,
            "message": message,
        });
        self.call(reqwest::Method::POST, "/chat/messages", Some(&body))
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redemption_status_values_match_api() {
        assert_eq!(redemption_status::FULFILLED, "FULFILLED");
        assert_eq!(redemption_status::CANCELED, "CANCELED");
    }
}
