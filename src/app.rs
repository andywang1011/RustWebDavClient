//! The cpui application: connection screen, file browser and all interactions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::{
    Align, App, FileDialog, IconName, Shortcut, Sort, SortDirection, TableColumn, Tone, Ui, t,
};
use url::Url;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::config::{self, Config};
use crate::mount::{
    self,
    status::{self as mount_status, MountState, MountStatus},
};
use crate::task;
use crate::webdav::{AuthKind, ConnectionProfile, DavClient, DavItem, ErrorCategory, join, parent};
use crate::worker::{Event, Job, ProbeFailure, Worker};

/// How long to keep repainting after a mount/unmount request. The child
/// process writes its status file asynchronously, so the badge cannot be
/// finalised on the click frame alone. Kept short: it only bridges the gap
/// until the first status poll sees the result.
const SETTLE_REPAINT: Duration = Duration::from_secs(6);

/// Status-file scan interval while an operation is settling.
const SETTLE_SCAN_INTERVAL: Duration = Duration::from_millis(200);
/// Normal idle scan interval.
const IDLE_SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// Project releases page, linked from the About dialog.
const RELEASES_URL: &str = "https://github.com/andywang1011/RustWebDavClient/releases";

/// A settle deadline is active while `now` is still before it.
fn is_settling(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|deadline| now < deadline)
}

/// Poll interval for the current frame: fast during a settle window, slow
/// otherwise.
fn scan_interval(settling: bool) -> Duration {
    if settling {
        SETTLE_SCAN_INTERVAL
    } else {
        IDLE_SCAN_INTERVAL
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Services,
    Edit,
    Browser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialog {
    None,
    NewFolder,
    Rename,
}

/// What a row action in the service table asks the app to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowAction {
    Browse,
    Edit,
    Mount,
    Unmount,
    Delete,
}

/// Result of the non-persisted reachability probe for one service.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ProbeOutcome {
    Reachable,
    Failed {
        category: ErrorCategory,
        error: String,
    },
}

impl ProbeOutcome {
    fn from_result(result: &Result<(), ProbeFailure>) -> Self {
        match result {
            Ok(()) => Self::Reachable,
            Err(failure) => Self::Failed {
                category: failure.category,
                error: failure.error.clone(),
            },
        }
    }

    fn badge(&self) -> String {
        match self {
            Self::Reachable => t!("badge-unmounted").to_string(),
            Self::Failed { category, .. } => category.label(),
        }
    }

    fn is_failure(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

/// The badge shown in the service table. Mount state comes from status files;
/// reachability is a separate, non-persisted probe.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ServiceStatus {
    Mounted,
    Starting,
    Failed(String),
    Unmounted,
}

impl ServiceStatus {
    fn from_mount(status: Option<&MountStatus>) -> Self {
        match status.map(|status| status.state) {
            Some(MountState::Mounted) => Self::Mounted,
            Some(MountState::Starting) => Self::Starting,
            Some(MountState::Failed) => Self::Failed(
                status
                    .and_then(|status| status.error.clone())
                    .unwrap_or_else(|| t!("badge-unknown-error").to_string()),
            ),
            None => Self::Unmounted,
        }
    }

    fn label(&self, probe: Option<&ProbeOutcome>) -> String {
        match self {
            Self::Mounted => t!("badge-mounted").to_string(),
            Self::Starting => t!("badge-starting").to_string(),
            Self::Failed(error) => {
                let short: String = error.chars().take(24).collect();
                t!("badge-mount-failed", error = &short).to_string()
            }
            Self::Unmounted => match probe {
                Some(outcome) => outcome.badge(),
                None => t!("badge-detecting").to_string(),
            },
        }
    }

    fn tone(&self, probe: Option<&ProbeOutcome>) -> Tone {
        match self {
            Self::Mounted => Tone::Success,
            Self::Starting => Tone::Accent,
            Self::Failed(_) => Tone::Danger,
            Self::Unmounted if probe.is_some_and(ProbeOutcome::is_failure) => Tone::Danger,
            Self::Unmounted => Tone::Neutral,
        }
    }
}

/// Owned snapshot for one service row. cpui is immediate-mode: all data the
/// table closure reads is collected before the closure runs, so the closure
/// never borrows `self` mutably.
#[derive(Debug, Clone)]
struct ServiceRow {
    id: String,
    name: String,
    url: String,
    drive: String,
    auto_mount: bool,
    mount: ServiceStatus,
    probe: Option<ProbeOutcome>,
}

impl ServiceRow {
    fn label(&self) -> String {
        match (&self.mount, &self.probe) {
            // Only opted-in services are probed. A service whose auto_mount
            // switch is off has no pending check, so "detecting" would be a
            // permanent lie; report the plain state instead.
            (ServiceStatus::Unmounted, None) if !self.auto_mount => {
                t!("badge-unmounted").to_string()
            }
            _ => self.mount.label(self.probe.as_ref()),
        }
    }

    fn tone(&self) -> Tone {
        self.mount.tone(self.probe.as_ref())
    }
}

/// Everything on screen is derived from this struct; widgets never own state.
pub struct ClientApp {
    config: Config,
    worker: Option<Worker>,

    view: View,
    dialog: Dialog,

    // Service list
    service_selected: Option<usize>,
    mount_states: HashMap<String, MountStatus>,
    /// Failed mounts write an error and exit. Keep the last message in memory
    /// so the badge stays informative after the status file is cleaned up.
    failures: HashMap<String, String>,
    reachability: HashMap<String, ProbeOutcome>,
    probing: HashSet<String>,
    last_scan: Option<Instant>,
    last_supervisor_check: Option<Instant>,
    refresh_requested: bool,
    /// Deadline for temporary repaints after a mount/unmount click. cpui only
    /// redraws on an event; the mount child writes its status file later, so
    /// without this the badge stays stale until the next mouse click.
    settle_until: Option<Instant>,
    browser_profile_id: Option<String>,
    pending_delete_profile: Option<String>,

    // Connection / edit form
    profile_index: usize,
    form: ConnectionProfile,
    drive_choices: Vec<String>,
    drive_choice_index: usize,

    // Browser
    client: Option<Arc<DavClient>>,
    path: String,
    history: Vec<String>,
    items: Vec<DavItem>,
    selected: Option<usize>,
    multi_selected: BTreeSet<usize>,
    filter: String,
    sort: Option<Sort>,

    // Operation status
    busy: Option<String>,
    progress: Option<(u64, u64)>,
    status: String,

    // Dialog fields
    new_folder_name: String,
    rename_name: String,
    pending_delete: Option<usize>,
    /// Error surfaced to the user through a cpui alert dialog in the main
    /// window, so it uses the same theme as the rest of the UI.
    pending_error: Option<(String, String)>,

    // WinFsp runtime availability. Browsing still works without it, but every
    // mount path (button, switch, supervisor) is gated on this flag.
    winfsp_available: bool,
    winfsp_prompt: bool,
    winfsp_prompt_seen: bool,
    winfsp_installing: bool,

    // File dialogs are asynchronous; flags prevent duplicate submissions.
    want_upload: bool,
    download_target: Option<usize>,
    upload_progress_id: u64,
}

impl ClientApp {
    pub fn new(config: Config) -> Self {
        // `main` already installs the catalog; this also covers unit tests and
        // any embedding that constructs the app directly.
        crate::i18n::install();
        // Restore the user's language choice before rendering any widget.
        if !config.language.is_empty() {
            cpui::i18n::set_language(&config.language);
        }
        let profile_index = config
            .last_profile
            .min(config.profiles.len().saturating_sub(1));
        let form = config
            .current()
            .cloned()
            .unwrap_or_else(|| ConnectionProfile {
                url: "https://".into(),
                auth: AuthKind::Anonymous,
                ..Default::default()
            });
        let winfsp_available = crate::mount::winfsp_install::is_installed();
        let winfsp_prompt = !winfsp_available && !config.winfsp_install_declined;
        Self {
            config,
            worker: None,
            view: View::Services,
            dialog: Dialog::None,
            service_selected: None,
            mount_states: HashMap::new(),
            failures: HashMap::new(),
            reachability: HashMap::new(),
            probing: HashSet::new(),
            last_scan: None,
            last_supervisor_check: None,
            refresh_requested: false,
            settle_until: None,
            browser_profile_id: None,
            pending_delete_profile: None,
            profile_index,
            form,
            drive_choices: Vec::new(),
            drive_choice_index: 0,
            client: None,
            path: "/".into(),
            history: Vec::new(),
            items: Vec::new(),
            selected: None,
            multi_selected: BTreeSet::new(),
            filter: String::new(),
            sort: None,
            busy: None,
            progress: None,
            status: t!("status-ready").to_string(),
            new_folder_name: String::new(),
            rename_name: String::new(),
            pending_delete: None,
            pending_error: None,
            winfsp_available,
            winfsp_prompt,
            winfsp_prompt_seen: false,
            winfsp_installing: false,
            want_upload: false,
            download_target: None,
            upload_progress_id: 0,
        }
    }

    // -- state transitions -------------------------------------------------

    /// Available drive letters for the edit form. The current value is always
    /// kept so editing an occupied drive does not silently change it.
    fn build_drive_choices(&self) -> Vec<String> {
        let mut choices = Vec::new();
        if let Some(ch) = config::valid_letter(&self.form.drive) {
            choices.push(format!("{ch}:"));
        }
        let system = config::system_drives();
        let used: HashSet<char> = self
            .config
            .profiles
            .iter()
            .filter(|profile| profile.id != self.form.id)
            .filter_map(|profile| config::valid_letter(&profile.drive))
            .collect();
        for ch in ('C'..='Z').rev() {
            if !system.contains(&ch) && !used.contains(&ch) {
                let drive = format!("{ch}:");
                if !choices.contains(&drive) {
                    choices.push(drive);
                }
            }
        }
        if choices.is_empty() {
            choices.push(String::new());
        }
        choices
    }

