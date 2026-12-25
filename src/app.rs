//! The cpui application: connection screen, file browser and all interactions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use cpui::{
    Align, App, FileDialog, IconName, Scrollbar, Shortcut, Sort, SortDirection, Style, TableColumn,
    Ui, t,
};
use cpui_notify::{Notification, Notifications};
use url::Url;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::PCWSTR;

use crate::config::{self, Config, ProxyPreset, ThemeChoice};
use crate::message_window::MessageKind;
use crate::mount::{
    self, CacheUsage,
    status::{self as mount_status, MountState, MountStatus},
};
use crate::task;
use crate::ui::theme::{BadgeTone, failed_border};
use crate::ui::widgets::{badge, banner, cache_pill, kv, solid_badge};
use crate::webdav::{
    AuthKind, CacheMode, ConnectionProfile, DavClient, DavItem, ErrorCategory, WebDavVendor,
    format_chinese_datetime, join, mount_failure_text, parent,
};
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

/// Preset choices for the global spool reclamation policy; zero means no limit.
const CACHE_AGE_CHOICES: [(&str, u64); 5] = [
    ("cache-age-1h", 3600),
    ("cache-age-6h", 6 * 3600),
    ("cache-age-24h", 24 * 3600),
    ("cache-age-7d", 7 * 24 * 3600),
    ("cache-age-never", 0),
];
const CACHE_SIZE_CHOICES: [(&str, u64); 6] = [
    ("cache-size-256m", 256),
    ("cache-size-512m", 512),
    ("cache-size-1g", 1024),
    ("cache-size-4g", 4096),
    ("cache-size-16g", 16384),
    ("cache-size-never", 0),
];
const CACHE_POLL_CHOICES: [(&str, u64); 4] = [
    ("cache-poll-1m", 60),
    ("cache-poll-5m", 300),
    ("cache-poll-15m", 900),
    ("cache-poll-60m", 3600),
];

/// Key shared by the drive button and its bottom drawer.
const DRIVE_PICKER_KEY: &str = "drive-picker";

/// Key shared by the advanced settings button and its bottom drawer.
const ADVANCED_SETTINGS_KEY: &str = "advanced-settings";

/// Sections of the advanced settings drawer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AdvancedTab {
    Cache,
    Headers,
    Cleanup,
}

/// Why a form URL cannot be persisted yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaveUrlError {
    Empty,
    Incomplete,
    MissingTrailingSlash,
}

/// Check that the edited address is a complete http(s) WebDAV collection URL.
fn validate_save_url(input: &str) -> Result<(), SaveUrlError> {
    let url = input.trim();
    if url.is_empty() {
        return Err(SaveUrlError::Empty);
    }
    let parsed = Url::parse(url).map_err(|_| SaveUrlError::Incomplete)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(SaveUrlError::Incomplete);
    }
    if !url.ends_with('/') {
        return Err(SaveUrlError::MissingTrailingSlash);
    }
    Ok(())
}

/// Remote target carried by `Job::Upload`.
///
/// `upload_tree` appends the local folder's own name to `remote_parent`, so a
/// directory job receives the parent collection; single files need the
/// complete target path here.
fn upload_remote_target(parent: &str, name: &str, is_dir: bool) -> String {
    if is_dir {
        parent.to_owned()
    } else {
        join(parent, name)
    }
}

fn nearest_choice(choices: &[(&str, u64)], value: u64) -> usize {
    choices
        .iter()
        .enumerate()
        .min_by_key(|(_, (_, candidate))| candidate.abs_diff(value))
        .map(|(index, _)| index)
        .unwrap_or(0)
}

/// How long the mount button keeps its spinner without a status file.
///
/// The child writes one within a second on a healthy machine, so this is only
/// a backstop: a child that dies before writing anything must not leave an
/// eternal spinner behind. It deliberately outlives `SETTLE_REPAINT`; the
/// spinner requests its own repaints, so the button keeps animating and the
/// poll keeps running until the result arrives.
const MOUNT_PENDING: Duration = Duration::from_secs(15);

/// How long the unmount button keeps its spinner.
///
/// There is nothing to observe here: terminating the child returns at once and
/// deletes the status file, while the driver releases the drive letter a moment
/// later. Holding the button for this window is what stops a second click from
/// racing that release with a mount that would then fail on "letter in use".
const UNMOUNT_PENDING: Duration = Duration::from_millis(1500);

/// How often the staged size of every service is re-read.
///
/// It walks two directories per service, so it runs on its own slow tick
/// rather than with the one-second status scan. Only a display value depends
/// on it, and a few seconds of staleness is invisible.
const CACHE_USAGE_INTERVAL: Duration = Duration::from_secs(5);

/// Project releases page, linked from the About dialog.
const RELEASES_URL: &str = "https://github.com/andywang1011/RustWebDavClient/releases";

// Generated by build.rs from the CI tag (or Cargo.toml for local builds).
include!(concat!(env!("OUT_DIR"), "/version.rs"));

/// A settle deadline is active while `now` is still before it.
fn is_settling(until: Option<Instant>, now: Instant) -> bool {
    until.is_some_and(|deadline| now < deadline)
}

/// The card's cache-refresh button.
///
/// Drawn on its own so the caller can put it in a slot as wide as the distance
/// from the content edge to the delete button's left edge: inside that slot it
/// starts on exactly the same x as the delete button below.
fn refresh_button(ui: &mut Ui<'_>, index: usize, action: &mut Option<(usize, RowAction)>) {
    let response = ui
        .button(t!("svc-refresh"))
        .outline()
        .small()
        .icon(IconName::Refresh)
        .tooltip(t!("svc-refresh-tooltip"))
        .response();
    if response.clicked() {
        *action = Some((index, RowAction::Refresh));
    }
}

/// Bytes as a one-decimal size in the largest unit that keeps it under 1024.
///
/// The unit stays ASCII in both languages, so the number is the only thing the
/// locale could change and the card reads the same width either way.
fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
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

/// The status line to show when a mount finishes. A completed user action is
/// either the `Starting → Mounted` transition, or a Mounted state observed
/// while a mount request is still pending on the status bar. The second case
/// covers a fast mount whose short-lived Starting file was missed by the
/// scan — common with supervisor-driven auto mounts at the idle cadence. A
/// first sight on startup with no pending request stays silent.
fn mount_success_status(
    previous: Option<MountState>,
    current: MountState,
    profile: Option<&ConnectionProfile>,
    requested: bool,
) -> Option<String> {
    if current != MountState::Mounted {
        return None;
    }
    if previous != Some(MountState::Starting) && !requested {
        return None;
    }
    let profile = profile?;
    Some(
        t!(
            "status-mounted",
            name = &profile.display_name(),
            drive = &profile.drive
        )
        .to_string(),
    )
}

/// The status line to show when a mount attempt fails. Mirrors the success
/// counterpart: only `Starting → Failed` counts as a completed user action,
/// so a failure already present on startup stays silent and a re-read of a
/// stable Failed file does not rewrite the status bar. The body reuses the
/// toast's wording, so the status bar and the notification name the same
/// failure identically. As with the success case, a pending request also
/// qualifies: a fast failure whose Starting file the scan missed still gets
/// reported on the status bar.
fn mount_failure_status(
    previous: Option<MountState>,
    current: MountState,
    profile: Option<&ConnectionProfile>,
    error: Option<&str>,
    requested: bool,
) -> Option<String> {
    if current != MountState::Failed {
        return None;
    }
    if previous != Some(MountState::Starting) && !requested {
        return None;
    }
    let profile = profile?;
    Some(
        t!(
            "status-mount-failed",
            name = &profile.display_name(),
            error = error.unwrap_or_default()
        )
        .to_string(),
    )
}

/// Resolve the local folder for a mounted service. The status file owns the
/// live drive letter, so a profile edit that has not remounted yet cannot
/// send the double-click to a stale path.
fn mounted_drive_path(status: Option<&MountStatus>) -> Option<String> {
    let status = status?;
    if status.state != MountState::Mounted {
        return None;
    }
    let letter = config::valid_letter(&status.drive)?;
    Some(format!("{letter}:\\"))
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
    OpenFolder,
    Edit,
    Mount,
    Unmount,
    /// Drop the mounted service's cached listings.
    Refresh,
    Delete,
}

/// A mount or unmount this window asked for and has not finished yet.
///
/// The buttons of a card are driven by status files, which arrive a moment
/// after the click. Without this record the old button stays live in between,
/// so the operation looks ignored and a second click can queue it twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingOp {
    /// A mount child was spawned; no status file has appeared yet.
    Mount,
    /// The child was terminated; the driver may still hold the drive letter.
    Unmount,
}

/// A pending operation and the deadline that ends it even without a result.
#[derive(Debug, Clone, Copy)]
struct Pending {
    op: PendingOp,
    until: Instant,
}

/// A cache-mode change the user has not decided on yet.
///
/// Leaving `writes`/`full` for `off`/`minimal` stops new uploads from being
/// queued, so a service with bytes still waiting would quietly strand them.
/// The dialog offers to switch now or to keep the current mode until the
/// queue drains.
#[derive(Debug, Clone, Copy)]
struct CacheSwitch {
    /// Mode currently in use, restored when the user prefers to wait.
    from: CacheMode,
    /// Mode the form is asking for.
    to: CacheMode,
    /// Uploads still queued for this service.
    pending: usize,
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

