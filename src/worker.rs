//! Background job runner.
//!
//! cpui is immediate-mode: the UI is a pure function of application state.
//! Network calls therefore run on one dedicated thread and report back through
//! an mpsc channel, waking the event loop with `Waker` so the next frame picks
//! up the result. No locks are shared with the UI thread.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use cpui::{Waker, t};

use crate::mount::winfsp_install;
use crate::update::{self, ReleaseInfo};
use crate::webdav::{
    ConnectionProfile, DavClient, DavError, DavItem, ErrorCategory, TreeError, TreeProgressCallback,
    download_tree, file_name, normalize, safe_segment, upload_tree,
};

/// A single unit of remote work.
pub enum Job {
    Connect(ConnectionProfile),
    /// Lightweight reachability check for one service in the list view.
    Probe {
        id: String,
        profile: ConnectionProfile,
    },
    /// Reachability check for the edit form before saving a service.
    ValidateSave {
        profile: ConnectionProfile,
    },
    List {
        client: Arc<DavClient>,
        path: String,
    },
    Download {
        id: u64,
        client: Arc<DavClient>,
        remote: String,
        local: PathBuf,
        is_dir: bool,
        cancel: Arc<AtomicBool>,
    },
    Upload {
        id: u64,
        client: Arc<DavClient>,
        remote: String,
        local: PathBuf,
        is_dir: bool,
        cancel: Arc<AtomicBool>,
    },
    Mkdir {
        client: Arc<DavClient>,
        path: String,
    },
    Delete {
        client: Arc<DavClient>,
        path: String,
    },
    Rename {
        client: Arc<DavClient>,
        from: String,
        to: String,
    },
    /// Download and silently install WinFsp. Runs on the worker thread so the
    /// GUI stays responsive during the network transfer and MSI install.
    /// The accelerator prefix is copied so the worker has no dependency on
    /// the app's config state.
    InstallWinFsp {
        proxy: crate::config::ProxyPreset,
        proxy_custom: String,
    },
    /// Install from a user-selected local MSI after verifying its digest.
    InstallWinFspLocal {
        path: std::path::PathBuf,
    },
    /// One-shot GitHub release check. The UI submits this once on startup;
    /// failures are logged and never shown to the user. The local version is
    /// passed in so the worker needs no dependency on the app module.
    CheckUpdate {
        local_version: String,
        proxy: crate::config::ProxyPreset,
        proxy_custom: String,
    },
}

/// Why a reachability probe failed.
#[derive(Debug, Clone)]
pub struct ProbeFailure {
    pub category: ErrorCategory,
    pub error: String,
}

/// What a job reports back. `id` correlates progress with the active transfer.
pub enum Event {
    Connected {
        result: Result<Arc<DavClient>, String>,
        listing: Option<Result<Vec<DavItem>, String>>,
    },
    /// Reachability probe result. On failure `category` and `error` explain
    /// why, so the service card can say "wrong password" instead of the
    /// misleading "server unreachable".
    Probed {
        id: String,
        result: Result<(), ProbeFailure>,
    },
    /// Outcome of the edit form's pre-save reachability check.
    SaveValidated {
        result: Result<(), ProbeFailure>,
    },
    Listed(Result<Vec<DavItem>, String>),
    Downloaded {
        id: u64,
        result: Result<PathBuf, String>,
        local: PathBuf,
        summary: Option<String>,
    },
    Uploaded {
        id: u64,
        result: Result<(), String>,
        name: String,
        summary: Option<String>,
    },
    Mutated {
        result: Result<(), String>,
        message: String,
    },
    Progress {
        id: u64,
        done: u64,
        total: u64,
    },
    /// Progress of a recursive folder download, including per-file bytes.
    TreeProgress {
        id: u64,
        files: u64,
        dirs: u64,
        current: String,
        done: u64,
        total: u64,
    },
    /// Progress of a recursive folder upload, including per-file bytes.
    UploadTreeProgress {
        id: u64,
        files: u64,
        dirs: u64,
        current: String,
        done: u64,
        total: u64,
    },
    /// Guided WinFsp installation finished. `Ok` carries a user-facing
    /// success message; `Err` explains why mounting remains unavailable.
    WinFspInstalled {
        result: Result<String, String>,
    },
    /// Result of the startup update check. `Ok` carries the parsed release;
    /// `Err` is a silent failure the UI only writes to the log.
    UpdateChecked {
        result: Result<ReleaseInfo, String>,
    },
}

/// Handle held by the application. `drain` is called from `App::update`.
pub struct Worker {
    jobs: Sender<Job>,
    events: Receiver<Event>,
    next_id: u64,
}

