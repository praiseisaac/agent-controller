//! The firefox daemon: a long-lived process that launches/attaches Firefox,
//! owns the BiDi WebSocket + session for the browser's lifetime, and serves
//! action requests over a localhost TCP socket. CLI invocations are thin clients.

use crate::bidi::{BidiClient, BidiSession};
use crate::ensure;
use crate::ipc::{DaemonIdentity, Req, Resp};
use agent_controller_core::{anyhow, LaunchConfig, Result};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Run the daemon to completion (until a `close` request or socket error).
pub async fn run(
    name: String,
    profile_dir: PathBuf,
    addr: String,
    port: u16,
    launch: LaunchConfig,
) -> Result<()> {
    let identity = DaemonIdentity {
        session: name.clone(),
        profile: profile_dir.to_string_lossy().into_owned(),
        port,
    };
    // Take the address before launching anything: if another daemon got it
    // first (two colliding sessions starting together), fail now, before a
    // Firefox exists to be stranded on this session's profile.
    let listener = TcpListener::bind(&addr)
        .await
        .map_err(|e| anyhow!("binding {addr}: {e}"))?;
    let (ws, mut child) = ensure(port, profile_dir, &launch).await?;
    let session = match connect(&ws).await {
        Ok(s) => Arc::new(s),
        Err(e) => {
            // Don't leave the Firefox we just started holding the profile.
            let _ = child.start_kill();
            return Err(e);
        }
    };
    drop(child); // kill_on_drop is false → Firefox persists

    // Watchdog: if the browser is closed/crashes, the BiDi socket dies. Exit the
    // daemon so it stops answering `ping` (and `ensure_daemon` respawns a fresh
    // browser on the next call) instead of lingering and timing out every request.
    {
        let session = Arc::clone(&session);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                if !session.is_connected() {
                    std::process::exit(0);
                }
            }
        });
    }

    loop {
        let (mut stream, _) = match listener.accept().await {
            Ok(c) => c,
            Err(_) => break,
        };
        let mut buf = String::new();
        if stream.read_to_string(&mut buf).await.is_err() {
            continue;
        }
        let req: Req = match serde_json::from_str(buf.trim()) {
            Ok(r) => r,
            Err(_) => continue,
        };
        let close = req.op == "close";
        let resp = dispatch(&session, &identity, req).await;
        if let Ok(mut line) = serde_json::to_string(&resp) {
            line.push('\n');
            let _ = stream.write_all(line.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
        // Exit promptly if the browser died mid-request, too (don't wait for the
        // 500ms watchdog tick).
        if close || !session.is_connected() {
            break;
        }
    }
    Ok(())
}

/// Open the BiDi session on a just-launched Firefox.
async fn connect(ws: &str) -> Result<BidiSession> {
    let client = BidiClient::connect(&format!("{ws}/session"))
        .await
        .map_err(|e| anyhow!("connecting BiDi: {e}"))?;
    BidiSession::establish(client)
        .await
        .map_err(|e| anyhow!("establishing BiDi session: {e}"))
}

async fn dispatch(session: &Arc<BidiSession>, identity: &DaemonIdentity, req: Req) -> Resp {
    let arg = |i: usize| req.args.get(i).cloned().unwrap_or_default();
    let result: std::result::Result<Option<serde_json::Value>, String> = match req.op.as_str() {
        // Say whose daemon this is, so a CLI never drives another session's.
        "ping" => Ok(serde_json::to_value(identity).ok()),
        "navigate" => session.navigate(&arg(0)).await.map(|_| None),
        "eval" => session.evaluate(&arg(0)).await.map(Some),
        "type" => session.type_keys(&arg(0)).await.map(|_| None),
        "press" => session.press(&arg(0)).await.map(|_| None),
        "scroll" => session.scroll(&arg(0), req.n, None).await.map(|_| None),
        "setfiles" => {
            // args[0] = CSS selector for the file input; args[1..] = file paths.
            let selector = arg(0);
            let files: Vec<String> = req.args.iter().skip(1).cloned().collect();
            session.set_files(&selector, &files).await.map(|_| None)
        }
        "screenshot" => session
            .screenshot()
            .await
            .map(|b64| Some(serde_json::Value::String(b64))),
        other => Err(format!("unknown op: {other}")),
    };
    match result {
        Ok(data) => Resp {
            ok: true,
            data,
            error: None,
        },
        Err(e) => Resp {
            ok: false,
            data: None,
            error: Some(e),
        },
    }
}
