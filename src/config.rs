//! Connection settings persisted as JSON in the per-user data directory.

use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::webdav::ConnectionProfile;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    pub profiles: Vec<ConnectionProfile>,
    pub last_profile: usize,
}

impl Config {
    pub fn current(&self) -> Option<&ConnectionProfile> {
        self.profiles.get(self.last_profile)
    }

    /// Insert or replace a profile at `index`, returning its final index.
    /// An out-of-range index means "append a new profile".
    pub fn upsert(&mut self, index: usize, profile: ConnectionProfile) -> usize {
        if index < self.profiles.len() {
            self.profiles[index] = profile;
            index
        } else {
            self.profiles.push(profile);
            self.profiles.len() - 1
        }
    }
}

fn config_path() -> PathBuf {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    #[cfg(not(windows))]
    let base = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    base.join("WebDAVClient").join("connections.json")
}

pub fn load() -> Config {
    let Ok(text) = std::fs::read_to_string(config_path()) else {
        return Config::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

pub fn save(config: &Config) -> io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(config)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    std::fs::write(path, text)
}

#[cfg(test)]
mod tests {
    use super::Config;
    use crate::webdav::{AuthKind, ConnectionProfile};

    fn profile(name: &str) -> ConnectionProfile {
        ConnectionProfile {
            name: name.into(),
            url: "https://dav.example.com/".into(),
            auth: AuthKind::Basic,
            username: "user".into(),
            password: "secret".into(),
            ..Default::default()
        }
    }

    #[test]
    fn upsert_replaces_selected_profile() {
        let mut config = Config {
            profiles: vec![profile("A"), profile("B")],
            last_profile: 1,
        };
        let index = config.upsert(1, profile("renamed"));
        assert_eq!(index, 1);
        assert_eq!(config.profiles.len(), 2);
        assert_eq!(config.profiles[1].name, "renamed");
        assert_eq!(config.profiles[0].name, "A");
    }

    #[test]
    fn upsert_appends_new_profile() {
        let mut config = Config {
            profiles: vec![profile("A")],
            last_profile: 0,
        };
        let index = config.upsert(usize::MAX, profile("B"));
        assert_eq!(index, 1);
        assert_eq!(config.profiles.len(), 2);
        assert_eq!(config.profiles[1].name, "B");
    }
}
