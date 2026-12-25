//! WinFsp runtime detection and guided installation.
//!
//! The application embeds `winfsp-x64.dll` for delay-loading, but that DLL
//! alone does not mean the WinFsp driver is installed. Mounting is only
//! available when a system-wide WinFsp installation exists in the standard
//! Program Files directories. This module owns that check plus the optional
//! download/silent-install flow used by the GUI.
//!
//! The MSI URL and digest are pinned to the official WinFsp stable release.
//! Downloaded bytes are verified against the SHA-256 published by the release
//! before anything is executed.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

use cpui::t;
use sha2::{Digest, Sha256};

use crate::config::ProxyPreset;

/// Official stable WinFsp 2026 (v2.2) release page, opened in the browser when
/// the user wants to download the installer manually.
pub const RELEASE_PAGE_URL: &str = "https://github.com/winfsp/winfsp/releases/tag/v2.2";

/// Official stable WinFsp 2026 (v2.2) MSI.
/// Source: https://github.com/winfsp/winfsp/releases/tag/v2.2 (verified 2026-12-06).
pub const MSI_URL: &str =
    "https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi";
pub const MSI_SHA256: &str = "36ce01f9eedbbe6842b7fb4bedc79d7d4f71983e8aceb6877b46a07b331c7e19";
pub const MSI_FILE_NAME: &str = "winfsp-2.2.26323.msi";

/// Standard locations of a system-wide WinFsp installation. The executable
/// directory is deliberately excluded: our own embedded DLL is not an
/// installation and must not enable mounting.
fn candidate_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Some(root) = std::env::var_os(key) {
            dirs.push(PathBuf::from(root).join("WinFsp"));
        }
    }
    dirs.push(PathBuf::from(r"C:\Program Files (x86)\WinFsp"));
    dirs.push(PathBuf::from(r"C:\Program Files\WinFsp"));
    dirs
}

/// True when WinFsp is installed system-wide.
///
/// `RUST_WEBDAV_CLIENT_SIMULATE_NO_WINFSP=1` forces a missing result so the guided
/// installation flow can be exercised on a machine that already has WinFsp.
/// It is only a test hook; normal runs never set it.
pub fn is_installed() -> bool {
    if std::env::var_os("RUST_WEBDAV_CLIENT_SIMULATE_NO_WINFSP").is_some() {
        return false;
    }
    candidate_dirs()
        .iter()
        .any(|dir| dir.join("bin").join("winfsp-x64.dll").is_file())
}

/// Where the downloaded installer is cached. Keeping it beside the exe makes
/// the download reusable and visible to the user.
pub fn installer_path() -> PathBuf {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("RustWebDavClient.exe"));
    exe.parent()
        .unwrap_or_else(|| Path::new("."))
        .join(MSI_FILE_NAME)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

/// Verify a download before executing it. The expected value comes from the
/// signed GitHub release notes, never from the response itself.
fn verify_digest(bytes: &[u8], expected: &str) -> Result<(), String> {
    let actual = sha256_hex(bytes);
    if actual.eq_ignore_ascii_case(expected) {
        Ok(())
    } else {
        Err(t!("err-hash-mismatch", expected = expected, actual = &actual).to_string())
    }
}

/// Verify the pinned digest and cache the bytes beside the executable.
fn save_verified(bytes: &[u8]) -> Result<PathBuf, String> {
    verify_digest(bytes, MSI_SHA256)?;
    let path = installer_path();
    std::fs::write(&path, bytes)
        .map_err(|error| t!("err-save-package", error = error.to_string()).to_string())?;
    Ok(path)
}

/// Download the pinned MSI into the exe directory after verifying its hash.
/// The configured accelerator prefix is applied to the original GitHub URL;
/// the fixed SHA-256 still rejects any altered response.
pub fn download_installer(proxy: ProxyPreset, proxy_custom: &str) -> Result<PathBuf, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
        .map_err(|error| t!("err-create-client", error = error.to_string()).to_string())?;
    let url = proxy.proxied_url(proxy_custom, MSI_URL, false);
    let response = client
        .get(&url)
        .send()
        .map_err(|error| t!("err-download-winfsp", error = error.to_string()).to_string())?;
    let status = response.status();
    if !status.is_success() {
        return Err(t!("err-download-http", status = status.as_u16()).to_string());
    }
    let bytes = response
        .bytes()
        .map_err(|error| t!("err-read-package", error = error.to_string()).to_string())?;
    save_verified(&bytes)
}

