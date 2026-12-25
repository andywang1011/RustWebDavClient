//! Connection settings persisted as JSON next to the executable.
//!
//! Passwords and bearer tokens are DPAPI-encrypted at the file boundary;
//! in-memory `Config` stays plaintext so the rest of the app is unchanged.

use std::collections::HashSet;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::crypto;
use crate::webdav::ConnectionProfile;

const FILE_NAME: &str = "connections.json";
const CREDENTIAL_FIELDS: [&str; 2] = ["password", "token"];

/// Colour scheme chosen from the menu bar.
///
/// `System` is the first-run state: the window follows Windows. Once the user
/// picks a side from the toggle, that side is fixed and restored on the next
/// launch, so the window no longer changes under them at dusk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeChoice {
    /// The appearance setting this choice asks cpui for.
    pub fn appearance(self) -> cpui::Appearance {
        match self {
            ThemeChoice::System => cpui::Appearance::System,
            ThemeChoice::Light => cpui::Appearance::Light,
            ThemeChoice::Dark => cpui::Appearance::Dark,
        }
    }

    /// What clicking the toggle should select, given what is on screen.
    ///
    /// Deriving it from the painted theme rather than from the stored choice
    /// means the first click on a dark Windows desktop goes to light: the
    /// button always changes what the user sees, never only the setting.
    pub fn toggled_from(is_dark: bool) -> Self {
        if is_dark {
            ThemeChoice::Light
        } else {
            ThemeChoice::Dark
        }
    }
}

/// URL-prefix accelerator for GitHub release API and WinFsp MSI requests.
///
/// `Direct` is the default so an existing installation keeps its exact
/// request URLs after upgrading. `GhfastTop` has no verified support for
/// `api.github.com`, so its prefix is applied only to the MSI download.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyPreset {
    #[default]
    Direct,
    GhProxyCom,
    GhProxyOrg,
    GhfastTop,
    Custom,
}

impl ProxyPreset {
    /// Whether this preset is known to be usable for `api.github.com` URLs.
    pub fn supports_api(self) -> bool {
        !matches!(self, Self::Direct | Self::GhfastTop)
    }

    /// The URL prefix to prepend to a full `https://github.com/...` or
    /// `https://api.github.com/...` URL. `None` means direct connection.
    pub fn prefix(self, custom: &str) -> Option<String> {
        match self {
            Self::Direct => None,
            Self::GhProxyCom => Some("https://gh-proxy.com/".to_owned()),
            Self::GhProxyOrg => Some("https://gh-proxy.org/".to_owned()),
            Self::GhfastTop => Some("https://ghfast.top/".to_owned()),
            Self::Custom => normalize_proxy_prefix(custom),
        }
    }

    /// Apply the configured prefix to an original GitHub URL. Both the update
    /// check and the WinFsp download go through this one rule, so the two
    /// requests stay consistent.
    pub fn proxied_url(self, custom: &str, original: &str, for_api: bool) -> String {
        if for_api && !self.supports_api() {
            return original.to_owned();
        }
        match self.prefix(custom) {
            Some(prefix) => format!("{prefix}{original}"),
            None => original.to_owned(),
        }
    }
}

/// Validate a user-supplied proxy prefix and make it end with exactly one slash.
fn normalize_proxy_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return None;
    }
    Some(format!("{}/", trimmed.trim_end_matches('/')))
}

/// Default for the startup update-check switch. A bool's derived default is
/// `false`, but both a fresh install and an upgraded config should keep the
/// update notice enabled, so this field needs an explicit `true` default.
fn default_update_enabled() -> bool {
    true
}

fn default_cache_max_age_secs() -> u64 {
    60 * 60
}

fn default_cache_max_size_mib() -> u64 {
    1024
}

fn default_cache_poll_interval_secs() -> u64 {
    60
}

/// Global policy for reclaiming unreferenced spool buffers.
///
/// Both limits apply only to buffers that no pending queue entry and no live
/// handle references: unsent writes are user data and are never discarded by
/// a cache cap. Zero in the persisted fields means "no limit" for that rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CachePolicy {
    /// Reclaim unreferenced buffers idle for at least this long.
    pub max_age: Option<Duration>,
    /// Cap the total bytes of reclaimable buffers, oldest activity first.
    pub max_bytes: Option<u64>,
    /// How often the mount process sweeps its spool directories.
    pub poll_interval: Duration,
}

