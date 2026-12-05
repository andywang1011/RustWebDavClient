//! The cpui application: connection screen, file browser and all interactions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpui::{
    Align, App, FileDialog, IconName, Shortcut, Sort, SortDirection, TableColumn, Tone, Ui,
};
use url::Url;

use crate::config::{self, Config};
use crate::mount::{
    self,
    status::{self as mount_status, MountState, MountStatus},
};
use crate::task;
use crate::webdav::{AuthKind, ConnectionProfile, DavClient, DavItem, join, parent};
use crate::worker::{Event, Job, Worker};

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
                    .unwrap_or_else(|| "未知错误".into()),
            ),
            None => Self::Unmounted,
        }
    }

    fn label(&self, reachable: Option<bool>) -> String {
        match self {
            Self::Mounted => "已挂载".into(),
            Self::Starting => "启动中".into(),
            Self::Failed(error) => {
                let short: String = error.chars().take(24).collect();
                format!("挂载失败：{short}")
            }
            Self::Unmounted => match reachable {
                Some(false) => "服务器不可达".into(),
                Some(true) => "未挂载".into(),
                None => "检测中".into(),
            },
        }
    }

    fn tone(&self, reachable: Option<bool>) -> Tone {
        match self {
            Self::Mounted => Tone::Success,
            Self::Starting => Tone::Accent,
            Self::Failed(_) => Tone::Danger,
            Self::Unmounted if reachable == Some(false) => Tone::Danger,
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
    reachable: Option<bool>,
}

impl ServiceRow {
    fn label(&self) -> String {
        self.mount.label(self.reachable)
    }

    fn tone(&self) -> Tone {
        self.mount.tone(self.reachable)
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
    reachability: HashMap<String, Option<bool>>,
    probing: HashSet<String>,
    last_scan: Option<Instant>,
    refresh_requested: bool,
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

    // File dialogs are asynchronous; flags prevent duplicate submissions.
    want_upload: bool,
    download_target: Option<usize>,
    upload_progress_id: u64,
}

impl ClientApp {
    pub fn new(config: Config) -> Self {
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
            refresh_requested: false,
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
            status: "准备就绪".into(),
            new_folder_name: String::new(),
            rename_name: String::new(),
            pending_delete: None,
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
        self.status = "新建服务".into();
        self.prepare_drive_choices();
    }

    fn edit_service(&mut self, id: &str) {
        let Some(index) = self.config.find_index_by_id(id) else {
            return;
        };
        self.profile_index = index;
        self.form = self.config.profiles[index].clone();
        self.view = View::Edit;
        self.status = format!("编辑服务：{}", self.form.display_name());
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
            self.status = format!("删除失败，无法卸载服务：{error}");
            return;
        }
        let Some(removed) = self.config.remove_by_id(id) else {
            return;
        };
        if let Err(error) = config::save(&self.config) {
            self.status = format!("删除服务失败：{error}");
            // Keep the in-memory removal visible, but tell the user that a
            // restart will bring the service back.
            self.config.profiles.push(removed);
            return;
        }
        self.reachability.remove(id);
        self.probing.remove(id);
        self.mount_states.remove(id);
        self.failures.remove(id);
        self.status = format!("已删除服务：{}", removed.display_name());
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
                self.status = format!("保存服务失败：{error}");
                false
            }
        }
    }

    /// Three-level drive conflict check: config, live status, then system.
    /// `except_id` is the service being (re)mounted; its own mapped drive is
    /// not treated as a conflict.
    fn drive_conflict(&self, drive: &str, except_id: Option<&str>) -> Option<String> {
        let Some(ch) = config::valid_letter(drive) else {
            return Some("盘符无效".into());
        };
        let other = except_id.unwrap_or("");
        if self
            .config
            .profiles
            .iter()
            .any(|profile| profile.id != other && config::valid_letter(&profile.drive) == Some(ch))
        {
            return Some("盘符已被其他服务配置".into());
        }
        if self.mount_states.values().any(|status| {
            status.profile_id != other && config::valid_letter(&status.drive) == Some(ch)
        }) {
            return Some("盘符已被其他挂载占用".into());
        }
        let own_drive = except_id
            .and_then(|id| self.mount_states.get(id))
            .and_then(|status| config::valid_letter(&status.drive))
            == Some(ch);
        if !own_drive && config::system_drives().contains(&ch) {
            return Some("盘符已被系统占用".into());
        }
        None
    }

    fn mount_service(&mut self, id: &str) {
        let Some(profile) = self.config.find_by_id(id).cloned() else {
            return;
        };
        if profile.drive.trim().is_empty() {
            self.status = "请先在配置中指定盘符".into();
            return;
        }
        if let Some(reason) = self.drive_conflict(&profile.drive, Some(id)) {
            self.status = format!("无法挂载 {}：{reason}", profile.display_name());
            return;
        }
        match mount::spawn_mount(id, &profile.drive) {
            Ok(_) => {
                self.status = format!("正在挂载 {} → {}", profile.display_name(), profile.drive);
                self.refresh_requested = true;
            }
            Err(error) => self.status = format!("启动挂载失败：{error}"),
        }
    }

    fn unmount_service(&mut self, id: &str) -> Result<(), String> {
        let Some(status) = self.mount_states.get(id).cloned() else {
            return Err("服务当前未挂载".into());
        };
        mount::unmount(id, status.pid)?;
        self.mount_states.remove(id);
        self.failures.remove(id);
        // The mount process is gone; do not let a stale status file reappear.
        self.poll_mounts();
        Ok(())
    }

    fn start_auto_mounts(&mut self) {
        let candidates: Vec<String> = self
            .config
            .profiles
            .iter()
            .filter(|profile| profile.auto_mount && !self.mount_states.contains_key(&profile.id))
            .map(|profile| profile.id.clone())
            .collect();
        for id in candidates {
            let Some(profile) = self.config.find_by_id(&id).cloned() else {
                continue;
            };
            if profile.drive.trim().is_empty() {
                continue;
            }
            if let Some(reason) = self.drive_conflict(&profile.drive, Some(&id)) {
                self.status = format!("自动挂载 “{}” 跳过：{reason}", profile.display_name());
                continue;
            }
            match mount::spawn_mount(&id, &profile.drive) {
                Ok(_) => {
                    self.status =
                        format!("自动挂载 {} → {}", profile.display_name(), profile.drive);
                }
                Err(error) => {
                    self.status = format!("自动挂载 {} 失败：{error}", profile.display_name());
                }
            }
        }
    }

    /// Save the form and, if the drive changed while the service was mounted,
    /// remount on the new drive instead of leaving the old drive behind.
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
        let new_drive = self
            .config
            .find_by_id(&id)
            .map(|profile| profile.drive.clone())
            .unwrap_or_default();
        if was_mounted && old_drive.as_deref() != Some(new_drive.as_str()) {
            if let Err(error) = self.unmount_service(&id) {
                self.status = format!("配置已保存，但卸载旧盘符失败：{error}");
                return true;
            }
            self.mount_service(&id);
            self.status = format!("已按新盘符 {new_drive} 重新挂载");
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
                reachable: self.reachability.get(&profile.id).copied().flatten(),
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
                    status.error.clone().unwrap_or_else(|| "未知错误".into()),
                );
            } else {
                self.failures.remove(id);
            }
        }
        self.last_scan = Some(Instant::now());
    }

    fn poll_mounts_if_due(&mut self) {
        let due = self
            .last_scan
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(1));
        if due {
            self.poll_mounts();
        }
    }

    /// Submit one reachability probe per service. `probing` prevents duplicate
    /// network requests while an earlier probe is still in flight.
    fn refresh_probes(&mut self) {
        if self.worker.is_none() {
            return;
        }
        let requests: Vec<(String, ConnectionProfile)> = self
            .config
            .profiles
            .iter()
            .filter(|profile| !self.probing.contains(&profile.id))
            .map(|profile| (profile.id.clone(), profile.clone()))
            .collect();
        for (id, profile) in requests {
            self.probing.insert(id.clone());
            self.reachability.entry(id.clone()).or_insert(None);
            if let Some(worker) = &mut self.worker {
                worker.submit(Job::Probe { id, profile });
            }
        }
    }

    fn start_connect(&mut self) {
        if self.form.url.trim().is_empty() {
            self.status = "请先填写服务器地址".into();
            return;
        }
        // Persist first: a successfully entered server must survive a restart
        // even if the connection later fails or the app is closed immediately.
        self.persist_form();
        self.busy = Some("正在连接…".into());
        self.status = "正在连接…".into();
        if let Some(worker) = &mut self.worker {
            worker.submit(Job::Connect(self.form.clone()));
        }
    }

    fn refresh(&mut self) {
        let Some(client) = self.client.clone() else {
            return;
        };
        self.busy = Some("正在加载…".into());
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
        self.busy = Some(format!("正在下载 {}", item.name));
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
            self.busy = Some(format!("正在上传 {name}"));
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
            self.status = "文件夹名称不能为空".into();
            return;
        }
        let Some(client) = self.client.clone() else {
            return;
        };
        self.busy = Some("正在创建文件夹…".into());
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
            self.status = "请先选择一个项目".into();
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
        self.busy = Some("正在重命名…".into());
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
        self.busy = Some("正在删除…".into());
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
                        self.status = format!("已连接到 {}", self.form.url);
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
                        self.status = error;
                        self.view = View::Edit;
                    }
                },
                Event::Probed { id, reachable } => {
                    self.probing.remove(&id);
                    self.reachability.insert(id, Some(reachable));
                }
                Event::Listed(result) => {
                    self.busy = None;
                    match result {
                        Ok(items) => {
                            self.items = items;
                            self.sort_items();
                            self.status = format!("{} 个项目", self.items.len());
                        }
                        Err(error) => self.status = error,
                    }
                }
                Event::Downloaded { result, local } => {
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(_) => self.status = format!("已保存到 {}", local.display()),
                        Err(error) => self.status = error,
                    }
                }
                Event::Uploaded { result, name } => {
                    self.busy = None;
                    self.progress = None;
                    match result {
                        Ok(()) => {
                            self.status = format!("已上传 {name}");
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
            ui.menu("服务").children(|ui| {
                if ui
                    .menu_item("添加服务…")
                    .shortcut(Shortcut::command('n'))
                    .clicked()
                {
                    self.new_service();
                }
                if ui.menu_item("刷新状态").clicked() {
                    self.refresh_requested = true;
                }
                ui.menu_separator();
                if ui
                    .menu_item("返回服务列表")
                    .disabled(self.view == View::Services)
                    .clicked()
                {
                    self.back_to_services();
                }
                if ui
                    .menu_item("断开连接")
                    .disabled(self.client.is_none())
                    .clicked()
                {
                    self.disconnect();
                }
            });
            if self.client.is_some() && self.view == View::Browser {
                ui.menu("操作").children(|ui| {
                    if ui
                        .menu_item("刷新")
                        .icon(IconName::Refresh)
                        .shortcut(Shortcut::command('r'))
                        .clicked()
                    {
                        self.refresh();
                    }
                    if ui.menu_item("上传文件…").clicked() {
                        self.want_upload = true;
                    }
                    if ui.menu_item("新建文件夹…").icon(IconName::Plus).clicked() {
                        self.open_new_folder();
                    }
                    ui.menu_separator();
                    if ui
                        .menu_item("下载")
                        .icon(IconName::Download)
                        .disabled(self.selected_index().is_none())
                        .clicked()
                        && let Some(i) = self.selected_index()
                    {
                        self.download_target = Some(i);
                    }
                    if ui
                        .menu_item("重命名…")
                        .icon(IconName::Edit)
                        .disabled(self.selected_index().is_none())
                        .clicked()
                    {
                        self.open_rename();
                    }
                    if ui
                        .menu_item("删除")
                        .icon(IconName::Trash)
                        .danger()
                        .disabled(self.selected_index().is_none())
                        .clicked()
                    {
                        self.pending_delete = self.selected_index();
                    }
                });
            }
            ui.menu("帮助").children(|ui| {
                if ui.menu_item("关于").clicked() {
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
        self.status = "已断开连接".into();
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
        let mounted = rows
            .iter()
            .filter(|row| matches!(row.mount, ServiceStatus::Mounted))
            .count();
        let last_scan = match self.last_scan {
            Some(at) => format!("{} 秒前", at.elapsed().as_secs()),
            None => "尚未扫描".into(),
        };

        // Persisted switch state: startup reads the config and never touches
        // the system. Only an explicit toggle registers or removes the task.
        let mut autostart_enabled = self.config.autostart_enabled;
        ui.column().fill().p(16).gap(12).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.title("WebDAV 服务");
                ui.spacer();
                ui.switch(&mut autostart_enabled, "开机挂载");
                if ui
                    .button("刷新状态")
                    .icon(IconName::Refresh)
                    .outline()
                    .small()
                    .clicked()
                {
                    self.refresh_requested = true;
                }
                if ui
                    .button("添加服务")
                    .icon(IconName::Plus)
                    .primary()
                    .small()
                    .clicked()
                {
                    self.new_service();
                }
            });

            if rows.is_empty() {
                ui.column().fill().center().gap(12).children(|ui| {
                    ui.icon(IconName::Cloud);
                    ui.title("还没有 WebDAV 服务");
                    ui.text("添加一个服务后，可在这里浏览文件并挂载为网络磁盘。")
                        .muted();
                    if ui.button("添加第一个 WebDAV 服务").primary().clicked() {
                        self.new_service();
                    }
                });
            } else {
                let columns = [
                    TableColumn::new("名称").w(160),
                    TableColumn::new("服务器地址"),
                    TableColumn::new("自动挂载").w(96),
                    TableColumn::new("盘符").w(72),
                    TableColumn::new("状态").w(200),
                    TableColumn::new("操作").w(260),
                ];
                // The table closure borrows these locals, never `self`, so
                // cpui's immediate-mode borrows stay simple.
                let mut toggles: Vec<bool> = rows.iter().map(|row| row.auto_mount).collect();
                let mut action: Option<(usize, RowAction)> = None;

                let table = ui
                    .table(&columns, rows.len())
                    .h_fill()
                    .selected(&mut self.service_selected)
                    .show(|row, i| {
                        let service = &rows[i];
                        row.cell(|ui| {
                            ui.text(&service.name).truncate();
                        });
                        row.text(&service.url).muted().truncate();
                        row.cell(|ui| {
                            ui.switch(&mut toggles[i], "");
                        });
                        row.text(&service.drive).mono();
                        row.cell(|ui| {
                            ui.badge(service.label()).tone(service.tone());
                        });
                        row.cell(|ui| {
                            ui.row().gap(4).children(|ui| {
                                if ui.button("浏览").small().clicked() {
                                    action = Some((i, RowAction::Browse));
                                }
                                if matches!(
                                    service.mount,
                                    ServiceStatus::Mounted | ServiceStatus::Starting
                                ) {
                                    if ui.button("卸载").small().outline().clicked() {
                                        action = Some((i, RowAction::Unmount));
                                    }
                                } else if ui.button("挂载").small().outline().clicked() {
                                    action = Some((i, RowAction::Mount));
                                }
                                if ui.button("配置").small().outline().clicked() {
                                    action = Some((i, RowAction::Edit));
                                }
                                if ui.button("删除").small().outline().danger().clicked() {
                                    action = Some((i, RowAction::Delete));
                                }
                            });
                        });
                    });
                if let Some(row) = table.activated() {
                    action = Some((row, RowAction::Browse));
                }
                let _ = table.response();

                for (i, service) in rows.iter().enumerate() {
                    if toggles[i] == service.auto_mount {
                        continue;
                    }
                    if let Some(profile) = self
                        .config
                        .profiles
                        .iter_mut()
                        .find(|profile| profile.id == service.id)
                    {
                        profile.auto_mount = toggles[i];
                    }
                    match config::save(&self.config) {
                        Ok(()) => self.status = format!("已更新 “{}” 的自动挂载", service.name),
                        Err(error) => self.status = format!("保存自动挂载失败：{error}"),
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
                                self.status = format!("卸载失败：{error}");
                            }
                        }
                        RowAction::Delete => self.pending_delete_profile = Some(id),
                    }
                }
            }

            ui.row().w_fill().gap(12).items_center().children(|ui| {
                ui.text(format_args!(
                    "{} 个服务 · {} 个已挂载 · 上次状态扫描：{last_scan}",
                    rows.len(),
                    mounted
                ))
                .muted()
                .text_sm();
                ui.spacer();
                ui.text(&self.status).muted().text_sm();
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
                    match config::save(&self.config) {
                        // Keep the banner short; the detailed backend message
                        // stays in the log / dialog, not in the status line.
                        Ok(()) => {
                            self.status = if enabled {
                                "开机自动挂载---启用"
                            } else {
                                "开机自动挂载---取消"
                            }
                            .into()
                        }
                        Err(error) => {
                            self.status = format!("保存开关状态失败：{error}");
                        }
                    }
                }
                Err(error) => self.status = format!("开机自动挂载失败：{error}"),
            }
        }
    }

    fn edit_view(&mut self, ui: &mut Ui<'_>) {
        ui.column().fill().center().p(32).gap(16).children(|ui| {
            ui.card().w(480).p(28).children(|ui| {
                ui.title(if self.profile_index == usize::MAX {
                    "添加 WebDAV 服务"
                } else {
                    "配置 WebDAV 服务"
                });
                ui.text("保存服务后可从列表浏览文件或挂载为网络磁盘")
                    .muted();
                ui.separator();

                ui.form().children(|ui| {
                    ui.field("服务器地址").children(|ui| {
                        let submitted = ui
                            .text_input(&mut self.form.url)
                            .placeholder("https://dav.example.com/")
                            .w_fill()
                            .submitted();
                        if submitted && self.save_service() {
                            self.back_to_services();
                        }
                    });

                    ui.field("认证方式").children(|ui| {
                        ui.select(&mut self.form.auth, &AuthKind::ALL).w_fill();
                    });

                    if self.form.auth == AuthKind::Basic {
                        ui.field("用户名").children(|ui| {
                            ui.text_input(&mut self.form.username).w_fill();
                        });
                        ui.field("密码").children(|ui| {
                            ui.text_input(&mut self.form.password).password().w_fill();
                        });
                    } else if self.form.auth == AuthKind::Bearer {
                        ui.field("Token").children(|ui| {
                            ui.text_input(&mut self.form.token).password().w_fill();
                        });
                    }

                    ui.field("服务名称").children(|ui| {
                        ui.text_input(&mut self.form.name)
                            .placeholder("可选，便于下次识别")
                            .w_fill();
                    });

                    ui.field("网络磁盘盘符").children(|ui| {
                        let choices: Vec<(usize, String)> =
                            self.drive_choices.iter().cloned().enumerate().collect();
                        if choices.is_empty() {
                            ui.text("无可用盘符").muted();
                        } else {
                            ui.select(&mut self.drive_choice_index, &choices).w_fill();
                        }
                    });
                });

                ui.switch(&mut self.form.auto_mount, "启动程序时自动挂载为网络磁盘");
                ui.text("自动挂载在下次启动时生效；列表里可立即挂载 / 卸载。")
                    .muted()
                    .text_sm();
                ui.checkbox(
                    &mut self.form.accept_invalid_certs,
                    "允许不受信任的 TLS 证书（仅用于测试环境）",
                );

                ui.separator();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button("取消").outline().clicked() {
                        self.back_to_services();
                    }
                    if ui.button("保存").outline().clicked() && self.save_service() {
                        self.status = format!("已保存服务：{}", self.form.display_name());
                        self.back_to_services();
                    }
                    if ui.button("保存并浏览").primary().clicked() {
                        self.start_connect();
                    }
                });

                if self.status != "准备就绪" && self.status != "已断开连接" {
                    ui.text(&self.status).muted().text_sm();
                }
            });
            ui.text("提示：地址应指向 WebDAV 集合目录，通常以 / 结尾。")
                .muted()
                .text_sm();
        });
    }

    fn browser_view(&mut self, ui: &mut Ui<'_>) {
        let browser_title = self
            .browser_profile_id
            .as_deref()
            .and_then(|id| self.config.find_by_id(id))
            .map(|profile| profile.display_name().to_owned())
            .unwrap_or_else(|| "WebDAV 文件".into());
        ui.column().fill().p(16).gap(12).children(|ui| {
            // Toolbar
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                if ui.button("服务列表").outline().small().clicked() {
                    self.back_to_services();
                }
                ui.text(&browser_title).truncate();
                if ui
                    .button("返回")
                    .outline()
                    .small()
                    .disabled(self.history.is_empty())
                    .clicked()
                {
                    self.go_back();
                }
                if ui
                    .button("上级")
                    .outline()
                    .small()
                    .disabled(self.path == "/")
                    .clicked()
                {
                    self.go_up();
                }
                if ui
                    .button("刷新")
                    .icon(IconName::Refresh)
                    .outline()
                    .small()
                    .clicked()
                {
                    self.refresh();
                }
                ui.text(&self.path).mono().truncate();
                ui.spacer();
                if ui
                    .button("上传")
                    .icon(IconName::File)
                    .outline()
                    .small()
                    .clicked()
                {
                    self.want_upload = true;
                }
                if ui
                    .button("新建文件夹")
                    .icon(IconName::Plus)
                    .primary()
                    .small()
                    .clicked()
                {
                    self.open_new_folder();
                }
            });

            // Filter row
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.text_input(&mut self.filter)
                    .icon(IconName::Search)
                    .placeholder("筛选当前目录…")
                    .w(240);
                ui.spacer();
                let count = self.items.len();
                ui.text(format_args!("{count} 个项目")).muted().text_sm();
            });

            // File table
            let columns = [
                TableColumn::new("名称").sortable(),
                TableColumn::new("类型").w(96),
                TableColumn::new("大小").w(100).align(Align::End),
                TableColumn::new("修改时间").w(180),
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
                    row.text(if item.is_dir { "文件夹" } else { "文件" })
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
                    .menu_item("打开")
                    .icon(IconName::Folder)
                    .disabled(self.selected_index().is_none())
                    .clicked()
                    && let Some(i) = self.selected_index()
                {
                    self.activate(i);
                }
                if ui
                    .menu_item("下载")
                    .icon(IconName::Download)
                    .disabled(self.selected_index().is_none())
                    .clicked()
                    && let Some(i) = self.selected_index()
                {
                    self.download_target = Some(i);
                }
                ui.menu_separator();
                if ui
                    .menu_item("重命名…")
                    .icon(IconName::Edit)
                    .disabled(self.selected_index().is_none())
                    .clicked()
                {
                    self.open_rename();
                }
                if ui
                    .menu_item("删除")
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
                    let kind = item.content_type.as_deref().unwrap_or(if item.is_dir {
                        "文件夹"
                    } else {
                        "文件"
                    });
                    ui.text(format_args!("已选择：{} · {kind}", item.name))
                        .muted()
                        .text_sm();
                }
            });
        });
    }

    fn dialogs(&mut self, ui: &mut Ui<'_>) {
        if ui.alert_dialog("about", "WebDAV Client")
            .description("基于 saguiitay/WebDAVClient 的功能设计，使用 Rust 与 cpui 复刻的轻量级 WebDAV 桌面客户端。")
            .confirm("知道了")
            .confirmed()
        {
            // Dialog closes itself after confirmation.
        }

        if let Some(id) = self.pending_delete_profile.clone() {
            let name = self
                .config
                .find_by_id(&id)
                .map(|profile| profile.display_name().to_owned())
                .unwrap_or_default();
            ui.open_dialog("delete_service");
            ui.dialog("delete_service")
                .title("删除服务")
                .children(|ui| {
                    ui.text(format_args!(
                        "确定要删除 “{name}” 吗？此服务的连接配置将被移除。"
                    ));
                    ui.row().w_fill().gap(8).justify_end().children(|ui| {
                        if ui.button("取消").outline().clicked() {
                            ui.close_dialog("delete_service");
                            self.pending_delete_profile = None;
                        }
                        if ui.button("删除").danger().clicked() {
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
                .alert_dialog("delete", "确认删除")
                .description(format_args!("确定要删除 “{name}” 吗？此操作不可撤销。"))
                .cancel("取消")
                .confirm("删除")
                .danger()
                .confirmed()
            {
                self.delete_selected();
            }
        }

        if self.dialog == Dialog::NewFolder {
            ui.open_dialog("new_folder");
            ui.dialog("new_folder").title("新建文件夹").children(|ui| {
                ui.text_input(&mut self.new_folder_name)
                    .placeholder("文件夹名称")
                    .autofocus();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    let cancel = ui.button("取消").outline().clicked();
                    let create = ui.button("创建").primary().clicked();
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
            ui.dialog("rename").title("重命名").children(|ui| {
                ui.text_input(&mut self.rename_name).autofocus();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    let cancel = ui.button("取消").outline().clicked();
                    let save = ui.button("保存").primary().clicked();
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

impl App for ClientApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        // cpui 0.1.3 has no App::update hook: start the worker on the first
        // frame with the event-loop waker, then drain completed jobs here.
        let first_frame = self.worker.is_none();
        if first_frame {
            self.worker = Some(Worker::new(ui.waker()));
            self.poll_mounts();
            self.start_auto_mounts();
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
    }
}

fn suggest_name(url: &str) -> String {
    Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .filter(|host| !host.is_empty())
        .unwrap_or_else(|| "未命名连接".into())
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
    use super::{ClientApp, ServiceStatus, View};
    use crate::config::Config;
    use crate::mount::status::{MountState, MountStatus};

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
            heartbeat: 1_000,
            started_at: 999,
        }
    }

    #[test]
    fn status_badge_follows_mount_state() {
        assert_eq!(ServiceStatus::from_mount(None).label(Some(true)), "未挂载");
        assert_eq!(
            ServiceStatus::from_mount(Some(&mount(MountState::Starting))).label(None),
            "启动中"
        );
        assert_eq!(
            ServiceStatus::from_mount(Some(&mount(MountState::Mounted))).label(Some(false)),
            "已挂载"
        );
        let failed = ServiceStatus::from_mount(Some(&mount(MountState::Failed)));
        assert_eq!(failed.label(None), "挂载失败：服务器返回 403");
    }

    #[test]
    fn unreachable_probe_overrides_unmounted_badge() {
        let status = ServiceStatus::from_mount(None);
        assert_eq!(status.label(Some(false)), "服务器不可达");
        assert_eq!(status.label(None), "检测中");
    }

    #[test]
    fn app_starts_on_empty_service_list() {
        let app = ClientApp::new(Config::default());
        assert_eq!(app.view, View::Services);
        assert!(app.build_rows().is_empty());
    }

    /// Render a real frame into memory: this exercises the table, switch,
    /// badges and row buttons without a visible window.
    fn render_frame(app: &mut ClientApp) {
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
        assert_eq!(
            app.drive_conflict("X:", Some("svc_1")),
            Some("盘符已被其他服务配置".into())
        );
        assert_eq!(app.drive_conflict("Y:", Some("svc_1")), None);

        let mut other = mount(MountState::Mounted);
        other.profile_id = "svc_other".into();
        other.drive = "Q:".into();
        app.mount_states.insert("svc_other".into(), other);
        assert_eq!(
            app.drive_conflict("Q:", Some("svc_1")),
            Some("盘符已被其他挂载占用".into())
        );

        // A service's currently mapped drive is not a conflict for itself.
        let mut own = mount(MountState::Mounted);
        own.profile_id = "svc_1".into();
        own.drive = "Y:".into();
        app.mount_states.insert("svc_1".into(), own);
        assert_eq!(app.drive_conflict("Y:", Some("svc_1")), None);

        if let Some(ch) = crate::config::system_drives().into_iter().next() {
            assert!(app.drive_conflict(&format!("{ch}:"), None).is_some());
        }
        assert_eq!(app.drive_conflict("bad", None), Some("盘符无效".into()));
    }

    #[test]
    fn auto_mount_skips_conflicting_drive() {
        // Two services on the same drive: the conflict check must stop the
        // auto-mount before spawning any subprocess.
        let mut app = app_with_drives(&["X:", "X:"]);
        app.config.profiles[0].auto_mount = true;
        app.start_auto_mounts();
        assert!(app.status.contains("跳过"), "status was {}", app.status);
        assert!(app.status.contains("盘符已被其他服务配置"));
    }

    #[test]
    fn service_table_renders() {
        let mut config = Config {
            profiles: vec![crate::webdav::ConnectionProfile {
                name: "测试服务".into(),
                url: "https://dav.example.com/".into(),
                ..Default::default()
            }],
            last_profile: 0,
            ..Default::default()
        };
        config.migrate();
        let mut app = ClientApp::new(config);
        // Mark the probe as in flight so the test makes no network request.
        let ids: Vec<String> = app.config.profiles.iter().map(|p| p.id.clone()).collect();
        app.probing.extend(ids);
        render_frame(&mut app);

        assert_eq!(app.build_rows().len(), 1);
        assert_eq!(app.build_rows()[0].name, "测试服务");
    }
}
