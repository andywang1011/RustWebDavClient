//! Latest-release check against the GitHub REST API.
//!
//! The request runs on the worker thread and stays deliberately small: one GET
//! with a fixed timeout. Rate-limit and missing-release responses are reported
//! as errors, which the UI logs without interrupting the user.

use std::time::Duration;

use crate::config::ProxyPreset;

use super::release::ReleaseInfo;

/// GitHub's endpoint for the most recent non-draft, non-prerelease release.
const LATEST_URL: &str =
    "https://api.github.com/repos/andywang1011/RustWebDavClient/releases/latest";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Fetch the latest release.
///
/// `local_version` is used only as the HTTP User-Agent; the comparison against
/// the local version happens in the UI after this function returns. The chosen
/// proxy prefix is applied through the shared `ProxyPreset` rule, so both the
/// update check and the WinFsp download use the same configuration.
pub fn latest(
    local_version: &str,
    proxy: ProxyPreset,
    proxy_custom: &str,
) -> Result<ReleaseInfo, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(REQUEST_TIMEOUT)
        .user_agent(format!("RustWebDavClient/{local_version}"))
        .build()
        .map_err(|error| format!("create update client: {error}"))?;

    let url = proxy.proxied_url(proxy_custom, LATEST_URL, true);
    let response = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|error| format!("request latest release: {error}"))?;

    check_status(response.status().as_u16())?;

    let body = response
        .text()
        .map_err(|error| format!("read latest release: {error}"))?;
    serde_json::from_str::<ReleaseInfo>(&body)
        .map_err(|error| format!("parse latest release: {error}"))
}

/// Classify an HTTP status before reading the body.
///
/// GitHub returns 403 or 429 when the unauthenticated rate limit is exhausted
/// and 404 when the repository has no release yet. Both are silent failures.
fn check_status(status: u16) -> Result<(), String> {
    if status == 403 || status == 429 {
        return Err(format!("GitHub API rate limited: {status}"));
    }
    if status == 404 {
        return Err("no release published".to_owned());
    }
    if !(200..300).contains(&status) {
        return Err(format!("unexpected HTTP status: {status}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_success_statuses() {
        assert!(check_status(200).is_ok());
        assert!(check_status(204).is_ok());
    }

    #[test]
    fn classifies_rate_limit_and_missing_release() {
        assert!(check_status(403).unwrap_err().contains("rate limited"));
        assert!(check_status(429).unwrap_err().contains("rate limited"));
        assert!(check_status(404).unwrap_err().contains("no release"));
    }

    #[test]
    fn rejects_other_http_errors() {
        assert!(check_status(500).unwrap_err().contains("500"));
    }

    #[test]
    fn endpoint_targets_the_project_releases() {
        assert!(LATEST_URL.ends_with("/releases/latest"));
        assert!(LATEST_URL.contains("andywang1011/RustWebDavClient"));
    }
}
