//! Visema — Twitch Channel Points GIF/Sound overlay bot (Rust port).
//!
//! This crate ports the Python `visema` package to Rust:
//! - `paths` — XDG directory layout
//! - `config` — `config.yaml` + environment loading
//! - `auth` — Device Code Flow + token management
//! - `helix` — Twitch Helix REST API client
//! - `eventsub` — EventSub WebSocket client
//! - `redemption` — redemption handling (validate → queue → fulfil/cancel)
//! - `chat` — chat command handling (`!gif`, `!sound`, `!soundlist`)
//! - `chat_sender` — shared, swappable chat output channel
//! - `queue` — unified FIFO media queue with cooldown
//! - `validator` — GIF URL validation + sounds index
//! - `overlay` — HTTP/WebSocket server for the OBS overlay
//! - `state` — shared application state (accounts, queue, event log)
//!
//! Startup is two-phase so the configuration is fully loaded before the
//! (interactive) Device Code Flow runs:
//! 1. [`VisemaApp::init`] — load config, build the sounds index, create the
//!    queue and shared state. Synchronous, no network access.
//! 2. [`VisemaApp::start`] — start the overlay server and queue worker,
//!    authenticate the Twitch account(s) (Device Code Flow when tokens are
//!    missing) and start the EventSub listeners.
//!
//! Dual-account mode (chat responses sent by a separate bot account) can be
//! enabled at startup (`--bot`) or at runtime
//! ([`VisemaApp::enable_bot_mode`]). In dual mode redemptions are handled on
//! the broadcaster's EventSub connection and chat on the bot's connection,
//! exactly like the Python original.

pub mod auth;
pub mod chat;
pub mod chat_sender;
pub mod config;
pub mod eventsub;
pub mod gateway;
pub mod helix;
pub mod overlay;
pub mod own_subscriptions;
pub mod paths;
pub mod queue;
pub mod redemption;
pub mod state;
pub mod validator;

use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;

use crate::auth::TokenManager;
use crate::chat::ChatHandler;
use crate::chat_sender::ChatSender;
use crate::config::Config;
use crate::eventsub::{EventSub, EventSubEvent};
use crate::helix::Helix;
use crate::overlay::WsManager;
use crate::queue::{AckSignal, Broadcast, MediaQueue};
use crate::redemption::RedemptionHandler;
use crate::state::{AccountInfo, AppState, ConnStatus};
use crate::validator::SoundsIndex;

/// Broadcast implementation that forwards payloads to the overlay WebSocket
/// manager.
struct OverlayBroadcast {
    manager: Arc<WsManager>,
}

#[async_trait::async_trait]
impl Broadcast for OverlayBroadcast {
    async fn send(&self, payload: serde_json::Value) {
        self.manager.broadcast(&payload).await;
    }
}

/// The running application: shared state plus handles to the spawned tasks.
///
/// The token managers are not stored here (except the optional bot one): the
/// `Arc<TokenManager>` instances stay alive through the `Arc<Helix>`
/// references held by the handlers and EventSub tasks.
pub struct VisemaApp {
    pub state: Arc<AppState>,
    overlay_handle: Option<tokio::task::JoinHandle<()>>,
    /// EventSub supervisor tasks. Interior mutability: they are restarted at
    /// runtime when dual-account mode is toggled.
    eventsub_tasks: Arc<std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    broadcaster_helix: Arc<Helix>,
    broadcaster_user_id: String,
    channel_id: String,
    client_id: String,
    /// Shared chat output channel (broadcaster by default, bot in dual mode).
    chat_sender: Arc<ChatSender>,
    redemption_handler: Arc<RedemptionHandler>,
    chat_handler: Arc<ChatHandler>,
    /// Bot token manager, present once dual-account mode has been enabled.
    bot_tokens: Arc<std::sync::Mutex<Option<Arc<TokenManager>>>>,
}

