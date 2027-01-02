//! Session port choice, shared by the backends that keep a server on a local
//! port between CLI calls (Chrome's CDP port, Firefox's BiDi port and daemon,
//! safaridriver, ios-sim's `idb_companion`).
//!
//! A session's port starts as a hash of its name into a small block. A hash
//! can collide: two names can map to the same port. So the hash is only the
//! *first choice* for a new session. Whatever answers on a port is never
//! assumed to be this session's: each backend proves ownership its own way,
//! and when the first choice is taken by anything else, [`choose_port`] picks
//! a free one. The port a session actually uses is recorded in its session
//! record (`config.port`), and [`preferred_port`] returns it on later calls.
//! Records from older builds hold the hashed port, so they go through the
//! same ownership check; a record with no port falls back to the hash.

use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

/// FNV-1a hash of `key` into `base..base+span`. The first-choice port for a
/// session with no recorded port.
pub fn hashed_port(key: &str, base: u16, span: u16) -> u16 {
    let mut h: u32 = 2166136261;
    for b in key.bytes() {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    base + (h % span as u32) as u16
}

/// The port recorded under `key` in a session record's backend config
/// (`config.port`, `config.grpc_port`, ...). `None` for records written before
/// ports were recorded, or a value that isn't a port.
pub fn recorded_port(config: &serde_json::Value, key: &str) -> Option<u16> {
    config
        .get(key)
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p != 0)
}

/// The port to look for this session on: the recorded one, else the hash.
pub fn preferred_port(config: &serde_json::Value, key: &str, hashed: u16) -> u16 {
    recorded_port(config, key).unwrap_or(hashed)
}

/// Whether nothing is listening on `127.0.0.1:port` right now. Binding alone
/// is not enough: Rust's `bind` sets `SO_REUSEADDR`, which on macOS lets
/// 127.0.0.1 bind beside a server on the wildcard address (`0.0.0.0` / `::`).
/// So a port also counts as taken if a connect to 127.0.0.1 succeeds. The
/// connect is closed at once and sends no data.
pub fn port_free(port: u16) -> bool {
    if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_err() {
        return false;
    }
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err()
}

/// A free port from the OS (bind port 0). The last resort when a session's
/// whole block is taken.
pub fn os_free_port() -> Option<u16> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .ok()?
        .local_addr()
        .ok()
        .map(|a| a.port())
}

/// Pick a port for a cold start. `preferred` if `is_free` says so; else the
/// next free port in the block `base..base+span` (wrapping, `preferred`
/// excluded); else whatever `fallback` gives (the OS, in production). `avoid`
/// is never returned (e.g. a port known to belong to someone else even if it
/// briefly looks free).
pub fn choose_port(
    preferred: u16,
    base: u16,
    span: u16,
    avoid: &[u16],
    is_free: impl Fn(u16) -> bool,
    fallback: impl FnOnce() -> Option<u16>,
) -> Option<u16> {
    let ok = |p: u16| !avoid.contains(&p) && is_free(p);
    if ok(preferred) {
        return Some(preferred);
    }
    // Start just after `preferred` when it is in the block, else at `base`.
    let start = if (base..base.saturating_add(span)).contains(&preferred) {
        (preferred - base) as u32 + 1
    } else {
        0
    };
    for i in 0..span as u32 {
        let p = base + ((start + i) % span as u32) as u16;
        if p != preferred && ok(p) {
            return Some(p);
        }
    }
    fallback().filter(|p| !avoid.contains(p))
}