impl Worker {
    pub fn new(waker: Waker) -> Self {
        let (jobs, incoming) = channel::<Job>();
        let (events, receiver) = channel::<Event>();

        std::thread::Builder::new()
            .name("rustwebdavclient-worker".into())
            .spawn(move || {
                while let Ok(job) = incoming.recv() {
                    let output = execute(job, &events, &waker);
                    if let Some(event) = output {
                        let _ = events.send(event);
                    }
                    waker.wake();
                }
            })
            .expect("failed to spawn worker thread");

        Self {
            jobs,
            events: receiver,
            next_id: 0,
        }
    }

    pub fn submit(&mut self, job: Job) -> Result<(), ()> {
        self.jobs.send(job).map_err(|_| ())
    }

    pub fn drain(&self) -> Vec<Event> {
        self.events.try_iter().collect()
    }

    /// Allocate a monotonic id for a progress-bearing transfer.
    pub fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }
}

/// Minimum gap between two redraw requests caused by progress events.
/// Chunked transfers report every 64 KiB, so waking on every event would
/// repaint far more often than a human can observe.
const PROGRESS_WAKE_INTERVAL: Duration = Duration::from_millis(80);

/// Sends a progress event and requests a repaint at a bounded rate.
/// The waker only asks cpui for another frame; without calling it, the
/// events stay queued until the job finishes and the worker wakes once.
#[derive(Clone)]
struct ProgressNotifier {
    events: Sender<Event>,
    waker: Waker,
    interval: Duration,
    last_wake: Arc<Mutex<Option<Instant>>>,
}

impl ProgressNotifier {
    fn new(events: &Sender<Event>, waker: &Waker, interval: Duration) -> Self {
        Self {
            events: events.clone(),
            waker: waker.clone(),
            interval,
            last_wake: Arc::new(Mutex::new(None)),
        }
    }

    fn send(&self, event: Event) {
        let _ = self.events.send(event);
        let now = Instant::now();
        let mut last = self.last_wake.lock().unwrap_or_else(|err| err.into_inner());
        if last.is_none_or(|prev| now.duration_since(prev) >= self.interval) {
            *last = Some(now);
            drop(last);
            self.waker.wake();
        }
    }

    /// Builds an upload progress callback that reqwest can invoke on its own
    /// streaming thread while the worker waits for the PUT response.
    fn callback<F>(&self, build: F) -> Arc<dyn Fn(u64, u64) + Send + Sync>
    where
        F: Fn(u64, u64) -> Event + Send + Sync + 'static,
    {
        let notifier = self.clone();
        Arc::new(move |done, total| notifier.send(build(done, total)))
    }
}

