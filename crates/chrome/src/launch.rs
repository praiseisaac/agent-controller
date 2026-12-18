//! Launch Chrome with CDP enabled and discover a page target's WebSocket URL.

use agent_controller_core::{anyhow, LaunchConfig, Result};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

#[cfg(target_os = "macos")]
const DEFAULT_CHROME_PATHS: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
];

#[cfg(target_os = "windows")]
const DEFAULT_CHROME_PATHS: &[&str] = &[
    "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
    "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
];

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const DEFAULT_CHROME_PATHS: &[&str] = &[
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
];

/// Spawn detached so the browser's helper processes don't keep the launching
/// CLI's process group/pipe alive, and so the browser survives the CLI exiting.
fn spawn_detached(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn()
}

/// A browser used only for headless launches (`AGENT_CONTROLLER_HEADLESS=1`,
/// `--headless`), e.g. Chrome for Testing's `chrome-headless-shell`. Headed
/// launches never read it: they keep `$CHROME_BIN` or the installed Chrome.
pub const ENV_HEADLESS_CHROME_BIN: &str = "AGENT_CONTROLLER_HEADLESS_CHROME_BIN";

pub fn find_chrome(headless: bool) -> Option<String> {
    pick_chrome(
        headless,
        |k| std::env::var(k).ok(),
        |p| std::path::Path::new(p).exists(),
    )
}

/// The browser a launch runs: for a headless launch the headless-only binary
/// when it is set and exists, then `$CHROME_BIN` when it exists, then the first
/// installed default. A set but missing path is passed over, never an error.
fn pick_chrome(
    headless: bool,
    env: impl Fn(&str) -> Option<String>,
    exists: impl Fn(&str) -> bool,
) -> Option<String> {
    let headless_bin = if headless {
        env(ENV_HEADLESS_CHROME_BIN)
    } else {
        None
    };
    headless_bin
        .into_iter()
        .chain(env("CHROME_BIN"))
        .filter(|p| !p.is_empty())
        .chain(DEFAULT_CHROME_PATHS.iter().map(|p| p.to_string()))
        .find(|p| exists(p))
}

