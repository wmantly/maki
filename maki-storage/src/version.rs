use std::time::Duration;

use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, RequestBuilder};

pub const CURRENT: &str = env!("CARGO_PKG_VERSION");
/// This fork carries the remote-control/anchor features upstream lacks, so
/// the updater tracks the fork by default. `MAKI_INSTALL_REPO` redirects it
/// (e.g. to `tontinton/maki`), the same knob the installer exposes.
pub const DEFAULT_REPO: &str = "wmantly/maki";
pub const REPO_ENV: &str = "MAKI_INSTALL_REPO";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const USER_AGENT: &str = "maki";

/// Set `MAKI_DISABLE_UPDATE` at build time to anything but empty or `0` to turn off
/// self-update, rollback and the startup version check, e.g. in distro packages.
pub const UPDATE_DISABLED: bool = is_disable_flag(option_env!("MAKI_DISABLE_UPDATE"));

fn update_repo() -> String {
    std::env::var(REPO_ENV)
        .ok()
        .filter(|r| !r.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_REPO.to_owned())
}

/// The fork releases raw binaries under the same names as upstream, so
/// fetching `install.sh` from the fork's own tree means the update installs a
/// binary that understands the anchor fields it writes.
pub fn install_script_url() -> String {
    format!(
        "https://raw.githubusercontent.com/{}/main/install.sh",
        update_repo()
    )
}

fn releases_url() -> String {
    format!(
        "https://api.github.com/repos/{}/releases/latest",
        update_repo()
    )
}

#[derive(Debug, thiserror::Error)]
pub enum VersionError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("server returned HTTP {0}")]
    Status(u16),
    #[error("invalid response: {0}")]
    InvalidResponse(&'static str),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
}

const fn is_disable_flag(value: Option<&str>) -> bool {
    match value {
        Some(v) => !matches!(v.as_bytes(), [] | [b'0']),
        None => false,
    }
}

