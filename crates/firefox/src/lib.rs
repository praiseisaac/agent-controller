//! Firefox backend for `agent-controller`, driving Firefox over WebDriver BiDi.
//!
//! A BiDi session is bound to its WebSocket connection, so control needs a
//! long-lived process to own that connection — the **firefox daemon** (see
//! `daemon.rs`). The CLI is a thin client: `FirefoxController` sends action
//! requests over a localhost TCP socket; the daemon runs them against the live
//! [`BidiSession`]. Instances are keyed by `--session <name>` (default
//! `default`) → an isolated profile + debug port + daemon.
//!
//! ## Automation guidance
//! - Upload files with the `upload @ref <abs path>` verb (BiDi `input.setFiles`):
//!   in-band, no OS picker, no focus stealing, works even on a background tab —
//!   do not open the native dialog.
//! - Do not `pkill __firefox-daemon` while in use: it orphans the BiDi session
//!   and wedges that Firefox (restart the browser to recover).
//! - `@ref`s are `data-abf-ref` DOM attributes; re-snapshot after navigation or a
//!   re-render.
//! - Windows cold-start at 1360x800 (~1.7:1) unless configured
//!   (`Options::launch`, forwarded to the daemon); a running Firefox is not resized.
//!   Canonical guidance: `app/src/guidance.rs`.

pub mod bidi;
pub mod daemon;
pub mod ipc;
mod launch;

use agent_controller_core::{
    anyhow, ports, Backend, BackendFactory, Capabilities, Controller, Element, Identity, Image,
    LaunchConfig, Locator, Options, Rect, Result, ScrollDir, SessionRecord, SessionStore, Snapshot,
};
use async_trait::async_trait;
use base64::Engine;
use ipc::{DaemonIdentity, Req};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// The block a session's first-choice BiDi debug port is hashed into.
const PORT_BASE: u16 = 9300;
const PORT_SPAN: u16 = 100;

/// First-choice debug port for a session with no recorded port (a hash of the
/// instance name, so it can collide with another session's).
pub fn port_for(name: &str) -> u16 {
    ports::hashed_port(name, PORT_BASE, PORT_SPAN)
}

/// Launch this session's Firefox serving BiDi on `port`; returns the ws base
/// url and its pid. Used by the daemon (which then owns the ws). Never attaches
/// to a browser already on `port`: nothing proves it is this session's (the
/// CLI chose a free port, so something there now took it in between).
pub(crate) async fn ensure(
    port: u16,
    profile_dir: PathBuf,
    launch: &LaunchConfig,
) -> Result<(String, tokio::process::Child)> {
    let ws = format!("ws://127.0.0.1:{port}");
    if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
        return Err(anyhow!(
            "port {port} is already in use by another program; not attaching to it"
        ));
    }
    let launched = launch::launch(port, launch, profile_dir)
        .await
        .map_err(|e| anyhow!("launching Firefox: {e}"))?;
    // kill_on_drop is false → Firefox persists once the daemon lets go of it.
    Ok((ws, launched.child))
}

/// Daemon entry point, invoked by the binary's hidden `__firefox-daemon` command.
/// `launch` is the resolved launch config the CLI computed (the daemon does not
/// re-read the config file, so CLI overrides reach the browser).
/// `port` is the BiDi port the CLI chose (`None`, from an older CLI: the hash).
pub async fn run_daemon(
    name: String,
    profile_dir: PathBuf,
    addr: String,
    port: Option<u16>,
    launch: LaunchConfig,
) -> Result<()> {
    let port = port.unwrap_or_else(|| port_for(&name));
    daemon::run(name, profile_dir, addr, port, launch).await
}

fn js_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

pub struct FirefoxController {
    addr: String,
    target: String,
}

#[derive(Deserialize)]
struct RawEl {
    r#ref: String,
    role: Option<String>,
    name: Option<String>,
    value: Option<String>,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

impl FirefoxController {
    async fn call(&self, op: &str, args: Vec<String>, n: i64) -> Result<serde_json::Value> {
        let resp = ipc::request(&self.addr, &Req { op: op.into(), args, n }).await?;
        if resp.ok {
            Ok(resp.data.unwrap_or(serde_json::Value::Null))
        } else {
            Err(anyhow!(resp.error.unwrap_or_else(|| "daemon error".into())))
        }
    }

