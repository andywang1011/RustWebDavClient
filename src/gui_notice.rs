//! GUI notice queue for headless processes.
//!
//! A running GUI owns the single-instance mutex, so helper processes (mount
//! children, the supervisor, the write-back retry thread) can detect it. When
//! they would otherwise post a Windows system notification, they drop a JSON
//! note into a spool directory instead. The GUI drains that directory on its
//! scan cadence and shows each note as a toast, so a user with the window open
//! gets one in-app message rather than a duplicate system notification.
//!
//! Nothing is written unless a GUI is present; the caller makes that decision
//! through `diag`'s shared routing function. Each file is written atomically
//! (temp file + rename) so the GUI never parses a partial document.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::message_window::MessageKind;

/// A notice left by a headless process for the running GUI to display.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    /// Unique identity, used as the toast key so two notes never rewrite one
    /// another even when they are queued in the same millisecond.
    pub id: String,
    pub kind: MessageKind,
    pub title: String,
    pub body: String,
    /// Milliseconds since the Unix epoch, used to expire abandoned notes.
    pub ts: u64,
}

/// Notes older than this are discarded. A GUI that was closed before it could
/// drain its queue must not replay stale warnings on a later launch.
pub const NOTICE_TTL: Duration = Duration::from_secs(120);

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Directory holding queued notices, alongside the mount status files.
pub fn notices_dir() -> PathBuf {
    crate::mount::status::spool_dir().join("notices")
}

fn notice_path_at(dir: &Path, ts: u64, seq: u64) -> PathBuf {
    dir.join(format!("{ts}-{seq}.json"))
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Queue one notice for the GUI. Writes go to `dir` directly so tests can use
/// a temporary directory; production callers use `post`.
pub fn post_at(dir: &Path, kind: MessageKind, title: &str, body: &str, now: u64) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let notice = Notice {
        id: format!("{now}-{seq}"),
        kind,
        title: title.to_owned(),
        body: body.to_owned(),
        ts: now,
    };
    let payload = serde_json::to_vec(&notice)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let target = notice_path_at(dir, now, seq);
    // A unique sibling keeps concurrent writers from reading each other's
    // partial data; the rename publishes the file in one step.
    let tmp = dir.join(format!("{now}-{seq}.tmp"));
    fs::write(&tmp, &payload)?;
    if let Err(error) = fs::rename(&tmp, &target) {
        let _ = fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

/// Queue one notice using the current time and the shared spool directory.
pub fn post(kind: MessageKind, title: &str, body: &str) -> io::Result<()> {
    post_at(&notices_dir(), kind, title, body, now_millis())
}

/// Read and remove every queued notice, oldest first. Expired notes and
/// unreadable files are removed too, so a crash cannot leave a backlog that a
/// later GUI launch would replay.
pub fn drain_at(dir: &Path, now: u64) -> Vec<Notice> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let ttl_ms = NOTICE_TTL.as_millis() as u64;
    let mut notices = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let parsed = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Notice>(&text).ok());
        let fresh = parsed
            .as_ref()
            .is_some_and(|notice| now.abs_diff(notice.ts) < ttl_ms);
        let _ = fs::remove_file(&path);
        if let Some(notice) = parsed.filter(|_| fresh) {
            notices.push(notice);
        }
    }
    notices.sort_by(|a, b| a.ts.cmp(&b.ts).then_with(|| a.id.cmp(&b.id)));
    notices
}

/// Drain the shared spool directory.
pub fn drain() -> Vec<Notice> {
    drain_at(&notices_dir(), now_millis())
}

#[cfg(test)]
mod tests {
    use super::{MessageKind, NOTICE_TTL, drain_at, post_at};

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "rwdc-gui-notice-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ))
    }

    #[test]
    fn notice_survives_queue_and_drain() {
        let dir = temp_dir("roundtrip");
        post_at(
            &dir,
            MessageKind::Warning,
            "写回失败",
            "服务器拒绝写入",
            1_000,
        )
        .expect("post should succeed");

        let notices = drain_at(&dir, 2_000);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].title, "写回失败");
        assert_eq!(notices[0].body, "服务器拒绝写入");
        assert_eq!(notices[0].kind, MessageKind::Warning);
        assert!(notices[0].id.contains("1000-"));

        // A drain consumes the queue; a second drain finds nothing.
        assert!(drain_at(&dir, 2_000).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expired_notice_is_discarded() {
        let dir = temp_dir("expired");
        post_at(&dir, MessageKind::Error, "旧消息", "过期", 1_000).expect("post should succeed");
        let now = 1_000 + NOTICE_TTL.as_millis() as u64 + 1;
        assert!(drain_at(&dir, now).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn notices_are_drained_oldest_first() {
        let dir = temp_dir("order");
        post_at(&dir, MessageKind::Info, "先", "一", 1_000).expect("post should succeed");
        post_at(&dir, MessageKind::Error, "后", "二", 3_000).expect("post should succeed");
        let notices = drain_at(&dir, 4_000);
        assert_eq!(notices.len(), 2);
        assert_eq!(notices[0].title, "先");
        assert_eq!(notices[1].title, "后");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