fn execute(job: Job, events: &Sender<Event>, waker: &Waker) -> Option<Event> {
    let progress = ProgressNotifier::new(events, waker, PROGRESS_WAKE_INTERVAL);
    match job {
        Job::Connect(profile) => {
            let result = DavClient::connect(&profile);
            match result {
                Ok(client) => {
                    let listing = client.list("/", 1).map_err(|e| e.to_string());
                    if let Err(error) = &listing {
                        crate::diag::log_json("list-error", None, &format!("/: {error}"));
                    }
                    Some(Event::Connected {
                        result: Ok(Arc::new(client)),
                        listing: Some(listing),
                    })
                }
                Err(err) => {
                    let error = err.to_string();
                    crate::diag::log_json("connect-error", None, &error);
                    Some(Event::Connected {
                        result: Err(error),
                        listing: None,
                    })
                }
            }
        }
        Job::Probe { id, profile } => {
            // Same handshake as Connect, but no client/listing is kept. Keep
            // the error classification so an HTTP 401 is not reported as a
            // dead server.
            let result = DavClient::connect(&profile)
                .and_then(|client| client.list("/", 1).map(|_| ()))
                .map_err(|error: DavError| ProbeFailure {
                    category: error.category(),
                    error: error.to_string(),
                });
            if let Err(failure) = &result {
                crate::diag::log_json("probe-error", Some(&id), &failure.error);
            }
            Some(Event::Probed { id, result })
        }
        Job::ValidateSave { profile } => {
            let result = DavClient::connect(&profile)
                .and_then(|client| client.list("/", 1).map(|_| ()))
                .map_err(|error: DavError| ProbeFailure {
                    category: error.category(),
                    error: error.to_string(),
                });
            if let Err(failure) = &result {
                crate::diag::log_json("save-validate-error", None, &failure.error);
            }
            Some(Event::SaveValidated { result })
        }
        Job::List { client, path } => {
            let result = client.list(&path, 1).map_err(|e| e.to_string());
            if let Err(error) = &result {
                crate::diag::log_json("list-error", None, &format!("{path}: {error}"));
            }
            Some(Event::Listed(result))
        }
        Job::Download {
            id,
            client,
            remote,
            local,
            is_dir,
            cancel,
        } => {
            if is_dir {
                let result = download_tree(&client, &remote, &local, &cancel, |p| {
                    progress.send(Event::TreeProgress {
                        id,
                        files: p.files,
                        dirs: p.dirs,
                        current: p.current,
                        done: p.done,
                        total: p.total,
                    });
                });
                match result {
                    Ok(stats) => {
                        for failure in &stats.failures {
                            crate::diag::log_json(
                                "download-partial",
                                Some(&id.to_string()),
                                failure,
                            );
                        }
                        let root = stats.root.clone();
                        let summary = if stats.failures.is_empty() {
                            t!(
                                "status-tree-summary",
                                path = root.display().to_string(),
                                files = stats.files,
                                skipped = stats.skipped
                            )
                            .to_string()
                        } else {
                            t!(
                                "status-tree-partial",
                                path = root.display().to_string(),
                                files = stats.files,
                                skipped = stats.skipped,
                                failures = stats.failures.len()
                            )
                            .to_string()
                        };
                        Some(Event::Downloaded {
                            id,
                            result: Ok(root),
                            local,
                            summary: Some(summary),
                        })
                    }
                    Err(err) => {
                        let reason = err.to_string();
                        // Cancellation and depth/entry limits are deliberate
                        // bounds rather than errors, so they stay in the status
                        // bar only and are not written to the error log.
                        if matches!(&err, TreeError::Failed { .. }) {
                            crate::diag::log_json(
                                "download-tree-error",
                                Some(&id.to_string()),
                                &reason,
                            );
                        }
                        let summary = match &err {
                            TreeError::Cancelled => {
                                t!("status-download-cancelled").to_string()
                            }
                            TreeError::DepthLimit(limit) => {
                                let normalized = normalize(&remote);
                                let raw = file_name(&normalized);
                                let name = if raw.is_empty() {
                                    "download".to_owned()
                                } else {
                                    safe_segment(raw)
                                };
                                t!(
                                    "status-download-depth-limit",
                                    name = name,
                                    limit = *limit
                                )
                                .to_string()
                            }
                            _ => t!(
                                "status-tree-stopped",
                                path = local.display().to_string(),
                                error = &reason
                            )
                            .to_string(),
                        };
                        Some(Event::Downloaded {
                            id,
                            result: Err(reason),
                            local,
                            summary: Some(summary),
                        })
                    }
                }
            } else {
                let result = client
                    .download_cancellable(&remote, &local, &cancel, |done, total| {
                        progress.send(Event::Progress { id, done, total });
                    })
                    .map_err(|e| e.to_string());
                if let Err(error) = &result {
                    crate::diag::log_json(
                        "download-error",
                        Some(&id.to_string()),
                        &format!("{remote}: {error}"),
                    );
                }
                Some(Event::Downloaded {
                    id,
                    result: result.map(|_| local.clone()),
                    local,
                    summary: None,
                })
            }
        }
        Job::Upload {
            id,
            client,
            remote,
            local,
            is_dir,
            cancel,
        } => {
            let name = local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| remote.clone());
            if is_dir {
                let tree_progress: TreeProgressCallback = Arc::new({
                    let notifier = progress.clone();
                    move |p| {
                        notifier.send(Event::UploadTreeProgress {
                            id,
                            files: p.files,
                            dirs: p.dirs,
                            current: p.current,
                            done: p.done,
                            total: p.total,
                        });
                    }
                });
                let result = upload_tree(&client, &local, &remote, &cancel, tree_progress);
                match result {
                    Ok(stats) => {
                        for failure in &stats.failures {
                            crate::diag::log_json(
                                "upload-partial",
                                Some(&id.to_string()),
                                failure,
                            );
                        }
                        let summary = if stats.failures.is_empty() {
                            t!(
                                "status-upload-tree-summary",
                                path = stats.root.display().to_string(),
                                files = stats.files,
                                skipped = stats.skipped
                            )
                            .to_string()
                        } else {
                            t!(
                                "status-upload-tree-partial",
                                path = stats.root.display().to_string(),
                                files = stats.files,
                                skipped = stats.skipped,
                                failures = stats.failures.len()
                            )
                            .to_string()
                        };
                        Some(Event::Uploaded {
                            id,
                            result: Ok(()),
                            name,
                            summary: Some(summary),
                        })
                    }
                    Err(err) => {
                        let reason = err.to_string();
                        // See the download branch: cancellation and limits are
                        // not errors and are intentionally not logged.
                        if matches!(&err, TreeError::Failed { .. }) {
                            crate::diag::log_json(
                                "upload-tree-error",
                                Some(&id.to_string()),
                                &reason,
                            );
                        }
                        let summary = match &err {
                            TreeError::Cancelled => t!("status-upload-cancelled").to_string(),
                            TreeError::DepthLimit(limit) => t!(
                                "status-upload-depth-limit",
                                name = &name,
                                limit = *limit
                            )
                            .to_string(),
                            _ => t!(
                                "status-upload-tree-stopped",
                                path = local.display().to_string(),
                                error = &reason
                            )
                            .to_string(),
                        };
                        Some(Event::Uploaded {
                            id,
                            result: Err(reason),
                            name,
                            summary: Some(summary),
                        })
                    }
                }
            } else {
                let result = client.upload_cancellable(
                    &remote,
                    &local,
                    Arc::clone(&cancel),
                    progress.callback(move |done, total| Event::Progress { id, done, total }),
                );
                // Cancellation is intentional, not an error, so it stays out of
                // the error log but still produces a dedicated status message.
                let summary = if matches!(result, Err(DavError::Cancelled)) {
                    Some(t!("status-upload-single-cancelled").to_string())
                } else {
                    if let Err(error) = &result {
                        crate::diag::log_json(
                            "upload-error",
                            Some(&id.to_string()),
                            &format!("{remote}: {error}"),
                        );
                    }
                    None
                };
                Some(Event::Uploaded {
                    id,
                    result: result.map_err(|e| e.to_string()),
                    name,
                    summary,
                })
            }
        }
        Job::Mkdir { client, path } => {
            let name = path.clone();
            let result = client.mkdir(&path).map_err(|e| e.to_string());
            if let Err(error) = &result {
                crate::diag::log_json("mkdir-error", None, &format!("{path}: {error}"));
            }
            Some(Event::Mutated {
                result,
                message: t!("worker-created-folder", name = &name).to_string(),
            })
        }
        Job::Delete { client, path } => {
            let name = path.clone();
            let result = client.delete(&path).map_err(|e| e.to_string());
            if let Err(error) = &result {
                crate::diag::log_json("delete-error", None, &format!("{path}: {error}"));
            }
            Some(Event::Mutated {
                result,
                message: t!("worker-deleted", name = &name).to_string(),
            })
        }
        Job::Rename { client, from, to } => {
            let message = t!("worker-renamed", name = &to).to_string();
            let result = client.move_to(&from, &to, false).map_err(|e| e.to_string());
            if let Err(error) = &result {
                crate::diag::log_json("rename-error", None, &format!("{from} -> {to}: {error}"));
            }
            Some(Event::Mutated { result, message })
        }
        Job::InstallWinFsp {
            proxy,
            proxy_custom,
        } => {
            let result = winfsp_install::install(proxy, &proxy_custom);
            if let Err(error) = &result {
                crate::diag::log_json("winfsp-install-error", None, error);
            }
            Some(Event::WinFspInstalled { result })
        }
        Job::InstallWinFspLocal { path } => {
            let result = winfsp_install::install_from_local(&path);
            if let Err(error) = &result {
                crate::diag::log_json("winfsp-install-error", None, error);
            }
            Some(Event::WinFspInstalled { result })
        }
        Job::CheckUpdate {
            local_version,
            proxy,
            proxy_custom,
        } => {
            let result = update::check::latest(&local_version, proxy, &proxy_custom);
            Some(Event::UpdateChecked { result })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_reports_a_closed_worker_channel() {
        let (jobs, receiver) = channel::<Job>();
        let (_events, event_receiver) = channel::<Event>();
        drop(receiver);
        let worker = Worker {
            jobs,
            events: event_receiver,
            next_id: 0,
        };

        let mut worker = worker;
        assert!(
            worker
                .submit(Job::InstallWinFsp {
                    proxy: crate::config::ProxyPreset::Direct,
                    proxy_custom: String::new(),
                })
                .is_err()
        );
    }

    #[test]
    fn progress_notifier_coalesces_rapid_wakes() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let waker = Waker::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let (events, receiver) = channel::<Event>();
        let notifier = ProgressNotifier::new(&events, &waker, Duration::from_secs(60));
        for done in 0..10 {
            notifier.send(Event::Progress {
                id: 1,
                done,
                total: 10,
            });
        }
        assert_eq!(receiver.try_iter().count(), 10);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn progress_notifier_wakes_when_interval_elapses() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let waker = Waker::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let (events, _receiver) = channel::<Event>();
        let notifier = ProgressNotifier::new(&events, &waker, Duration::ZERO);
        for _ in 0..3 {
            notifier.send(Event::Progress {
                id: 1,
                done: 1,
                total: 3,
            });
        }
        assert_eq!(wakes.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn progress_callback_reports_from_another_thread() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let waker = Waker::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let (events, receiver) = channel::<Event>();
        let notifier = ProgressNotifier::new(&events, &waker, Duration::ZERO);
        let callback = notifier.callback(|done, total| Event::Progress { id: 7, done, total });
        std::thread::spawn(move || callback(512, 1024))
            .join()
            .expect("callback thread");
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert!(matches!(
            receiver.try_iter().next(),
            Some(Event::Progress {
                id: 7,
                done: 512,
                total: 1024
            })
        ));
    }
}
