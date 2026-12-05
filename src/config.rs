//! Connection settings persisted as JSON in the per-user data directory.

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::webdav::ConnectionProfile;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    pub profiles: Vec<ConnectionProfile>,
    pub last_profile: usize,
    /// Whether the logon task / Run key is registered. Persisted as the
    /// switch's state so startup never touches the system or creates tasks.
    #[serde(default)]
    pub autostart_enabled: bool,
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

    /// Find a profile by its stable id. Used by the `--profile` mount flag
    /// and the service list (phase 3+).
    pub fn find_by_id(&self, id: &str) -> Option<&ConnectionProfile> {
        self.profiles.iter().find(|profile| profile.id == id)
    }

    /// Find the index of a profile by its stable id.
    pub fn find_index_by_id(&self, id: &str) -> Option<usize> {
        self.profiles.iter().position(|profile| profile.id == id)
    }

    /// Add a new service, assigning a unique id and a free drive letter when
    /// the form did not provide them. Returns the new profile's index.
    pub fn add_profile(&mut self, mut profile: ConnectionProfile) -> usize {
        if profile.id.trim().is_empty() || self.find_by_id(&profile.id).is_some() {
            profile.id = ConnectionProfile::new_id();
        }
        let system = system_drives();
        let used: HashSet<char> = self
            .profiles
            .iter()
            .filter_map(|item| valid_letter(&item.drive))
            .collect();
        if valid_letter(&profile.drive)
            .filter(|ch| !system.contains(ch) && !used.contains(ch))
            .is_none()
        {
            profile.drive = assign_drive(&system, &used)
                .map(|ch| format!("{ch}:"))
                .unwrap_or_default();
        }
        self.profiles.push(profile);
        self.last_profile = self.profiles.len() - 1;
        self.last_profile
    }

    /// Delete a service by id and keep the selection in range.
    pub fn remove_by_id(&mut self, id: &str) -> Option<ConnectionProfile> {
        let index = self.find_index_by_id(id)?;
        let removed = self.profiles.remove(index);
        if self.last_profile >= self.profiles.len() {
            self.last_profile = self.profiles.len().saturating_sub(1);
        } else if index < self.last_profile {
            self.last_profile -= 1;
        }
        Some(removed)
    }

    /// Repair a config loaded from an older version: assign missing ids,
    /// normalize and de-duplicate drive letters, and clamp `last_profile`.
    /// Safe to call on every load — a healthy config is left unchanged.
    /// Returns `true` when anything was changed so the caller can persist it.
    pub fn migrate(&mut self) -> bool {
        let before = serde_json::to_string(&*self).ok();
        let system_drives = system_drives();
        let mut used_ids: HashSet<String> = HashSet::new();
        let mut used_drives: HashSet<char> = HashSet::new();

        for profile in &mut self.profiles {
            if profile.id.trim().is_empty() || used_ids.contains(&profile.id) {
                let mut id = ConnectionProfile::new_id();
                while used_ids.contains(&id) {
                    id = ConnectionProfile::new_id();
                }
                profile.id = id.clone();
            }
            used_ids.insert(profile.id.clone());

            let letter = valid_letter(&profile.drive)
                .filter(|ch| !system_drives.contains(ch) && !used_drives.contains(ch));
            let letter = letter.or_else(|| assign_drive(&system_drives, &used_drives));
            profile.drive = letter.map(|ch| format!("{ch}:")).unwrap_or_default();
            if let Some(ch) = letter {
                used_drives.insert(ch);
            }
        }

        if self.last_profile >= self.profiles.len() {
            self.last_profile = self.profiles.len().saturating_sub(1);
        }

        before.as_deref() != serde_json::to_string(&*self).ok().as_deref()
    }
}

/// Parse a drive string like `X:` / `x:` / `X` into its letter.
/// Rejects anything that is not a single ASCII letter with an optional colon.
pub(crate) fn valid_letter(raw: &str) -> Option<char> {
    let mut chars = raw.trim().chars();
    let ch = chars.next()?;
    if !ch.is_ascii_alphabetic() {
        return None;
    }
    let rest: String = chars.collect();
    if rest.is_empty() || rest == ":" {
        Some(ch.to_ascii_uppercase())
    } else {
        None
    }
}

/// Pick the highest free drive from `Z:` down to `C:`.
fn assign_drive(system: &HashSet<char>, used: &HashSet<char>) -> Option<char> {
    ('C'..='Z')
        .rev()
        .find(|ch| !system.contains(ch) && !used.contains(ch))
}

/// Drive letters currently mapped on the system. Uses filesystem probes
/// instead of `GetLogicalDrives()` so the default GNU build needs no extra
/// Windows API feature (which would pull in `dlltool`).
pub(crate) fn system_drives() -> HashSet<char> {
    ('A'..='Z')
        .filter(|ch| PathBuf::from(format!("{ch}:\\")).exists())
        .collect()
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
    let mut config: Config = serde_json::from_str(&text).unwrap_or_default();
    // Persist repairs immediately: a generated id must stay stable across
    // restarts, otherwise `--profile <id>` would break after every launch.
    if config.migrate() {
        let _ = save(&config);
    }
    config
}

