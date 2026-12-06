//! Immediate config-change notification between the GUI and the resident
//! supervisor.
//!
//! The supervisor reloads configuration on a 5-second timer as a fallback.
//! A named manual-reset event lets the GUI wake it at once when an
//! `auto_mount` switch changes or an unmount removes a target. Calling
//! [`notify`] when no supervisor is running is harmless: the event simply has
//! no waiter and the next supervisor starts with a fresh config reload anyway.

#[cfg(windows)]
mod os {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::time::Duration;

    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        CreateEventW, ResetEvent, SetEvent, WaitForSingleObject,
    };
    use windows::core::PCWSTR;

    const EVENT_NAME: &str = r"Local\RustWebDavClient-ConfigChanged";

    fn event_name() -> Vec<u16> {
        OsStr::new(EVENT_NAME)
            .encode_wide()
            .chain(Some(0))
            .collect()
    }

    /// Handle to the shared config-change event. Keep it alive in the
    /// supervisor so a notification cannot be lost between two opens.
    pub struct ChangeEvent(HANDLE);

    impl ChangeEvent {
        pub fn open() -> Option<Self> {
            let name = event_name();
            unsafe {
                CreateEventW(None, true, false, PCWSTR(name.as_ptr()))
                    .ok()
                    .map(Self)
            }
        }

        /// Wait up to `timeout`; consume the signal so the next reload starts
        /// from a clean state.
        pub fn wait(&self, timeout: Duration) {
            let millis = timeout.as_millis().min(u32::MAX as u128) as u32;
            if unsafe { WaitForSingleObject(self.0, millis) } == WAIT_OBJECT_0 {
                unsafe {
                    let _ = ResetEvent(self.0);
                }
            }
        }
    }

    impl Drop for ChangeEvent {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    pub fn notify() {
        let name = event_name();
        unsafe {
            if let Ok(handle) = CreateEventW(None, true, false, PCWSTR(name.as_ptr())) {
                let _ = SetEvent(handle);
                let _ = CloseHandle(handle);
            }
        }
    }
}

#[cfg(windows)]
pub use os::{ChangeEvent, notify};

#[cfg(not(windows))]
pub struct ChangeEvent;

#[cfg(not(windows))]
impl ChangeEvent {
    pub fn open() -> Option<Self> {
        Some(Self)
    }

    pub fn wait(&self, timeout: std::time::Duration) {
        std::thread::sleep(timeout);
    }
}

#[cfg(not(windows))]
pub fn notify() {}
