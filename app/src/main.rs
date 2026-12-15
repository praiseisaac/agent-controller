//! `agent-controller` CLI. Backend-agnostic surface over `Box<dyn Controller>`,
//! with per-item persistent sessions. Every backend plugs in via the factory
//! registry; the CLI is the only interface (agents drive it via a shell).

mod factory;
mod guidance;

use agent_controller_core::{now, Backend, ConfigFile, LaunchConfig, Locator, ScrollDir, SessionStore};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

const LONG_ABOUT: &str = "Drive apps/devices for agents.

One CLI over every backend (mac, ios-sim, android-emu, windows, firefox, chrome, \
safari). Pick one with --backend and keep state across calls with --session (browsers), \
--udid (simulators/devices) or --app/--pid (desktop apps).";

const AFTER_HELP: &str = "How to work:
  1. Open a target:   agent-controller --backend chrome --session work navigate https://example.com
  2. Snapshot:        agent-controller --backend chrome --session work snapshot
     Each control gets an @ref (e.g. @e12).
  3. Act:             click @e12 | type \"text\" | press Enter | scroll down | upload @e5 /abs/file
  4. Snapshot again:  @refs go stale once the UI changes; re-snapshot before the next action,
     and take a `screenshot` to confirm what is actually in front.

Run `agent-controller guidance <backend>` for each backend's specifics (foreground/takeover
rules, upload method, instance targeting) before automating it; `guidance` alone prints all.
Add --json to any verb for machine-readable output; errors print {\"ok\":false,\"error\":…}
on stdout and exit 1. `<verb> --help` for each verb's arguments.";

#[derive(Parser)]
#[command(
    name = "agent-controller",
    about = "Drive apps/devices for agents",
    long_about = LONG_ABOUT,
    after_help = AFTER_HELP
)]
struct Cli {
    /// Backend to use.
    #[arg(long, default_value = "ios-sim", global = true)]
    backend: String,

    /// iOS Simulator UDID (defaults to the single booted sim).
    #[arg(long, global = true)]
    udid: Option<String>,

    /// mac app bundle id / name.
    #[arg(long, global = true)]
    app: Option<String>,

    /// Instance name for multi-instance backends (browsers).
    #[arg(long, global = true)]
    session: Option<String>,

    /// Bind to a specific OS process by pid (desktop backends: mac, windows),
    /// to pick one instance among several of the same app.
    #[arg(long, global = true)]
    pid: Option<i32>,

    /// Session store home (overrides discovery).
    #[arg(long, global = true)]
    home: Option<PathBuf>,

    /// Use the global cursor / focus-stealing input path (mac) for UI that
    /// ignores targeted events. Default is non-interruptive (CGEventPostToPid).
    #[arg(long, global = true)]
    takeover: bool,

    /// Browser window size on cold start, WIDTHxHEIGHT (e.g. 1360x800).
    /// Overrides config.toml / env. Default 1360x800 (~1.7:1).
    #[arg(long, global = true, value_name = "WxH")]
    window_size: Option<String>,

    /// Browser window position on cold start, X,Y (chrome/safari).
    #[arg(long, global = true, value_name = "X,Y")]
    window_position: Option<String>,

    /// Launch the browser headless (chrome/firefox).
    #[arg(long, global = true)]
    headless: bool,