/// True when `latest` is a newer version than `current` under semver,
/// including the fork's `-anchor-N` pre-release line: `0.7.4-anchor-14` is
/// newer than `0.7.4-anchor-13`, and any release outranks its own
/// pre-releases. Malformed input is not newer.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (Version::parse(latest), Version::parse(current)) {
        (Some(l), Some(c)) => l > c,
        _ => false,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Version {
    core: [u32; 3],
    /// Dot-separated pre-release identifiers after the first `-`; empty for a
    /// release. Semver: equal cores, a release outranks any of its
    /// pre-releases, so the empty `pre` is the greatest, not the least.
    pre: Vec<PreId>,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering::{Equal, Greater, Less};
        match self.core.cmp(&other.core) {
            Equal => {}
            ord => return ord,
        }
        match (self.pre.is_empty(), other.pre.is_empty()) {
            (true, true) => Equal,
            (true, false) => Greater,
            (false, true) => Less,
            (false, false) => self.pre.cmp(&other.pre),
        }
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PreId {
    Num(u32),
    Text(String),
}

// semver: numeric identifiers rank below alphanumeric ones, then compare as
// numbers / as strings; a shorter prefix of an equal run is lesser.
impl Ord for PreId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering::{Greater, Less};
        match (self, other) {
            (PreId::Num(a), PreId::Num(b)) => a.cmp(b),
            (PreId::Text(a), PreId::Text(b)) => a.cmp(b),
            (PreId::Num(_), PreId::Text(_)) => Less,
            (PreId::Text(_), PreId::Num(_)) => Greater,
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// A dot-separated identifier ending in `-<digits>` (this fork's own
/// `anchor-N` suffix) splits into a text and a numeric part so the number
/// compares numerically: plain semver treats "anchor-10" as one opaque
/// alphanumeric identifier and orders it *before* "anchor-9" (ASCII '1' <
/// '9'), which silently broke updates the first time the counter reached two
/// digits.
fn split_trailing_number(id: &str) -> Vec<PreId> {
    if let Some(dash) = id.rfind('-')
        && dash > 0
        && let Ok(n) = id[dash + 1..].parse::<u32>()
    {
        return vec![PreId::Text(id[..dash].to_owned()), PreId::Num(n)];
    }
    match id.parse::<u32>() {
        Ok(n) => vec![PreId::Num(n)],
        Err(_) => vec![PreId::Text(id.to_owned())],
    }
}

impl Version {
    fn parse(s: &str) -> Option<Version> {
        let s = s.trim().strip_prefix('v').unwrap_or(s);
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let mut nums = core.split('.');
        let mut read = || nums.next()?.parse::<u32>().ok();
        let core = [read()?, read()?, read()?];
        if nums.next().is_some() {
            return None;
        }
        let pre = match pre {
            None => Vec::new(),
            Some(p) => p.split('.').flat_map(split_trailing_number).collect(),
        };
        Some(Version { core, pre })
    }
}

/// Redirects stay off.
pub fn client() -> ClientBuilder {
    Client::builder()
        .redirect(Policy::none())
        .user_agent(USER_AGENT)
}

fn version_client() -> Result<Client, VersionError> {
    Ok(client()
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(REQUEST_TIMEOUT)
        .build()?)
}

fn request(client: &Client) -> RequestBuilder {
    client
        .get(releases_url())
        .header("Accept", "application/vnd.github+json")
}

fn parse_tag(bytes: &[u8]) -> Result<String, VersionError> {
    let v: serde_json::Value = serde_json::from_slice(bytes)?;
    let tag = v
        .get("tag_name")
        .and_then(|t| t.as_str())
        .ok_or(VersionError::InvalidResponse("missing tag_name"))?;
    Ok(tag.strip_prefix('v').unwrap_or(tag).to_owned())
}

pub async fn fetch_latest() -> Result<String, VersionError> {
    let resp = request(&version_client()?).send().await?;
    if !resp.status().is_success() {
        return Err(VersionError::Status(resp.status().as_u16()));
    }
    parse_tag(&resp.bytes().await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test_case("0.2.0", "0.1.0", true  ; "minor_bump")]
    #[test_case("1.0.0", "0.9.9", true  ; "major_bump")]
    #[test_case("0.1.1", "0.1.0", true  ; "patch_bump")]
    #[test_case("0.1.0", "0.1.0", false ; "equal")]
    #[test_case("0.0.9", "0.1.0", false ; "older")]
    #[test_case("abc",   "0.1.0", false ; "garbage_latest")]
    #[test_case("0.5.0-rc.14", "0.5.0-rc.13", true  ; "rc_bump")]
    #[test_case("0.5.0-rc.13", "0.5.0-rc.14", false ; "rc_older")]
    #[test_case("0.5.0-rc.13", "0.5.0-rc.13", false ; "rc_equal")]
    #[test_case("0.5.0",       "0.5.0-rc.1", true  ; "release_beats_its_prereleases")]
    #[test_case("0.5.0-rc.1",  "0.5.0",      false ; "prerelease_loses_to_release")]
    #[test_case("1.0.0-rc.1",  "0.9.0",      true  ; "prerelease_of_a_higher_core")]
    #[test_case("0.5.0-rc.2",  "0.5.0-rc.10", false ; "rc_number_compares_numerically")]
    #[test_case("0.5.0-rc.1.1", "0.5.0-rc.1", true ; "longer_prerelease_wins_after_prefix")]
    #[test_case("0.5", "0.5.0", false ; "missing_core_segment_is_not_newer")]
    #[test_case("0.5.1-anchor-10", "0.5.1-anchor-9", true ; "anchor_suffix_compares_numerically_past_single_digit")]
    #[test_case("0.5.1-anchor-9", "0.5.1-anchor-10", false ; "anchor_suffix_older_double_digit")]
    #[test_case("0.5.1-anchor-2", "0.5.1-anchor-19", false ; "anchor_suffix_two_digit_beats_higher_looking_string")]
    fn is_newer_cases(latest: &str, current: &str, expected: bool) {
        assert_eq!(is_newer(latest, current), expected);
    }

    #[test_case(None, false ; "unset")]
    #[test_case(Some(""), false ; "empty")]
    #[test_case(Some("0"), false ; "zero")]
    #[test_case(Some("1"), true ; "one")]
    #[test_case(Some("true"), true ; "word")]
    fn is_disable_flag_cases(value: Option<&str>, expected: bool) {
        assert_eq!(is_disable_flag(value), expected);
    }
}
