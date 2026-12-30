//! Lifecycle for `idb_companion`: ensure a persistent gRPC server is running for
//! a given simulator UDID, reusing one across CLI invocations.

use agent_controller_core::{anyhow, ports, Result};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::idb::companion_service_client::CompanionServiceClient;

/// The block a simulator's first-choice companion port is hashed into.
const PORT_BASE: u16 = 11000;
const PORT_SPAN: u16 = 1000;

/// First-choice companion port in 11000..=11999 derived from the UDID
/// (FNV-1a). Two UDIDs can hash to the same port, so [`ensure`] checks which
/// simulator a companion there serves before using it.
pub fn port_for(udid: &str) -> u16 {
    ports::hashed_port(udid, PORT_BASE, PORT_SPAN)
}

/// Which simulator the companion at `endpoint` serves (`describe`), or `None`
/// if nothing answers there or it doesn't say.
async fn served_udid(endpoint: &str) -> Option<String> {
    let mut c = CompanionServiceClient::connect(endpoint.to_string()).await.ok()?;
    let resp = c
        .describe(crate::idb::TargetDescriptionRequest {
            fetch_diagnostics: false,
        })
        .await
        .ok()?
        .into_inner();
    resp.target_description.map(|t| t.udid)
}

/// What answers on a companion port, for this simulator.
#[derive(Debug, PartialEq)]
enum Found {
    /// A companion for this simulator: use it.
    Ours,
    /// A companion for another simulator, or one that won't say which.
    Other,
    /// No companion.
    Nothing,
}

fn classify(reachable: bool, served: Option<&str>, udid: &str) -> Found {
    match served {
        Some(u) if u.eq_ignore_ascii_case(udid) => Found::Ours,
        _ if reachable => Found::Other,
        _ => Found::Nothing,
    }
}

async fn probe(endpoint: &str) -> bool {
    CompanionServiceClient::connect(endpoint.to_string())
        .await
        .is_ok()
}

fn spawn(udid: &str, port: u16, log: &std::path::Path) -> Result<u32> {
    let out = std::fs::File::create(log)?;
    let err = out.try_clone()?;
    let child = Command::new("idb_companion")
        .args([
            "--udid",
            udid,
            "--grpc-port",
            &port.to_string(),
            "--log-level",
            "info",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()
        .map_err(|e| {
            anyhow!(
                "failed to spawn idb_companion ({e}). Install with: \
                 brew install facebook/fb/idb-companion"
            )
        })?;
    Ok(child.id())
}

/// Ensure a companion is serving for `udid`; return its gRPC endpoint, its
/// port and, if we spawned it this call, its pid. `recorded` is the port the
/// session last used (else the hash). A companion that serves another
/// simulator is never used: one for this simulator starts on a free port.
/// `log` is where a freshly-spawned companion logs.
pub async fn ensure(
    udid: &str,
    recorded: Option<u16>,
    log: &std::path::Path,
) -> Result<(String, u16, Option<u32>)> {
    let preferred = recorded.unwrap_or_else(|| port_for(udid));
    let endpoint = format!("http://127.0.0.1:{preferred}");
    let reachable = probe(&endpoint).await;
    let served = if reachable { served_udid(&endpoint).await } else { None };
    let mut avoid = vec![];
    match classify(reachable, served.as_deref(), udid) {
        Found::Ours => return Ok((endpoint, preferred, None)),
        Found::Other => avoid.push(preferred),
        Found::Nothing => {}
    }
    let port = ports::choose_free_port(preferred, PORT_BASE, PORT_SPAN, &avoid)
        .ok_or_else(|| anyhow!("no free port for idb_companion"))?;
    if port != preferred {
        eprintln!(
            "note: port {preferred} is taken by another simulator's companion or program; \
             ios-sim/{udid} uses port {port} (recorded in its session)."
        );
    }
    let endpoint = format!("http://127.0.0.1:{port}");
    let pid = spawn(udid, port, log)?;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if probe(&endpoint).await {
            return match served_udid(&endpoint).await {
                Some(u) if u.eq_ignore_ascii_case(udid) => Ok((endpoint, port, Some(pid))),
                Some(other) => Err(anyhow!(
                    "the companion on port {port} serves simulator {other}, not {udid}; not using it"
                )),
                // Up but not describing yet: keep waiting.
                None => continue,
            };
        }
    }
    Err(anyhow!(
        "idb_companion did not become reachable on {endpoint}; see {}",
        log.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_companion_for_this_simulator_is_ours() {
        assert_eq!(classify(true, Some("ABC-1"), "abc-1"), Found::Ours);
    }

    #[test]
    fn a_companion_for_another_simulator_is_not_used() {
        assert_eq!(classify(true, Some("XYZ-2"), "ABC-1"), Found::Other);
        // Reachable but won't say which simulator: not provably ours.
        assert_eq!(classify(true, None, "ABC-1"), Found::Other);
    }

    #[test]
    fn nothing_there_is_nothing() {
        assert_eq!(classify(false, None, "ABC-1"), Found::Nothing);
    }

    #[test]
    fn hash_is_unchanged_for_existing_companions() {
        let p = port_for("ABC-1");
        assert!((11000..12000).contains(&p));
    }
}
