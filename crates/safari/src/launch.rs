//! Start a session's own `safaridriver` WebDriver server on a given port.

use agent_controller_core::{anyhow, Result};
use std::os::unix::process::CommandExt;
use std::process::Stdio;
use std::time::Duration;

use crate::webdriver::WdClient;

/// Start this session's own safaridriver on `port` (chosen free by the
/// caller), detached; returns its pid. Never adopts a server already there:
/// nothing proves it is this session's.
pub async fn start(port: u16) -> Result<Option<u32>> {
    let base = format!("http://127.0.0.1:{port}");
    if WdClient::ready(&base).await {
        return Err(anyhow!(
            "port {port} is already served by another safaridriver; not using it"
        ));
    }
    let child = std::process::Command::new("safaridriver")
        .arg("-p")
        .arg(port.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| anyhow!("spawning safaridriver: {e}"))?;
    let pid = child.id();
    drop(child);
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if WdClient::ready(&base).await {
            return Ok(Some(pid));
        }
    }
    Err(anyhow!("safaridriver did not become ready on port {port}"))
}

/// `doctor`'s probe: a safaridriver on its dedicated `port`, reusing one
/// already there (the probe only opens and deletes a throwaway WebDriver
/// session, so whose driver it is doesn't matter). Sessions never use this.
pub async fn ensure_probe(port: u16) -> Result<Option<u32>> {
    if WdClient::ready(&format!("http://127.0.0.1:{port}")).await {
        return Ok(None);
    }
    start(port).await
}

/// Whether `pid` is a running safaridriver (the one this session spawned and
/// recorded). Reads the process name only (`ps -o comm=`).
pub fn is_safaridriver(pid: u32) -> bool {
    std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .is_some_and(|o| String::from_utf8_lossy(&o.stdout).trim().ends_with("safaridriver"))
}