impl VisemaApp {
    /// Phase 1: load config, build the sounds index, create the queue and the
    /// shared state. Synchronous — no network access.
    pub fn init(config_dir: &Path, data_dir: &Path) -> Arc<AppState> {
        let config = Config::load(config_dir, data_dir);
        tracing::info!("Visema starting up...");

        // ── Sounds index ────────────────────────────────────────────────────
        let sounds_dir = config.sounds_dir();
        let mut sounds = SoundsIndex::new();
        sounds.build(&sounds_dir, &config.audio.allowed_extensions);
        let sounds = Arc::new(RwLock::new(sounds));

        // ── WebSocket manager + media queue ─────────────────────────────────
        let audio_ack = AckSignal::new();
        let gif_ack = AckSignal::new();
        let ws_manager = Arc::new(WsManager::new(audio_ack.clone(), gif_ack.clone()));
        let overlay_broadcast = Arc::new(OverlayBroadcast {
            manager: Arc::clone(&ws_manager),
        });
        let max_queue = config.gif.max_queue_size.max(config.audio.max_queue_size);
        let cooldown = Duration::from_secs(
            config
                .gif
                .cooldown_seconds
                .max(config.audio.cooldown_seconds),
        );
        let queue = Arc::new(MediaQueue::new(
            max_queue,
            cooldown,
            overlay_broadcast,
            audio_ack,
            gif_ack,
        ));

        Arc::new(AppState {
            broadcaster: Arc::new(RwLock::new(AccountInfo::default())),
            bot: Arc::new(RwLock::new(None)),
            bot_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            eventsub_status: Arc::new(RwLock::new(ConnStatus::Disconnected)),
            overlay_clients: ws_manager.client_count.clone(),
            ws_manager,
            queue,
            sounds,
            config_dir: config_dir.to_path_buf(),
            events: Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new())),
            started_at: std::time::Instant::now(),
            config,
        })
    }

    /// Phase 2: start the overlay server and queue worker, authenticate the
    /// Twitch account(s) and start the EventSub listeners.
    ///
    /// Blocks while the Device Code Flow runs (first launch); the prompt is
    /// printed to the terminal.
    pub async fn start(state: Arc<AppState>, use_bot: bool) -> Result<Arc<Self>, String> {
        let config = &state.config;

        // ── Overlay server ──────────────────────────────────────────────────
        let overlay_app = crate::overlay::router(
            Arc::clone(&state.ws_manager),
            config.sounds_dir(),
            config.overlay.position.clone(),
            config.gif.size_percent,
        );
        let listen_addr = std::net::SocketAddr::new(
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            config.overlay.port,
        );
        let listener = tokio::net::TcpListener::bind(listen_addr)
            .await
            .map_err(|e| {
                format!(
                    "failed to bind overlay port {}: {e} (is another Visema instance running?)",
                    config.overlay.port
                )
            })?;
        tracing::info!(
            "Overlay server running at http://127.0.0.1:{}",
            config.overlay.port
        );
        tracing::info!(
            "Overlay page: http://127.0.0.1:{}/overlay",
            config.overlay.port
        );
        tracing::info!(
            "WebSocket endpoint: ws://localhost:{}/ws",
            config.overlay.port
        );
        let overlay_handle = Some(tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, overlay_app).await {
                tracing::error!("Overlay server error: {e}");
            }
        }));

        // ── Queue worker ────────────────────────────────────────────────────
        let queue_for_task = Arc::clone(&state.queue);
        tokio::spawn(async move {
            queue_for_task.run().await;
        });

        // ── Broadcaster account ─────────────────────────────────────────────
        let broadcaster_tokens = Arc::new(TokenManager::new(twitch_auth::Account::Broadcaster));

        if use_bot && !broadcaster_tokens.has_stored_tokens() {
            return Err("Broadcaster account not logged in. \
                  Run `twitch-auth login broadcaster` (or use the Argus hub), \
                  or run without --bot first: visema bootstraps the login itself."
                .into());
        }

        let helix_broadcaster = Arc::new(Helix::new(
            config.twitch_client_id.clone(),
            Arc::clone(&broadcaster_tokens),
        ));

        if broadcaster_tokens.has_stored_tokens() {
            tracing::info!("✓ Broadcaster connected automatically (saved tokens loaded)");
        } else {
            tracing::warn!("No broadcaster tokens found — starting Device Code Flow");
            state.log(
                "warn",
                "Starting Device Code Flow for the broadcaster account",
            );
        }
        broadcaster_tokens
            .valid_token()
            .await
            .map_err(|e| format!("Failed to authenticate broadcaster: {e}"))?;

        let user = helix_broadcaster
            .get_me()
            .await
            .map_err(|e| format!("Failed to resolve broadcaster info: {e}"))?;
        tracing::info!("Broadcaster: {} (ID: {})", user.login, user.id);
        state.log("info", &format!("Broadcaster connected: {}", user.login));
        {
            let mut b = state.broadcaster.write().await;
            b.name = Some(user.login.clone());
            b.id = Some(user.id.clone());
            b.status = ConnStatus::Connected;
        }
        let broadcaster_user_id = user.id.clone();
        let channel_id = user.id.clone();

        // ── Shared chat output channel ──────────────────────────────────────
        // Broadcaster by default; switched to the bot when dual-account mode
        // is enabled (at startup with --bot, or at runtime).
        let chat_sender =
            ChatSender::new(Arc::clone(&helix_broadcaster), broadcaster_user_id.clone());

        // ── Handlers ────────────────────────────────────────────────────────
        let redemption_handler = Arc::new(RedemptionHandler::new(
            Arc::clone(&helix_broadcaster),
            Arc::clone(&chat_sender),
            Arc::clone(&state.queue),
            Arc::clone(&state.sounds),
            user.id.clone(),
            config.twitch.reward_gif.clone(),
            config.twitch.reward_sound.clone(),
            config.twitch.reward_gif_cost,
            config.twitch.reward_sound_cost,
            config.gif.clone(),
            config.audio.clone(),
            state.config_dir().join("rewards.json"),
        ));

        let chat_handler = Arc::new(ChatHandler::new(
            Arc::clone(&chat_sender),
            user.id.clone(),
            config.commands.clone(),
            Arc::clone(&state.sounds),
        ));

        // ── Bot account (dual-account mode at startup) ──────────────────────
        let mut bot_tokens_opt: Option<Arc<TokenManager>> = None;
        if use_bot {
            tracing::info!("Dual-account mode (--bot): broadcaster + bot");
            let bot_tokens = Arc::new(TokenManager::new(twitch_auth::Account::Bot));
            if bot_tokens.has_stored_tokens() {
                tracing::info!("✓ Bot connected automatically (saved tokens loaded)");
            } else {
                tracing::warn!("No bot tokens found — starting Device Code Flow for the bot");
                state.log("warn", "Starting Device Code Flow for the bot account");
            }
            bot_tokens
                .valid_token()
                .await
                .map_err(|e| format!("Failed to authenticate bot: {e}"))?;

            let bot_helix = Arc::new(Helix::new(
                config.twitch_client_id.clone(),
                Arc::clone(&bot_tokens),
            ));
            let bot_user = bot_helix
                .get_me()
                .await
                .map_err(|e| format!("Failed to resolve bot info: {e}"))?;
            tracing::info!("Bot account: user_id={}", bot_user.id);
            state.log(
                "info",
                &format!("Bot account connected: {}", bot_user.login),
            );
            {
                let mut b = state.bot.write().await;
                *b = Some(AccountInfo {
                    name: Some(bot_user.login.clone()),
                    id: Some(bot_user.id.clone()),
                    status: ConnStatus::Connected,
                });
            }
            // Chat responses go out as the bot.
            chat_sender
                .set_sender(Arc::clone(&bot_helix), bot_user.id.clone())
                .await;
            state.bot_mode.store(true, Ordering::SeqCst);
            bot_tokens_opt = Some(bot_tokens);
        } else {
            tracing::info!("Single-account mode (default)");
        }

        // ── EventSub listener(s) ────────────────────────────────────────────
        // Single mode: one EventSub connection with both subscriptions
        // (broadcaster token).
        // Dual mode: two connections — redemptions on the broadcaster token,
        // chat on the bot token.
        let mut eventsub_tasks = Vec::new();
        if state.bot_mode.load(Ordering::SeqCst) {
            let state2 = Arc::clone(&state);
            let helix2 = Arc::clone(&helix_broadcaster);
            let handler2 = Arc::clone(&redemption_handler);
            let channel_id2 = channel_id.clone();
            eventsub_tasks.push(tokio::spawn(async move {
                run_eventsub(state2, helix2, Some(handler2), None, channel_id2, None).await;
            }));

            let state2 = Arc::clone(&state);
            let bot_tokens2 = bot_tokens_opt.clone().unwrap();
            let bot_helix2 = Arc::new(Helix::new(
                config.twitch_client_id.clone(),
                Arc::clone(&bot_tokens2),
            ));
            let chat2 = Arc::clone(&chat_handler);
            let bot_user_id2 = {
                let guard = state.bot.read().await;
                guard
                    .as_ref()
                    .and_then(|b| b.id.clone())
                    .unwrap_or_default()
            };
            let channel_id3 = channel_id.clone();
            eventsub_tasks.push(tokio::spawn(async move {
                run_eventsub(
                    state2,
                    bot_helix2,
                    None,
                    Some(chat2),
                    channel_id3,
                    Some(bot_user_id2),
                )
                .await;
            }));
        } else {
            let state2 = Arc::clone(&state);
            let helix2 = Arc::clone(&helix_broadcaster);
            let handler2 = Arc::clone(&redemption_handler);
            let chat2 = Arc::clone(&chat_handler);
            let broadcaster_user_id2 = broadcaster_user_id.clone();
            let channel_id3 = channel_id.clone();
            eventsub_tasks.push(tokio::spawn(async move {
                run_eventsub(
                    state2,
                    helix2,
                    Some(handler2),
                    Some(chat2),
                    channel_id3,
                    Some(broadcaster_user_id2),
                )
                .await;
            }));
        }

        tracing::info!("Visema is running! Press Ctrl+C to stop.");
        state.log("info", "Visema is running");

        let client_id = config.twitch_client_id.clone();
        Ok(Arc::new(Self {
            state,
            overlay_handle,
            eventsub_tasks: Arc::new(std::sync::Mutex::new(eventsub_tasks)),
            broadcaster_helix: helix_broadcaster,
            broadcaster_user_id,
            channel_id,
            client_id,
            chat_sender,
            redemption_handler,
            chat_handler,
            bot_tokens: Arc::new(std::sync::Mutex::new(bot_tokens_opt)),
        }))
    }

    /// Enables dual-account mode (chat responses sent by the bot account).
    ///
    /// Runs on a background task so the caller stays responsive while the
    /// bot's Device Code Flow runs (first time). Sets [`AppState::bot_mode`]
    /// optimistically as a double-click guard; rolled back on failure.
    pub fn enable_bot_mode(self: &Arc<Self>, rt: tokio::runtime::Handle) {
        if self.state.bot_mode.swap(true, Ordering::SeqCst) {
            return; // already enabled
        }
        self.state.log("info", "Enabling dual-account mode...");
        let app = Arc::clone(self);
        rt.spawn(async move {
            if let Err(e) = app.do_enable_bot_mode().await {
                tracing::error!("Failed to enable bot mode: {e}");
                app.state.bot_mode.store(false, Ordering::SeqCst);
                app.state
                    .log("error", &format!("Failed to enable bot mode: {e}"));
            }
        });
    }

    /// Disables dual-account mode: chat responses go back to the broadcaster
    /// and the bot's EventSub connection is closed.
    pub fn disable_bot_mode(self: &Arc<Self>, rt: tokio::runtime::Handle) {
        if !self.state.bot_mode.load(Ordering::SeqCst) {
            return;
        }
        self.state.log("info", "Disabling dual-account mode...");
        let app = Arc::clone(self);
        rt.spawn(async move {
            app.do_disable_bot_mode().await;
        });
    }

    async fn do_enable_bot_mode(&self) -> Result<(), String> {
        // Get or create the bot token manager.
        let bot_tokens: Arc<TokenManager> = {
            let mut guard = self.bot_tokens.lock().unwrap();
            if let Some(t) = guard.as_ref() {
                Arc::clone(t)
            } else {
                let tm = Arc::new(TokenManager::new(twitch_auth::Account::Bot));
                *guard = Some(Arc::clone(&tm));
                tm
            }
        };
        if !bot_tokens.has_stored_tokens() {
            tracing::warn!("No bot tokens found — starting Device Code Flow for the bot");
            self.state
                .log("warn", "Starting Device Code Flow for the bot account");
        }
        bot_tokens
            .valid_token()
            .await
            .map_err(|e| format!("Failed to authenticate bot: {e}"))?;

        let bot_helix = Arc::new(Helix::new(self.client_id.clone(), Arc::clone(&bot_tokens)));
        let bot_user = bot_helix
            .get_me()
            .await
            .map_err(|e| format!("Failed to resolve bot info: {e}"))?;
        tracing::info!("Bot account: user_id={}", bot_user.id);
        self.state.log(
            "info",
            &format!("Bot account connected: {}", bot_user.login),
        );
        {
            let mut b = self.state.bot.write().await;
            *b = Some(AccountInfo {
                name: Some(bot_user.login.clone()),
                id: Some(bot_user.id.clone()),
                status: ConnStatus::Connected,
            });
        }

        // Chat responses now go out as the bot.
        self.chat_sender
            .set_sender(Arc::clone(&bot_helix), bot_user.id.clone())
            .await;

        // Restart EventSub: broadcaster = redemptions only, bot = chat only.
        self.restart_eventsub(true).await;

        self.state.log("info", "Dual-account mode enabled");
        Ok(())
    }

    async fn do_disable_bot_mode(&self) {
        // Chat responses go back to the broadcaster.
        self.chat_sender
            .set_sender(
                Arc::clone(&self.broadcaster_helix),
                self.broadcaster_user_id.clone(),
            )
            .await;

        // Restart EventSub in single mode (aborts the bot's connection).
        self.restart_eventsub(false).await;

        {
            let mut b = self.state.bot.write().await;
            *b = None;
        }
        self.state.bot_mode.store(false, Ordering::SeqCst);
        self.state.log("info", "Single-account mode restored");
    }

    /// (Re)starts the EventSub supervisor tasks for the given mode: dual =
    /// broadcaster connection for redemptions + bot connection for chat;
    /// single = one broadcaster connection for both.
    async fn restart_eventsub(&self, dual: bool) {
        // Abort the existing tasks.
        {
            let mut tasks = self.eventsub_tasks.lock().unwrap();
            for t in tasks.iter() {
                t.abort();
            }
            tasks.clear();
        }

        let state = Arc::clone(&self.state);
        let channel_id = self.channel_id.clone();

        if dual {
            // Broadcaster connection: redemptions only.
            let state2 = Arc::clone(&state);
            let helix2 = Arc::clone(&self.broadcaster_helix);
            let handler2 = Arc::clone(&self.redemption_handler);
            let channel_id2 = channel_id.clone();
            let h = tokio::spawn(async move {
                run_eventsub(state2, helix2, Some(handler2), None, channel_id2, None).await;
            });

            // Bot connection: chat only.
            let bot_tokens = self.bot_tokens.lock().unwrap().clone().unwrap();
            let bot_helix = Arc::new(Helix::new(self.client_id.clone(), Arc::clone(&bot_tokens)));
            let bot_user_id = {
                let guard = self.state.bot.read().await;
                guard
                    .as_ref()
                    .and_then(|b| b.id.clone())
                    .unwrap_or_default()
            };
            let state2 = Arc::clone(&state);
            let chat2 = Arc::clone(&self.chat_handler);
            let h2 = tokio::spawn(async move {
                run_eventsub(
                    state2,
                    bot_helix,
                    None,
                    Some(chat2),
                    channel_id,
                    Some(bot_user_id),
                )
                .await;
            });

            let mut tasks = self.eventsub_tasks.lock().unwrap();
            tasks.push(h);
            tasks.push(h2);
        } else {
            // Broadcaster connection: redemptions + chat.
            let state2 = Arc::clone(&state);
            let helix2 = Arc::clone(&self.broadcaster_helix);
            let handler2 = Arc::clone(&self.redemption_handler);
            let chat2 = Arc::clone(&self.chat_handler);
            let broadcaster_user_id2 = self.broadcaster_user_id.clone();
            let h = tokio::spawn(async move {
                run_eventsub(
                    state2,
                    helix2,
                    Some(handler2),
                    Some(chat2),
                    channel_id,
                    Some(broadcaster_user_id2),
                )
                .await;
            });
            let mut tasks = self.eventsub_tasks.lock().unwrap();
            tasks.push(h);
        }
    }

    /// Shuts everything down gracefully.
    pub async fn shutdown(&self) {
        tracing::info!("Shutting down...");
        // The queue worker exits within ~1s of `stop()` (it wakes on the notify
        // and sees the running flag cleared); wait a bounded amount of time.
        self.state.queue.stop();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let tasks = self.eventsub_tasks.lock().unwrap();
        for task in tasks.iter() {
            task.abort();
        }
        drop(tasks);
        if let Some(task) = &self.overlay_handle {
            task.abort();
        }
        tracing::info!("Visema stopped.");
    }
}

