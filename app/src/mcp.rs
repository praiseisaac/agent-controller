//! MCP server (stdio, JSON-RPC 2.0) exposing the backend-agnostic `Controller`
//! verbs as tools. Each `tools/call` builds a controller via the same
//! `factory::create` path the CLI uses, so every backend (mac/ios-sim/windows/
//! firefox/chrome/safari) is drivable by an MCP client (e.g. Claude) with no
//! per-backend code here.

use crate::{factory, guidance};
use agent_controller_core::{Backend, LaunchConfig, Locator, Options, ScrollDir, SessionStore};
use anyhow::Result;
use base64::Engine;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const PROTOCOL_VERSION: &str = "2024-11-05";

pub async fn serve() -> Result<()> {
    let store = SessionStore::discover(None)?;
    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();

    while let Some(line) = stdin.next_line().await? {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        // Notifications (no id) get no response.
        let response = match method {
            "initialize" => Some(ok(
                id,
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "agent-controller",
                        "version": crate::VERSION,
                        "git": crate::GIT_DESC,
                        "build_date": crate::BUILD_DATE
                    },
                    // Operating guidance the client can show the model up front; the
                    // `guidance` tool returns per-backend detail on demand.
                    "instructions": format!(
                        "{}\n\nEach tool takes a `backend`. Call the `guidance` tool with a \
                         `backend` for that controller's specifics (foreground/takeover rules, \
                         upload method, instance targeting) before automating it.",
                        guidance::general()
                    )
                }),
            )),
            "tools/list" => Some(ok(id, json!({ "tools": tool_specs() }))),
            "tools/call" => Some(ok(id, call_tool(&store, params).await)),
            "ping" => Some(ok(id, json!({}))),
            _ if id.is_some() => Some(err(id, -32601, &format!("method not found: {method}"))),
            _ => None, // notification
        };

        if let Some(resp) = response {
            let mut s = serde_json::to_string(&resp)?;
            s.push('\n');
            stdout.write_all(s.as_bytes()).await?;
            stdout.flush().await?;
        }
    }
    Ok(())
}

