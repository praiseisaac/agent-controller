//! Chrome backend for `agent-controller`, driving Chrome over the DevTools
//! Protocol (CDP). Unlike Firefox's BiDi, CDP permits transient connections, so
//! each CLI invocation reconnects to a persistent Chrome — no daemon needed.
//! Instances are keyed by `--session <name>` (default `default`) → an isolated
//! profile + debug port.
//!
//! ## Automation guidance
//! - Upload files with `upload @ref <abs path>` (CDP `DOM.setFileInputFiles`):
//!   in-band, no OS picker, no focus stealing.
//! - Re-snapshot after the page changes; stale `@ref`s fail with "no element".
//! - Windows cold-start at 1360x800 (~1.7:1) unless configured
//!   (`Options::launch`); a running Chrome is not resized.
//! - `AGENT_CONTROLLER_REALISTIC=1` drives the page like a person: curved,
//!   eased pointer moves, a beat before each click, uneven typing, and a drawn
//!   cursor a screencast shows (`realistic.rs`). Off, input is instant.
//!   Canonical guidance: `app/src/guidance.rs`.

mod cdp;
mod launch;
pub mod realistic;

use agent_controller_core::{
    anyhow, ports, Backend, BackendFactory, Capabilities, Controller, Element, Identity, Image,
    LaunchConfig, Locator, Options, Rect, Result, ScrollDir, SessionRecord, SessionStore, Snapshot,
};
use async_trait::async_trait;
use base64::Engine;
use cdp::CdpClient;
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The block a session's first-choice CDP port is hashed into.
const PORT_BASE: u16 = 9400;
const PORT_SPAN: u16 = 100;

/// First-choice CDP port for a session with no recorded port (a hash of its
/// name, so it can collide with another session's: see [`plan_port`]).
fn port_for(name: &str) -> u16 {
    ports::hashed_port(name, PORT_BASE, PORT_SPAN)
}

/// What `open` does with the session's port.
#[derive(Debug, PartialEq)]
enum PortPlan {
    /// The Chrome on this port is this session's: attach.
    Resume(u16),
    /// Launch this session's Chrome on this port.
    ColdStart(u16),
    /// Neither is safe; the message says why.
    Refuse(String),
}

/// Decide whether to resume or where to cold-start. `preferred` is the
/// session's recorded port (else its hash); `answering` whether a CDP endpoint
/// answers there; `owned` whether that browser is proven to be this session's
/// (see [`ChromeFactory::open`]); `held_by` the pid of a live Chrome holding
/// this session's profile. `choose` picks a free port, never one in its
/// argument.
///
/// A browser on the port that is not proven ours is never attached to: the
/// session cold-starts elsewhere instead, unless its own Chrome is still alive
/// (its profile is held), where a second launch on the same profile would
/// just hand off to that Chrome, so it refuses.
fn plan_port(
    preferred: u16,
    answering: bool,
    owned: bool,
    held_by: Option<u32>,
    choose: impl FnOnce(&[u16]) -> Option<u16>,
) -> PortPlan {
    let who = |pid: u32| if pid == 0 { String::new() } else { format!(" (pid {pid})") };
    if answering && owned {
        return PortPlan::Resume(preferred);
    }
    if let Some(pid) = held_by {
        return PortPlan::Refuse(if answering {
            format!(
                "the browser on port {preferred} is not this session's, and this session's own \
                 Chrome{} still holds its profile. Not attaching to the other browser. Quit \
                 this session's Chrome, then retry.",
                who(pid)
            )
        } else {
            format!(
                "this session's Chrome{} holds its profile but does not answer on port \
                 {preferred}. Quit that Chrome, then retry.",
                who(pid)
            )
        });
    }
    let avoid: &[u16] = if answering { &[preferred] } else { &[] };
    match choose(avoid) {
        Some(p) => PortPlan::ColdStart(p),
        None if answering => PortPlan::Refuse(format!(
            "port {preferred} is in use by another browser and no free port was found"
        )),
        None => PortPlan::Refuse(format!("no free port for Chrome (wanted {preferred})")),
    }
}

/// How long a call waits for this session's Chrome to start answering when its
/// profile is already held (another call for the same session is mid-launch).
/// Matches how long `launch::launch` itself waits for CDP (~15 s).
const STARTUP_WAIT: Duration = Duration::from_secs(15);

/// Whether a CDP endpoint answers on `port`.
async fn cdp_answers(port: u16) -> bool {
    reqwest::get(format!("http://127.0.0.1:{port}/json/version"))
        .await
        .is_ok()
}

/// Whether the browser on `port` is this session's. Where Chrome keeps a
/// `SingletonLock` (unix): our profile's lock names a live process
/// (`lock_live`) and that pid is the browser pid CDP reports
/// ([`launch::owns_browser`]). That match is the whole proof; the holder's
/// executable name is not consulted, so a renamed build, `CHROME_BIN` set to
/// another Chromium, or a Linux binary replaced by an update still resumes.
/// With no live lock the other browser is not contacted. Elsewhere (Windows):
/// the browser pid CDP reports is one this session launched (`runtime.pids`).
async fn is_ours(
    port: u16,
    profile: &std::path::Path,
    lock_live: bool,
    recorded_pids: &[u32],
) -> bool {
    if cfg!(unix) {
        lock_live && launch::owns_browser(port, profile).await
    } else {
        owned_by_pid(launch::browser_pid_on(port).await, recorded_pids)
    }
}

/// The pid in `profile`'s `SingletonLock` if a process by that pid exists,
/// whatever its executable name. `holder` classifies the pid
/// ([`launch::lock_holder`] in production).
fn live_lock_pid(
    profile: &std::path::Path,
    holder: impl Fn(u32) -> launch::LockHolder,
) -> Option<u32> {
    launch::singleton_pid(profile).filter(|pid| holder(*pid) != launch::LockHolder::Gone)
}

