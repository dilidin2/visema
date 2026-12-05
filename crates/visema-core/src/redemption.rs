//! Handles Channel Points redemption events from EventSub.
//!
//! Routes events through validation → queue → broadcast, and manages the
//! redemption lifecycle (fulfil/cancel) via the Helix API.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use tokio::sync::{Mutex, RwLock};

use crate::chat_sender::ChatSender;
use crate::config::{AudioConfig, GifConfig};
use crate::eventsub::RedemptionEvent;
use crate::helix::{self, Helix};
use crate::queue::{MediaItem, MediaQueue};
use crate::validator::{validate_audio, validate_gif, SoundsIndex};

/// Local registry of reward IDs created by this app.
///
/// On-disk format (identical to the Python original):
/// `{"gif_reward_id": "...", "sound_reward_id": "..."}`.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct RewardsRegistry {
    #[serde(default)]
    pub gif_reward_id: String,
    #[serde(default)]
    pub sound_reward_id: String,
}

/// Handles redemption events for one broadcaster channel.
pub struct RedemptionHandler {
    /// Broadcaster client — reward management (list/create/fulfil/cancel).
    helix: Arc<Helix>,
    /// Shared chat output channel (sender swappable at runtime when the
    /// user toggles dual-account mode).
    sender: Arc<ChatSender>,
    queue: Arc<MediaQueue>,
    sounds: Arc<RwLock<SoundsIndex>>,
    target_channel_id: String,
    reward_gif_name: String,
    reward_sound_name: String,
    reward_gif_cost: u32,
    reward_sound_cost: u32,
    reward_gif_id: Arc<Mutex<Option<String>>>,
    reward_sound_id: Arc<Mutex<Option<String>>>,
    /// Whether each reward was created by this app (can be fulfilled/cancelled).
    gif_reward_owned: Arc<AtomicBool>,
    sound_reward_owned: Arc<AtomicBool>,
    gif_settings: GifConfig,
    audio_settings: AudioConfig,
    rewards_registry_path: PathBuf,
}