/// EventSub supervisor loop: connect → subscribe (REST) → dispatch events
/// until the connection drops → back off → reconnect.
///
/// `handler`/`chat_handler` select which event types this connection
/// subscribes to. `chat_user_id` is placed in the chat subscription
/// condition (the account that "joins" the chat: the bot in dual mode, the
/// broadcaster in single mode).
///
/// `helix` is the client of the account whose events this connection
/// receives (broadcaster or bot) — it is also what signs the REST
/// subscription calls.
async fn run_eventsub(
    state: Arc<AppState>,
    helix: Arc<Helix>,
    handler: Option<Arc<RedemptionHandler>>,
    chat_handler: Option<Arc<ChatHandler>>,
    channel_id: String,
    chat_user_id: Option<String>,
) {
    // Ids this process owns, one record per event kind: a crash or a `kill -9`
    // must not leave a subscription occupying one of Twitch's three slots per
    // type and condition. Only these ids are ever deleted.
    let paths = crate::paths::VisemaPaths::init();
    let mut own_redemptions =
        crate::own_subscriptions::OwnSubscriptions::load(paths.eventsub_own_redemptions());
    let mut own_chat = crate::own_subscriptions::OwnSubscriptions::load(paths.eventsub_own_chat());

    // Free what a previous run of this process left behind.
    for id in own_redemptions.take() {
        match helix.delete_eventsub_subscription(&id).await {
            Ok(()) => tracing::info!("Freed redemption subscription left by a previous run ({id})"),
            Err(e) => tracing::warn!("Could not free subscription {id}: {e}"),
        }
    }
    for id in own_chat.take() {
        match helix.delete_eventsub_subscription(&id).await {
            Ok(()) => tracing::info!("Freed chat subscription left by a previous run ({id})"),
            Err(e) => tracing::warn!("Could not free subscription {id}: {e}"),
        }
    }

    // Chat from the fleet gateway when it answers (ADR-002): the gateway holds
    // the one `channel.chat.message` subscription the fleet shares, so this
    // process does not have to. Redemptions stay on the EventSub connection:
    // the gateway does not serve them.
    let gateway_chat =
        chat_handler.is_some() && crate::gateway::probe(&reqwest::Client::new(), crate::gateway::DEFAULT_URL).await;
    if gateway_chat {
        if let Some(chat) = chat_handler.clone() {
            tracing::info!(
                "Chat gateway at {} is up, reading chat from it instead of our own subscription",
                crate::gateway::DEFAULT_URL
            );
            tokio::spawn(run_gateway_chat(chat));
        }
        // In dual-account mode this connection exists for redemptions only.
        // With chat on the gateway there is nothing left to subscribe to, and
        // an EventSub session with no subscription is dropped by Twitch after
        // about 15 s, which turns into an endless reconnect loop.
        if handler.is_none() {
            return;
        }
    }

    let mut backoff_secs: u64 = 1;
    loop {
        *state.eventsub_status.write().await = ConnStatus::Connecting;

        let mut conn = match EventSub::connect().await {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("EventSub connection error: {e}");
                *state.eventsub_status.write().await = ConnStatus::Failed;
                state.log("error", &format!("EventSub connection error: {e}"));
                sleep_backoff(backoff_secs).await;
                backoff_secs = (backoff_secs * 2).min(60);
                continue;
            }
        };

        *state.eventsub_status.write().await = ConnStatus::Connected;

        // Resolve reward IDs + ensure rewards exist (the Python original does
        // this on every (re)connect attempt).
        if let Some(handler) = &handler {
            handler.resolve_reward_ids().await;
            handler.ensure_rewards_exist().await;
        }

        // Subscribe via REST, bound to this session.
        let mut ok = true;
        if handler.is_some() {
            let condition = serde_json::json!({ "broadcaster_user_id": channel_id });
            match helix
                .create_eventsub_websocket_subscription(
                    "channel.channel_points_custom_reward_redemption.add",
                    &condition,
                    conn.session_id(),
                )
                .await
            {
                Ok(id) => {
                    tracing::info!("Subscribed to redemptions (sub_id={id})");
                    // A re-subscribe mints a new id: free the superseded one,
                    // or every reconnect spends a slot.
                    for old in own_redemptions.replace(id) {
                        let _ = helix.delete_eventsub_subscription(&old).await;
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to subscribe to redemptions: {e}");
                    ok = false;
                }
            }
        }
        if chat_handler.is_some() && !gateway_chat {
            let mut condition = serde_json::json!({ "broadcaster_user_id": channel_id });
            if let Some(uid) = &chat_user_id {
                condition["user_id"] = serde_json::json!(uid);
            }
            match helix
                .create_eventsub_websocket_subscription(
                    "channel.chat.message",
                    &condition,
                    conn.session_id(),
                )
                .await
            {
                Ok(id) => {
                    tracing::info!("Subscribed to chat messages (sub_id={id})");
                    for old in own_chat.replace(id) {
                        let _ = helix.delete_eventsub_subscription(&old).await;
                    }
                }
                Err(e) => {
                    tracing::error!("Failed to subscribe to chat messages: {e}");
                    ok = false;
                }
            }
        }

        if !ok {
            *state.eventsub_status.write().await = ConnStatus::Failed;
            sleep_backoff(backoff_secs).await;
            backoff_secs = (backoff_secs * 2).min(60);
            continue;
        }
        backoff_secs = 1;

        tracing::info!("Listening via EventSub (channel {channel_id})");
        state.log("info", "EventSub connected and subscribed");

        // Dispatch events until the connection drops. When the socket dies,
        // the reader task ends and the event channel closes, so
        // `recv_event` returns `None`.
        loop {
            let Some(event) = conn.recv_event().await else {
                break;
            };
            match event {
                EventSubEvent::Redemption(r) => {
                    if let Some(handler) = &handler {
                        handler.on_redemption(r).await;
                    }
                }
                EventSubEvent::ChatMessage(c) => {
                    if let Some(chat) = &chat_handler {
                        chat.on_chat_message(&c).await;
                    }
                }
            }
        }

        *state.eventsub_status.write().await = ConnStatus::Disconnected;
        tracing::info!("EventSub disconnected — reconnecting...");
        state.log("warn", "EventSub disconnected — reconnecting...");
        sleep_backoff(backoff_secs).await;
        backoff_secs = (backoff_secs * 2).min(60);
    }
}