    /// Emit structured JSON instead of human text.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Open a target: a URL, a bundle id to launch, or `home`.
    #[command(visible_alias = "navigate")]
    Use { target: String },
    /// Print the accessibility tree with @refs.
    Snapshot,
    /// Click/tap an element: @ref, "Label", or (x,y).
    Click { locator: String },
    /// Type text into the focused element.
    Type { text: String },
    /// Press a named key or hardware button (Enter, Home, Lock, ...).
    Press { key: String },
    /// Scroll/swipe: up|down|left|right [amount-in-points].
    Scroll {
        direction: String,
        #[arg(default_value_t = 400)]
        amount: i32,
    },
    /// Capture a screenshot (defaults into the session's screenshots/ dir).
    Screenshot { path: Option<String> },
    /// Invoke a native menu by path, e.g. "Format>Font>Bold" (mac).
    Menu { path: String },
    /// Attach file(s) to a file input (browsers): upload <locator> <path>...
    Upload {
        locator: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Show the bound target and its capabilities.
    Status,
    /// List displays with bounds + backing scale (for pixel↔point mapping).
    Displays,
    /// Check macOS permissions and guide through granting them.
    Doctor,
    /// Print best-practice notes for driving a backend (all backends if omitted).
    Guidance { backend: Option<String> },
    /// List all sessions.
    Sessions,
    /// Manage sessions.
    #[command(subcommand)]
    Session(SessionCmd),
    /// Show or initialise the user config (browser launch settings).
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Internal: run the firefox BiDi daemon (not for direct use).
    #[command(name = "__firefox-daemon", hide = true)]
    FirefoxDaemon {
        #[arg(long)]
        session: String,
        #[arg(long)]
        profile: PathBuf,
        #[arg(long)]
        addr: String,
        /// Resolved launch config as JSON (from the spawning CLI).
        #[arg(long)]
        launch: Option<String>,
    },
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print the config file path and the effective launch settings per browser
    /// (file → env → flags).
    Show,
    /// Write a commented config.toml template (refuses to overwrite without --force).
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Print the config file path.
    Path,
}

#[derive(Subcommand)]
enum SessionCmd {
    /// Show a session record.
    Show { id: String },
    /// Remove a session (record + artifacts).
    Rm {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// Print a session's directory.
    Path { id: String },
    /// Drop sessions whose processes are gone or older than --max-age days.
    Prune {
        #[arg(long)]
        max_age_days: Option<u64>,
    },
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let json = cli.json;
    if let Err(e) = run(cli).await {
        if json {
            println!("{}", serde_json::json!({"ok": false, "error": format!("{e:#}")}));
        } else {
            eprintln!("error: {e:#}");
        }
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    let store = SessionStore::discover(cli.home.clone())?;

    // These commands don't need a controller.
    match &cli.command {
        Command::Sessions => return list_sessions(&store, cli.json),
        Command::Session(sub) => return session_cmd(&store, sub, cli.json),
        Command::Config(sub) => return config_cmd(&store, sub, &cli),
        #[cfg(target_os = "macos")]
        Command::Displays => {
            let displays = agent_controller_mac::displays();
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&displays)?);
            } else {
                for d in displays {
                    println!(
                        "display {}{}  origin=({:.0},{:.0}) size={:.0}x{:.0} pts  scale={}x",
                        d.id,
                        if d.main { " (main)" } else { "" },
                        d.x,
                        d.y,
                        d.width,
                        d.height,
                        d.scale
                    );
                }
            }
            return Ok(());
        }
        #[cfg(not(target_os = "macos"))]
        Command::Displays => return Err(anyhow::anyhow!("`displays` is macOS-only")),
        Command::Doctor => return doctor(cli.json).await,
        Command::Guidance { backend } => return print_guidance(backend.as_deref(), cli.json),
        Command::FirefoxDaemon {
            session,
            profile,
            addr,
            launch,
        } => {
            let launch: LaunchConfig = match launch {
                Some(j) => serde_json::from_str(j)?,
                None => LaunchConfig::default(),
            };
            return agent_controller_firefox::run_daemon(
                session.clone(),
                profile.clone(),
                addr.clone(),
                launch,
            )
            .await;
        }
        _ => {}
    }

    let backend: Backend = cli.backend.parse()?;
    let opts = agent_controller_core::Options {
        udid: cli.udid.clone(),
        app: cli.app.clone(),
        session: cli.session.clone(),
        pid: cli.pid,
        takeover: cli.takeover,
        launch: launch_overrides(&cli)?,
    };
    let (ctrl, id) = factory::create(&store, backend, opts).await?;

