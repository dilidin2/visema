//! The EventSub subscription ids this process created.
//!
//! Twitch allows three subscriptions per type and condition. Every bot in the
//! fleet shares one client id, so a subscription a process leaves behind keeps
//! occupying one of those slots until something deletes it. Listing the
//! subscriptions and deleting the ones that look abandoned is not an option:
//! it cuts the live feed of every other bot listening to the same channel.
//!
//! So the rule is narrow: **only ids recorded here are ever deleted.** The
//! record survives a crash or a `kill -9`, which is the whole point.

use std::path::PathBuf;

use serde_json::{json, Value};

#[derive(Default)]
pub struct OwnSubscriptions {
    path: PathBuf,
    ids: Vec<String>,
}

impl OwnSubscriptions {
    /// Reads the store. A missing or corrupted file means "no ids": the worst
    /// case is one slot left occupied until the next restart.
    pub fn load(path: PathBuf) -> Self {
        let ids = std::fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| {
                Some(
                    v.get("subscriptionIds")?
                        .as_array()?
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>(),
                )
            })
            .unwrap_or_default();
        Self { path, ids }
    }

    /// Records `id` as ours and returns the ids it replaced, which the caller
    /// must delete. A re-subscribe mints a new id: keeping the old one spends
    /// a slot on every reconnect.
    pub fn replace(&mut self, id: String) -> Vec<String> {
        let superseded = std::mem::take(&mut self.ids);
        self.ids.push(id);
        self.save();
        superseded
    }

    /// Returns every recorded id and empties the store. Used at startup, to
    /// free what a previous run left behind.
    pub fn take(&mut self) -> Vec<String> {
        let ids = std::mem::take(&mut self.ids);
        self.save();
        ids
    }

    fn save(&self) {
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let Ok(text) = serde_json::to_string_pretty(&json!({ "subscriptionIds": self.ids }))
        else {
            return;
        };
        let _ = std::fs::write(&self.path, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store(name: &str) -> OwnSubscriptions {
        let path = std::env::temp_dir().join(format!("visema-own-subs-{name}.json"));
        let _ = std::fs::remove_file(&path);
        OwnSubscriptions::load(path)
    }

    #[test]
    fn replace_returns_the_superseded_id_and_persists() {
        let mut store = temp_store("replace");
        assert!(store.replace("aaa".into()).is_empty());
        assert_eq!(store.replace("bbb".into()), vec!["aaa".to_string()]);

        // A reload sees only the latest id.
        let reloaded = OwnSubscriptions::load(store.path.clone());
        assert_eq!(reloaded.ids, vec!["bbb".to_string()]);
        let _ = std::fs::remove_file(store.path);
    }

    #[test]
    fn take_returns_the_current_id_and_empties_the_store() {
        let mut store = temp_store("take");
        store.replace("aaa".into());
        // A second subscribe supersedes the first: only the newest is left.
        store.replace("bbb".into());

        assert_eq!(store.take(), vec!["bbb".to_string()]);
        assert!(OwnSubscriptions::load(store.path.clone()).ids.is_empty());
        let _ = std::fs::remove_file(store.path);
    }

    #[test]
    fn a_corrupt_file_reads_as_no_ids() {
        let path = std::env::temp_dir().join("visema-own-subs-corrupt.json");
        let _ = std::fs::write(&path, "not json");
        assert!(OwnSubscriptions::load(path.clone()).ids.is_empty());
        let _ = std::fs::remove_file(path);
    }
}