/// Launch Chrome with `--remote-debugging-port` and an isolated profile, sized
/// per `launch`, then wait until the CDP HTTP endpoint is up. Left running
/// after this process exits.
pub async fn launch(port: u16, profile_dir: PathBuf, launch: &LaunchConfig) -> Result<Option<u32>> {
    let bin = find_chrome(launch.is_headless())
        .ok_or_else(|| anyhow!("Chrome not found. Set $CHROME_BIN or install Google Chrome."))?;
    crate::port::check_profile_dir(&profile_dir).map_err(|e| anyhow!(e))?;
    // Fail closed before anything starts: without lsof, the launched Chrome
    // cannot be told from another program that binds the port first.
    if crate::port::lsof_path().is_none() {
        return Err(anyhow!(
            "cannot prove a launched Chrome is this session's: no lsof at {}",
            crate::port::LSOF_PATHS.join(" or ")
        ));
    }
    std::fs::create_dir_all(&profile_dir).ok();

    let (w, h) = launch.window_size();
    let mut cmd = Command::new(&bin);
    cmd.arg(format!("--remote-debugging-port={port}"))
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--remote-allow-origins=*")
        .arg(format!("--window-size={w},{h}"));
    if let Some((x, y)) = launch.window_position() {
        cmd.arg(format!("--window-position={x},{y}"));
    }
    if launch.is_headless() {
        cmd.arg("--headless=new");
    }
    cmd.args(&launch.args);
    cmd.arg("about:blank")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = spawn_detached(&mut cmd).map_err(|e| anyhow!("spawning Chrome: {e}"))?;
    let pid = child.id();

    // Up only when the endpoint on `port` is the Chrome just spawned: the
    // port's listener is our child (`port::launched_owns`). An answer from
    // another program on the port is never taken for ours. (Chrome's
    // DevToolsActivePort file is not read: Chrome 158 does not write it for a
    // fixed --remote-debugging-port.)
    let mut answered = false;
    for _ in 0..100 {
        if browser_ws(port).await.is_some() {
            answered = true;
            let listener = crate::port::listener_pid(port);
            // or a listener on this exact profile: a wrapper (Linux's
            // google-chrome script) may leave Chrome as a child of our child
            let on_profile = listener.is_some_and(|l| {
                crate::port::argv_names_profile(&crate::port::args_of(l), &profile_dir)
            });
            if crate::port::launched_owns(listener, pid) || on_profile {
                // Detach: don't wait, don't kill — Chrome persists across CLI invocations.
                drop(child);
                return Ok(Some(pid));
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(anyhow!(
                "Chrome exited ({status}) before its DevTools endpoint came up on port {port}{}",
                crate::port::held_by(port)
            ));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    drop(child);
    if answered {
        Err(anyhow!(
            "port {port} answered, but not as this session's Chrome (pid {pid}){}",
            crate::port::held_by(port)
        ))
    } else {
        Err(anyhow!(
            "Chrome CDP endpoint did not come up on port {port}"
        ))
    }
}

/// The `webSocketDebuggerUrl` of the browser answering `/json/version` on
/// `port`, if one does.
pub async fn browser_ws(port: u16) -> Option<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .ok()?;
    let v: serde_json::Value = client
        .get(format!("http://127.0.0.1:{port}/json/version"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    v.get("webSocketDebuggerUrl")
        .and_then(|w| w.as_str())
        .map(str::to_string)
}

/// Find (or create) a page target and return its `webSocketDebuggerUrl`.
pub async fn page_ws(port: u16) -> Result<String> {
    let list: Vec<serde_json::Value> = reqwest::get(format!("http://127.0.0.1:{port}/json"))
        .await
        .map_err(|e| anyhow!("listing CDP targets: {e}"))?
        .json()
        .await
        .map_err(|e| anyhow!("parsing CDP targets: {e}"))?;
    if let Some(ws) = list
        .iter()
        .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
        .and_then(|t| t.get("webSocketDebuggerUrl"))
        .and_then(|v| v.as_str())
    {
        return Ok(ws.to_string());
    }
    // No page target: create one.
    let created: serde_json::Value =
        reqwest::get(format!("http://127.0.0.1:{port}/json/new?about:blank"))
            .await
            .map_err(|e| anyhow!("creating CDP target: {e}"))?
            .json()
            .await
            .map_err(|e| anyhow!("parsing new target: {e}"))?;
    created
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no page target available"))
}

#[cfg(test)]
mod pick_tests {
    use super::*;

    const SHELL: &str = "/cache/chrome-headless-shell";
    const BIN: &str = "/opt/chrome";

    fn pick(headless: bool, vars: &[(&str, &str)], present: &[&str]) -> Option<String> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let present: Vec<String> = present.iter().map(|p| p.to_string()).collect();
        pick_chrome(
            headless,
            |k| vars.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone()),
            |p| present.iter().any(|q| q == p),
        )
    }

    #[test]
    fn a_headless_launch_takes_the_headless_binary_first() {
        let vars = [(ENV_HEADLESS_CHROME_BIN, SHELL), ("CHROME_BIN", BIN)];
        assert_eq!(pick(true, &vars, &[SHELL, BIN]).as_deref(), Some(SHELL));
    }

    #[test]
    fn a_headed_launch_never_takes_the_headless_binary() {
        let vars = [(ENV_HEADLESS_CHROME_BIN, SHELL)];
        let installed = DEFAULT_CHROME_PATHS[0];
        assert_eq!(
            pick(false, &vars, &[SHELL, installed]).as_deref(),
            Some(installed)
        );
        assert_eq!(pick(false, &vars, &[SHELL]), None);
        let vars = [(ENV_HEADLESS_CHROME_BIN, SHELL), ("CHROME_BIN", BIN)];
        assert_eq!(pick(false, &vars, &[SHELL, BIN]).as_deref(), Some(BIN));
    }

    #[test]
    fn a_missing_or_empty_headless_binary_falls_back_to_today() {
        let installed = DEFAULT_CHROME_PATHS[0];
        let vars = [(ENV_HEADLESS_CHROME_BIN, SHELL), ("CHROME_BIN", BIN)];
        assert_eq!(pick(true, &vars, &[BIN]).as_deref(), Some(BIN));
        let vars = [(ENV_HEADLESS_CHROME_BIN, "")];
        assert_eq!(
            pick(true, &vars, &["", installed]).as_deref(),
            Some(installed)
        );
        assert_eq!(pick(true, &[], &[installed]).as_deref(), Some(installed));
    }
}
