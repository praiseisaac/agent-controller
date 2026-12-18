//! A session's browser that crashed between calls (BLANKTAB, fleet).
//!
//! agent-controller is one process per call. A renderer killed between two
//! calls (macOS kills them under memory pressure, leaving no crash report)
//! left the next call attached to a dead page: every command hung, and the
//! agent saw a blank tab and blamed the page it was testing. A Chrome that
//! died whole was relaunched silently at `about:blank`. Now the next call says
//! so, recovers once, and writes it down:
//!
//! - a crashed renderer (`Inspector.targetCrashed`, [`crate::cdp::CdpClient::crashed`])
//!   is reloaded (`Page.reload`, same URL);
//! - a browser that is gone though the session used it within
//!   [`LOST_WINDOW_SECS`] is relaunched and sent back to its last URL;
//! - each is one line on stderr, `agent-controller: renderer crashed, reloaded <url>`
//!   or `agent-controller: browser exited, relaunched at <url>`, and one JSON
//!   line in the session's `crashes.jsonl`;
//! - a second within [`AGAIN_WINDOW_SECS`] still recovers, then fails the call:
//!   `browser crashed again within 10 min: environment, not the app`.
//!
//! Which browser starts, and its flags, are unchanged.

use serde_json::json;

/// A gone browser counts as lost (not closed long ago) when the session used it this recently.
pub const LOST_WINDOW_SECS: u64 = 600;
/// A second crash this soon after the first fails the call.
pub const AGAIN_WINDOW_SECS: u64 = 600;
/// The session's crash log, one JSON object per line.
pub const LOG: &str = "crashes.jsonl";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The page's renderer crashed; the browser is up.
    Renderer,
    /// The whole browser was gone.
    Browser,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Renderer => "renderer",
            Kind::Browser => "browser",
        }
    }
    /// The stderr line.
    pub fn line(self, url: &str) -> String {
        match self {
            Kind::Renderer => format!("agent-controller: renderer crashed, reloaded {url}"),
            Kind::Browser => format!("agent-controller: browser exited, relaunched at {url}"),
        }
    }
}

/// Whether a browser not running now was lost rather than closed: the session
/// had one (`recorded_browser`) and used it within [`LOST_WINDOW_SECS`] of `now`.
pub fn lost(running: bool, had_browser: bool, seen: Option<u64>, now: u64) -> bool {
    !running && had_browser && seen.is_some_and(|s| now.saturating_sub(s) <= LOST_WINDOW_SECS)
}

/// How many crashes `log` records within [`AGAIN_WINDOW_SECS`] before `now`.
pub fn recent(log: &str, now: u64) -> usize {
    log.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v.get("at").and_then(|a| a.as_u64()))
        .filter(|&at| at <= now && now - at <= AGAIN_WINDOW_SECS)
        .count()
}

/// One log line.
pub fn entry(kind: Kind, url: &str, now: u64) -> String {
    json!({ "at": now, "kind": kind.as_str(), "url": url }).to_string()
}

/// The error a second crash in the window fails the call with.
pub fn again(kind: Kind, earlier: usize) -> String {
    format!(
        "browser crashed again within {} min ({} crash, {} before it): environment, not the app — the page was {}",
        AGAIN_WINDOW_SECS / 60,
        kind.as_str(),
        earlier,
        match kind {
            Kind::Renderer => "reloaded",
            Kind::Browser => "relaunched",
        }
    )
}

/// Append one line to the crash log; a log that cannot be written is not an error.
/// Never through a link at the log's path, and private to its owner (SECAUDIT2 AC19.2).
pub fn append(log: &std::path::Path, line: &str) {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    if let Ok(mut f) = o.open(log) {
        let _ = writeln!(f, "{line}");
    }
}

/// Only a page's own: http, https or file, never a blank page nor a
/// browser-internal one sent over CDP (SECAUDIT2 AC19.1).
pub fn restorable(url: &str) -> bool {
    let lower = url.trim_start().to_ascii_lowercase();
    ["http://", "https://", "file://"]
        .iter()
        .any(|p| lower.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gone_browser_is_lost_only_when_used_recently() {
        assert!(lost(false, true, Some(1_000), 1_000 + LOST_WINDOW_SECS));
        assert!(!lost(false, true, Some(1_000), 1_001 + LOST_WINDOW_SECS));
        assert!(
            !lost(true, true, Some(1_000), 1_000),
            "a running browser is not lost"
        );
        assert!(
            !lost(false, false, Some(1_000), 1_000),
            "a session that never had one"
        );
        assert!(
            !lost(false, true, None, 1_000),
            "a record from before `seen`"
        );
    }

    #[test]
    fn recent_counts_only_the_window() {
        let log = [
            entry(Kind::Renderer, "https://a", 100),
            entry(Kind::Browser, "https://b", 700),
            "garbage".into(),
        ]
        .join("\n");
        assert_eq!(recent(&log, 700), 2);
        assert_eq!(recent(&log, 701), 1);
        assert_eq!(recent(&log, 1_301), 0);
        assert_eq!(recent("", 5), 0);
    }

    #[test]
    fn the_lines_say_what_happened() {
        assert_eq!(
            Kind::Renderer.line("https://x/y"),
            "agent-controller: renderer crashed, reloaded https://x/y"
        );
        assert_eq!(
            Kind::Browser.line("https://x/y"),
            "agent-controller: browser exited, relaunched at https://x/y"
        );
        assert!(again(Kind::Renderer, 1).contains("environment, not the app"));
        assert!(
            !restorable("about:blank") && !restorable("") && restorable("http://localhost:3000/a")
        );
        for u in [
            "chrome://settings",
            "chrome-error://x",
            "devtools://d",
            "javascript:alert(1)",
            "data:text/html,x",
        ] {
            assert!(!restorable(u), "{u}");
        }
        assert!(restorable("file:///tmp/demo.html") && restorable("HTTP://A/"));
    }

    #[cfg(unix)]
    #[test]
    fn the_log_is_private_and_never_written_through_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("ac-crash-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join(LOG);
        append(&log, "one");
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "one\n");
        let mode = std::fs::metadata(&log).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let target = dir.join("elsewhere");
        std::fs::write(&target, "").unwrap();
        let linked = dir.join("linked.jsonl");
        std::os::unix::fs::symlink(&target, &linked).unwrap();
        append(&linked, "two");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
