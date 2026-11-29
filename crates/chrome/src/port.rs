//! Choosing a session's DevTools port.
//!
//! A session's port starts at a hash of its name into 9400–9499, so two names
//! can share one. Before this module, `open` reused whatever answered
//! `/json/version` on the hashed port. When another session's Chrome (or any
//! other program) held that port, the new session drove a browser that was not
//! its own and never got one of its own.
//!
//! Now a port is used only when it is provably this session's Chrome, or free:
//! - **this session's**: the profile's `DevToolsActivePort` file (Chrome writes
//!   the port and its browser target path there) names this port, and the
//!   browser answering on it reports that same browser target path;
//! - **free**: nothing accepts a connection on 127.0.0.1:port and it can be
//!   bound;
//! - anything else is **held** and skipped, never connected to or touched.
//!
//! The port a session launched on is recorded (`config.port`) and tried first
//! next time, so a session that moved off its hashed port stays where it went.

use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::Path;
use std::time::Duration;

/// The range agent-controller hashes session names into.
pub const RANGE_START: u16 = 9400;
pub const RANGE_LEN: u16 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortState {
    /// This session's own Chrome listens here: reuse it.
    Ours,
    /// Nothing listens here: launch on it.
    Free,
    /// Something else listens here: skip it.
    Held,
}