    fn prepare_drive_choices(&mut self) {
        let choices = self.build_drive_choices();
        self.drive_choice_index = choices
            .iter()
            .position(|drive| config::valid_letter(drive) == config::valid_letter(&self.form.drive))
            .unwrap_or(0);
        self.drive_choices = choices;
    }

    fn new_service(&mut self) {
        self.profile_index = usize::MAX;
        self.form = ConnectionProfile {
            url: "https://".into(),
            auth: AuthKind::Anonymous,
            ..Default::default()
        };
        self.view = View::Edit;
        self.status = t!("status-new-service").to_string();
        self.prepare_drive_choices();
    }

    fn edit_service(&mut self, id: &str) {
        let Some(index) = self.config.find_index_by_id(id) else {
            return;
        };
        self.profile_index = index;
        self.form = self.config.profiles[index].clone();
        self.view = View::Edit;
        self.status = t!("status-edit-service", name = &self.form.display_name()).to_string();
        self.prepare_drive_choices();
    }

    fn browse_service(&mut self, id: &str) {
        let Some(profile) = self.config.find_by_id(id).cloned() else {
            return;
        };
        self.profile_index = self.config.find_index_by_id(id).unwrap_or(usize::MAX);
        self.form = profile;
        self.prepare_drive_choices();
        self.start_connect();
    }

    fn remove_service(&mut self, id: &str) {
        if self.mount_states.contains_key(id)
            && let Err(error) = self.unmount_service(id)
        {
            self.status = t!("status-delete-unmount-failed", error = &error).to_string();
            return;
        }
        let Some(removed) = self.config.remove_by_id(id) else {
            return;
        };
        if let Err(error) = config::save(&self.config) {
            self.status = t!("status-delete-failed", error = &error.to_string()).to_string();
            // Keep the in-memory removal visible, but tell the user that a
            // restart will bring the service back.
            self.config.profiles.push(removed);
            return;
        }
        self.reachability.remove(id);
        self.probing.remove(id);
        self.mount_states.remove(id);
        self.failures.remove(id);
        self.status = t!("status-deleted", name = &removed.display_name()).to_string();
    }

    /// Write the visible form back into the persisted profile list. A brand
    /// new form is added via `add_profile` so it gets a stable id and drive.
    fn persist_form(&mut self) -> bool {
        let mut form = self.form.clone();
        form.url = form.url.trim().to_owned();
        if let Some(drive) = self.drive_choices.get(self.drive_choice_index) {
            form.drive = drive.clone();
        }
        if form.name.trim().is_empty() {
            form.name = suggest_name(&form.url);
        }
        let index = if self.profile_index == usize::MAX {
            self.config.add_profile(form)
        } else {
            self.config.upsert(self.profile_index, form)
        };
        self.profile_index = index;
        self.config.last_profile = index;
        self.form = self.config.profiles[index].clone();
        match config::save(&self.config) {
            Ok(()) => true,
            Err(error) => {
                self.status = t!("status-save-failed", error = &error.to_string()).to_string();
                false
            }
        }
    }

    /// Three-level drive conflict check: config, live status, then system.
    /// `except_id` is the service being (re)mounted; its own mapped drive is
    /// not treated as a conflict.
    fn drive_conflict(&self, drive: &str, except_id: Option<&str>) -> Option<String> {
        self.drive_conflict_with_system(drive, except_id, &config::system_drives())
    }

    /// Conflict check with an injectable system-drive set. Tests use this to
    /// avoid depending on whatever letters happen to be mapped on the host.
    fn drive_conflict_with_system(
        &self,
        drive: &str,
        except_id: Option<&str>,
        system: &HashSet<char>,
    ) -> Option<String> {
        let Some(ch) = config::valid_letter(drive) else {
            return Some(t!("drive-invalid").to_string());
        };
        let other = except_id.unwrap_or("");
        if self
            .config
            .profiles
            .iter()
            .any(|profile| profile.id != other && config::valid_letter(&profile.drive) == Some(ch))
        {
            return Some(t!("drive-config-conflict").to_string());
        }
        if self.mount_states.values().any(|status| {
            status.profile_id != other && config::valid_letter(&status.drive) == Some(ch)
        }) {
            return Some(t!("drive-mount-conflict").to_string());
        }
        let own_drive = except_id
            .and_then(|id| self.mount_states.get(id))
            .and_then(|status| config::valid_letter(&status.drive))
            == Some(ch);
        if !own_drive && system.contains(&ch) {
            return Some(t!("drive-system-conflict").to_string());
        }
        None
    }

    fn mount_service(&mut self, id: &str) {
        let Some(profile) = self.config.find_by_id(id).cloned() else {
            return;
        };
        if profile.drive.trim().is_empty() {
            self.status = t!("status-mount-no-drive").to_string();
            return;
        }
        if let Some(reason) = self.drive_conflict(&profile.drive, Some(id)) {
            self.status = t!(
                "status-mount-failed",
                name = &profile.display_name(),
                reason = &reason
            )
            .to_string();
            return;
        }
        if !self.winfsp_available {
            self.status = t!("status-mount-no-winfsp").to_string();
            return;
        }
        match mount::spawn_mount(id, &profile.drive) {
            Ok(_) => {
                self.status = t!(
                    "status-mounting",
                    name = &profile.display_name(),
                    drive = &profile.drive
                )
                .to_string();
                // A previous supervisor may have retired while idle. Clear
                // that marker and bring it back so this mount is watched too.
                mount::status::clear_idle();
                self.ensure_supervisor();
                self.refresh_requested = true;
                self.settle_until = Some(Instant::now() + SETTLE_REPAINT);
            }
            Err(error) => self.status = t!("status-mount-spawn-failed", error = &error).to_string(),
        }
    }

    /// Explicit unmount is a fresh "do not mount this service" decision:
    /// turn its `auto_mount` switch off so a later GUI start or a supervisor
    /// restart cannot silently bring it back.
    fn unmount_service(&mut self, id: &str) -> Result<(), String> {
        self.unmount_service_impl(id, true)
    }

    /// Unmount as part of a remount: keep `auto_mount` unchanged because the
    /// user only changed the drive letter, not the mounting intent.
    fn unmount_service_for_remount(&mut self, id: &str) -> Result<(), String> {
        self.unmount_service_impl(id, false)
    }

    fn unmount_service_impl(&mut self, id: &str, disable_auto_mount: bool) -> Result<(), String> {
        let Some(status) = self.mount_states.get(id).cloned() else {
            return Err(t!("error-not-mounted").to_string());
        };
        let name = self
            .config
            .find_by_id(id)
            .map(|profile| profile.display_name().to_owned())
            .unwrap_or_else(|| id.to_owned());
        mount::unmount(id, status.pid)?;
        self.mount_states.remove(id);
        self.failures.remove(id);

        if disable_auto_mount {
            let was_auto = self
                .config
                .find_by_id(id)
                .is_some_and(|profile| profile.auto_mount);
            if self.config.set_auto_mount(id, false) {
                match config::save(&self.config) {
                    Ok(()) => {
                        self.status = t!("status-unmounted-auto-off", name = &name).to_string()
                    }
                    Err(error) => {
                        // Keep memory and disk consistent so a later restart
                        // does not silently re-enable the service.
                        let _ = self.config.set_auto_mount(id, was_auto);
                        self.status =
                            t!("status-unmount-auto-off-failed", error = &error.to_string())
                                .to_string();
                    }
                }
                // Wake the supervisor at once so it retires this service
                // instead of waiting for the 5-second config poll.
                mount::signal::notify();
                // Drop any in-flight probe result; an opted-out service must
                // not keep showing a network/auth badge.
                self.reachability.remove(id);
                self.probing.remove(id);
            }
        }

        // The mount process is gone; do not let a stale status file reappear.
        self.poll_mounts();
        self.settle_until = Some(Instant::now() + SETTLE_REPAINT);
        Ok(())
    }

    /// All auto-mount services are owned by the resident supervisor, not by
    /// fire-and-forget GUI children. A supervisor started here keeps watching
    /// after this window closes and recovers killed mount processes; one
    /// already started by the logon task is left untouched (the named mutex
    /// makes the second instance a no-op).
    fn ensure_supervisor(&mut self) {
        if !self.winfsp_available {
            return;
        }
        let has_targets = self
            .config
            .profiles
            .iter()
            .any(|profile| profile.auto_mount && !profile.drive.trim().is_empty());
        if !has_targets {
            return;
        }
        match mount::autostart::ensure_running() {
            Ok(started) => {
                if started {
                    self.status = t!("status-supervisor-started").to_string();
                }
            }
            Err(error) => self.status = t!("status-supervisor-failed", error = &error).to_string(),
        }
    }

    /// The user declined (or dismissed) the WinFsp prompt. Persist the choice
    /// so we do not nag on every launch, but keep all mount paths disabled.
    fn decline_winfsp(&mut self) {
        self.winfsp_prompt = false;
        self.winfsp_prompt_seen = false;
        self.config.winfsp_install_declined = true;
        match config::save(&self.config) {
            Ok(()) => self.status = t!("status-winfsp-declined").to_string(),
            Err(error) => {
                self.status =
                    t!("status-preferences-save-failed", error = &error.to_string()).to_string()
            }
        }
    }

    /// Start the guided install on the worker thread so the GUI stays alive
    /// while the MSI is downloaded and applied.
    fn start_winfsp_install(&mut self) {
        self.winfsp_prompt = false;
        self.winfsp_prompt_seen = false;
        self.config.winfsp_install_declined = false;
        let _ = config::save(&self.config);
        self.winfsp_installing = true;
        self.status = t!("status-winfsp-installing").to_string();
        match self.worker.as_mut() {
            Some(worker) => worker.submit(Job::InstallWinFsp),
            None => {
                self.winfsp_installing = false;
                self.status = t!("status-ui-not-ready").to_string();
            }
        }
    }