    match cli.command {
        Command::Use { target } => {
            ctrl.navigate(&target).await?;
            ok_with(cli.json, &format!("opened {target}"), serde_json::json!({"session": id, "target": target}));
        }
        Command::Snapshot => {
            let snap = ctrl.snapshot().await?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&snap)?);
            } else {
                print!("{}", snap.render());
            }
        }
        Command::Click { locator } => {
            let loc = Locator::parse(&locator);
            ctrl.click(&loc).await?;
            ok_with(cli.json, &format!("clicked {locator}"), serde_json::json!({"session": id, "locator": locator}));
        }
        Command::Type { text } => {
            ctrl.type_text(&text).await?;
            let chars = text.chars().count();
            ok_with(cli.json, &format!("typed {chars} chars"), serde_json::json!({"session": id, "chars": chars}));
        }
        Command::Press { key } => {
            ctrl.press(&key).await?;
            ok_with(cli.json, &format!("pressed {key}"), serde_json::json!({"session": id, "key": key}));
        }
        Command::Scroll { direction, amount } => {
            let dir: ScrollDir = direction.parse()?;
            ctrl.scroll(dir, amount).await?;
            ok_with(cli.json, &format!("scrolled {direction} {amount}"), serde_json::json!({"session": id, "direction": direction, "amount": amount}));
        }
        Command::Screenshot { path } => {
            let img = ctrl.screenshot().await?;
            let out = match path {
                Some(p) => PathBuf::from(p),
                None => store
                    .paths(&id)?
                    .screenshots
                    .join(format!("{}.{}", now_millis(), img.format)),
            };
            std::fs::write(&out, &img.data)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({"ok": true, "session": id, "path": out, "format": img.format, "bytes": img.data.len()})
                );
            } else {
                println!(
                    "wrote {} ({} bytes, {})",
                    out.display(),
                    img.data.len(),
                    img.format
                );
            }
        }
        Command::Menu { path } => {
            ctrl.menu(&path).await?;
            ok_with(cli.json, &format!("invoked menu {path}"), serde_json::json!({"session": id, "path": path}));
        }
        Command::Upload { locator, paths } => {
            let loc = Locator::parse(&locator);
            // Resolve to absolute paths the browser process can read (canonicalize
            // also verifies each file exists before we hand it to the backend).
            let abs: Vec<String> = paths
                .iter()
                .map(|p| {
                    std::fs::canonicalize(p)
                        .map(|c| c.to_string_lossy().into_owned())
                        .map_err(|e| anyhow::anyhow!("{p}: {e}"))
                })
                .collect::<Result<_>>()?;
            ctrl.set_files(&loc, &abs).await?;
            ok_with(cli.json, &format!("uploaded {} file(s) to {locator}", abs.len()), serde_json::json!({"session": id, "locator": locator, "paths": abs}));
        }
        Command::Status => {
            let caps = ctrl.capabilities();
            let backend = ctrl.backend();
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({"ok": true, "backend": backend.as_str(), "session": id, "target": ctrl.target(), "capabilities": caps})
                );
            } else {
                println!(
                    "backend: {}\nsession: {}\ntarget: {}\ncapabilities: {:?}",
                    backend.as_str(),
                    id,
                    ctrl.target(),
                    caps
                );
            }
        }
        Command::Sessions
        | Command::Session(_)
        | Command::Config(_)
        | Command::Displays
        | Command::Doctor
        | Command::Guidance { .. }
        | Command::FirefoxDaemon { .. } => {
            unreachable!("handled above")
        }
    }
    Ok(())
}

/// The launch-config layer contributed by this invocation's flags.
fn launch_overrides(cli: &Cli) -> Result<LaunchConfig> {
    let mut l = LaunchConfig::default();
    if let Some(s) = &cli.window_size {
        let (w, h) = LaunchConfig::parse_size(s)?;
        l.width = Some(w);
        l.height = Some(h);
    }
    if let Some(s) = &cli.window_position {
        let (x, y) = LaunchConfig::parse_position(s)?;
        l.x = Some(x);
        l.y = Some(y);
    }
    if cli.headless {
        l.headless = Some(true);
    }
    Ok(l)
}

