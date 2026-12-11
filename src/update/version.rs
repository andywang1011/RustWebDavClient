//! Version normalization and comparison.
//!
//! The local constant is `0.2.0` while GitHub tags are `v0.2.0`, so a prefix
//! must be removed before two versions can be compared. The project keeps
//! `semver` only as a transitive dependency, so a small three-part comparator
//! avoids adding a direct dependency for a single comparison.

/// A three-part numeric version such as `0.2.0`.
///
/// A leading `v` and any pre-release/build suffix are dropped during parsing,
/// so `v0.2.0`, `0.2.0` and `v0.2.0-beta.1` all compare on their numeric core.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    /// Parse a version string, ignoring a leading `v`/`V` and any suffix that
    /// starts with `-` or `+` (the same separators `build.rs` strips).
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        let numeric = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let core = numeric.split(['-', '+']).next().unwrap_or(numeric);
        let mut parts = core.split('.');
        let major = Self::parse_part(parts.next(), "major", input)?;
        let minor = Self::parse_part(parts.next(), "minor", input)?;
        let patch = Self::parse_part(parts.next(), "patch", input)?;
        if parts.next().is_some() {
            return Err(format!("invalid version: {input}"));
        }
        Ok(Self {
            major,
            minor,
            patch,
        })
    }

    fn parse_part(part: Option<&str>, label: &str, input: &str) -> Result<u64, String> {
        let value = part.ok_or_else(|| format!("missing {label} in version: {input}"))?;
        value
            .parse::<u64>()
            .map_err(|_| format!("invalid {label} in version: {input}"))
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch))
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Render a version for display in the canonical `major.minor.patch` form.
///
/// The local constant is `0.2.0` while a GitHub tag is `v0.2.0`; both render
/// as `0.2.0` so logs and the About dialog never show a mixed format. An
/// unparsable string keeps its leading `v` removed and is shown verbatim.
pub fn display(input: &str) -> String {
    match Version::parse(input) {
        Ok(version) => format!("{}.{}.{}", version.major, version.minor, version.patch),
        Err(_) => {
            let trimmed = input.trim();
            trimmed
                .strip_prefix('v')
                .or_else(|| trimmed.strip_prefix('V'))
                .unwrap_or(trimmed)
                .to_owned()
        }
    }
}

/// Return whether `remote` is strictly newer than `local`.
///
/// Both strings are normalized first, so `is_newer("v0.2.1", "0.2.0")` is true.
/// A parse failure is returned to the caller, which logs it and stays silent.
pub fn is_newer(remote: &str, local: &str) -> Result<bool, String> {
    let remote = Version::parse(remote)?;
    let local = Version::parse(local)?;
    Ok(remote > local)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_prefixed_versions() {
        assert_eq!(
            Version::parse("0.2.0").unwrap(),
            Version::parse("v0.2.0").unwrap()
        );
        assert_eq!(
            Version::parse("V0.2.0").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
        assert_eq!(
            Version::parse("  v0.2.0  ").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
    }

    #[test]
    fn strips_prerelease_and_build_suffixes() {
        assert_eq!(
            Version::parse("v0.2.0-beta.1").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
        assert_eq!(
            Version::parse("0.2.0+build.5").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
    }

    #[test]
    fn rejects_malformed_versions() {
        assert!(Version::parse("v").is_err());
        assert!(Version::parse("0.2").is_err());
        assert!(Version::parse("0.2.a").is_err());
        assert!(Version::parse("0.2.0.1").is_err());
        assert!(Version::parse("").is_err());
    }

    #[test]
    fn compares_numeric_parts_in_order() {
        assert!(Version::parse("0.3.0").unwrap() > Version::parse("0.2.9").unwrap());
        assert!(Version::parse("0.2.10").unwrap() > Version::parse("0.2.9").unwrap());
        assert!(Version::parse("1.0.0").unwrap() > Version::parse("0.99.99").unwrap());
        assert_eq!(
            Version::parse("v0.2.0").unwrap(),
            Version::parse("0.2.0").unwrap()
        );
    }

    #[test]
    fn detects_only_strictly_newer_versions() {
        assert_eq!(is_newer("v0.2.1", "0.2.0"), Ok(true));
        assert_eq!(is_newer("v0.2.0", "0.2.0"), Ok(false));
        assert_eq!(is_newer("v0.1.9", "0.2.0"), Ok(false));
        assert!(is_newer("bad", "0.2.0").is_err());
    }

    #[test]
    fn display_strips_prefix_and_suffix_to_three_parts() {
        assert_eq!(display("v0.2.0"), "0.2.0");
        assert_eq!(display("0.2.0"), "0.2.0");
        assert_eq!(display("V1.10.2-beta.1"), "1.10.2");
        assert_eq!(display("  v0.3.0+build.5  "), "0.3.0");
    }

    #[test]
    fn display_keeps_unparsable_input_readable() {
        assert_eq!(display("nightly"), "nightly");
        assert_eq!(display("vnightly"), "nightly");
    }
}