    /// Save the form and, if the drive changed while the service was mounted,
    /// remount on the new drive instead of leaving the old drive behind.
    /// Whether a just-saved profile should be mounted immediately. Only a
    /// service that is not already mounted and opted into auto-mount qualifies;
    /// a mounted profile is handled by the drive-change remount branch instead.
    fn should_mount_after_save(profile: &ConnectionProfile, was_mounted: bool) -> bool {
        profile.auto_mount && !profile.drive.trim().is_empty() && !was_mounted
    }

    fn save_service(&mut self) -> bool {
        let id = self.form.id.clone();
        let old_drive = self
            .config
            .find_by_id(&id)
            .map(|profile| profile.drive.clone());
        let was_mounted = self.mount_states.contains_key(&id);
        if !self.persist_form() {
            return false;
        }
        // A brand-new profile gets a fresh id inside persist_form(); reading
        // the id back from the form avoids looking up the pre-save placeholder.
        let saved_id = self.form.id.clone();
        let new_drive = self
            .config
            .find_by_id(&saved_id)
            .map(|profile| profile.drive.clone())
            .unwrap_or_default();
        if was_mounted && old_drive.as_deref() != Some(new_drive.as_str()) {
            if let Err(error) = self.unmount_service_for_remount(&saved_id) {
                self.status = t!("status-remount-failed", error = &error).to_string();
                return true;
            }
            self.mount_service(&saved_id);
            self.status = t!("status-remounted", drive = &new_drive).to_string();
        } else if self
            .config
            .find_by_id(&saved_id)
            .is_some_and(|profile| Self::should_mount_after_save(profile, was_mounted))
        {
            self.mount_service(&saved_id);
        }
        true
    }

    /// Rebuild the table's owned snapshot from config + status files + probes.
    fn build_rows(&self) -> Vec<ServiceRow> {
        self.config
            .profiles
            .iter()
            .map(|profile| ServiceRow {
                id: profile.id.clone(),
                name: profile.display_name().to_owned(),
                url: profile.url.clone(),
                drive: profile.drive.clone(),
                auto_mount: profile.auto_mount,
                mount: match self.mount_states.get(&profile.id) {
                    Some(status) => ServiceStatus::from_mount(Some(status)),
                    None => self
                        .failures
                        .get(&profile.id)
                        .cloned()
                        .map(ServiceStatus::Failed)
                        .unwrap_or(ServiceStatus::Unmounted),
                },
                probe: self.reachability.get(&profile.id).cloned(),
            })
            .collect()
    }

    /// Scan status files once. Stale files are deleted here (GUI is the only
    /// reader that performs cleanup), and the live records are cached for the
    /// next frame's badges.
    fn poll_mounts(&mut self) {
        let known: HashSet<String> = self
            .config
            .profiles
            .iter()
            .map(|profile| profile.id.clone())
            .collect();
        let (live, stale) = mount_status::collect_at(
            &mount_status::mounts_dir(),
            &known,
            mount_status::now_secs(),
            mount_status::process_alive,
        );
        for path in stale {
            let _ = fs::remove_file(path);
        }
        self.mount_states = live
            .into_iter()
            .map(|status| (status.profile_id.clone(), status))
            .collect();
        for (id, status) in &self.mount_states {
            if status.state == MountState::Failed {
                self.failures.insert(
                    id.clone(),
                    status
                        .error
                        .clone()
                        .unwrap_or_else(|| t!("badge-unknown-error").to_string()),
                );
            } else {
                self.failures.remove(id);
            }
        }
        self.last_scan = Some(Instant::now());
    }

    fn poll_mounts_if_due(&mut self) {
        // While a mount/unmount settles, scan faster so the badge reflects the
        // child's status file promptly instead of waiting a full second.
        let settling = is_settling(self.settle_until, Instant::now());
        let interval = scan_interval(settling);
        let due = self.last_scan.is_none_or(|at| at.elapsed() >= interval);
        if due {
            self.poll_mounts();
        }
        // Keep the supervisor alive while this GUI is open. Without this,
        // killing every RustWebDavClient.exe (supervisor included) leaves later
        // mounts unwatched until the next logon or GUI restart.
        let check_due = self
            .last_supervisor_check
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(5));
        if check_due {
            self.last_supervisor_check = Some(Instant::now());
            self.ensure_supervisor();
        }
    }

    /// Submit one reachability probe per opted-in service. `probing` prevents
    /// duplicate requests while an earlier probe is still in flight.
    fn refresh_probes(&mut self) {
        if self.worker.is_none() {
            return;
        }
        let requests = probe_targets(&self.config, &self.probing);
        for (id, profile) in requests {
            self.probing.insert(id.clone());
            if let Some(worker) = &mut self.worker {
                worker.submit(Job::Probe { id, profile });
            }
        }
    }

    fn start_connect(&mut self) {
        if self.form.url.trim().is_empty() {
            self.status = t!("status-url-required").to_string();
            return;
        }
        // Persist first: a successfully entered server must survive a restart
        // even if the connection later fails or the app is closed immediately.
        self.persist_form();
        self.busy = Some(t!("status-connecting").to_string());
        self.status = t!("status-connecting").to_string();
        if let Some(worker) = &mut self.worker {
            worker.submit(Job::Connect(self.form.clone()));
        }
    }

    fn refresh(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.busy = Some(t!("status-loading").to_string());
        if let Some(worker) = &mut self.worker {
            worker.submit(Job::List {
                client,
                path: self.path.clone(),
            });
        }
    }

    fn navigate(&mut self, path: String) {
        if path == self.path {
            return;
        }
        self.history.push(self.path.clone());
        self.path = path;
        self.selected = None;
        self.multi_selected.clear();
        self.filter.clear();
        self.refresh();
    }

    fn go_up(&mut self) {
        if let Some(parent) = parent(&self.path) {
            self.navigate(parent);
        }
    }

    fn go_back(&mut self) {
        if let Some(path) = self.history.pop() {
            self.path = path;
            self.selected = None;
            self.multi_selected.clear();
            self.refresh();
        }
    }

    fn activate(&mut self, index: usize) {
        let Some(item) = self.items.get(index) else {
            return;
        };
        if item.is_dir {
            self.navigate(item.path.clone());
        } else {
            self.download_target = Some(index);
        }
    }

    fn selected_index(&self) -> Option<usize> {
        self.selected
            .or_else(|| self.multi_selected.iter().copied().next())
    }

    fn selected_item(&self) -> Option<&DavItem> {
        self.selected_index().and_then(|i| self.items.get(i))
    }