    async fn eval(&self, js: &str) -> Result<serde_json::Value> {
        self.call("eval", vec![js.to_string()], 0).await
    }
}

#[async_trait]
impl Controller for FirefoxController {
    async fn navigate(&self, target: &str) -> Result<()> {
        let url = if target.contains("://") || target.starts_with("about:") {
            target.to_string()
        } else {
            format!("https://{target}")
        };
        self.call("navigate", vec![url], 0).await.map(|_| ())
    }

    async fn snapshot(&self) -> Result<Snapshot> {
        let js = r##"(() => {
  document.querySelectorAll('[data-abf-ref]').forEach(e => e.removeAttribute('data-abf-ref'));
  const sels = 'a,button,input,select,textarea,[role],[onclick],summary,[contenteditable="true"],h1,h2,h3';
  const visible = (el) => { const r = el.getBoundingClientRect(); const s = getComputedStyle(el); return r.width>0 && r.height>0 && s.visibility!=='hidden' && s.display!=='none'; };
  const out = []; let n = 0;
  document.querySelectorAll(sels).forEach(el => {
    if (!visible(el)) return; n++; const ref = 'e'+n; el.setAttribute('data-abf-ref', ref);
    const r = el.getBoundingClientRect();
    const role = el.getAttribute('role') || el.tagName.toLowerCase();
    let name = (el.getAttribute('aria-label')||el.getAttribute('placeholder')||el.value||el.innerText||el.getAttribute('alt')||el.getAttribute('title')||'').trim().replace(/\s+/g,' ').slice(0,80);
    out.push({ ref, role, name, value: (el.value||''), x: Math.round(r.left), y: Math.round(r.top), w: Math.round(r.width), h: Math.round(r.height) });
  });
  return JSON.stringify(out);
})()"##;
        let v = self.eval(js).await?;
        let json = v.as_str().unwrap_or("[]");
        let raws: Vec<RawEl> = serde_json::from_str(json).unwrap_or_default();
        let elements = raws
            .into_iter()
            .map(|r| Element {
                r#ref: r.r#ref,
                role: r.role,
                label: r.name.filter(|s| !s.is_empty()),
                value: r.value.filter(|s| !s.is_empty()),
                frame: Rect {
                    x: r.x,
                    y: r.y,
                    width: r.w,
                    height: r.h,
                },
                enabled: true,
                actions: Vec::new(),
            })
            .collect();
        Ok(Snapshot { elements })
    }

    async fn click(&self, loc: &Locator) -> Result<()> {
        let js = match loc {
            Locator::Ref(r) => format!(
                "(() => {{ const el=document.querySelector('[data-abf-ref=\"{r}\"]'); if(!el) throw new Error('no element @{r}'); el.scrollIntoView({{block:'center'}}); if(el.focus) try{{el.focus();}}catch(e){{}} el.click(); return true; }})()"
            ),
            Locator::Css(s) => format!(
                "(() => {{ const el=document.querySelector({sel}); if(!el) throw new Error('no element'); el.scrollIntoView({{block:'center'}}); if(el.focus) try{{el.focus();}}catch(e){{}} el.click(); return true; }})()",
                sel = js_str(s)
            ),
            Locator::Label(s) | Locator::Text(s) => format!(
                "(() => {{ const t={needle}.toLowerCase(); const el=[...document.querySelectorAll('a,button,input,select,textarea,[role],[onclick],summary')].find(e => ((e.innerText||e.value||e.getAttribute('aria-label')||'').trim().toLowerCase().includes(t)) && e.getBoundingClientRect().width>0); if(!el) throw new Error('no element with text'); el.scrollIntoView({{block:'center'}}); if(el.focus) try{{el.focus();}}catch(e){{}} el.click(); return true; }})()",
                needle = js_str(&s.to_lowercase())
            ),
            Locator::Role { role, name } => format!(
                "(() => {{ const role={r}; const nm={n}; const el=[...document.querySelectorAll('[role],a,button,input,select,textarea')].find(e => ((e.getAttribute('role')||e.tagName.toLowerCase())===role) && (!nm || ((e.innerText||e.value||e.getAttribute('aria-label')||'').toLowerCase().includes(nm)))); if(!el) throw new Error('no matching role'); el.scrollIntoView({{block:'center'}}); el.click(); return true; }})()",
                r = js_str(role),
                n = js_str(&name.clone().unwrap_or_default().to_lowercase())
            ),
            Locator::Point { x, y } => format!(
                "(() => {{ const el=document.elementFromPoint({x},{y}); if(!el) throw new Error('no element at point'); el.click(); return true; }})()"
            ),
        };
        self.eval(&js).await.map(|_| ())
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        self.call("type", vec![text.to_string()], 0).await.map(|_| ())
    }

    async fn press(&self, key: &str) -> Result<()> {
        self.call("press", vec![key.to_string()], 0).await.map(|_| ())
    }

    async fn scroll(&self, dir: ScrollDir, amount: i32) -> Result<()> {
        let d = match dir {
            ScrollDir::Up => "up",
            ScrollDir::Down => "down",
            ScrollDir::Left => "left",
            ScrollDir::Right => "right",
        };
        self.call("scroll", vec![d.to_string()], amount as i64)
            .await
            .map(|_| ())
    }

    async fn screenshot(&self) -> Result<Image> {
        let v = self.call("screenshot", vec![], 0).await?;
        let b64 = v.as_str().ok_or_else(|| anyhow!("screenshot returned no data"))?;
        let data = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .map_err(|e| anyhow!("decoding screenshot: {e}"))?;
        Ok(Image {
            data,
            format: "png".into(),
        })
    }

    async fn set_files(&self, loc: &Locator, paths: &[String]) -> Result<()> {
        let selector = match loc {
            Locator::Ref(r) => format!("[data-abf-ref=\"{r}\"]"),
            Locator::Css(s) => s.clone(),
            _ => {
                return Err(anyhow!(
                    "upload requires an @ref or css: locator addressing the file <input>"
                ))
            }
        };
        let mut args = vec![selector];
        args.extend(paths.iter().cloned());
        self.call("setfiles", args, 0).await.map(|_| ())
    }

    fn backend(&self) -> Backend {
        Backend::Firefox
    }

    fn target(&self) -> String {
        self.target.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            eval: true,
            network: true,
            menus: false,
            coordinates: true,
            screenshot: true,
            upload: true,
        }
    }
}