async fn sleep_backoff(secs: u64) {
    tokio::time::sleep(Duration::from_secs(secs)).await;
}

/// Consecutive failed polls that end a gateway session.
const GATEWAY_POLL_MISSES: u32 = 6;
/// Delay between polls of the gateway feed.
const GATEWAY_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Pulls the chat feed from the fleet gateway and feeds the same handler the
/// EventSub path uses (ADR-002).
///
/// Unlike the EventSub connection this does not fall back to a direct
/// subscription: redemptions keep their own subscription, and a gateway that
/// is gone means Argus is gone, which takes visema down with it.
async fn run_gateway_chat(chat: Arc<ChatHandler>) {
    let client = reqwest::Client::new();
    let base = crate::gateway::DEFAULT_URL;
    let mut cursor = 0u64;
    let mut misses = 0u32;

    loop {
        let Some(batch) = crate::gateway::poll(&client, base, cursor).await else {
            misses = misses.saturating_add(1);
            if misses == GATEWAY_POLL_MISSES {
                tracing::error!("Chat gateway stopped answering, chat feed is down");
            } else if misses > GATEWAY_POLL_MISSES && misses % GATEWAY_POLL_MISSES == 0 {
                tracing::warn!("Chat gateway is still not answering");
            }
            sleep_backoff(GATEWAY_POLL_INTERVAL.as_secs()).await;
            continue;
        };
        misses = 0;

        if batch.dropped {
            tracing::warn!("Chat gateway dropped messages, resuming from cursor {cursor}");
        }

        for event in &batch.events {
            // Same parser as the socket path, so both sources yield the same
            // events.
            if let Some(crate::eventsub::EventSubEvent::ChatMessage(message)) =
                crate::eventsub::parse_event("channel.chat.message", event)
            {
                chat.on_chat_message(&message).await;
            }
        }
        cursor = batch.cursor;

        // Drain without waiting while the feed is busy; idle feeds are polled
        // once a second.
        if batch.events.is_empty() {
            sleep_backoff(GATEWAY_POLL_INTERVAL.as_secs()).await;
        }
    }
}