    fn start_download(&mut self, index: usize, mut local: PathBuf) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(item) = self.items.get(index) else {
            return;
        };
        if local.is_dir() {
            local.push(&item.name);
        }
        let id = self.worker.as_mut().map(|w| w.next_id()).unwrap_or(0);
        self.busy = Some(t!("status-downloading", name = &item.name).to_string());
        self.progress = Some((0, 0));
        if let Some(worker) = &mut self.worker {
            worker.submit(Job::Download {
                id,
                client,
                remote: item.path.clone(),
                local,
            });
        }
    }

    fn start_upload(&mut self, paths: Vec<PathBuf>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        for path in paths {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let id = self.worker.as_mut().map(|w| w.next_id()).unwrap_or(0);
            self.upload_progress_id = id;
            self.busy = Some(t!("status-uploading", name = &name).to_string());
            self.progress = Some((0, 0));
            if let Some(worker) = &mut self.worker {
                worker.submit(Job::Upload {
                    id,
                    client: client.clone(),
                    remote: join(&self.path, &name),
                    local: path,
                });
            }
        }
    }

    fn create_folder(&mut self) {
        let name = self.new_folder_name.trim().trim_matches('/').to_owned();
        if name.is_empty() {
            self.status = t!("status-folder-name-empty").to_string();
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.busy = Some(t!("status-creating-folder").to_string());
        if let Some(worker) = &mut self.worker {
            worker.submit(Job::Mkdir {
                client,
                path: join(&self.path, &name),
            });
        }
        self.new_folder_name.clear();
        self.dialog = Dialog::None;
    }

    fn rename_selected(&mut self) {
        let Some(index) = self.selected_index() else {
            self.status = t!("status-select-item").to_string();
            return;
        };
        let Some(item) = self.items.get(index) else {
            return;
        };
        let name = self.rename_name.trim().trim_matches('/').to_owned();
        if name.is_empty() || name == item.name {
            self.dialog = Dialog::None;
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        let Some(to) = parent(&item.path).map(|p| join(&p, &name)) else {
            return;
        };
        self.busy = Some(t!("status-renaming").to_string());
        if let Some(worker) = &mut self.worker {
            worker.submit(Job::Rename {
                client,
                from: item.path.clone(),
                to,
            });
        }
        self.dialog = Dialog::None;
    }

    fn delete_selected(&mut self) {
        let Some(index) = self.pending_delete.take() else {
            return;
        };
        let Some(item) = self.items.get(index) else {
            return;
        };
        let Some(client) = self.client.clone() else {
            return;
        };
        self.busy = Some(t!("status-deleting").to_string());
        if let Some(worker) = &mut self.worker {
            worker.submit(Job::Delete {
                client,
                path: item.path.clone(),
            });
        }
    }

    fn sort_items(&mut self) {
        if let Some(sort) = self.sort {
            let descending = sort.direction == SortDirection::Descending;
            match sort.column {
                0 => self.items.sort_by(|a, b| {
                    let order = match (a.is_dir, b.is_dir) {
                        (true, false) => std::cmp::Ordering::Less,
                        (false, true) => std::cmp::Ordering::Greater,
                        _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    };
                    if descending { order.reverse() } else { order }
                }),
                2 => self.items.sort_by(|a, b| {
                    let order = a.size.unwrap_or(0).cmp(&b.size.unwrap_or(0));
                    if descending { order.reverse() } else { order }
                }),
                3 => self.items.sort_by(|a, b| {
                    let order = a.modified.cmp(&b.modified);
                    if descending { order.reverse() } else { order }
                }),
                _ => {}
            }
        }
    }

    fn handle_events(&mut self) {
        let Some(worker) = &self.worker else { return };
        for event in worker.drain() {
            match event {
                Event::Connected { result, listing } => match result {
                    Ok(client) => {
                        self.client = Some(client);
                        self.browser_profile_id = Some(self.form.id.clone());
                        self.view = View::Browser;
                        self.path = "/".into();
                        self.history.clear();
                        self.status = t!("status-connected", url = &self.form.url).to_string();
                        self.busy = None;
                        match listing {
                            Some(Ok(items)) => {
                                self.items = items;
                                self.sort_items();
                            }
                            Some(Err(error)) => self.status = error,
                            None => {}
                        }
                    }
                    Err(error) => {
                        self.busy = None;
                        self.status = error.clone();
                        self.view = View::Edit;
                        self.pending_error = Some((t!("dlg-connect-failed").to_string(), error));
                    }
                },
                Event::Probed { id, result } => {
                    self.probing.remove(&id);
                    // The switch may have been turned off while this request
                    // was in flight. Discard the late result so an opted-out
                    // service never shows a stale "wrong password" badge.
                    if self
                        .config
                        .find_by_id(&id)
                        .is_some_and(|profile| profile.auto_mount)
                    {
                        self.reachability
                            .insert(id, ProbeOutcome::from_result(&result));
                    } else {
                        self.reachability.remove(&id);
                    }
                }
                Event::WinFspInstalled { result } => {
                    self.winfsp_installing = false;
                    match result {
                        Ok(message) => {
                            self.winfsp_available = crate::mount::winfsp_install::is_installed();
                            self.status = message;
                            if self.winfsp_available {
                                self.config.winfsp_install_declined = false;
                                let _ = config::save(&self.config);
                                self.winfsp_prompt = false;
                                self.ensure_supervisor();
                                self.refresh_requested = true;
                            }
                        }
                        Err(error) => {
                            self.status =
                                t!("status-winfsp-install-failed", error = &error).to_string();
                            self.pending_error =
                                Some((t!("title-winfsp-install-failed").to_string(), error));
                        }
                    }
                }
                Event::Listed(result) => {
                    self.busy = None;
                    match result {
                        Ok(items) => {
                            self.items = items;
                            self.sort_items();
                            self.status =
                                t!("status-items-count", count = self.items.len()).to_string();
                        }
                        Err(error) => self.status = error,
                    }
                }
                Event::Downloaded { result, local } => {
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(_) => {
                            self.status = t!("status-saved-to", path = &local.display().to_string())
                                .to_string()
                        }
                        Err(error) => self.status = error,
                    }
                }
                Event::Uploaded { result, name } => {
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(()) => {
                            self.status = t!("status-uploaded", name = &name).to_string();
                            self.refresh();
                        }
                        Err(error) => self.status = error,
                    }
                }
                Event::Mutated { result, message } => {
                    self.busy = None;
                    match result {
                        Ok(()) => {
                            self.status = message;
                            self.refresh();
                        }
                        Err(error) => self.status = error,
                    }
                }
                Event::Progress { id, done, total } => {
                    if id == self.upload_progress_id || self.progress.is_some() {
                        self.progress = Some((done, total));
                    }
                }
            }
        }
    }

    // -- views -------------------------------------------------------------

    fn menu(&mut self, ui: &mut Ui<'_>) {
        ui.menu_bar().children(|ui| {
            ui.menu(t!("menu-services")).children(|ui| {
                if ui
                    .menu_item(t!("menu-add-service"))
                    .shortcut(Shortcut::command('n'))
                    .clicked()
                {
                    self.new_service();
                }
                if ui.menu_item(t!("menu-refresh-status")).clicked() {
                    self.refresh_requested = true;
                }
                ui.menu_separator();
                if ui
                    .menu_item(t!("menu-back-to-services"))
                    .disabled(self.view == View::Services)
                    .clicked()
                {
                    self.back_to_services();
                }
                if ui
                    .menu_item(t!("menu-disconnect"))
                    .disabled(self.client.is_none())
                    .clicked()
                {
                    self.disconnect();
                }
            });
            if self.client.is_some() && self.view == View::Browser {
                ui.menu(t!("menu-actions")).children(|ui| {
                    if ui
                        .menu_item(t!("menu-refresh"))
                        .icon(IconName::Refresh)
                        .shortcut(Shortcut::command('r'))
                        .clicked()
                    {
                        self.refresh();
                    }
                    if ui.menu_item(t!("menu-upload-file")).clicked() {
                        self.want_upload = true;
                    }
                    if ui
                        .menu_item(t!("menu-new-folder"))
                        .icon(IconName::Plus)
                        .clicked()
                    {
                        self.open_new_folder();
                    }
                    ui.menu_separator();
                    if ui
                        .menu_item(t!("menu-download"))
                        .icon(IconName::Download)
                        .disabled(self.selected_index().is_none())
                        .clicked()
                        && let Some(i) = self.selected_index()
                    {
                        self.download_target = Some(i);
                    }
                    if ui
                        .menu_item(t!("menu-rename"))
                        .icon(IconName::Edit)
                        .disabled(self.selected_index().is_none())
                        .clicked()
                    {
                        self.open_rename();
                    }
                    if ui
                        .menu_item(t!("menu-delete"))
                        .icon(IconName::Trash)
                        .danger()
                        .disabled(self.selected_index().is_none())
                        .clicked()
                    {
                        self.pending_delete = self.selected_index();
                    }
                });
            }
            ui.menu(t!("menu-language")).children(|ui| {
                let current = cpui::i18n::language().unwrap_or_default();
                for tag in cpui::i18n::languages() {
                    let label = crate::i18n::language_label(&tag);
                    // cpui treats `.checked()` as a switch: it deliberately keeps
                    // the menu open for repeated toggles. A language is a radio
                    // choice, so use a plain item (click closes the menu) and
                    // mark the current one with a check icon instead.
                    let item = ui.menu_item(label);
                    let item = if current == tag {
                        item.icon(IconName::Check)
                    } else {
                        item
                    };
                    if item.clicked() {
                        ui.set_language(&tag);
                        self.config.language = tag;
                        if let Err(error) = config::save(&self.config) {
                            self.status =
                                t!("status-preferences-save-failed", error = &error.to_string())
                                    .to_string();
                        } else {
                            // Cached strings were rendered in the old language;
                            // refresh them on the next frame.
                            self.status = t!("status-ready").to_string();
                            self.refresh_requested = true;
                        }
                    }
                }
            });
            ui.menu(t!("menu-help")).children(|ui| {
                if ui.menu_item(t!("menu-about")).clicked() {
                    ui.open_dialog("about");
                }
            });
        });
    }

    fn back_to_services(&mut self) {
        self.view = View::Services;
        self.busy = None;
        // Restore the row the user came from, so "back" also means "here".
        if let Some(id) = &self.browser_profile_id {
            self.service_selected = self.config.find_index_by_id(id);
        }
    }

    fn disconnect(&mut self) {
        self.client = None;
        self.view = View::Services;
        self.items.clear();
        self.path = "/".into();
        self.history.clear();
        self.selected = None;
        self.status = t!("status-disconnected").to_string();
    }

    fn open_new_folder(&mut self) {
        self.new_folder_name.clear();
        self.dialog = Dialog::NewFolder;
    }

    fn open_rename(&mut self) {
        if let Some(item) = self.selected_item() {
            self.rename_name = item.name.clone();
            self.dialog = Dialog::Rename;
        }
    }

    /// Main view: one row per saved WebDAV service.
    fn services_view(&mut self, ui: &mut Ui<'_>) {
        let rows = self.build_rows();
        let winfsp_available = self.winfsp_available;
        let mounted = rows
            .iter()
            .filter(|row| matches!(row.mount, ServiceStatus::Mounted))
            .count();
        let last_scan = match self.last_scan {
            Some(at) => t!("status-scan-seconds-ago", seconds = at.elapsed().as_secs()).to_string(),
            None => t!("status-never-scanned").to_string(),
        };

        // Persisted switch state: startup reads the config and never touches
        // the system. Only an explicit toggle registers or removes the task.
        let mut autostart_enabled = self.config.autostart_enabled;
        ui.column().fill().p(16).gap(12).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.title(t!("svc-title"));
                ui.spacer();
                ui.switch(&mut autostart_enabled, t!("svc-boot-mount"))
                    .disabled(!winfsp_available)
                    .tooltip(if winfsp_available {
                        t!("svc-boot-mount-tooltip")
                    } else {
                        t!("svc-winfsp-unavailable-tooltip")
                    });
                if ui
                    .button(t!("menu-refresh-status"))
                    .icon(IconName::Refresh)
                    .outline()
                    .small()
                    .tooltip(t!("svc-refresh-tooltip"))
                    .clicked()
                {
                    self.refresh_requested = true;
                }
                if ui
                    .button(t!("svc-add"))
                    .icon(IconName::Plus)
                    .primary()
                    .small()
                    .tooltip(t!("svc-add-tooltip"))
                    .clicked()
                {
                    self.new_service();
                }
                if !winfsp_available
                    && ui
                        .button(t!("svc-install-winfsp"))
                        .icon(IconName::Cloud)
                        .outline()
                        .small()
                        .tooltip(t!("svc-install-winfsp-tooltip"))
                        .clicked()
                {
                    self.winfsp_prompt = true;
                    self.winfsp_prompt_seen = false;
                }
            });

            if rows.is_empty() {
                ui.column().fill().center().gap(12).children(|ui| {
                    ui.icon(IconName::Cloud);
                    ui.title(t!("svc-empty-title"));
                    ui.text(t!("svc-empty-hint")).muted();
                    if ui
                        .button(t!("svc-add-first"))
                        .primary()
                        .tooltip(t!("svc-add-tooltip"))
                        .clicked()
                    {
                        self.new_service();
                    }
                });
            } else {
                // Card grid: every service gets one card. The closures borrow
                // only locals (never `self`), like the previous table did.
                let theme = ui.theme();
                let selected = self.service_selected;
                let mut toggles: Vec<bool> = rows.iter().map(|row| row.auto_mount).collect();
                let mut action: Option<(usize, RowAction)> = None;
                let mut card_clicked: Option<usize> = None;

                ui.scroll().w_fill().h_fill().gap(12).children(|ui| {
                    ui.grid(260).w_fill().gap(12).children(|ui| {
                        for (i, service) in rows.iter().enumerate() {
                            // Accent is reserved for pointer hover. Selection
                            // keeps a neutral, slightly stronger outline so
                            // the source service stays identifiable without
                            // competing with the hover feedback.
                            let border = if selected == Some(i) {
                                theme.border_strong
                            } else {
                                theme.border
                            };
                            let ((), card) = ui
                                .card()
                                .rounded(12)
                                .shadow(12, 4, theme.shadow)
                                .border(1, border)
                                .hover(move |style| {
                                    style
                                        .border(1, theme.accent)
                                        .shadow(20, 8, theme.shadow)
                                        .bg(theme.surface.mix(theme.muted, 0.25))
                                })
                                .active(move |style| style.shadow(6, 2, theme.shadow))
                                .children_with_response(|ui| {
                                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                                        ui.icon(IconName::Cloud).size(20).text_color(theme.accent);
                                        ui.heading(&service.name).truncate();
                                        ui.spacer();
                                        ui.badge(service.label()).tone(service.tone());
                                        ui.text(&service.drive).mono().text_sm();
                                    });
                                    // Wrap the address over two lines and keep
                                    // the full text available on hover.
                                    ui.scroll().w_fill().h(34).children(|ui| {
                                        ui.text(&service.url)
                                            .muted()
                                            .text_sm()
                                            .w_fill()
                                            .tooltip(&service.url);
                                    });
                                    ui.separator();
                                    ui.row().w_fill().items_center().gap(6).children(|ui| {
                                        ui.switch(&mut toggles[i], t!("svc-auto-mount"))
                                            .disabled(!winfsp_available)
                                            .tooltip(if winfsp_available {
                                                t!("svc-auto-mount-tooltip")
                                            } else {
                                                t!("svc-winfsp-unavailable-tooltip")
                                            });
                                        ui.spacer();
                                        if ui
                                            .button(t!("svc-configure"))
                                            .small()
                                            .outline()
                                            .icon(IconName::Gear)
                                            .tooltip(t!("svc-configure-tooltip"))
                                            .clicked()
                                        {
                                            action = Some((i, RowAction::Edit));
                                        }
                                    });
                                    ui.flow().w_fill().gap(4).children(|ui| {
                                        if ui
                                            .button(t!("svc-browse"))
                                            .small()
                                            .outline()
                                            .icon(IconName::Folder)
                                            .tooltip(t!("svc-browse-tooltip"))
                                            .clicked()
                                        {
                                            action = Some((i, RowAction::Browse));
                                        }
                                        if matches!(
                                            service.mount,
                                            ServiceStatus::Mounted | ServiceStatus::Starting
                                        ) {
                                            if ui
                                                .button(t!("svc-unmount"))
                                                .small()
                                                .outline()
                                                .icon(IconName::Unlink)
                                                .tooltip(t!("svc-unmount-tooltip"))
                                                .clicked()
                                            {
                                                action = Some((i, RowAction::Unmount));
                                            }
                                        } else if ui
                                            .button(t!("svc-mount"))
                                            .small()
                                            .outline()
                                            .icon(IconName::Link)
                                            .disabled(!winfsp_available)
                                            .tooltip(if winfsp_available {
                                                t!("svc-mount-tooltip")
                                            } else {
                                                t!("svc-mount-no-winfsp-tooltip")
                                            })
                                            .clicked()
                                        {
                                            action = Some((i, RowAction::Mount));
                                        }
                                        if ui
                                            .button(t!("svc-delete"))
                                            .small()
                                            .ghost()
                                            .danger()
                                            .icon(IconName::Trash)
                                            .tooltip(t!("svc-delete-tooltip"))
                                            .clicked()
                                        {
                                            action = Some((i, RowAction::Delete));
                                        }
                                    });
                                });
                            // A click on an inner button belongs to that button;
                            // only a click on the card itself opens the browser.
                            if card.clicked() && action.is_none() {
                                card_clicked = Some(i);
                            }
                        }
                    });
                });
                if let Some(index) = card_clicked {
                    action = Some((index, RowAction::Browse));
                }

                let mut any_toggle_changed = false;
                let mut any_toggle_enabled = false;
                for (i, service) in rows.iter().enumerate() {
                    if toggles[i] == service.auto_mount {
                        continue;
                    }
                    if toggles[i] && !winfsp_available {
                        continue;
                    }
                    let was_auto = self
                        .config
                        .find_by_id(&service.id)
                        .is_some_and(|profile| profile.auto_mount);
                    if self.config.set_auto_mount(&service.id, toggles[i]) {
                        match config::save(&self.config) {
                            Ok(()) => {
                                self.status = t!("status-auto-mount-updated", name = &service.name)
                                    .to_string();
                                any_toggle_changed = true;
                                any_toggle_enabled |= toggles[i];
                                if !toggles[i] {
                                    self.reachability.remove(&service.id);
                                    self.probing.remove(&service.id);
                                }
                            }
                            Err(error) => {
                                let _ = self.config.set_auto_mount(&service.id, was_auto);
                                self.status =
                                    t!("status-auto-mount-save-failed", error = &error.to_string())
                                        .to_string();
                            }
                        }
                    }
                }
                if any_toggle_changed {
                    // Wake the supervisor immediately instead of waiting for
                    // the 5-second config poll. Re-enabling is also a fresh
                    // mount intent: undo a prior idle retirement.
                    mount::signal::notify();
                    if any_toggle_enabled {
                        mount::status::clear_idle();
                        self.ensure_supervisor();
                    }
                }

                if let Some((index, action)) = action
                    && let Some(service) = rows.get(index)
                {
                    let id = service.id.clone();
                    match action {
                        RowAction::Browse => self.browse_service(&id),
                        RowAction::Edit => self.edit_service(&id),
                        RowAction::Mount => self.mount_service(&id),
                        RowAction::Unmount => {
                            if let Err(error) = self.unmount_service(&id) {
                                self.status =
                                    t!("status-unmount-failed", error = &error).to_string();
                            }
                        }
                        RowAction::Delete => self.pending_delete_profile = Some(id),
                    }
                }
            }

            ui.card().gap(8).children(|ui| {
                ui.text(t!(
                    "status-footer",
                    count = rows.len(),
                    mounted = mounted,
                    scan = &last_scan
                ))
                .muted()
                .text_sm();
                // A single-line row clips long messages (e.g. mount errors).
                // Keep the status in a scroll area that grows up to four lines.
                let status_lines = (self.status.chars().count() / 64 + 1).clamp(1, 4);
                ui.scroll()
                    .w_fill()
                    .h((status_lines * 18) as f32)
                    .children(|ui| {
                        ui.text(&self.status).muted().text_sm().w_fill();
                    });
            });
        });

        // The switch is applied only after the user changes it. On failure
        // the config is left untouched, so the next frame restores the old
        // position — the UI always reflects what is actually registered.
        if autostart_enabled != self.config.autostart_enabled {
            let enabled = autostart_enabled;
            let result = if enabled {
                task::install()
            } else {
                task::uninstall()
            };
            match result {
                Ok(_) => {
                    self.config.autostart_enabled = enabled;
                    if enabled {
                        // Re-enabling is a fresh mount intent: undo a prior
                        // idle retirement so the supervisor can come back.
                        mount::status::clear_idle();
                        mount::signal::notify();
                    }
                    match config::save(&self.config) {
                        // Keep the banner short; the detailed backend message
                        // stays in the log / dialog, not in the status line.
                        Ok(()) => {
                            self.status = if enabled {
                                t!("status-autostart-enabled").to_string()
                            } else {
                                t!("status-autostart-disabled").to_string()
                            }
                        }
                        Err(error) => {
                            self.status =
                                t!("status-autostart-save-failed", error = &error.to_string())
                                    .to_string();
                        }
                    }
                }
                Err(error) => {
                    self.status = t!("status-autostart-failed", error = &error).to_string()
                }
            }
        }
    }

    fn edit_view(&mut self, ui: &mut Ui<'_>) {
        ui.column().fill().center().p(32).gap(16).children(|ui| {
            ui.card().w(480).p(28).children(|ui| {
                ui.title(if self.profile_index == usize::MAX {
                    t!("form-title-add")
                } else {
                    t!("form-title-edit")
                });
                ui.text(t!("form-hint")).muted();
                ui.separator();

                ui.form().children(|ui| {
                    ui.field(t!("form-field-url")).children(|ui| {
                        let submitted = ui
                            .text_input(&mut self.form.url)
                            .placeholder("https://dav.example.com/")
                            .w_fill()
                            .submitted();
                        if submitted && self.save_service() {
                            self.back_to_services();
                        }
                    });

                    ui.field(t!("form-field-auth")).children(|ui| {
                        ui.select(&mut self.form.auth, &AuthKind::all()).w_fill();
                    });

                    if self.form.auth == AuthKind::Basic {
                        ui.field(t!("form-field-username")).children(|ui| {
                            ui.text_input(&mut self.form.username).w_fill();
                        });
                        ui.field(t!("form-field-password")).children(|ui| {
                            ui.text_input(&mut self.form.password).password().w_fill();
                        });
                    } else if self.form.auth == AuthKind::Bearer {
                        ui.field("Token").children(|ui| {
                            ui.text_input(&mut self.form.token).password().w_fill();
                        });
                    }

                    ui.field(t!("form-field-name")).children(|ui| {
                        ui.text_input(&mut self.form.name)
                            .placeholder(t!("form-placeholder-name"))
                            .w_fill();
                    });

                    ui.field(t!("form-field-drive")).children(|ui| {
                        let choices: Vec<(usize, String)> =
                            self.drive_choices.iter().cloned().enumerate().collect();
                        if choices.is_empty() {
                            ui.text(t!("form-no-drive")).muted();
                        } else {
                            ui.select(&mut self.drive_choice_index, &choices).w_fill();
                        }
                    });
                });

                ui.switch(&mut self.form.auto_mount, t!("form-switch-auto-mount"))
                    .tooltip(t!("form-switch-auto-mount-tooltip"));
                ui.text(t!("form-hint-auto-mount")).muted().text_sm();
                ui.checkbox(
                    &mut self.form.accept_invalid_certs,
                    t!("form-checkbox-invalid-certs"),
                );

                ui.separator();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui
                        .button(t!("common-cancel"))
                        .outline()
                        .tooltip(t!("dlg-cancel-edit-tooltip"))
                        .clicked()
                    {
                        self.back_to_services();
                    }
                    if ui
                        .button(t!("common-save"))
                        .outline()
                        .tooltip(t!("dlg-save-tooltip"))
                        .clicked()
                        && self.save_service()
                    {
                        self.back_to_services();
                    }
                    if ui
                        .button(t!("dlg-save-browse"))
                        .primary()
                        .tooltip(t!("dlg-save-browse-tooltip"))
                        .clicked()
                    {
                        self.start_connect();
                    }
                });

                if self.status != t!("status-ready").to_string()
                    && self.status != t!("status-disconnected").to_string()
                {
                    ui.text(&self.status).muted().text_sm();
                }
            });
            ui.text(t!("form-url-hint")).muted().text_sm();
        });
    }

    fn browser_view(&mut self, ui: &mut Ui<'_>) {
        let browser_title = self
            .browser_profile_id
            .as_deref()
            .and_then(|id| self.config.find_by_id(id))
            .map(|profile| profile.display_name().to_owned())
            .unwrap_or_else(|| t!("browse-title-fallback").to_string());
        ui.column().fill().p(16).gap(12).children(|ui| {
            // Toolbar
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui
                    .button(t!("browse-services"))
                    .outline()
                    .small()
                    .tooltip(t!("browse-services-tooltip"))
                    .clicked()
                {
                    self.back_to_services();
                }
                ui.text(&browser_title).truncate();
                if ui
                    .button(t!("browse-back"))
                    .outline()
                    .small()
                    .disabled(self.history.is_empty())
                    .tooltip(t!("browse-back-tooltip"))
                    .clicked()
                {
                    self.go_back();
                }
                if ui
                    .button(t!("browse-up"))
                    .outline()
                    .small()
                    .disabled(self.path == "/")
                    .tooltip(t!("browse-up-tooltip"))
                    .clicked()
                {
                    self.go_up();
                }
                if ui
                    .button(t!("menu-refresh"))
                    .icon(IconName::Refresh)
                    .outline()
                    .small()
                    .tooltip(t!("browse-refresh-tooltip"))
                    .clicked()
                {
                    self.refresh();
                }
                ui.text(&self.path).mono().truncate();
                ui.spacer();
                if ui
                    .button(t!("browse-upload"))
                    .icon(IconName::File)
                    .outline()
                    .small()
                    .tooltip(t!("browse-upload-tooltip"))
                    .clicked()
                {
                    self.want_upload = true;
                }
                if ui
                    .button(t!("browse-new-folder"))
                    .icon(IconName::Plus)
                    .primary()
                    .small()
                    .tooltip(t!("browse-new-folder-tooltip"))
                    .clicked()
                {
                    self.open_new_folder();
                }
            });

            // Filter row
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text_input(&mut self.filter)
                    .icon(IconName::Search)
                    .placeholder(t!("browse-filter-placeholder"))
                    .w(240);
                ui.spacer();
                let count = self.items.len();
                ui.text(t!("status-items-count", count = count))
                    .muted()
                    .text_sm();
            });

            // File table. `TableColumn` borrows its title, so keep the
            // rendered strings alive for the lifetime of `columns`.
            let col_name = t!("browse-col-name").to_string();
            let col_type = t!("browse-col-type").to_string();
            let col_size = t!("browse-col-size").to_string();
            let col_modified = t!("browse-col-modified").to_string();
            let columns = [
                TableColumn::new(&col_name).sortable(),
                TableColumn::new(&col_type).w(96),
                TableColumn::new(&col_size).w(100).align(Align::End),
                TableColumn::new(&col_modified).w(180),
            ];
            let visible: Vec<usize> = (0..self.items.len())
                .filter(|&i| {
                    self.filter.is_empty()
                        || self.items[i]
                            .name
                            .to_lowercase()
                            .contains(&self.filter.to_lowercase())
                })
                .collect();

            let table = ui
                .table(&columns, visible.len())
                .h_fill()
                .selected(&mut self.selected)
                .sort(&mut self.sort)
                .show(|row, i| {
                    let item = &self.items[visible[i]];
                    row.cell(|ui| {
                        ui.row().gap(8).children(|ui| {
                            ui.icon(if item.is_dir {
                                IconName::Folder
                            } else {
                                IconName::File
                            });
                            ui.text(&item.name).truncate();
                        });
                    });
                    row.text(if item.is_dir {
                        t!("browse-folder")
                    } else {
                        t!("browse-file")
                    })
                    .muted();
                    row.text(format_size(item.size))
                        .mono()
                        .text_align(Align::End);
                    row.text(item.modified.as_deref().unwrap_or("—"))
                        .muted()
                        .truncate();
                });

            if let Some(row) = table.activated()
                && let Some(&index) = visible.get(row)
            {
                self.activate(index);
            }
            if table.sort_changed() {
                self.sort_items();
            }
            let table_response = table.response();
            ui.context_menu(&table_response).children(|ui| {
                if ui
                    .menu_item(t!("menu-open"))
                    .icon(IconName::Folder)
                    .disabled(self.selected_index().is_none())
                    .clicked()
                    && let Some(i) = self.selected_index()
                {
                    self.activate(i);
                }
                if ui
                    .menu_item(t!("menu-download"))
                    .icon(IconName::Download)
                    .disabled(self.selected_index().is_none())
                    .clicked()
                    && let Some(i) = self.selected_index()
                {
                    self.download_target = Some(i);
                }
                ui.menu_separator();
                if ui
                    .menu_item(t!("menu-rename"))
                    .icon(IconName::Edit)
                    .disabled(self.selected_index().is_none())
                    .clicked()
                {
                    self.open_rename();
                }
                if ui
                    .menu_item(t!("menu-delete"))
                    .icon(IconName::Trash)
                    .danger()
                    .disabled(self.selected_index().is_none())
                    .clicked()
                {
                    self.pending_delete = self.selected_index();
                }
            });

            // Status bar
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                match &self.busy {
                    Some(busy) => ui.text(busy).text_sm(),
                    None => ui.text(&self.status).muted().text_sm(),
                };
                if let Some((done, total)) = self.progress {
                    let fraction = if total == 0 {
                        0.0
                    } else {
                        done as f64 / total as f64
                    };
                    ui.progress(fraction.clamp(0.0, 1.0)).w(160);
                    ui.text(format_args!("{done} / {total}")).muted().text_sm();
                }
                ui.spacer();
                if let Some(item) = self.selected_item() {
                    let fallback = if item.is_dir {
                        t!("browse-folder").to_string()
                    } else {
                        t!("browse-file").to_string()
                    };
                    let kind = item.content_type.as_deref().unwrap_or(&fallback);
                    ui.text(t!("browse-selected", name = &item.name, kind = kind))
                        .muted()
                        .text_sm();
                }
            });
        });
    }

    fn dialogs(&mut self, ui: &mut Ui<'_>) {
        if self.winfsp_prompt {
            ui.open_dialog("winfsp_setup");
            let installing = self.winfsp_installing;
            let shown = ui
                .dialog("winfsp_setup")
                .title(t!("dlg-winfsp-title"))
                .children(|ui| {
                    ui.text(t!("dlg-winfsp-body"));
                    ui.text(t!("dlg-winfsp-body2")).muted();
                    if installing {
                        ui.text(t!("dlg-winfsp-installing")).muted();
                    }
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button(t!("dlg-winfsp-later")).outline().clicked() {
                            self.decline_winfsp();
                            ui.close_dialog("winfsp_setup");
                        }
                        if ui
                            .button(t!("dlg-winfsp-install"))
                            .primary()
                            .disabled(installing)
                            .clicked()
                        {
                            self.start_winfsp_install();
                            ui.close_dialog("winfsp_setup");
                        }
                    });
                })
                .is_some();
            // A dismissal via Esc/scrim is also a choice: otherwise the dialog
            // would reopen on every frame and trap the user.
            if shown {
                self.winfsp_prompt_seen = true;
            } else if self.winfsp_prompt_seen {
                self.decline_winfsp();
            }
        }

        if let Some((title, message)) = self.pending_error.clone() {
            ui.open_dialog("error");
            if ui
                .alert_dialog("error", title)
                .description(message)
                .confirm(t!("common-got-it"))
                .danger()
                .confirmed()
            {
                self.pending_error = None;
            }
        }

        ui.dialog("about").title("RustWebDavClient").children(|ui| {
            if ui
                .rich_text::<bool>(|t| {
                    t.text(t!("dlg-about-description"));
                    t.text("\n");
                    t.text(t!("dlg-about-version", version = env!("CARGO_PKG_VERSION")));
                    t.text("\n");
                    t.link(t!("dlg-about-release-link"), true);
                })
                .clicked_key()
                .is_some()
            {
                open_releases_page();
            }

            ui.row().w_fill().justify_end().children(|ui| {
                if ui.button(t!("common-got-it")).primary().clicked() {
                    ui.close_dialog("about");
                }
            });
        });

        if let Some(id) = self.pending_delete_profile.clone() {
            let name = self
                .config
                .find_by_id(&id)
                .map(|profile| profile.display_name().to_owned())
                .unwrap_or_default();
            ui.open_dialog("delete_service");
            ui.dialog("delete_service")
                .title(t!("dlg-delete-service-title"))
                .children(|ui| {
                    ui.text(t!("dlg-delete-service-body", name = &name));
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui
                            .button(t!("common-cancel"))
                            .outline()
                            .tooltip(t!("dlg-cancel-delete-tooltip"))
                            .clicked()
                        {
                            ui.close_dialog("delete_service");
                            self.pending_delete_profile = None;
                        }
                        if ui
                            .button(t!("common-delete"))
                            .danger()
                            .tooltip(t!("dlg-confirm-delete-service-tooltip"))
                            .clicked()
                        {
                            self.remove_service(&id);
                            ui.close_dialog("delete_service");
                            self.pending_delete_profile = None;
                        }
                    });
                });
        }

        if let Some(index) = self.pending_delete {
            let name = self
                .items
                .get(index)
                .map(|item| item.name.clone())
                .unwrap_or_default();
            if ui
                .alert_dialog("delete", t!("dlg-delete-file-title"))
                .description(t!("dlg-delete-file-body", name = &name))
                .cancel(t!("common-cancel"))
                .confirm(t!("common-delete"))
                .danger()
                .confirmed()
            {
                self.delete_selected();
            }
        }

        if self.dialog == Dialog::NewFolder {
            ui.open_dialog("new_folder");
            ui.dialog("new_folder")
                .title(t!("dlg-new-folder-title"))
                .children(|ui| {
                    ui.text_input(&mut self.new_folder_name)
                        .placeholder(t!("dlg-folder-name-placeholder"))
                        .autofocus();
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        let cancel = ui
                            .button(t!("common-cancel"))
                            .outline()
                            .tooltip(t!("dlg-cancel-create-tooltip"))
                            .clicked();
                        let create = ui
                            .button(t!("common-create"))
                            .primary()
                            .tooltip(t!("dlg-create-tooltip"))
                            .clicked();
                        if cancel {
                            ui.close_dialog("new_folder");
                            self.dialog = Dialog::None;
                        }
                        if create {
                            self.create_folder();
                            ui.close_dialog("new_folder");
                        }
                    });
                });
        }

        if self.dialog == Dialog::Rename {
            ui.open_dialog("rename");
            ui.dialog("rename")
                .title(t!("dlg-rename-title"))
                .children(|ui| {
                    ui.text_input(&mut self.rename_name).autofocus();
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        let cancel = ui
                            .button(t!("common-cancel"))
                            .outline()
                            .tooltip(t!("dlg-cancel-rename-tooltip"))
                            .clicked();
                        let save = ui
                            .button(t!("common-save"))
                            .primary()
                            .tooltip(t!("dlg-confirm-rename-tooltip"))
                            .clicked();
                        if cancel {
                            ui.close_dialog("rename");
                            self.dialog = Dialog::None;
                        }
                        if save {
                            self.rename_selected();
                            ui.close_dialog("rename");
                        }
                    });
                });
        }

        // Asynchronous system file dialogs.
        if self.want_upload {
            ui.show_file_dialog("upload", FileDialog::open_files());
            self.want_upload = false;
        }
        if let Some(paths) = ui.file_dialog_result("upload") {
            let paths = paths.to_vec();
            if !paths.is_empty() {
                self.start_upload(paths);
            }
        }

        if let Some(index) = self.download_target {
            let name = self
                .items
                .get(index)
                .map(|item| item.name.clone())
                .unwrap_or_else(|| "download.bin".into());
            ui.show_file_dialog("download", FileDialog::save_file().file_name(name));
            self.download_target = None;
        }
        if let Some([path]) = ui.file_dialog_result("download") {
            let path = path.clone();
            let index = self.selected_index().or(self.download_target);
            if let Some(index) = index {
                self.start_download(index, path);
            }
        }

        // Drag and drop uploads.
        let dropped = ui.dropped_files().to_vec();
        if !dropped.is_empty() {
            self.start_upload(dropped);
        }
    }
}

