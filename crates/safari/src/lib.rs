#![cfg(target_os = "macos")]
//! Safari backend for `agent-controller`, driving Safari via `safaridriver`
//! (W3C WebDriver over HTTP). safaridriver is the persistent server; we keep it
//! running and reuse a stored `sessionId` across CLI invocations. Instances are
//! keyed by `--session <name>` (default `default`) → its own safaridriver port +
//! WebDriver session.
//!
//! Requires "Allow Remote Automation" in Safari (Develop menu) — see
//! `agent-controller doctor`.
//!
//! ## Automation guidance
//! - No in-band upload (`capabilities.upload = false`). For a file `<input>`,
//!   drive the native picker via the mac backend with `--takeover`. Canonical
//!   guidance: `app/src/guidance.rs`.
//! - New windows open at 1360x800 (~1.7:1) unless configured (`Options::launch`,
//!   applied via WebDriver `window/rect`); headless is not available.

mod launch;
mod webdriver;

use agent_controller_core::{
    anyhow, ports, Backend, BackendFactory, Capabilities, Controller, Element, Identity, Image,
    Locator, Options, Rect, Result, ScrollDir, SessionRecord, SessionStore, Snapshot,
};
use async_trait::async_trait;
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use webdriver::WdClient;

/// The block a session's first-choice safaridriver port is hashed into.
const PORT_BASE: u16 = 9500;
const PORT_SPAN: u16 = 100;
/// `doctor`'s Remote Automation probe port (inside the block for old hashes;
/// a session never chooses it).
const PROBE_PORT: u16 = 9599;

/// First-choice safaridriver port for a session with no recorded port (a hash
/// of its name, so it can collide with another session's: see [`plan_driver`]).
fn port_for(name: &str) -> u16 {
    ports::hashed_port(name, PORT_BASE, PORT_SPAN)
}

/// How `open` reaches Safari for this session.
#[derive(Debug, PartialEq)]
enum DriverPlan {
    /// This session's WebDriver session is alive on this port: reuse it.
    Resume(u16),
    /// This session's own safaridriver serves this port: open a new
    /// WebDriver session on it.
    Reuse(u16),
    /// Start this session's own safaridriver on this port.
    Start(u16),
}

/// Whether the safaridriver on the session's port is the one it spawned: the
/// port came from its record, the recorded pid is a running safaridriver, and
/// the port is in use.
fn owns_driver(
    rec: &SessionRecord,
    port_recorded: bool,
    is_safaridriver: impl Fn(u32) -> bool,
    port_busy: bool,
) -> bool {
    port_recorded && port_busy && rec.runtime.pids.first().is_some_and(|p| is_safaridriver(*p))
}

/// Record a just-started safaridriver (port and pid) before anything else
/// can fail. Keeps the rest of the config except the WebDriver session id,
/// which belonged to the previous driver.
fn record_driver(rec: &mut SessionRecord, port: u16, pid: Option<u32>) {
    let launch = rec.config.get("launch").cloned().unwrap_or(Value::Null);
    rec.config = json!({ "port": port, "launch": launch });
    if let Some(p) = pid {
        rec.runtime.pids = vec![p];
    }
}

/// Decide where this session's safaridriver is. `preferred` is the recorded
/// port (else the hash). Ownership is proven by the stored WebDriver session
/// id being alive there (`session_alive`; only this session knows that id),
/// or by the safaridriver there being the one this session spawned on its
/// recorded port (`own_driver`). Anything else on the port is another
/// session's or program's: start a driver on a free port instead. `choose`
/// picks a free port, never one in its argument.
fn plan_driver(
    preferred: u16,
    session_alive: bool,
    own_driver: bool,
    port_free: bool,
    choose: impl FnOnce(&[u16]) -> Option<u16>,
) -> Option<DriverPlan> {
    if session_alive {
        return Some(DriverPlan::Resume(preferred));
    }
    if own_driver {
        return Some(DriverPlan::Reuse(preferred));
    }
    if port_free {
        return Some(DriverPlan::Start(preferred));
    }
    choose(&[preferred]).map(DriverPlan::Start)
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

/// WebDriver key codepoints (subset).
fn modifier_codepoint(name: &str) -> Option<&'static str> {
    Some(match name {
        "shift" => "\u{E008}",
        "ctrl" | "control" => "\u{E009}",
        "alt" | "option" | "opt" => "\u{E00A}",
        "cmd" | "command" | "meta" | "super" => "\u{E03D}",
        _ => return None,
    })
}