/// msiexec arguments for a fully unattended install. `REBOOT=ReallySuppress`
/// prevents an automatic restart; exit code 3010 still means success.
fn silent_install_args(path: &Path) -> String {
    format!(
        "/i \"{}\" /qn /norestart REBOOT=ReallySuppress",
        path.to_string_lossy()
    )
}

/// Escape a value for a PowerShell single-quoted string.
fn powershell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Run the MSI silently with elevation. PowerShell's `-Verb RunAs` triggers
/// the standard UAC prompt for a non-elevated user; `CREATE_NO_WINDOW` keeps
/// the helper itself invisible because all feedback is rendered by the GUI.
fn install_elevated(path: &Path) -> Result<(), String> {
    let args = silent_install_args(path);
    let script = format!(
        "$p = Start-Process -FilePath 'msiexec.exe' -ArgumentList {} -Verb RunAs -Wait -PassThru; if ($p) {{ exit $p.ExitCode }} else {{ exit 1 }}",
        powershell_quote(&args)
    );
    let mut command = Command::new("powershell.exe");
    command.args(["-NoProfile", "-NonInteractive", "-Command", &script]);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let status = command
        .status()
        .map_err(|error| t!("err-launch-installer", error = error.to_string()).to_string())?;
    let code = status.code().unwrap_or(1);
    // 0 = success, 3010 = success but a reboot is required.
    if code == 0 || code == 3010 {
        Ok(())
    } else {
        Err(t!("err-installer-exit", code = code).to_string())
    }
}

/// Execute the cached installer silently and report the outcome.
fn finish_install() -> Result<String, String> {
    install_elevated(&installer_path())?;
    if is_installed() {
        Ok(cpui::t!("winfsp-install-done").to_string())
    } else {
        Ok(cpui::t!("winfsp-install-reboot").to_string())
    }
}

/// Download (if needed) and silently install WinFsp. A cached MSI is reused
/// so a failed install can be retried without downloading again.
pub fn install(proxy: ProxyPreset, proxy_custom: &str) -> Result<String, String> {
    let path = installer_path();
    if !path.is_file() {
        download_installer(proxy, proxy_custom)?;
    }
    finish_install()
}

/// Verify a user-selected local MSI against the pinned digest, cache it, and
/// run the same silent install flow. This is the offline fallback when every
/// proxy is unreachable.
pub fn install_from_local(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|error| t!("err-read-package", error = error.to_string()).to_string())?;
    save_verified(&bytes)?;
    finish_install()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{
        MSI_FILE_NAME, MSI_SHA256, MSI_URL, installer_path, powershell_quote, silent_install_args,
        verify_digest,
    };

    #[test]
    fn pinned_release_has_expected_metadata() {
        assert!(MSI_URL.ends_with(MSI_FILE_NAME));
        assert_eq!(MSI_SHA256.len(), 64);
        assert!(MSI_SHA256.bytes().all(|b| b.is_ascii_hexdigit()));
    }

    #[test]
    fn digest_check_accepts_correct_hash_only() {
        // SHA-256("abc")
        let bytes = b"abc";
        let expected = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert!(verify_digest(bytes, expected).is_ok());
        assert!(verify_digest(bytes, &expected.to_uppercase()).is_ok());
        assert!(verify_digest(b"abd", expected).is_err());
    }

    #[test]
    fn silent_args_quote_installer_path() {
        let path = Path::new(r"C:\Program Files\RustWebDavClient\winfsp.msi");
        assert_eq!(
            silent_install_args(path),
            "/i \"C:\\Program Files\\RustWebDavClient\\winfsp.msi\" /qn /norestart REBOOT=ReallySuppress"
        );
    }

    #[test]
    fn powershell_quote_escapes_single_quotes() {
        assert_eq!(powershell_quote("a'b"), "'a''b'");
    }

    #[test]
    fn cached_installer_sits_next_to_executable() {
        let path = installer_path();
        assert_eq!(
            path.file_name().and_then(|n| n.to_str()),
            Some(MSI_FILE_NAME)
        );
        assert_eq!(
            path.parent(),
            std::env::current_exe().expect("exe path").parent()
        );
    }
}