/// Services eligible for a reachability probe.
///
/// Only `auto_mount=true` services are probed: the supervisor will contact
/// them without the user present, so a bad password must be surfaced before
/// it causes repeated failed logins. A service whose switch is off is only
/// contacted when the user explicitly opens or mounts it; probing it at
/// startup would send its stored credentials for no reason.
fn probe_targets(config: &Config, probing: &HashSet<String>) -> Vec<(String, ConnectionProfile)> {
    config
        .profiles
        .iter()
        .filter(|profile| profile.auto_mount && !probing.contains(&profile.id))
        .map(|profile| (profile.id.clone(), profile.clone()))
        .collect()
}

impl App for ClientApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // cpui 0.1.3 has no App::update hook: start the worker on the first
        // frame with the event-loop waker, then drain completed jobs here.
        let first_frame = self.worker.is_none();
        if first_frame {
            // cpui draws buttons with Theme::radius (no per-button override):
            // 4px keeps their corners small while leaving light/dark intact.
            ui.set_themes(
                cpui::Theme::light().with_radius(4.0),
                cpui::Theme::dark().with_radius(4.0),
            );
            self.worker = Some(Worker::new(ui.waker()));
            self.poll_mounts();
            self.ensure_supervisor();
            self.refresh_probes();
        } else {
            self.poll_mounts_if_due();
        }
        if self.refresh_requested {
            self.refresh_requested = false;
            // A manual refresh dismisses errors whose status file has gone;
            // still-live failures are reloaded from disk by poll_mounts().
            self.failures.clear();
            self.poll_mounts();
            self.refresh_probes();
        }
        self.handle_events();

        self.menu(ui);
        match self.view {
            View::Services => self.services_view(ui),
            View::Edit => self.edit_view(ui),
            View::Browser => self.browser_view(ui),
        }
        self.dialogs(ui);

        // A mount/unmount runs in a child process that writes its status file
        // asynchronously, and cpui only redraws on an event. Keep requesting
        // repaints for a short window so the badge updates on its own instead
        // of staying stale until the next mouse click.
        if is_settling(self.settle_until, Instant::now()) {
            ui.request_repaint();
        }
    }
}

