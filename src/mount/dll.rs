//! Embedded WinFsp runtime DLL.
//!
//! The executable carries a copy of `winfsp-x64.dll` so a portable deployment
//! needs only the exe itself: the first mount releases the DLL next to the
//! running executable if it is not already there. No registry or installer is
//! involved, and an existing file is never overwritten (it may be in use by a
//! live mount).

use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use cpui::t;

const DLL_NAME: &str = "winfsp-x64.dll";
const EMBEDDED_DLL: &[u8] = include_bytes!("../../assets/winfsp-x64.dll");

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Release the DLL next to the running exe when missing.
pub(crate) fn ensure_dll() -> Result<(), String> {
    let exe = std::env::current_exe()
        .map_err(|e| t!("err-locate-exe", error = e.to_string()).to_string())?;
    let dir = exe
        .parent()
        .ok_or_else(|| t!("err-locate-exe-dir").to_string())?;
    write_if_missing(EMBEDDED_DLL, &dir.join(DLL_NAME))
}

/// Write `data` to `target` only when absent. A per-process temporary file
/// plus rename makes concurrent mount subprocesses safe: if another process
/// wins the race, we simply accept its copy.
fn write_if_missing(data: &[u8], target: &Path) -> Result<(), String> {
    if target.exists() {
        return Ok(());
    }

    let tmp = target.with_file_name(format!(
        "{DLL_NAME}.{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    if let Err(error) = fs::write(&tmp, data) {
        let _ = fs::remove_file(&tmp);
        return Err(t!(
            "err-release-dll",
            name = DLL_NAME,
            error = error.to_string()
        )
        .to_string());
    }
    match fs::rename(&tmp, target) {
        Ok(()) => Ok(()),
        Err(_) if target.exists() => {
            let _ = fs::remove_file(&tmp);
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(&tmp);
            Err(t!(
                "err-release-dll",
                name = DLL_NAME,
                error = error.to_string()
            )
            .to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "webdav-dll-test-{}-{}-{}",
            tag,
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn embedded_dll_is_a_pe_binary() {
        assert!(EMBEDDED_DLL.len() > 100_000);
        assert_eq!(&EMBEDDED_DLL[..2], b"MZ");
    }

    #[test]
    fn writes_when_missing_and_never_overwrites_existing() {
        let dir = temp_dir("basic");
        let target = dir.join(DLL_NAME);

        write_if_missing(EMBEDDED_DLL, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), EMBEDDED_DLL);

        fs::write(&target, b"keep me").unwrap();
        write_if_missing(EMBEDDED_DLL, &target).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"keep me".to_vec());

        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn concurrent_writers_leave_one_valid_dll() {
        let dir = temp_dir("concurrent");
        let target = dir.join(DLL_NAME);
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let target = target.clone();
                thread::spawn(move || write_if_missing(EMBEDDED_DLL, &target).unwrap())
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }

        assert_eq!(fs::read(&target).unwrap(), EMBEDDED_DLL);
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from(DLL_NAME)]);

        fs::remove_dir_all(dir).unwrap();
    }
}
