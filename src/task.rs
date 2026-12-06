//! Logon-triggered auto-start registration.
//!
//! Primary path: the Task Scheduler COM API (`ITaskService`), in-process, so
//! no `schtasks.exe` child is spawned. Some managed machines deny task
//! creation entirely (`E_ACCESSDENIED` from both the CLI and COM); on those,
//! we fall back to the per-user `HKCU\...\Run` registry value, which needs no
//! elevation and still launches `--autostart` at logon.
//!
//! `install` reports which backend succeeded; `uninstall` clears both so no
//! stale entry survives a backend change.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;

use cpui::t;

use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
};
use windows::Win32::System::TaskScheduler::{
    ITaskService, TASK_CREATE_OR_UPDATE, TASK_LOGON_INTERACTIVE_TOKEN, TaskScheduler,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{BSTR, PCWSTR};

pub const TASK_NAME: &str = "RustWebDavClient AutoMount";
/// Old identity kept only so renaming the product does not leave a second
/// logon entry behind after upgrade.
const LEGACY_TASK_NAME: &str = "WebDAV Client AutoMount";
const RUN_VALUE: &str = "RustWebDavClientAutoMount";
const LEGACY_RUN_VALUE: &str = "WebDAVClientAutoMount";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Escape the five XML predefined entities so an exe path containing `&`,
/// `<` or quotes cannot corrupt the task definition.
fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Current user in `DOMAIN\NAME` form, used to scope the logon trigger.
/// A logon trigger without an explicit user means "any user" and requires
/// administrative rights — that is why the previous COM registration failed
/// with `0x80070005` for a standard user.
fn current_user() -> String {
    let domain = std::env::var("USERDOMAIN").unwrap_or_default();
    let name = std::env::var("USERNAME").unwrap_or_default();
    if domain.is_empty() {
        name
    } else {
        format!("{domain}\\{name}")
    }
}

/// Task Scheduler XML: a logon trigger running `"<exe>" --autostart` as the
/// current, non-elevated user. `InteractiveToken` needs no stored password.
fn task_xml(exe: &str, user: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\
<RegistrationInfo><Description>RustWebDavClient auto-mount on logon</Description></RegistrationInfo>\
<Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{}</UserId></LogonTrigger></Triggers>\
<Principals><Principal id=\"Author\"><LogonType>InteractiveToken</LogonType>\
<RunLevel>LeastPrivilege</RunLevel></Principal></Principals>\
<Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\
<DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\
<StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\
<AllowHardTerminate>true</AllowHardTerminate><StartWhenAvailable>true</StartWhenAvailable>\
<RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\
<ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Enabled>true</Enabled></Settings>\
<Actions Context=\"Author\"><Exec><Command>{}</Command>\
<Arguments>--autostart</Arguments></Exec></Actions>\
</Task>",
        xml_escape(user),
        xml_escape(exe)
    )
}

/// The command line stored for both backends: quoted exe path + flag.
fn autostart_command(exe: &OsStr) -> String {
    format!("\"{}\" --autostart", exe.to_string_lossy())
}

/// Register the task through COM. Caller owns COM init.
unsafe fn register_via_com(xml: &str) -> Result<(), String> {
    let service: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_ALL) }
        .map_err(|error| format!("{error}"))?;
    let empty = VARIANT::default();
    unsafe {
        service
            .Connect(&empty, &empty, &empty, &empty)
            .map_err(|error| format!("{error}"))?;
        let folder = service
            .GetFolder(&BSTR::from("\\"))
            .map_err(|error| format!("{error}"))?;
        folder
            .RegisterTask(
                &BSTR::from(TASK_NAME),
                &BSTR::from(xml),
                TASK_CREATE_OR_UPDATE.0,
                &VARIANT::default(),
                &VARIANT::default(),
                TASK_LOGON_INTERACTIVE_TOKEN,
                &VARIANT::default(),
            )
            .map_err(|error| format!("{error}"))?;
    }
    Ok(())
}

/// Delete the task through COM. Caller owns COM init.
unsafe fn delete_via_com(name: &str) -> Result<(), String> {
    let service: ITaskService = unsafe { CoCreateInstance(&TaskScheduler, None, CLSCTX_ALL) }
        .map_err(|error| format!("{error}"))?;
    let empty = VARIANT::default();
    unsafe {
        service
            .Connect(&empty, &empty, &empty, &empty)
            .map_err(|error| format!("{error}"))?;
        let folder = service
            .GetFolder(&BSTR::from("\\"))
            .map_err(|error| format!("{error}"))?;
        folder
            .DeleteTask(&BSTR::from(name), 0)
            .map_err(|error| format!("{error}"))?;
    }
    Ok(())
}

/// Write the per-user Run value (fallback when Task Scheduler is locked down).
fn write_run_value(command: &str) -> Result<(), String> {
    let key_path: Vec<u16> = OsStr::new(RUN_KEY).encode_wide().chain(Some(0)).collect();
    let value_name: Vec<u16> = OsStr::new(RUN_VALUE).encode_wide().chain(Some(0)).collect();
    let data: Vec<u16> = OsStr::new(command).encode_wide().chain(Some(0)).collect();
    // REG_SZ is UTF-16LE; RegSetValueExW takes a byte slice.
    let data_bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2) };
    unsafe {
        let mut key = Default::default();
        let result = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_path.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        );
        if result != windows::Win32::Foundation::ERROR_SUCCESS {
            return Err(t!("task-registry-open-failed", error = format!("{result:?}")).to_string());
        }
        let result = RegSetValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            REG_SZ,
            Some(data_bytes),
        );
        let _ = RegCloseKey(key);
        if result != windows::Win32::Foundation::ERROR_SUCCESS {
            return Err(
                t!("task-registry-write-failed", error = format!("{result:?}")).to_string(),
            );
        }
    }
    Ok(())
}

