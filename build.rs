use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.ico");
    println!("cargo:rerun-if-env-changed=RUSTWEBDAVCLIENT_VERSION");

    // The tag-driven CI build overrides this via RUSTWEBDAVCLIENT_VERSION;
    // local builds keep using the version declared in Cargo.toml.
    let version = resolve_version();
    write_version_module(&version);

    // Embed the application icon into the exe so Explorer / taskbar show the
    // same icon as the cpui window. MSVC's rc.exe + cvtres.exe produce a COFF
    // object that both MSVC and GNU (self-contained) linkers accept.
    if let Some(object) = compile_icon_resource(&version) {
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

/// Version string used by both the embedded VERSIONINFO and the About dialog.
/// CI sets `RUSTWEBDAVCLIENT_VERSION` to the pushed tag (without the `v`)
/// so a tag alone is enough to produce a correctly versioned binary.
fn resolve_version() -> String {
    std::env::var("RUSTWEBDAVCLIENT_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_owned())
}

/// Generate a Rust constant consumed by the application. Keeping this in
/// OUT_DIR ensures the exe properties and the About dialog cannot diverge.
fn write_version_module(version: &str) {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    let path = out_dir.join("version.rs");
    let source = format!("pub const APP_VERSION: &str = {version:?};\n");
    std::fs::write(path, source).expect("failed to write version.rs");
}

/// Locate `rc.exe` and `cvtres.exe` from the installed Windows SDK / VS Build
/// Tools, then compile the icon and VERSIONINFO resources into a COFF object
/// in OUT_DIR. Cargo itself does not emit a Windows version resource, so the
/// crate version must be written into the RC script explicitly.
fn compile_icon_resource(version: &str) -> Option<PathBuf> {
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
    // FILEVERSION needs four numeric fields; versions are `major.minor.patch`.
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut pieces = core.split('.');
    let major = pieces.next().unwrap_or("0");
    let minor = pieces.next().unwrap_or("0");
    let patch = pieces.next().unwrap_or("0");
    let numeric_version = format!("{major},{minor},{patch},0");
    let rc_script = format!(
        "1 ICON \"{ico_win}\"\n\
         1 VERSIONINFO\n\
             FILEVERSION {numeric_version}\n\
             PRODUCTVERSION {numeric_version}\n\
             FILEFLAGSMASK 0x3fL\n\
             FILEOS 0x00040004L\n\
             FILETYPE 0x00000001L\n\
             FILESUBTYPE 0x00000000L\n\
         BEGIN\n\
             BLOCK \"StringFileInfo\"\n\
             BEGIN\n\
                 BLOCK \"040904b0\"\n\
                 BEGIN\n\
                     VALUE \"CompanyName\", \"Andy\"\n\
                     VALUE \"FileDescription\", \"RustWebDavClient - WebDAV desktop client\"\n\
                     VALUE \"FileVersion\", \"{version}\"\n\
                     VALUE \"InternalName\", \"RustWebDavClient\"\n\
                     VALUE \"LegalCopyright\", \"Andy\"\n\
                     VALUE \"OriginalFilename\", \"RustWebDavClient.exe\"\n\
                     VALUE \"ProductName\", \"RustWebDavClient\"\n\
                     VALUE \"ProductVersion\", \"{version}\"\n\
                 END\n\
             END\n\
             BLOCK \"VarFileInfo\"\n\
             BEGIN\n\
                 VALUE \"Translation\", 0x409, 1200\n\
             END\n\
         END\n"
    );
    std::fs::write(&rc, rc_script).ok()?;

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

/// Locate the SDK `rc.exe` and VS `cvtres.exe`.
///
/// Order matters: on developer machines and GitHub runners the MSVC dev
/// prompt puts both on PATH, so try that first. Fall back to scanning the
/// canonical install locations across VS editions (BuildTools locally,
/// Enterprise on GitHub runners) and VS versions (2022 and 18 / VS 2026).
fn find_resource_tools() -> Option<(PathBuf, PathBuf)> {
    if let (Some(rc), Some(cvtres)) = (find_on_path("rc.exe"), find_on_path("cvtres.exe")) {
        return Some((rc, cvtres));
    }

    // `ProgramFiles(x86)` contains parentheses, which some shells mangle.
    // Probe canonical locations directly instead of trusting the env var.
    let program_roots = [
        PathBuf::from("C:\\Program Files (x86)"),
        PathBuf::from("C:\\Program Files"),
    ];

    // Windows SDK: rc.exe lives under Windows Kits\10\bin\<ver>\x64.
    let rc = program_roots
        .iter()
        .filter_map(|root| newest_executable(&root.join("Windows Kits/10/bin"), "rc.exe"))
        .next()?;

    // MSVC toolset: cvtres.exe lives under VC\Tools\MSVC\<ver>\bin\Hostx64\x64.
    // Scan both Program Files roots, every common edition, and both VS 2022
    // ("2022") and VS 2026 ("18") install directories.
    let mut cvtres = None;
    'outer: for root in &program_roots {
        let vs_root = root.join("Microsoft Visual Studio");
        for version in ["2022", "18"] {
            for edition in ["Enterprise", "BuildTools", "Professional", "Community"] {
                let tool_root = vs_root.join(version).join(edition).join("VC/Tools/MSVC");
                if let Some(found) = newest_executable(&tool_root, "cvtres.exe") {
                    cvtres = Some(found);
                    break 'outer;
                }
            }
        }
    }
    Some((rc, cvtres?))
}

/// Find an executable on PATH without shelling out to `where`.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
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
        .find(|p| p.to_string_lossy().to_ascii_lowercase().contains("\\x64\\"))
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