fn base_key_value(name: &str) -> Result<String> {
    let v = match name {
        "enter" | "return" => "\u{E007}",
        "tab" => "\u{E004}",
        "escape" | "esc" => "\u{E00C}",
        "backspace" => "\u{E003}",
        "delete" => "\u{E017}",
        "space" => " ",
        "up" => "\u{E013}",
        "down" => "\u{E015}",
        "left" => "\u{E012}",
        "right" => "\u{E014}",
        s if s.chars().count() == 1 => return Ok(s.to_string()),
        other => return Err(anyhow!("unknown key: {other}")),
    };
    Ok(v.to_string())
}

pub struct SafariController {
    wd: WdClient,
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

#[async_trait]
impl Controller for SafariController {
    async fn navigate(&self, target: &str) -> Result<()> {
        let url = if target.contains("://") || target.starts_with("about:") {
            target.to_string()
        } else {
            format!("https://{target}")
        };
        self.wd.navigate(&url).await
    }

    async fn snapshot(&self) -> Result<Snapshot> {
        let js = r##"return (() => {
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
  return out;
})();"##;
        let v = self.wd.execute(js).await?;
        let raws: Vec<RawEl> = serde_json::from_value(v).unwrap_or_default();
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
                "return (() => {{ const el=document.querySelector('[data-abf-ref=\"{r}\"]'); if(!el) throw new Error('no element @{r}'); el.scrollIntoView({{block:'center'}}); if(el.focus) try{{el.focus();}}catch(e){{}} el.click(); return true; }})();"
            ),
            Locator::Css(s) => format!(
                "return (() => {{ const el=document.querySelector({sel}); if(!el) throw new Error('no element'); el.scrollIntoView({{block:'center'}}); if(el.focus) try{{el.focus();}}catch(e){{}} el.click(); return true; }})();",
                sel = js_str(s)
            ),
            Locator::Label(s) | Locator::Text(s) => format!(
                "return (() => {{ const t={needle}.toLowerCase(); const el=[...document.querySelectorAll('a,button,input,select,textarea,[role],[onclick],summary')].find(e => ((e.innerText||e.value||e.getAttribute('aria-label')||'').trim().toLowerCase().includes(t)) && e.getBoundingClientRect().width>0); if(!el) throw new Error('no element with text'); el.scrollIntoView({{block:'center'}}); if(el.focus) try{{el.focus();}}catch(e){{}} el.click(); return true; }})();",
                needle = js_str(&s.to_lowercase())
            ),
            Locator::Role { role, name } => format!(
                "return (() => {{ const role={r}; const nm={n}; const el=[...document.querySelectorAll('[role],a,button,input,select,textarea')].find(e => ((e.getAttribute('role')||e.tagName.toLowerCase())===role) && (!nm || ((e.innerText||e.value||e.getAttribute('aria-label')||'').toLowerCase().includes(nm)))); if(!el) throw new Error('no matching role'); el.scrollIntoView({{block:'center'}}); el.click(); return true; }})();",
                r = js_str(role),
                n = js_str(&name.clone().unwrap_or_default().to_lowercase())
            ),
            Locator::Point { x, y } => format!(
                "return (() => {{ const el=document.elementFromPoint({x},{y}); if(!el) throw new Error('no element at point'); el.click(); return true; }})();"
            ),
        };
        self.wd.execute(&js).await.map(|_| ())
    }

    async fn type_text(&self, text: &str) -> Result<()> {
        let mut actions = Vec::new();
        for ch in text.chars() {
            let s = ch.to_string();
            actions.push(json!({ "type": "keyDown", "value": s }));
            actions.push(json!({ "type": "keyUp", "value": s }));
        }
        self.wd.key_actions(Value::Array(actions)).await
    }

    async fn press(&self, key: &str) -> Result<()> {
        let mut mods: Vec<String> = Vec::new();
        let mut base: Option<String> = None;
        for part in key.split('+') {
            let p = part.trim().to_ascii_lowercase();
            if let Some(m) = modifier_codepoint(&p) {
                mods.push(m.to_string());
            } else {
                base = Some(p);
            }
        }
        let base = base.ok_or_else(|| anyhow!("no base key in {key:?}"))?;
        let bval = base_key_value(&base)?;
        let mut actions = Vec::new();
        for m in &mods {
            actions.push(json!({ "type": "keyDown", "value": m }));
        }
        actions.push(json!({ "type": "keyDown", "value": bval }));
        actions.push(json!({ "type": "keyUp", "value": bval }));
        for m in mods.iter().rev() {
            actions.push(json!({ "type": "keyUp", "value": m }));
        }
        self.wd.key_actions(Value::Array(actions)).await
    }

    async fn scroll(&self, dir: ScrollDir, amount: i32) -> Result<()> {
        let a = amount.max(1);
        let (dx, dy) = match dir {
            ScrollDir::Up => (0, -a),
            ScrollDir::Down => (0, a),
            ScrollDir::Left => (-a, 0),
            ScrollDir::Right => (a, 0),
        };
        self.wd
            .execute(&format!("return (() => {{ window.scrollBy({dx}, {dy}); return true; }})();"))
            .await
            .map(|_| ())
    }

    async fn screenshot(&self) -> Result<Image> {
        let b64 = self.wd.screenshot().await?;
        let data = base64::engine::general_purpose::STANDARD
            .decode(b64.as_bytes())
            .map_err(|e| anyhow!("decoding screenshot: {e}"))?;
        Ok(Image {
            data,
            format: "png".into(),
        })
    }

    fn backend(&self) -> Backend {
        Backend::Safari
    }

    fn target(&self) -> String {
        self.target.clone()
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            eval: true,
            network: false,
            menus: false,
            coordinates: true,
            screenshot: true,
            upload: false,
        }
    }
}

