use std::io::Read;
use std::process::Command;
use std::time::Duration;

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
const RELEASE_URL: &str = "https://github.com/flyster67/FlyPlayer/releases/latest";

#[derive(Debug, PartialEq, Eq)]
pub enum UpdateCheckResult {
    UpToDate { current: String },
    Available { current: String, latest: String, release_url: String },
    Error(String),
}

pub fn parse_semver(raw: &str) -> Option<(u32, u32, u32)> {
    let raw = raw.trim();
    let raw = raw.strip_prefix(['v', 'V']).unwrap_or(raw);
    let mut parts = raw.split('.');
    let mut next = || {
        let part = parts.next()?;
        part.parse::<u32>().ok().filter(|_| part.bytes().all(|b| b.is_ascii_digit()))
    };
    let version = (next()?, next()?, next()?);
    parts.next().is_none().then_some(version)
}

pub fn is_newer_version(current: &str, latest: &str) -> Option<bool> {
    Some(parse_semver(latest)? > parse_semver(current)?)
}

pub fn parse_latest_release_json(current: &str, body: &str) -> UpdateCheckResult {
    let release: serde_json::Value = match serde_json::from_str(body) {
        Ok(release) => release,
        Err(err) => return UpdateCheckResult::Error(format!("Invalid release JSON: {err}")),
    };
    let Some(latest) = release["tag_name"].as_str() else {
        return UpdateCheckResult::Error("Release is missing tag_name".into());
    };
    match is_newer_version(current, latest) {
        Some(true) => UpdateCheckResult::Available {
            current: current.into(),
            latest: latest.into(),
            release_url: release["html_url"]
                .as_str()
                .filter(|url| url.starts_with("https://"))
                .unwrap_or(RELEASE_URL)
                .into(),
        },
        Some(false) => UpdateCheckResult::UpToDate { current: current.into() },
        None => UpdateCheckResult::Error("Invalid current or release version".into()),
    }
}

pub fn check_latest() -> UpdateCheckResult {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(8)).build();
    let response = match agent
        .get("https://api.github.com/repos/flyster67/FlyPlayer/releases/latest")
        .set("User-Agent", &format!("FlyPlayer/{CURRENT_VERSION}"))
        .set("Accept", "application/vnd.github+json")
        .call()
    {
        Ok(response) => response,
        Err(err) => return UpdateCheckResult::Error(format!("Update check failed: {err}")),
    };
    const MAX_BODY_BYTES: u64 = 256 * 1024;
    let mut body = String::new();
    let mut reader = response.into_reader().take(MAX_BODY_BYTES + 1);
    if let Err(err) = reader.read_to_string(&mut body) {
        return UpdateCheckResult::Error(format!("Failed to read release: {err}"));
    }
    if body.len() as u64 > MAX_BODY_BYTES {
        return UpdateCheckResult::Error("Release response exceeds 256 KB".into());
    }
    parse_latest_release_json(CURRENT_VERSION, &body)
}

#[cfg(windows)]
pub fn stage_windows_update() -> Result<std::process::ChildStdin, String> {
    use std::process::Stdio;

    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let script = exe.with_file_name("update.ps1");
    let source =
        std::fs::read_to_string(&script).map_err(|err| format!("Cannot read update.ps1: {err}"))?;
    // Older scripts ignore unknown switches and force-stop the player after 15s.
    if !source.contains("[switch]$NotifyReady") {
        return Err("Older update.ps1. Run Update-FlyPlayer.bat instead.".into());
    }
    let mut cmd = Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass"])
        .args(["-WindowStyle", "Hidden", "-File"])
        .arg(script)
        .arg("-WaitPid")
        .arg(std::process::id().to_string())
        .args(["-Relaunch", "-NotifyReady"]);
    crate::types::hide_window(&mut cmd);
    let child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|err| format!("Failed to launch updater: {err}"))?;
    read_staging_reply(child.stdout.unwrap())?;
    Ok(child.stdin.unwrap())
}