fn suggest_name(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| t!("common-unnamed-connection").to_string())
}

/// Open the releases page in the default browser. A failure here is cosmetic
/// (the About dialog still shows the URL as text), so it is deliberately
/// ignored.
fn open_releases_page() {
    let operation: Vec<u16> = "open\0".encode_utf16().collect();
    let url: Vec<u16> = RELEASES_URL.encode_utf16().collect();
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(url.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn format_size(size: Option<u64>) -> String {
    match size {
        None => "—".into(),
        Some(0) => "0 B".into(),
        Some(bytes) => {
            const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
            let mut value = bytes as f64;
            let mut unit = 0;
            while value >= 1024.0 && unit < UNITS.len() - 1 {
                value /= 1024.0;
                unit += 1;
            }
            if unit == 0 {
                format!("{bytes} B")
            } else {
                format!("{value:.1} {}", UNITS[unit])
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    use cpui::t;

    use super::{
        ClientApp, ProbeOutcome, SETTLE_REPAINT, ServiceRow, ServiceStatus, View, is_settling,
        probe_targets, scan_interval,
    };
    use crate::config::Config;
    use crate::mount::status::{MountState, MountStatus};
    use crate::webdav::{ConnectionProfile, ErrorCategory};

    #[test]
    fn settle_window_is_active_only_before_deadline() {
        let now = Instant::now();
        assert!(!is_settling(None, now));
        assert!(is_settling(Some(now + SETTLE_REPAINT), now));
        assert!(is_settling(
            Some(now + SETTLE_REPAINT),
            now + SETTLE_REPAINT / 2
        ));
        assert!(!is_settling(Some(now), now));
        assert!(!is_settling(Some(now - Duration::from_secs(1)), now));
    }

    #[test]
    fn settling_scans_faster_than_idle() {
        assert!(scan_interval(true) < scan_interval(false));
        assert_eq!(scan_interval(true), Duration::from_millis(200));
        assert_eq!(scan_interval(false), Duration::from_secs(1));
    }

    fn mount(status: MountState) -> MountStatus {
        MountStatus {
            profile_id: "svc_a".into(),
            drive: "X:".into(),
            pid: 42,
            state: status,
            error: if status == MountState::Failed {
                Some("服务器返回 403".into())
            } else {
                None
            },
            category: None,
            heartbeat: 1_000,
            started_at: 999,
        }
    }

    #[test]
    fn probe_targets_only_opted_in_services() {
        let opted_in = ConnectionProfile {
            id: "svc_a".into(),
            auto_mount: true,
            ..Default::default()
        };
        let opted_out = ConnectionProfile {
            id: "svc_b".into(),
            auto_mount: false,
            ..Default::default()
        };
        let config = Config {
            profiles: vec![opted_in, opted_out],
            ..Default::default()
        };
        let idle: HashSet<String> = HashSet::new();
        let targets = probe_targets(&config, &idle);
        assert_eq!(
            targets
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            vec!["svc_a"]
        );

        let in_flight: HashSet<String> = ["svc_a".to_string()].into_iter().collect();
        assert!(probe_targets(&config, &in_flight).is_empty());
    }

    #[test]
    fn opted_out_service_without_probe_shows_unmounted() {
        crate::i18n::install();
        let row = ServiceRow {
            id: "svc_b".into(),
            name: "B".into(),
            url: String::new(),
            drive: "X:".into(),
            auto_mount: false,
            mount: ServiceStatus::Unmounted,
            probe: None,
        };
        assert_eq!(row.label(), t!("badge-unmounted").to_string());

        let mut opted_in = row;
        opted_in.auto_mount = true;
        assert_eq!(opted_in.label(), t!("badge-detecting").to_string());
    }

    #[test]
    fn status_badge_follows_mount_state() {
        crate::i18n::install();
        let reachable = Some(ProbeOutcome::Reachable);
        assert_eq!(
            ServiceStatus::from_mount(None).label(reachable.as_ref()),
            t!("badge-unmounted").to_string()
        );
        assert_eq!(
            ServiceStatus::from_mount(Some(&mount(MountState::Starting))).label(None),
            t!("badge-starting").to_string()
        );
        let unreachable = Some(ProbeOutcome::Failed {
            category: ErrorCategory::Network,
            error: "connection refused".into(),
        });
        assert_eq!(
            ServiceStatus::from_mount(Some(&mount(MountState::Mounted)))
                .label(unreachable.as_ref()),
            t!("badge-mounted").to_string()
        );
        let failed = ServiceStatus::from_mount(Some(&mount(MountState::Failed)));
        assert_eq!(
            failed.label(None),
            t!("badge-mount-failed", error = "服务器返回 403").to_string()
        );
    }

    #[test]
    fn probe_badge_distinguishes_auth_from_network_failure() {
        crate::i18n::install();
        let status = ServiceStatus::from_mount(None);
        let auth = Some(ProbeOutcome::Failed {
            category: ErrorCategory::Authentication,
            error: "PROPFIND 失败：HTTP 401 Unauthorized".into(),
        });
        assert_eq!(
            status.label(auth.as_ref()),
            t!("badge-auth-failed").to_string()
        );
        let network = Some(ProbeOutcome::Failed {
            category: ErrorCategory::Network,
            error: "connection refused".into(),
        });
        assert_eq!(
            status.label(network.as_ref()),
            t!("badge-network-failed").to_string()
        );
        assert_eq!(status.label(None), t!("badge-detecting").to_string());
    }

    #[test]
    fn app_starts_on_empty_service_list() {
        let app = ClientApp::new(Config::default());
        assert_eq!(app.view, View::Services);
        assert!(app.build_rows().is_empty());
    }

    /// Render a real frame into memory: this exercises the cards, switch,
    /// badges and row buttons without a visible window.
    fn render_frame(app: &mut ClientApp) {
        // UI tests render the enabled state regardless of whether the test
        // machine happens to have the WinFsp driver installed.
        app.winfsp_available = true;
        app.winfsp_prompt = false;
        let mut target = cpui::Offscreen::new(900.0, 600.0, 1.0).expect("offscreen target");
        let mut ctx = cpui::Context::new(cpui::Theme::light());
        ctx.frame(&mut target, app);
    }

    #[test]
    fn empty_list_renders() {
        let mut app = ClientApp::new(Config::default());
        render_frame(&mut app);
        assert_eq!(app.view, View::Services);
    }

    fn app_with_drives(drives: &[&str]) -> ClientApp {
        let mut config = Config::default();
        for (index, drive) in drives.iter().enumerate() {
            config.profiles.push(crate::webdav::ConnectionProfile {
                id: format!("svc_{index}"),
                drive: (*drive).into(),
                ..Default::default()
            });
        }
        ClientApp::new(config)
    }

    #[test]
    fn drive_conflict_checks_config_status_and_system() {
        let mut app = app_with_drives(&["X:", "Y:"]);
        let empty_system: HashSet<char> = HashSet::new();
        assert_eq!(
            app.drive_conflict_with_system("X:", Some("svc_1"), &empty_system),
            Some(t!("drive-config-conflict").to_string())
        );
        assert_eq!(
            app.drive_conflict_with_system("Y:", Some("svc_1"), &empty_system),
            None
        );

        let mut other = mount(MountState::Mounted);
        other.profile_id = "svc_other".into();
        other.drive = "Q:".into();
        app.mount_states.insert("svc_other".into(), other);
        assert_eq!(
            app.drive_conflict_with_system("Q:", Some("svc_1"), &empty_system),
            Some(t!("drive-mount-conflict").to_string())
        );

        // A service's currently mapped drive is not a conflict for itself,
        // even when the system set contains that letter.
        let mut own = mount(MountState::Mounted);
        own.profile_id = "svc_1".into();
        own.drive = "Y:".into();
        app.mount_states.insert("svc_1".into(), own);
        let system_with_y: HashSet<char> = ['Y'].into_iter().collect();
        assert_eq!(
            app.drive_conflict_with_system("Y:", Some("svc_1"), &system_with_y),
            None
        );

        assert_eq!(
            app.drive_conflict_with_system("Z:", None, &system_with_y),
            None
        );
        let system_with_z: HashSet<char> = ['Z'].into_iter().collect();
        assert_eq!(
            app.drive_conflict_with_system("Z:", None, &system_with_z),
            Some(t!("drive-system-conflict").to_string())
        );
        assert_eq!(
            app.drive_conflict_with_system("bad", None, &empty_system),
            Some(t!("drive-invalid").to_string())
        );
    }

    #[test]
    fn should_mount_after_save_requires_opt_in_and_no_existing_mount() {
        let profile = ConnectionProfile {
            drive: "Z:".into(),
            auto_mount: true,
            ..Default::default()
        };
        assert!(ClientApp::should_mount_after_save(&profile, false));
        assert!(!ClientApp::should_mount_after_save(&profile, true));

        let no_drive = ConnectionProfile {
            auto_mount: true,
            ..Default::default()
        };
        assert!(!ClientApp::should_mount_after_save(&no_drive, false));

        let not_opted_in = ConnectionProfile {
            drive: "Z:".into(),
            ..Default::default()
        };
        assert!(!ClientApp::should_mount_after_save(&not_opted_in, false));
    }

    #[test]
    fn saving_new_service_with_auto_mount_mounts_immediately() {
        // A fake live mount on Q: trips the conflict guard, proving that
        // save_service() attempted the mount without spawning a real process.
        let mut app = app_with_drives(&[]);
        let mut occupied = mount(MountState::Mounted);
        occupied.profile_id = "svc_occupied".into();
        occupied.drive = "Q:".into();
        app.mount_states.insert("svc_occupied".into(), occupied);

        app.profile_index = usize::MAX;
        app.drive_choices = vec!["Q:".into()];
        app.drive_choice_index = 0;
        app.form = ConnectionProfile {
            name: "自动挂载测试".into(),
            url: "https://dav.example.com/".into(),
            drive: "Q:".into(),
            auto_mount: true,
            ..Default::default()
        };

        assert!(app.save_service());
        let expected = t!(
            "status-mount-failed",
            name = "自动挂载测试",
            reason = &t!("drive-mount-conflict").to_string()
        )
        .to_string();
        assert_eq!(app.status, expected, "status was {}", app.status);
    }

    #[test]
    fn missing_winfsp_disables_mount_and_supervisor() {
        let mut app = app_with_drives(&["Z:"]);
        app.winfsp_available = false;
        app.config.set_auto_mount("svc_0", true);

        app.mount_service("svc_0");
        assert!(app.status.contains("WinFsp"), "status was {}", app.status);
        assert!(
            app.mount_states.is_empty(),
            "no mount process may be started"
        );

        app.status.clear();
        app.ensure_supervisor();
        assert!(app.status.is_empty(), "supervisor must not be started");
    }

    #[test]
    fn service_cards_render_with_long_error() {
        let mut config = Config {
            profiles: vec![
                crate::webdav::ConnectionProfile {
                    name: "测试服务".into(),
                    url: "https://dav.example.com/".into(),
                    drive: "Y:".into(),
                    ..Default::default()
                },
                crate::webdav::ConnectionProfile {
                    name: "第二个服务".into(),
                    url: "https://dav.example.com/".to_string()
                        + &"a-very-long-path-segment/".repeat(12),
                    drive: "Z:".into(),
                    ..Default::default()
                },
            ],
            last_profile: 0,
            ..Default::default()
        };
        config.migrate();
        let mut app = ClientApp::new(config);
        // Mark the probe as in flight so the test makes no network request.
        let ids: Vec<String> = app.config.profiles.iter().map(|p| p.id.clone()).collect();
        app.probing.extend(ids);
        let failed = app.config.profiles[1].id.clone();
        app.failures.insert(
            failed,
            "服务器返回了非常详细的说明信息，用于验证卡片中的长状态文本。".repeat(8),
        );
        render_frame(&mut app);

        let rows = app.build_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "测试服务");
        assert!(rows[1].url.chars().count() > 200);
        assert!(matches!(rows[1].mount, ServiceStatus::Failed(_)));
    }

    #[test]
    fn long_status_renders_in_scroll_area() {
        let mut app = app_with_drives(&["Y:"]);
        let ids: Vec<String> = app.config.profiles.iter().map(|p| p.id.clone()).collect();
        app.probing.extend(ids);
        app.status = "正在挂载 DSM → Z：".to_string()
            + &"服务器返回了非常详细的说明信息，用于验证状态栏能够容纳长文本。".repeat(12);
        render_frame(&mut app);
        assert!(app.status.chars().count() > 200);
    }
}
