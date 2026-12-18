//! Chrome backend for `agent-controller`, driving Chrome over the DevTools
//! Protocol (CDP). Unlike Firefox's BiDi, CDP permits transient connections, so
//! each CLI invocation reconnects to a persistent Chrome — no daemon needed.
//! Instances are keyed by `--session <name>` (default `default`) → an isolated
//! profile + debug port.
//!
//! ## Automation guidance
//! - Upload files with `upload @ref <abs path>` (CDP `DOM.setFileInputFiles`):
//!   in-band, no OS picker, no focus stealing.
//! - Choose a native `<select>`'s option with `select @ref <value|label>`
//!   (`select.rs`): set in-band with input/change fired; the popup the browser
//!   draws outside the page is never opened.
//! - Re-snapshot after the page changes; stale `@ref`s fail with "no element".
//! - Windows cold-start at 1360x800 (~1.7:1) unless configured
//!   (`Options::launch`); a running Chrome is not resized.
//! - `AGENT_CONTROLLER_REALISTIC=1` drives the page like a person: curved,
//!   eased pointer moves, a beat before each click, uneven typing, and a drawn
//!   cursor a screencast shows (`realistic.rs`). Off, input is instant.
//!   Canonical guidance: `app/src/guidance.rs`.

mod cdp;
pub mod crash;
mod launch;
pub mod port;
pub mod realistic;
pub mod select;