/// Check whether Safari's "Allow Remote Automation" is enabled, by attempting a
/// throwaway WebDriver session (briefly opens + closes a Safari window). Returns
/// `(safaridriver_present, remote_automation_enabled)`.
pub async fn remote_automation_status() -> (bool, bool) {
    let port = PROBE_PORT;
    if launch::ensure_probe(port).await.is_err() {
        return (false, false);
    }
    match WdClient::new_session(&format!("http://127.0.0.1:{port}")).await {
        Ok(wd) => {
            let _ = wd.delete_session().await;
            (true, true)
        }
        Err(e) => {
            // Only the specific "Allow Remote Automation" error means it's off;
            // other errors (e.g. a session already active) imply it IS enabled.
            let msg = e.to_string().to_lowercase();
            let disabled = msg.contains("remote automation") || msg.contains("developer");
            (true, !disabled)
        }
    }
}

/// Session-aware entry point for the Safari backend.
pub struct SafariFactory;

#[async_trait]
impl BackendFactory for SafariFactory {
    fn backend(&self) -> Backend {
        Backend::Safari
    }

    async fn identify(&self, opts: &Options) -> Result<Identity> {
        let name = opts.session.clone().unwrap_or_else(|| "default".to_string());
        Ok(Identity {
            id: format!("safari/{name}"),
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
        // The port this session last used (its record), else its hash.
        let recorded = ports::recorded_port(&rec.config, "port");
        let preferred = recorded.unwrap_or_else(|| port_for(&name));
        let preferred_base = format!("http://127.0.0.1:{preferred}");

        // A stored, still-alive WebDriver session: only this session knows
        // its id, so a driver that knows it is ours.
        let stored = rec.config.get("session_id").and_then(|v| v.as_str()).map(str::to_string);
        let existing = match stored {
            Some(sid) => {
                let candidate = WdClient::attach(&preferred_base, &sid);
                candidate.alive().await.then_some(candidate)
            }
            None => None,
        };
        // The safaridriver this session spawned, still running on the port it
        // recorded.
        let own_driver = owns_driver(
            rec,
            recorded.is_some(),
            launch::is_safaridriver,
            !ports::port_free(preferred),
        );
        let plan = plan_driver(
            preferred,
            existing.is_some(),
            own_driver,
            // A name that hashes to doctor's probe port moves off it.
            ports::port_free(preferred) && (recorded.is_some() || preferred != PROBE_PORT),
            |avoid| {
                let avoid: Vec<u16> = avoid.iter().copied().chain([PROBE_PORT]).collect();
                ports::choose_free_port(preferred, PORT_BASE, PORT_SPAN, &avoid)
            },
        )
        .ok_or_else(|| anyhow!("safari/{name}: no free port for safaridriver"))?;
        let (port, pid) = match plan {
            DriverPlan::Resume(p) | DriverPlan::Reuse(p) => (p, None),
            DriverPlan::Start(p) => {
                if p != preferred {
                    rec.notices.push(format!(
                        "note: port {preferred} is taken by another program or session; \
                         safari/{name} uses port {p} (recorded in its session)."
                    ));
                }
                let pid = launch::start(p).await?;
                // Save the driver now: if creating the WebDriver session fails
                // (Remote Automation off, window sizing), the next call finds
                // and reuses this driver instead of starting another.
                record_driver(rec, p, pid);
                store.save(rec)?;
                (p, pid)
            }
        };
        let base = format!("http://127.0.0.1:{port}");
        let created = existing.is_none();
        let wd = match existing {
            Some(wd) => wd,
            None => {
                let wd = WdClient::new_session(&base).await?;
                // safaridriver opens the window itself, so geometry is applied
                // after the fact over WebDriver (headless/args don't apply).
                let (w, h) = opts.launch.window_size();
                wd.set_window_rect(w, h, opts.launch.window_position())
                    .await
                    .map_err(|e| anyhow!("sizing Safari window: {e}"))?;
                wd
            }
        };

        rec.runtime.endpoint = Some(base);
        rec.runtime.alive = true;
        if let Some(p) = pid {
            rec.runtime.pids = vec![p];
        }
        // Record the launch settings the window was created with; a resumed
        // session keeps the ones it launched under.
        let launched_with = if created {
            serde_json::to_value(&opts.launch).unwrap_or(Value::Null)
        } else {
            rec.config.get("launch").cloned().unwrap_or(Value::Null)
        };
        rec.config = json!({
            "port": port,
            "session_id": wd.session_id(),
            "launch": launched_with,
        });
        Ok(Box::new(SafariController { wd, target: name }))
    }
}

#[cfg(test)]
mod port_tests {
    use super::*;

    fn chooser(taken: &'static [u16]) -> impl FnOnce(&[u16]) -> Option<u16> {
        move |avoid| {
            ports::choose_port(9528, PORT_BASE, PORT_SPAN, avoid, |p| !taken.contains(&p), || None)
        }
    }

    #[test]
    fn live_session_on_the_recorded_port_resumes() {
        assert_eq!(
            plan_driver(9571, true, false, false, chooser(&[9571])),
            Some(DriverPlan::Resume(9571))
        );
    }

    #[test]
    fn own_driver_is_reused_for_a_new_window() {
        assert_eq!(
            plan_driver(9571, false, true, false, chooser(&[9571])),
            Some(DriverPlan::Reuse(9571))
        );
    }

    #[test]
    fn another_sessions_driver_on_the_hashed_port_is_left_alone() {
        // Port taken, not ours: start our own driver elsewhere.
        assert_eq!(
            plan_driver(9528, false, false, false, chooser(&[9528])),
            Some(DriverPlan::Start(9529))
        );
    }

    #[test]
    fn free_hashed_port_is_used_first() {
        assert_eq!(
            plan_driver(9528, false, false, true, chooser(&[])),
            Some(DriverPlan::Start(9528))
        );
    }

    #[test]
    fn a_failed_session_creation_reuses_the_driver_it_started() {
        // Start moved to 9529, then new_session failed (Remote Automation
        // off) before open returned. The driver was recorded on start, so
        // the retry recognises it and reuses it: no second driver.
        let mut rec = SessionRecord::new("safari/x", Backend::Safari, "x");
        rec.config = json!({ "port": 9528, "session_id": "old", "launch": {} });
        record_driver(&mut rec, 9529, Some(777));
        let recorded = ports::recorded_port(&rec.config, "port");
        assert_eq!(recorded, Some(9529));
        assert!(rec.config.get("session_id").is_none());
        let own = owns_driver(&rec, recorded.is_some(), |p| p == 777, true);
        assert!(own);
        assert_eq!(
            plan_driver(9529, false, own, false, chooser(&[9528, 9529])),
            Some(DriverPlan::Reuse(9529))
        );
    }

    #[test]
    fn a_driver_is_ours_only_by_its_recorded_pid() {
        let mut rec = SessionRecord::new("safari/x", Backend::Safari, "x");
        rec.runtime.pids = vec![777];
        // Another session's driver (pid differs), a hashed port, a free port.
        assert!(!owns_driver(&rec, true, |p| p == 888, true));
        assert!(!owns_driver(&rec, false, |p| p == 777, true));
        assert!(!owns_driver(&rec, true, |p| p == 777, false));
    }

    #[test]
    fn old_record_without_a_port_uses_the_hash() {
        let old = json!({ "session_id": "abc" });
        assert_eq!(ports::recorded_port(&old, "port"), None);
        assert_eq!(ports::preferred_port(&old, "port", port_for("work")), port_for("work"));
    }
}