/// After a failed launch, the Chrome it left behind: the profile's lock pid
/// if it is live and differs from the one before launching (`before`), so a
/// browser that already held the profile is never picked.
fn stranded_pid(before: Option<u32>, after: Option<u32>) -> Option<u32> {
    after.filter(|a| *a != 0 && Some(*a) != before)
}

/// The Windows ownership rule: CDP's browser pid is one this session recorded.
fn owned_by_pid(browser: Option<u32>, recorded_pids: &[u32]) -> bool {
    browser.is_some_and(|p| recorded_pids.contains(&p))
}

/// Record a just-launched Chrome in the session before anything else can
/// fail, so a later error (or an interrupted CLI) leaves a browser the next
/// call finds on its recorded port instead of a stranded one.
fn record_launch(rec: &mut SessionRecord, port: u16, pid: Option<u32>, launch: &LaunchConfig) {
    rec.config = json!({
        "port": port,
        "launch": serde_json::to_value(launch).unwrap_or(serde_json::Value::Null),
    });
    if let Some(p) = pid {
        rec.runtime.pids = vec![p];
    }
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

pub struct ChromeController {
    cdp: Arc<CdpClient>,
    target: String,
    /// Realistic input (`AGENT_CONTROLLER_REALISTIC`); `None` is instant input.
    realistic: Option<Realism>,
}

/// A realistic session's state: its timing source, and where the pointer was
/// left (the session folder's `pointer.json`) so the next call — a separate
/// process — glides on from there instead of jumping.
struct Realism {
    rng: Mutex<realistic::Rng>,
    pointer_file: PathBuf,
}

#[derive(Deserialize)]
struct Box2 {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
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

impl ChromeController {
    async fn eval(&self, js: &str) -> Result<serde_json::Value> {
        let r = self
            .cdp
            .send(
                "Runtime.evaluate",
                json!({ "expression": js, "returnByValue": true, "awaitPromise": true }),
            )
            .await
            .map_err(|e| anyhow!(e))?;
        if let Some(exc) = r.get("exceptionDetails") {
            let txt = exc
                .get("exception")
                .and_then(|e| e.get("description"))
                .and_then(|v| v.as_str())
                .or_else(|| exc.get("text").and_then(|v| v.as_str()))
                .unwrap_or("script exception");
            return Err(anyhow!(txt.to_string()));
        }
        Ok(r.get("result")
            .and_then(|res| res.get("value"))
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    async fn send(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        self.cdp.send(method, params).await.map_err(|e| anyhow!(e))
    }

    /// Run `js` in the main frame's cursor world (`realistic::CURSOR_WORLD`),
    /// never the page's own. Best effort: a page mid-load may have no frame.
    async fn in_cursor_world(&self, js: &str) {
        let Ok(tree) = self.send("Page.getFrameTree", json!({})).await else { return };
        let Some(frame) = tree.pointer("/frameTree/frame/id").cloned() else { return };
        let Ok(world) = self
            .send(
                "Page.createIsolatedWorld",
                json!({ "frameId": frame, "worldName": realistic::CURSOR_WORLD }),
            )
            .await
        else {
            return;
        };
        let Some(ctx) = world.get("executionContextId").cloned() else { return };
        let _ = self
            .send(
                "Runtime.evaluate",
                json!({ "expression": js, "contextId": ctx, "returnByValue": true }),
            )
            .await;
    }

    /// Draw the cursor into this document and every one this connection loads,
    /// at the pointer's last place — in its own world, so the page's has no
    /// trace of it but the elements. Best effort: a page mid-load may refuse it.
    async fn ensure_cursor(&self) {
        let Some(r) = &self.realistic else { return };
        let _ = self
            .send(
                "Page.addScriptToEvaluateOnNewDocument",
                json!({ "source": realistic::CURSOR_JS, "worldName": realistic::CURSOR_WORLD }),
            )
            .await;
        self.in_cursor_world(realistic::CURSOR_JS).await;
        if let Some((x, y)) = read_pointer(&r.pointer_file) {
            self.in_cursor_world(&realistic::place_js(x, y)).await;
        }
    }

    fn rng<T>(&self, f: impl FnOnce(&mut realistic::Rng) -> T) -> Option<T> {
        let r = self.realistic.as_ref()?;
        let mut rng = r.rng.lock().unwrap_or_else(|e| e.into_inner());
        Some(f(&mut rng))
    }

    /// Glide the pointer from where it was left to `(x, y)` with real mouse
    /// events, the drawn cursor following.
    async fn glide(&self, x: f64, y: f64) -> Result<()> {
        let Some(r) = &self.realistic else {
            return Ok(());
        };
        let from = match read_pointer(&r.pointer_file) {
            Some(p) => p,
            None => {
                let v = self.eval("[innerWidth / 2, innerHeight / 2]").await?;
                (
                    v[0].as_f64().unwrap_or(680.0),
                    v[1].as_f64().unwrap_or(400.0),
                )
            }
        };
        let steps = self
            .rng(|rng| realistic::mouse_path(rng, from, (x, y)))
            .unwrap_or_default();
        self.in_cursor_world(&realistic::driving_js(true)).await;
        for s in steps {
            self.send(
                "Input.dispatchMouseEvent",
                json!({ "type": "mouseMoved", "x": s.x, "y": s.y }),
            )
            .await?;
            tokio::time::sleep(Duration::from_millis(s.wait_ms)).await;
        }
        let _ = std::fs::write(&r.pointer_file, json!({ "x": x, "y": y }).to_string());
        Ok(())
    }

    /// A person's click: find the element, glide to a point near its centre,
    /// wait a beat, press and release there.
    async fn realistic_click(&self, loc: &Locator) -> Result<()> {
        let (x, y) = match loc {
            Locator::Point { x, y } => (*x, *y),
            _ => {
                let v = self.eval(&locate_box_js(loc)).await?;
                let b: Box2 = serde_json::from_value(v).map_err(|e| anyhow!("element box: {e}"))?;
                self.rng(|rng| realistic::click_point(rng, b.x, b.y, b.w, b.h))
                    .unwrap_or((b.x + b.w / 2.0, b.y + b.h / 2.0))
            }
        };
        self.ensure_cursor().await;
        self.glide(x, y).await?;
        let pause = self.rng(realistic::click_pause_ms).unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(pause)).await;
        self.in_cursor_world(&realistic::driving_js(true)).await;
        for kind in ["mousePressed", "mouseReleased"] {
            self.send(
                "Input.dispatchMouseEvent",
                json!({ "type": kind, "x": x, "y": y, "button": "left", "clickCount": 1 }),
            )
            .await?;
            let hold = self.rng(realistic::hold_ms).unwrap_or(0);
            tokio::time::sleep(Duration::from_millis(hold)).await;
        }
        self.in_cursor_world(&realistic::driving_js(false)).await;
        // the click may have loaded a new document: draw the cursor into it too
        tokio::time::sleep(Duration::from_millis(150)).await;
        self.ensure_cursor().await;
        Ok(())
    }

    /// A person's typing: one key at a time, in the uneven rhythm of
    /// `realistic::typing`. A character with no key of its own (accents,
    /// emoji, newline) is inserted as text, as instant typing does.
    async fn realistic_type(&self, text: &str) -> Result<()> {
        let strokes = self
            .rng(|rng| realistic::typing(rng, text))
            .unwrap_or_default();
        for k in strokes {
            if k.ch.is_ascii_graphic() || k.ch == ' ' {
                let s = k.ch.to_string();
                let mut down =
                    json!({ "type": "keyDown", "key": s, "text": s, "unmodifiedText": s });
                let mut up = json!({ "type": "keyUp", "key": s });
                // a letter, digit or space carries its code; a symbol's would
                // name another key (`.` is 46, Delete), so it goes by text alone
                if k.ch.is_ascii_alphanumeric() || k.ch == ' ' {
                    let (_, code, vk) = key_info(&if k.ch == ' ' {
                        "space".into()
                    } else {
                        k.ch.to_ascii_lowercase().to_string()
                    })?;
                    for e in [&mut down, &mut up] {
                        e["code"] = json!(code);
                        e["windowsVirtualKeyCode"] = json!(vk);
                    }
                }
                self.send("Input.dispatchKeyEvent", down).await?;
                tokio::time::sleep(Duration::from_millis(k.hold_ms)).await;
                self.send("Input.dispatchKeyEvent", up).await?;
            } else {
                self.send("Input.insertText", json!({ "text": k.ch.to_string() }))
                    .await?;
            }
            tokio::time::sleep(Duration::from_millis(k.gap_ms)).await;
        }
        Ok(())
    }
}

/// The pointer's last place in a realistic session, if one was saved.
fn read_pointer(file: &PathBuf) -> Option<(f64, f64)> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    Some((v.get("x")?.as_f64()?, v.get("y")?.as_f64()?))
}

/// JS that finds the element a locator names, scrolls it into view, and
/// returns its box — the realistic click's target. Finds as `click` does.
fn locate_box_js(loc: &Locator) -> String {
    let find = match loc {
        Locator::Ref(r) => format!(
            "document.querySelector('[data-abf-ref=\"{r}\"]') || (() => {{ throw new Error('no element @{r}'); }})()"
        ),
        Locator::Css(s) => format!(
            "document.querySelector({sel}) || (() => {{ throw new Error('no element'); }})()",
            sel = js_str(s)
        ),
        Locator::Label(s) | Locator::Text(s) => format!(
            "(() => {{ const t={needle}.toLowerCase(); return [...document.querySelectorAll('a,button,input,select,textarea,[role],[onclick],summary')].find(e => ((e.innerText||e.value||e.getAttribute('aria-label')||'').trim().toLowerCase().includes(t)) && e.getBoundingClientRect().width>0); }})() || (() => {{ throw new Error('no element with text'); }})()",
            needle = js_str(&s.to_lowercase())
        ),
        Locator::Role { role, name } => format!(
            "(() => {{ const role={r}; const nm={n}; return [...document.querySelectorAll('[role],a,button,input,select,textarea')].find(e => ((e.getAttribute('role')||e.tagName.toLowerCase())===role) && (!nm || ((e.innerText||e.value||e.getAttribute('aria-label')||'').toLowerCase().includes(nm)))); }})() || (() => {{ throw new Error('no matching role'); }})()",
            r = js_str(role),
            n = js_str(&name.clone().unwrap_or_default().to_lowercase())
        ),
        Locator::Point { x, y } => format!("document.elementFromPoint({x},{y})"),
    };
    format!(
        "(async () => {{ const el = {find}; el.scrollIntoView({{block:'center'}}); await new Promise(r => requestAnimationFrame(() => r())); const b = el.getBoundingClientRect(); return {{ x: b.left, y: b.top, w: b.width, h: b.height }}; }})()"
    )
}

#[async_trait]
impl Controller for ChromeController {
    async fn navigate(&self, target: &str) -> Result<()> {
        let url = if target.contains("://") || target.starts_with("about:") {
            target.to_string()
        } else {
            format!("https://{target}")
        };
        let r = self
            .cdp
            .send("Page.navigate", json!({ "url": url }))
            .await
            .map_err(|e| anyhow!(e))?;
        if let Some(err) = r.get("errorText").and_then(|v| v.as_str()) {
            return Err(anyhow!("navigation failed: {err}"));
        }
        // Wait for the document to finish loading.
        for _ in 0..100 {
            if self.eval("document.readyState").await.ok().and_then(|v| {
                v.as_str().map(|s| s == "complete")
            }) == Some(true)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.ensure_cursor().await;
        Ok(())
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
  return out;
})()"##;
        let v = self.eval(js).await?;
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
        if self.realistic.is_some() {
            return self.realistic_click(loc).await;
        }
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
        if self.realistic.is_some() {
            return self.realistic_type(text).await;
        }
        self.cdp
            .send("Input.insertText", json!({ "text": text }))
            .await
            .map_err(|e| anyhow!(e))
            .map(|_| ())
    }

    async fn press(&self, key: &str) -> Result<()> {
        let (modifiers, base) = parse_key(key);
        let (k, code, vk) = key_info(&base)?;
        let base_evt = json!({
            "modifiers": modifiers, "key": k, "code": code, "windowsVirtualKeyCode": vk,
        });
        let mut down = base_evt.clone();
        down["type"] = json!("keyDown");
        let mut up = base_evt;
        up["type"] = json!("keyUp");
        self.cdp
            .send("Input.dispatchKeyEvent", down)
            .await
            .map_err(|e| anyhow!(e))?;
        if let Some(hold) = self.rng(realistic::hold_ms) {
            tokio::time::sleep(Duration::from_millis(hold)).await;
        }
        self.cdp
            .send("Input.dispatchKeyEvent", up)
            .await
            .map_err(|e| anyhow!(e))?;
        Ok(())
    }

    async fn scroll(&self, dir: ScrollDir, amount: i32) -> Result<()> {
        let a = amount.max(1);
        let (dx, dy) = match dir {
            ScrollDir::Up => (0, -a),
            ScrollDir::Down => (0, a),
            ScrollDir::Left => (-a, 0),
            ScrollDir::Right => (a, 0),
        };
        self.eval(&format!("(() => {{ window.scrollBy({dx}, {dy}); return true; }})()"))
            .await
            .map(|_| ())
    }

    async fn screenshot(&self) -> Result<Image> {
        self.ensure_cursor().await;
        let r = self
            .cdp
            .send("Page.captureScreenshot", json!({ "format": "png" }))
            .await
            .map_err(|e| anyhow!(e))?;
        let b64 = r
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("screenshot returned no data"))?;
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
        // Resolve the input to a RemoteObject (objectId), then attach the files
        // in-band via DOM.setFileInputFiles — no native picker.
        let r = self
            .cdp
            .send(
                "Runtime.evaluate",
                json!({ "expression": format!("document.querySelector({})", js_str(&selector)), "returnByValue": false }),
            )
            .await
            .map_err(|e| anyhow!(e))?;
        let object_id = r
            .get("result")
            .and_then(|res| res.get("objectId"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("no element matches {selector}"))?;
        self.cdp
            .send("DOM.setFileInputFiles", json!({ "files": paths, "objectId": object_id }))
            .await
            .map_err(|e| anyhow!(e))
            .map(|_| ())
    }

    fn backend(&self) -> Backend {
        Backend::Chrome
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

/// Parse `Cmd+Shift+A` into a CDP modifier bitmask + base key string.
/// CDP modifiers: Alt=1, Ctrl=2, Meta=4, Shift=8.
fn parse_key(spec: &str) -> (u32, String) {
    let mut modifiers = 0u32;
    let mut base = String::new();
    for part in spec.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "alt" | "option" | "opt" => modifiers |= 1,
            "ctrl" | "control" => modifiers |= 2,
            "cmd" | "command" | "meta" | "super" => modifiers |= 4,
            "shift" => modifiers |= 8,
            other => base = other.to_string(),
        }
    }
    (modifiers, base)
}

/// `(key, code, windowsVirtualKeyCode)` for a base key.
fn key_info(base: &str) -> Result<(String, String, i64)> {
    let info = match base {
        "enter" | "return" => ("Enter", "Enter", 13),
        "tab" => ("Tab", "Tab", 9),
        "escape" | "esc" => ("Escape", "Escape", 27),
        "backspace" => ("Backspace", "Backspace", 8),
        "delete" => ("Delete", "Delete", 46),
        "space" => (" ", "Space", 32),
        "up" => ("ArrowUp", "ArrowUp", 38),
        "down" => ("ArrowDown", "ArrowDown", 40),
        "left" => ("ArrowLeft", "ArrowLeft", 37),
        "right" => ("ArrowRight", "ArrowRight", 39),
        s if s.chars().count() == 1 => {
            let c = s.chars().next().unwrap();
            let up = c.to_ascii_uppercase();
            let code = if c.is_ascii_alphabetic() {
                format!("Key{up}")
            } else if c.is_ascii_digit() {
                format!("Digit{c}")
            } else {
                String::new()
            };
            // Leak-free owned strings via a small allocation path below.
            return Ok((c.to_string(), code, up as i64));
        }
        other => return Err(anyhow!("unknown key: {other}")),
    };
    Ok((info.0.to_string(), info.1.to_string(), info.2))
}

/// Session-aware entry point for the Chrome backend.
pub struct ChromeFactory;

#[async_trait]
impl BackendFactory for ChromeFactory {
    fn backend(&self) -> Backend {
        Backend::Chrome
    }

    async fn identify(&self, opts: &Options) -> Result<Identity> {
        let name = opts.session.clone().unwrap_or_else(|| "default".to_string());
        Ok(Identity {
            id: format!("chrome/{name}"),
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
        let session_profile = store.paths(&rec.id)?.dir.join("profile");
        // The port this session last used (its record), else its hash.
        let recorded = ports::recorded_port(&rec.config, "port");
        let preferred = recorded.unwrap_or_else(|| port_for(&name));
        let recorded_launch = rec.config.get("launch").cloned().unwrap_or(serde_json::Value::Null);
        // The profile this session's Chrome holds if it is running.
        let own_profile = expected_profile(true, &recorded_launch, &opts.launch, &session_profile);
        let mut held_by = launch::profile_held(&own_profile);
        let mut answering = cdp_answers(preferred).await;
        // Our profile is held but nothing answers yet: another call for this
        // session may be mid-launch. Give it a moment before refusing.
        let deadline = std::time::Instant::now() + STARTUP_WAIT;
        while held_by.is_some() && !answering && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(250)).await;
            answering = cdp_answers(preferred).await;
            held_by = launch::profile_held(&own_profile);
        }
        // Whatever answers on the port is not assumed to be ours.
        let lock_live = live_lock_pid(&own_profile, launch::lock_holder).is_some();
        let proven = answering
            && is_ours(preferred, &own_profile, lock_live, &rec.runtime.pids).await;
        let plan = plan_port(preferred, answering, proven, held_by, |avoid| {
            ports::choose_free_port(preferred, PORT_BASE, PORT_SPAN, avoid)
        });
        let (port, running) = match plan {
            PortPlan::Resume(p) => (p, true),
            PortPlan::ColdStart(p) => {
                if p != preferred {
                    rec.notices.push(format!(
                        "note: port {preferred} is taken by another browser or program; \
                         chrome/{name} uses port {p} (recorded in its session)."
                    ));
                }
                (p, false)
            }
            PortPlan::Refuse(why) => return Err(anyhow!("chrome/{name}: {why}")),
        };
        let pid = if running {
            None
        } else {
            let launched_profile =
                opts.launch.user_data_dir.clone().unwrap_or_else(|| session_profile.clone());
            // Save the chosen port before launching: if the launch is slow or
            // fails, the next call (or one made meanwhile) looks on this port
            // and waits for this Chrome instead of refusing from the old one.
            record_launch(rec, port, None, &opts.launch);
            store.save(rec)?;
            let lock_before = live_lock_pid(&launched_profile, launch::lock_holder);
            let (pid, notice) =
                match launch::launch(port, session_profile.clone(), &opts.launch).await {
                    Ok(r) => r,
                    Err(e) => {
                        // CDP never came up: stop the Chrome this launch left
                        // holding the profile, so a retry can start cleanly.
                        let after = live_lock_pid(&launched_profile, launch::lock_holder);
                        if let Some(p) = stranded_pid(lock_before, after) {
                            launch::terminate(p);
                        }
                        return Err(e);
                    }
                };
            rec.notices.extend(notice);
            // Something else could have taken the port between the check and
            // Chrome binding it; make sure what answers is the Chrome we started.
            let ours = if cfg!(unix) {
                launch::owns_browser(port, &launched_profile).await
            } else {
                owned_by_pid(launch::browser_pid_on(port).await, &pid.into_iter().collect::<Vec<_>>())
            };
            if !ours {
                // Ours isn't the one answering: stop the Chrome we just
                // started rather than strand it holding the profile.
                if let Some(p) = pid {
                    launch::terminate(p);
                }
                return Err(anyhow!(
                    "chrome/{name}: the browser answering on port {port} after launch is not the \
                     Chrome just started for this session (another program took the port). \
                     Stopped the new Chrome; nothing was attached. Retry."
                ));
            }
            // Save the launch now: a later failure leaves a browser the next
            // call finds on the recorded port.
            record_launch(rec, port, pid, &opts.launch);
            store.save(rec)?;
            pid
        };
        let ws = launch::page_ws(port).await?;
        let cdp = CdpClient::connect(&ws).await?;
        // Page domain enables navigation lifecycle/screenshots.
        let _ = cdp.send("Page.enable", json!({})).await;
        if !running {
            // `--window-size` sets the initial bounds, but a profile's saved
            // window state can win on some platforms; pin them over CDP too.
            set_window_bounds(&cdp, &opts.launch).await?;
        }
        rec.runtime.endpoint = Some(ws);
        rec.runtime.alive = true;
        if let Some(p) = pid {
            rec.runtime.pids = vec![p];
        }
        // Record the launch settings the running browser was started with; a
        // resumed session keeps the ones it launched under.
        let mut launched_with = if running {
            rec.config.get("launch").cloned().unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::to_value(&opts.launch).unwrap_or(serde_json::Value::Null)
        };
        // Download denial has two layers. On cold start the profile pref
        // (`launch::apply_download_restriction`) blocks downloads for the
        // browser's whole life. CDP's `Browser.setDownloadBehavior` lasts only
        // while the connection that set it is open, so it is sent on every
        // call too. Once a session denies downloads it keeps denying them on
        // resume, whether or not the flag is given again.
        let asked_now = opts.launch.denies_downloads();
        let recorded = recorded_deny(&launched_with);
        let owned = if running && (asked_now || recorded) {
            // Never send it to whatever answers on the port: on resume, only
            // to the Chrome holding this session's profile.
            let profile =
                expected_profile(running, &launched_with, &opts.launch, &session_profile);
            // Proven up front (`is_ours`) before the session resumed here.
            Some((proven, profile))
        } else {
            None
        };
        let confirmed = owned.as_ref().map(|(o, _)| *o).unwrap_or(false);
        match deny_plan(asked_now, recorded, !running, confirmed) {
            DenyPlan::Skip => {}
            DenyPlan::Send => {
                set_downloads_denied(&cdp).await?;
                if let Some(obj) = launched_with.as_object_mut() {
                    obj.insert("deny_downloads".into(), json!(true));
                } else {
                    launched_with = json!({ "deny_downloads": true });
                }
            }
            DenyPlan::Fail => {
                let profile = owned.map(|(_, p)| p).unwrap_or_default();
                return Err(anyhow!(
                    "deny_downloads was asked for, but the Chrome on port {port} could not be \
                     confirmed as this session's (it does not hold {}), so downloads can't be \
                     refused. Nothing was done. Another session's browser may be on this port; \
                     use a different --session.",
                    profile.display()
                ));
            }
            DenyPlan::Warn => {
                let profile = owned.map(|(_, p)| p).unwrap_or_default();
                rec.notices.push(format!(
                    "warning: downloads are NOT refused for this call: this session denies \
                     downloads, but the Chrome on port {port} could not be confirmed as its own \
                     (it does not hold {}).",
                    profile.display()
                ));
            }
        }
        rec.config = json!({ "port": port, "launch": launched_with });
        let realistic =
            if realistic::enabled(std::env::var(realistic::ENV_REALISTIC).ok().as_deref()) {
                let seed =
                    realistic::seed(std::env::var(realistic::ENV_REALISTIC_SEED).ok().as_deref());
                Some(Realism {
                    rng: Mutex::new(realistic::Rng::new(seed)),
                    pointer_file: store.paths(&rec.id)?.dir.join("pointer.json"),
                })
            } else {
                None
            };
        let ctl = ChromeController {
            cdp,
            target: name,
            realistic,
        };
        ctl.ensure_cursor().await;
        Ok(Box::new(ctl))
    }
}

/// Whether the running session's record says it denies downloads
/// (`session.json` → `config.launch.deny_downloads`).
fn recorded_deny(recorded: &serde_json::Value) -> bool {
    recorded
        .get("deny_downloads")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// What to do about download denial on this call.
#[derive(Debug, PartialEq, Eq)]
enum DenyPlan {
    /// Not asked for, now or before.
    Skip,
    /// Send the CDP deny: this call launched the browser, or it is confirmed
    /// as the session's own.
    Send,
    /// Asked for on this call (flag, MCP arg or config), but the browser on
    /// the port isn't confirmed as ours: fail closed with an error.
    Fail,
    /// Only the record asks, and the browser isn't confirmed as ours: carry
    /// on, but tell the caller downloads aren't refused.
    Warn,
}

fn deny_plan(asked_now: bool, recorded: bool, cold_start: bool, confirmed: bool) -> DenyPlan {
    if !asked_now && !recorded {
        DenyPlan::Skip
    } else if cold_start || confirmed {
        DenyPlan::Send
    } else if asked_now {
        DenyPlan::Fail
    } else {
        DenyPlan::Warn
    }
}

/// The profile folder this session's Chrome uses: the one it was launched
/// with (recorded `user_data_dir`, else the per-session default). With no
/// record of a launch, what this call would have launched with.
fn expected_profile(
    running: bool,
    recorded: &serde_json::Value,
    now: &LaunchConfig,
    session_profile: &std::path::Path,
) -> PathBuf {
    let from_record = recorded
        .get("user_data_dir")
        .and_then(|v| v.as_str())
        .map(PathBuf::from);
    let has_record = recorded.is_object();
    if running && has_record {
        return from_record.unwrap_or_else(|| session_profile.to_path_buf());
    }
    now.user_data_dir
        .clone()
        .unwrap_or_else(|| session_profile.to_path_buf())
}

/// Refuse every download in this browser (`Browser.setDownloadBehavior`
/// `deny`). Fails closed: if Chrome rejects it, the call errors rather than
/// running with downloads allowed.
async fn set_downloads_denied(cdp: &CdpClient) -> Result<()> {
    cdp.send("Browser.setDownloadBehavior", json!({ "behavior": "deny" }))
        .await
        .map_err(|e| anyhow!("refusing downloads (deny_downloads): {e}"))?;
    Ok(())
}

/// Apply the configured window geometry to the page's window over CDP
/// (`Browser.setWindowBounds`). Headless Chrome has no window; skip it there.
async fn set_window_bounds(cdp: &CdpClient, launch: &LaunchConfig) -> Result<()> {
    if launch.is_headless() {
        return Ok(());
    }
    let win = cdp
        .send("Browser.getWindowForTarget", json!({}))
        .await
        .map_err(|e| anyhow!("looking up Chrome window: {e}"))?;
    let Some(window_id) = win.get("windowId").cloned() else {
        return Ok(());
    };
    let (w, h) = launch.window_size();
    let mut bounds = json!({ "windowState": "normal", "width": w, "height": h });
    if let Some((x, y)) = launch.window_position() {
        bounds["left"] = json!(x);
        bounds["top"] = json!(y);
    }
    cdp.send(
        "Browser.setWindowBounds",
        json!({ "windowId": window_id, "bounds": bounds }),
    )
    .await
    .map_err(|e| anyhow!("sizing Chrome window: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chooser over a fake machine: `taken` ports are busy.
    fn chooser(taken: &'static [u16]) -> impl FnOnce(&[u16]) -> Option<u16> {
        move |avoid| {
            ports::choose_port(9428, PORT_BASE, PORT_SPAN, avoid, |p| !taken.contains(&p), || None)
        }
    }

    #[test]
    fn hashed_port_taken_by_another_browser_cold_starts_elsewhere() {
        // The real case: `browseropts-test` hashed to 9428, where another
        // session's headless Chrome answered. Our profile is not held, so it
        // can't be ours.
        let plan = plan_port(9428, true, false, None, chooser(&[9428]));
        assert_eq!(plan, PortPlan::ColdStart(9429));
    }

    #[test]
    fn hashed_port_taken_by_a_non_browser_cold_starts_elsewhere() {
        // Nothing speaks CDP there, but something is bound to it.
        let plan = plan_port(9428, false, false, None, chooser(&[9428, 9429]));
        assert_eq!(plan, PortPlan::ColdStart(9430));
    }

    #[test]
    fn free_hashed_port_is_used_on_a_first_launch() {
        let plan = plan_port(9428, false, false, None, chooser(&[]));
        assert_eq!(plan, PortPlan::ColdStart(9428));
    }

    #[test]
    fn recorded_port_with_our_browser_resumes() {
        let plan = plan_port(9471, true, true, Some(4242), chooser(&[]));
        assert_eq!(plan, PortPlan::Resume(9471));
    }

    #[test]
    fn a_browser_that_is_not_ours_is_refused_while_ours_is_alive() {
        // Our Chrome holds our profile but the port answers with another one:
        // never attach to it, and don't start a second Chrome on our profile.
        let plan = plan_port(9428, true, false, Some(4242), chooser(&[]));
        assert!(matches!(plan, PortPlan::Refuse(ref m) if m.contains("not this session's")));
        let plan = plan_port(9428, true, false, Some(0), chooser(&[]));
        assert!(matches!(plan, PortPlan::Refuse(_)));
    }

    #[test]
    fn our_chrome_alive_but_silent_is_refused_not_relaunched() {
        // (open() first waits STARTUP_WAIT for a Chrome mid-launch.)
        let plan = plan_port(9428, false, false, Some(4242), chooser(&[]));
        assert!(matches!(plan, PortPlan::Refuse(ref m) if m.contains("pid 4242")));
    }

    #[test]
    fn windows_ownership_is_the_recorded_browser_pid() {
        // No SingletonLock: the browser pid CDP reports must be one this
        // session launched. A recorded port alone is not trusted.
        assert!(owned_by_pid(Some(4242), &[4242]));
        assert!(!owned_by_pid(Some(5151), &[4242]));
        assert!(!owned_by_pid(None, &[4242]));
        assert!(!owned_by_pid(Some(4242), &[]));
        let plan = plan_port(9428, true, owned_by_pid(Some(5151), &[4242]), None, chooser(&[9428]));
        assert_eq!(plan, PortPlan::ColdStart(9429));
    }

    #[test]
    fn a_launch_is_recorded_so_a_failed_open_is_found_again() {
        // Cold start moved to 9429; a later step fails before open returns.
        // The record already names the port and pid, so the next call looks
        // on 9429 and resumes the Chrome it started instead of refusing.
        let mut rec = SessionRecord::new("chrome/x", Backend::Chrome, "x");
        record_launch(&mut rec, 9429, Some(4242), &LaunchConfig::default());
        assert_eq!(ports::recorded_port(&rec.config, "port"), Some(9429));
        assert_eq!(rec.runtime.pids, vec![4242]);
        assert!(rec.config.get("launch").is_some_and(|l| l.is_object()));
        assert_eq!(
            plan_port(9429, true, true, Some(4242), chooser(&[9429])),
            PortPlan::Resume(9429)
        );
    }

    #[test]
    fn a_failed_launch_stops_only_the_chrome_it_left() {
        // No lock before; the launch left pid 4242 holding the profile.
        assert_eq!(stranded_pid(None, Some(4242)), Some(4242));
        // A browser already held the profile: never ours to stop.
        assert_eq!(stranded_pid(Some(777), Some(777)), None);
        // Nothing holds it, or an unreadable lock.
        assert_eq!(stranded_pid(None, None), None);
        assert_eq!(stranded_pid(None, Some(0)), None);
    }

    #[test]
    fn a_launch_saved_before_starting_is_waited_for_not_refused() {
        // Call 1 moved to 9429 and saved it before launching. Call 2 (during
        // that launch, or after it timed out) looks on 9429, not the hashed
        // 9428 where another browser answers; once Chrome is up it resumes.
        let mut rec = SessionRecord::new("chrome/x", Backend::Chrome, "x");
        rec.config = json!({ "port": 9428 });
        record_launch(&mut rec, 9429, None, &LaunchConfig::default());
        assert_eq!(ports::recorded_port(&rec.config, "port"), Some(9429));
        assert!(rec.runtime.pids.is_empty());
        assert_eq!(
            plan_port(9429, true, true, Some(4242), chooser(&[9428, 9429])),
            PortPlan::Resume(9429)
        );
    }

    /// A fake CDP browser on two local ports: `GET /json/version` on the
    /// first, and a WebSocket on the second answering
    /// `SystemInfo.getProcessInfo` with `browser_pid`. Returns the HTTP port.
    async fn fake_cdp(browser_pid: u32) -> u16 {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let ws_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((s, _)) = ws_l.accept().await {
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(s).await else { return };
                    while let Some(Ok(m)) = ws.next().await {
                        let Ok(txt) = m.into_text() else { continue };
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
                            continue;
                        };
                        let reply = json!({ "id": v["id"], "result": { "processInfo": [
                            { "type": "renderer", "id": 1 },
                            { "type": "browser", "id": browser_pid },
                        ]}});
                        let _ = ws
                            .send(tokio_tungstenite::tungstenite::Message::Text(
                                reply.to_string().into(),
                            ))
                            .await;
                    }
                });
            }
        });
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = http.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = http.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = s.read(&mut buf).await;
                    let body = json!({
                        "webSocketDebuggerUrl": format!("ws://127.0.0.1:{ws_port}/devtools/browser/x")
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        port
    }

    /// A live process with a name that is plainly not a browser (`sleep`),
    /// started by the test and killed when dropped.
    #[cfg(unix)]
    struct NotABrowser(std::process::Child);
    #[cfg(unix)]
    impl NotABrowser {
        fn start() -> Self {
            NotABrowser(std::process::Command::new("sleep").arg("60").spawn().unwrap())
        }
        fn pid(&self) -> u32 {
            self.0.id()
        }
    }
    #[cfg(unix)]
    impl Drop for NotABrowser {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_live_holder_with_an_unrecognised_name_still_resumes() {
        // The lock names a live process whose name #21's classifier does not
        // take for Chrome (a `sleep` child here; in real life a build it
        // doesn't know). The browser on the port reports that same pid, so it
        // is ours and the session resumes: no name check gates the proof.
        let holder = NotABrowser::start();
        let me = holder.pid();
        let dir = std::env::temp_dir().join(format!("ac-unnamed-holder-{me}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(format!("host-{me}"), dir.join("SingletonLock")).unwrap();
        // #21's name check does not count it as held...
        assert_eq!(launch::profile_held(&dir), None);
        // ...but the lock is live, and the pid proof holds.
        let live = live_lock_pid(&dir, launch::lock_holder);
        assert_eq!(live, Some(me));
        let port = fake_cdp(me).await;
        let ours = is_ours(port, &dir, live.is_some(), &[]).await;
        // Another browser (a different pid) on the port is not ours.
        let other = fake_cdp(me + 1).await;
        let not_ours = is_ours(other, &dir, live.is_some(), &[]).await;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(ours);
        assert!(!not_ours);
        assert_eq!(plan_port(port, true, ours, None, chooser(&[])), PortPlan::Resume(port));
    }

    #[test]
    fn a_dead_lock_pid_is_not_live() {
        let gone = |_| launch::LockHolder::Gone;
        let dir = std::env::temp_dir().join(format!("ac-dead-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("host-4242", dir.join("SingletonLock")).unwrap();
        let live = live_lock_pid(&dir, gone);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(live, None);
    }

    #[cfg(unix)]
    #[test]
    fn a_stale_lock_whose_pid_is_not_chrome_does_not_block_the_session() {
        // Finding 4 (fixed in #21's `profile_held`): the lock's pid is alive
        // but is a program that isn't a browser (a `sleep` child). It is not
        // held, so the session cold-starts instead of being refused.
        let holder = NotABrowser::start();
        let dir = std::env::temp_dir().join(format!("ac-stale-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(format!("host-{}", holder.pid()), dir.join("SingletonLock"))
            .unwrap();
        let held = launch::profile_held(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(held, None);
        assert_eq!(plan_port(9428, false, false, held, chooser(&[])), PortPlan::ColdStart(9428));
    }

    #[test]
    fn old_record_without_a_port_uses_the_hash() {
        let old = json!({ "launch": { "width": 1360 } });
        let preferred = ports::recorded_port(&old, "port").unwrap_or_else(|| port_for("work"));
        assert_eq!(preferred, port_for("work"));
        assert_eq!(
            ports::recorded_port(&json!({ "port": 9471, "launch": {} }), "port"),
            Some(9471)
        );
    }

    #[test]
    fn download_denial_is_sticky_for_a_session() {
        // Default: downloads allowed, as before.
        assert!(!recorded_deny(&serde_json::Value::Null));
        assert!(!recorded_deny(&json!({ "width": 1360 })));
        // Recorded at launch: still denied on a resume that omits the flag.
        assert!(recorded_deny(&json!({ "deny_downloads": true })));
        assert!(!recorded_deny(&json!({ "deny_downloads": false })));
        assert_eq!(deny_plan(false, true, false, true), DenyPlan::Send);
    }

    #[test]
    fn denial_fails_closed_when_asked_for_and_not_confirmed() {
        // Not asked for: nothing, whatever answers on the port.
        assert_eq!(deny_plan(false, false, false, false), DenyPlan::Skip);
        assert_eq!(deny_plan(false, false, true, false), DenyPlan::Skip);
        // This call launched the browser: send.
        assert_eq!(deny_plan(true, false, true, false), DenyPlan::Send);
        // Resume, confirmed ours: send.
        assert_eq!(deny_plan(true, false, false, true), DenyPlan::Send);
        assert_eq!(deny_plan(true, true, false, true), DenyPlan::Send);
        // Resume, asked for on this call, NOT confirmed (a foreign browser on
        // the port, or no lock to check): an error, never a silent success.
        assert_eq!(deny_plan(true, false, false, false), DenyPlan::Fail);
        assert_eq!(deny_plan(true, true, false, false), DenyPlan::Fail);
        // Only the record asks and it can't be confirmed: carry on, with a
        // notice the caller sees (CLI stderr, MCP result).
        assert_eq!(deny_plan(false, true, false, false), DenyPlan::Warn);
    }

    #[test]
    fn ownership_is_checked_against_the_profile_the_session_launched_with() {
        let def = std::path::Path::new("/store/chrome-x/profile");
        let chosen = LaunchConfig {
            user_data_dir: Some("/p/chosen".into()),
            ..Default::default()
        };
        // Resumed, launched with the default profile: a new --user-data-dir
        // does not change which browser is ours.
        assert_eq!(
            expected_profile(true, &json!({ "width": null }), &chosen, def),
            PathBuf::from("/store/chrome-x/profile")
        );
        // Resumed, launched with a chosen profile.
        assert_eq!(
            expected_profile(true, &json!({ "user_data_dir": "/p/old" }), &chosen, def),
            PathBuf::from("/p/old")
        );
        // No launch record: what this call asked for.
        assert_eq!(
            expected_profile(true, &serde_json::Value::Null, &chosen, def),
            PathBuf::from("/p/chosen")
        );
        assert_eq!(
            expected_profile(true, &serde_json::Value::Null, &LaunchConfig::default(), def),
            def.to_path_buf()
        );
    }
}