/// Remove the per-user Run value. A missing value is treated as success.
fn remove_run_value(name: &str) -> Result<(), String> {
    let key_path: Vec<u16> = OsStr::new(RUN_KEY).encode_wide().chain(Some(0)).collect();
    let value_name: Vec<u16> = OsStr::new(name).encode_wide().chain(Some(0)).collect();
    unsafe {
        let mut key = Default::default();
        let result = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(key_path.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        );
        if result != windows::Win32::Foundation::ERROR_SUCCESS {
            return Err(t!("task-registry-open-failed", error = format!("{result:?}")).to_string());
        }
        let result = RegDeleteValueW(key, PCWSTR(value_name.as_ptr()));
        let _ = RegCloseKey(key);
        if result != windows::Win32::Foundation::ERROR_SUCCESS
            && result != windows::Win32::Foundation::ERROR_FILE_NOT_FOUND
        {
            return Err(
                t!("task-registry-delete-failed", error = format!("{result:?}")).to_string(),
            );
        }
    }
    Ok(())
}

/// Drop the identities used before the project rename. Without this, an
/// upgraded machine could keep both logon entries and start two supervisors.
fn remove_legacy_entries() {
    unsafe {
        if CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().is_ok() {
            let _ = delete_via_com(LEGACY_TASK_NAME);
            CoUninitialize();
        }
    }
    let _ = remove_run_value(LEGACY_RUN_VALUE);
}

/// Register auto-start: Task Scheduler COM first, registry Run fallback.
pub fn install() -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|error| t!("err-locate-exe", error = error.to_string()).to_string())?;
    let user = current_user();
    let xml = task_xml(&exe.to_string_lossy(), &user);
    let command = autostart_command(exe.as_os_str());

    let com_error: String = unsafe {
        let init = match CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() {
            Ok(()) => match register_via_com(&xml) {
                Ok(()) => {
                    CoUninitialize();
                    remove_legacy_entries();
                    return Ok(
                        t!("task-registered", name = TASK_NAME, command = &command).to_string()
                    );
                }
                Err(error) => error,
            },
            Err(error) => error.to_string(),
        };
        CoUninitialize();
        init
    };

    // COM path failed (common on locked-down machines) — fall back to Run key.
    write_run_value(&command)?;
    remove_legacy_entries();
    Ok(t!("task-com-fallback", error = &com_error, command = &command).to_string())
}

/// Remove auto-start from both the Task Scheduler and the Run key.
pub fn uninstall() -> Result<String, String> {
    let mut com_note = String::new();
    unsafe {
        match CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() {
            Ok(()) => {
                if let Err(error) = delete_via_com(TASK_NAME) {
                    com_note = t!("task-com-note", error = &error).to_string();
                }
                // A missing legacy task is normal; cleanup is best-effort.
                let _ = delete_via_com(LEGACY_TASK_NAME);
            }
            Err(error) => com_note = t!("task-com-note", error = &error.to_string()).to_string(),
        }
        CoUninitialize();
    }
    remove_run_value(RUN_VALUE)?;
    let _ = remove_run_value(LEGACY_RUN_VALUE);
    Ok(t!("task-uninstalled", note = &com_note).to_string())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::{
        LEGACY_RUN_VALUE, LEGACY_TASK_NAME, RUN_VALUE, TASK_NAME, autostart_command, task_xml,
    };

    #[test]
    fn task_xml_has_logon_trigger_and_autostart_argument() {
        let xml = task_xml(r"C:\Program Files\RustWebDavClient\app.exe", r"CORP\alice");
        assert!(xml.contains("<LogonTrigger>"));
        assert!(xml.contains("<UserId>CORP\\alice</UserId>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType>"));
        assert!(xml.contains("<Command>C:\\Program Files\\RustWebDavClient\\app.exe</Command>"));
        assert!(xml.contains("<Arguments>--autostart</Arguments>"));
        assert!(xml.contains("version=\"1.2\""));
    }

    #[test]
    fn task_xml_escapes_special_characters_in_path() {
        let xml = task_xml(r"D:\A&B\app.exe", r"CORP\a&b");
        assert!(xml.contains("<Command>D:\\A&amp;B\\app.exe</Command>"));
        assert!(xml.contains("<UserId>CORP\\a&amp;b</UserId>"));
        assert!(!xml.contains("<Command>D:\\A&B"));
    }

    #[test]
    fn autostart_command_quotes_path_and_appends_flag() {
        assert_eq!(
            autostart_command(OsStr::new(r"C:\Program Files\RustWebDavClient\app.exe")),
            r#""C:\Program Files\RustWebDavClient\app.exe" --autostart"#
        );
    }

    #[test]
    fn autostart_identity_is_stable() {
        assert_eq!(TASK_NAME, "RustWebDavClient AutoMount");
        assert_eq!(RUN_VALUE, "RustWebDavClientAutoMount");
        // These names are only used for upgrade cleanup and must not drift.
        assert_eq!(LEGACY_TASK_NAME, "WebDAV Client AutoMount");
        assert_eq!(LEGACY_RUN_VALUE, "WebDAVClientAutoMount");
    }
}