/// The profile path a daemon identifies itself by: created if missing, then
/// made absolute and canonical (symlinks and `..` resolved), so two stores
/// never share one.
fn identity_path(profile: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(profile)
        .map_err(|e| anyhow!("creating profile dir {}: {e}", profile.display()))?;
    let abs = std::path::absolute(profile)?;
    Ok(abs.canonicalize().unwrap_or(abs))
}

/// `ps` listing of every process's pid and command line (no environment).
fn ps_listing() -> String {
    std::process::Command::new("ps")
        .args(["-axww", "-o", "pid=,command="])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// The pid of a Firefox running on `profile_dir`, from a `ps` listing: a
/// `firefox` command launched with `--profile <profile_dir>` (how this
/// backend starts it). Helper processes (`plugin-container`) don't match.
fn firefox_on_profile(listing: &str, profile_dir: &Path) -> Option<u32> {
    let want = format!("--profile {}", profile_dir.display());
    listing.lines().find_map(|line| {
        let line = line.trim_start();
        let (pid, cmd) = line.split_once(char::is_whitespace)?;
        let exe = cmd.split(" --").next().unwrap_or(cmd);
        let is_firefox = Path::new(exe.trim())
            .file_name()
            .is_some_and(|n| n.to_string_lossy().to_lowercase().starts_with("firefox"));
        let on_profile = cmd
            .match_indices(&want)
            .any(|(i, _)| matches!(cmd[i + want.len()..].chars().next(), None | Some(' ')));
        (is_firefox && on_profile).then(|| pid.parse().ok()).flatten()
    })
}

/// The refusal when this session's Firefox outlived its daemon.
fn orphan_message(name: &str, pid: u32, profile: &Path, port: Option<u16>) -> String {
    let on = port.map(|p| format!(" on port {p}")).unwrap_or_default();
    format!(
        "firefox/{name}: this session's Firefox (pid {pid}) is still running{on} on its profile \
         {}, but its daemon is gone, so it can't be driven and a second Firefox can't open that \
         profile. Quit that Firefox (kill {pid}), then retry.",
        profile.display()
    )
}

/// What answered `ping` at a session's daemon address.
#[derive(Debug, PartialEq)]
enum DaemonFound {
    /// Nothing that speaks the daemon protocol.
    Nothing,
    /// This session's daemon (same session name and profile folder).
    Ours(DaemonIdentity),
    /// Another session's daemon: never drive it.
    Other(DaemonIdentity),
    /// A daemon from before daemons said whose they are: unprovable.
    Unidentified,
}

/// Classify a `ping` reply against this session's name and profile.
fn classify(reply: Option<&ipc::Resp>, name: &str, profile_dir: &Path) -> DaemonFound {
    let Some(resp) = reply.filter(|r| r.ok) else {
        return DaemonFound::Nothing;
    };
    let Some(data) = resp.data.as_ref() else {
        return DaemonFound::Unidentified;
    };
    match serde_json::from_value::<DaemonIdentity>(data.clone()) {
        Ok(id) if id.session == name && Path::new(&id.profile) == profile_dir => {
            DaemonFound::Ours(id)
        }
        Ok(id) => DaemonFound::Other(id),
        Err(_) => DaemonFound::Unidentified,
    }
}

/// A running (or just spawned) daemon for this session.
struct DaemonAt {
    addr: String,
    /// The BiDi port its Firefox uses.
    port: u16,
    /// Whether this call spawned it (and so launched the browser with `launch`).
    spawned: bool,
}

/// Ensure this session's firefox daemon is running and reachable, on its
/// recorded address (else the hashed one). A daemon there that is not this
/// session's is never used: a fresh daemon and Firefox start on free ports.
async fn ensure_daemon(
    name: &str,
    profile_dir: &Path,
    config: &serde_json::Value,
    launch: &LaunchConfig,
    notices: &mut Vec<String>,
) -> Result<DaemonAt> {
    let ping = Req {
        op: "ping".into(),
        args: vec![],
        n: 0,
    };
    let recorded_addr = config.get("daemon").and_then(|v| v.as_str());
    let want_daemon = recorded_addr
        .and_then(ipc::addr_port)
        .unwrap_or_else(|| ipc::daemon_port_for(name));
    let addr = ipc::daemon_addr_on(want_daemon);
    let reply = ipc::request(&addr, &ping).await.ok();
    let mut avoid_daemon = vec![];
    match classify(reply.as_ref(), name, profile_dir) {
        DaemonFound::Ours(id) => {
            return Ok(DaemonAt {
                addr,
                port: id.port,
                spawned: false,
            })
        }
        DaemonFound::Unidentified => {
            return Err(anyhow!(
                "firefox/{name}: the firefox daemon at {addr} is from an older agent-controller \
                 and can't say which session it serves, so it is not used. Quit the Firefox it \
                 drives (the daemon exits with it), then retry."
            ))
        }
        DaemonFound::Other(other) => {
            notices.push(format!(
                "note: {addr} is firefox/{}'s daemon, not firefox/{name}'s; starting \
                 firefox/{name} on its own ports.",
                other.session
            ));
            avoid_daemon.push(want_daemon);
        }
        DaemonFound::Nothing => {}
    }
    // No daemon of ours, but a Firefox may still run on this session's
    // profile (its daemon was killed or crashed). A second Firefox can't open
    // a profile in use, so name that one instead of failing later.
    let recorded_port = ports::recorded_port(config, "port");
    if let Some(pid) = firefox_on_profile(&ps_listing(), profile_dir) {
        return Err(anyhow!("{}", orphan_message(name, pid, profile_dir, recorded_port)));
    }
    let daemon_port = ports::choose_free_port(
        want_daemon,
        ipc::DAEMON_PORT_BASE,
        ipc::DAEMON_PORT_SPAN,
        &avoid_daemon,
    )
    .ok_or_else(|| anyhow!("firefox/{name}: no free port for the firefox daemon"))?;
    let want_port = ports::preferred_port(config, "port", port_for(name));
    let port = ports::choose_free_port(want_port, PORT_BASE, PORT_SPAN, &[daemon_port])
        .ok_or_else(|| anyhow!("firefox/{name}: no free port for Firefox"))?;
    if port != want_port {
        notices.push(format!(
            "note: port {want_port} is taken by another browser or program; firefox/{name} uses \
             port {port} (recorded in its session)."
        ));
    }
    let addr = ipc::daemon_addr_on(daemon_port);
    let launch_json = serde_json::to_string(launch)?;
    // Spawn ourselves in daemon mode, detached.
    let exe = std::env::current_exe()?;
    let mut log = std::env::temp_dir();
    log.push("agent-controller");
    let _ = std::fs::create_dir_all(&log);
    log.push(format!("firefox-daemon-{name}.log"));
    let out = std::fs::File::create(&log)?;
    let err = out.try_clone()?;
    std::process::Command::new(exe)
        .args([
            "__firefox-daemon",
            "--session",
            name,
            "--profile",
            &profile_dir.to_string_lossy(),
            "--addr",
            &addr,
            "--port",
            &port.to_string(),
            "--launch",
            &launch_json,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .map_err(|e| anyhow!("spawning firefox daemon: {e}"))?;
    for _ in 0..120 {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let reply = ipc::request(&addr, &ping).await.ok();
        match classify(reply.as_ref(), name, profile_dir) {
            DaemonFound::Ours(id) => {
                return Ok(DaemonAt {
                    addr,
                    port: id.port,
                    spawned: true,
                })
            }
            DaemonFound::Nothing => {}
            _ => {
                return Err(anyhow!(
                    "firefox/{name}: something other than this session's daemon took {addr}; \
                     not using it. Retry."
                ))
            }
        }
    }
    Err(anyhow!(
        "firefox daemon did not become ready; see {}",
        log.display()
    ))
}

/// Session-aware entry point for the Firefox backend.
pub struct FirefoxFactory;

#[async_trait]
impl BackendFactory for FirefoxFactory {
    fn backend(&self) -> Backend {
        Backend::Firefox
    }

    async fn identify(&self, opts: &Options) -> Result<Identity> {
        let name = opts.session.clone().unwrap_or_else(|| "default".to_string());
        Ok(Identity {
            id: format!("firefox/{name}"),
            target: name,
        })
    }

    async fn open(
        &self,
        rec: &mut SessionRecord,
        store: &SessionStore,
        opts: &Options,
    ) -> Result<Box<dyn Controller>> {
        let name = rec.target.clone();
        // Absolute and canonical: the daemon's identity compares this path,
        // and a relative store (`AGENT_CONTROLLER_HOME=.ac`) would give two
        // projects the same string.
        let profile_dir = identity_path(&store.paths(&rec.id)?.dir.join("profile"))?;
        let DaemonAt {
            addr,
            port,
            spawned,
        } = ensure_daemon(&name, &profile_dir, &rec.config, &opts.launch, &mut rec.notices).await?;
        rec.runtime.endpoint = Some(addr.clone());
        rec.runtime.alive = true;
        // Record the launch settings the running browser was started with; a
        // resumed session keeps the ones it launched under.
        let launched_with = if spawned {
            serde_json::to_value(&opts.launch).unwrap_or(serde_json::Value::Null)
        } else {
            rec.config.get("launch").cloned().unwrap_or(serde_json::Value::Null)
        };
        rec.config = serde_json::json!({
            "port": port,
            "daemon": addr,
            "launch": launched_with,
        });
        Ok(Box::new(FirefoxController {
            addr,
            target: name,
        }))
    }
}

#[cfg(test)]
mod port_tests {
    use super::*;
    use ipc::Resp;
    use serde_json::json;

    fn reply(data: Option<serde_json::Value>) -> Resp {
        Resp {
            ok: true,
            data,
            error: None,
        }
    }

    fn id(session: &str, profile: &str, port: u16) -> serde_json::Value {
        json!({ "session": session, "profile": profile, "port": port })
    }

    #[test]
    fn our_daemon_is_recognised_with_its_port() {
        let profile = Path::new("/store/sessions/firefox/work/profile");
        let r = reply(Some(id("work", "/store/sessions/firefox/work/profile", 9342)));
        assert_eq!(
            classify(Some(&r), "work", profile),
            DaemonFound::Ours(DaemonIdentity {
                session: "work".into(),
                profile: profile.to_string_lossy().into(),
                port: 9342,
            })
        );
    }

    #[test]
    fn another_sessions_daemon_on_our_hashed_port_is_not_ours() {
        let profile = Path::new("/store/sessions/firefox/work/profile");
        // A colliding session name.
        let r = reply(Some(id("other", "/store/sessions/firefox/other/profile", 9342)));
        assert!(matches!(classify(Some(&r), "work", profile), DaemonFound::Other(_)));
        // Same name, another session store (another AGENT_CONTROLLER_HOME).
        let r = reply(Some(id("work", "/elsewhere/sessions/firefox/work/profile", 9342)));
        assert!(matches!(classify(Some(&r), "work", profile), DaemonFound::Other(_)));
    }

    #[test]
    fn an_old_daemon_without_identity_is_unprovable() {
        let profile = Path::new("/p");
        assert_eq!(classify(Some(&reply(None)), "work", profile), DaemonFound::Unidentified);
        assert_eq!(
            classify(Some(&reply(Some(json!("pong")))), "work", profile),
            DaemonFound::Unidentified
        );
    }

    #[test]
    fn no_reply_or_an_error_reply_is_nothing() {
        let profile = Path::new("/p");
        assert_eq!(classify(None, "work", profile), DaemonFound::Nothing);
        let err = Resp {
            ok: false,
            data: None,
            error: Some("x".into()),
        };
        assert_eq!(classify(Some(&err), "work", profile), DaemonFound::Nothing);
    }

    #[test]
    fn relative_stores_in_two_projects_get_different_identities() {
        let root = std::env::temp_dir().join(format!("ac-relstore-{}", std::process::id()));
        let (a, b) = (root.join("proj-a"), root.join("proj-b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let rel = Path::new(".ac/sessions/firefox/default/profile");
        let pa = identity_path(&a.join(rel)).unwrap();
        let pb = identity_path(&b.join(rel)).unwrap();
        // Relative input becomes absolute.
        let cwd_rel = identity_path(Path::new("target/ac-relstore-test/profile")).unwrap();
        let _ = std::fs::remove_dir_all("target/ac-relstore-test");
        let _ = std::fs::remove_dir_all(&root);
        assert!(pa.is_absolute() && pb.is_absolute() && cwd_rel.is_absolute());
        assert_ne!(pa, pb);
        // Project B's daemon is not ours from project A.
        let r = reply(Some(id("default", &pb.to_string_lossy(), 9342)));
        assert!(matches!(classify(Some(&r), "default", &pa), DaemonFound::Other(_)));
    }

    #[test]
    fn a_firefox_left_on_our_profile_is_found_and_named() {
        let prof = Path::new("/store/sessions/firefox/work/profile");
        let ps = "  101 /usr/sbin/cupsd -l\n\
  202 /Applications/Firefox Nightly.app/Contents/MacOS/firefox --remote-debugging-port 9342 --remote-allow-hosts localhost,127.0.0.1 --profile /store/sessions/firefox/work/profile --no-remote --new-instance\n\
  203 /Applications/Firefox Nightly.app/Contents/MacOS/plugin-container.app/Contents/MacOS/plugin-container -isForBrowser --profile /store/sessions/firefox/work/profile\n";
        assert_eq!(firefox_on_profile(ps, prof), Some(202));
        // Another session's profile, or one whose path only starts like ours.
        assert_eq!(firefox_on_profile(ps, Path::new("/store/sessions/firefox/other/profile")), None);
        let longer = "  303 /usr/bin/firefox --profile /store/sessions/firefox/work/profile2 --headless\n";
        assert_eq!(firefox_on_profile(longer, prof), None);
        let msg = orphan_message("work", 202, prof, Some(9342));
        assert!(msg.contains("pid 202") && msg.contains("port 9342") && msg.contains(&prof.display().to_string()));
    }

    #[test]
    fn daemon_addresses_round_trip_and_hash_as_before() {
        assert_eq!(ipc::addr_port(&ipc::daemon_addr_on(9733)), Some(9733));
        let p = ipc::daemon_port_for("work");
        assert!((9700..9800).contains(&p));
        assert!((9300..9400).contains(&port_for("work")));
    }
}
