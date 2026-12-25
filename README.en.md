# RustWebDavClient

> Chinese: [README.md](README.md)

## Description

RustWebDavClient is a lightweight WebDAV desktop client for Windows. It is written in Rust and uses the [cpui](https://github.com/DEEIX-AI/cpui) immediate-mode GUI framework, which renders on the CPU and has no GPU dependency.

Main features:

- Manage multiple WebDAV services with anonymous, Basic, and Bearer authentication.
- Browse remote directories, upload and download files, create folders, delete files or folders, and rename them.
- Mount a WebDAV service as a Windows network drive through WinFsp, with writeback support.
- Provide per-service "Auto Mount" and global "Mount on Startup"; a resident supervisor daemon handles crash recovery.
- Store configuration in `connections.json` beside the executable, with passwords and tokens encrypted through Windows DPAPI.
- Run the GUI as a single instance: a second launch exits silently, so multiple windows do not connect to the same service independently.
- Write runtime logs to `%USERPROFILE%\.RustWebDavClient\logs\YYYYMMDD.log` for troubleshooting mounts and writebacks; the **Service** menu includes **Open Logs** to open that folder.
- Manage UI text, error prefixes, and background logs with cpui Fluent i18n. Simplified Chinese (`locales/zh-CN/app.ftl`) and English (`locales/en-US/app.ftl`) are available and can be switched from the menu.

The default build does not include WinFsp network-drive support; it provides only the GUI and file browsing. Enable the `winfsp` feature to mount network drives.

## Interface Preview

The service list shows one WebDAV service per card. Badges and borders distinguish **mounted**, **not mounted**, and **failed** states; the right side of the menu bar switches between light and dark themes.

<p align="center">
  <img src="assets/screenshots/services-light.png" alt="Service list in light theme" width="49%" />
  <img src="assets/screenshots/services-dark.png" alt="Service list in dark theme" width="49%" />
</p>

The file browser and service configuration form. The table supports sorting, filtering, and column resizing; the configuration form uses a two-column layout that pairs address with authentication, server type with name, username with password, and drive letter with security options.

<p align="center">
  <img src="assets/screenshots/browser-light.png" alt="File browser" width="49%" />
  <img src="assets/screenshots/edit-light.png" alt="Service configuration" width="49%" />
</p>

## Advantages

The following figures come from actual build artifacts and runtime measurements on 2026-12-24, using a Windows x64 Release build. GUI figures were sampled four seconds after startup with three services configured and Auto Mount off for all of them, and the mount process was sampled after the drive letter became available.

| Metric | GUI process (idle) | Mount process (mounted) | Supervisor daemon (`--autostart`) |
| --- | --- | --- | --- |
| Executable size | about 10.9 MB | same as the GUI process | same as the GUI process |
| Working Set | 33.0 MB | 17.1 MB | 13.5 MB |
| Private Bytes | 5.8 MB | 4.4 MB | 3.1 MB |
| Handles / threads | 280 / 12 | 188 / 13 | 156 / 1 |

The three process roles are separated. The GUI consumes memory only while it runs in the foreground. Each mount point is hosted by its own process. The supervisor daemon exists only when Auto Mount is enabled; it is very light at about 3.1 MB of private bytes and remounts services after network recovery or a child-process crash.

- **Small program**: the single executable is about 10.9 MB. No installer is required, so it can be copied into any directory and run there. The configuration file sits beside the executable, which supports portable deployment and use across machines.
- **Few runtime dependencies**: the import table contains only Windows system DLLs and the MSVC runtime (`VCRUNTIME140.dll`, `api-ms-win-crt-*`). The program does not need Python, .NET, Java, or Node.js runtimes. It delay-loads `winfsp-x64.dll`; that DLL is not loaded when no network drive is mounted, and WinFsp does not need to be installed for file browsing alone.
- **Low memory usage**: the idle GUI uses about 5.8 MB of private committed memory and about 33 MB of Working Set. Working Set includes DLL pages shared with the system, while Private Bytes represents memory privately committed by the process.
- **No GPU dependency**: the GUI is based on the cpui immediate-mode framework and renders on the CPU, so it also works in remote desktop sessions, virtual machines, and other environments without graphics acceleration.
- **Resident only when needed**: the supervisor daemon is registered only when Auto Mount is enabled. File browsing alone does not create extra background processes.

## Build Guide

### Requirements

- Windows 10/11 x64.
- Rust 1.89 or newer; the project uses edition 2024.
- The default build can use either GNU or MSVC toolchains.
- Building WinFsp support requires the **C++ build tools** workload of Visual Studio Build Tools, the Windows 11 SDK, and `libclang.dll`.

### Default Build

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

The output is `target\release\RustWebDavClient.exe`. The program is linked as a GUI subsystem application, so a normal launch does not open a console window.

### WinFsp Network-Drive Build

```powershell
.\build-winfsp.ps1                    # Release build
.\build-winfsp.ps1 test               # Run tests with the winfsp feature
.\build-winfsp.ps1 -Lint              # Strict clippy checks
```

The script sets the MSVC `PATH`, `INCLUDE`, and `LIB` automatically, so switching the default rustup toolchain is unnecessary. The `winfsp-sys` dependency uses `bindgen`; if `libclang.dll` cannot be found during the build, extract `clang/native/libclang.dll` from the PyPI `libclang` wheel and place it at `%LOCALAPPDATA%\RustWebDavClient\libclang\libclang.dll`. The script then sets `LIBCLANG_PATH` automatically.

### GitHub Actions Builds

`.github/workflows/build.yml` builds only when a `v*` tag is pushed or when the workflow is triggered manually. Ordinary commits to `main` do not trigger a build, which avoids wasting build resources.

- The runner is fixed to `windows-2022`, which already includes Visual Studio 2022, the Windows SDK, and LLVM/libclang.
- The workflow runs format checking, clippy, tests, Release build, and artifact upload; a `v*` tag additionally creates a zip package and publishes a GitHub Release.
- `build.rs` locates `rc.exe` and `cvtres.exe` from `PATH` or common Visual Studio and SDK installation directories, so both local Build Tools and Enterprise installations in CI can embed the icon.
- The downloaded artifact contains only `RustWebDavClient.exe`; the program releases `winfsp-x64.dll` from embedded resources into the executable directory on the first mount.

### Version Source

The program version, including the file and product version in executable properties and the version shown in the About dialog, follows the Git tag. Manual edits to `Cargo.toml` are not required.

| Build method | Version source |
| --- | --- |
| Local `.\build-winfsp.ps1` | `git describe --tags --abbrev=0` gets the nearest `vMAJOR.MINOR.PATCH` tag to HEAD. If HEAD itself has a tag, the script uses that tag; otherwise, it inherits the latest release. The script injects the version into `Cargo.toml` and builds. A successful build keeps the injected version; a failed build restores the previous state. |
| Direct `cargo build` | Uses the version in `Cargo.toml`, which is the version left by the last script injection. |
| GitHub Actions | Uses the triggering `v*` tag with the `v` prefix removed and injects it through `RUSTWEBDAVCLIENT_VERSION`; a manual trigger uses the version in `Cargo.toml`. |

Key points:

- A version only needs to exist in history. After several commits following `v0.1.7`, a local build still produces `0.1.7`. The script additionally prints `HEAD is N commit(s) past v0.1.7` to remind the maintainer to create a new tag, and it does not fall back to the older version in `Cargo.toml`.
- When the repository has no `v*` tag, for example after a fresh clone without tags or before the first release, the script prints the red message `BUILD ABORTED: no version tag found` and exits with code `1`. It does not produce an executable with an incorrect version.
- A successful build does not restore the version. `Cargo.toml` and `Cargo.lock` keep the injected version, and `git status` shows changes in those two files so they can be committed together. Only a failed build rolls back, which prevents the workspace from remaining half-modified.
- The version is written to both Windows VERSIONINFO and the About dialog, so the two values always match. The `Compiling rustwebdavclient vX` line from Cargo shows the same version.
- In a local example, building when `v0.1.7` is on HEAD produces executable version `0.1.7`. After one more commit and another build, the version remains `0.1.7`, and the script reports that HEAD is one commit behind that tag.
- `build-winfsp.ps1` prints `Building version` with the source tag and `Embedded version` read from the executable after the build; the two values should match.
- Pushing a tag such as `git push origin v0.1.5` triggers the Actions build and creates the corresponding GitHub Release.

## Usage

### GUI

1. Run `RustWebDavClient.exe` to open the service list.
2. Click **Add Service**, then enter the WebDAV address, authentication method, service name, and drive letter. Enable the corresponding switch if the service should mount automatically at startup.
3. In a service card:
   - **Browse** opens the remote file browser, where files can be uploaded, downloaded, created, deleted, and renamed.
   - **Mount** and **Unmount** control the network drive.
   - **Configure** edits connection information.
   - The **Auto Mount** switch determines whether the service is mounted when the program starts or when the user logs in.
4. The toolbar's **Mount on Startup** option registers or removes the logon autostart entry. Its state comes from `autostart_enabled` in the configuration.
5. Manually unmounting a service also turns off that service's **Auto Mount** switch. Restoring Auto Mount requires turning the switch back on.

The configuration file `connections.json` sits beside the executable, which supports portable deployment. Passwords and Bearer tokens are saved in the encrypted form `enc:<hex>` and are bound to the current Windows user. Logs are stored in `%USERPROFILE%\.RustWebDavClient\logs`.

### WinFsp Requirements

Mounting a network drive requires the WinFsp driver to be installed on the system. At startup, the program checks for `bin\winfsp-x64.dll` under `Program Files (x86)\WinFsp` or `Program Files\WinFsp`. The `winfsp-x64.dll` released from embedded resources into the executable directory does not count as a system installation.

When WinFsp is missing, the service page shows a banner reading "WinFsp not found. Mounting and auto-mount are unavailable". Clicking **Open settings** opens the **About** dialog; the program no longer shows a first-launch guidance dialog. Mounting and Auto Mount stay disabled, while file browsing continues to work.

The **WinFsp download and install** section of the About dialog shows a badge for the **Installed**, **Not installed**, or **Installing** state and offers three actions:

- **Download & install**: downloads the pinned `winfsp-2.2.26323.msi` (WinFsp 2.2, official release page `https://github.com/winfsp/winfsp/releases/tag/v2.2`) beside the executable, verifies its fixed SHA-256 checksum, and runs an elevated silent `msiexec` install. A cached installer with the same name is reused directly. Exit code `0` or `3010` (reboot required) counts as success.
- **Official page**: opens the official release page in the browser for a manual download.
- **Local installer**: selects a local MSI file, verifies it against the same fixed SHA-256 checksum, and runs the same silent install flow. This offline action is useful when network downloads are blocked.

The **Accelerator proxy** section of the same dialog provides a URL prefix proxy shared by the built-in update check and the WinFsp MSI download. The options are Direct, `gh-proxy.com`, `gh-proxy.org`, `ghfast.top`, and a custom prefix. A custom prefix must start with `http://` or `https://`; invalid input falls back to Direct. `ghfast.top` applies only to the WinFsp download, so the update check stays direct under that option. Regardless of the selected proxy, a downloaded MSI is installed only after its fixed SHA-256 checksum matches.

### Command Line

The program has no console window. Results and errors appear in cpui dialogs, and detailed information is written to the logs.

| Argument | Description |
| --- | --- |
| No arguments | Start the GUI. |
| `--mount <drive> [--profile <id>]` | Mount as a network drive; without `--profile`, the last saved connection is used. |
| `--autostart` | Start the windowless resident supervisor used by the autostart entry; it waits for network readiness and supervises all services with Auto Mount enabled. |
| `--install-task` | Register the program to run at logon. |
| `--uninstall-task` | Remove the logon autostart entry. |

Examples:

```powershell
.\target\release\RustWebDavClient.exe
.\target\release\RustWebDavClient.exe --mount X: --profile svc_a1b2c3
.\target\release\RustWebDavClient.exe --install-task
.\target\release\RustWebDavClient.exe --uninstall-task
```

## Known Limitations

Folder downloads and uploads in file browsing mode have the following limitations:

- At most 10 levels of subdirectories are allowed below the selected root folder; the task stops when an 11th level is encountered.
- A single task processes at most 10,000 entries (files and folders combined); the task stops when that count is exceeded.
- Folder transfers traverse and transfer at the same time. When a limit is reached, files downloaded or uploaded earlier are kept rather than rolled back.
- Rerunning the same folder task skips files with the same name and size. The check compares file size only, not file content or modification time.
- The status bar provides **Cancel download** and **Cancel upload** buttons. Downloads respond to cancellation inside the read loop and use a `.part` temporary file that is atomically renamed on completion; uploads respond to cancellation at entry and file boundaries.
- When a limit is exceeded, the program suggests using a mounted drive; after mounting, the full directory tree can be accessed through the drive letter.

## Contributing

Bug reports and improvement suggestions are welcome. Before submitting code, please follow this process:

1. Create a separate branch from `main` and keep the change focused on one topic.
2. Add or update tests that match the behavior change; do not rely only on manual verification.
3. Before committing, run:
   - `cargo fmt --check`
   - `cargo clippy --all-targets -- -D warnings`; for WinFsp-related changes, run `.\build-winfsp.ps1 -Lint` instead.
   - `cargo test` or `.\build-winfsp.ps1 test`.
4. Explain the motivation, behavior changes, verification commands, and results in the commit message.
5. Do not commit `connections.json`, logs, MSI installers, generated executables or DLLs, or any credential and key files.
6. The `docs/` directory is not version-controlled and is intended for local development notes. Design documents that need to be shared should be included in the commit.
7. Every user-facing string, including UI text, error prefixes, and background logs, must be added to `locales/zh-CN/app.ftl` and referenced in code through `t!("message id")`; do not hard-code Chinese text in source files. Error classification must use structured categories and must not parse localized message text.

## License

The default build is released under the MIT License.

When the `winfsp` feature is enabled, the binary depends on GPL-3.0 `winfsp-rs` and WinFsp. Distribution must satisfy the corresponding open-source license obligations. Evaluate those requirements before closed-source or commercial distribution.