fn ok(id: Option<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn err(id: Option<Value>, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// Common target-selection properties shared by every tool.
fn target_props() -> Value {
    json!({
        "backend": { "type": "string", "enum": ["mac","ios-sim","android-emu","windows","firefox","chrome","safari"],
                     "description": "Which backend to drive (windows is Windows-only; mac/ios-sim/safari are macOS-only)." },
        "session": { "type": "string", "description": "Instance name for browsers (default 'default')." },
        "udid": { "type": "string", "description": "iOS simulator UDID (ios-sim; default booted)." },
        "app": { "type": "string", "description": "App bundle id or name (mac)." },
        "pid": { "type": "integer", "description": "Bind to a specific process by pid (mac/windows), to pick one instance among several of the same app." },
        "window_size": { "type": "string", "description": "Browser window size on cold start, WIDTHxHEIGHT (e.g. 1360x800); overrides config.toml. Default 1360x800 (~1.7:1). Ignored if the browser is already running." },
        "headless": { "type": "boolean", "description": "Launch the browser headless (chrome/firefox) on cold start." }
    })
}

fn merge(base: Value, extra: Vec<(&str, Value)>) -> Value {
    let mut obj = base.as_object().cloned().unwrap_or_default();
    for (k, v) in extra {
        obj.insert(k.to_string(), v);
    }
    Value::Object(obj)
}

fn tool(name: &str, desc: &str, props: Value, required: &[&str]) -> Value {
    json!({
        "name": name,
        "description": desc,
        "inputSchema": {
            "type": "object",
            "properties": props,
            "required": required.iter().map(|s| json!(s)).collect::<Vec<_>>()
        }
    })
}

fn tool_specs() -> Vec<Value> {
    let p = target_props();
    vec![
        tool(
            "guidance",
            "Best-practice notes for driving the controllers (snapshot/ref staleness, verifying with screenshots, mac foreground/takeover rules, in-band upload vs native dialog, instance targeting by pid). Read this before automating a backend.",
            json!({ "backend": { "type": "string", "enum": ["mac","ios-sim","android-emu","windows","firefox","chrome","safari"],
                                 "description": "Optional: get this backend's specifics. Omit for all." } }),
            &[],
        ),
        tool(
            "navigate",
            "Open a target: a URL (browsers), an app/bundle-id (mac/ios-sim), an app or URL (windows, via `start`), or 'home'.",
            merge(p.clone(), vec![("target", json!({ "type": "string" }))]),
            &["backend", "target"],
        ),
        tool(
            "snapshot",
            "Return the accessibility/DOM tree with @ref ids for the current screen/page.",
            p.clone(),
            &["backend"],
        ),
        tool(
            "click",
            "Click/tap an element. Locator: @ref, \"Label text\", css:#sel, or (x,y).",
            merge(p.clone(), vec![("locator", json!({ "type": "string" }))]),
            &["backend", "locator"],
        ),
        tool(
            "type",
            "Type text into the focused element.",
            merge(p.clone(), vec![("text", json!({ "type": "string" }))]),
            &["backend", "text"],
        ),
        tool(
            "press",
            "Press a key or chord, e.g. Enter, Tab, Cmd+A.",
            merge(p.clone(), vec![("key", json!({ "type": "string" }))]),
            &["backend", "key"],
        ),
        tool(
            "scroll",
            "Scroll up/down/left/right by an amount in points.",
            merge(
                p.clone(),
                vec![
                    ("direction", json!({ "type": "string", "enum": ["up","down","left","right"] })),
                    ("amount", json!({ "type": "integer", "default": 400 })),
                ],
            ),
            &["backend", "direction"],
        ),
        tool(
            "screenshot",
            "Capture a screenshot of the target as a PNG image. Prefer this to confirm state — it shows what is in front (including native dialogs/panels the tree can't see).",
            p.clone(),
            &["backend"],
        ),
        tool(
            "upload",
            "Attach file(s) to a file <input>, in-band with no native dialog (firefox/chrome only — check capabilities.upload). Locator must address the input (@ref or css:#sel). Paths are absolute. For backends without this, drive the native picker via the mac backend with takeover.",
            merge(
                p.clone(),
                vec![
                    ("locator", json!({ "type": "string" })),
                    ("paths", json!({ "type": "array", "items": { "type": "string" }, "description": "Absolute file path(s)." })),
                ],
            ),
            &["backend", "locator", "paths"],
        ),
        tool(
            "select",
            "Choose an option of a native <select> (a picker, a theme switcher), in-band: the option is set and input/change fire, and the browser's own popup is never opened, so do not click the select first (chrome only — check capabilities.select). Locator addresses the select or its <label> (@ref from snapshot, or css:#sel). `choice` is the option's value or its visible label; an unknown one fails listing the options.",
            merge(
                p.clone(),
                vec![
                    ("locator", json!({ "type": "string" })),
                    ("choice", json!({ "type": "string", "description": "The option's value or visible label." })),
                ],
            ),
            &["backend", "locator", "choice"],
        ),
    ]
}

fn text_result(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn error_result(text: String) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": true })
}

async fn call_tool(store: &SessionStore, params: Value) -> Value {
    let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(json!({}));
    match run_tool(store, name, &args).await {
        Ok(v) => v,
        Err(e) => error_result(format!("{e:#}")),
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

/// The launch-config layer contributed by a tool call's arguments.
fn launch_overrides(args: &Value) -> Result<LaunchConfig> {
    let mut l = LaunchConfig::default();
    if let Some(s) = str_arg(args, "window_size") {
        let (w, h) = LaunchConfig::parse_size(s)?;
        l.width = Some(w);
        l.height = Some(h);
    }
    if let Some(h) = args.get("headless").and_then(|v| v.as_bool()) {
        l.headless = Some(h);
    }
    Ok(l)
}

async fn run_tool(store: &SessionStore, name: &str, args: &Value) -> Result<Value> {
    // Informational tool — no controller needed.
    if name == "guidance" {
        let text = match str_arg(args, "backend") {
            Some(b) => format!("{}\n\n{}", guidance::general(), guidance::for_backend(b.parse()?)),
            None => guidance::all(),
        };
        return Ok(text_result(text));
    }

    let backend: Backend = str_arg(args, "backend").unwrap_or("ios-sim").parse()?;
    let opts = Options {
        udid: str_arg(args, "udid").map(str::to_string),
        app: str_arg(args, "app").map(str::to_string),
        session: str_arg(args, "session").map(str::to_string),
        pid: args.get("pid").and_then(|v| v.as_i64()).map(|n| n as i32),
        takeover: args.get("takeover").and_then(|v| v.as_bool()).unwrap_or(false),
        launch: launch_overrides(args)?,
    };
    // a bad locator fails here, before any backend is created or started
    if let Some(l) = str_arg(args, "locator") {
        Locator::parse(l)?;
    }
    let (ctrl, _id) = factory::create(store, backend, opts).await?;

    Ok(match name {
        "navigate" => {
            let target = str_arg(args, "target").unwrap_or_default();
            ctrl.navigate(target).await?;
            text_result(format!("opened {target}"))
        }
        "snapshot" => {
            let snap = ctrl.snapshot().await?;
            text_result(snap.render())
        }
        "click" => {
            let loc = Locator::parse(str_arg(args, "locator").unwrap_or_default())?;
            ctrl.click(&loc).await?;
            text_result("clicked".into())
        }
        "type" => {
            let t = str_arg(args, "text").unwrap_or_default();
            ctrl.type_text(t).await?;
            text_result(format!("typed {} chars", t.chars().count()))
        }
        "press" => {
            let k = str_arg(args, "key").unwrap_or_default();
            ctrl.press(k).await?;
            text_result(format!("pressed {k}"))
        }
        "scroll" => {
            let dir: ScrollDir = str_arg(args, "direction").unwrap_or("down").parse()?;
            let amount = args.get("amount").and_then(|v| v.as_i64()).unwrap_or(400) as i32;
            ctrl.scroll(dir, amount).await?;
            text_result("scrolled".into())
        }
        "screenshot" => {
            let img = ctrl.screenshot().await?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&img.data);
            json!({ "content": [{ "type": "image", "data": b64, "mimeType": "image/png" }] })
        }
        "upload" => {
            let loc = Locator::parse(str_arg(args, "locator").unwrap_or_default())?;
            let paths: Vec<String> = args
                .get("paths")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|p| p.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            ctrl.set_files(&loc, &paths).await?;
            text_result(format!("uploaded {} file(s)", paths.len()))
        }
        "select" => {
            let loc = Locator::parse(str_arg(args, "locator").unwrap_or_default())?;
            let chosen = ctrl
                .select_option(&loc, str_arg(args, "choice").unwrap_or_default())
                .await?;
            text_result(format!("selected {chosen}"))
        }
        other => return Err(anyhow::anyhow!("unknown tool: {other}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_bad_ref_fails_before_any_backend_is_created() {
        // the store is never touched: the call fails before factory::create
        let store = SessionStore::discover(Some(std::env::temp_dir().join("ac-mcp-ref-test"))).unwrap();
        for (tool, locator) in [("click", "@x\"]'); alert(1); ('"), ("select", "@e`1"), ("upload", "@e 1")] {
            let args = json!({ "backend": "chrome", "session": "never-started", "locator": locator, "choice": "x", "paths": ["/f"] });
            let e = run_tool(&store, tool, &args).await.unwrap_err().to_string();
            assert!(e.starts_with("not an @ref"), "{tool}: {e}");
        }
        let src = include_str!("mcp.rs");
        let check = src.find("        Locator::parse(l)?;").unwrap();
        let create = src.find("factory::create(store, backend, opts)").unwrap();
        assert!(check < create);
    }
}