pub fn save(config: &Config) -> io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string_pretty(config)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{Config, assign_drive, valid_letter};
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
            ..Default::default()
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
            ..Default::default()
        };
        let index = config.upsert(usize::MAX, profile("B"));
        assert_eq!(index, 1);
        assert_eq!(config.profiles.len(), 2);
        assert_eq!(config.profiles[1].name, "B");
    }

    #[test]
    fn migration_fills_ids_and_drives() {
        // Simulate a config written before id/auto_mount/drive existed.
        let mut config = Config {
            profiles: vec![profile("A"), profile("B")],
            last_profile: 0,
            ..Default::default()
        };
        assert!(config.migrate());
        assert!(!config.migrate(), "second migration must be a no-op");

        assert_eq!(config.profiles.len(), 2);
        assert_ne!(config.profiles[0].id, config.profiles[1].id);
        assert!(config.profiles[0].id.starts_with("svc_"));
        assert!(!config.profiles[0].drive.is_empty());
        assert!(!config.profiles[1].drive.is_empty());
        assert_ne!(config.profiles[0].drive, config.profiles[1].drive);
        assert!(!config.profiles[0].auto_mount);
    }

    #[test]
    fn migration_preserves_explicit_values() {
        let mut first = profile("A");
        first.id = "svc_fixed".into();
        first.drive = "Q:".into();
        first.auto_mount = true;
        let mut config = Config {
            profiles: vec![first, profile("B")],
            last_profile: 0,
            ..Default::default()
        };
        config.migrate();

        assert_eq!(config.profiles[0].id, "svc_fixed");
        assert_eq!(config.profiles[0].drive, "Q:");
        assert!(config.profiles[0].auto_mount);
    }

    #[test]
    fn migration_deduplicates_and_normalizes_drives() {
        let mut a = profile("A");
        let mut b = profile("B");
        a.drive = "x:".into();
        b.drive = " X ".into();
        let mut config = Config {
            profiles: vec![a, b],
            last_profile: 0,
            ..Default::default()
        };
        config.migrate();

        assert_eq!(config.profiles[0].drive, "X:");
        assert_ne!(config.profiles[1].drive, "X:");
        assert!(!config.profiles[1].drive.is_empty());
    }

    #[test]
    fn migration_clamps_out_of_range_selection() {
        let mut config = Config {
            profiles: vec![profile("A")],
            last_profile: 7,
            ..Default::default()
        };
        config.migrate();
        assert_eq!(config.last_profile, 0);
    }

    #[test]
    fn find_by_id_locates_profile() {
        let mut config = Config {
            profiles: vec![profile("A"), profile("B")],
            last_profile: 0,
            ..Default::default()
        };
        config.migrate();
        let id = config.profiles[1].id.clone();
        assert_eq!(config.find_index_by_id(&id), Some(1));
        assert_eq!(config.find_by_id(&id).unwrap().name, "B");
        assert!(config.find_by_id("missing").is_none());
    }

    #[test]
    fn add_profile_assigns_id_and_drive() {
        let mut config = Config {
            profiles: vec![profile("A")],
            last_profile: 0,
            ..Default::default()
        };
        config.migrate();
        let mut added = profile("B");
        added.id.clear();
        added.drive.clear();
        let index = config.add_profile(added);

        assert_eq!(index, 1);
        assert_eq!(config.last_profile, 1);
        assert!(config.profiles[1].id.starts_with("svc_"));
        assert_ne!(config.profiles[1].id, config.profiles[0].id);
        assert!(!config.profiles[1].drive.is_empty());
        assert_ne!(config.profiles[1].drive, config.profiles[0].drive);
    }

    #[test]
    fn remove_by_id_keeps_selection_in_range() {
        let mut config = Config {
            profiles: vec![profile("A"), profile("B"), profile("C")],
            last_profile: 2,
            ..Default::default()
        };
        config.migrate();
        let id = config.profiles[1].id.clone();
        let removed = config.remove_by_id(&id).expect("remove B");
        assert_eq!(removed.name, "B");
        assert_eq!(config.profiles.len(), 2);
        assert_eq!(config.last_profile, 1);
        assert!(config.find_by_id(&id).is_none());

        let id = config.profiles[0].id.clone();
        config.remove_by_id(&id);
        assert_eq!(config.last_profile, 0);
    }

    #[test]
    fn assign_drive_skips_taken_letters() {
        let system = HashSet::new();
        let mut used = HashSet::new();
        used.insert('Z');
        used.insert('Y');
        assert_eq!(assign_drive(&system, &used), Some('X'));
    }

    #[test]
    fn autostart_switch_defaults_to_off() {
        let config = Config::default();
        assert!(!config.autostart_enabled);

        // A config written before the switch existed must deserialize with
        // the switch off — loading it must never register a task.
        let legacy = r#"{"profiles":[],"last_profile":0}"#;
        let config: Config = serde_json::from_str(legacy).expect("legacy config");
        assert!(!config.autostart_enabled);
    }

    #[test]
    fn autostart_switch_round_trips() {
        let config = Config {
            autostart_enabled: true,
            ..Default::default()
        };
        let text = serde_json::to_string(&config).expect("serialize");
        let restored: Config = serde_json::from_str(&text).expect("deserialize");
        assert!(restored.autostart_enabled);
    }

    #[test]
    fn valid_letter_accepts_only_single_letter() {
        assert_eq!(valid_letter("X:"), Some('X'));
        assert_eq!(valid_letter(" x "), Some('X'));
        assert_eq!(valid_letter("Q"), Some('Q'));
        assert_eq!(valid_letter("X:\\"), None);
        assert_eq!(valid_letter("1:"), None);
        assert_eq!(valid_letter(""), None);
    }
}
