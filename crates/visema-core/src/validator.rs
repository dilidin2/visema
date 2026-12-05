//! GIF URL validation and audio name → file resolution.
//!
//! On startup, scans the sounds directory and builds an in-memory index.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// In-memory sounds index: `{ "vine_boom": Path("sounds/vine_boom.mp3"), ... }`.
///
/// Keys are filenames lowercased with the extension stripped.
#[derive(Debug, Default)]
pub struct SoundsIndex {
    entries: HashMap<String, PathBuf>,
}

impl SoundsIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scans `sounds_dir` and (re)builds the lookup index.
    pub fn build(&mut self, sounds_dir: &Path, allowed_extensions: &[String]) {
        self.entries.clear();

        if !sounds_dir.exists() {
            tracing::warn!("Sounds directory does not exist: {}", sounds_dir.display());
            return;
        }

        let allowed: Vec<String> = allowed_extensions
            .iter()
            .map(|e| e.trim_start_matches('.').to_lowercase())
            .collect();

        if let Ok(dir_entries) = std::fs::read_dir(sounds_dir) {
            for entry in dir_entries.flatten() {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let ext_ok = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| allowed.iter().any(|a| a == &e.to_lowercase()))
                    .unwrap_or(false);
                if !ext_ok {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let key = stem.to_lowercase();
                tracing::debug!("Indexed sound: {} → {}", key, path.display());
                self.entries.insert(key, path);
            }
        }

        tracing::info!("Built sounds index with {} entries", self.entries.len());
    }

    /// Returns the sorted list of available sound names.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.entries.keys().cloned().collect();
        names.sort();
        names
    }

    /// Looks up a (normalized) sound key.
    pub fn get(&self, key: &str) -> Option<&PathBuf> {
        self.entries.get(key)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Minimal URL parsing: returns `(scheme, hostname)`, both lowercased.
///
/// Mirrors the subset of Python's `urlparse` the original used: scheme
/// detection via `://`, hostname lowercased, userinfo and port stripped.
fn parse_url(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme = scheme.to_lowercase();
    // Host ends at the first '/', '?' or '#'.
    let host_part = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Strip userinfo (user:pass@host) and port (host:port).
    let host = host_part.rsplit('@').next().unwrap_or(host_part);
    let host = host.split(':').next().unwrap_or(host);
    let host = host.to_lowercase();
    if host.is_empty() {
        return None;
    }
    Some((scheme, host))
}

/// Validates a GIF URL against allowed Giphy CDN domains.
///
/// Returns the URL (trimmed) unchanged if valid, `None` otherwise.
/// Rejects bare `giphy.com` (page URLs, not direct links).
pub fn validate_gif(url: &str, allowed_domains: &[String]) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (scheme, hostname) = parse_url(trimmed)?;
    if scheme != "http" && scheme != "https" {
        tracing::warn!("GIF URL missing http/https scheme: {}", trimmed);
        return None;
    }

    // Reject bare giphy.com (page URL, not a direct link).
    if hostname == "giphy.com" {
        tracing::warn!("Rejected bare giphy.com page URL: {}", trimmed);
        return None;
    }

    let allowed_lower: Vec<String> = allowed_domains.iter().map(|d| d.to_lowercase()).collect();
    if !allowed_lower.contains(&hostname) {
        tracing::warn!("GIF URL domain not allowed: {} ({})", hostname, trimmed);
        return None;
    }

    Some(trimmed.to_string())
}

/// Normalises a sound name the same way the original did:
/// lowercase → strip punctuation (keep `[a-z0-9_ ]`) → collapse whitespace
/// runs into single underscores.
///
/// Returns `None` when nothing is left (empty or all-punctuation input).
pub fn normalize_sound_name(name: &str) -> Option<String> {
    let lower = name.trim().to_lowercase();
    let kept: String = lower
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ' ')
        .collect();

    let mut key = String::new();
    let mut prev_underscore = false;
    for c in kept.chars() {
        // Whitespace runs and underscore runs both collapse to a single
        // underscore (Python: re.sub(r"\s+", "_") then re.sub(r"_+", "_")).
        if c.is_whitespace() || c == '_' {
            if !prev_underscore && !key.is_empty() {
                key.push('_');
                prev_underscore = true;
            }
        } else {
            key.push(c);
            prev_underscore = false;
        }
    }

    if key.is_empty() {
        None
    } else {
        Some(key)
    }
}