impl RedemptionHandler {
    // 12 arguments mirrors the Python handler's constructor; a config struct
    // would add indirection without reducing the information passed in.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        helix: Arc<Helix>,
        sender: Arc<ChatSender>,
        queue: Arc<MediaQueue>,
        sounds: Arc<RwLock<SoundsIndex>>,
        target_channel_id: String,
        reward_gif_name: String,
        reward_sound_name: String,
        reward_gif_cost: u32,
        reward_sound_cost: u32,
        gif_settings: GifConfig,
        audio_settings: AudioConfig,
        rewards_registry_path: PathBuf,
    ) -> Self {
        tracing::info!("RedemptionHandler — target_channel_id={target_channel_id}");
        Self {
            helix,
            sender,
            queue,
            sounds,
            target_channel_id,
            reward_gif_name,
            reward_sound_name,
            reward_gif_cost,
            reward_sound_cost,
            reward_gif_id: Arc::new(Mutex::new(None)),
            reward_sound_id: Arc::new(Mutex::new(None)),
            gif_reward_owned: Arc::new(AtomicBool::new(false)),
            sound_reward_owned: Arc::new(AtomicBool::new(false)),
            gif_settings,
            audio_settings,
            rewards_registry_path,
        }
    }

    /// Fetches custom reward IDs from the Twitch API and checks ownership.
    pub async fn resolve_reward_ids(&self) {
        let registry = self.load_rewards_registry();

        let rewards = match self.helix.get_rewards(&self.target_channel_id).await {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("Failed to fetch channel points rewards: {e}");
                return;
            }
        };

        for reward in &rewards {
            if reward.title == self.reward_gif_name {
                *self.reward_gif_id.lock().await = Some(reward.id.clone());
                self.gif_reward_owned
                    .store(registry.gif_reward_id == reward.id, Ordering::SeqCst);
                tracing::info!(
                    "Resolved GIF reward ID: {} (owned={})",
                    reward.id,
                    self.gif_reward_owned.load(Ordering::SeqCst)
                );
            } else if reward.title == self.reward_sound_name {
                *self.reward_sound_id.lock().await = Some(reward.id.clone());
                self.sound_reward_owned
                    .store(registry.sound_reward_id == reward.id, Ordering::SeqCst);
                tracing::info!(
                    "Resolved audio reward ID: {} (owned={})",
                    reward.id,
                    self.sound_reward_owned.load(Ordering::SeqCst)
                );
            }
        }

        if self.reward_gif_id.lock().await.is_none() {
            tracing::warn!("GIF reward '{}' not found on channel", self.reward_gif_name);
        }
        if self.reward_sound_id.lock().await.is_none() {
            tracing::warn!(
                "Audio reward '{}' not found on channel",
                self.reward_sound_name
            );
        }

        // Warn about manually-created rewards that can't be managed via API.
        let gif_id = self.reward_gif_id.lock().await.clone();
        let sound_id = self.reward_sound_id.lock().await.clone();
        if gif_id.is_some() && !self.gif_reward_owned.load(Ordering::SeqCst) {
            tracing::warn!(
                "Reward '{}' exists but was not created by this app. \
                 fulfill/cancel via API will not work. \
                 To fix: delete the reward from the Twitch dashboard and restart the app — \
                 it will be recreated automatically.",
                self.reward_gif_name
            );
        }
        if sound_id.is_some() && !self.sound_reward_owned.load(Ordering::SeqCst) {
            tracing::warn!(
                "Reward '{}' exists but was not created by this app. \
                 fulfill/cancel via API will not work. \
                 To fix: delete the reward from the Twitch dashboard and restart the app — \
                 it will be recreated automatically.",
                self.reward_sound_name
            );
        }
    }

    fn load_rewards_registry(&self) -> RewardsRegistry {
        if self.rewards_registry_path.exists() {
            if let Ok(content) = std::fs::read_to_string(&self.rewards_registry_path) {
                if let Ok(registry) = serde_json::from_str::<RewardsRegistry>(&content) {
                    return registry;
                }
            }
            tracing::warn!("Failed to load rewards registry, starting fresh");
        }
        RewardsRegistry::default()
    }

    fn save_rewards_registry(&self, registry: &RewardsRegistry) {
        match serde_json::to_string_pretty(registry) {
            Ok(content) => {
                if std::fs::write(&self.rewards_registry_path, content).is_ok() {
                    tracing::info!("Saved rewards registry");
                } else {
                    tracing::warn!("Failed to save rewards registry");
                }
            }
            Err(e) => tracing::warn!("Failed to serialize rewards registry: {e}"),
        }
    }

    async fn create_reward(&self, title: &str, cost: u32, prompt: &str) -> Option<String> {
        match self
            .helix
            .create_reward(&self.target_channel_id, title, cost, prompt)
            .await
        {
            Ok(reward_id) => {
                tracing::info!("Created reward '{title}' (id={reward_id}, cost={cost})");
                Some(reward_id)
            }
            Err(e) => {
                tracing::error!("Failed to create reward '{title}': {e}");
                None
            }
        }
    }

    /// Creates rewards via the API if they don't exist yet.
    pub async fn ensure_rewards_exist(&self) {
        let mut registry = self.load_rewards_registry();

        if self.reward_gif_id.lock().await.is_none() {
            if let Some(reward_id) = self
                .create_reward(
                    &self.reward_gif_name,
                    self.reward_gif_cost,
                    "Incolla il link diretto di una GIF da Giphy (i.giphy.com o media.giphy.com)",
                )
                .await
            {
                *self.reward_gif_id.lock().await = Some(reward_id.clone());
                registry.gif_reward_id = reward_id;
                self.gif_reward_owned.store(true, Ordering::SeqCst);
            }
        }

        if self.reward_sound_id.lock().await.is_none() {
            if let Some(reward_id) = self
                .create_reward(
                    &self.reward_sound_name,
                    self.reward_sound_cost,
                    "Scrivi il nome del suono. Usa !soundlist per la lista.",
                )
                .await
            {
                *self.reward_sound_id.lock().await = Some(reward_id.clone());
                registry.sound_reward_id = reward_id;
                self.sound_reward_owned.store(true, Ordering::SeqCst);
            }
        }

        if !registry.gif_reward_id.is_empty() || !registry.sound_reward_id.is_empty() {
            self.save_rewards_registry(&registry);
        }
    }

    /// Processes a single redemption event.
    pub async fn on_redemption(&self, event: RedemptionEvent) {
        tracing::info!(
            "Redemption from {} (reward={}, input='{}')",
            event.user_login,
            event.reward_id,
            event.user_input
        );

        let gif_id = self.reward_gif_id.lock().await.clone();
        let sound_id = self.reward_sound_id.lock().await.clone();
        if Some(event.reward_id.clone()) == gif_id {
            self.handle_gif(&event).await;
        } else if Some(event.reward_id.clone()) == sound_id {
            self.handle_audio(&event).await;
        } else {
            tracing::warn!("Unknown reward ID: {}", event.reward_id);
        }
    }

    /// Validates and enqueues a GIF redemption.
    async fn handle_gif(&self, event: &RedemptionEvent) {
        let Some(validated_url) =
            validate_gif(&event.user_input, &self.gif_settings.allowed_domains)
        else {
            self.cancel_redemption(
                &event.id,
                &event.reward_id,
                &event.user_login,
                "❌ Invalid GIF URL. Use a direct Giphy CDN link (i.giphy.com or media.giphy.com). \
                 Right-click a GIF on giphy.com → 'Copy Image Address'.",
            )
            .await;
            return;
        };

        if self.queue.is_full().await {
            self.cancel_redemption(
                &event.id,
                &event.reward_id,
                &event.user_login,
                "⏳ Queue is full, please try again later!",
            )
            .await;
            return;
        }

        let item = MediaItem::Gif {
            url: validated_url,
            duration_secs: self.gif_settings.display_duration_seconds,
            user: event.user_login.clone(),
        };

        if self.queue.enqueue(item).await {
            self.fulfill_redemption(&event.id, &event.reward_id).await;
        } else {
            self.cancel_redemption(
                &event.id,
                &event.reward_id,
                &event.user_login,
                "⏳ Queue is full, please try again later!",
            )
            .await;
        }
    }

    /// Validates and enqueues an audio redemption.
    async fn handle_audio(&self, event: &RedemptionEvent) {
        let index = self.sounds.read().await;
        let resolved_path = validate_audio(&event.user_input, &index);
        drop(index);

        let Some(resolved_path) = resolved_path else {
            self.cancel_redemption(
                &event.id,
                &event.reward_id,
                &event.user_login,
                &format!(
                    "❌ Sound '{}' not found. Use !soundlist to see available sounds.",
                    event.user_input
                ),
            )
            .await;
            return;
        };

        if self.queue.is_full().await {
            self.cancel_redemption(
                &event.id,
                &event.reward_id,
                &event.user_login,
                "⏳ Queue is full, please try again later!",
            )
            .await;
            return;
        }

        let file_name = resolved_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let src = format!("/sounds/{file_name}");

        let item = MediaItem::Audio {
            src,
            volume: self.audio_settings.volume,
            user: event.user_login.clone(),
        };

        if self.queue.enqueue(item).await {
            self.fulfill_redemption(&event.id, &event.reward_id).await;
        } else {
            self.cancel_redemption(
                &event.id,
                &event.reward_id,
                &event.user_login,
                "⏳ Queue is full, please try again later!",
            )
            .await;
        }
    }

    /// Marks a redemption as fulfilled. Uses the broadcaster client.
    async fn fulfill_redemption(&self, redemption_id: &str, reward_id: &str) {
        // Skip rewards not created by this app — the API can't manage them.
        let gif_id = self.reward_gif_id.lock().await.clone();
        let sound_id = self.reward_sound_id.lock().await.clone();
        let gif_owned = self.gif_reward_owned.load(Ordering::SeqCst);
        let sound_owned = self.sound_reward_owned.load(Ordering::SeqCst);
        if Some(reward_id) == gif_id.as_deref() && !gif_owned {
            return;
        }
        if Some(reward_id) == sound_id.as_deref() && !sound_owned {
            return;
        }

        tracing::debug!("Fulfill redemption {redemption_id}");
        match self
            .helix
            .update_redemption_status(
                &self.target_channel_id,
                reward_id,
                redemption_id,
                helix::redemption_status::FULFILLED,
            )
            .await
        {
            Ok(()) => {}
            Err(e) => {
                if e.contains("must match the client ID used to create")
                    || e.contains("UNFULFILLED")
                {
                    tracing::error!(
                        "Fulfill failed for {redemption_id}: reward was likely created by a \
                         different account/app.\nFix: delete the rewards from Twitch dashboard, \
                         delete rewards.json, restart."
                    );
                } else {
                    tracing::warn!("Could not fulfill redemption {redemption_id}: {e}");
                }
            }
        }
    }

    /// Cancels a redemption (refunds points) and posts the reason in chat.
    async fn cancel_redemption(
        &self,
        redemption_id: &str,
        reward_id: &str,
        user_login: &str,
        reason: &str,
    ) {
        let gif_id = self.reward_gif_id.lock().await.clone();
        let sound_id = self.reward_sound_id.lock().await.clone();
        let gif_owned = self.gif_reward_owned.load(Ordering::SeqCst);
        let sound_owned = self.sound_reward_owned.load(Ordering::SeqCst);
        let is_owned = (Some(reward_id) == gif_id.as_deref() && gif_owned)
            || (Some(reward_id) == sound_id.as_deref() && sound_owned);

        if is_owned {
            tracing::debug!("Cancel redemption {redemption_id}");
            match self
                .helix
                .update_redemption_status(
                    &self.target_channel_id,
                    reward_id,
                    redemption_id,
                    helix::redemption_status::CANCELED,
                )
                .await
            {
                Ok(()) => {
                    tracing::info!("Canceled redemption for {user_login}: {reason}")
                }
                Err(e) => {
                    if e.contains("must match the client ID used to create")
                        || e.contains("UNFULFILLED")
                    {
                        tracing::error!(
                            "Cancel failed for {redemption_id}: reward was likely created by a \
                             different account/app.\nFix: delete the rewards from Twitch dashboard, \
                             delete rewards.json, restart."
                        );
                    } else {
                        tracing::warn!("Could not cancel redemption {redemption_id}: {e}");
                    }
                }
            }
        } else {
            tracing::warn!(
                "Cannot cancel redemption for {user_login} (reward not created by this app). \
                 Reason: {reason}"
            );
        }

        self.send_chat_message(reason).await;
    }

    /// Sends a message to chat (through the shared, swappable sender).
    async fn send_chat_message(&self, message: &str) {
        self.sender.send(&self.target_channel_id, message).await;
    }
}
