//! XDG base-directory layout for the standalone executable.
//!
//! - `~/.config/visema/` — `config.yaml`, `.env`, `token_broadcaster.json`,
//!   `token_bot.json`, `rewards.json`
//! - `~/.local/share/visema/` — `sounds/` (audio library)
//!
//! Honors the standard `$XDG_CONFIG_HOME` and `$XDG_DATA_HOME` overrides.
//! The Python original used CWD-relative paths; the standalone executable
//! uses these system paths instead so it works from any working directory.

use std::path::PathBuf;

/// The resolved directory layout for the app.
pub struct VisemaPaths {
    /// `~/.config/visema` — config and state files.
    pub config_dir: PathBuf,
    /// `~/.local/share/visema` — large user data (sounds).
    pub data_dir: PathBuf,
}

impl VisemaPaths {
    /// Resolves the standard directories (honoring XDG overrides) and creates
    /// them if missing.
    pub fn init() -> Self {
        let home = std::env::var("HOME").expect("HOME environment variable not set");
        let xdg_config = std::env::var("XDG_CONFIG_HOME")
            .ok()
            .filter(|p| !p.is_empty());
        let xdg_data = std::env::var("XDG_DATA_HOME")
            .ok()
            .filter(|p| !p.is_empty());
        Self::resolve(&home, xdg_config.as_deref(), xdg_data.as_deref())
    }

    /// Pure resolution logic, separated from env reading for testability.
    fn resolve(home: &str, xdg_config: Option<&str>, xdg_data: Option<&str>) -> Self {
        let config_dir = xdg_config
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(home).join(".config"))
            .join("visema");
        let data_dir = xdg_data
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(home).join(".local/share"))
            .join("visema");

        for dir in [config_dir.clone(), data_dir.join("sounds")] {
            std::fs::create_dir_all(&dir).ok();
        }

        Self {
            config_dir,
            data_dir,
        }
    }

    /// `~/.config/visema/config.yaml`
    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.yaml")
    }

    /// `~/.config/visema/token_broadcaster.json`
    pub fn token_broadcaster(&self) -> PathBuf {
        self.config_dir.join("token_broadcaster.json")
    }

    /// `~/.config/visema/token_bot.json`
    pub fn token_bot(&self) -> PathBuf {
        self.config_dir.join("token_bot.json")
    }

    /// `~/.config/visema/rewards.json` — registry of reward IDs created by
    /// this app.
    pub fn rewards_registry(&self) -> PathBuf {
        self.config_dir.join("rewards.json")
    }

    /// `~/.local/share/visema/sounds` — default audio library directory.
    pub fn sounds_dir(&self) -> PathBuf {
        self.data_dir.join("sounds")
    }

    /// `~/.config/visema/eventsub_own_redemptions.json` — the redemption
    /// subscriptions this process created.
    pub fn eventsub_own_redemptions(&self) -> PathBuf {
        self.config_dir.join("eventsub_own_redemptions.json")
    }

    /// `~/.config/visema/eventsub_own_chat.json` — the chat subscriptions this
    /// process created.
    pub fn eventsub_own_chat(&self) -> PathBuf {
        self.config_dir.join("eventsub_own_chat.json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_uses_xdg_overrides_when_set() {
        let p = VisemaPaths::resolve("/home/user", Some("/tmp/cfg"), Some("/tmp/dat"));
        assert_eq!(p.config_dir, PathBuf::from("/tmp/cfg/visema"));
        assert_eq!(p.data_dir, PathBuf::from("/tmp/dat/visema"));
    }

    #[test]
    fn resolve_falls_back_to_defaults() {
        let p = VisemaPaths::resolve("/home/user", None, None);
        assert_eq!(p.config_dir, PathBuf::from("/home/user/.config/visema"));
        assert_eq!(p.data_dir, PathBuf::from("/home/user/.local/share/visema"));
    }

    #[test]
    fn accessors_point_into_config_dir() {
        let p = VisemaPaths::resolve("/home/user", Some("/tmp/cfg"), Some("/tmp/dat"));
        assert_eq!(
            p.config_file(),
            PathBuf::from("/tmp/cfg/visema/config.yaml")
        );
        assert_eq!(
            p.token_broadcaster(),
            PathBuf::from("/tmp/cfg/visema/token_broadcaster.json")
        );
        assert_eq!(
            p.token_bot(),
            PathBuf::from("/tmp/cfg/visema/token_bot.json")
        );
        assert_eq!(
            p.rewards_registry(),
            PathBuf::from("/tmp/cfg/visema/rewards.json")
        );
        assert_eq!(p.sounds_dir(), PathBuf::from("/tmp/dat/visema/sounds"));
    }
}
