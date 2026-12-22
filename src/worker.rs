//! Background job runner.
//!
//! cpui is immediate-mode: the UI is a pure function of application state.
//! Network calls therefore run on one dedicated thread and report back through
//! an mpsc channel, waking the event loop with `Waker` so the next frame picks
//! up the result. No locks are shared with the UI thread.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use cpui::{Waker, t};

use crate::mount::winfsp_install;
use crate::update::{self, ReleaseInfo};
use crate::webdav::{ConnectionProfile, DavClient, DavError, DavItem, ErrorCategory};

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
    },
    Upload {
        id: u64,
        client: Arc<DavClient>,
        remote: String,
        local: PathBuf,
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
    InstallWinFsp,
    /// One-shot GitHub release check. The UI submits this once on startup;
    /// failures are logged and never shown to the user. The local version is
    /// passed in so the worker needs no dependency on the app module.
    CheckUpdate {
        local_version: String,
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
        result: Result<PathBuf, String>,
        local: PathBuf,
    },
    Uploaded {
        result: Result<(), String>,
        name: String,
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
                    let output = execute(job, &events);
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

fn execute(job: Job, events: &Sender<Event>) -> Option<Event> {
    match job {
        Job::Connect(profile) => {
            let result = DavClient::connect(&profile);
            match result {
                Ok(client) => {
                    let listing = client.list("/", 1).map_err(|e| e.to_string());
                    Some(Event::Connected {
                        result: Ok(Arc::new(client)),
                        listing: Some(listing),
                    })
                }
                Err(err) => Some(Event::Connected {
                    result: Err(err.to_string()),
                    listing: None,
                }),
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
            Some(Event::Probed { id, result })
        }
        Job::ValidateSave { profile } => {
            let result = DavClient::connect(&profile)
                .and_then(|client| client.list("/", 1).map(|_| ()))
                .map_err(|error: DavError| ProbeFailure {
                    category: error.category(),
                    error: error.to_string(),
                });
            Some(Event::SaveValidated { result })
        }
        Job::List { client, path } => {
            let result = client.list(&path, 1).map_err(|e| e.to_string());
            Some(Event::Listed(result))
        }
        Job::Download {
            id,
            client,
            remote,
            local,
        } => {
            let result = client
                .download(&remote, &local, |done, total| {
                    let _ = events.send(Event::Progress { id, done, total });
                })
                .map_err(|e| e.to_string());
            Some(Event::Downloaded {
                result: result.map(|_| local.clone()),
                local,
            })
        }
        Job::Upload {
            id,
            client,
            remote,
            local,
        } => {
            let name = local
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| remote.clone());
            let result = client
                .upload(&remote, &local, |done, total| {
                    let _ = events.send(Event::Progress { id, done, total });
                })
                .map_err(|e| e.to_string());
            Some(Event::Uploaded { result, name })
        }
        Job::Mkdir { client, path } => {
            let name = path.clone();
            let result = client.mkdir(&path).map_err(|e| e.to_string());
            Some(Event::Mutated {
                result,
                message: t!("worker-created-folder", name = &name).to_string(),
            })
        }
        Job::Delete { client, path } => {
            let name = path.clone();
            let result = client.delete(&path).map_err(|e| e.to_string());
            Some(Event::Mutated {
                result,
                message: t!("worker-deleted", name = &name).to_string(),
            })
        }
        Job::Rename { client, from, to } => {
            let message = t!("worker-renamed", name = &to).to_string();
            let result = client.move_to(&from, &to, false).map_err(|e| e.to_string());
            Some(Event::Mutated { result, message })
        }
        Job::InstallWinFsp => Some(Event::WinFspInstalled {
            result: winfsp_install::install(),
        }),
        Job::CheckUpdate { local_version } => {
            let result = update::check::latest(&local_version);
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
        assert!(worker.submit(Job::InstallWinFsp).is_err());
    }
}
