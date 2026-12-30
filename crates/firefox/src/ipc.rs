//! Line-delimited JSON IPC between the ephemeral CLI (client) and the long-lived
//! firefox daemon that owns the BiDi WebSocket. One request → one response per
//! connection, over a localhost TCP socket (cross-platform).

use agent_controller_core::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Serialize, Deserialize)]
pub struct Req {
    pub op: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub n: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Resp {
    pub ok: bool,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
}

/// The block a session's first-choice daemon port is hashed into (distinct
/// from the BiDi debug port's).
pub const DAEMON_PORT_BASE: u16 = 9700;
pub const DAEMON_PORT_SPAN: u16 = 100;

/// First-choice daemon port for a session with no recorded daemon address (a
/// hash of its name, so it can collide with another session's).
pub fn daemon_port_for(name: &str) -> u16 {
    agent_controller_core::ports::hashed_port(name, DAEMON_PORT_BASE, DAEMON_PORT_SPAN)
}

/// The loopback address of a daemon on `port`.
pub fn daemon_addr_on(port: u16) -> String {
    format!("127.0.0.1:{port}")
}

/// The port in a `127.0.0.1:<port>` daemon address.
pub fn addr_port(addr: &str) -> Option<u16> {
    addr.rsplit_once(':')?.1.parse().ok()
}

/// Who a daemon serves, returned by `ping`: the session name, the profile
/// folder its Firefox runs on, and that Firefox's BiDi port. The profile path
/// is unique per session store, so a match proves the daemon is this
/// session's. Daemons from before this existed answer `ping` with no data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonIdentity {
    pub session: String,
    pub profile: String,
    pub port: u16,
}

/// Send one request to the daemon and read its response.
pub async fn request(addr: &str, req: &Req) -> Result<Resp> {
    let mut stream = TcpStream::connect(addr)
        .await
        .map_err(|e| anyhow!("connecting to firefox daemon at {addr}: {e}"))?;
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stream.write_all(line.as_bytes()).await?;
    stream.shutdown().await.ok(); // half-close so the daemon reads to EOF
    let mut buf = String::new();
    stream.read_to_string(&mut buf).await?;
    serde_json::from_str(buf.trim()).map_err(|e| anyhow!("bad daemon response {buf:?}: {e}"))
}