fn config_cmd(store: &SessionStore, sub: &ConfigCmd, cli: &Cli) -> Result<()> {
    let path = ConfigFile::path(store.home());
    match sub {
        ConfigCmd::Path => println!("{}", path.display()),
        ConfigCmd::Init { force } => {
            if path.exists() && !force {
                return Err(anyhow::anyhow!(
                    "{} already exists (use --force to overwrite)",
                    path.display()
                ));
            }
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, ConfigFile::template())?;
            ok(cli.json, &format!("wrote {}", path.display()));
        }
        ConfigCmd::Show => {
            // Validate the file up front so a typo is reported, not masked.
            ConfigFile::load(store.home())?;
            let overrides = launch_overrides(cli)?;
            let browsers = [Backend::Chrome, Backend::Firefox, Backend::Safari];
            if cli.json {
                let mut effective = serde_json::Map::new();
                for b in browsers {
                    let l = LaunchConfig::resolve(store.home(), b, &overrides)?;
                    let (w, h) = l.window_size();
                    let mut v = serde_json::to_value(&l)?;
                    v["effective_width"] = serde_json::json!(w);
                    v["effective_height"] = serde_json::json!(h);
                    effective.insert(b.as_str().to_string(), v);
                }
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "path": path,
                        "exists": path.exists(),
                        "launch": effective,
                    }))?
                );
                return Ok(());
            }
            println!(
                "config: {} ({})",
                path.display(),
                if path.exists() { "present" } else { "absent — using defaults; `config init` to create" }
            );
            println!("effective launch settings (file → env → flags):");
            for b in browsers {
                let l = LaunchConfig::resolve(store.home(), b, &overrides)?;
                let (w, h) = l.window_size();
                let pos = l
                    .window_position()
                    .map(|(x, y)| format!("  position={x},{y}"))
                    .unwrap_or_default();
                let args = if l.args.is_empty() {
                    String::new()
                } else {
                    format!("  args={:?}", l.args)
                };
                println!(
                    "  {:<8} window={w}x{h} ({:.2}:1){pos}  headless={}{args}",
                    b.as_str(),
                    w as f64 / h as f64,
                    l.is_headless()
                );
            }
        }
    }
    Ok(())
}

fn list_sessions(store: &SessionStore, json: bool) -> Result<()> {
    let sessions = store.list()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&sessions)?);
        return Ok(());
    }
    if sessions.is_empty() {
        println!("no sessions (store: {})", store.home().display());
        return Ok(());
    }
    println!("{:<32} {:<8} {:<24} ago", "SESSION", "ALIVE", "TARGET");
    let t = now();
    for s in sessions {
        println!(
            "{:<32} {:<8} {:<24} {}s",
            s.id,
            s.runtime.alive,
            truncate(&s.target, 24),
            t.saturating_sub(s.last_used_at)
        );
    }
    Ok(())
}

fn session_cmd(store: &SessionStore, sub: &SessionCmd, json: bool) -> Result<()> {
    match sub {
        SessionCmd::Show { id } => match store.load(id)? {
            Some(rec) => println!("{}", serde_json::to_string_pretty(&rec)?),
            None => return Err(anyhow::anyhow!("no such session: {id}")),
        },
        SessionCmd::Path { id } => {
            println!("{}", store.paths(id)?.dir.display());
        }
        SessionCmd::Rm { id, force } => {
            if !force && store.load(id)?.is_none() {
                return Err(anyhow::anyhow!("no such session: {id}"));
            }
            store.remove(id)?;
            ok(json, &format!("removed {id}"));
        }
        SessionCmd::Prune { max_age_days } => {
            let t = now();
            let mut removed = 0;
            for s in store.list()? {
                let stale = !s.runtime.alive
                    || max_age_days
                        .map(|d| t.saturating_sub(s.last_used_at) > d * 86_400)
                        .unwrap_or(false);
                if stale {
                    store.remove(&s.id)?;
                    removed += 1;
                }
            }
            ok(json, &format!("pruned {removed} session(s)"));
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
async fn doctor(json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "ok": true,
                "ready": true,
                "message": "macOS-only permission checks; nothing to verify on this platform"
            })
        );
        return Ok(());
    }
    println!("doctor: macOS-only permission checks; nothing to verify on this platform.");
    println!("Browser backends (firefox/chrome) and android-emu need their tools on PATH.");
    Ok(())
}