impl Default for CachePolicy {
    fn default() -> Self {
        Self {
            max_age: Some(Duration::from_secs(default_cache_max_age_secs())),
            max_bytes: Some(default_cache_max_size_mib() * 1024 * 1024),
            poll_interval: Duration::from_secs(default_cache_poll_interval_secs()),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    pub profiles: Vec<ConnectionProfile>,
    pub last_profile: usize,
    /// Whether the logon task / Run key is registered. Persisted as the
    /// switch's state so startup never touches the system or creates tasks.
    #[serde(default)]
    pub autostart_enabled: bool,
    /// Legacy WinFsp prompt decline flag. Retained so older config files
    /// deserialize without loss, but the startup prompt has been replaced by
    /// the persistent banner, so the app no longer reads or writes it.
    #[serde(default)]
    pub winfsp_install_declined: bool,
    /// UI language tag chosen in the Language menu. Empty/absent means follow
    /// the system preference at install time.
    #[serde(default)]
    pub language: String,
    /// Light/dark choice made from the menu bar. Absent means "follow the
    /// system", which is what older config files get.
    #[serde(default)]
    pub theme: ThemeChoice,
    /// Whether the one-shot startup update check runs. Absent means enabled,
    /// so existing users keep getting notices after upgrading.
    #[serde(default = "default_update_enabled")]
    pub update_enabled: bool,
    /// The exact release tag the user chose to ignore. A matching release
    /// stays silent until a different tag arrives or the user clears it.
    #[serde(default)]
    pub update_skipped_tag: String,
    /// Unix seconds of the last completed update check. Persisted so the
    /// About dialog can still name the last check after a restart.
    #[serde(default)]
    pub update_last_check: Option<u64>,
    /// URL-prefix accelerator shared by the update check and WinFsp download.
    #[serde(default)]
    pub accel_proxy: ProxyPreset,
    /// Custom proxy URL prefix, used only when `accel_proxy` is `Custom`.
    #[serde(default)]
    pub accel_proxy_custom: String,
    /// Maximum idle time for an unreferenced spool buffer, in seconds.
    /// Zero disables the age rule.
    #[serde(default = "default_cache_max_age_secs")]
    pub cache_max_age_secs: u64,
    /// Maximum total bytes of reclaimable spool buffers, in MiB. Zero disables
    /// the size cap. Queued uploads are never counted as reclaimable.
    #[serde(default = "default_cache_max_size_mib")]
    pub cache_max_size_mib: u64,
    /// Interval between spool sweeps in the mount process, in seconds.
    #[serde(default = "default_cache_poll_interval_secs")]
    pub cache_poll_interval_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            profiles: Vec::new(),
            last_profile: 0,
            autostart_enabled: false,
            winfsp_install_declined: false,
            language: String::new(),
            theme: ThemeChoice::System,
            update_enabled: default_update_enabled(),
            update_skipped_tag: String::new(),
            update_last_check: None,
            accel_proxy: ProxyPreset::Direct,
            accel_proxy_custom: String::new(),
            cache_max_age_secs: default_cache_max_age_secs(),
            cache_max_size_mib: default_cache_max_size_mib(),
            cache_poll_interval_secs: default_cache_poll_interval_secs(),
        }
    }
}

impl Config {
    /// Resolve the persisted numbers into a spool sweep policy.
    pub fn cache_policy(&self) -> CachePolicy {
        CachePolicy {
            max_age: (self.cache_max_age_secs > 0)
                .then(|| Duration::from_secs(self.cache_max_age_secs)),
            max_bytes: (self.cache_max_size_mib > 0)
                .then(|| self.cache_max_size_mib.saturating_mul(1024 * 1024)),
            poll_interval: Duration::from_secs(self.cache_poll_interval_secs.max(1)),
        }
    }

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

    /// Update one service's `auto_mount` flag. Returns false when the id is
    /// unknown, so callers can avoid persisting a no-op.
    pub fn set_auto_mount(&mut self, id: &str, enabled: bool) -> bool {
        let Some(profile) = self.profiles.iter_mut().find(|profile| profile.id == id) else {
            return false;
        };
        profile.auto_mount = enabled;
        true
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
        self.migrate_with_system(&system_drives())
    }

