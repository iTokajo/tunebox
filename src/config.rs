//! Persistent settings: OAuth client, signed-in accounts, volume, EQ.

use crate::auth::{Account, ClientCredentials};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub client: ClientCredentials,
    pub accounts: Vec<Account>,
    pub active_account: usize,
    pub volume: f32,
    pub eq_enabled: bool,
    pub eq_gains: [f32; 10],
    pub eq_preamp: f32,
    pub ytdlp_path: Option<String>,
    /// Recently played songs, newest first (local "Listen again").
    pub history: Vec<HistoryEntry>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub video_id: String,
    pub title: String,
    pub subtitle: String,
    pub thumb: String,
    pub duration: String,
    /// Unix times this song was played (last 60 days).
    #[serde(default)]
    pub plays: Vec<u64>,
}

impl HistoryEntry {
    /// "Listen again" score: plays weighted by recency (half-life 7 days),
    /// so songs played often lately rank above one-off recent plays.
    pub fn score(&self, now: u64) -> f64 {
        self.plays
            .iter()
            .map(|t| {
                let days = now.saturating_sub(*t) as f64 / 86_400.0;
                0.5f64.powf(days / 7.0)
            })
            .sum()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            client: ClientCredentials::default(),
            accounts: Vec::new(),
            active_account: 0,
            volume: 0.8,
            eq_enabled: false,
            eq_gains: [0.0; 10],
            eq_preamp: 0.0,
            ytdlp_path: None,
            history: Vec::new(),
        }
    }
}

pub const APP_DIR_NAME: &str = "tunebox";
/// Folder name used before the app was renamed.
const OLD_DIR_NAME: &str = "ytmusic-standalone";

/// Moves settings, cache and downloaded helpers from the old folder name.
pub fn migrate_dirs() {
    for base in [dirs::config_dir(), dirs::cache_dir(), dirs::data_dir()].into_iter().flatten() {
        let old = base.join(OLD_DIR_NAME);
        let new = base.join(APP_DIR_NAME);
        if old.is_dir() && !new.exists() {
            let _ = std::fs::rename(&old, &new);
        }
    }
}

pub fn app_dir() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(crate::config::APP_DIR_NAME)
}

pub fn cache_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join(crate::config::APP_DIR_NAME)
}

fn path() -> PathBuf {
    app_dir().join("config.json")
}

impl Config {
    pub fn load() -> Self {
        std::fs::read_to_string(path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let p = path();
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let Ok(json) = serde_json::to_string_pretty(self) else {
            return;
        };
        // Write atomically and keep tokens readable only by the user.
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, &p);
        }
    }

    pub fn active(&self) -> Option<&Account> {
        self.accounts.get(self.active_account)
    }
}

pub const PRESETS: [(&str, [f32; 10]); 8] = [
    ("Flat", [0.0; 10]),
    ("Bass boost", [6.0, 5.0, 4.0, 2.0, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0]),
    ("Treble boost", [0.0, 0.0, 0.0, 0.0, 0.0, 0.5, 2.0, 4.0, 5.0, 6.0]),
    ("Vocal", [-2.0, -2.0, -1.0, 1.0, 3.0, 3.5, 3.0, 1.5, 0.0, -1.0]),
    ("Rock", [4.5, 3.5, 2.0, -0.5, -1.5, -0.5, 1.5, 3.0, 3.5, 4.0]),
    ("Electronic", [4.5, 4.0, 1.0, 0.0, -2.0, 1.5, 0.5, 1.0, 4.0, 4.5]),
    ("Acoustic", [4.0, 3.5, 2.5, 1.0, 1.5, 1.5, 3.0, 3.0, 2.5, 1.5]),
    ("Loudness", [6.0, 4.0, 0.0, 0.0, -2.0, 0.0, -1.0, -5.0, 5.0, 1.0]),
];
