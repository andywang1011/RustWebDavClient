//! GUI-facing state of the one-shot update check.
//!
//! The notification itself only needs to know "a newer release exists", but
//! the About dialog must also distinguish "already current", "check failed"
//! and "not checked yet". A small enum keeps those states explicit instead of
//! overloading `Option<ReleaseInfo>`.

use std::time::Instant;

use super::ReleaseInfo;

/// The outcome of the startup update check, plus when that outcome was known.
#[derive(Debug, Clone)]
pub enum UpdateStatus {
    /// No check has been submitted yet.
    NotChecked,
    /// A check is in flight; the worker has not reported back.
    Checking,
    /// The check succeeded and the local version is already current.
    UpToDate {
        latest_tag: String,
        checked_at: Instant,
    },
    /// The check succeeded and a newer release exists.
    Available {
        release: ReleaseInfo,
        checked_at: Instant,
    },
    /// A newer release exists but the user chose to ignore this exact tag.
    Skipped {
        release: ReleaseInfo,
        checked_at: Instant,
    },
    /// The check failed; the reason stays in the log, never in the UI.
    Failed { checked_at: Instant },
}

impl UpdateStatus {
    /// Return the remote tag once a successful check has produced one.
    pub fn latest_tag(&self) -> Option<&str> {
        match self {
            Self::UpToDate { latest_tag, .. } => Some(latest_tag),
            Self::Available { release, .. } | Self::Skipped { release, .. } => {
                Some(&release.tag_name)
            }
            Self::NotChecked | Self::Checking | Self::Failed { .. } => None,
        }
    }

    /// Return whether a newer release is currently awaiting the user's choice.
    /// A skipped release is deliberately excluded: it must not keep prompting.
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }

    /// Return when the last check produced a result.
    pub fn checked_at(&self) -> Option<Instant> {
        match self {
            Self::UpToDate { checked_at, .. }
            | Self::Available { checked_at, .. }
            | Self::Skipped { checked_at, .. }
            | Self::Failed { checked_at } => Some(*checked_at),
            Self::NotChecked | Self::Checking => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str) -> ReleaseInfo {
        ReleaseInfo {
            tag_name: tag.to_owned(),
            published_at: String::new(),
        }
    }

    #[test]
    fn pending_states_have_no_tag_or_check_time() {
        for status in [UpdateStatus::NotChecked, UpdateStatus::Checking] {
            assert_eq!(status.latest_tag(), None);
            assert_eq!(status.checked_at(), None);
        }
    }

    #[test]
    fn up_to_date_exposes_the_latest_tag() {
        let status = UpdateStatus::UpToDate {
            latest_tag: "v0.2.0".to_owned(),
            checked_at: Instant::now(),
        };
        assert_eq!(status.latest_tag(), Some("v0.2.0"));
        assert!(status.checked_at().is_some());
    }

    #[test]
    fn available_exposes_the_release_tag() {
        let status = UpdateStatus::Available {
            release: release("v0.3.0"),
            checked_at: Instant::now(),
        };
        assert_eq!(status.latest_tag(), Some("v0.3.0"));
        assert!(status.checked_at().is_some());
    }

    #[test]
    fn skipped_exposes_the_tag_but_is_not_available() {
        let status = UpdateStatus::Skipped {
            release: release("v0.3.0"),
            checked_at: Instant::now(),
        };
        assert_eq!(status.latest_tag(), Some("v0.3.0"));
        assert!(status.checked_at().is_some());
        assert!(!status.is_available());
    }

    #[test]
    fn available_is_the_only_state_that_prompts() {
        let available = UpdateStatus::Available {
            release: release("v0.3.0"),
            checked_at: Instant::now(),
        };
        assert!(available.is_available());
        assert!(!UpdateStatus::NotChecked.is_available());
        assert!(!UpdateStatus::Checking.is_available());
    }

    #[test]
    fn failed_keeps_a_check_time_but_no_tag() {
        let status = UpdateStatus::Failed {
            checked_at: Instant::now(),
        };
        assert_eq!(status.latest_tag(), None);
        assert!(status.checked_at().is_some());
    }
}
