//! Choosing a session's DevTools port.
//!
//! A session's port starts at a hash of its name into 9400–9499, so two names
//! can share one. Before this module, `open` reused whatever answered
//! `/json/version` on the hashed port. When another session's Chrome (or any
//! other program) held that port, the new session drove a browser that was not
//! its own and never got one of its own.
//!
//! Now a port is used only when it is provably this session's Chrome, or free:
//! - **this session's**: the browser answering `/json/version` reports the
//!   browser target path (`/devtools/browser/<id>`, new at every launch) this
//!   session recorded when it launched (`config.browser`), or else the process
//!   listening on the port runs with this session's `--user-data-dir` (a
//!   session recorded before `config.browser` existed);
//! - **free**: nothing accepts a connection on 127.0.0.1:port and it can be
//!   bound;
//! - anything else is **held** and skipped, never connected to or touched.
//!
//! At launch, the endpoint counts as up only when the process listening on the
//! port is the Chrome just spawned ([`launched_owns`]); when that cannot be
//! read (no `lsof`), the launch fails closed. `lsof` and `ps` run by absolute
//! path only ([`LSOF_PATHS`], [`PS_PATHS`]), never looked up on `PATH`.
//!
//! No proof reads Chrome's `DevToolsActivePort` file: Chrome 158 does not write
//! it when given a fixed `--remote-debugging-port`.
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

/// The browser target path of a `/json/version` `webSocketDebuggerUrl`:
/// `/devtools/browser/<id>`, new at every launch.
pub fn browser_path(browser_ws: &str) -> Option<&str> {
    let at = browser_ws.find("/devtools/browser/")?;
    let path = &browser_ws[at..];
    (path.len() > "/devtools/browser/".len()).then_some(path)
}

/// The browser on the port is the one this session recorded at launch.
pub fn owns_recorded(recorded: Option<&str>, browser_ws: &str) -> bool {
    match (recorded, browser_path(browser_ws)) {
        (Some(r), Some(p)) => r == p,
        _ => false,
    }
}

/// A process's command line runs with exactly this `--user-data-dir`.
pub fn argv_names_profile(args: &str, profile_dir: &Path) -> bool {
    check_profile_dir(profile_dir).is_ok()
        && !args.contains(" --type=")
        && user_data_dir(args).is_some_and(|d| Path::new(d) == profile_dir)
}

/// A profile folder this backend can launch and prove: none whose path holds
/// ` --`, where reading `--user-data-dir=` back off a command line would stop.
pub fn check_profile_dir(profile_dir: &Path) -> Result<(), String> {
    let s = profile_dir.to_string_lossy();
    if s.contains(" --") {
        Err(format!(
            "the profile folder {} holds \" --\", which a command line cannot carry unambiguously; rename the session",
            short_profile(&s)
        ))
    } else {
        Ok(())
    }
}

/// At launch: is the endpoint that answered the Chrome just spawned? Only when
/// the port's listener is `child`. A listener that cannot be read is not proof:
/// another program may have bound the port after it was found free.
pub fn launched_owns(listener: Option<u32>, child: u32) -> bool {
    listener == Some(child)
}