#[cfg(any(windows, test))]
fn read_staging_reply(output: impl Read) -> Result<(), String> {
    use std::io::{BufRead, BufReader};

    let mut line = Vec::new();
    BufReader::new(output.take(2048))
        .read_until(b'\n', &mut line)
        .map_err(|err| format!("Cannot read update status: {err}"))?;
    if matches!(line.as_slice(), b"FLYPLAYER_READY\r\n" | b"FLYPLAYER_READY\n") {
        return Ok(());
    }
    match String::from_utf8_lossy(&line).trim() {
        "" => Err("Updater exited before staging completed.".into()),
        message => Err(message.to_owned()),
    }
}

#[cfg(not(windows))]
pub fn open_linux_update_hint(release_url: &str) -> String {
    let opened = if release_url.starts_with("https://") {
        match Command::new("xdg-open")
            .arg(release_url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                let _ = std::thread::Builder::new()
                    .name("xdg-open-reap".into())
                    .stack_size(128 * 1024)
                    .spawn(move || {
                        let _ = child.wait();
                    });
                true
            }
            Err(_) => false,
        }
    } else {
        false
    };
    if opened {
        "Opened release page. Run ./scripts/update.sh to update."
    } else {
        "Run ./scripts/update.sh to update."
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_requires_a_complete_ready_message() {
        let script = include_str!("../../scripts/update.ps1");
        assert!(script.contains("[switch]$NotifyReady"));
        assert!(script.contains("'FLYPLAYER_READY'"));
        assert_eq!(read_staging_reply(&b"FLYPLAYER_READY\r\n"[..]), Ok(()));
        assert!(read_staging_reply(&b""[..]).is_err());
        assert!(read_staging_reply(&b"FLYPLAYER_READY"[..]).is_err());
        assert_eq!(
            read_staging_reply(&b"Invalid archive\nFLYPLAYER_READY\n"[..]),
            Err("Invalid archive".into())
        );
    }

    #[test]
    fn parses_strict_semver() {
        assert_eq!(parse_semver("v1.0.2"), Some((1, 0, 2)));
        assert_eq!(parse_semver("1.0.10"), Some((1, 0, 10)));
        assert_eq!(parse_semver(" V1.2.3 \n"), Some((1, 2, 3)));
        assert_eq!(parse_semver("4294967295.0.0"), Some((u32::MAX, 0, 0)));
        assert_eq!(parse_semver(""), None);
        for raw in
            "v1.0 1.0.2-beta abc 1.2.3.4 +1.2.3 1..3 vv1.2.3 4294967296.0.0".split_whitespace()
        {
            assert_eq!(parse_semver(raw), None, "{raw}");
        }
    }

    #[test]
    fn compares_versions_numerically() {
        for (latest, expected) in
            [("v1.0.3", true), ("v1.0.10", true), ("v1.0.2", false), ("v1.0.1", false)]
        {
            assert_eq!(is_newer_version("1.0.2", latest), Some(expected));
        }
        assert_eq!(is_newer_version("invalid", "1.0.3"), None);
        assert_eq!(is_newer_version("1.0.2", "invalid"), None);
    }

    #[test]
    fn parses_releases_and_validates_urls() {
        for (url, expected) in [
            ("https://example.com", "https://example.com"),
            ("http://example.com", RELEASE_URL),
            ("file:///tmp/update", RELEASE_URL),
            ("", RELEASE_URL),
        ] {
            let body = serde_json::json!({"tag_name": "v1.0.3", "html_url": url}).to_string();
            assert_eq!(
                parse_latest_release_json("1.0.2", &body),
                UpdateCheckResult::Available {
                    current: "1.0.2".into(),
                    latest: "v1.0.3".into(),
                    release_url: expected.into(),
                }
            );
        }
        for tag in ["v1.0.2", "v1.0.1"] {
            let body = serde_json::json!({"tag_name": tag}).to_string();
            assert!(
                matches!(parse_latest_release_json("1.0.2", &body), UpdateCheckResult::UpToDate { current } if current == "1.0.2")
            );
        }
        assert!(
            matches!(parse_latest_release_json("1.0.2", r#"{"tag_name":"v1.0.3"}"#), UpdateCheckResult::Available { release_url, .. } if release_url == RELEASE_URL)
        );
        for body in ["not json", "{}", r#"{"tag_name":null}"#, r#"{"tag_name":"bad"}"#] {
            assert!(matches!(
                parse_latest_release_json("1.0.2", body),
                UpdateCheckResult::Error(_)
            ));
        }
    }
}