    /// Migration core with an injectable set of occupied letters, so tests
    /// can simulate a service whose drive is still mounted on restart.
    fn migrate_with_system(&mut self, system: &HashSet<char>) -> bool {
        let before = serde_json::to_string(&*self).ok();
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

            // A configured drive letter is authoritative: when a service is
            // still mounted, its own letter legitimately shows up in
            // `system`. Reassigning it here silently changed the user's
            // choice on every restart. Only repair missing/invalid/duplicate
            // letters; never overwrite a valid, unique configured letter.
            let letter = normalize_drive(&profile.drive, system, &used_drives);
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

/// Resolve a stored drive letter during migration.
///
/// A valid letter that is unique among configured profiles is kept as-is,
/// even if it is currently mapped. That is the normal case for a service
/// whose mount process outlived the GUI. `system` is consulted only when a
/// replacement has to be picked.
fn normalize_drive(raw: &str, system: &HashSet<char>, used: &HashSet<char>) -> Option<char> {
    match valid_letter(raw) {
        Some(ch) if !used.contains(&ch) => Some(ch),
        _ => assign_drive(system, used),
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

/// Active configuration lives beside the executable so a portable install
/// carries its settings with it.
fn config_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("RustWebDavClient.exe"));
    exe.parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join(FILE_NAME)
}

/// Where versions before the exe-relative layout stored their settings. The
/// old directory name is retained only to migrate existing installations.
fn legacy_paths() -> Vec<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    ["RustWebDavClient", "WebDAVClient"]
        .iter()
        .map(|dir| base.join(dir).join(FILE_NAME))
        .collect()
}

fn invalid_data(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error.to_string())
}

/// Serialize with credentials encrypted. Only the file boundary sees
/// ciphertext; the rest of the application works with plaintext strings.
fn encode_config(config: &Config) -> io::Result<String> {
    let mut value = serde_json::to_value(config).map_err(invalid_data)?;
    if let Some(profiles) = value.get_mut("profiles").and_then(Value::as_array_mut) {
        for profile in profiles {
            for field in CREDENTIAL_FIELDS {
                let plain = profile
                    .get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let stored = crypto::protect(&plain).map_err(invalid_data)?;
                profile[field] = Value::String(stored);
            }
        }
    }
    serde_json::to_string_pretty(&value).map_err(invalid_data)
}

/// Deserialize with credentials decrypted. Legacy plaintext values pass
/// through unchanged, and undecryptable ciphertext is left as-is so it is
/// never silently discarded.
fn decode_config(text: &str) -> io::Result<Config> {
    let mut value: Value = serde_json::from_str(text).map_err(invalid_data)?;
    if let Some(profiles) = value.get_mut("profiles").and_then(Value::as_array_mut) {
        for profile in profiles {
            for field in CREDENTIAL_FIELDS {
                let stored = profile
                    .get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let plain = crypto::unprotect(&stored).unwrap_or(stored);
                profile[field] = Value::String(plain);
            }
        }
    }
    serde_json::from_value(value).map_err(invalid_data)
}

pub fn load() -> Config {
    let path = config_path();
    let (text, from_legacy) = match std::fs::read_to_string(&path) {
        Ok(text) => (text, false),
        Err(_) => {
            match legacy_paths()
                .into_iter()
                .find_map(|path| std::fs::read_to_string(path).ok())
            {
                Some(text) => (text, true),
                None => return Config::default(),
            }
        }
    };
    // PowerShell writes UTF-8 with a BOM; serde_json rejects the leading
    // U+FEFF, so strip it before parsing rather than silently losing settings.
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut config = decode_config(text).unwrap_or_default();
    // Persist repairs immediately: a generated id must stay stable across
    // restarts, otherwise `--profile <id>` would break after every launch.
    // Migrated configs are written to the new exe-relative path; the old
    // plaintext file is deliberately left in place as a recoverable backup.
    if config.migrate() || from_legacy {
        let _ = save(&config);
    }
    config
}