#[cfg(target_os = "macos")]
async fn doctor(json: bool) -> Result<()> {
    use agent_controller_mac::setup;
    let ax = setup::ax_trusted();
    let screen = setup::screen_recording_ok();
    // Safari probe briefly opens/closes a Safari window if Remote Automation is on.
    let (safaridriver, remote_automation) =
        agent_controller_safari::remote_automation_status().await;

    if json {
        println!(
            "{}",
            serde_json::json!({
                "accessibility": ax,
                "screen_recording": screen,
                "safaridriver": safaridriver,
                "safari_remote_automation": remote_automation,
                "ok": true,
                "ready": ax && screen,
            })
        );
        return Ok(());
    }

    let mark = |b: bool| if b { "granted ✓" } else { "NOT granted ✗" };
    println!("agent-controller doctor — macOS permissions\n");
    println!("  Accessibility (mac)          : {}", mark(ax));
    println!("  Screen Recording (mac)       : {}", mark(screen));
    println!(
        "  Safari Remote Automation     : {}",
        if !safaridriver {
            "safaridriver not found"
        } else if remote_automation {
            "enabled ✓"
        } else {
            "NOT enabled ✗"
        }
    );
    println!();

    if !ax {
        println!("• Accessibility (required to read the UI tree and send input)");
        println!("  Triggering the system prompt and opening the settings pane…");
        setup::ax_request();
        open_settings("Privacy_Accessibility");
        println!("  Enable your terminal app (e.g. iTerm) there, then re-run `agent-controller doctor`.\n");
    }
    if !screen {
        println!("• Screen Recording (required for mac screenshots)");
        println!("  Triggering the prompt and opening the settings pane…");
        setup::screen_recording_request();
        open_settings("Privacy_ScreenCapture");
        println!("  Enable your terminal app there, then re-run `agent-controller doctor`.\n");
    }
    if safaridriver && !remote_automation {
        println!("• Safari Remote Automation (required for the safari backend)");
        println!("  Run: safaridriver --enable   (authenticate when prompted)");
        println!("  or Safari ▸ Settings ▸ Advanced ▸ \"Show features for web developers\",");
        println!("  then Develop ▸ Allow Remote Automation. Re-run `agent-controller doctor`.\n");
    }

    if ax && screen && (!safaridriver || remote_automation) {
        println!("All set.");
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn open_settings(anchor: &str) {
    let url = format!("x-apple.systempreferences:com.apple.preference.security?{anchor}");
    let _ = std::process::Command::new("open").arg(url).status();
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        format!("{}…", &s[..n.saturating_sub(1)])
    }
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn ok(json: bool, msg: &str) {
    ok_with(json, msg, serde_json::json!({}));
}

/// Success output: `msg` as text, or `{"ok":true,"message":msg,...extra}` under `--json`.
fn ok_with(json: bool, msg: &str, extra: serde_json::Value) {
    if json {
        let mut v = serde_json::json!({"ok": true, "message": msg});
        if let (Some(obj), serde_json::Value::Object(extra)) = (v.as_object_mut(), extra) {
            obj.extend(extra);
        }
        println!("{v}");
    } else {
        println!("{msg}");
    }
}

/// `guidance [backend]`: general advice plus one backend's notes, or all of them.
fn print_guidance(backend: Option<&str>, json: bool) -> Result<()> {
    let (name, text) = match backend {
        Some(b) => {
            let b: Backend = b.parse()?;
            (
                Some(b.as_str()),
                format!("{}\n\n{}", guidance::general(), guidance::for_backend(b)),
            )
        }
        None => (None, guidance::all()),
    };
    if json {
        println!(
            "{}",
            serde_json::json!({"ok": true, "backend": name, "text": text})
        );
    } else {
        println!("{text}");
    }
    Ok(())
}
