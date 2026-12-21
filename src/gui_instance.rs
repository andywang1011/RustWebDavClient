//! Single-instance guard for the desktop GUI.
//!
//! Uses a named Win32 mutex so the check-and-claim is atomic in the kernel:
//! two processes starting at the same time cannot both observe "no GUI".
//! The name uses the `Local\` prefix, which scopes it to the current login
//! session (and works for non-elevated users). It is deliberately distinct
//! from the supervisor's `AutoStart` mutex so a resident headless worker does
//! not block the GUI, and from the per-log-file mutex in `logging`.

/// Mutex name identity. Kept in one place so tests can assert stability.
pub const MUTEX_NAME: &str = r"Local\RustWebDavClient-GUI";

#[cfg(windows)]
mod os {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;

    pub type Handle = *mut c_void;

    const ERROR_ALREADY_EXISTS: u32 = 183;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(
            attributes: *const c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> *mut c_void;
        fn OpenMutexW(desired_access: u32, inherit_handle: i32, name: *const u16) -> *mut c_void;
        fn GetLastError() -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// Try to own the named mutex. Returns `None` when another process (or a
    /// still-running copy of this one) already owns it.
    pub fn acquire() -> Option<*mut c_void> {
        let name: Vec<u16> = std::ffi::OsStr::new(super::MUTEX_NAME)
            .encode_wide()
            .chain(Some(0))
            .collect();
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
            if handle.is_null() {
                return None;
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return None;
            }
            Some(handle)
        }
    }

    /// Close a previously acquired handle, releasing ownership.
    pub fn release(handle: *mut c_void) {
        unsafe {
            let _ = CloseHandle(handle);
        }
    }

    /// Open the existing named mutex without owning it. A successful open
    /// means a GUI holds the single-instance lock; a missing mutex means no
    /// GUI is running. Unlike `acquire`, this never claims the lock, so a
    /// helper process can ask without affecting the GUI's ownership.
    pub fn is_running() -> bool {
        let name: Vec<u16> = std::ffi::OsStr::new(super::MUTEX_NAME)
            .encode_wide()
            .chain(Some(0))
            .collect();
        unsafe {
            // SYNCHRONIZE is the only right OpenMutexW needs to identify the
            // object; MAXIMUM_ALLOWED would fail under a restricted token.
            const SYNCHRONIZE: u32 = 0x0010_0000;
            let handle = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
            if handle.is_null() {
                return false;
            }
            CloseHandle(handle);
            true
        }
    }
}

#[cfg(not(windows))]
mod os {
    pub type Handle = ();

    /// Non-Windows builds (used only by the test harness on other platforms)
    /// have no single-instance semantics; always grant ownership.
    pub fn acquire() -> Option<Handle> {
        Some(())
    }

    pub fn release(_handle: Handle) {}

    /// No Win32 mutex exists off Windows, so no GUI can be detected.
    pub fn is_running() -> bool {
        false
    }
}

/// RAII guard held for the whole lifetime of the GUI. Dropping it (including
/// on early return or panic) releases the lock so the next launch can start.
pub struct Guard {
    handle: os::Handle,
}

impl Guard {
    /// Attempt to become the one running GUI instance.
    pub fn acquire() -> Option<Self> {
        let handle = os::acquire()?;
        Some(Self { handle })
    }

    /// True while another process holds the GUI's single-instance mutex.
    /// This is a read-only probe: it does not claim or release the lock.
    pub fn is_running() -> bool {
        os::is_running()
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        os::release(self.handle);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutex_name_is_stable_and_gui_specific() {
        const EXPECTED: &str = r"Local\RustWebDavClient-GUI";
        assert_eq!(MUTEX_NAME, EXPECTED);
        // Must not collide with the supervisor or log mutexes.
        assert_ne!(MUTEX_NAME, r"Local\RustWebDavClient-AutoStart");
    }

    #[cfg(windows)]
    #[test]
    fn only_one_guard_can_be_held_at_a_time() {
        let first = Guard::acquire().expect("first guard should acquire the mutex");
        let second = Guard::acquire();
        assert!(
            second.is_none(),
            "a second GUI instance must be rejected while the first holds the lock"
        );
        drop(first);
        // After release the lock is available again.
        assert!(Guard::acquire().is_some());
    }
}
