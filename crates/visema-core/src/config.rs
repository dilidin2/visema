//! Loads `config.yaml` from the XDG config directory and exposes a typed
//! `Config`. The `TWITCH_CLIENT_ID` environment variable (or a `.env` file
//! in the config directory) overrides the built-in default client ID.
//!
//! Deliberate differences from the Python original:
//! - `gif.allowed_domains` defaults to the Giphy CDN domains (the Python
//!   default was an empty list, which silently disabled GIF redemptions when
//!   no `config.yaml` existed).
//! - `commands.gif_response` / `commands.sound_response` default to the
//!   example text (the Python default was an empty string, so `!gif` replied
//!   with an empty message when no `config.yaml` existed).

use serde::Deserialize;
use std::path::{Path, PathBuf};

/// Written once on first run so the config file exists and is editable.
const DEFAULT_YAML: &str =
    r##"twitch:
  reward_gif: "Mostra una GIF"
  reward_sound: "Suona Suono"
  reward_gif_cost: 500
  reward_sound_cost: 300
gif:
  display_duration_seconds: 8
  cooldown_seconds: 3
  max_queue_size: 5
  size_percent: 40
audio:
  volume: 1.0
  cooldown_seconds: 3
  max_queue_size: 5
overlay:
  port: 9876
  position: "center"
commands:
  gif_response: "🎬 To use \"Show a GIF\", paste a direct GIF link from Giphy (giphy.com). Right-click any GIF > \"Copy Image Address\". The link must start with i.giphy.com or media.giphy.com. SFW only. Invalid links are refunded."
  sound_response: "🔊 To use \"Play a Sound\", type the name of a sound from the list. Use !soundlist to see all available sounds."
  soundlist_response: "auto"
"##;

/// Public Visema app — override via TWITCH_CLIENT_ID for forks.

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct TwitchConfig {
    /// Exact name of the GIF Channel Points reward.
    pub reward_gif: String,
    /// Exact name of the sound Channel Points reward.
    pub reward_sound: String,
    /// Points cost for GIF redeem.
    pub reward_gif_cost: u32,
    /// Points cost for sound redeem.
    pub reward_sound_cost: u32,
}