/// Normalises a sound name and looks it up in the index.
///
/// Returns the resolved path if found, `None` otherwise.
pub fn validate_audio(name: &str, index: &SoundsIndex) -> Option<PathBuf> {
    let key = normalize_sound_name(name)?;
    index.get(&key).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALLOWED_DOMAINS: [&str; 7] = [
        "i.giphy.com",
        "media.giphy.com",
        "media0.giphy.com",
        "media1.giphy.com",
        "media2.giphy.com",
        "media3.giphy.com",
        "media4.giphy.com",
    ];

    fn domains() -> Vec<String> {
        ALLOWED_DOMAINS.iter().map(|s| s.to_string()).collect()
    }

    // ── GIF validation (ports of tests/test_validator.py) ───────────────────

    #[test]
    fn valid_i_giphy_url() {
        let url = "https://i.giphy.com/media/abc123/giphy.gif";
        assert_eq!(validate_gif(url, &domains()), Some(url.to_string()));
    }

    #[test]
    fn valid_media_giphy_url() {
        let url = "https://media.giphy.com/media/xyz789/giphy.gif";
        assert_eq!(validate_gif(url, &domains()), Some(url.to_string()));
    }

    #[test]
    fn valid_numbered_cdn() {
        let url = "https://media3.giphy.com/media/test123/giphy.gif";
        assert_eq!(validate_gif(url, &domains()), Some(url.to_string()));
    }

    #[test]
    fn rejects_bare_giphy_com() {
        assert_eq!(
            validate_gif("https://giphy.com/gifs/test-abc123", &domains()),
            None
        );
    }

    #[test]
    fn rejects_unknown_domain() {
        assert_eq!(
            validate_gif("https://example.com/image.gif", &domains()),
            None
        );
    }

    #[test]
    fn rejects_no_scheme() {
        assert_eq!(
            validate_gif("i.giphy.com/media/abc123/giphy.gif", &domains()),
            None
        );
    }

    #[test]
    fn rejects_empty_string() {
        assert_eq!(validate_gif("", &domains()), None);
    }

    #[test]
    fn strips_whitespace() {
        let url = "  https://i.giphy.com/media/abc123/giphy.gif  ";
        assert_eq!(
            validate_gif(url, &domains()),
            Some("https://i.giphy.com/media/abc123/giphy.gif".to_string())
        );
    }

    #[test]
    fn rejects_non_http_schemes() {
        assert_eq!(
            validate_gif("ftp://i.giphy.com/media/x.gif", &domains()),
            None
        );
    }

    // ── Sound name normalisation (ports of tests/test_validator.py) ─────────

    fn index_with(files: &[&str]) -> (SoundsIndex, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "visema-sounds-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for f in files {
            std::fs::write(dir.join(f), b"").unwrap();
        }
        let mut index = SoundsIndex::new();
        index.build(&dir, &[".mp3".into(), ".ogg".into(), ".wav".into()]);
        (index, dir)
    }

    #[test]
    fn exact_match() {
        let (index, dir) = index_with(&["vine_boom.mp3"]);
        let path = validate_audio("vine_boom", &index).unwrap();
        assert_eq!(path.file_name().unwrap(), "vine_boom.mp3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spaces_to_underscores() {
        let (index, dir) = index_with(&["vine_boom.mp3"]);
        let path = validate_audio("vine boom", &index).unwrap();
        assert_eq!(path.file_name().unwrap(), "vine_boom.mp3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn case_insensitive() {
        let (index, dir) = index_with(&["vine_boom.mp3"]);
        assert!(validate_audio("VINE_BOOM", &index).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mixed_case_with_spaces() {
        let (index, dir) = index_with(&["vine_boom.mp3"]);
        assert!(validate_audio("Vine Boom", &index).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn strips_punctuation() {
        let (index, dir) = index_with(&["vine_boom.mp3"]);
        assert!(validate_audio("vine_boom!!!", &index).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn not_found() {
        let (index, dir) = index_with(&["vine_boom.mp3"]);
        assert!(validate_audio("nonexistent_sound", &index).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_string() {
        let (index, dir) = index_with(&[]);
        assert!(validate_audio("", &index).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn get_sound_names_sorted() {
        let (index, dir) = index_with(&[
            "vine_boom.mp3",
            "bruh.mp3",
            "airhorn.ogg",
            "sad_trombone.wav",
            "My_Mixed_Case.Mp3",
        ]);
        let names = index.names();
        assert!(names.contains(&"vine_boom".to_string()));
        assert!(names.contains(&"bruh".to_string()));
        assert!(names.contains(&"airhorn".to_string()));
        assert!(names.contains(&"sad_trombone".to_string()));
        assert!(names.contains(&"my_mixed_case".to_string()));
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_directory_yields_empty_index() {
        let mut index = SoundsIndex::new();
        index.build(Path::new("/nonexistent/sounds"), &[".mp3".into()]);
        assert!(index.is_empty());
    }

    #[test]
    fn normalize_collapses_repeated_underscores() {
        assert_eq!(
            normalize_sound_name("vine___boom"),
            Some("vine_boom".to_string())
        );
        assert_eq!(normalize_sound_name("!!!"), None);
        assert_eq!(normalize_sound_name("  "), None);
    }
}