    /// Badge tone and icon for the state. Colour is never the only signal:
    /// each state also carries a text label and its own icon.
    fn badge(&self, probe: Option<&ProbeOutcome>) -> (BadgeTone, IconName) {
        match self {
            Self::Mounted => (BadgeTone::Success, IconName::Check),
            Self::Starting => (BadgeTone::Info, IconName::Loader),
            Self::Failed(_) => (BadgeTone::Danger, IconName::Error),
            Self::Unmounted if probe.is_some_and(ProbeOutcome::is_failure) => {
                (BadgeTone::Danger, IconName::Error)
            }
            Self::Unmounted => (BadgeTone::Neutral, IconName::HardDrive),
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
    /// A mount/unmount this window is still waiting for, if any.
    pending: Option<PendingOp>,
}

impl ServiceRow {
    fn label(&self) -> String {
        // A mount is already starting on the click, not from the moment its
        // status file appears. The button shows a spinner in that window, and
        // the badge must not contradict it.
        if self.mounting() {
            return t!("badge-starting").to_string();
        }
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

    /// Short label for the badge. A mount error can be a paragraph long, so the
    /// badge stays "failed" and the full message goes to its tooltip; otherwise
    /// it would push the service name out of the card.
    fn badge_label(&self) -> String {
        match &self.mount {
            ServiceStatus::Failed(_) => t!("badge-failed").to_string(),
            _ => self.label(),
        }
    }

    fn badge(&self) -> (BadgeTone, IconName) {
        if self.mounting() {
            return (BadgeTone::Info, IconName::Loader);
        }
        self.mount.badge(self.probe.as_ref())
    }

    /// True while a mount is still starting: the button shows a spinner
    /// instead of its icon.
    fn mounting(&self) -> bool {
        self.pending == Some(PendingOp::Mount)
    }

    /// True while an unmount is still releasing its drive letter. The card
    /// keeps the unmount button for this window even though the status file is
    /// already gone, so a remount cannot be clicked into the release.
    fn unmounting(&self) -> bool {
        self.pending == Some(PendingOp::Unmount)
    }

    /// Whether the row should be framed as needing attention.
    fn failed(&self) -> bool {
        matches!(self.mount, ServiceStatus::Failed(_))
            || self.probe.as_ref().is_some_and(ProbeOutcome::is_failure)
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
    /// Mount failures waiting to be shown as bottom-right toasts. Each entry
    /// is `(service id, title, body)`; the title and body come from the same
    /// helper used by the Windows system notification, so both channels word
    /// a failure identically. `ui()` drains the queue once per frame and keys
    /// each toast by service id, so simultaneous failures keep separate cards
    /// instead of the last one overwriting the rest.
    mount_failure_toasts: Vec<(String, String, String)>,
    /// Form validation errors waiting to be shown as bottom-right toasts.
    form_toasts: Vec<(String, String)>,
    /// URL snapshot of a pre-save reachability check still in flight.
    saving_probe: Option<String>,
    /// Services whose mount was requested while this window was open and whose
    /// result has not reached the status bar yet. A fast mount can go from no
    /// status file straight to a terminal state between two scans, so the
    /// `Starting → terminal` transition alone is not a reliable trigger. This
    /// covers both button clicks and turning on auto-mount.
    mount_result_intents: HashSet<String>,
    /// Notices left by headless processes while a GUI is running. Drained on
    /// the scan cadence and shown as toasts without a system notification.
    gui_notices: Vec<crate::gui_notice::Notice>,
    reachability: HashMap<String, ProbeOutcome>,
    probing: HashSet<String>,
    /// Mounts and unmounts this window started and has not seen finish yet.
    pending_ops: HashMap<String, Pending>,
    /// Staged size per service, refreshed on a slow tick for the cards and the
    /// edit form.
    cache_usage: HashMap<String, CacheUsage>,
    /// Selected indices for the global spool reclamation presets.
    cache_age_choice: usize,
    cache_size_choice: usize,
    cache_poll_choice: usize,
    /// Active section of the advanced settings drawer.
    advanced_tab: AdvancedTab,
    /// Distance from the card's content right edge back to the left edge of a
    /// delete button, measured on the previous frame. While a card shows its
    /// refresh button, that button is laid out in a slot exactly this wide at
    /// the end of the row, so it starts on the same x as the delete button
    /// below it.
    delete_rail: Option<f32>,
    last_usage_scan: Option<Instant>,
    last_scan: Option<Instant>,
    last_supervisor_check: Option<Instant>,
    refresh_requested: bool,
    /// Deadline for temporary repaints after a mount/unmount click. cpui only
    /// redraws on an event; the mount child writes its status file later, so
    /// without this the badge stays stale until the next mouse click.
    settle_until: Option<Instant>,
    browser_profile_id: Option<String>,
    pending_delete_profile: Option<String>,
    /// A cache-mode change waiting for the user to choose between switching
    /// now and waiting for the queued uploads to drain.
    pending_cache_switch: Option<CacheSwitch>,
    /// Set right before saving a decision the switch dialog already confirmed,
    /// so `persist_form` does not ask the same question again.
    cache_switch_confirmed: bool,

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
    /// Cache of raw `DAV:getlastmodified` strings to their Chinese display text.
    /// The browser repaints every frame; formatting each visible row on every
    /// frame reparses the date and calls two Windows time APIs per cell. Keyed
    /// by the raw string, cleared when the UI language changes.
    time_display_cache: HashMap<String, String>,
    selected: Option<usize>,
    multi_selected: BTreeSet<usize>,
    filter: String,
    sort: Option<Sort>,
    /// User-resized widths of the file table columns, in logical pixels.
    /// Empty means "use the widths declared on each TableColumn".
    browser_column_widths: Vec<f32>,

    // Operation status
    busy: Option<String>,
    progress: Option<(u64, u64)>,
    /// Counts of files and directories completed by the active tree download.
    download_tree_counts: Option<(u64, u64)>,
    /// Cancellation flag shared with the worker for the active download.
    download_cancel: Option<Arc<AtomicBool>>,
    download_progress_id: u64,
    /// Symmetric state for a recursive folder upload.
    upload_tree_counts: Option<(u64, u64)>,
    upload_cancel: Option<Arc<AtomicBool>>,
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
    winfsp_installing: bool,
    /// Set on the frame a local MSI was picked; cleared when submitted.
    want_install_local: bool,

    // File dialogs are asynchronous; flags prevent duplicate submissions.
    want_upload: bool,
    want_upload_folder: bool,
    download_target: Option<usize>,
    upload_progress_id: u64,

    // Update notification. `notifications` is created once on the first frame
    // because it needs the event-loop waker; `None` means creation failed and
    // the reason has already been written to the log.
    notifications: Option<Notifications>,
    update_status: crate::update::UpdateStatus,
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
        let cache_age_choice = nearest_choice(&CACHE_AGE_CHOICES, config.cache_max_age_secs);
        let cache_size_choice = nearest_choice(&CACHE_SIZE_CHOICES, config.cache_max_size_mib);
        let cache_poll_choice =
            nearest_choice(&CACHE_POLL_CHOICES, config.cache_poll_interval_secs);
        Self {
            config,
            worker: None,
            view: View::Services,
            dialog: Dialog::None,
            service_selected: None,
            mount_states: HashMap::new(),
            failures: HashMap::new(),
            mount_failure_toasts: Vec::new(),
            form_toasts: Vec::new(),
            saving_probe: None,
            mount_result_intents: HashSet::new(),
            gui_notices: Vec::new(),
            reachability: HashMap::new(),
            probing: HashSet::new(),
            pending_ops: HashMap::new(),
            cache_usage: HashMap::new(),
            cache_age_choice,
            cache_size_choice,
            cache_poll_choice,
            advanced_tab: AdvancedTab::Cache,
            delete_rail: None,
            last_usage_scan: None,
            last_scan: None,
            last_supervisor_check: None,
            refresh_requested: false,
            settle_until: None,
            browser_profile_id: None,
            pending_delete_profile: None,
            pending_cache_switch: None,
            cache_switch_confirmed: false,
            profile_index,
            form,
            drive_choices: Vec::new(),
            drive_choice_index: 0,
            client: None,
            path: "/".into(),
            history: Vec::new(),
            items: Vec::new(),
            time_display_cache: HashMap::new(),
            selected: None,
            multi_selected: BTreeSet::new(),
            filter: String::new(),
            sort: None,
            browser_column_widths: Vec::new(),
            busy: None,
            progress: None,
            download_tree_counts: None,
            download_cancel: None,
            download_progress_id: 0,
            upload_tree_counts: None,
            upload_cancel: None,
            status: t!("status-ready").to_string(),
            new_folder_name: String::new(),
            rename_name: String::new(),
            pending_delete: None,
            pending_error: None,
            winfsp_available,
            winfsp_installing: false,
            want_install_local: false,
            want_upload: false,
            want_upload_folder: false,
            download_target: None,
            upload_progress_id: 0,
            notifications: None,
            update_status: crate::update::UpdateStatus::NotChecked,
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
        // The form shows how much this service has staged; read it now rather
        // than up to five seconds later.
        self.scan_cache_usage();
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

    /// Ask the mount process to drop this service's cached listings.
    ///
    /// The cache belongs to the mount process, so this only posts a request
    /// file; the mount picks it up on its next tick. Browsing the drive again
    /// then re-reads the directory from the server.
    fn refresh_cache(&mut self, id: &str) {
        if !self.mount_states.contains_key(id) {
            return;
        }
        self.status = match crate::mount::request_cache_refresh(id) {
            Ok(()) => t!("status-refresh-requested").to_string(),
            Err(error) => {
                let error = error.to_string();
                Self::log_ui_error("cache-refresh", &error);
                t!("status-refresh-failed", error = &error).to_string()
            }
        };
    }

    /// Open the mapped network drive in File Explorer. The live mount status,
    /// rather than the badge text, decides whether the folder exists; a
    /// double-click on an unmounted card only reports why it did nothing.
    fn open_mounted_directory(&mut self, id: &str) {
        let name = self
            .config
            .find_by_id(id)
            .map(|profile| profile.display_name())
            .unwrap_or_else(|| id.to_owned());
        let Some(path) = mounted_drive_path(self.mount_states.get(id)) else {
            self.status = t!("status-open-folder-not-mounted", name = &name).to_string();
            return;
        };
        let drive = path.trim_end_matches('\\').to_owned();
        explore_path(&path);
        self.status = t!("status-open-folder", drive = &drive).to_string();
    }

    fn remove_service(&mut self, id: &str) {
        if self.mount_states.contains_key(id)
            && let Err(error) = self.unmount_service(id)
        {
            Self::log_ui_error("delete-unmount", &error);
            self.status = t!("status-delete-unmount-failed", error = &error).to_string();
            return;
        }
        let Some(removed) = self.config.remove_by_id(id) else {
            return;
        };
        if let Err(error) = config::save(&self.config) {
            let error = error.to_string();
            Self::log_ui_error("delete-service", &error);
            self.status = t!("status-delete-failed", error = &error).to_string();
            // Keep the in-memory removal visible, but tell the user that a
            // restart will bring the service back.
            self.config.profiles.push(removed);
            return;
        }
        // The service is gone from disk, so its owned cache goes with it.
        // Pending bytes are intentionally discarded: deleting a service means
        // giving up its unsent writes.
        crate::mount::remove_service_cache(id);
        self.reachability.remove(id);
        self.probing.remove(id);
        self.pending_ops.remove(id);
        self.mount_states.remove(id);
        self.failures.remove(id);
        self.cache_usage.remove(id);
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
        // Dropping a write-caching mode stops new uploads from being queued,
        // so a mounted service with bytes still waiting would strand them.
        // Ask first; an unmounted service drains at its next mount, which is
        // safe under the new mode, so it needs no question.
        let previous = self
            .config
            .profiles
            .get(self.profile_index)
            .map(|current| (current.id.clone(), current.cache_mode));
        if !self.cache_switch_confirmed
            && let Some((id, from)) = previous
            && self.mount_states.contains_key(&id)
            && from.keeps_write_cache()
            && !form.cache_mode.keeps_write_cache()
        {
            let pending =
                crate::mount::service_pending_count(&self.config.profiles[self.profile_index]);
            if pending > 0 {
                self.pending_cache_switch = Some(CacheSwitch {
                    from,
                    to: form.cache_mode,
                    pending,
                });
                return false;
            }
        }
        self.cache_switch_confirmed = false;
        let index = if self.profile_index == usize::MAX {
            self.config.add_profile(form)
        } else {
            self.config.upsert(self.profile_index, form)
        };
        self.profile_index = index;
        self.config.last_profile = index;
        self.form = self.config.profiles[index].clone();
        match config::save(&self.config) {
            Ok(()) => {
                // Give every saved service its owned cache directory. A live
                // mount is skipped: its endpoint cannot change underneath the
                // running process, and the next mount revalidates the target.
                let profile = self.config.profiles[index].clone();
                if !self.mount_states.contains_key(&profile.id) {
                    crate::mount::prepare_service_cache(&profile);
                }
                // Wake a suspended supervisor at once: a corrected address
                // should be retried without waiting for the 5s config poll.
                crate::mount::signal::notify();
                true
            }
            Err(error) => {
                let error = error.to_string();
                Self::log_ui_error("save-service", &error);
                self.status = t!("status-save-failed", error = &error).to_string();
                false
            }
        }
    }

    /// Switch the mode now, accepting that the queued uploads keep draining
    /// under the old rules until the service is remounted.
    fn apply_cache_switch(&mut self) {
        let Some(switch) = self.pending_cache_switch.take() else {
            return;
        };
        self.form.cache_mode = switch.to;
        self.form.pending_cache_mode = None;
        self.cache_switch_confirmed = true;
        if self.save_service() {
            self.status = t!("status-cache-mode-set", mode = switch.to.label()).to_string();
        }
    }

    /// Keep the mode in use and remember the requested one, so it is applied
    /// once the queue for this service is empty.
    fn defer_cache_switch(&mut self) {
        let Some(switch) = self.pending_cache_switch.take() else {
            return;
        };
        self.form.cache_mode = switch.from;
        self.form.pending_cache_mode = Some(switch.to);
        self.cache_switch_confirmed = true;
        if !self.save_service() {
            return;
        }
        self.status = t!("status-cache-mode-deferred", mode = switch.to.label()).to_string();
        // A service that is not mounting has nothing to drain; apply now.
        if !self.mount_states.contains_key(&self.form.id) {
            self.apply_deferred_cache_modes();
        }
    }

    /// Apply a postponed cache-mode change once its service has no uploads
    /// left. Called from the periodic tick, so it costs one file read only
    /// for profiles that are actually waiting.
    fn apply_deferred_cache_modes(&mut self) {
        let mut changed = false;
        for index in 0..self.config.profiles.len() {
            let Some(wanted) = self.config.profiles[index].pending_cache_mode else {
                continue;
            };
            let profile = self.config.profiles[index].clone();
            // While the service is mounted, wait for the queue. Unmounted
            // services have no worker, so their queue is drained by the next
            // mount under the new mode.
            if self.mount_states.contains_key(&profile.id)
                && crate::mount::service_pending_count(&profile) > 0
            {
                continue;
            }
            self.config.profiles[index].cache_mode = wanted;
            self.config.profiles[index].pending_cache_mode = None;
            if self.form.id == profile.id {
                self.form.cache_mode = wanted;
                self.form.pending_cache_mode = None;
            }
            changed = true;
            self.status = t!("status-cache-mode-set", mode = wanted.label()).to_string();
        }
        if changed && let Err(error) = config::save(&self.config) {
            let error = error.to_string();
            Self::log_ui_error("apply-cache-mode", &error);
            self.status = t!("status-save-failed", error = &error).to_string();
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
        let name = profile.display_name();
        // A mount click is a fresh attempt: drop the prior failure record so
        // that a retry failing for the identical reason still raises a toast.
        // Without this, announce_failure's de-duplication sees an unchanged
        // reason and stays silent, and the user gets no feedback at all.
        self.failures.remove(id);
        if profile.drive.trim().is_empty() {
            let reason = t!("status-mount-no-drive").to_string();
            self.status = reason.clone();
            self.queue_failure_toast(id, &name, ErrorCategory::Other, &reason);
            return;
        }
        if let Some(reason) = self.drive_conflict(&profile.drive, Some(id)) {
            self.status = t!("status-mount-failed", name = &name, error = &reason).to_string();
            self.queue_failure_toast(id, &name, ErrorCategory::Other, &reason);
            return;
        }
        if !self.winfsp_available {
            let reason = t!("status-mount-no-winfsp").to_string();
            self.status = reason.clone();
            self.queue_failure_toast(id, &name, ErrorCategory::Other, &reason);
            return;
        }
        match mount::spawn_mount(id, &profile.drive) {
            Ok(_) => {
                self.pending_ops.insert(
                    id.to_owned(),
                    Pending {
                        op: PendingOp::Mount,
                        until: Instant::now() + MOUNT_PENDING,
                    },
                );
                self.mount_result_intents.insert(id.to_owned());
                self.status =
                    t!("status-mounting", name = &name, drive = &profile.drive).to_string();
                // A previous supervisor may have retired while idle. Clear
                // that marker and bring it back so this mount is watched too.
                mount::status::clear_idle();
                self.ensure_supervisor();
                self.refresh_requested = true;
                self.settle_until = Some(Instant::now() + SETTLE_REPAINT);
            }
            Err(error) => {
                Self::log_ui_error("mount-spawn", &error);
                self.status = t!("status-mount-spawn-failed", error = &error).to_string();
                self.queue_failure_toast(id, &name, ErrorCategory::Other, &error);
            }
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
                        let error = error.to_string();
                        Self::log_ui_error("unmount-auto-off", &error);
                        self.status =
                            t!("status-unmount-auto-off-failed", error = &error).to_string();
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
        self.pending_ops.insert(
            id.to_owned(),
            Pending {
                op: PendingOp::Unmount,
                until: Instant::now() + UNMOUNT_PENDING,
            },
        );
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
            Err(error) => {
                Self::log_ui_error("supervisor", &error);
                self.status = t!("status-supervisor-failed", error = &error).to_string()
            }
        }
    }

    fn report_worker_submit_failure(&mut self) {
        self.busy = None;
        self.status = t!("status-ui-not-ready").to_string();
    }

    /// Record a UI-thread failure in the structured `[APP]` event log.
    /// `self.status` is display-only and does not persist across restarts.
    fn log_ui_error(context: &str, error: &str) {
        crate::diag::log_json("app-error", None, &format!("{context}: {error}"));
    }

    /// Persist the moment of a completed check. Every outcome — success,
    /// up-to-date, failure — counts as "checked", so About can name the last
    /// attempt even when the network was down.
    fn mark_update_checked(&mut self) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        self.config.update_last_check = Some(now);
        if let Err(error) = config::save(&self.config) {
            crate::diag::log_json(
                "update-timestamp-error",
                None,
                &format!("UPDATE timestamp save failed: {error}"),
            );
        }
    }

    /// Submit a one-shot update check. Used both on startup and by the manual
    /// "Check for updates" action in the About dialog.
    fn start_update_check(&mut self) {
        let submitted = self.worker.as_mut().is_some_and(|worker| {
            worker
                .submit(Job::CheckUpdate {
                    local_version: APP_VERSION.to_owned(),
                    proxy: self.config.accel_proxy,
                    proxy_custom: self.config.accel_proxy_custom.clone(),
                })
                .is_ok()
        });
        if submitted {
            self.update_status = crate::update::UpdateStatus::Checking;
        } else {
            self.report_worker_submit_failure();
        }
    }

    /// Post the "new version" system notification for a release. The window
    /// is usually in front, so the notice must opt into foreground display;
    /// otherwise Windows drops it silently.
    fn notify_update(&self, tag: &str) {
        let title = t!("notify-update-title").to_string();
        let shown = crate::update::version::display(tag);
        let body = t!("notify-update-body", version = &shown).to_string();
        let notification = Notification::new(title).body(body).show_in_front(true);
        if let Some(notifications) = &self.notifications
            && let Err(error) = notifications.send("update-available", notification)
        {
            crate::diag::log_json(
                "update-notify-error",
                None,
                &format!("UPDATE notification failed: {error}"),
            );
        }
    }

    /// Remember the current release tag as ignored, so its notification stays
    /// suppressed on later checks. An empty tag means "ignore nothing" and
    /// restores a skipped notice to the available state.
    fn set_ignored_update(&mut self, tag: &str) {
        self.config.update_skipped_tag = tag.to_owned();
        if let Err(error) = config::save(&self.config) {
            crate::diag::log_json(
                "update-ignore-error",
                None,
                &format!("UPDATE ignore save failed: {error}"),
            );
        }
        // Reflect the choice immediately without waiting for another check.
        let checked_at = Instant::now();
        if tag.is_empty() {
            if let Some(release) = self.skipped_release() {
                self.notify_update(&release.tag_name);
                self.update_status = crate::update::UpdateStatus::Available {
                    release,
                    checked_at,
                };
            }
        } else if let Some(release) = self.available_release(tag) {
            self.update_status = crate::update::UpdateStatus::Skipped {
                release,
                checked_at,
            };
        }
    }

    /// Return the release currently held in `Available` when its tag matches
    /// `tag`, so an available notice can flip to ignored without a re-fetch.
    fn available_release(&self, tag: &str) -> Option<crate::update::ReleaseInfo> {
        match &self.update_status {
            crate::update::UpdateStatus::Available { release, .. } if release.tag_name == tag => {
                Some(release.clone())
            }
            _ => None,
        }
    }

    /// Return the release currently held in `Skipped`, used when the user
    /// cancels the ignore so the notice returns to the available state.
    fn skipped_release(&self) -> Option<crate::update::ReleaseInfo> {
        match &self.update_status {
            crate::update::UpdateStatus::Skipped { release, .. } => Some(release.clone()),
            _ => None,
        }
    }

    /// Start the guided install on the worker thread so the GUI stays alive
    /// while the MSI is downloaded and applied.
    fn start_winfsp_install(&mut self) {
        self.winfsp_installing = true;
        self.status = t!("status-winfsp-installing").to_string();
        let job = Job::InstallWinFsp {
            proxy: self.config.accel_proxy,
            proxy_custom: self.config.accel_proxy_custom.clone(),
        };
        self.submit_winfsp_job(job);
    }

    /// Install from a user-selected MSI using the same digest verification and
    /// silent install path as the downloaded package.
    fn start_winfsp_install_local(&mut self, path: PathBuf) {
        self.winfsp_installing = true;
        self.status = t!("status-winfsp-installing").to_string();
        self.submit_winfsp_job(Job::InstallWinFspLocal { path });
    }

    fn submit_winfsp_job(&mut self, job: Job) {
        match self.worker.as_mut() {
            Some(worker) => {
                if worker.submit(job).is_err() {
                    self.winfsp_installing = false;
                    self.report_worker_submit_failure();
                }
            }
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

    /// Validate the edit form before persisting it. Structural URL checks fail
    /// immediately with a toast; reachability runs on the worker thread so a
    /// dead server never freezes the GUI.
    fn submit_save(&mut self) -> bool {
        if self.saving_probe.is_some() {
            return false;
        }
        let url = self.form.url.trim().to_owned();
        if let Err(error) = validate_save_url(&url) {
            let (title, description) = match error {
                SaveUrlError::Empty => ("form-toast-url-empty", "form-toast-url-empty-desc"),
                SaveUrlError::Incomplete => (
                    "form-toast-url-incomplete",
                    "form-toast-url-incomplete-desc",
                ),
                SaveUrlError::MissingTrailingSlash => {
                    ("form-toast-url-slash", "form-toast-url-slash-desc")
                }
            };
            self.form_toasts
                .push((t!(title).to_string(), t!(description).to_string()));
            return false;
        }
        if self.worker.is_none() {
            self.report_worker_submit_failure();
            return false;
        }
        self.saving_probe = Some(url);
        self.status = t!("status-checking-url").to_string();
        if let Some(worker) = &mut self.worker
            && worker
                .submit(Job::ValidateSave {
                    profile: self.form.clone(),
                })
                .is_err()
        {
            self.saving_probe = None;
            self.report_worker_submit_failure();
        }
        false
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
                Self::log_ui_error("remount-unmount", &error);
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
                pending: self.pending_ops.get(&profile.id).map(|pending| pending.op),
            })
            .collect()
    }

    /// Append one failure to the toast queue. The service id travels with the
    /// text so the renderer can key each toast by service: failures of two
    /// services paint two cards instead of one overwriting the other.
    fn queue_failure_toast(&mut self, id: &str, name: &str, category: ErrorCategory, error: &str) {
        let (title, body) = mount_failure_text(category, name, error);
        self.mount_failure_toasts.push((id.to_owned(), title, body));
    }

    /// Record a service's mount failure and queue a toast only when the
    /// failure is new or its reason changed. A repeated scan of the same
    /// failure stays silent, so the notification is not re-announced every
    /// second. Starting a fresh mount clears the record first, so a user's
    /// retry that fails for the same reason still raises a new toast.
    fn announce_failure(&mut self, id: &str, error: String, category: ErrorCategory) {
        let changed = self.failures.get(id) != Some(&error);
        self.failures.insert(id.to_owned(), error.clone());
        if changed {
            let name = self
                .config
                .find_by_id(id)
                .map(|profile| profile.display_name())
                .unwrap_or_else(|| id.to_owned());
            self.queue_failure_toast(id, &name, category, &error);
        }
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
        // Every id that drops out of the live set is a mount process that has
        // just exited. That is the moment its spool can be swept: while the
        // process lived, a sweep could race with a buffer it was still using.
        let previous: HashMap<String, MountState> = self
            .mount_states
            .iter()
            .map(|(id, status)| (id.clone(), status.state))
            .collect();
        self.mount_states = live
            .into_iter()
            .map(|status| (status.profile_id.clone(), status))
            .collect();
        let now: HashSet<String> = self.mount_states.keys().cloned().collect();
        // Resolve the status line for every finished mount. A terminal state
        // is reported once: on a `Starting → terminal` transition, or when a
        // mount this window requested reaches a terminal state directly (a
        // fast mount whose Starting file the scan never saw). Without either
        // signal, a first sight on startup stays silent and a stable re-read
        // never rewrites the bar. `requested` is set
        // when this window asked for the mount (button or auto-mount toggle),
        // which also covers a fast mount whose Starting file was never seen.
        let mut resolved: Vec<String> = Vec::new();
        for (id, status) in &self.mount_states {
            let prior = previous.get(id).copied();
            let profile = self.config.find_by_id(id);
            let requested = self.mount_result_intents.contains(id);
            let line =
                mount_success_status(prior, status.state, profile, requested).or_else(|| {
                    mount_failure_status(
                        prior,
                        status.state,
                        profile,
                        status.error.as_deref(),
                        requested,
                    )
                });
            if line.is_some() {
                // A terminal result was reported; this intent is now spent.
                resolved.push(id.clone());
            }
            if let Some(line) = line {
                self.status = line;
            }
        }
        for id in resolved {
            self.mount_result_intents.remove(&id);
        }
        let mut swept = false;
        for id in previous.keys().filter(|id| !now.contains(*id)) {
            if let Some(profile) = self.config.find_by_id(id) {
                crate::mount::sweep_after_unmount(profile, &self.config.cache_policy());
                swept = true;
            }
        }
        if swept {
            // The card should drop the size that was just reclaimed instead of
            // showing it for another five seconds.
            self.scan_cache_usage();
        }
        // Collect first: `announce_failure` borrows all of `self`, which the
        // loop over `mount_states` cannot hold at the same time.
        let mut failed: Vec<(String, String, ErrorCategory)> = Vec::new();
        let mut recovered: Vec<String> = Vec::new();
        for (id, status) in &self.mount_states {
            if status.state == MountState::Failed {
                let error = status
                    .error
                    .clone()
                    .unwrap_or_else(|| t!("badge-unknown-error").to_string());
                let category = status.category.unwrap_or(ErrorCategory::Other);
                failed.push((id.clone(), error, category));
            } else {
                recovered.push(id.clone());
            }
        }
        // Only a state that is genuinely back to non-Failed clears a record.
        // A service whose status file was swept keeps its failure record so
        // the badge stays informative (see build_rows).
        for id in recovered {
            self.failures.remove(&id);
        }
        for (id, error, category) in failed {
            self.announce_failure(&id, error, category);
        }
        self.last_scan = Some(Instant::now());
    }

    /// End pending operations whose result arrived, or whose deadline passed.
    ///
    /// A mount ends as soon as its status file shows up: that file is the only
    /// proof the child is alive, and it carries Starting, Mounted or Failed
    /// already. An unmount has nothing to observe — its status file is deleted
    /// before the window looks — so it ends on the deadline alone.
    fn expire_pending(&mut self, now: Instant) {
        let pending = std::mem::take(&mut self.pending_ops);
        self.pending_ops = pending
            .into_iter()
            .filter(|(id, pending)| {
                if now >= pending.until {
                    return false;
                }
                match pending.op {
                    PendingOp::Mount => {
                        !self.mount_states.contains_key(id) && !self.failures.contains_key(id)
                    }
                    PendingOp::Unmount => true,
                }
            })
            .collect();
    }

    fn poll_mounts_if_due(&mut self) {
        // While a mount/unmount settles, scan faster so the badge reflects the
        // child's status file promptly instead of waiting a full second.
        let settling = is_settling(self.settle_until, Instant::now());
        let interval = scan_interval(settling);
        let due = self.last_scan.is_none_or(|at| at.elapsed() >= interval);
        if due {
            self.poll_mounts();
            // Runs on the scan cadence, not every frame: it reads queue files.
            self.apply_deferred_cache_modes();
            self.gui_notices.extend(crate::gui_notice::drain());
        }
        if self
            .last_usage_scan
            .is_none_or(|at| at.elapsed() >= CACHE_USAGE_INTERVAL)
        {
            self.scan_cache_usage();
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

    /// Re-read the staged size of every configured service.
    ///
    /// Cheap enough for a five-second tick, too expensive for a frame: each
    /// service costs two directory listings. Called again right after an
    /// unmount sweep so the card drops the number it just reclaimed.
    fn scan_cache_usage(&mut self) {
        self.last_usage_scan = Some(Instant::now());
        let usage = self
            .config
            .profiles
            .iter()
            .map(|profile| (profile.id.clone(), mount::service_cache_usage(profile)))
            .collect();
        self.cache_usage = usage;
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
            if let Some(worker) = &mut self.worker
                && worker.submit(Job::Probe { id, profile }).is_err()
            {
                self.report_worker_submit_failure();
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
        if let Some(worker) = &mut self.worker
            && worker.submit(Job::Connect(self.form.clone())).is_err()
        {
            self.report_worker_submit_failure();
        }
    }

    fn refresh(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.busy = Some(t!("status-loading").to_string());
        if let Some(worker) = &mut self.worker
            && worker
                .submit(Job::List {
                    client,
                    path: self.path.clone(),
                })
                .is_err()
        {
            self.report_worker_submit_failure();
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
        let is_dir = item.is_dir;
        if !is_dir && local.is_dir() {
            local.push(&item.name);
        }
        let id = self.worker.as_mut().map(|w| w.next_id()).unwrap_or(0);
        let cancel = Arc::new(AtomicBool::new(false));
        self.download_cancel = Some(cancel.clone());
        self.download_progress_id = id;
        self.download_tree_counts = if is_dir { Some((0, 0)) } else { None };
        self.busy = Some(t!("status-downloading", name = &item.name).to_string());
        self.progress = Some((0, 0));
        if let Some(worker) = &mut self.worker
            && worker
                .submit(Job::Download {
                    id,
                    client,
                    remote: item.path.clone(),
                    local,
                    is_dir,
                    cancel,
                })
                .is_err()
        {
            self.download_cancel = None;
            self.download_tree_counts = None;
            self.report_worker_submit_failure();
        }
    }

    fn cancel_download(&mut self) {
        if let Some(flag) = self.download_cancel.take() {
            flag.store(true, Ordering::Relaxed);
            self.busy = Some(t!("status-cancelling-download").to_string());
        }
    }

    fn start_upload(&mut self, paths: Vec<PathBuf>) {
        let Some(client) = self.client.clone() else {
            return;
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.upload_cancel = Some(cancel.clone());
        let mut has_dir = false;
        for path in paths {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let is_dir = path.is_dir();
            has_dir |= is_dir;
            let remote = upload_remote_target(&self.path, &name, is_dir);
            let id = self.worker.as_mut().map(|w| w.next_id()).unwrap_or(0);
            self.upload_progress_id = id;
            self.busy = Some(t!("status-uploading", name = &name).to_string());
            self.progress = Some((0, 0));
            if let Some(worker) = &mut self.worker
                && worker
                    .submit(Job::Upload {
                        id,
                        client: client.clone(),
                        remote,
                        local: path,
                        is_dir,
                        cancel: cancel.clone(),
                    })
                    .is_err()
            {
                self.report_worker_submit_failure();
            }
        }
        self.upload_tree_counts = if has_dir { Some((0, 0)) } else { None };
    }

    fn cancel_upload(&mut self) {
        if let Some(flag) = self.upload_cancel.take() {
            flag.store(true, Ordering::Relaxed);
            self.busy = Some(t!("status-cancelling-upload").to_string());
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
        if let Some(worker) = &mut self.worker
            && worker
                .submit(Job::Mkdir {
                    client,
                    path: join(&self.path, &name),
                })
                .is_err()
        {
            self.report_worker_submit_failure();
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
        if let Some(worker) = &mut self.worker
            && worker
                .submit(Job::Rename {
                    client,
                    from: item.path.clone(),
                    to,
                })
                .is_err()
        {
            self.report_worker_submit_failure();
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
        if let Some(worker) = &mut self.worker
            && worker
                .submit(Job::Delete {
                    client,
                    path: item.path.clone(),
                })
                .is_err()
        {
            self.report_worker_submit_failure();
        }
    }

    fn sort_items(&mut self) {
        if let Some(sort) = self.sort {
            let descending = sort.direction == SortDirection::Descending;
            match sort.column {
                0 => {
                    // Cache the lowercase key so each name is folded once. The
                    // old comparator allocated a fresh lowercase string on every
                    // one of the O(n log n) comparisons. `Reverse` preserves the
                    // exact semantics: directories first, then by name, with the
                    // whole order flipped when descending.
                    if descending {
                        self.items.sort_by_cached_key(|item| {
                            std::cmp::Reverse((
                                if item.is_dir { 0u8 } else { 1u8 },
                                item.name.to_lowercase(),
                            ))
                        });
                    } else {
                        self.items.sort_by_cached_key(|item| {
                            (
                                if item.is_dir { 0u8 } else { 1u8 },
                                item.name.to_lowercase(),
                            )
                        });
                    }
                }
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
                Event::SaveValidated { result } => {
                    let submitted = self.saving_probe.take();
                    let still_on_same_form = submitted
                        .as_deref()
                        .is_some_and(|url| self.view == View::Edit && self.form.url.trim() == url);
                    if !still_on_same_form {
                        continue;
                    }
                    match result {
                        Ok(()) => {
                            if self.save_service() {
                                self.back_to_services();
                            }
                        }
                        Err(failure) => {
                            self.status = t!("form-toast-url-unreachable").to_string();
                            self.form_toasts.push((
                                t!("form-toast-url-unreachable").to_string(),
                                t!("form-toast-url-unreachable-desc", error = &failure.error)
                                    .to_string(),
                            ));
                        }
                    }
                }
                Event::UpdateChecked { result } => {
                    self.mark_update_checked();
                    match result {
                        Ok(release) => match release.is_newer_than(APP_VERSION) {
                            Ok(true) => {
                                // An ignored tag is still shown in About, but
                                // it never raises a notification again.
                                let ignored = self.config.update_skipped_tag == release.tag_name;
                                crate::diag::log_info(&format!(
                                    "UPDATE available: {} (published {}){}",
                                    crate::update::version::display(&release.tag_name),
                                    release.published_at,
                                    if ignored { " [ignored]" } else { "" }
                                ));
                                if !ignored {
                                    self.notify_update(&release.tag_name);
                                }
                                let checked_at = Instant::now();
                                let status = if ignored {
                                    crate::update::UpdateStatus::Skipped {
                                        release,
                                        checked_at,
                                    }
                                } else {
                                    crate::update::UpdateStatus::Available {
                                        release,
                                        checked_at,
                                    }
                                };
                                self.update_status = status;
                            }
                            Ok(false) => {
                                crate::diag::log_info(&format!(
                                    "UPDATE up to date: local {APP_VERSION}, latest {}",
                                    crate::update::version::display(&release.tag_name)
                                ));
                                self.update_status = crate::update::UpdateStatus::UpToDate {
                                    latest_tag: release.tag_name,
                                    checked_at: Instant::now(),
                                };
                            }
                            Err(error) => {
                                crate::diag::log_json(
                                    "update-version-error",
                                    None,
                                    &format!("UPDATE invalid version: {error}"),
                                );
                                self.update_status = crate::update::UpdateStatus::Failed {
                                    checked_at: Instant::now(),
                                };
                            }
                        },
                        Err(error) => {
                            // Network failures, rate limits and HTTP errors are
                            // silent by design: only the log records them.
                            crate::diag::log_json(
                                "update-check-error",
                                None,
                                &format!("UPDATE check failed: {error}"),
                            );
                            self.update_status = crate::update::UpdateStatus::Failed {
                                checked_at: Instant::now(),
                            };
                        }
                    }
                }
                Event::WinFspInstalled { result } => {
                    self.winfsp_installing = false;
                    match result {
                        Ok(message) => {
                            self.winfsp_available = crate::mount::winfsp_install::is_installed();
                            self.status = message;
                            if self.winfsp_available {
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
                Event::Downloaded {
                    id,
                    result,
                    local,
                    summary,
                } => {
                    if id == self.download_progress_id {
                        self.download_cancel = None;
                        self.download_tree_counts = None;
                    }
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(_) => {
                            self.status = summary.unwrap_or_else(|| {
                                t!("status-saved-to", path = &local.display().to_string())
                                    .to_string()
                            })
                        }
                        Err(error) => self.status = summary.unwrap_or(error),
                    }
                }
                Event::Uploaded {
                    id,
                    result,
                    name,
                    summary,
                } => {
                    if id == self.upload_progress_id {
                        self.upload_cancel = None;
                        self.upload_tree_counts = None;
                    }
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(()) => {
                            self.status = summary
                                .unwrap_or_else(|| t!("status-uploaded", name = &name).to_string());
                            self.refresh();
                        }
                        Err(error) => self.status = summary.unwrap_or(error),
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
                    if id == self.upload_progress_id || id == self.download_progress_id {
                        self.progress = Some((done, total));
                    }
                }
                Event::TreeProgress {
                    id,
                    files,
                    dirs,
                    current,
                    done,
                    total,
                } => {
                    if id == self.download_progress_id {
                        self.download_tree_counts = Some((files, dirs));
                        self.busy = Some(t!("status-downloading", name = &current).to_string());
                        self.progress = Some((done, total));
                    }
                }
                Event::UploadTreeProgress {
                    id,
                    files,
                    dirs,
                    current,
                    done,
                    total,
                } => {
                    if id == self.upload_progress_id {
                        self.upload_tree_counts = Some((files, dirs));
                        self.busy = Some(t!("status-uploading", name = &current).to_string());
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
                if ui.menu_item(t!("menu-open-logs")).clicked() {
                    open_logs_folder();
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
                    if ui.menu_item(t!("menu-upload-folder")).clicked() {
                        self.want_upload_folder = true;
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
                        // Chinese display text is language-specific; the cache
                        // must be rebuilt under the new language on next paint.
                        self.time_display_cache.clear();
                        if let Err(error) = config::save(&self.config) {
                            let error = error.to_string();
                            Self::log_ui_error("language-save", &error);
                            self.status =
                                t!("status-preferences-save-failed", error = &error).to_string();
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
            // Not a menu: the bar's own gap is 2 px, and a small button is
            // `control_height_sm` (24 px) — the same height as a menu title, so
            // it sits level with them at the far right.
            ui.spacer();
            let dark = ui.theme().is_dark();
            let (icon, label) = if dark {
                (IconName::Sun, t!("theme-switch-light").to_string())
            } else {
                (IconName::Moon, t!("theme-switch-dark").to_string())
            };
            // The icon names the side the click lands on; the text stays as
            // the accessible name because `icon_only` hides it.
            if ui
                .button(&label)
                .icon(icon)
                .ghost()
                .small()
                .icon_only()
                .tooltip(&label)
                .clicked()
            {
                self.set_theme(ui, ThemeChoice::toggled_from(dark));
            }
        });
    }

    /// Applies the colour scheme picked in the menu bar and remembers it.
    ///
    /// `set_appearance` only chooses between the two skins `main` registered,
    /// so it does not overwrite them the way a `set_themes` call would.
    fn set_theme(&mut self, ui: &mut Ui<'_>, choice: ThemeChoice) {
        ui.set_appearance(choice.appearance());
        if self.config.theme == choice {
            return;
        }
        self.config.theme = choice;
        if let Err(error) = config::save(&self.config) {
            let error = error.to_string();
            Self::log_ui_error("theme-save", &error);
            self.status = t!("status-preferences-save-failed", error = &error).to_string();
        }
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
        let theme = ui.theme();
        ui.column().fill().p(24).gap(20).children(|ui| {
            ui.text(t!("svc-title"))
                .text_size(theme.font_size_title)
                .font_semibold();

            // The one condition that belongs to the window rather than to a
            // service: without WinFsp every mount button is dead, and the
            // disabled buttons do not say why. Per-service failures are not
            // repeated up here — their cards already carry the badge.
            if !winfsp_available
                && banner(
                    ui,
                    IconName::Warning,
                    t!("banner-winfsp-missing"),
                    t!("banner-winfsp-action"),
                )
            {
                ui.open_dialog("about");
            }

            // Toolbar: the startup switch, an explicit status refresh, and the
            // one primary action on the far right.
            ui.row().w_fill().gap(8).items_center().children(|ui| {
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
                    .tooltip(t!("svc-refresh-tooltip"))
                    .clicked()
                {
                    self.refresh_requested = true;
                }
                ui.spacer();
                if ui
                    .button(t!("svc-add"))
                    .icon(IconName::Plus)
                    .primary()
                    .tooltip(t!("svc-add-tooltip"))
                    .clicked()
                {
                    self.new_service();
                }
            });

            if rows.is_empty() {
                ui.column().fill().center().gap(12).children(|ui| {
                    ui.icon(IconName::Cloud)
                        .size(40)
                        .text_color(theme.muted_foreground);
                    ui.heading(t!("svc-empty-title"));
                    ui.text(t!("svc-empty-hint")).muted().text_sm();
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
                let selected = self.service_selected;
                // Cloned so the card closures below borrow only locals, like
                // the rest of this block.
                let usage = self.cache_usage.clone();
                // Measured last frame: how far the delete button starts from
                // the card's content right edge. The refresh button uses it as
                // its slot width so both start on the same x.
                let delete_rail = self.delete_rail;
                let mut measured_rail: Option<f32> = None;
                let mut toggles: Vec<bool> = rows.iter().map(|row| row.auto_mount).collect();
                let mut action: Option<(usize, RowAction)> = None;
                let mut card_clicked: Option<usize> = None;
                let mut card_double_clicked: Option<usize> = None;

                ui.scroll().w_fill().h_fill().children(|ui| {
                    ui.grid(320).w_fill().gap(16).children(|ui| {
                        for (i, service) in rows.iter().enumerate() {
                            // Three card states stay distinguishable: a failed
                            // service gets a tinted danger border, the selected
                            // one an accent border plus an inset ring, and hover
                            // only darkens the border and lifts the shadow.
                            let selected_here = selected == Some(i);
                            let border = if service.failed() {
                                failed_border(&theme)
                            } else if selected_here {
                                theme.accent
                            } else {
                                theme.border
                            };
                            let style = Style::column()
                                .w_fill()
                                .p(20)
                                .gap(12)
                                .bg(theme.surface)
                                .border(1, border)
                                .rounded(theme.radius_lg)
                                .shadow(6, 2, theme.shadow);
                            let style = if selected_here {
                                style.ring(1, theme.accent)
                            } else {
                                style
                            };
                            let ((), card) = ui
                                .container(style)
                                .hover(move |style| {
                                    let border = if selected_here {
                                        theme.accent
                                    } else {
                                        theme.border_strong
                                    };
                                    style.border(1, border).shadow(12, 4, theme.shadow)
                                })
                                .active(move |style| style.shadow(3, 1, theme.shadow))
                                .children_with_response(|ui| {
                                    // Head: brand icon, service name, the staged
                                    // size, then the state. The size pill is
                                    // drawn at every value, zero included, so
                                    // cards in one grid row keep one height.
                                    ui.row().w_fill().items_center().gap(8).children(|ui| {
                                        ui.icon(IconName::Cloud).size(24).text_color(theme.accent);
                                        ui.text(&service.name)
                                            .text_size(theme.font_size_heading)
                                            .font_semibold()
                                            .truncate()
                                            .w_fill();
                                        let cache =
                                            usage.get(&service.id).copied().unwrap_or_default();
                                        let size = format_bytes(cache.bytes);
                                        let hint = t!(
                                            "svc-cache-tooltip",
                                            size = &size,
                                            files = cache.files
                                        )
                                        .to_string();
                                        cache_pill(ui, &size, &hint);
                                        let (tone, icon) = service.badge();
                                        badge(
                                            ui,
                                            tone,
                                            icon,
                                            &service.badge_label(),
                                            Some(&service.label()),
                                        );
                                    });
                                    // Body: two key/value lines instead of a
                                    // fixed-height scroll box, so the card keeps
                                    // one shape whatever the address length.
                                    ui.column().w_fill().gap(2).children(|ui| {
                                        kv(ui, t!("svc-card-drive"), &service.drive, true);
                                        kv(ui, t!("svc-card-url"), &service.url, true);
                                    });
                                    // Foot: the automatic-mount switch on the
                                    // left, the cache refresh on the right.
                                    // Refresh deliberately stays away from Mount:
                                    // one drops cached listings, the other
                                    // connects the drive. Its left edge is pinned
                                    // to the delete button's below, using the
                                    // distance measured last frame; the row keeps
                                    // the small-control height whether or not
                                    // refresh is drawn, so a mounted card is
                                    // exactly as tall as an unmounted one.
                                    let ((), foot) = ui
                                        .row()
                                        .w_fill()
                                        .h(theme.control_height_sm)
                                        .items_center()
                                        .gap(8)
                                        .children_with_response(|ui| {
                                            ui.switch(&mut toggles[i], t!("svc-auto-mount"))
                                                .disabled(!winfsp_available)
                                                .tooltip(if winfsp_available {
                                                    t!("svc-auto-mount-tooltip")
                                                } else {
                                                    t!("svc-winfsp-unavailable-tooltip")
                                                });
                                            ui.spacer();
                                            // Only a mounted drive has a cache to
                                            // drop; an unmounted one starts empty.
                                            if matches!(service.mount, ServiceStatus::Mounted) {
                                                match delete_rail {
                                                    Some(width) => {
                                                        // A slot exactly as wide
                                                        // as the gap between the
                                                        // content edge and the
                                                        // delete button puts the
                                                        // refresh button on the
                                                        // same x, left-aligned
                                                        // inside it.
                                                        ui.container(Style::row().w(width))
                                                            .children(|ui| {
                                                                refresh_button(ui, i, &mut action);
                                                            });
                                                    }
                                                    None => refresh_button(ui, i, &mut action),
                                                }
                                            }
                                        });
                                    // One frame of layout is all the measurement
                                    // needs: the foot row spans the content
                                    // width, so its right edge is the content
                                    // edge the delete button is measured from.
                                    let foot_right = foot.rect().x + foot.rect().w;
                                    // The four actions wrap instead of clipping
                                    // at the card edge. Delete keeps its place in
                                    // the flow, and its left edge is measured
                                    // here so the refresh button above can start
                                    // on the same x.
                                    ui.flow().w_fill().gap(6).children(|ui| {
                                        if ui
                                            .button(t!("svc-configure"))
                                            .outline()
                                            .small()
                                            .icon(IconName::Gear)
                                            .tooltip(t!("svc-configure-tooltip"))
                                            .clicked()
                                        {
                                            action = Some((i, RowAction::Edit));
                                        }
                                        if ui
                                            .button(t!("svc-browse"))
                                            .outline()
                                            .small()
                                            .icon(IconName::Folder)
                                            .tooltip(t!("svc-browse-tooltip"))
                                            .clicked()
                                        {
                                            action = Some((i, RowAction::Browse));
                                        }
                                        // While a mount or unmount is in flight the
                                        // same button keeps the job and shows a
                                        // spinner: `.loading(true)` swaps the icon
                                        // for it and ignores clicks, so the same
                                        // operation cannot be queued twice.
                                        if matches!(
                                            service.mount,
                                            ServiceStatus::Mounted | ServiceStatus::Starting
                                        ) || service.unmounting()
                                        {
                                            if ui
                                                .button(t!("svc-unmount"))
                                                .outline()
                                                .small()
                                                .icon(IconName::Unlink)
                                                .loading(service.unmounting())
                                                .tooltip(t!("svc-unmount-tooltip"))
                                                .clicked()
                                            {
                                                action = Some((i, RowAction::Unmount));
                                            }
                                        } else if ui
                                            .button(t!("svc-mount"))
                                            .outline()
                                            .small()
                                            .icon(IconName::Link)
                                            .disabled(!winfsp_available)
                                            .loading(service.mounting())
                                            .tooltip(if winfsp_available {
                                                t!("svc-mount-tooltip")
                                            } else {
                                                t!("svc-mount-no-winfsp-tooltip")
                                            })
                                            .clicked()
                                        {
                                            action = Some((i, RowAction::Mount));
                                        }
                                        // Same outlined look as its neighbours:
                                        // a borderless ghost button reads as plain
                                        // text next to three bordered ones.
                                        let delete = ui
                                            .button(t!("svc-delete"))
                                            .outline()
                                            .small()
                                            .icon(IconName::Trash)
                                            .tooltip(t!("svc-delete-tooltip"))
                                            .response();
                                        // The distance from the content edge to
                                        // this button's left edge is the slot the
                                        // refresh button needs to start here.
                                        // Both rects are last frame's, so the two
                                        // numbers describe the same layout.
                                        if measured_rail.is_none()
                                            && foot_right > 0.0
                                            && delete.rect().w > 0.0
                                        {
                                            measured_rail = Some(foot_right - delete.rect().x);
                                        }
                                        if delete.clicked() {
                                            action = Some((i, RowAction::Delete));
                                        }
                                    });
                                });
                            // A click on an inner button belongs to that button.
                            // A double click asks for the mounted folder, while
                            // a single click only selects the card.
                            if card.double_clicked() && action.is_none() {
                                card_double_clicked = Some(i);
                            } else if card.clicked() && action.is_none() {
                                card_clicked = Some(i);
                            }
                        }
                    });
                });
                // Keep the measurement for the next frame: the refresh slot has
                // no width until the delete buttons have been laid out once.
                if let Some(rail) = measured_rail {
                    self.delete_rail = Some(rail);
                }
                if let Some(index) = card_double_clicked {
                    action = Some((index, RowAction::OpenFolder));
                } else if let Some(index) = card_clicked {
                    self.service_selected = Some(index);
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
                                if toggles[i] {
                                    // Enabling will make the supervisor mount
                                    // this service. Track the outcome so the
                                    // status bar reports it even if the scan
                                    // never sees the Starting state. A service
                                    // that already has a status file is left
                                    // alone: that is a previous result, not
                                    // the outcome of this toggle.
                                    if !self.mount_states.contains_key(&service.id) {
                                        self.mount_result_intents.insert(service.id.clone());
                                    }
                                } else {
                                    self.reachability.remove(&service.id);
                                    self.probing.remove(&service.id);
                                    self.mount_result_intents.remove(&service.id);
                                }
                            }
                            Err(error) => {
                                let _ = self.config.set_auto_mount(&service.id, was_auto);
                                let error = error.to_string();
                                Self::log_ui_error("auto-mount-save", &error);
                                self.status =
                                    t!("status-auto-mount-save-failed", error = &error).to_string();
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
                        RowAction::OpenFolder => self.open_mounted_directory(&id),
                        RowAction::Edit => self.edit_service(&id),
                        RowAction::Mount => self.mount_service(&id),
                        RowAction::Refresh => self.refresh_cache(&id),
                        RowAction::Unmount => {
                            if let Err(error) = self.unmount_service(&id) {
                                Self::log_ui_error("unmount", &error);
                                self.status =
                                    t!("status-unmount-failed", error = &error).to_string();
                            }
                        }
                        RowAction::Delete => {
                            self.pending_delete_profile = Some(id);
                            // The dialog states how much goes with the service,
                            // so read the size now instead of up to a tick late.
                            self.scan_cache_usage();
                        }
                    }
                }
            }

            // Status bar: counts and scan time on the left, the latest message
            // on the right. The message wraps instead of being clipped, so a
            // long mount error stays readable and the bar grows to fit it.
            ui.separator();
            ui.row().w_fill().items_center().gap(12).children(|ui| {
                ui.text(t!(
                    "status-footer",
                    count = rows.len(),
                    mounted = mounted,
                    scan = &last_scan
                ))
                .muted()
                .text_sm();
                ui.text(&self.status)
                    .muted()
                    .text_sm()
                    .w_fill()
                    .text_align(Align::End)
                    .tooltip(&self.status);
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
                            let error = error.to_string();
                            Self::log_ui_error("autostart-save", &error);
                            self.status =
                                t!("status-autostart-save-failed", error = &error).to_string();
                        }
                    }
                }
                Err(error) => {
                    Self::log_ui_error("autostart", &error);
                    self.status = t!("status-autostart-failed", error = &error).to_string()
                }
            }
        }
    }

    /// Persist an immediate change to the global spool cleanup policy.
    fn persist_cache_policy(&mut self) {
        if let Err(error) = config::save(&self.config) {
            let error = error.to_string();
            Self::log_ui_error("cache-policy-save", &error);
            self.status = t!("status-save-failed", error = &error).to_string();
        }
    }

    /// Configuration form: a single scrollable card with a two-column field
    /// grid, a divider, and one action row (Advanced on the left; Cancel and
    /// Save on the right).
    fn edit_view(&mut self, ui: &mut Ui<'_>) {
        let theme = ui.theme();
        ui.column().fill().p(24).gap(16).children(|ui| {
            ui.text(if self.profile_index == usize::MAX {
                t!("form-title-add")
            } else {
                t!("form-title-edit")
            })
            .text_size(theme.font_size_title)
            .font_semibold();

            ui.scroll()
                .w_fill()
                .h_fill()
                .scrollbar(Scrollbar::Scroll)
                .scrollbar_gutter()
                .children(|ui| {
                    ui.container(
                        Style::column()
                            .w_fill()
                            .max_w(720)
                            .p(24)
                            .gap(16)
                            .bg(theme.surface)
                            .border(1, theme.border)
                            .rounded(theme.radius_lg)
                            .shadow(6, 2, theme.shadow),
                    )
                    .children(|ui| {
                        ui.text(t!("form-hint")).muted().text_sm();

                        // A fixed two-column grid keeps the pairs stable as optional
                        // credential fields appear and disappear with the auth kind.
                        ui.grid_cols(2).w_fill().gap(16).children(|ui| {
                            ui.field(t!("form-field-url")).children(|ui| {
                                let submitted = ui
                                    .text_input(&mut self.form.url)
                                    .placeholder("https://dav.example.com/")
                                    .w_fill()
                                    .submitted();
                                if submitted {
                                    self.submit_save();
                                }
                            });

                            ui.field(t!("form-field-auth")).children(|ui| {
                                ui.select(&mut self.form.auth, &AuthKind::all()).w_fill();
                            });

                            ui.field(t!("form-field-vendor")).children(|ui| {
                                ui.select(&mut self.form.vendor, &WebDavVendor::all())
                                    .w_fill();
                            });

                            ui.field(t!("form-field-name")).children(|ui| {
                                ui.text_input(&mut self.form.name)
                                    .placeholder(t!("form-placeholder-name"))
                                    .w_fill();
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
                                // Keep the two-column grid balanced when only one
                                // credential field is present.
                                ui.container(Style::column().w_fill()).children(|_| {});
                            }

                            ui.field(t!("form-field-drive")).children(|ui| {
                                let label = if self.form.drive.trim().is_empty() {
                                    t!("form-no-drive").to_string()
                                } else {
                                    self.form.drive.clone()
                                };
                                if ui
                                    .button(label)
                                    .outline()
                                    .w(170)
                                    .tooltip(t!("form-field-drive"))
                                    .clicked()
                                {
                                    ui.open_dialog(DRIVE_PICKER_KEY);
                                }
                            });

                            // The switch and the checkbox carry their own labels, so the
                            // field labels above them only name the row.
                            ui.field(t!("form-field-security")).children(|ui| {
                                ui.checkbox(
                                    &mut self.form.accept_invalid_certs,
                                    t!("form-checkbox-invalid-certs"),
                                );
                            });
                        });

                        // Cache mode, custom headers and the global cleanup
                        // policy live in the tabbed advanced drawer, opened
                        // from the action row below.
                        ui.text(t!(
                            "form-hint-cache-mode-current",
                            mode = self.form.cache_mode.label()
                        ))
                        .muted()
                        .text_sm();
                        let cache_hint = match self.form.cache_mode {
                            CacheMode::Off => t!("form-hint-cache-off").to_string(),
                            CacheMode::Minimal => t!("form-hint-cache-minimal").to_string(),
                            CacheMode::Writes => t!("form-hint-cache-writes").to_string(),
                            CacheMode::Full => t!("form-hint-cache-full").to_string(),
                        };
                        ui.text(cache_hint).muted().text_sm();
                        ui.text(t!("form-hint-auto-mount")).muted().text_sm();

                        ui.separator();

                        // Action row: Advanced sits on the left; Cancel and
                        // Save stay together on the right.
                        ui.row()
                            .w_fill()
                            .gap(8)
                            .items_center()
                            .justify_between()
                            .children(|ui| {
                                if ui
                                    .button(t!("form-advanced-settings"))
                                    .outline()
                                    .w(120)
                                    .tooltip(t!("form-advanced-settings-tooltip"))
                                    .clicked()
                                {
                                    ui.open_dialog(ADVANCED_SETTINGS_KEY);
                                }
                                ui.row().gap(8).items_center().children(|ui| {
                                    if ui
                                        .button(t!("common-cancel"))
                                        .outline()
                                        .w(120)
                                        .tooltip(t!("dlg-cancel-edit-tooltip"))
                                        .clicked()
                                    {
                                        self.back_to_services();
                                    }
                                    if ui
                                        .button(t!("common-save"))
                                        .primary()
                                        .w(120)
                                        .tooltip(t!("dlg-save-tooltip"))
                                        .clicked()
                                    {
                                        self.submit_save();
                                    }
                                });
                            });

                        if self.status != t!("status-ready").to_string()
                            && self.status != t!("status-disconnected").to_string()
                        {
                            ui.text(&self.status)
                                .muted()
                                .text_sm()
                                .tooltip(&self.status);
                        }
                    });
                    ui.text(t!("form-url-hint")).muted().text_sm();
                });
        });

        // Single-choice drive picker in a bottom drawer: a compact letter
        // grid replaces the tall select popup that covered the form.
        let _ = ui
            .drawer(DRIVE_PICKER_KEY)
            .title(t!("form-field-drive"))
            .w(420)
            .children(|ui| {
                let has_choice = self
                    .drive_choices
                    .iter()
                    .any(|drive| !drive.trim().is_empty());
                if !has_choice {
                    ui.text(t!("form-no-drive")).muted();
                } else {
                    ui.grid_cols(6).w_fill().gap(8).children(|ui| {
                        for (index, drive) in self.drive_choices.iter().enumerate() {
                            if drive.trim().is_empty() {
                                continue;
                            }
                            let button = ui.button(drive.clone()).w_fill();
                            let button = if index == self.drive_choice_index {
                                button.primary()
                            } else {
                                button.outline()
                            };
                            if button.clicked() {
                                self.drive_choice_index = index;
                                self.form.drive = drive.clone();
                                ui.close_dialog(DRIVE_PICKER_KEY);
                            }
                        }
                    });
                }
                ui.separator();
                ui.field(t!("form-field-auto-mount")).children(|ui| {
                    ui.switch(&mut self.form.auto_mount, "")
                        .tooltip(t!("form-switch-auto-mount-tooltip"));
                });
                ui.text(t!("form-hint-auto-mount")).muted().text_sm();
            });

        // Advanced settings drawer: a tab bar splits the three feature areas
        // so each has room without lengthening the configuration form.
        let _ = ui
            .drawer(ADVANCED_SETTINGS_KEY)
            .title(t!("form-advanced-settings"))
            .w(680)
            .children(|ui| {
                let tabs = [
                    (AdvancedTab::Cache, t!("advanced-tab-cache").to_string()),
                    (AdvancedTab::Headers, t!("advanced-tab-headers").to_string()),
                    (AdvancedTab::Cleanup, t!("advanced-tab-cleanup").to_string()),
                ];
                let _ = ui.tabs(&mut self.advanced_tab, &tabs).line();

                match self.advanced_tab {
                    AdvancedTab::Cache => {
                        ui.field(t!("form-field-cache-mode")).children(|ui| {
                            ui.select(&mut self.form.cache_mode, &CacheMode::choices())
                                .w_fill();
                        });
                        let cache_hint = match self.form.cache_mode {
                            CacheMode::Off => t!("form-hint-cache-off").to_string(),
                            CacheMode::Minimal => t!("form-hint-cache-minimal").to_string(),
                            CacheMode::Writes => t!("form-hint-cache-writes").to_string(),
                            CacheMode::Full => t!("form-hint-cache-full").to_string(),
                        };
                        ui.text(cache_hint).muted().text_sm();
                        // What this service already holds, so the choice above is not
                        // made blind. A service that is not saved yet has no directory
                        // and therefore no line.
                        if let Some(usage) = self
                            .cache_usage
                            .get(&self.form.id)
                            .filter(|usage| usage.files > 0)
                        {
                            ui.text(t!(
                                "form-hint-cache-usage",
                                size = format_bytes(usage.bytes),
                                files = usage.files
                            ))
                            .muted()
                            .text_sm();
                        }
                        if let Some(wanted) = self.form.pending_cache_mode {
                            ui.text(t!("form-hint-cache-pending", mode = wanted.label()))
                                .muted()
                                .text_sm();
                        }
                    }
                    AdvancedTab::Headers => {
                        ui.field(t!("form-field-headers")).children(|ui| {
                            ui.textarea(&mut self.form.headers)
                                .placeholder("X-Custom: value");
                        });
                    }
                    AdvancedTab::Cleanup => {
                        ui.text(t!("form-cache-policy-title")).text_sm();
                        ui.text(t!("form-cache-policy-age")).text_sm();
                        ui.row().w_fill().gap(8).children(|ui| {
                            for (index, (key, _)) in CACHE_AGE_CHOICES.iter().enumerate() {
                                let button = ui.button(t!(*key).to_string()).w_fill();
                                let button = if index == self.cache_age_choice {
                                    button.primary()
                                } else {
                                    button.outline()
                                };
                                if button.clicked() {
                                    self.cache_age_choice = index;
                                    self.config.cache_max_age_secs = CACHE_AGE_CHOICES[index].1;
                                    self.persist_cache_policy();
                                }
                            }
                        });

                        ui.text(t!("form-cache-policy-size")).text_sm();
                        ui.row().w_fill().gap(8).children(|ui| {
                            for (index, (key, _)) in CACHE_SIZE_CHOICES.iter().enumerate() {
                                let button = ui.button(t!(*key).to_string()).w_fill();
                                let button = if index == self.cache_size_choice {
                                    button.primary()
                                } else {
                                    button.outline()
                                };
                                if button.clicked() {
                                    self.cache_size_choice = index;
                                    self.config.cache_max_size_mib = CACHE_SIZE_CHOICES[index].1;
                                    self.persist_cache_policy();
                                }
                            }
                        });

                        ui.text(t!("form-cache-policy-poll")).text_sm();
                        ui.row().w_fill().gap(8).children(|ui| {
                            for (index, (key, _)) in CACHE_POLL_CHOICES.iter().enumerate() {
                                let button = ui.button(t!(*key).to_string()).w_fill();
                                let button = if index == self.cache_poll_choice {
                                    button.primary()
                                } else {
                                    button.outline()
                                };
                                if button.clicked() {
                                    self.cache_poll_choice = index;
                                    self.config.cache_poll_interval_secs =
                                        CACHE_POLL_CHOICES[index].1;
                                    self.persist_cache_policy();
                                }
                            }
                        });

                        ui.text(t!("form-hint-cache-policy")).muted().text_sm();
                    }
                }
            });
    }

    fn browser_view(&mut self, ui: &mut Ui<'_>) {
        let browser_title = self
            .browser_profile_id
            .as_deref()
            .and_then(|id| self.config.find_by_id(id))
            .map(|profile| profile.display_name().to_owned())
            .unwrap_or_else(|| t!("browse-title-fallback").to_string());
        let theme = ui.theme();
        ui.column().fill().p(24).gap(16).children(|ui| {
            // Toolbar: navigation on the left, the filter and the actions that
            // change the folder on the right.
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui
                    .button(t!("browse-services"))
                    .outline()
                    .tooltip(t!("browse-services-tooltip"))
                    .clicked()
                {
                    self.back_to_services();
                }
                if ui
                    .button(t!("browse-back"))
                    .outline()
                    .icon_only()
                    .icon(IconName::ChevronLeft)
                    .disabled(self.history.is_empty())
                    .tooltip(t!("browse-back-tooltip"))
                    .clicked()
                {
                    self.go_back();
                }
                if ui
                    .button(t!("browse-up"))
                    .outline()
                    .icon_only()
                    .icon(IconName::ArrowUp)
                    .disabled(self.path == "/")
                    .tooltip(t!("browse-up-tooltip"))
                    .clicked()
                {
                    self.go_up();
                }
                if ui
                    .button(t!("menu-refresh"))
                    .icon(IconName::Refresh)
                    .icon_only()
                    .outline()
                    .tooltip(t!("browse-refresh-tooltip"))
                    .clicked()
                {
                    self.refresh();
                }
                ui.spacer();
                ui.text_input(&mut self.filter)
                    .icon(IconName::Search)
                    .placeholder(t!("browse-filter-placeholder"))
                    .w(220);
                if ui
                    .button(t!("browse-upload"))
                    .icon(IconName::Upload)
                    .outline()
                    .tooltip(t!("browse-upload-tooltip"))
                    .clicked()
                {
                    self.want_upload = true;
                }
                if ui
                    .button(t!("browse-upload-folder"))
                    .icon(IconName::Folder)
                    .outline()
                    .tooltip(t!("browse-upload-folder-tooltip"))
                    .clicked()
                {
                    self.want_upload_folder = true;
                }
                if ui
                    .button(t!("browse-new-folder"))
                    .icon(IconName::FolderPlus)
                    .primary()
                    .tooltip(t!("browse-new-folder-tooltip"))
                    .clicked()
                {
                    self.open_new_folder();
                }
            });

            // Where we are: the service name, then the path in a mono face so
            // segments line up with the names in the table below.
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                ui.text(&browser_title).text_sm().muted().truncate();
                ui.text(&self.path).mono().text_sm().truncate();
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
                TableColumn::new(&col_name).sortable().resizable(),
                TableColumn::new(&col_type).w(96).resizable(),
                TableColumn::new(&col_size)
                    .w(100)
                    .align(Align::End)
                    .resizable(),
                TableColumn::new(&col_modified).w(180).resizable(),
            ];
            // Fold the filter once, not once per row: the previous closure
            // called `self.filter.to_lowercase()` on every item, allocating a
            // fresh string N times per frame while the user typed.
            let filter_lower = self.filter.to_lowercase();
            let visible: Vec<usize> = (0..self.items.len())
                .filter(|&i| {
                    filter_lower.is_empty()
                        || self.items[i].name.to_lowercase().contains(&filter_lower)
                })
                .collect();
            // Borrow the row data separately: `column_widths` already holds a
            // mutable borrow of another field for the whole table lifetime.
            let items = &self.items;
            // The table closure borrows `self` only through these locals, so
            // the mutable time cache does not clash with the immutable items.
            let time_cache = &mut self.time_display_cache;
            let chinese_time = cpui::i18n::language().as_deref() == Some("zh-CN");

            let table = ui
                .table(&columns, visible.len())
                .h_fill()
                .selected(&mut self.selected)
                .sort(&mut self.sort)
                .column_widths(&mut self.browser_column_widths)
                .show(|row, i| {
                    let item = &items[visible[i]];
                    row.cell(|ui| {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.icon(if item.is_dir {
                                IconName::Folder
                            } else {
                                IconName::File
                            })
                            .text_color(if item.is_dir {
                                theme.accent
                            } else {
                                theme.muted_foreground
                            });
                            ui.text(&item.name).truncate().w_fill();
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
                    let modified = item.modified.as_deref().unwrap_or("");
                    let modified = if chinese_time {
                        format_time_cached(time_cache, modified)
                    } else {
                        modified.to_owned()
                    };
                    row.text(if modified.is_empty() {
                        "—".to_owned()
                    } else {
                        modified
                    })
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

            // Status bar: fixed-position controls and counters come first, and
            // the variable-length message takes the remaining width with
            // ellipsis truncation so a changing file name never shifts anything.
            ui.separator();
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                if self.download_cancel.is_some()
                    && ui.button(t!("action-cancel-download")).clicked()
                {
                    self.cancel_download();
                }
                if self.upload_cancel.is_some() && ui.button(t!("action-cancel-upload")).clicked() {
                    self.cancel_upload();
                }
                if let Some((files, dirs)) = self.download_tree_counts {
                    ui.text(t!("status-download-tree", files = files, dirs = dirs))
                        .muted()
                        .text_sm();
                }
                if let Some((files, dirs)) = self.upload_tree_counts {
                    ui.text(t!("status-upload-tree", files = files, dirs = dirs))
                        .muted()
                        .text_sm();
                }
                if let Some((done, total)) = self.progress {
                    let fraction = if total == 0 {
                        0.0
                    } else {
                        done as f64 / total as f64
                    };
                    ui.progress(fraction.clamp(0.0, 1.0)).w(160);
                    ui.text(format_args!(
                        "{} / {}",
                        format_bytes(done),
                        format_bytes(total)
                    ))
                    .muted()
                    .text_sm();
                }
                match &self.busy {
                    Some(busy) => ui.text(busy).text_sm().truncate().w_fill(),
                    None => ui.text(&self.status).muted().text_sm().truncate().w_fill(),
                };
            });
        });
    }

    fn dialogs(&mut self, ui: &mut Ui<'_>) {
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

        // Compose the update-status lines before entering the dialog closure,
        // which captures these owned strings rather than borrowing `self`.
        let status_line = match &self.update_status {
            crate::update::UpdateStatus::NotChecked => t!("about-status-not-checked").to_string(),
            crate::update::UpdateStatus::Checking => t!("about-status-checking").to_string(),
            crate::update::UpdateStatus::UpToDate { .. } => {
                t!("about-status-up-to-date").to_string()
            }
            crate::update::UpdateStatus::Available { .. } => {
                t!("about-status-available").to_string()
            }
            crate::update::UpdateStatus::Skipped { .. } => t!("about-status-skipped").to_string(),
            crate::update::UpdateStatus::Failed { .. } => t!("about-status-failed").to_string(),
        };
        let latest_line = self.update_status.latest_tag().map(|tag| {
            t!(
                "about-latest-version",
                version = &crate::update::version::display(tag)
            )
            .to_string()
        });
        let checked_line = self.update_status.checked_at().map(|at| {
            let ago = t!("status-scan-seconds-ago", seconds = at.elapsed().as_secs()).to_string();
            t!("about-last-checked", time = &ago).to_string()
        });
        // Interaction facts are read before the closure; clicks are recorded
        // into local flags and applied to `self` after the closure ends.
        let update_checking = matches!(self.update_status, crate::update::UpdateStatus::Checking);
        let ignore_tag = if self.update_status.is_available() {
            self.update_status.latest_tag().map(str::to_owned)
        } else {
            None
        };
        let can_unignore = matches!(
            self.update_status,
            crate::update::UpdateStatus::Skipped { .. }
        );
        let mut auto_check = self.config.update_enabled;
        let mut proxy = self.config.accel_proxy;
        let mut proxy_custom = self.config.accel_proxy_custom.clone();
        let winfsp_installed = self.winfsp_available;
        let winfsp_installing = self.winfsp_installing;
        let proxy_options = [
            (ProxyPreset::Direct, t!("about-proxy-direct").to_string()),
            (ProxyPreset::GhProxyCom, "gh-proxy.com".to_owned()),
            (ProxyPreset::GhProxyOrg, "gh-proxy.org".to_owned()),
            (ProxyPreset::GhfastTop, "ghfast.top".to_owned()),
            (ProxyPreset::Custom, t!("about-proxy-custom").to_string()),
        ];
        let mut want_check_now = false;
        let mut want_ignore: Option<String> = None;
        let mut want_unignore = false;
        let mut want_winfsp_install = false;
        let mut want_winfsp_page = false;
        let mut want_winfsp_local = false;

        ui.dialog("about").children(|ui| {
            // The title and the close button share one row at the top right,
            // replacing both the built-in modal header and the footer button.
            ui.row().w_fill().items_center().children(|ui| {
                ui.heading("RustWebDavClient").w_fill();
                let close = t!("common-close").to_string();
                if ui
                    .button(&close)
                    .icon(IconName::Close)
                    .ghost()
                    .small()
                    .icon_only()
                    .tooltip(&close)
                    .clicked()
                {
                    ui.close_dialog("about");
                }
            });

            // Section 1: version and updates. Version, latest release, status
            // and last check share lines so the dialog stays compact.
            ui.text(t!("about-section-update"))
                .font_semibold()
                .text_sm();
            let accent = ui.theme().accent;
            if ui
                .rich_text::<bool>(|t| {
                    t.text(t!("dlg-about-description"));
                    t.text("\n");
                    t.bold(t!("dlg-about-version", version = APP_VERSION))
                        .text_color(accent);
                    if let Some(latest) = &latest_line {
                        t.text("  ·  ");
                        t.bold(latest).text_color(accent);
                    }
                    t.text("\n");
                    t.text(&status_line);
                    if let Some(checked) = &checked_line {
                        t.text("  ·  ");
                        t.text(checked);
                    }
                    t.text("\n");
                    t.link(t!("dlg-about-release-link"), true);
                })
                .clicked_key()
                .is_some()
            {
                open_releases_page();
            }

            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.switch(&mut auto_check, t!("about-auto-check"));
                ui.row().gap(8).children(|ui| {
                    if ui
                        .button(t!("about-check-now"))
                        .disabled(update_checking)
                        .clicked()
                    {
                        want_check_now = true;
                    }
                    if let Some(tag) = &ignore_tag
                        && ui.button(t!("about-ignore-version")).clicked()
                    {
                        want_ignore = Some(tag.clone());
                    }
                    if can_unignore && ui.button(t!("about-unignore-version")).clicked() {
                        want_unignore = true;
                    }
                });
            });

            ui.separator();

            // Section 2: URL-prefix accelerator shared by the update check and
            // the WinFsp download. The selector takes a fixed, compact width.
            ui.text(t!("about-section-proxy")).font_semibold().text_sm();
            ui.select(&mut proxy, &proxy_options)
                .w(240)
                .tooltip(t!("about-proxy-tooltip"));
            if proxy == ProxyPreset::Custom {
                ui.text_input(&mut proxy_custom)
                    .placeholder(t!("about-proxy-custom-placeholder"))
                    .w(240);
            }
            ui.text(t!("about-proxy-hint")).muted().text_sm();

            ui.separator();

            // Section 3: WinFsp download and install. A solid status badge
            // sits right next to the heading and the three actions use their
            // natural width so the row stays short.
            ui.row().w_fill().items_center().gap(8).children(|ui| {
                ui.text(t!("about-section-winfsp"))
                    .font_semibold()
                    .text_sm();
                if winfsp_installing {
                    solid_badge(
                        ui,
                        BadgeTone::Info,
                        IconName::Loader,
                        t!("about-winfsp-installing-badge"),
                    );
                } else if winfsp_installed {
                    solid_badge(
                        ui,
                        BadgeTone::Success,
                        IconName::Check,
                        t!("about-winfsp-installed"),
                    );
                } else {
                    solid_badge(
                        ui,
                        BadgeTone::Danger,
                        IconName::Error,
                        t!("about-winfsp-missing"),
                    );
                }
            });
            ui.row().w_fill().gap(8).children(|ui| {
                if ui
                    .button(t!("about-winfsp-install"))
                    .primary()
                    .disabled(winfsp_installing || winfsp_installed)
                    .clicked()
                {
                    want_winfsp_install = true;
                }
                if ui
                    .button(t!("about-winfsp-official-page"))
                    .outline()
                    .clicked()
                {
                    want_winfsp_page = true;
                }
                if ui
                    .button(t!("about-winfsp-local"))
                    .outline()
                    .disabled(winfsp_installing || winfsp_installed)
                    .clicked()
                {
                    want_winfsp_local = true;
                }
            });
        });

        // Apply flags collected inside the dialog closure.
        if auto_check != self.config.update_enabled {
            self.config.update_enabled = auto_check;
            if let Err(error) = config::save(&self.config) {
                crate::diag::log_json(
                    "update-switch-error",
                    None,
                    &format!("UPDATE switch save failed: {error}"),
                );
            }
        }
        if proxy != self.config.accel_proxy || proxy_custom != self.config.accel_proxy_custom {
            self.config.accel_proxy = proxy;
            self.config.accel_proxy_custom = proxy_custom;
            if let Err(error) = config::save(&self.config) {
                Self::log_ui_error("proxy-save", &error.to_string());
                self.status =
                    t!("status-preferences-save-failed", error = &error.to_string()).to_string();
            }
        }
        if want_check_now {
            self.start_update_check();
        }
        if let Some(tag) = want_ignore {
            self.set_ignored_update(&tag);
        }
        if want_unignore {
            self.set_ignored_update("");
        }
        if want_winfsp_install {
            self.start_winfsp_install();
        }
        if want_winfsp_page {
            open_winfsp_page();
        }
        if want_winfsp_local {
            self.want_install_local = true;
        }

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
                    // The exact weight of the loss, when there is anything to
                    // lose. The card already says it; here it answers "how
                    // much", right before the click that cannot be undone.
                    if let Some(usage) = self.cache_usage.get(&id).filter(|usage| usage.files > 0) {
                        ui.text(t!(
                            "dlg-delete-service-cache",
                            size = format_bytes(usage.bytes),
                            files = usage.files
                        ))
                        .muted()
                        .text_sm();
                    }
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

        if let Some(switch) = self.pending_cache_switch {
            let body = t!(
                "dlg-cache-switch-body",
                mode = switch.to.label(),
                count = switch.pending
            )
            .to_string();
            ui.open_dialog("cache_switch");
            ui.dialog("cache_switch")
                .title(t!("dlg-cache-switch-title"))
                .children(|ui| {
                    ui.text(&body);
                    ui.text(t!("dlg-cache-switch-hint")).muted();
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui
                            .button(t!("dlg-cache-switch-wait"))
                            .outline()
                            .tooltip(t!("dlg-cache-switch-wait-tooltip"))
                            .clicked()
                        {
                            self.defer_cache_switch();
                            ui.close_dialog("cache_switch");
                        }
                        if ui
                            .button(t!("dlg-cache-switch-now"))
                            .primary()
                            .tooltip(t!("dlg-cache-switch-now-tooltip"))
                            .clicked()
                        {
                            self.apply_cache_switch();
                            ui.close_dialog("cache_switch");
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
            ui.open_dialog("delete");
            let confirmed = ui
                .alert_dialog("delete", t!("dlg-delete-file-title"))
                .description(t!("dlg-delete-file-body", name = &name))
                .cancel(t!("common-cancel"))
                .confirm(t!("common-delete"))
                .danger()
                .confirmed();
            if ui.dialog_dismissed("delete") {
                self.pending_delete = None;
            }
            if confirmed {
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
        if self.want_install_local {
            ui.show_file_dialog(
                "winfsp-msi",
                FileDialog::open_file().filter("MSI", &["msi"]),
            );
            self.want_install_local = false;
        }
        if let Some([path]) = ui.file_dialog_result("winfsp-msi") {
            let path = path.clone();
            self.start_winfsp_install_local(path);
        }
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
        if self.want_upload_folder {
            ui.show_file_dialog("upload_folder", FileDialog::open_folder());
            self.want_upload_folder = false;
        }
        if let Some(paths) = ui.file_dialog_result("upload_folder") {
            let paths = paths.to_vec();
            if !paths.is_empty() {
                self.start_upload(paths);
            }
        }

        if let Some(index) = self.download_target {
            let dialog = match self.items.get(index) {
                Some(item) if item.is_dir => FileDialog::open_folder(),
                Some(item) => FileDialog::save_file().file_name(item.name.clone()),
                None => FileDialog::save_file().file_name("download.bin"),
            };
            ui.show_file_dialog("download", dialog);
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
            // The skin comes from `ui::theme` through `Options::themes`; it is
            // not overridden here, so light and dark stay one definition.
            self.worker = Some(Worker::new(ui.waker()));
            // The system notification client needs the event-loop waker, so it
            // is created here on the first frame. A failure is logged once and
            // simply leaves the update notice undelivered.
            match Notifications::new("RustWebDavClient", ui.waker()) {
                Ok(notifications) => self.notifications = Some(notifications),
                Err(error) => {
                    crate::diag::log_json(
                        "notify-init-error",
                        None,
                        &format!("UPDATE notifications unavailable: {error}"),
                    );
                }
            }
            self.poll_mounts();
            self.gui_notices.extend(crate::gui_notice::drain());
            self.ensure_supervisor();
            self.refresh_probes();
            // One-shot update check. Failures stay in the log; the user is
            // never interrupted by a network problem on startup. A user who
            // turned the check off gets no request at all.
            if self.config.update_enabled {
                self.start_update_check();
            }
        } else {
            self.poll_mounts_if_due();
        }
        if self.refresh_requested {
            self.refresh_requested = false;
            // A refresh must not blanket-clear `failures`: poll_mounts() would
            // then re-announce a still-failing service as a brand-new failure,
            // replaying its old toast after an unrelated mount. poll_mounts()
            // already drops records only for services that genuinely recovered,
            // so the still-failing records stay put and suppress a replay.
            self.poll_mounts();
            self.refresh_probes();
        }
        self.handle_events();

        // A clicked system notification bring the window forward. `clicked`
        // must be polled every frame; its waker requests a frame on each click.
        if let Some(notifications) = &self.notifications
            && !notifications.clicked().is_empty()
        {
            ui.focus_window();
        }

        // Buttons read the pending record, and poll_mounts() has just refreshed
        // the states it is checked against, so this is the one place it can be
        // settled without lagging a frame.
        self.expire_pending(Instant::now());

        self.menu(ui);
        match self.view {
            View::Services => self.services_view(ui),
            View::Edit => self.edit_view(ui),
            View::Browser => self.browser_view(ui),
        }
        self.dialogs(ui);

        // Mount failures are announced as bottom-right toasts. The title and
        // body are the same pair the Windows system notification uses, so both
        // channels word one failure identically. Keying by service id keeps a
        // failing service's card distinct from another's: a retry re-arms the
        // same card, while different failures stack instead of overwriting.
        for (id, title, body) in std::mem::take(&mut self.mount_failure_toasts) {
            ui.toast(title)
                .warning()
                .description(body)
                .key(("mount-failure", id));
        }

        // Form validation errors use the same toast stack, keyed per slot so a
        // new rejection replaces the previous one instead of accumulating.
        for (index, (title, body)) in std::mem::take(&mut self.form_toasts)
            .into_iter()
            .enumerate()
        {
            ui.toast(title)
                .warning()
                .description(body)
                .key(("form-validation", index));
        }

        // Headless helpers leave notices here instead of pushing a Windows
        // notification while this window is open. Show each as a toast in the
        // same bottom-right stack; the key is unique so two events never
        // rewrite one another.
        for notice in std::mem::take(&mut self.gui_notices) {
            let toast = ui.toast(notice.title).description(notice.body);
            match notice.kind {
                MessageKind::Info => toast.primary(),
                MessageKind::Warning => toast.warning(),
                MessageKind::Error => toast.danger(),
            }
            .key(("gui-notice", notice.id));
        }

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

/// Encode `text` as a NUL-terminated UTF-16 string for Win32 wide APIs.
fn wide_terminated(text: &str) -> Vec<u16> {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    wide.push(0);
    wide
}

/// Open a URL in the default browser. A failure here is cosmetic, so it is
/// deliberately ignored.
fn open_url(url: &str) {
    let operation = wide_terminated("open");
    let url = wide_terminated(url);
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

fn open_releases_page() {
    open_url(RELEASES_URL);
}

fn open_winfsp_page() {
    open_url(crate::mount::winfsp_install::RELEASE_PAGE_URL);
}

/// Ask Explorer to show a folder. The caller only needs a best-effort open,
/// so a failure here is cosmetic and ignored.
fn explore_path(path: &str) {
    let operation = wide_terminated("explore");
    let wide = wide_terminated(path);
    unsafe {
        let _ = ShellExecuteW(
            None,
            PCWSTR(operation.as_ptr()),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Open the log folder in Explorer. The directory may not exist yet on a
/// fresh install, so create it first; a failure is cosmetic and ignored.
fn open_logs_folder() {
    let dir = crate::logging::logs_dir();
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    explore_path(&dir.to_string_lossy());
}

/// Format a raw `DAV:getlastmodified` value for the Chinese UI, caching by the
/// raw string. The browser is immediate-mode and repaints every frame, so a
/// plain `format_chinese_datetime` call would reparse the date and invoke two
/// Windows time APIs for each visible row on each frame. With this cache the
/// conversion happens once per distinct raw value per language; a repeated
/// row is a hash lookup and a clone.
///
/// The caller clears the cache when the language changes. A value that fails
/// to parse is cached as its own raw text so the fallback stays stable and is
/// not recomputed every frame.
fn format_time_cached(cache: &mut HashMap<String, String>, raw: &str) -> String {
    if let Some(cached) = cache.get(raw) {
        return cached.clone();
    }
    let display = format_chinese_datetime(raw).unwrap_or_else(|| raw.to_owned());
    cache.insert(raw.to_owned(), display.clone());
    display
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
    use std::collections::{HashMap, HashSet};
    use std::time::{Duration, Instant};

    use cpui::t;

    use super::{
        ClientApp, MOUNT_PENDING, Pending, PendingOp, ProbeOutcome, SETTLE_REPAINT, SaveUrlError,
        ServiceRow, ServiceStatus, UNMOUNT_PENDING, View, format_bytes, format_time_cached,
        is_settling, mount_failure_status, mount_success_status, mounted_drive_path, probe_targets,
        scan_interval, upload_remote_target, validate_save_url,
    };
    use crate::config::Config;
    use crate::mount::status::{MountState, MountStatus};
    use crate::webdav::{ConnectionProfile, DavItem, ErrorCategory};

    #[test]
    fn directory_upload_target_does_not_duplicate_folder_name() {
        let remote = upload_remote_target("/", "WorkBuddy", true);
        assert_eq!(remote, "/");
        // `upload_tree` joins the folder's own name onto `remote_parent`.
        assert_eq!(crate::webdav::join(&remote, "WorkBuddy"), "/WorkBuddy");

        let nested = upload_remote_target("/docs", "WorkBuddy", true);
        assert_eq!(nested, "/docs");
        assert_eq!(crate::webdav::join(&nested, "WorkBuddy"), "/docs/WorkBuddy");

        let file = upload_remote_target("/docs", "a.txt", false);
        assert_eq!(file, "/docs/a.txt");
    }

    #[test]
    fn single_file_upload_keeps_a_cancel_flag() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let dir = std::env::temp_dir().join(format!("rwdav-ui-cancel-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let file = dir.join("note.txt");
        std::fs::write(&file, b"hello").expect("write local file");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind local server");
        let port = listener.local_addr().expect("local addr").port();
        let server = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(
                    b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        });

        let mut app = ClientApp::new(Config::default());
        app.worker = Some(crate::worker::Worker::new(cpui::Waker::new(|| {})));
        app.client = Some(std::sync::Arc::new(
            crate::webdav::DavClient::connect(&ConnectionProfile {
                url: format!("http://127.0.0.1:{port}/"),
                ..Default::default()
            })
            .expect("client"),
        ));
        app.start_upload(vec![file]);
        assert!(app.upload_cancel.is_some());
        assert!(app.upload_tree_counts.is_none());
        server.join().expect("server thread");
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    #[test]
    fn pending_mount_ends_on_the_first_status_file() {
        let mut app = app_with_drives(&["X:"]);
        let id = "svc_0".to_string();
        let now = Instant::now();
        app.pending_ops.insert(
            id.clone(),
            Pending {
                op: PendingOp::Mount,
                until: now + MOUNT_PENDING,
            },
        );
        // Nothing on disk yet: the spinner has to keep going.
        app.expire_pending(now + Duration::from_millis(200));
        assert_eq!(app.pending_ops.len(), 1);

        // The child wrote its file, whatever state it reports: the button can
        // hand over to the badge now.
        app.mount_states
            .insert(id.clone(), mount(MountState::Starting));
        app.expire_pending(now + Duration::from_millis(400));
        assert!(app.pending_ops.is_empty());
    }

    #[test]
    fn pending_mount_gives_up_when_no_file_ever_arrives() {
        let mut app = app_with_drives(&["X:"]);
        let now = Instant::now();
        app.pending_ops.insert(
            "svc_0".to_string(),
            Pending {
                op: PendingOp::Mount,
                until: now + MOUNT_PENDING,
            },
        );
        app.expire_pending(now + MOUNT_PENDING);
        assert!(
            app.pending_ops.is_empty(),
            "a child that died before writing must not spin forever"
        );
    }

    #[test]
    fn pending_unmount_outlives_its_own_status_file() {
        let mut app = app_with_drives(&["X:"]);
        let now = Instant::now();
        app.pending_ops.insert(
            "svc_0".to_string(),
            Pending {
                op: PendingOp::Unmount,
                until: now + UNMOUNT_PENDING,
            },
        );
        // unmount_service_impl() deletes the file before returning, so there is
        // no state to observe; only the release window keeps the button.
        app.expire_pending(now + Duration::from_millis(500));
        assert_eq!(app.pending_ops.len(), 1);
        app.expire_pending(now + UNMOUNT_PENDING);
        assert!(app.pending_ops.is_empty());
    }

    #[test]
    fn byte_sizes_stay_readable_at_every_scale() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
        assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.0 GB");
        // Beyond the last unit the number keeps growing instead of wrapping.
        assert_eq!(
            format_bytes(2048_u64 * 1024 * 1024 * 1024 * 1024),
            "2048.0 TB"
        );
    }

    #[test]
    fn a_starting_mount_reports_itself_as_starting() {
        crate::i18n::install();
        let row = ServiceRow {
            id: "svc_b".into(),
            name: "B".into(),
            url: String::new(),
            drive: "X:".into(),
            auto_mount: true,
            mount: ServiceStatus::Unmounted,
            probe: None,
            pending: Some(PendingOp::Mount),
        };
        // The badge agrees with the spinner instead of still saying "not
        // mounted" while the button claims to be working.
        assert_eq!(row.label(), t!("badge-starting").to_string());
        assert!(row.mounting() && !row.unmounting());

        let unmounting = ServiceRow {
            pending: Some(PendingOp::Unmount),
            // Not opted in, so no probe is expected and the plain label wins.
            auto_mount: false,
            ..row
        };
        assert!(unmounting.unmounting() && !unmounting.mounting());
        assert_eq!(unmounting.label(), t!("badge-unmounted").to_string());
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
            revision: 0,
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
            pending: None,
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
    fn mounted_drive_path_requires_a_live_mount() {
        assert_eq!(mounted_drive_path(None), None);
        assert_eq!(mounted_drive_path(Some(&mount(MountState::Starting))), None);
        assert_eq!(mounted_drive_path(Some(&mount(MountState::Failed))), None);

        let mut live = mount(MountState::Mounted);
        live.drive = "z:".into();
        assert_eq!(mounted_drive_path(Some(&live)).as_deref(), Some("Z:\\"));

        live.drive = "not-a-drive".into();
        assert_eq!(mounted_drive_path(Some(&live)), None);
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

    fn frame_pixels(app: &mut ClientApp) -> Vec<u32> {
        let mut target = cpui::Offscreen::new(900.0, 600.0, 1.0).expect("offscreen target");
        let mut ctx = cpui::Context::new(crate::ui::theme::light());
        ctx.frame(&mut target, app);
        target.invalidate();
        ctx.frame(&mut target, app);
        target.snapshot().pixels.clone()
    }

    /// Pixels come back as `0xAARRGGBB`; the banner is opaque, so only the
    /// colour channels matter.
    fn paints(app: &mut ClientApp, rgb: u32) -> bool {
        frame_pixels(app)
            .iter()
            .any(|pixel| pixel & 0x00FF_FFFF == rgb)
    }

    #[test]
    fn winfsp_banner_is_painted_only_while_the_driver_is_missing() {
        const WARNING_TINT: u32 = 0x00FF_FBEB;
        let mut app = app_with_drives(&["Z:"]);
        app.winfsp_available = false;
        assert!(
            paints(&mut app, WARNING_TINT),
            "the banner should be painted"
        );
        app.winfsp_available = true;
        assert!(
            !paints(&mut app, WARNING_TINT),
            "the banner should disappear once the driver is installed"
        );
    }

    /// Render a real frame into memory: this exercises the cards, switch,
    /// badges and row buttons without a visible window.
    fn render_frame(app: &mut ClientApp) {
        // UI tests render the enabled state regardless of whether the test
        // machine happens to have the WinFsp driver installed.
        app.winfsp_available = true;
        let mut target = cpui::Offscreen::new(900.0, 600.0, 1.0).expect("offscreen target");
        // The same skin `main` hands to `Options::themes`, so a test frame is
        // laid out with the tokens the app ships with.
        let mut ctx = cpui::Context::new(crate::ui::theme::light());
        ctx.frame(&mut target, app);
    }

    #[test]
    fn empty_list_renders() {
        let mut app = ClientApp::new(Config::default());
        render_frame(&mut app);
        assert_eq!(app.view, View::Services);
    }

    /// The name in `busy` changes on every file; the cancel button, counters
    /// and progress controls before it must remain at identical pixels.
    #[test]
    fn browser_status_bar_controls_do_not_shift_with_file_name_length() {
        let mut app = ClientApp::new(Config::default());
        app.view = View::Browser;
        app.config.update_enabled = false;
        render_frame(&mut app);

        let capture = |app: &mut ClientApp, name: &str| {
            app.busy = Some(format!("正在下载 {name}"));
            app.progress = Some((512 * 1024, 1024 * 1024));
            app.download_tree_counts = Some((3, 2));
            app.download_cancel = Some(std::sync::Arc::new(std::sync::atomic::AtomicBool::new(
                false,
            )));
            frame_pixels(app)
        };
        let short = capture(&mut app, "a.txt");
        let long = capture(
            &mut app,
            "a_very_long_file_name_that_would_move_controls.txt",
        );

        const WIDTH: usize = 900;
        const STATUS_ROWS: usize = 40;
        const FIXED_AREA: usize = 480;
        let start = (600 - STATUS_ROWS) * WIDTH;
        let fixed_short: Vec<u32> = short[start..]
            .chunks(WIDTH)
            .flat_map(|row| row[..FIXED_AREA].iter().copied())
            .collect();
        let fixed_long: Vec<u32> = long[start..]
            .chunks(WIDTH)
            .flat_map(|row| row[..FIXED_AREA].iter().copied())
            .collect();
        assert_eq!(
            fixed_short, fixed_long,
            "status bar controls shifted when the active file name changed"
        );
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
            error = &t!("drive-mount-conflict").to_string()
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
    fn opening_folder_without_mount_reports_why() {
        crate::i18n::install();
        let mut app = app_with_drives(&["Z:"]);
        let name = app.config.profiles[0].display_name();
        app.open_mounted_directory("svc_0");
        assert_eq!(
            app.status,
            t!("status-open-folder-not-mounted", name = &name).to_string()
        );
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

    #[test]
    fn new_mount_failure_queues_toast_reason() {
        let mut app = app_with_drives(&["X:"]);
        let id = app.config.profiles[0].id.clone();
        app.announce_failure(&id, "服务器返回 403".into(), ErrorCategory::Authentication);
        let (queued_id, title, body) = app
            .mount_failure_toasts
            .first()
            .cloned()
            .expect("failure notice");
        assert_eq!(queued_id, id);
        assert_eq!(title, "用户名或密码错误");
        assert!(body.contains("403"), "notice must carry the failure reason");
        assert!(body.contains(&app.config.profiles[0].display_name()));
        assert!(app.failures.contains_key(&id));
    }

    #[test]
    fn repeated_same_failure_does_not_requeue_toast() {
        let mut app = app_with_drives(&["X:"]);
        let id = app.config.profiles[0].id.clone();
        app.announce_failure(&id, "服务器返回 403".into(), ErrorCategory::Authentication);
        app.mount_failure_toasts.clear();
        app.announce_failure(&id, "服务器返回 403".into(), ErrorCategory::Authentication);
        assert!(app.mount_failure_toasts.is_empty());
    }

    #[test]
    fn refresh_does_not_replay_still_failing_toast() {
        let mut app = app_with_drives(&["X:"]);
        let id = app.config.profiles[0].id.clone();
        // FNOS failed once; the toast was shown and consumed by the UI.
        app.announce_failure(&id, "403".into(), ErrorCategory::Authentication);
        app.mount_failure_toasts.clear();
        assert!(app.failures.contains_key(&id));

        // Another mount sets refresh_requested. The old code cleared the
        // whole `failures` map here, so poll_mounts re-announced this still
        // failing service as brand new and replayed its toast.
        app.refresh_requested = true;
        render_frame(&mut app);

        assert!(
            app.failures.contains_key(&id),
            "a failure must survive an unrelated mount's refresh"
        );
        assert!(
            app.mount_failure_toasts.is_empty(),
            "the old failure toast must not be replayed"
        );
    }

    #[test]
    fn changed_failure_reason_requeues_toast() {
        let mut app = app_with_drives(&["X:"]);
        let id = app.config.profiles[0].id.clone();
        app.announce_failure(&id, "服务器返回 403".into(), ErrorCategory::Authentication);
        app.mount_failure_toasts.clear();
        app.announce_failure(&id, "服务器返回 500".into(), ErrorCategory::Network);
        let (_, title, body) = app
            .mount_failure_toasts
            .first()
            .cloned()
            .expect("failure notice");
        assert_eq!(title, "服务器不可达");
        assert!(body.contains("500"));
    }

    #[test]
    fn failure_toast_is_consumed_by_render() {
        let mut app = app_with_drives(&["X:"]);
        let id = app.config.profiles[0].id.clone();
        app.announce_failure(&id, "服务器返回 403".into(), ErrorCategory::Other);
        assert!(!app.mount_failure_toasts.is_empty());
        render_frame(&mut app);
        assert!(app.mount_failure_toasts.is_empty());
    }

    #[test]
    fn save_url_validation_requires_scheme_host_and_trailing_slash() {
        assert_eq!(validate_save_url("  "), Err(SaveUrlError::Empty));
        assert_eq!(
            validate_save_url("dav.example.com/"),
            Err(SaveUrlError::Incomplete)
        );
        assert_eq!(validate_save_url("https://"), Err(SaveUrlError::Incomplete));
        assert_eq!(
            validate_save_url("ftp://dav.example.com/"),
            Err(SaveUrlError::Incomplete)
        );
        assert_eq!(
            validate_save_url("https://dav.example.com"),
            Err(SaveUrlError::MissingTrailingSlash)
        );
        assert_eq!(
            validate_save_url("https://dav.example.com:8443/dav"),
            Err(SaveUrlError::MissingTrailingSlash)
        );
        assert_eq!(validate_save_url("https://dav.example.com/"), Ok(()));
        assert_eq!(validate_save_url("http://127.0.0.1:8080/dav/"), Ok(()));
    }

    #[test]
    fn submit_save_rejects_invalid_url_with_a_toast() {
        let mut app = app_with_drives(&["X:"]);
        app.view = View::Edit;
        app.form.url = "https://dav.example.com".into();
        assert!(!app.submit_save());
        assert_eq!(app.saving_probe, None);
        assert_eq!(app.form_toasts.len(), 1);
        assert_eq!(app.form_toasts[0].0, t!("form-toast-url-slash").to_string());
        render_frame(&mut app);
        assert!(app.form_toasts.is_empty());
    }

    #[test]
    fn different_services_queue_independent_failure_toasts() {
        let mut app = app_with_drives(&["X:", "Y:"]);
        let ids: Vec<String> = app.config.profiles.iter().map(|p| p.id.clone()).collect();
        app.announce_failure(
            &ids[0],
            "服务器返回 403".into(),
            ErrorCategory::Authentication,
        );
        app.announce_failure(&ids[1], "服务器返回 500".into(), ErrorCategory::Network);
        // Both failures must survive until render, each with its own service id
        // so the renderer can give them distinct toast keys and stack them.
        assert_eq!(app.mount_failure_toasts.len(), 2);
        assert_eq!(app.mount_failure_toasts[0].0, ids[0]);
        assert_eq!(app.mount_failure_toasts[1].0, ids[1]);
    }

    #[test]
    fn same_reason_after_fresh_mount_attempt_requeues_toast() {
        let mut app = app_with_drives(&["X:"]);
        let id = app.config.profiles[0].id.clone();
        app.announce_failure(&id, "服务器返回 403".into(), ErrorCategory::Authentication);
        app.mount_failure_toasts.clear();
        // A new mount click clears the failure record (as mount_service does).
        // The very same reason must now queue a fresh toast instead of being
        // swallowed by the de-duplication guard.
        app.failures.remove(&id);
        app.announce_failure(&id, "服务器返回 403".into(), ErrorCategory::Authentication);
        assert_eq!(app.mount_failure_toasts.len(), 1);
    }

    #[test]
    fn starting_to_mounted_writes_success_status() {
        crate::i18n::install();
        let app = app_with_drives(&["X:"]);
        let profile = &app.config.profiles[0];
        let line = mount_success_status(
            Some(MountState::Starting),
            MountState::Mounted,
            Some(profile),
            false,
        )
        .expect("a completed mount must produce a success line");
        assert_eq!(
            line,
            t!(
                "status-mounted",
                name = &profile.display_name(),
                drive = "X:"
            )
            .to_string()
        );
    }

    #[test]
    fn stable_or_first_seen_mount_stays_silent() {
        crate::i18n::install();
        let app = app_with_drives(&["X:"]);
        let profile = &app.config.profiles[0];
        // First sight on startup: no prior state, so no success line.
        assert!(mount_success_status(None, MountState::Mounted, Some(profile), false).is_none());
        // Already mounted and re-read: no rewrite of the status bar.
        assert!(
            mount_success_status(
                Some(MountState::Mounted),
                MountState::Mounted,
                Some(profile),
                false
            )
            .is_none()
        );
        // A failed mount reaching Mounted via a fresh start is still Starting
        // first, so a direct Failed → Mounted read is not announced here.
        assert!(
            mount_success_status(
                Some(MountState::Failed),
                MountState::Mounted,
                Some(profile),
                false
            )
            .is_none()
        );
    }

    #[test]
    fn requested_fast_mount_reports_terminal_state() {
        crate::i18n::install();
        let app = app_with_drives(&["X:"]);
        let profile = &app.config.profiles[0];
        // A fast mount can go from no status file to a terminal file between
        // two scans. With a pending request the result is still reported.
        assert!(
            mount_success_status(None, MountState::Mounted, Some(profile), true).is_some(),
            "a requested mount reaching Mounted must report success"
        );
        assert!(
            mount_failure_status(None, MountState::Failed, Some(profile), Some("401"), true)
                .is_some(),
            "a requested mount reaching Failed must report the failure"
        );
    }

    #[test]
    fn starting_to_failed_writes_failure_status() {
        crate::i18n::install();
        let app = app_with_drives(&["X:"]);
        let profile = &app.config.profiles[0];
        let line = mount_failure_status(
            Some(MountState::Starting),
            MountState::Failed,
            Some(profile),
            Some("服务器返回 403"),
            false,
        )
        .expect("a failed mount must produce a failure line");
        assert_eq!(
            line,
            t!(
                "status-mount-failed",
                name = &profile.display_name(),
                error = "服务器返回 403"
            )
            .to_string()
        );
        assert!(line.contains("403"), "failure line must carry the reason");
    }

    #[test]
    fn stable_or_first_seen_failure_stays_silent() {
        crate::i18n::install();
        let app = app_with_drives(&["X:"]);
        let profile = &app.config.profiles[0];
        // First sight on startup: no prior state, so no status rewrite.
        assert!(
            mount_failure_status(None, MountState::Failed, Some(profile), None, false).is_none()
        );
        // Already failed and re-read: no rewrite of the status bar.
        assert!(
            mount_failure_status(
                Some(MountState::Failed),
                MountState::Failed,
                Some(profile),
                None,
                false
            )
            .is_none()
        );
    }

    /// The browser repaints every frame; the time cache must return the same
    /// text on a hit as a fresh format would produce, and must keep a stable
    /// fallback for a value that cannot be parsed.
    #[test]
    fn time_display_cache_is_stable_across_hits_and_preserves_fallback() {
        let mut cache = HashMap::new();
        let raw = "Sun, 06 Nov 1994 08:49:37 GMT";
        let first = format_time_cached(&mut cache, raw);
        let second = format_time_cached(&mut cache, raw);
        assert_eq!(first, second, "a cache hit must match a fresh format");
        assert_eq!(cache.len(), 1, "one raw value must occupy one cache entry");

        let bad = "not a date";
        let first_bad = format_time_cached(&mut cache, bad);
        let second_bad = format_time_cached(&mut cache, bad);
        assert_eq!(first_bad, bad, "unparseable input falls back to raw text");
        assert_eq!(first_bad, second_bad, "the fallback must also be stable");
    }

    /// Directory-first, case-insensitive ordering must survive the switch from
    /// a per-comparison comparator to a cached key. This locks the visible
    /// order to the same result the previous implementation produced.
    #[test]
    fn cached_key_sort_preserves_directory_first_case_insensitive_order() {
        fn item(name: &str, is_dir: bool) -> DavItem {
            DavItem {
                path: name.into(),
                name: name.into(),
                is_dir,
                size: None,
                modified: None,
                content_type: None,
                etag: None,
            }
        }
        let reference = || -> Vec<String> {
            let mut items = vec![
                item("banana", false),
                item("Zebra", false),
                item("alpha", true),
                item("Apple", false),
                item("Beta", true),
            ];
            items.sort_by(|a, b| match (a.is_dir, b.is_dir) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            });
            items.into_iter().map(|i| i.name).collect::<Vec<_>>()
        };

        let mut app = ClientApp::new(Config::default());
        app.items = vec![
            item("banana", false),
            item("Zebra", false),
            item("alpha", true),
            item("Apple", false),
            item("Beta", true),
        ];
        app.sort = Some(cpui::Sort {
            column: 0,
            direction: cpui::SortDirection::Ascending,
        });
        app.sort_items();
        let asc = app.items.iter().map(|i| i.name.clone()).collect::<Vec<_>>();
        assert_eq!(asc, reference(), "ascending order must be unchanged");

        app.sort = Some(cpui::Sort {
            column: 0,
            direction: cpui::SortDirection::Descending,
        });
        app.sort_items();
        let mut expected = reference();
        expected.reverse();
        let desc = app.items.iter().map(|i| i.name.clone()).collect::<Vec<_>>();
        assert_eq!(desc, expected, "descending order must be the full reverse");
    }

    #[test]
    fn wide_terminated_urls_end_with_nul() {
        let url = "https://github.com/winfsp/winfsp/releases/tag/v2.2";
        let wide = super::wide_terminated(url);
        assert_eq!(wide.last(), Some(&0), "Win32 PCWSTR must be NUL-terminated");
        assert_eq!(
            &wide[..wide.len() - 1],
            &url.encode_utf16().collect::<Vec<_>>()[..]
        );
    }
}