impl Default for TwitchConfig {
    fn default() -> Self {
        Self {
            reward_gif: "Mostra una GIF".into(),
            reward_sound: "Suona Suono".into(),
            reward_gif_cost: 500,
            reward_sound_cost: 300,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct GifConfig {
    /// Domains accepted for GIF URLs.
    pub allowed_domains: Vec<String>,
    /// How long a GIF is shown (seconds).
    pub display_duration_seconds: u64,
    /// Wait time between queue items (seconds).
    pub cooldown_seconds: u64,
    /// Maximum items in the queue.
    pub max_queue_size: usize,
    /// GIF width as % of overlay canvas.
    pub size_percent: u32,
}

impl Default for GifConfig {
    fn default() -> Self {
        Self {
            allowed_domains: vec![
                "i.giphy.com".into(),
                "media.giphy.com".into(),
                "media0.giphy.com".into(),
                "media1.giphy.com".into(),
                "media2.giphy.com".into(),
                "media3.giphy.com".into(),
                "media4.giphy.com".into(),
            ],
            display_duration_seconds: 8,
            cooldown_seconds: 3,
            max_queue_size: 5,
            size_percent: 40,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Path to the local audio library folder. Absolute paths are used
    /// as-is; relative paths are resolved against the XDG data directory
    /// (`~/.local/share/visema`). `None` (the default) uses
    /// `~/.local/share/visema/sounds`.
    pub sounds_dir: Option<String>,
    /// File extensions accepted in the sounds directory.
    pub allowed_extensions: Vec<String>,
    /// Playback volume (0.0–1.0).
    pub volume: f64,
    /// Wait time between queue items (seconds).
    pub cooldown_seconds: u64,
    /// Maximum items in the queue.
    pub max_queue_size: usize,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sounds_dir: None,
            allowed_extensions: vec![".mp3".into(), ".ogg".into(), ".wav".into()],
            volume: 1.0,
            cooldown_seconds: 3,
            max_queue_size: 5,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    /// HTTP/WebSocket server port.
    pub port: u16,
    /// Overlay position (`center`, `bottom-left`, etc.).
    pub position: String,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            port: 9876,
            position: "center".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CommandsConfig {
    /// Response text for `!gif`.
    pub gif_response: String,
    /// Response text for `!sound`.
    pub sound_response: String,
    /// Response text for `!soundlist` ("auto" = list the sounds).
    pub soundlist_response: String,
}

impl Default for CommandsConfig {
    fn default() -> Self {
        Self {
            gif_response: "🎬 To use \"Show a GIF\", paste a direct GIF link from Giphy (giphy.com). Right-click any GIF → \"Copy Image Address\". The link must start with i.giphy.com or media.giphy.com. SFW only — invalid links are refunded.".into(),
            sound_response: "🔊 To use \"Play a Sound\", type the name of a sound from the list. Use !soundlist to see all available sounds.".into(),
            soundlist_response: "auto".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub twitch: TwitchConfig,
    pub gif: GifConfig,
    pub audio: AudioConfig,
    pub overlay: OverlayConfig,
    pub commands: CommandsConfig,
    /// Twitch app client ID (from environment / `.env`, not from YAML).
    pub twitch_client_id: String,
    /// XDG data directory — used to resolve a relative `audio.sounds_dir`.
    #[serde(skip)]
    pub data_dir: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            twitch: TwitchConfig::default(),
            gif: GifConfig::default(),
            audio: AudioConfig::default(),
            overlay: OverlayConfig::default(),
            commands: CommandsConfig::default(),
            twitch_client_id: String::new(),
            data_dir: PathBuf::new(),
        }
    }
}

impl Config {
    /// Loads `config.yaml` from `config_dir` (missing or unparseable file →
    /// all defaults) and resolves the Twitch client ID.
    pub fn load(config_dir: &Path, data_dir: &Path) -> Self {
        let mut cfg = Config::default();
        let path = config_dir.join("config.yaml");
        if !path.exists() {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(&path, DEFAULT_YAML);
        }
        if path.exists() {
            match std::fs::read_to_string(&path)
                .ok()
                .and_then(|content| serde_yaml::from_str::<Config>(&content).ok())
            {
                Some(parsed) => cfg = parsed,
                None => {
                    tracing::warn!("Failed to parse {} — using defaults", path.display())
                }
            }
        }
        // Client ID comes from the shared twitch-auth env (process env first,
        // then ~/.local/state/argus/.env). Empty when unconfigured: callers
        // fail with a clear error instead of using a stale per-bot default.
        cfg.twitch_client_id = twitch_auth::store::client_id().unwrap_or_default();
        cfg.data_dir = data_dir.to_path_buf();
        cfg
    }

    /// Resolves the audio sounds directory: absolute paths are used as-is,
    /// relative paths are resolved against the XDG data directory.
    pub fn sounds_dir(&self) -> PathBuf {
        match &self.audio.sounds_dir {
            Some(dir) => {
                let p = PathBuf::from(dir);
                if p.is_absolute() {
                    p
                } else {
                    self.data_dir.join(p)
                }
            }
            None => self.data_dir.join("sounds"),
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("visema-config-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_uses_defaults() {
        let dir = temp_dir("missing");
        let cfg = Config::load(&dir, &dir);
        assert_eq!(cfg.twitch.reward_gif, "Mostra una GIF");
        assert_eq!(cfg.twitch.reward_sound, "Suona Suono");
        assert_eq!(cfg.twitch.reward_gif_cost, 500);
        assert_eq!(cfg.twitch.reward_sound_cost, 300);
        assert_eq!(cfg.gif.display_duration_seconds, 8);
        assert_eq!(cfg.gif.cooldown_seconds, 3);
        assert_eq!(cfg.gif.max_queue_size, 5);
        assert_eq!(cfg.gif.size_percent, 40);
        assert!(!cfg.gif.allowed_domains.is_empty());
        assert_eq!(cfg.audio.volume, 1.0);
        assert_eq!(cfg.overlay.port, 9876);
        assert_eq!(cfg.overlay.position, "center");
        assert_eq!(cfg.commands.soundlist_response, "auto");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn yaml_overrides_defaults() {
        let dir = temp_dir("override");
        std::fs::write(
            dir.join("config.yaml"),
            r#"
twitch:
  reward_gif: "Show a GIF"
  reward_sound: "Play a Sound"
  reward_gif_cost: 250
  reward_sound_cost: 150
gif:
  display_duration_seconds: 12
  size_percent: 60
audio:
  volume: 0.5
  sounds_dir: "my_sounds"
overlay:
  port: 8080
  position: "bottom-left"
commands:
  soundlist_response: "my custom text"
"#,
        )
        .unwrap();

        let cfg = Config::load(&dir, &dir);
        assert_eq!(cfg.twitch.reward_gif, "Show a GIF");
        assert_eq!(cfg.twitch.reward_gif_cost, 250);
        assert_eq!(cfg.gif.display_duration_seconds, 12);
        assert_eq!(cfg.gif.size_percent, 60);
        assert_eq!(cfg.audio.volume, 0.5);
        assert_eq!(cfg.overlay.port, 8080);
        assert_eq!(cfg.overlay.position, "bottom-left");
        assert_eq!(cfg.commands.soundlist_response, "my custom text");
        // Unset keys keep their defaults.
        assert_eq!(cfg.gif.cooldown_seconds, 3);
        assert_eq!(cfg.gif.max_queue_size, 5);
        assert_eq!(cfg.audio.max_queue_size, 5);
        // Relative sounds_dir resolves against the data dir.
        assert_eq!(cfg.sounds_dir(), dir.join("my_sounds"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn absolute_sounds_dir_used_as_is() {
        let dir = temp_dir("absdir");
        std::fs::write(
            dir.join("config.yaml"),
            "audio:\n  sounds_dir: \"/opt/sounds\"\n",
        )
        .unwrap();
        let cfg = Config::load(&dir, &dir);
        assert_eq!(cfg.sounds_dir(), PathBuf::from("/opt/sounds"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_yaml_falls_back_to_defaults() {
        let dir = temp_dir("corrupt");
        std::fs::write(dir.join("config.yaml"), "not: [valid: yaml: {{{").unwrap();
        let cfg = Config::load(&dir, &dir);
        assert_eq!(cfg.gif.display_duration_seconds, 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

}
