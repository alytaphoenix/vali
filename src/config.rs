//! Vali settings and data-root resolution.
//!
//! `settings.toml` lives at the data root with private permissions and holds
//! `forseti_database`, `webhook_host` (`"127.0.0.1"`), and `webhook_port` (`8788`).

use std::path::{Path, PathBuf};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::atomic;

/// Persisted Vali settings (`settings.toml`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    /// Shared Forseti redb database so Vali and the Forseti GUI share runs.
    pub forseti_database: PathBuf,
    /// Loopback host for the webhook listener.
    pub webhook_host: String,
    /// Loopback port for the webhook listener (distinct from Forseti's 8787).
    pub webhook_port: u16,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            forseti_database: default_forseti_database(),
            webhook_host: "127.0.0.1".to_string(),
            webhook_port: 8788,
        }
    }
}

impl Settings {
    /// Load settings from `<root>/settings.toml`, creating defaults if absent.
    pub fn load(root: &Path) -> Result<Self, ConfigError> {
        let path = root.join("settings.toml");
        if !path.exists() {
            let settings = Self::default();
            settings.save(root)?;
            return Ok(settings);
        }
        let text = std::fs::read_to_string(&path).map_err(|e| ConfigError::Io(path.clone(), e))?;
        let settings: Self =
            toml::from_str(&text).map_err(|e| ConfigError::Parse(path.clone(), e.to_string()))?;
        Ok(settings)
    }

    /// Persist settings atomically.
    pub fn save(&self, root: &Path) -> Result<(), ConfigError> {
        let text =
            toml::to_string_pretty(self).map_err(|e| ConfigError::Serialize(e.to_string()))?;
        atomic::write_atomic(&root.join("settings.toml"), text.as_bytes())
            .map_err(|e| ConfigError::Io(root.join("settings.toml"), e))
    }
}

/// Resolve the Vali data root from non-empty `VALI_HOME`, otherwise
/// `ProjectDirs::from("", "", "Vali").data_dir()`.
pub fn data_root() -> PathBuf {
    if let Some(home) = std::env::var_os("VALI_HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home);
    }
    ProjectDirs::from("", "", "Vali")
        .map(|p| p.data_dir().to_path_buf())
        .unwrap_or_else(|| PathBuf::from(".vali"))
}

/// Default shared database: `ProjectDirs::from("", "", "Forseti").data_dir()/forseti.redb`.
pub fn default_forseti_database() -> PathBuf {
    ProjectDirs::from("", "", "Forseti")
        .map(|p| p.data_dir().join("forseti.redb"))
        .unwrap_or_else(|| data_root().join("forseti.redb"))
}

/// Errors surfaced while loading or saving Vali settings.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("I/O error at {0}: {1}")]
    Io(PathBuf, #[source] std::io::Error),
    #[error("failed to parse {0}: {1}")]
    Parse(PathBuf, String),
    #[error("failed to serialize settings: {0}")]
    Serialize(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let settings = Settings::default();
        settings.save(root.path()).unwrap();
        let loaded = Settings::load(root.path()).unwrap();
        assert_eq!(settings, loaded);
        assert_eq!(settings.webhook_port, 8788);
        assert_eq!(settings.webhook_host, "127.0.0.1");
    }

    #[test]
    fn settings_create_defaults_when_absent() {
        let root = tempfile::tempdir().unwrap();
        let settings = Settings::load(root.path()).unwrap();
        assert_eq!(settings.webhook_host, "127.0.0.1");
        assert!(root.path().join("settings.toml").exists());
    }
}