pub fn save(config: &Config) -> io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = encode_config(config)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &text)?;
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::Duration;

    use super::{
        CachePolicy, Config, FILE_NAME, ProxyPreset, ThemeChoice, assign_drive, config_path,
        decode_config, encode_config, valid_letter,
    };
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
    fn migration_keeps_drive_that_is_still_mounted() {
        // Regression: the mount process survives GUI shutdown, so the
        // configured letter is present in `system_drives()` on next launch.
        // It belongs to this service and must not be reassigned.
        let mut first = profile("A");
        first.id = "svc_w".into();
        first.drive = "W:".into();
        let mut config = Config {
            profiles: vec![first],
            last_profile: 0,
            ..Default::default()
        };
        let system: HashSet<char> = ['W'].into_iter().collect();

        assert!(
            !config.migrate_with_system(&system),
            "a healthy config must not be rewritten"
        );
        assert_eq!(config.profiles[0].drive, "W:");
    }

    #[test]
    fn migration_reassigns_only_duplicate_letters() {
        let mut a = profile("A");
        a.id = "svc_a".into();
        a.drive = "W:".into();
        let mut b = profile("B");
        b.id = "svc_b".into();
        b.drive = " W ".into();
        let mut config = Config {
            profiles: vec![a, b],
            last_profile: 0,
            ..Default::default()
        };
        let system: HashSet<char> = ['W'].into_iter().collect();

        config.migrate_with_system(&system);
        assert_eq!(config.profiles[0].drive, "W:");
        assert_ne!(config.profiles[1].drive, "W:");
        assert!(!config.profiles[1].drive.is_empty());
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
    fn set_auto_mount_updates_only_the_target_service() {
        let mut config = Config {
            profiles: vec![profile("A"), profile("B")],
            last_profile: 0,
            ..Default::default()
        };
        config.migrate();
        let id = config.profiles[1].id.clone();

        assert!(config.set_auto_mount(&id, true));
        assert!(config.profiles[1].auto_mount);
        assert!(!config.profiles[0].auto_mount);

        assert!(config.set_auto_mount(&id, false));
        assert!(!config.profiles[1].auto_mount);
        assert!(!config.set_auto_mount("missing", true));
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
    fn credentials_are_encrypted_in_storage() {
        let profile = profile("A");
        let config = Config {
            profiles: vec![profile],
            last_profile: 0,
            ..Default::default()
        };
        let text = encode_config(&config).expect("encode");
        assert!(!text.contains("secret"), "plaintext password leaked");
        assert!(text.contains("\"password\": \"enc:"), "storage: {text}");

        let restored = decode_config(&text).expect("decode");
        assert_eq!(restored.profiles[0].password, "secret");
    }

    #[test]
    fn legacy_plaintext_config_is_readable() {
        let legacy = r#"{"profiles":[{"name":"A","url":"https://dav.example.com/","username":"u","password":"old-secret","token":"old-token","auth":"Basic","accept_invalid_certs":false}],"last_profile":0}"#;
        let config = decode_config(legacy).expect("decode legacy");
        assert_eq!(config.profiles[0].password, "old-secret");
        assert_eq!(config.profiles[0].token, "old-token");
    }

    #[test]
    fn utf8_bom_is_tolerated() {
        let with_bom = format!("\u{feff}{}", r#"{"profiles":[],"last_profile":0}"#);
        let stripped = with_bom.strip_prefix('\u{feff}').unwrap_or(&with_bom);
        let config = decode_config(stripped).expect("BOM config");
        assert!(config.profiles.is_empty());
    }

    #[test]
    fn config_sits_next_to_executable() {
        let path = config_path();
        assert_eq!(path.file_name().and_then(|n| n.to_str()), Some(FILE_NAME));
        let exe = std::env::current_exe().expect("exe path");
        assert_eq!(path.parent(), exe.parent());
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
    fn winfsp_decline_defaults_to_false_and_round_trips() {
        let legacy = Config::default();
        assert!(!legacy.winfsp_install_declined);

        let declined = Config {
            winfsp_install_declined: true,
            ..Default::default()
        };
        let text = serde_json::to_string(&declined).expect("serialize");
        let restored: Config = serde_json::from_str(&text).expect("deserialize");
        assert!(restored.winfsp_install_declined);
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
    fn update_check_defaults_to_enabled_for_new_and_legacy_configs() {
        assert!(Config::default().update_enabled);
        // A config written before the switch existed must opt in, otherwise
        // existing users would silently stop receiving update notices.
        let legacy = r#"{"profiles":[],"last_profile":0}"#;
        let config: Config = serde_json::from_str(legacy).expect("legacy config");
        assert!(config.update_enabled);
        assert!(config.update_skipped_tag.is_empty());
        assert_eq!(config.update_last_check, None);
    }

    #[test]
    fn update_preferences_round_trip() {
        let config = Config {
            update_enabled: false,
            update_skipped_tag: "v0.3.0".to_owned(),
            update_last_check: Some(1_765_000_000),
            ..Default::default()
        };
        let text = serde_json::to_string(&config).expect("serialize");
        let restored: Config = serde_json::from_str(&text).expect("deserialize");
        assert!(!restored.update_enabled);
        assert_eq!(restored.update_skipped_tag, "v0.3.0");
        assert_eq!(restored.update_last_check, Some(1_765_000_000));
    }

    #[test]
    fn theme_defaults_to_following_the_system() {
        assert_eq!(Config::default().theme, ThemeChoice::System);
        // A config written before the menu-bar toggle existed must keep
        // following Windows rather than freezing the machine's current side.
        let legacy = r#"{"profiles":[],"last_profile":0}"#;
        let config: Config = serde_json::from_str(legacy).expect("legacy config");
        assert_eq!(config.theme, ThemeChoice::System);
    }

    #[test]
    fn theme_choice_round_trips_as_a_readable_word() {
        for (choice, stored) in [
            (ThemeChoice::System, "\"system\""),
            (ThemeChoice::Light, "\"light\""),
            (ThemeChoice::Dark, "\"dark\""),
        ] {
            assert_eq!(serde_json::to_string(&choice).expect("serialize"), stored);
            assert_eq!(
                serde_json::from_str::<ThemeChoice>(stored).expect("deserialize"),
                choice
            );
        }
    }

    #[test]
    fn toggle_always_lands_on_the_other_side_of_the_painted_theme() {
        // Following a dark system: the first click must visibly lighten the
        // window, not choose "dark" again because the stored choice said so.
        assert_eq!(ThemeChoice::toggled_from(true), ThemeChoice::Light);
        assert_eq!(ThemeChoice::toggled_from(false), ThemeChoice::Dark);
        assert_eq!(ThemeChoice::System.appearance(), cpui::Appearance::System);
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

    #[test]
    fn cache_policy_defaults_apply_to_legacy_configs() {
        let legacy = r#"{"profiles":[],"last_profile":0}"#;
        let config: Config = serde_json::from_str(legacy).expect("legacy config");
        assert_eq!(config.cache_max_age_secs, 3600);
        assert_eq!(config.cache_max_size_mib, 1024);
        assert_eq!(config.cache_poll_interval_secs, 60);
        assert_eq!(
            config.cache_policy(),
            CachePolicy {
                max_age: Some(Duration::from_secs(3600)),
                max_bytes: Some(1024 * 1024 * 1024),
                poll_interval: Duration::from_secs(60),
            }
        );
    }

    #[test]
    fn accel_proxy_defaults_to_direct_for_legacy_configs() {
        assert_eq!(Config::default().accel_proxy, ProxyPreset::Direct);
        let legacy = r#"{"profiles":[],"last_profile":0}"#;
        let config: Config = serde_json::from_str(legacy).expect("legacy config");
        assert_eq!(config.accel_proxy, ProxyPreset::Direct);
        assert!(config.accel_proxy_custom.is_empty());
    }

    #[test]
    fn accel_proxy_round_trips() {
        let config = Config {
            accel_proxy: ProxyPreset::Custom,
            accel_proxy_custom: "https://proxy.example.com/".into(),
            ..Default::default()
        };
        let text = serde_json::to_string(&config).expect("serialize");
        let restored: Config = serde_json::from_str(&text).expect("deserialize");
        assert_eq!(restored.accel_proxy, ProxyPreset::Custom);
        assert_eq!(restored.accel_proxy_custom, "https://proxy.example.com/");
    }

    #[test]
    fn proxy_prefix_applies_to_both_api_and_release_urls() {
        const API: &str =
            "https://api.github.com/repos/andywang1011/RustWebDavClient/releases/latest";
        const MSI: &str =
            "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi";
        assert_eq!(ProxyPreset::Direct.proxied_url("", API, true), API);
        assert_eq!(ProxyPreset::Direct.proxied_url("", MSI, false), MSI);
        assert_eq!(
            ProxyPreset::GhProxyCom.proxied_url("", API, true),
            format!("https://gh-proxy.com/{API}")
        );
        assert_eq!(
            ProxyPreset::GhProxyOrg.proxied_url("", MSI, false),
            format!("https://gh-proxy.org/{MSI}")
        );
        // GhfastTop has no verified API support, so only downloads use it.
        assert_eq!(ProxyPreset::GhfastTop.proxied_url("", API, true), API);
        assert_eq!(
            ProxyPreset::GhfastTop.proxied_url("", MSI, false),
            format!("https://ghfast.top/{MSI}")
        );
    }

    #[test]
    fn custom_proxy_prefix_requires_http_scheme_and_normalizes_slashes() {
        const API: &str =
            "https://api.github.com/repos/andywang1011/RustWebDavClient/releases/latest";
        assert_eq!(
            ProxyPreset::Custom.proxied_url("  https://proxy.example.com/base///  ", API, true),
            format!("https://proxy.example.com/base/{API}")
        );
        assert_eq!(
            ProxyPreset::Custom.proxied_url("proxy.example.com", API, true),
            API
        );
        assert_eq!(ProxyPreset::Custom.proxied_url("", API, true), API);
    }

    #[test]
    fn cache_policy_zero_values_disable_only_those_rules() {
        let config = Config {
            cache_max_age_secs: 0,
            cache_max_size_mib: 512,
            cache_poll_interval_secs: 0,
            ..Default::default()
        };
        let policy = config.cache_policy();
        assert_eq!(policy.max_age, None);
        assert_eq!(policy.max_bytes, Some(512 * 1024 * 1024));
        assert_eq!(policy.poll_interval, Duration::from_secs(1));
    }
}