use agent_controller_core::{
    anyhow, now, Backend, BackendFactory, Capabilities, Controller, Element, Identity, Image,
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

fn port_for(name: &str) -> u16 {
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    9400 + (h % 100) as u16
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

/// What [`click_target_js`] answers: the point to press, and the element's box.
#[derive(Deserialize)]
struct Target {
    x: f64,
    y: f64,
    #[serde(default)]
    bx: f64,
    #[serde(default)]
    by: f64,
    #[serde(default)]
    bw: f64,
    #[serde(default)]
    bh: f64,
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

    /// Where to press for a click on `loc`, from one evaluate of
    /// [`click_target_js`]: the element scrolled into view, refused if it is
    /// disabled or aria-disabled, and a point of it that a hit test reaches.
    async fn click_target(&self, loc: &Locator) -> Result<Target> {
        let v = self.eval(&click_target_js(loc)?).await?;
        serde_json::from_value(v).map_err(|e| anyhow!("click target: {e}"))
    }

    /// A left click at a viewport point as real mouse input
    /// (`Input.dispatchMouseEvent`): the page sees trusted events
    /// (`isTrusted`), on HTML, SVG or a canvas alike.
    async fn press_at(&self, x: f64, y: f64) -> Result<()> {
        for ev in point_click_events(x, y) {
            self.send("Input.dispatchMouseEvent", ev).await?;
        }
        Ok(())
    }

    /// A person's click: find the element, glide to a point near its centre,
    /// wait a beat, press and release there.
    async fn realistic_click(&self, loc: &Locator) -> Result<()> {
        // the same checks as an instant click: disabled, covered, hidden
        let t = self.click_target(loc).await?;
        let (x, y) = match loc {
            Locator::Point { .. } => (t.x, t.y),
            _ => self
                .rng(|rng| realistic::click_point(rng, t.bx, t.by, t.bw, t.bh))
                .unwrap_or((t.x, t.y)),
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
fn locate_box_js(loc: &Locator) -> Result<String> {
    let find = find_js(loc)?;
    Ok(format!(
        "(async () => {{ const el = {find}; el.scrollIntoView({{block:'center'}}); await new Promise(r => requestAnimationFrame(() => r())); const b = el.getBoundingClientRect(); return {{ x: b.left, y: b.top, w: b.width, h: b.height }}; }})()"
    ))
}

/// The CDP `Input.dispatchMouseEvent` calls for a left click at `(x, y)`:
/// move there, press, release.
fn point_click_events(x: f64, y: f64) -> Vec<serde_json::Value> {
    vec![
        json!({ "type": "mouseMoved", "x": x, "y": y }),
        json!({ "type": "mousePressed", "x": x, "y": y, "button": "left", "buttons": 1, "clickCount": 1 }),
        json!({ "type": "mouseReleased", "x": x, "y": y, "button": "left", "buttons": 0, "clickCount": 1 }),
    ]
}

/// JS answering where to press for a click on `loc`, or throwing why not:
/// - `target is aria-disabled` / `target is disabled` (the element or an
///   ancestor): a click there does nothing, so it is refused, never silent;
/// - `target has no size`, `target is outside the viewport`;
/// - `target is covered by <…>`: a hit test (`elementFromPoint`, through open
///   shadow roots) at its centre, then at four inner points, never reaches it
///   or a descendant.
///
/// The element is scrolled to the viewport's centre first (`behavior:
/// 'instant'`, so a page's smooth scrolling cannot move it after the box is
/// read). A point (`(x,y)`) is pressed as given, once something is there.
fn click_target_js(loc: &Locator) -> Result<String> {
    const HELPERS: &str = "const desc = (n) => n ? '<' + n.tagName.toLowerCase() + (n.id ? '#' + n.id : '') + (typeof n.className === 'string' && n.className.trim() ? '.' + n.className.trim().split(/\\s+/).slice(0, 2).join('.') : '') + '>' : 'nothing'; const hit = (x, y) => { let h = document.elementFromPoint(x, y); while (h && h.shadowRoot) { const d = h.shadowRoot.elementFromPoint(x, y); if (!d || d === h) break; h = d; } return h; }; const off = (el) => { const a = el.closest && el.closest('[aria-disabled=\"true\"]'); if (a) throw new Error('target is aria-disabled' + (a === el ? '' : ': ' + desc(a))); if (el.matches && el.matches(':disabled')) throw new Error('target is disabled'); };";
    loc.check()?;
    if let Locator::Point { x, y } = loc {
        return Ok(format!(
            "(() => {{ {HELPERS} const el = hit({x}, {y}); if (!el) throw new Error('no element at point ({x},{y})'); off(el); return {{ x: {x}, y: {y} }}; }})()"
        ));
    }
    let find = find_js(loc)?;
    Ok(format!(
        "(() => {{ {HELPERS} const el = {find}; off(el); el.scrollIntoView({{ block: 'center', inline: 'center', behavior: 'instant' }}); const r = el.getBoundingClientRect(); if (!(r.width > 0 && r.height > 0)) throw new Error('target has no size (hidden?): ' + desc(el)); const inside = (h) => {{ for (let n = h; n; n = n.parentNode || n.host) if (n === el) return true; return false; }}; let first = null, seen = false; for (const [fx, fy] of [[0.5, 0.5], [0.25, 0.25], [0.75, 0.25], [0.25, 0.75], [0.75, 0.75]]) {{ const x = r.left + r.width * fx, y = r.top + r.height * fy; if (x < 0 || y < 0 || x >= innerWidth || y >= innerHeight) continue; seen = true; const h = hit(x, y); if (h && inside(h)) return {{ x, y, bx: r.left, by: r.top, bw: r.width, bh: r.height }}; if (!first) first = h; }} if (!seen) throw new Error('target is outside the viewport: ' + desc(el)); throw new Error('target is covered by ' + desc(first) + ': ' + desc(el)); }})()"
    ))
}

/// A JS expression yielding the element a locator names, or throwing. Finds as
/// `click` does. An `@ref` outside `[A-Za-z0-9_-]` is refused: it is spliced raw.
fn find_js(loc: &Locator) -> Result<String> {
    loc.check()?;
    Ok(match loc {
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
    })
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
        loc.check()?;
        if self.realistic.is_some() {
            return self.realistic_click(loc).await;
        }
        // Trusted input, fast: one evaluate finds, checks and hit-tests the
        // target; then three Input events at that point. No waits.
        let t = self.click_target(loc).await?;
        self.press_at(t.x, t.y).await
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
        loc.check()?;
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

    async fn select_option(&self, loc: &Locator, choice: &str) -> Result<String> {
        let find = find_js(loc)?;
        let read: select::Read = serde_json::from_value(self.eval(&select::read_js(&find)).await?)
            .map_err(|e| anyhow!("reading the select's options: {e}"))?;
        let index = select::pick(&read.options, choice).map_err(|e| anyhow!(e))?;
        if self.realistic.is_some() {
            // a person's pick, for a screencast: the pointer goes to the select
            // first. Its native popup is never opened, so nothing is pressed.
            if let Ok(v) = self.eval(&locate_box_js(loc)?).await {
                if let Ok(b) = serde_json::from_value::<Box2>(v) {
                    self.ensure_cursor().await;
                    self.glide(b.x + b.w / 2.0, b.y + b.h / 2.0).await?;
                }
            }
        }
        self.eval(&select::choose_js(&find, index, read.multiple))
            .await?;
        Ok(select::describe(&read.options[index]))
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
            select: true,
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
        let session_dir = store.paths(&rec.id)?.dir;
        let profile_dir = session_dir.join("profile");
        port::check_profile_dir(&profile_dir).map_err(|e| anyhow!(e))?;
        let recorded = rec
            .config
            .get("port")
            .and_then(|p| p.as_u64())
            .and_then(|p| u16::try_from(p).ok());
        // The browser target this session's Chrome reported when it launched.
        let recorded_browser = rec
            .config
            .get("browser")
            .and_then(|b| b.as_str())
            .map(str::to_string);
        // Reuse this session's own running Chrome, else launch on a free port.
        // A port another program holds is skipped, never connected to.
        let (port, running) = choose_port(
            recorded,
            port_for(&name),
            &profile_dir,
            recorded_browser.as_deref(),
        )
        .await?;
        let pid = if running {
            None
        } else {
            launch::launch(port, profile_dir, &opts.launch).await?
        };
        let ws = launch::page_ws(port).await?;
        let cdp = CdpClient::connect(&ws).await?;
        // A browser that crashed since the last call (crash.rs): said, recovered
        // once, logged. Inspector.enable first: a crashed page answers it (with
        // Inspector.targetCrashed before the reply) where Page.* would hang.
        let _ = cdp
            .send_within("Inspector.enable", json!({}), Duration::from_secs(5))
            .await;
        let at = now();
        let seen = rec.config.get("seen").and_then(|v| v.as_u64());
        let last_url = rec
            .config
            .get("url")
            .and_then(|v| v.as_str())
            .filter(|u| crash::restorable(u))
            .map(str::to_string);
        let crashed = if running && cdp.crashed() {
            let _ = cdp
                .send_within("Page.reload", json!({}), Duration::from_secs(15))
                .await;
            Some(crash::Kind::Renderer)
        } else if crash::lost(running, recorded_browser.is_some(), seen, at) {
            if let Some(u) = last_url.as_deref() {
                let nav = json!({ "url": u });
                let _ = cdp
                    .send_within("Page.navigate", nav, Duration::from_secs(15))
                    .await;
            }
            Some(crash::Kind::Browser)
        } else {
            None
        };
        if crashed.is_some() {
            wait_answering(&cdp).await;
        }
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
        let launched_with = if running {
            rec.config.get("launch").cloned().unwrap_or(serde_json::Value::Null)
        } else {
            serde_json::to_value(&opts.launch).unwrap_or(serde_json::Value::Null)
        };
        // Record the browser target the Chrome on the port reports now (new at
        // every launch): the next call proves its Chrome is this one by it.
        let browser = launch::browser_ws(port)
            .await
            .and_then(|w| port::browser_path(&w).map(str::to_string))
            .or(recorded_browser);
        // The page's URL as this call starts, and when: what a lost browser
        // goes back to (crash.rs).
        let url = cdp
            .send_within("Target.getTargetInfo", json!({}), Duration::from_secs(5))
            .await
            .ok()
            .and_then(|v| v["targetInfo"]["url"].as_str().map(str::to_string))
            .filter(|u| crash::restorable(u))
            .or(last_url);
        rec.config = json!({
            "port": port, "launch": launched_with, "browser": browser, "url": url, "seen": at
        });
        if let Some(kind) = crashed {
            let shown = url.as_deref().unwrap_or("about:blank");
            eprintln!("{}", kind.line(shown));
            let log = session_dir.join(crash::LOG);
            let earlier = crash::recent(&std::fs::read_to_string(&log).unwrap_or_default(), at);
            crash::append(&log, &crash::entry(kind, shown, at));
            if earlier > 0 {
                return Err(anyhow!(crash::again(kind, earlier)));
            }
        }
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

/// After a reload or a relaunch: until the page's renderer answers again
/// (at most ~15 s), so the command that follows does not hang on it.
async fn wait_answering(cdp: &CdpClient) {
    let one = || json!({ "expression": "1" });
    for _ in 0..15 {
        let r = cdp
            .send_within("Runtime.evaluate", one(), Duration::from_secs(1))
            .await;
        if r.is_ok() {
            return;
        }
    }
}

/// The port this session uses, and whether its Chrome already runs there:
/// the first candidate (`port::candidates`) that is this session's Chrome (it
/// reports `recorded_browser`, or its listener runs with `profile_dir`) or is
/// free. Ports held by anything else are skipped and named in the error when
/// none is left.
async fn choose_port(
    recorded: Option<u16>,
    hashed: u16,
    profile_dir: &std::path::Path,
    recorded_browser: Option<&str>,
) -> Result<(u16, bool)> {
    let mut held = vec![];
    for p in port::candidates(recorded, hashed) {
        let ws = launch::browser_ws(p).await;
        let owns = |w: &str| {
            port::owns_recorded(recorded_browser, w) || port::listener_has_profile(p, profile_dir)
        };
        match port::classify(ws.as_deref(), owns, || port::is_free(p)) {
            port::PortState::Ours => return Ok((p, true)),
            port::PortState::Free => return Ok((p, false)),
            port::PortState::Held => held.push(p),
        }
    }
    let first = held.first().copied().unwrap_or(hashed);
    Err(anyhow!(
        "no free DevTools port: {} port(s) from {} are held by other programs{}",
        held.len(),
        port::RANGE_START,
        port::held_by(first)
    ))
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

#[cfg(all(test, unix))]
mod fake_chrome_tests {
    //! The launch and reuse paths against a fake Chrome: a script that answers
    //! `/json/version` on its `--remote-debugging-port` and, like Chrome 158
    //! with a fixed port, writes no `DevToolsActivePort`. No real Chrome runs.
    use super::*;
    use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};

    /// Kills the fake when the test ends, failed or not.
    struct Kill(u32);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = std::process::Command::new("kill").arg(self.0.to_string()).status();
        }
    }

    const FAKE: &str = r##"#!/bin/sh
exec python3 -c '
import sys, json, http.server
port = int([a for a in sys.argv if a.startswith("--remote-debugging-port=")][0].split("=")[1])
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        b = json.dumps({"Browser": "Fake/158", "webSocketDebuggerUrl": "ws://127.0.0.1:%d/devtools/browser/fake-%d" % (port, port)}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b)
    def log_message(self, *a):
        pass
http.server.HTTPServer(("127.0.0.1", port), H).serve_forever()
' "$@"
"##;

    fn free_port() -> u16 {
        let l = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
        l.local_addr().unwrap().port()
    }

    fn script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let f = dir.join(name);
        std::fs::write(&f, body).unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o755)).unwrap();
        f
    }

    // One test, so CHROME_BIN is never set by two at once.
    #[tokio::test]
    async fn a_chrome_that_writes_no_devtoolsactiveport_launches_and_is_reused() {
        if std::process::Command::new("python3").arg("-V").output().is_err() {
            eprintln!("skipped: no python3 for the fake Chrome");
            return;
        }
        if port::lsof_path().is_none() {
            eprintln!("skipped: no lsof, so launch fails closed (by design)");
            return;
        }
        let dir = std::env::temp_dir().join(format!("ac-fake-chrome-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let profile = dir.join("a").join("profile");

        // launch: the port is free, the fake comes up, its listener is our child
        std::env::set_var("CHROME_BIN", script(&dir, "fake-chrome", FAKE));
        let port = free_port();
        assert_eq!(choose_port(Some(port), port, &profile, None).await.unwrap(), (port, false));
        let pid = launch::launch(port, profile.clone(), &LaunchConfig::default())
            .await
            .expect("a Chrome that writes no DevToolsActivePort still launches")
            .expect("its pid");
        let _kill = Kill(pid);
        assert!(!profile.join("DevToolsActivePort").exists());

        // reuse: the browser target recorded at launch proves it is ours
        let ws = launch::browser_ws(port).await.expect("the fake answers");
        let recorded = port::browser_path(&ws).map(str::to_string);
        assert_eq!(recorded.as_deref(), Some(format!("/devtools/browser/fake-{port}").as_str()));
        assert_eq!(
            choose_port(Some(port), port, &profile, recorded.as_deref()).await.unwrap(),
            (port, true)
        );
        // a session recorded before config.browser: its listener's argv names the profile
        assert_eq!(choose_port(Some(port), port, &profile, None).await.unwrap(), (port, true));
        // another session (another profile, another recorded browser) never reuses it
        let other = dir.join("b").join("profile");
        let (p, running) = choose_port(Some(port), port, &other, Some("/devtools/browser/x"))
            .await
            .unwrap();
        assert!(p != port && !running, "port {port} held by another session's Chrome is skipped");

        // a Chrome that exits at once fails fast, naming the port
        std::env::set_var("CHROME_BIN", script(&dir, "exits", "#!/bin/sh\nexit 3\n"));
        let port2 = free_port();
        let e = launch::launch(port2, dir.join("c").join("profile"), &LaunchConfig::default())
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("Chrome exited") && e.contains(&port2.to_string()), "{e}");
        std::env::remove_var("CHROME_BIN");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod click_tests {
    use super::*;

    #[test]
    fn a_point_click_is_real_mouse_input_move_press_release() {
        let ev = point_click_events(12.5, 40.0);
        let kinds: Vec<&str> = ev.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["mouseMoved", "mousePressed", "mouseReleased"]);
        for e in &ev {
            assert_eq!((e["x"].as_f64(), e["y"].as_f64()), (Some(12.5), Some(40.0)));
        }
        for e in &ev[1..] {
            assert_eq!(e["button"], "left");
            assert_eq!(e["clickCount"], 1);
        }
    }

    #[test]
    fn no_browser_backend_clicks_with_el_click() {
        // the click() method is HTML-only: on an SVG element it threw
        // "el.click is not a function"
        let needle = ["el", ".click()"].concat();
        let shared = ["dom::", "click_el_js()"].concat();
        for (name, src) in [
            ("firefox", include_str!("../../firefox/src/lib.rs")),
            ("safari", include_str!("../../safari/src/lib.rs")),
        ] {
            assert!(!src.contains(&needle), "{name} still calls {needle}");
            assert!(src.contains(&shared), "{name} uses the shared press sequence");
        }
        // chrome has trusted input, so it never dispatches a script event
        let chrome = include_str!("lib.rs");
        assert!(!chrome.contains(&needle), "chrome still calls {needle}");
        assert!(!chrome.contains(&shared), "chrome clicks with untrusted script events");
    }

    #[test]
    fn every_chrome_click_kind_is_trusted_input_at_a_hit_tested_point() {
        // instant click: one evaluate (click_target), then Input events only
        let src = include_str!("lib.rs");
        let start = src.find(["async fn ", "click(&self, loc: &Locator)"].concat().as_str()).unwrap();
        let body = &src[start..start + src[start..].find("\n    }\n").unwrap()];
        assert!(body.contains("self.click_target(loc).await?"));
        assert!(body.contains("self.press_at(t.x, t.y).await"));
        assert!(!body.contains("sleep"), "no waits in an instant click");
        assert!(!body.contains("match loc"), "no locator kind takes another path");
        for loc in [
            Locator::Ref("e3".into()),
            Locator::Css("svg circle".into()),
            Locator::Label("Save".into()),
            Locator::Role { role: "button".into(), name: None },
        ] {
            let js = click_target_js(&loc).unwrap();
            assert!(js.contains("behavior: 'instant'"), "{loc:?}: scrolled without animation");
            assert!(js.contains("document.elementFromPoint(x, y)"), "{loc:?}: hit-tested");
            assert!(js.contains("n.parentNode || n.host"), "{loc:?}: a hit inside it counts");
            assert!(js.contains("r.width * fx") && js.contains("[0.5, 0.5]"), "{loc:?}: centre first");
            assert!(js.contains("target is covered by "));
            assert!(!js.contains(".click()") && !js.contains("dispatchEvent"), "{loc:?}: no script event");
        }
        let pt = click_target_js(&Locator::Point { x: 30.0, y: 40.0 }).unwrap();
        assert!(pt.contains("const el = hit(30, 40)") && pt.contains("return { x: 30, y: 40 }"));
        assert!(pt.contains("no element at point (30,40)"));
        assert!(click_target_js(&Locator::Ref("e1'); alert(1); ('".into())).is_err());
    }

    #[test]
    fn an_aria_disabled_or_disabled_target_fails_clearly_never_silently() {
        for loc in [
            Locator::Label("Delete".into()),
            Locator::Ref("e4".into()),
            Locator::Point { x: 5.0, y: 5.0 },
        ] {
            let js = click_target_js(&loc).unwrap();
            assert!(js.contains("closest('[aria-disabled=\"true\"]')"), "{loc:?}");
            assert!(js.contains("'target is aria-disabled'"), "{loc:?}");
            assert!(js.contains("matches(':disabled')") && js.contains("'target is disabled'"));
            // checked before anything is pressed
            assert!(js.find("off(el)").unwrap() < js.rfind("return {").unwrap());
        }
    }
}

/// The click against real Chrome: trusted events, on HTML and SVG, every
/// locator kind, timed; an aria-disabled target refused. Starts a headless
/// Chrome, so it is ignored by default. Run it alone (the fake-Chrome test
/// sets CHROME_BIN): `AC_REAL_CHROME=1 cargo test -p agent-controller-chrome
/// real_chrome -- --ignored --nocapture`.
#[cfg(all(test, unix))]
mod real_chrome_tests {
    use super::*;
    use std::time::Instant;

    #[tokio::test]
    #[ignore = "starts a real headless Chrome; AC_REAL_CHROME=1 and --ignored"]
    async fn real_chrome_clicks_are_trusted_fast_and_reach_svg() {
        if std::env::var("AC_REAL_CHROME").as_deref() != Ok("1") {
            eprintln!("skipped: set AC_REAL_CHROME=1");
            return;
        }
        let name = format!("ac-click-{}", std::process::id());
        let home = std::env::temp_dir().join(&name);
        let _ = std::fs::remove_dir_all(&home);
        let store = SessionStore::with_home(&home);
        let mut rec = SessionRecord::new(format!("chrome/{name}"), Backend::Chrome, &name);
        let opts = Options {
            session: Some(name.clone()),
            launch: LaunchConfig { headless: Some(true), ..Default::default() },
            ..Default::default()
        };
        let ctl = ChromeFactory.open(&mut rec, &store, &opts).await.expect("launch");
        // only the Chrome this test launched is stopped
        struct Kill(Vec<u32>);
        impl Drop for Kill {
            fn drop(&mut self) {
                for p in &self.0 {
                    let _ = std::process::Command::new("kill").arg(p.to_string()).status();
                }
            }
        }
        let _kill = Kill(rec.runtime.pids.iter().map(|p| *p as u32).collect());
        ctl.navigate("about:blank").await.unwrap();
        let page = ChromeController {
            cdp: CdpClient::connect(rec.runtime.endpoint.as_deref().unwrap()).await.unwrap(),
            target: name.clone(),
            realistic: None,
        };
        page.eval(r#"document.body.innerHTML = '<button id="b">Go</button> <svg width="120" height="120"><circle id="c" cx="60" cy="60" r="50"/></svg> <button id="d" aria-disabled="true">Gone</button>'; window.__log = []; for (const id of ['b', 'c', 'd']) document.getElementById(id).addEventListener('click', e => __log.push([id, e.isTrusted])); true"#).await.unwrap();
        let snap = ctl.snapshot().await.unwrap();
        let go = snap.elements.iter().find(|e| e.label.as_deref() == Some("Go")).expect("Go in the snapshot");
        let circle = page.eval("(() => { const r = document.getElementById('c').getBoundingClientRect(); return [r.left + r.width / 2, r.top + r.height / 2]; })()").await.unwrap();
        let (cx, cy) = (circle[0].as_f64().unwrap(), circle[1].as_f64().unwrap());
        let clicks = [
            ("ref", Locator::Ref(go.r#ref.clone()), "b"),
            ("css html", Locator::Css("#b".into()), "b"),
            ("label", Locator::Label("Go".into()), "b"),
            ("css svg", Locator::Css("#c".into()), "c"),
            ("point svg", Locator::Point { x: cx, y: cy }, "c"),
        ];
        let mut want = Vec::new();
        for (what, loc, id) in &clicks {
            let t = Instant::now();
            ctl.click(loc).await.unwrap_or_else(|e| panic!("{what}: {e}"));
            let ms = t.elapsed().as_millis();
            eprintln!("click {what}: {ms} ms");
            assert!(ms < 300, "click {what} took {ms} ms");
            want.push(serde_json::json!([id, true]));
        }
        let e = ctl.click(&Locator::Label("Gone".into())).await.unwrap_err().to_string();
        assert!(e.contains("target is aria-disabled"), "{e}");
        let log = page.eval("__log").await.unwrap();
        assert_eq!(log, serde_json::Value::Array(want), "each click once, trusted; none on the disabled one");
        let _ = std::fs::remove_dir_all(&home);
    }
}