/// The state of a port, given the `webSocketDebuggerUrl` of a DevTools
/// endpoint answering on it (if one did), whether that browser is this
/// session's (`owns`), and whether the port is free. `owns` runs only when a
/// browser answered; `free` only when none did.
pub fn classify(
    browser_ws: Option<&str>,
    owns: impl FnOnce(&str) -> bool,
    free: impl FnOnce() -> bool,
) -> PortState {
    if let Some(ws) = browser_ws {
        return if owns(ws) {
            PortState::Ours
        } else {
            PortState::Held
        };
    }
    if free() {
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

/// Where `lsof` may be, tried in order (macOS, then Linux). Never `PATH`.
pub const LSOF_PATHS: &[&str] = &["/usr/sbin/lsof", "/usr/bin/lsof"];
/// Where `ps` may be, tried in order. Never `PATH`.
pub const PS_PATHS: &[&str] = &["/bin/ps", "/usr/bin/ps"];

/// The first of `paths` that `exists` accepts.
pub fn first_existing(
    paths: &[&'static str],
    exists: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    paths.iter().copied().find(|p| exists(p))
}

/// `lsof`'s absolute path on this machine, if it has one.
pub fn lsof_path() -> Option<&'static str> {
    first_existing(LSOF_PATHS, |p| Path::new(p).is_file())
}

/// `lsof -F pc` for the listener on TCP `port`, if `lsof` exists. Read only.
fn lsof_listen(port: u16) -> Option<String> {
    let out = std::process::Command::new(lsof_path()?)
        .args(["-nP", &format!("-iTCP:{port}"), "-sTCP:LISTEN", "-Fpc"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The pid listening on TCP `port` (`lsof`), if it can be read. Read only.
pub fn listener_pid(port: u16) -> Option<u32> {
    parse_lsof(&lsof_listen(port)?).map(|(pid, _)| pid)
}

/// A pid's whole command line (`ps -ww`, never cut at a width), or "" when it
/// cannot be read. Read only.
pub fn args_of(pid: u32) -> String {
    let Some(ps) = first_existing(PS_PATHS, |p| Path::new(p).is_file()) else {
        return String::new();
    };
    std::process::Command::new(ps)
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// The process listening on `port` runs with this `--user-data-dir`.
pub fn listener_has_profile(port: u16, profile_dir: &Path) -> bool {
    listener_pid(port).is_some_and(|pid| argv_names_profile(&args_of(pid), profile_dir))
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
    let (pid, cmd) = parse_lsof(&lsof_listen(port)?)?;
    let args = args_of(pid);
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

    const OURS: &str = "ws://127.0.0.1:9404/devtools/browser/aaaa-1111";
    const OTHER: &str = "ws://127.0.0.1:9404/devtools/browser/bbbb-2222";

    #[test]
    fn ownership_is_the_browser_target_this_session_recorded_at_launch() {
        assert_eq!(browser_path(OURS), Some("/devtools/browser/aaaa-1111"));
        assert_eq!(browser_path("ws://127.0.0.1:9404/devtools/browser/"), None);
        assert_eq!(browser_path("ws://127.0.0.1:9404/devtools/page/x"), None);
        let rec = Some("/devtools/browser/aaaa-1111");
        assert!(owns_recorded(rec, OURS));
        // another Chrome on the port, or this session's Chrome relaunched by someone else
        assert!(!owns_recorded(rec, OTHER));
        // nothing recorded: not proved by the path
        assert!(!owns_recorded(None, OURS));
    }

    #[test]
    fn the_listeners_argv_proves_a_session_recorded_before_config_browser() {
        let p = Path::new("/u/.agent-controller/sessions/chrome/a/profile");
        let main = "/A/Google Chrome --remote-debugging-port=9404 --user-data-dir=/u/.agent-controller/sessions/chrome/a/profile --no-first-run";
        assert!(argv_names_profile(main, p));
        // another session's profile, a longer path, or a helper process
        assert!(!argv_names_profile(
            &main.replace("/a/profile", "/ad-moodboard/profile"),
            p
        ));
        assert!(!argv_names_profile(
            &main.replace("/a/profile", "/a/profile2"),
            p
        ));
        assert!(!argv_names_profile(&format!("{main} --type=renderer"), p));
        assert!(!argv_names_profile("", p));
    }

    #[test]
    fn at_launch_the_endpoint_is_ours_only_when_our_child_listens() {
        assert!(launched_owns(Some(812), 812));
        // another program answered on the port: never taken for ours
        assert!(!launched_owns(Some(16075), 812));
        // the listener cannot be read: not proof, even with our child alive
        assert!(!launched_owns(None, 812));
    }

    #[test]
    fn lsof_and_ps_run_by_absolute_path_only() {
        assert!(LSOF_PATHS
            .iter()
            .chain(PS_PATHS)
            .all(|p| p.starts_with('/')));
        assert_eq!(
            first_existing(LSOF_PATHS, |p| p == "/usr/bin/lsof"),
            Some("/usr/bin/lsof")
        );
        assert_eq!(first_existing(LSOF_PATHS, |_| true), Some("/usr/sbin/lsof"));
        assert_eq!(first_existing(LSOF_PATHS, |_| false), None);
        // no bare name is ever spawned
        let src = include_str!("port.rs");
        assert!(!src.contains(concat!("Command::new(", "\"lsof\")")));
        assert!(!src.contains(concat!("Command::new(", "\"ps\")")));
    }

    #[test]
    fn a_profile_folder_holding_space_dash_dash_is_refused() {
        let bad =
            Path::new("/u/.agent-controller/sessions/chrome/x --remote-allow-origins=*/profile");
        assert!(check_profile_dir(bad).unwrap_err().contains("\" --\""));
        assert!(check_profile_dir(Path::new("/u/a b/profile")).is_ok());
        assert!(check_profile_dir(Path::new("/u/a--b/profile")).is_ok());
        // and argv never proves one: user_data_dir would stop at the " --"
        let argv = format!("/A/Chrome --user-data-dir={} --no-first-run", bad.display());
        assert!(!argv_names_profile(&argv, bad));
    }

    #[test]
    fn another_sessions_chrome_on_the_hashed_port_is_held_not_reused() {
        // The incident: a run's session hashed to 9404 while another profile's
        // Chrome listened there. The old code reused it; now it is skipped.
        let rec = Some("/devtools/browser/aaaa-1111");
        assert_eq!(
            classify(Some(OTHER), |ws| owns_recorded(rec, ws), || true),
            PortState::Held
        );
        // this session has never run: nothing recorded, the listener not ours
        assert_eq!(classify(Some(OTHER), |_| false, || true), PortState::Held);
    }

    #[test]
    fn this_sessions_chrome_is_reused_and_an_empty_port_is_free() {
        let rec = Some("/devtools/browser/aaaa-1111");
        assert_eq!(
            classify(Some(OURS), |ws| owns_recorded(rec, ws), || unreachable!()),
            PortState::Ours
        );
        assert_eq!(classify(None, |_| unreachable!(), || true), PortState::Free);
        // nothing answers DevTools, but something holds the port
        assert_eq!(
            classify(None, |_| unreachable!(), || false),
            PortState::Held
        );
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
