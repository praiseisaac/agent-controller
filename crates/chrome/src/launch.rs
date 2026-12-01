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

pub fn find_chrome() -> Option<String> {
    if let Ok(p) = std::env::var("CHROME_BIN") {
        if std::path::Path::new(&p).exists() {
            return Some(p);
        }
    }
    DEFAULT_CHROME_PATHS
        .iter()
        .find(|p| std::path::Path::new(p).exists())
        .map(|p| p.to_string())
}

/// Launch Chrome with `--remote-debugging-port` and an isolated profile, sized
/// per `launch`, then wait until the CDP HTTP endpoint is up. Left running
/// after this process exits.
pub async fn launch(port: u16, profile_dir: PathBuf, launch: &LaunchConfig) -> Result<Option<u32>> {
    let bin = find_chrome()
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