/// [`choose_port`] against the real machine: free means bindable on
/// 127.0.0.1, and the OS supplies a port when the block is full.
pub fn choose_free_port(preferred: u16, base: u16, span: u16, avoid: &[u16]) -> Option<u16> {
    choose_port(preferred, base, span, avoid, port_free, os_free_port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hash_matches_the_ports_sessions_already_use() {
        // The old per-backend `port_for` hashes; unchanged so running
        // sessions without a recorded port are still found.
        assert_eq!(hashed_port("default", 9400, 100), {
            let mut h: u32 = 2166136261;
            for b in "default".bytes() {
                h = (h ^ b as u32).wrapping_mul(16777619);
            }
            9400 + (h % 100) as u16
        });
        let p = hashed_port("browseropts-test", 9400, 100);
        assert!((9400..9500).contains(&p));
    }

    #[test]
    fn recorded_port_wins_and_old_records_fall_back_to_the_hash() {
        assert_eq!(preferred_port(&json!({ "port": 9471 }), "port", 9428), 9471);
        // Old record: no port key, or no config at all.
        assert_eq!(preferred_port(&json!({ "launch": {} }), "port", 9428), 9428);
        assert_eq!(preferred_port(&serde_json::Value::Null, "port", 9428), 9428);
        // Garbage is ignored, not trusted.
        assert_eq!(
            preferred_port(&json!({ "port": "9471" }), "port", 9428),
            9428
        );
        assert_eq!(
            preferred_port(&json!({ "port": 70000 }), "port", 9428),
            9428
        );
        assert_eq!(preferred_port(&json!({ "port": 0 }), "port", 9428), 9428);
        assert_eq!(
            recorded_port(&json!({ "grpc_port": 11005 }), "grpc_port"),
            Some(11005)
        );
    }

    #[test]
    fn free_preferred_port_is_kept() {
        let p = choose_port(9428, 9400, 100, &[], |_| true, || None);
        assert_eq!(p, Some(9428));
    }

    #[test]
    fn taken_hashed_port_moves_to_the_next_free_one_in_the_block() {
        let taken = [9428, 9429];
        let p = choose_port(9428, 9400, 100, &[], |p| !taken.contains(&p), || None);
        assert_eq!(p, Some(9430));
    }

    #[test]
    fn the_search_wraps_inside_the_block() {
        let p = choose_port(9499, 9400, 100, &[], |p| p != 9499, || None);
        assert_eq!(p, Some(9400));
    }

    #[test]
    fn a_port_to_avoid_is_never_chosen_even_if_it_looks_free() {
        let p = choose_port(9428, 9400, 100, &[9428, 9429], |_| true, || None);
        assert_eq!(p, Some(9430));
    }

    #[test]
    fn a_full_block_falls_back_to_the_os() {
        let p = choose_port(9428, 9400, 100, &[], |_| false, || Some(51234));
        assert_eq!(p, Some(51234));
        assert_eq!(choose_port(9428, 9400, 100, &[], |_| false, || None), None);
    }

    #[test]
    fn a_recorded_port_outside_the_block_still_searches_the_block() {
        let p = choose_port(51234, 9400, 100, &[], |p| p != 51234, || None);
        assert_eq!(p, Some(9400));
    }

    #[test]
    fn a_bound_port_is_not_free() {
        let l = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(!port_free(port));
        let chosen = choose_free_port(port, port, 1, &[]).unwrap();
        assert_ne!(chosen, port);
        drop(l);
    }

    #[test]
    fn a_wildcard_listener_makes_the_port_taken() {
        // A server on 0.0.0.0: 127.0.0.1 can still be bound beside it on
        // macOS, but a connect reaches it, so the port is not free.
        let l = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        assert!(!port_free(port));
        drop(l);
    }

    #[test]
    fn an_ipv6_wildcard_listener_makes_the_port_taken() {
        // `::` (dual-stack where the OS allows it). Skip if IPv6 is off.
        let Ok(l) = TcpListener::bind((std::net::Ipv6Addr::UNSPECIFIED, 0)) else {
            return;
        };
        let port = l.local_addr().unwrap().port();
        let v4_reaches = TcpStream::connect_timeout(
            &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            Duration::from_millis(200),
        )
        .is_ok();
        if v4_reaches {
            assert!(!port_free(port));
        }
        drop(l);
    }
}
