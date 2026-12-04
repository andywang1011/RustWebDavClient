//! The cpui application: connection screen, file browser and all interactions.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use cpui::{Align, App, FileDialog, IconName, Shortcut, Sort, SortDirection, TableColumn, Ui};
use url::Url;

use crate::config::{self, Config};
use crate::webdav::{AuthKind, ConnectionProfile, DavClient, DavItem, join, parent};
use crate::worker::{Event, Job, Worker};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Connect,
    Browser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialog {
    None,
    NewFolder,
    Rename,
}

/// Everything on screen is derived from this struct; widgets never own state.
pub struct ClientApp {
    config: Config,
    worker: Option<Worker>,

    view: View,
    dialog: Dialog,

    // Connection form
    profile_index: usize,
    form: ConnectionProfile,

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
            view: View::Connect,
            dialog: Dialog::None,
            profile_index,
            form,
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

    fn new_connection(&mut self) {
        self.disconnect();
        self.profile_index = usize::MAX;
        self.form = ConnectionProfile {
            url: "https://".into(),
            auth: AuthKind::Anonymous,
            ..Default::default()
        };
        self.status = "新建连接".into();
    }

    /// Write the visible form back into the persisted profile list.
    fn persist_form(&mut self) -> bool {
        let mut form = self.form.clone();
        form.url = form.url.trim().to_owned();
        if form.name.trim().is_empty() {
            form.name = suggest_name(&form.url);
        }
        let index = self.config.upsert(self.profile_index, form);
        self.profile_index = index;
        self.config.last_profile = index;
        match config::save(&self.config) {
            Ok(()) => true,
            Err(error) => {
                self.status = format!("保存连接失败：{error}");
                false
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
                        self.view = View::Connect;
                    }
                },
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
            ui.menu("连接").children(|ui| {
                if ui
                    .menu_item("新建连接…")
                    .shortcut(Shortcut::command('n'))
                    .clicked()
                {
                    self.new_connection();
                }
                ui.menu_separator();
                if ui
                    .menu_item("断开连接")
                    .disabled(self.client.is_none())
                    .clicked()
                {
                    self.disconnect();
                }
            });
            if self.client.is_some() {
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

    fn disconnect(&mut self) {
        self.client = None;
        self.view = View::Connect;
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

    fn connect_view(&mut self, ui: &mut Ui<'_>) {
        let choices: Vec<(usize, String)> = self
            .config
            .profiles
            .iter()
            .enumerate()
            .map(|(i, profile)| (i, profile.display_name().to_owned()))
            .collect();

        ui.column().fill().center().p(32).gap(16).children(|ui| {
            ui.card().w(480).p(28).children(|ui| {
                ui.title("连接到 WebDAV 服务器");
                ui.text("浏览、上传和管理远程文件").muted();
                ui.separator();

                ui.form().children(|ui| {
                    if !choices.is_empty() {
                        ui.field("已保存的连接").children(|ui| {
                            if ui
                                .select(&mut self.profile_index, &choices)
                                .w_fill()
                                .changed()
                                && let Some(profile) = self.config.profiles.get(self.profile_index)
                            {
                                self.form = profile.clone();
                            }
                        });
                    }

                    ui.field("服务器地址").children(|ui| {
                        let submitted = ui
                            .text_input(&mut self.form.url)
                            .placeholder("https://dav.example.com/")
                            .w_fill()
                            .submitted();
                        if submitted {
                            self.start_connect();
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

                    ui.field("连接名称").children(|ui| {
                        ui.text_input(&mut self.form.name)
                            .placeholder("可选，便于下次识别")
                            .w_fill();
                    });
                });

                ui.checkbox(
                    &mut self.form.accept_invalid_certs,
                    "允许不受信任的 TLS 证书（仅用于测试环境）",
                );

                ui.separator();
                ui.row().w_fill().gap(8).justify_end().children(|ui| {
                    if ui.button("保存连接").outline().clicked() && self.persist_form() {
                        self.status = format!("已保存连接：{}", self.form.name);
                    }
                    if ui.button("连接").primary().clicked() {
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
        ui.column().fill().p(16).gap(12).children(|ui| {
            // Toolbar
            ui.row().w_fill().gap(8).items_center().children(|ui| {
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
        if self.worker.is_none() {
            self.worker = Some(Worker::new(ui.waker()));
        }
        self.handle_events();

        self.menu(ui);
        match self.view {
            View::Connect => self.connect_view(ui),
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