/// The ports to try, in order: the one this session recorded, then the one its
/// name hashes to, then the rest of the range from there, wrapping. No repeats.
pub fn candidates(recorded: Option<u16>, hashed: u16) -> Vec<u16> {
    let mut out = Vec::with_capacity(RANGE_LEN as usize + 1);
    if let Some(p) = recorded.filter(|p| *p != 0) {
        out.push(p);
    }
    let base = if (RANGE_START..RANGE_START + RANGE_LEN).contains(&hashed) {
        hashed - RANGE_START
    } else {
        if !out.contains(&hashed) {
            out.push(hashed);
        }
        0
    };
    for i in 0..RANGE_LEN {
        let p = RANGE_START + (base + i) % RANGE_LEN;
        if !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

/// Does the browser answering on `port` with `browser_ws` (its `/json/version`
/// `webSocketDebuggerUrl`) belong to the profile whose `DevToolsActivePort`
/// file reads `active_port_file`? The file's first line is the port, its second
/// the browser target's path (`/devtools/browser/<id>`, unique per launch).
pub fn owns(active_port_file: &str, port: u16, browser_ws: &str) -> bool {
    let mut lines = active_port_file.lines().map(str::trim);
    let Some(file_port) = lines.next().and_then(|l| l.parse::<u16>().ok()) else {
        return false;
    };
    let Some(target) = lines.next().filter(|l| l.starts_with("/devtools/browser/")) else {
        return false;
    };
    file_port == port && browser_ws.ends_with(target)
}

/// The state of `port`, given what answers there (`browser_ws`: the
/// `webSocketDebuggerUrl` of a DevTools endpoint on it, if one answered), the
/// profile's `DevToolsActivePort` contents, and whether the port is free.
pub fn classify(
    port: u16,
    browser_ws: Option<&str>,
    active_port_file: Option<&str>,
    free: impl FnOnce() -> bool,
) -> PortState {
    if let (Some(ws), Some(file)) = (browser_ws, active_port_file) {
        if owns(file, port, ws) {
            return PortState::Ours;
        }
    }
    if browser_ws.is_none() && free() {
        PortState::Free
    } else {
        PortState::Held
    }
}

/// Nothing accepts a connection on 127.0.0.1:`port`, and it can be bound.
/// Both, because a socket bound to the wildcard address can leave the loopback
/// bind allowed while still answering on loopback.
pub fn is_free(port: u16) -> bool {
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    if TcpStream::connect_timeout(&addr.into(), Duration::from_millis(200)).is_ok() {
        return false;
    }
    TcpListener::bind(addr).is_ok()
}

/// The profile's `DevToolsActivePort` file, if Chrome wrote one.
pub fn read_active_port(profile_dir: &Path) -> Option<String> {
    std::fs::read_to_string(profile_dir.join("DevToolsActivePort")).ok()
}

/// `lsof -F pc` output → `(pid, command)` of the first process listed.
pub fn parse_lsof(out: &str) -> Option<(u32, String)> {
    let mut pid = None;
    let mut cmd = String::new();
    for line in out.lines() {
        if let Some(p) = line.strip_prefix('p') {
            if pid.is_some() {
                break;
            }
            pid = p.trim().parse::<u32>().ok();
        } else if let Some(c) = line.strip_prefix('c') {
            if pid.is_some() && cmd.is_empty() {
                cmd = c.trim().to_string();
            }
        }
    }
    pid.map(|p| (p, cmd))
}

/// The `--user-data-dir=` a command line names, if any (it ends at ` --` or the end).
pub fn user_data_dir(args: &str) -> Option<&str> {
    let at = args.find("--user-data-dir=")? + "--user-data-dir=".len();
    let rest = &args[at..];
    let end = rest.find(" --").unwrap_or(rest.len());
    Some(rest[..end].trim_end())
}

/// A profile path as an error shows it: its last two parts only ("…/name/profile"),
/// never the full path, so a home folder's name never lands in a message.
pub fn short_profile(dir: &str) -> String {
    short_profile_under(dir, std::env::var("HOME").ok().as_deref())
}

/// `short_profile` with the home folder given: a path under it is counted from
/// `~`, so the home folder itself is never one of the parts shown.
pub fn short_profile_under(dir: &str, home: Option<&str>) -> String {
    let home = home
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty());
    let (root, rel) = match home {
        Some(h) if dir.trim_end_matches('/') == h => ("~", ""),
        Some(h) if dir.starts_with(&format!("{h}/")) => ("~", &dir[h.len()..]),
        _ => ("", dir),
    };
    let parts: Vec<&str> = rel.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() > 2 || (root.is_empty() && !parts.is_empty()) {
        let keep = &parts[parts.len().saturating_sub(2)..];
        return format!("…/{}", keep.join("/"));
    }
    match (root, parts.is_empty()) {
        ("~", true) => "~".to_string(),
        ("~", false) => format!("~/{}", parts.join("/")),
        _ => "…".to_string(),
    }
}

/// Who listens on `port`, in words — "pid 16075 (Google Chrome, profile
/// …/ad-moodboard/profile)" — best effort, read only: `lsof` and `ps`, nothing is signalled.
pub fn holder(port: u16) -> Option<String> {
    let out = std::process::Command::new("lsof")
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpc"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let (pid, cmd) = parse_lsof(&String::from_utf8_lossy(&out.stdout))?;
    let args = std::process::Command::new("ps")
        .args(["-o", "command=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let mut what = vec![];
    if !cmd.is_empty() {
        what.push(cmd);
    }
    if let Some(dir) = user_data_dir(&args) {
        what.push(format!("profile {}", short_profile(dir)));
    }
    Some(if what.is_empty() {
        format!("pid {pid}")
    } else {
        format!("pid {pid} ({})", what.join(", "))
    })
}

/// " — held by pid … (…)", or "" when the holder cannot be read.
pub fn held_by(port: u16) -> String {
    holder(port)
        .map(|h| format!(" — held by {h}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "9404\n/devtools/browser/aaaa-1111\n";

    #[test]
    fn candidates_start_at_the_recorded_port_then_the_hash_and_wrap_the_range() {
        let c = candidates(None, 9404);
        assert_eq!(c.len(), 100);
        assert_eq!(&c[..3], &[9404, 9405, 9406]);
        assert_eq!(c[95], 9499);
        assert_eq!(c[96], 9400);
        assert_eq!(*c.last().unwrap(), 9403);

        let r = candidates(Some(9417), 9404);
        assert_eq!(&r[..3], &[9417, 9404, 9405]);
        assert_eq!(r.len(), 100, "the recorded port is not tried twice");
        assert_eq!(r.iter().filter(|p| **p == 9417).count(), 1);

        assert_eq!(candidates(Some(0), 9404)[0], 9404);
    }

    #[test]
    fn a_recorded_port_outside_the_range_is_still_tried_first() {
        let r = candidates(Some(12000), 9450);
        assert_eq!(&r[..2], &[12000, 9450]);
        assert_eq!(r.len(), 101);
    }

    #[test]
    fn ownership_needs_the_port_and_the_browser_target_of_this_profile() {
        assert!(owns(
            FILE,
            9404,
            "ws://127.0.0.1:9404/devtools/browser/aaaa-1111"
        ));
        // another Chrome on the same port: its browser target differs
        assert!(!owns(
            FILE,
            9404,
            "ws://127.0.0.1:9404/devtools/browser/bbbb-2222"
        ));
        // the file names another port
        assert!(!owns(
            FILE,
            9405,
            "ws://127.0.0.1:9405/devtools/browser/aaaa-1111"
        ));
        // no file, or one Chrome never finished writing
        assert!(!owns(
            "",
            9404,
            "ws://127.0.0.1:9404/devtools/browser/aaaa-1111"
        ));
        assert!(!owns(
            "9404\n",
            9404,
            "ws://127.0.0.1:9404/devtools/browser/aaaa-1111"
        ));
        assert!(!owns("9404\n/json\n", 9404, "ws://127.0.0.1:9404/json"));
    }

    #[test]
    fn another_sessions_chrome_on_the_hashed_port_is_held_not_reused() {
        // The incident: a run's session hashed to 9404 while another profile's
        // Chrome listened there. The old code reused it; now it is skipped.
        let other = "ws://127.0.0.1:9404/devtools/browser/bbbb-2222";
        assert_eq!(
            classify(9404, Some(other), Some(FILE), || true),
            PortState::Held
        );
        // this session has never run: no DevToolsActivePort at all
        assert_eq!(classify(9404, Some(other), None, || true), PortState::Held);
    }

    #[test]
    fn this_sessions_chrome_is_reused_and_an_empty_port_is_free() {
        let ours = "ws://127.0.0.1:9404/devtools/browser/aaaa-1111";
        assert_eq!(
            classify(9404, Some(ours), Some(FILE), || false),
            PortState::Ours
        );
        assert_eq!(classify(9404, None, Some(FILE), || true), PortState::Free);
        // a stale file from a Chrome that is gone does not make a held port ours
        assert_eq!(classify(9404, None, Some(FILE), || false), PortState::Held);
    }

    #[test]
    fn a_listening_socket_is_not_free_and_a_released_one_is() {
        let l = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(!is_free(port));
        drop(l);
        assert!(is_free(port));
    }

    #[test]
    fn the_holder_is_read_from_lsof_and_its_argv() {
        let out = "p16075\ncGoogle Chrome\nf41\np99\ncother\n";
        assert_eq!(parse_lsof(out), Some((16075, "Google Chrome".to_string())));
        assert_eq!(parse_lsof(""), None);
        let argv = "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome --remote-debugging-port=9404 --user-data-dir=/Users/x/.agent-controller/sessions/chrome/ad-moodboard/profile --no-first-run";
        assert_eq!(
            user_data_dir(argv),
            Some("/Users/x/.agent-controller/sessions/chrome/ad-moodboard/profile")
        );
        assert_eq!(
            user_data_dir("chrome --user-data-dir=/a b/p"),
            Some("/a b/p")
        );
        assert_eq!(user_data_dir("chrome"), None);
    }

    #[test]
    fn a_profile_shows_its_last_two_parts_never_the_home_path() {
        let home = Some("/Users/x");
        let ad = "/Users/x/.agent-controller/sessions/chrome/ad-moodboard/profile";
        assert_eq!(short_profile_under(ad, home), "…/ad-moodboard/profile");
        assert_eq!(short_profile_under(ad, None), "…/ad-moodboard/profile");
        assert_eq!(short_profile_under("/Users/x", home), "~");
        assert_eq!(short_profile_under("/Users/x/", Some("/Users/x/")), "~");
        assert_eq!(short_profile_under("/Users/x/p", home), "~/p");
        assert_eq!(short_profile_under("/Users/xy/a/b/c", home), "…/b/c");
        assert_eq!(short_profile_under("/tmp/p", home), "…/tmp/p");
        assert_eq!(short_profile_under("", home), "…");
        for d in ["/Users/x", "/Users/x/a", "/Users/x/a/b", "/Users/x/a/b/c"] {
            assert!(!short_profile_under(d, home).contains("Users"), "{d}");
        }
    }
}
