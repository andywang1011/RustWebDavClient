use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.ico");

    // Embed the application icon into the exe so Explorer / taskbar show the
    // same icon as the cpui window. MSVC's rc.exe + cvtres.exe produce a COFF
    // object that both MSVC and GNU (self-contained) linkers accept.
    if let Some(object) = compile_icon_resource() {
        println!("cargo:rustc-link-arg={}", object.display());
    } else {
        println!("cargo:warning=Windows SDK resource tools not found; exe icon not embedded");
    }

    #[cfg(feature = "winfsp")]
    {
        // winfsp-rs requires delay-loaded linking to winfsp-<arch>.dll.
        winfsp::build::winfsp_link_delayload();
    }
}

/// Locate `rc.exe` and `cvtres.exe` from the installed Windows SDK / VS Build
/// Tools, then compile `assets/app.ico` into a COFF object in OUT_DIR.
fn compile_icon_resource() -> Option<PathBuf> {
    if !cfg!(target_os = "windows") {
        return None;
    }

    let ico = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/app.ico");
    if !ico.is_file() {
        return None;
    }

    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR")?);
    let rc = out_dir.join("app.rc");
    let res = out_dir.join("app.res");
    let obj = out_dir.join("app_icon.res.o");

    // rc.exe interprets backslashes in quoted strings as C-style escapes, so
    // write the path with doubled separators (and forward slashes as fallback).
    let ico_win = ico.to_string_lossy().replace('\\', "\\\\");
    std::fs::write(&rc, format!("1 ICON \"{ico_win}\"\n")).ok()?;

    let (rc_exe, cvtres_exe) = find_resource_tools()?;

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg(format!("/fo{}", res.display()))
        .arg(&rc)
        .status()
        .ok()?;
    if !status.success() || !res.is_file() {
        return None;
    }

    let status = Command::new(&cvtres_exe)
        .arg("/nologo")
        .arg("/machine:x64")
        .arg(format!("/out:{}", obj.display()))
        .arg(&res)
        .status()
        .ok()?;
    if !status.success() || !obj.is_file() {
        return None;
    }

    Some(obj)
}

/// Search Program Files for the newest SDK `rc.exe` and VS `cvtres.exe`.
/// The build script runs on Windows only; this returns None elsewhere.
fn find_resource_tools() -> Option<(PathBuf, PathBuf)> {
    // `ProgramFiles(x86)` contains parentheses, which some shells mangle.
    // Probe canonical locations directly instead of trusting the env var.
    let candidates = [
        PathBuf::from("C:\\Program Files (x86)"),
        PathBuf::from("C:\\Program Files"),
    ];
    let program_files_x86 = candidates
        .iter()
        .find(|p| p.join("Windows Kits/10/bin").is_dir())
        .cloned()?;

    let rc_root = program_files_x86.join("Windows Kits/10/bin");
    let cvtres_root =
        program_files_x86.join("Microsoft Visual Studio/2022/BuildTools/VC/Tools/MSVC");
    let rc = newest_executable(&rc_root, "rc.exe")?;
    let cvtres = newest_executable(&cvtres_root, "cvtres.exe")?;
    Some((rc, cvtres))
}

/// Walk a tool root and return the newest matching executable. Prefer the
/// x64 variant when the SDK ships arm64/x64/x86 copies; version directories
/// otherwise sort naturally by path.
fn newest_executable(root: &Path, name: &str) -> Option<PathBuf> {
    let mut found = Vec::new();
    collect_executables(root, name, &mut found, 0);
    found.sort();
    found
        .iter()
        .rev()
        .find(|p| p.to_string_lossy().contains("\\x64\\"))
        .cloned()
        .or_else(|| found.last().cloned())
}

fn collect_executables(dir: &Path, name: &str, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_executables(&path, name, out, depth + 1);
        } else if path.file_name().and_then(|n| n.to_str()) == Some(name) {
            out.push(path);
        }
    }
}
