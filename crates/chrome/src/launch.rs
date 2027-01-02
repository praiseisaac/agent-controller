//! Launch Chrome with CDP enabled and discover a page target's WebSocket URL.

use agent_controller_core::{anyhow, LaunchConfig, Result};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[cfg(target_os = "macos")]
const DEFAULT_CHROME_PATHS: &[&str] = &[
    "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    "/Applications/Chromium.app/Contents/MacOS/Chromium",
    "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
];

#[cfg(target_os = "windows")]
const DEFAULT_CHROME_PATHS: &[&str] = &[
    "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe",
    "C:\\Program Files (x86)\\Google\\Chrome\\Application\\chrome.exe",
];

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const DEFAULT_CHROME_PATHS: &[&str] = &[
    "/usr/bin/google-chrome",
    "/usr/bin/chromium",
    "/usr/bin/chromium-browser",
];

/// Spawn detached so the browser's helper processes don't keep the launching
/// CLI's process group/pipe alive, and so the browser survives the CLI exiting.
fn spawn_detached(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    cmd.spawn()
}

pub fn find_chrome() -> Option<String> {
    if let Ok(p) = std::env::var("CHROME_BIN") {
        if std::path::Path::new(&p).exists() {
            return Some(p);
        }
    }
    DEFAULT_CHROME_PATHS
        .iter()
        .find(|p| std::path::Path::new(p).exists())
        .map(|p| p.to_string())
}

/// The Chrome command line (after the binary) for a session on `port` using
/// `profile_dir`, per `launch`. Each flag is its own argv entry: nothing here
/// goes through a shell. With a default `launch` this is the argv agent-controller
/// has always used.
pub fn chrome_args(
    port: u16,
    profile_dir: &Path,
    launch: &LaunchConfig,
    profile_directory: Option<&str>,
) -> Vec<String> {
    let (w, h) = launch.window_size();
    let mut args = vec![
        format!("--remote-debugging-port={port}"),
        format!("--user-data-dir={}", profile_dir.display()),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
        format!("--remote-allow-origins={}", launch.remote_allow_origins_value()),
        format!("--window-size={w},{h}"),
    ];
    if let Some((x, y)) = launch.window_position() {
        args.push(format!("--window-position={x},{y}"));
    }
    if launch.is_headless() {
        args.push("--headless=new".to_string());
    }
    if launch.disables_extensions() {
        args.push("--disable-extensions".to_string());
    }
    if launch.disables_sync() {
        args.push("--disable-sync".to_string());
    }
    if let Some(p) = profile_directory {
        args.push(format!("--profile-directory={p}"));
    }
    args.extend(launch.args.iter().cloned());
    args.push("about:blank".to_string());
    args
}

/// Ready the profile folder Chrome will use. The default (per-session) folder
/// is created quietly as before. A caller-chosen folder (`user_data_dir`) must
/// be a directory or creatable, and must not be held by a running Chrome:
/// Chrome would hand the launch to that instance and exit, and the CDP port
/// would never come up.
pub fn prepare_profile_dir(dir: &Path, chosen: bool) -> Result<()> {
    prepare_profile_dir_with(dir, chosen, lock_holder)
}

fn prepare_profile_dir_with(
    dir: &Path,
    chosen: bool,
    holder: impl Fn(u32) -> LockHolder,
) -> Result<()> {
    if !chosen {
        std::fs::create_dir_all(dir).ok();
        return Ok(());
    }
    LaunchConfig::check_user_data_dir(dir)?;
    if let Some(default) = default_chrome_data_dir(dir) {
        return Err(anyhow!(
            "{} is (inside) Chrome's own default data folder {}; agent-controller won't \
             launch it: Chrome ignores the debugging port there, and it is a person's \
             everyday profile. Use a separate folder for automation.",
            dir.display(),
            default.display()
        ));
    }
    std::fs::create_dir_all(dir).map_err(|e| {
        anyhow!(
            "cannot create Chrome profile folder {} (user_data_dir): {e}",
            dir.display()
        )
    })?;
    if let Some(pid) = profile_held_with(dir, holder) {
        return Err(held_error(dir, pid));
    }
    Ok(())
}

/// The "profile in use" error: names the lock, and how to clear a stale one.
fn held_error(dir: &Path, pid: u32) -> anyhow::Error {
    let lock = if cfg!(windows) {
        dir.join("lockfile")
    } else {
        dir.join("SingletonLock")
    };
    let who = if pid == 0 {
        "a process agent-controller can't identify".to_string()
    } else {
        format!("pid {pid}")
    };
    anyhow!(
        "Chrome profile folder {} is in use by a running Chrome ({who}, per {}). \
         Quit that Chrome or choose another folder. If {who} is not Chrome, the lock \
         is stale and {} can be removed.",
        dir.display(),
        lock.display(),
        lock.display()
    )
}

/// Chrome's own default data folders on this platform (stable, Beta, Dev,
/// Canary, Chromium), given the home folder and, on Windows, `%LOCALAPPDATA%`.
fn default_chrome_data_dirs(home: Option<&Path>, local_app_data: Option<&Path>) -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(target_os = "macos")]
    if let Some(h) = home {
        let base = h.join("Library/Application Support");
        for d in [
            "Google/Chrome",
            "Google/Chrome Beta",
            "Google/Chrome Dev",
            "Google/Chrome Canary",
            "Google/Chrome for Testing",
            "Chromium",
        ] {
            out.push(base.join(d));
        }
    }
    #[cfg(target_os = "windows")]
    if let Some(l) = local_app_data {
        for d in [
            "Google\\Chrome\\User Data",
            "Google\\Chrome Beta\\User Data",
            "Google\\Chrome Dev\\User Data",
            "Google\\Chrome SxS\\User Data",
            "Chromium\\User Data",
        ] {
            out.push(l.join(d));
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    if let Some(h) = home {
        let base = h.join(".config");
        for d in [
            "google-chrome",
            "google-chrome-beta",
            "google-chrome-unstable",
            "chromium",
        ] {
            out.push(base.join(d));
        }
    }
    let _ = (home, local_app_data);
    out
}

/// Normalise a path for comparison: resolve symlinks where it exists, drop
/// `.` parts, and fold case where the file system usually ignores it.
fn comparable(p: &Path) -> PathBuf {
    let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.components().collect());
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        PathBuf::from(p.to_string_lossy().to_lowercase())
    } else {
        p
    }
}

/// The default Chrome data folder `dir` is, or is inside, if any.
fn default_chrome_data_dir_in(dir: &Path, defaults: &[PathBuf]) -> Option<PathBuf> {
    let d = comparable(dir);
    defaults
        .iter()
        .find(|def| d.starts_with(comparable(def)))
        .cloned()
}

fn default_chrome_data_dir(dir: &Path) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    default_chrome_data_dir_in(dir, &default_chrome_data_dirs(home.as_deref(), local.as_deref()))
}

/// Launch Chrome with `--remote-debugging-port` and the session's profile
/// (`launch.user_data_dir` when set, else `default_profile`, the isolated
/// per-session one), sized per `launch`, then wait until the CDP HTTP
/// endpoint is up. Left running after this process exits. Returns the
/// browser pid and, when a caller-chosen profile was edited, a notice for the
/// caller.
pub async fn launch(
    port: u16,
    default_profile: PathBuf,
    launch: &LaunchConfig,
) -> Result<(Option<u32>, Option<String>)> {
    let bin = find_chrome()
        .ok_or_else(|| anyhow!("Chrome not found. Set $CHROME_BIN or install Google Chrome."))?;
    let (profile_dir, chosen) = match &launch.user_data_dir {
        Some(d) => (d.clone(), true),
        None => (default_profile, false),
    };
    prepare_profile_dir(&profile_dir, chosen)?;
    let given = profile_directory_arg(&launch.args);
    let profile_name = match &given {
        Some(p) => p.clone(),
        None => last_used_profile(&profile_dir),
    };
    let notice = apply_download_restriction(
        &profile_dir,
        &profile_name,
        launch.denies_downloads(),
        chosen,
    )?;
    // When denying without a --profile-directory of the caller's, name the
    // profile that was edited, so Chrome opens exactly that one.
    let pin = (launch.denies_downloads() && given.is_none()).then_some(profile_name.as_str());

    let mut cmd = Command::new(&bin);
    cmd.args(chrome_args(port, &profile_dir, launch, pin))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let child = spawn_detached(&mut cmd).map_err(|e| anyhow!("spawning Chrome: {e}"))?;
    let pid = child.id();
    // Detach: don't wait, don't kill — Chrome persists across CLI invocations.
    drop(child);

    for _ in 0..100 {
        if reqwest::get(format!("http://127.0.0.1:{port}/json/version"))
            .await
            .is_ok()
        {
            return Ok((Some(pid), notice));
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    Err(anyhow!("Chrome CDP endpoint did not come up on port {port}"))
}

/// Chrome's profile pref that blocks downloads; `3` blocks every download.
/// Read from the profile's `Default/Preferences` when the browser starts.
pub const DOWNLOAD_RESTRICTIONS_PREF: &str = "download_restrictions";
const BLOCK_ALL_DOWNLOADS: i64 = 3;
/// Left in the profile folder while agent-controller holds
/// `download_restrictions`; records the value it replaced.
pub const DOWNLOAD_MARKER: &str = ".agent-controller-download-restrictions";

/// The `--profile-directory` a caller passed through `args`, if any
/// (`--profile-directory=X` or `--profile-directory X`; the last one wins, as
/// in Chrome).
pub fn profile_directory_arg(args: &[String]) -> Option<String> {
    let mut found = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if let Some(v) = a.strip_prefix("--profile-directory=") {
            found = Some(v.to_string());
        } else if a == "--profile-directory" {
            if let Some(v) = it.next() {
                found = Some(v.clone());
            }
        }
    }
    found
}

/// The profile Chrome opens in `profile_dir` when none is named: the
/// `profile.last_used` in its `Local State`, else `Default`.
pub fn last_used_profile(profile_dir: &Path) -> String {
    std::fs::read_to_string(profile_dir.join("Local State"))
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .and_then(|v| {
            v.pointer("/profile/last_used")
                .and_then(|p| p.as_str())
                .map(str::to_string)
        })
        .filter(|p| !p.trim().is_empty())
        .unwrap_or_else(|| "Default".to_string())
}

/// A profile name is one folder inside the data folder: no separators, no
/// `..`, not empty.
fn check_profile_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return Err(anyhow!(
            "Chrome profile name {name:?} is not a folder name; not changing its download setting"
        ));
    }
    Ok(())
}

/// Make the profile refuse (or stop refusing) downloads before Chrome starts.
///
/// CDP's `Browser.setDownloadBehavior` lasts only while the connection that
/// set it is open, and agent-controller connects afresh for each command, so
/// on its own it leaves the browser downloading between commands. The
/// `download_restrictions` pref holds for the browser's whole life.
///
/// `deny`: set the pref to block all, remembering the old value in
/// [`DOWNLOAD_MARKER`]. Not `deny`: if a marker is present, put the old value
/// back and remove the marker; otherwise touch nothing (the default path
/// writes no files).
///
/// Since the profile may be a person's real one (`chosen`):
/// - never edits a profile a live Chrome holds ([`profile_held`]);
/// - edits the JSON text in place, so everything else in the file stays
///   byte-for-byte, and replaces the file atomically (temp file + rename);
/// - on a `chosen` profile, a missing or unparsable `Preferences` is an
///   error rather than a file invented for it.
///
/// Returns a one-line notice to show when a `chosen` profile was changed.
pub fn apply_download_restriction(
    profile_dir: &Path,
    profile_name: &str,
    deny: bool,
    chosen: bool,
) -> Result<Option<String>> {
    apply_download_restriction_with(profile_dir, profile_name, deny, chosen, lock_holder)
}

fn apply_download_restriction_with(
    profile_dir: &Path,
    profile_name: &str,
    deny: bool,
    chosen: bool,
    holder: impl Fn(u32) -> LockHolder,
) -> Result<Option<String>> {
    let marker = profile_dir.join(DOWNLOAD_MARKER);
    if !deny && !marker.exists() {
        return Ok(None);
    }
    let recorded: Option<serde_json::Value> = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok());
    // Restoring goes back to the profile that was edited; denying edits the
    // one Chrome will open.
    let profile_name = if deny {
        profile_name.to_string()
    } else {
        recorded
            .as_ref()
            .and_then(|v| v.get("profile").and_then(|p| p.as_str()).map(str::to_string))
            .unwrap_or_else(|| "Default".to_string())
    };
    check_profile_name(&profile_name)?;
    let prefs_path = profile_dir.join(&profile_name).join("Preferences");
    if let Some(pid) = profile_held_with(profile_dir, holder) {
        return Err(held_error(profile_dir, pid));
    }
    let text = match std::fs::read_to_string(&prefs_path) {
        Ok(t) => t,
        // Restoring, but the preferences are gone (e.g. the profile was
        // reset): nothing to restore. Drop the marker so it can't wedge
        // later launches.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !deny => {
            std::fs::remove_file(&marker).ok();
            return Ok(None);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && !chosen => "{}".to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(anyhow!(
                "--deny-downloads: {} has no {profile_name}/Preferences, so its download \
                 setting can't be changed safely. Start this profile once without \
                 --deny-downloads (or with Chrome) so it creates one, then retry.",
                profile_dir.display()
            ))
        }
        Err(e) => return Err(anyhow!("reading Chrome preferences {}: {e}", prefs_path.display())),
    };
    match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(v) if v.is_object() => {}
        // Restoring into a damaged file: leave it alone (Chrome repairs or
        // resets it) and let the launch go on, saying why.
        _ if !deny => {
            return Ok(Some(format!(
                "warning: could not restore the download setting agent-controller changed: \
                 {} is not valid JSON, so it was left alone. Downloads may still be blocked \
                 in this profile. Delete {} to stop this warning.",
                prefs_path.display(),
                marker.display()
            )))
        }
        _ => {
            return Err(anyhow!(
                "Chrome preferences {} is not a JSON object; not changing it",
                prefs_path.display()
            ))
        }
    }
    let current = top_level_value(&text, DOWNLOAD_RESTRICTIONS_PREF).map(str::to_string);
    let (updated, notice) = if deny {
        if !marker.exists() {
            let previous = current.clone().map(serde_json::Value::String);
            atomic_write(
                &marker,
                serde_json::json!({ "previous": previous, "profile": profile_name })
                    .to_string()
                    .as_bytes(),
            )?;
        }
        (
            set_top_level(&text, DOWNLOAD_RESTRICTIONS_PREF, Some(&BLOCK_ALL_DOWNLOADS.to_string())),
            format!(
                "note: set download_restrictions=3 (block all downloads) in Chrome profile \
                 {profile_name:?} ({}); the previous value is restored the next time this \
                 folder is cold-started without --deny-downloads",
                prefs_path.display()
            ),
        )
    } else {
        let previous = recorded
            .as_ref()
            .and_then(|v| v.get("previous").and_then(|p| p.as_str()).map(str::to_string));
        (
            set_top_level(&text, DOWNLOAD_RESTRICTIONS_PREF, previous.as_deref()),
            format!(
                "note: restored the download setting agent-controller had changed in Chrome \
                 profile {profile_name:?} ({})",
                prefs_path.display()
            ),
        )
    };
    if updated != text {
        if let Some(dir) = prefs_path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| anyhow!("creating {}: {e}", dir.display()))?;
        }
        atomic_write(&prefs_path, updated.as_bytes())?;
    }
    if !deny {
        std::fs::remove_file(&marker).ok();
    }
    Ok(chosen.then_some(notice))
}

/// Replace `path` with `bytes` via a temp file in the same folder and a rename.
fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.agent-controller-{}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes).map_err(|e| anyhow!("writing {}: {e}", tmp.display()))?;
    // Keep the original file's permissions (Chrome's Preferences is often 0600).
    if let Ok(meta) = std::fs::metadata(path) {
        if let Err(e) = std::fs::set_permissions(&tmp, meta.permissions()) {
            std::fs::remove_file(&tmp).ok();
            return Err(anyhow!("setting permissions on {}: {e}", tmp.display()));
        }
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        std::fs::remove_file(&tmp).ok();
        anyhow!("replacing {}: {e}", path.display())
    })
}

/// Byte ranges of each top-level member of a JSON object's text:
/// `(raw key between the quotes, member start, value start, value end)`.
/// Assumes `text` already parsed as an object.
fn top_level_members(text: &str) -> Vec<(String, usize, usize, usize)> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = match text.find('{') {
        Some(i) => i + 1,
        None => return out,
    };
    let skip_ws = |mut i: usize| {
        while i < b.len() && (b[i] as char).is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let end_of_string = |mut i: usize| {
        // `i` is just past the opening quote; returns the index of the closing one.
        while i < b.len() {
            match b[i] {
                b'\\' => i += 2,
                b'"' => return i,
                _ => i += 1,
            }
        }
        b.len()
    };
    loop {
        i = skip_ws(i);
        if i >= b.len() || b[i] != b'"' {
            break;
        }
        let start = i;
        let key_end = end_of_string(i + 1);
        let key = text[i + 1..key_end].to_string();
        i = skip_ws(key_end + 1);
        if i >= b.len() || b[i] != b':' {
            break;
        }
        let vstart = skip_ws(i + 1);
        // Scan the value to the comma or brace that ends it at this depth.
        let mut depth = 0i32;
        let mut j = vstart;
        while j < b.len() {
            match b[j] {
                b'"' => j = end_of_string(j + 1),
                b'{' | b'[' => depth += 1,
                b'}' | b']' if depth > 0 => depth -= 1,
                b',' | b'}' if depth == 0 => break,
                _ => {}
            }
            j += 1;
        }
        let mut vend = j;
        while vend > vstart && (b[vend - 1] as char).is_ascii_whitespace() {
            vend -= 1;
        }
        out.push((key, start, vstart, vend));
        if j >= b.len() || b[j] == b'}' {
            break;
        }
        i = j + 1;
    }
    out
}

/// The raw text of top-level member `key`'s value, if present.
fn top_level_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    top_level_members(text)
        .into_iter()
        .find(|(k, ..)| k == key)
        .map(|(_, _, vs, ve)| &text[vs..ve])
}

/// `text` with top-level member `key` set to raw JSON `value` (inserted first
/// if missing), or removed when `value` is `None`. Every other byte is kept.
fn set_top_level(text: &str, key: &str, value: Option<&str>) -> String {
    let members = top_level_members(text);
    let found = members.iter().position(|(k, ..)| k == key);
    match (found, value) {
        (Some(n), Some(v)) => {
            let (_, _, vs, ve) = members[n];
            format!("{}{}{}", &text[..vs], v, &text[ve..])
        }
        (None, Some(v)) => {
            let open = text.find('{').map(|i| i + 1).unwrap_or(0);
            let sep = if members.is_empty() { "" } else { "," };
            format!("{}\"{key}\":{v}{sep}{}", &text[..open], &text[open..])
        }
        (Some(n), None) => {
            let (_, start, _, vend) = members[n];
            if let Some(next) = members.get(n + 1) {
                // Drop this member through the start of the next one.
                format!("{}{}", &text[..start], &text[next.1..])
            } else if n > 0 {
                // Last member: drop it and the comma after the previous one.
                let prev_end = members[n - 1].3;
                format!("{}{}", &text[..prev_end], &text[vend..])
            } else {
                format!("{}{}", &text[..start], &text[vend..])
            }
        }
        (None, None) => text.to_string(),
    }
}

/// What is running under a `SingletonLock`'s pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockHolder {
    /// No such process: the lock is stale.
    Gone,
    /// A Chrome/Chromium process.
    Chrome,
    /// Some other program reused the pid: the lock is stale.
    Other,
    /// A process exists but its executable can't be read.
    Unknown,
}

/// The pid of a Chrome holding `profile_dir` (its `SingletonLock`), or `None`
/// if there is no lock or it is stale: its pid is gone or now belongs to a
/// program that isn't Chrome (a pid reused after a crash or reboot). A
/// process whose executable can't be read counts as holding it, and so does a
/// lock that can't be read as `<host>-<pid>` (pid 0).
#[allow(dead_code)] // the entry point for callers outside this module
pub fn profile_held(profile_dir: &Path) -> Option<u32> {
    profile_held_with(profile_dir, lock_holder)
}

fn profile_held_with(profile_dir: &Path, holder: impl Fn(u32) -> LockHolder) -> Option<u32> {
    // Windows Chrome has no SingletonLock; it keeps `lockfile` in the folder
    // while it runs. Its holder can't be identified, so a present lockfile
    // counts as held (pid 0); a stale one can be deleted by hand.
    if cfg!(windows) && windows_lockfile_present(profile_dir) {
        return Some(0);
    }
    std::fs::symlink_metadata(profile_dir.join("SingletonLock")).ok()?;
    match singleton_pid(profile_dir) {
        Some(pid) => match holder(pid) {
            LockHolder::Chrome | LockHolder::Unknown => Some(pid),
            LockHolder::Gone | LockHolder::Other => None,
        },
        None => Some(0),
    }
}

/// Whether Chrome's Windows `lockfile` is in `profile_dir`.
fn windows_lockfile_present(profile_dir: &Path) -> bool {
    profile_dir.join("lockfile").exists()
}

/// Known Chrome/Chromium browser executable names (lower case, no `.exe`).
const CHROME_EXE_NAMES: &[&str] = &[
    "chrome",
    "chromium",
    "chromium-browser",
    "google chrome",
    "google chrome beta",
    "google chrome dev",
    "google chrome canary",
    "google chrome for testing",
    "google-chrome",
    "google-chrome-stable",
    "google-chrome-beta",
    "google-chrome-unstable",
];

/// Words in an executable name that suggest a Chromium-based browser we don't
/// know by exact name (Brave, Edge, Vivaldi, Opera, a helper...). Such a
/// process is not proof of a stale lock, so it is treated as a possible holder.
const BROWSERISH: &[&str] = &["chrome", "chromium", "brave", "edge", "vivaldi", "opera", "yandex"];

/// Lower-cased file name of an executable, without `.exe` and without the
/// ` (deleted)` Linux appends to `/proc/<pid>/exe` after a package upgrade
/// replaced the binary of a still-running browser.
fn exe_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let name = name.strip_suffix(" (deleted)").unwrap_or(&name);
    name.strip_suffix(".exe").unwrap_or(name).to_string()
}

/// Classify a lock holder's executable. `Chrome`: a known Chrome/Chromium
/// name, or the same file name as the browser agent-controller launches
/// (`$CHROME_BIN`, e.g. Brave or Edge). `Unknown` (still treated as holding
/// the profile): a name that looks like some browser. `Other` (a reused pid,
/// the lock is stale) only for a name that clearly isn't a browser.
fn classify_exe(path: &Path, launched_bin: Option<&Path>) -> LockHolder {
    let name = exe_name(path);
    if CHROME_EXE_NAMES.contains(&name.as_str())
        || launched_bin.is_some_and(|b| !name.is_empty() && exe_name(b) == name)
    {
        LockHolder::Chrome
    } else if BROWSERISH.iter().any(|w| name.contains(w)) {
        LockHolder::Unknown
    } else {
        LockHolder::Other
    }
}

/// Whether an executable path is certainly a Chrome/Chromium browser binary.
#[cfg(test)]
fn is_chrome_exe(path: &Path) -> bool {
    classify_exe(path, None) == LockHolder::Chrome
}

/// Classify the process running as `pid`.
pub fn lock_holder(pid: u32) -> LockHolder {
    if pid == 0 || !pid_exists(pid) {
        return LockHolder::Gone;
    }
    match exe_path(pid) {
        Some(p) => classify_exe(&p, find_chrome().as_deref().map(Path::new)),
        None => LockHolder::Unknown,
    }
}

#[cfg(unix)]
fn pid_exists(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    if pid <= 0 {
        return false;
    }
    // Signal 0 checks existence only. EPERM: it exists but isn't ours.
    let r = unsafe { libc::kill(pid, 0) };
    r == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn pid_exists(_pid: u32) -> bool {
    true
}

/// The executable path of `pid`, if the OS will say.
#[cfg(target_os = "macos")]
fn exe_path(pid: u32) -> Option<PathBuf> {
    let pid = i32::try_from(pid).ok()?;
    let mut buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    buf.truncate(n as usize);
    Some(PathBuf::from(String::from_utf8_lossy(&buf).into_owned()))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn exe_path(pid: u32) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/exe")).ok()
}

#[cfg(not(unix))]
fn exe_path(_pid: u32) -> Option<PathBuf> {
    None
}

/// The pid in a profile's `SingletonLock` (a symlink to `<host>-<pid>`), the
/// Chrome that holds the profile. `None` when there is no lock (or on
/// platforms that don't use one).
pub fn singleton_pid(profile_dir: &Path) -> Option<u32> {
    let target = std::fs::read_link(profile_dir.join("SingletonLock")).ok()?;
    let s = target.to_str()?;
    let (_, pid) = s.rsplit_once('-')?;
    pid.parse().ok()
}

/// Whether the Chrome answering on `port` is the one holding `profile_dir`:
/// the browser process id CDP reports (`SystemInfo.getProcessInfo`) equals the
/// pid in the profile's `SingletonLock`. Anything that can't be confirmed is
/// `false`: another session's Chrome can answer on the same port.
pub async fn owns_browser(port: u16, profile_dir: &Path) -> bool {
    let Some(lock_pid) = singleton_pid(profile_dir) else {
        return false;
    };
    let Ok(resp) = reqwest::get(format!("http://127.0.0.1:{port}/json/version")).await else {
        return false;
    };
    let Ok(version) = resp.json::<serde_json::Value>().await else {
        return false;
    };
    let Some(ws) = version.get("webSocketDebuggerUrl").and_then(|v| v.as_str()) else {
        return false;
    };
    let Ok(cdp) = crate::cdp::CdpClient::connect(ws).await else {
        return false;
    };
    let Ok(info) = cdp
        .send("SystemInfo.getProcessInfo", serde_json::json!({}))
        .await
    else {
        return false;
    };
    is_owner(Some(lock_pid), &info)
}

/// The ownership rule [`owns_browser`] applies: the profile's lock pid is the
/// browser pid CDP reports. No lock pid, or no browser pid: not ours.
fn is_owner(lock_pid: Option<u32>, process_info: &serde_json::Value) -> bool {
    match (lock_pid, browser_pid(process_info)) {
        (Some(lock), Some(browser)) => lock == browser,
        _ => false,
    }
}

/// The browser process's id from a `SystemInfo.getProcessInfo` result.
fn browser_pid(info: &serde_json::Value) -> Option<u32> {
    info.get("processInfo")?
        .as_array()?
        .iter()
        .find(|p| p.get("type").and_then(|t| t.as_str()) == Some("browser"))?
        .get("id")?
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
}

/// The browser process id the Chrome on `port` reports over CDP
/// (`SystemInfo.getProcessInfo`), or `None` if it can't be read. Used where
/// there is no `SingletonLock` to compare with (Windows).
#[cfg_attr(unix, allow(dead_code))]
pub async fn browser_pid_on(port: u16) -> Option<u32> {
    let version: serde_json::Value = reqwest::get(format!("http://127.0.0.1:{port}/json/version"))
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let ws = version.get("webSocketDebuggerUrl")?.as_str()?;
    let cdp = crate::cdp::CdpClient::connect(ws).await.ok()?;
    let info = cdp
        .send("SystemInfo.getProcessInfo", serde_json::json!({}))
        .await
        .ok()?;
    browser_pid(&info)
}

/// Stop a Chrome this call just launched (and only that one): SIGTERM, so it
/// releases its profile lock. Best effort.
pub fn terminate(pid: u32) {
    #[cfg(unix)]
    if let Ok(p) = i32::try_from(pid) {
        if p > 0 {
            unsafe {
                libc::kill(p, libc::SIGTERM);
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Find (or create) a page target and return its `webSocketDebuggerUrl`.
pub async fn page_ws(port: u16) -> Result<String> {
    let list: Vec<serde_json::Value> = reqwest::get(format!("http://127.0.0.1:{port}/json"))
        .await
        .map_err(|e| anyhow!("listing CDP targets: {e}"))?
        .json()
        .await
        .map_err(|e| anyhow!("parsing CDP targets: {e}"))?;
    if let Some(ws) = list
        .iter()
        .find(|t| t.get("type").and_then(|v| v.as_str()) == Some("page"))
        .and_then(|t| t.get("webSocketDebuggerUrl"))
        .and_then(|v| v.as_str())
    {
        return Ok(ws.to_string());
    }
    // No page target: create one.
    let created: serde_json::Value =
        reqwest::get(format!("http://127.0.0.1:{port}/json/new?about:blank"))
            .await
            .map_err(|e| anyhow!("creating CDP target: {e}"))?
            .json()
            .await
            .map_err(|e| anyhow!("parsing new target: {e}"))?;
    created
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or_else(|| anyhow!("no page target available"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ac-chrome-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&d).ok();
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn prefs(dir: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(dir.join("Default/Preferences")).unwrap())
            .unwrap()
    }

    /// Hold `dir` the way a running Chrome does, with this test's own (live) pid.
    #[cfg(unix)]
    fn lock_with_live_pid(dir: &Path) {
        std::os::unix::fs::symlink(
            format!("test-host-{}", std::process::id()),
            dir.join("SingletonLock"),
        )
        .unwrap();
    }

    fn write_prefs(dir: &Path, text: &str) {
        std::fs::create_dir_all(dir.join("Default")).unwrap();
        std::fs::write(dir.join("Default/Preferences"), text).unwrap();
    }

    fn prefs_text(dir: &Path) -> String {
        std::fs::read_to_string(dir.join("Default/Preferences")).unwrap()
    }

    #[test]
    fn default_launch_writes_no_download_pref() {
        let d = tmp("dl-default");
        assert_eq!(apply_download_restriction(&d, "Default", false, false).unwrap(), None);
        assert!(!d.join("Default/Preferences").exists());
        assert!(!d.join(DOWNLOAD_MARKER).exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn deny_sets_the_pref_and_a_later_plain_launch_restores_it() {
        // Fresh per-session profile: pref set, then removed again.
        let d = tmp("dl-fresh");
        assert_eq!(apply_download_restriction(&d, "Default", true, false).unwrap(), None);
        assert_eq!(prefs(&d)[DOWNLOAD_RESTRICTIONS_PREF], 3);
        assert!(d.join(DOWNLOAD_MARKER).exists());
        // Denying twice keeps the original "previous" (none).
        apply_download_restriction(&d, "Default", true, false).unwrap();
        apply_download_restriction(&d, "Default", false, false).unwrap();
        assert!(prefs(&d).get(DOWNLOAD_RESTRICTIONS_PREF).is_none());
        assert!(!d.join(DOWNLOAD_MARKER).exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn chosen_profile_keeps_every_other_byte_and_gets_its_value_back() {
        let d = tmp("dl-existing");
        let original = "{\"browser\":{\"x\":[1,{\"download_restrictions\":9}]},\n \"download_restrictions\" : 1,\"homepage\":\"https://e.com/,}\"}";
        write_prefs(&d, original);
        let notice = apply_download_restriction(&d, "Default", true, true).unwrap().unwrap();
        assert!(notice.contains("download_restrictions=3"), "{notice}");
        assert!(notice.contains("restored"), "{notice}");
        let denied = prefs_text(&d);
        // Only the top-level value changed; the nested key is untouched.
        assert_eq!(denied, original.replace(": 1,", ": 3,"));
        assert!(apply_download_restriction(&d, "Default", false, true).unwrap().is_some());
        assert_eq!(prefs_text(&d), original);
        assert!(!d.join(DOWNLOAD_MARKER).exists());
        std::fs::remove_dir_all(&d).ok();

        // No value before: inserted, then removed, leaving the file as it was.
        let d = tmp("dl-insert");
        let original = r#"{"a":1,"b":{"c":2}}"#;
        write_prefs(&d, original);
        apply_download_restriction(&d, "Default", true, true).unwrap();
        assert_eq!(prefs_text(&d), r#"{"download_restrictions":3,"a":1,"b":{"c":2}}"#);
        apply_download_restriction(&d, "Default", false, true).unwrap();
        assert_eq!(prefs_text(&d), original);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn chosen_profile_without_good_preferences_is_refused() {
        let d = tmp("dl-missing");
        let e = apply_download_restriction(&d, "Default", true, true).unwrap_err().to_string();
        assert!(e.contains("no Default/Preferences"), "{e}");
        assert!(!d.join("Default/Preferences").exists(), "must not invent one");
        assert!(!d.join(DOWNLOAD_MARKER).exists());
        write_prefs(&d, "not json");
        assert!(apply_download_restriction(&d, "Default", true, true).is_err());
        assert_eq!(prefs_text(&d), "not json");
        // The per-session profile fails closed on a bad file too.
        assert!(apply_download_restriction(&d, "Default", true, false).is_err());
        std::fs::remove_dir_all(&d).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_profile_a_live_chrome_holds_is_never_edited() {
        let d = tmp("dl-locked");
        let original = r#"{"a":1}"#;
        write_prefs(&d, original);
        lock_with_live_pid(&d);
        for holder in [LockHolder::Chrome, LockHolder::Unknown] {
            let e = apply_download_restriction_with(&d, "Default", true, true, |_| holder)
                .unwrap_err()
                .to_string();
            assert!(e.contains("in use by a running Chrome"), "{e}");
        }
        assert_eq!(prefs_text(&d), original);
        assert!(!d.join(DOWNLOAD_MARKER).exists());
        // A stale lock (dead pid) is not a holder.
        std::fs::remove_file(d.join("SingletonLock")).unwrap();
        std::os::unix::fs::symlink("host-4000000", d.join("SingletonLock")).unwrap();
        apply_download_restriction(&d, "Default", true, true).unwrap();
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_leftover_marker_without_preferences_is_dropped_not_fatal() {
        // Denied once, then the profile was reset (Default/ deleted).
        let d = tmp("dl-reset");
        write_prefs(&d, r#"{"a":1}"#);
        apply_download_restriction(&d, "Default", true, true).unwrap();
        std::fs::remove_dir_all(d.join("Default")).unwrap();
        // A plain launch must not fail: nothing to restore, marker removed.
        assert_eq!(apply_download_restriction(&d, "Default", false, true).unwrap(), None);
        assert!(!d.join(DOWNLOAD_MARKER).exists());
        assert!(!d.join("Default/Preferences").exists(), "must not invent one");
        std::fs::remove_dir_all(&d).ok();
    }

    #[cfg(unix)]
    #[test]
    fn editing_preferences_keeps_its_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("dl-mode");
        write_prefs(&d, r#"{"a":1}"#);
        let path = d.join("Default/Preferences");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        apply_download_restriction(&d, "Default", true, true).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        apply_download_restriction(&d, "Default", false, true).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_reused_pid_is_a_stale_lock() {
        let d = tmp("lock-reuse");
        #[cfg(unix)]
        std::os::unix::fs::symlink("host-1", d.join("SingletonLock")).unwrap();
        #[cfg(unix)]
        {
            assert_eq!(profile_held_with(&d, |_| LockHolder::Other), None);
            assert_eq!(profile_held_with(&d, |_| LockHolder::Gone), None);
            assert_eq!(profile_held_with(&d, |_| LockHolder::Chrome), Some(1));
            assert_eq!(profile_held_with(&d, |_| LockHolder::Unknown), Some(1));
        }
        // No lock at all: not held, whatever the checker says.
        let free = tmp("lock-none");
        assert_eq!(profile_held_with(&free, |_| LockHolder::Chrome), None);
        std::fs::remove_dir_all(&d).ok();
        std::fs::remove_dir_all(&free).ok();
    }

    #[test]
    fn recognises_chrome_executables() {
        for p in [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/opt/google/chrome/chrome",
            "/usr/lib/chromium/chromium",
            "/usr/bin/google-chrome-stable",
            "/usr/bin/chromium-browser",
            "/Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
            "/mnt/c/Program Files/Google/Chrome/Application/chrome.exe",
        ] {
            assert!(is_chrome_exe(Path::new(p)), "{p}");
        }
        #[cfg(windows)]
        assert!(is_chrome_exe(Path::new(
            "C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe"
        )));
        for p in [
            "/sbin/launchd",
            "/usr/bin/python3",
            "/bin/zsh",
            // Has "chrome" in its name, but isn't the browser.
            "/x/target/debug/deps/agent_controller_chrome-6d5a209985cf55af",
            "/usr/local/bin/chromedriver",
            "/Applications/Google Chrome.app/Contents/Frameworks/x/Google Chrome Helper (Renderer)",
        ] {
            assert!(!is_chrome_exe(Path::new(p)), "{p}");
        }
        // The real check: a pid past the system's range is gone; this test
        // process is alive, so never "gone".
        #[cfg(unix)]
        {
            assert_eq!(lock_holder(4_000_000), LockHolder::Gone);
            assert_ne!(lock_holder(std::process::id()), LockHolder::Gone);
        }
    }

    #[test]
    fn unsure_lock_holders_lean_towards_held() {
        let p = |s: &str| PathBuf::from(s);
        // Linux after a package upgrade under a running Chrome.
        assert_eq!(classify_exe(&p("/opt/google/chrome/chrome (deleted)"), None), LockHolder::Chrome);
        // The browser $CHROME_BIN names (Brave, Edge) is ours by file name.
        let brave = p("/Applications/Brave Browser.app/Contents/MacOS/Brave Browser");
        assert_eq!(classify_exe(&brave, Some(&brave)), LockHolder::Chrome);
        let edge = p("/usr/bin/microsoft-edge");
        assert_eq!(classify_exe(&edge, Some(&edge)), LockHolder::Chrome);
        assert_eq!(
            classify_exe(&p("/opt/microsoft/msedge/msedge (deleted)"), Some(&p("/usr/bin/msedge"))),
            LockHolder::Chrome
        );
        // Without $CHROME_BIN pointing at them, browser-looking names are
        // still treated as possible holders, never as a stale lock.
        assert_eq!(classify_exe(&brave, None), LockHolder::Unknown);
        assert_eq!(classify_exe(&edge, None), LockHolder::Unknown);
        assert_eq!(classify_exe(&p("/usr/local/bin/chromedriver"), None), LockHolder::Unknown);
        assert_eq!(
            classify_exe(&p("/Applications/Vivaldi.app/Contents/MacOS/Vivaldi"), None),
            LockHolder::Unknown
        );
        // Only a clearly non-browser program makes the lock stale.
        assert_eq!(classify_exe(&p("/sbin/launchd"), None), LockHolder::Other);
        assert_eq!(classify_exe(&p("/usr/bin/python3"), Some(&brave)), LockHolder::Other);
        // A profile held by that (unknown) browser is never edited.
        let d = tmp("dl-unsure");
        write_prefs(&d, r#"{"a":1}"#);
        #[cfg(unix)]
        {
            lock_with_live_pid(&d);
            assert!(apply_download_restriction_with(&d, "Default", true, true, |_| LockHolder::Unknown).is_err());
            assert_eq!(prefs_text(&d), r#"{"a":1}"#);
        }
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn windows_lockfile_is_detected() {
        let d = tmp("winlock");
        assert!(!windows_lockfile_present(&d));
        std::fs::write(d.join("lockfile"), b"").unwrap();
        assert!(windows_lockfile_present(&d));
        #[cfg(windows)]
        assert_eq!(profile_held(&d), Some(0));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn picks_the_profile_chrome_will_open() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(profile_directory_arg(&s(&[])), None);
        assert_eq!(
            profile_directory_arg(&s(&["--disable-gpu", "--profile-directory=Profile 2"])),
            Some("Profile 2".into())
        );
        assert_eq!(
            profile_directory_arg(&s(&["--profile-directory", "Work", "--x"])),
            Some("Work".into())
        );
        let d = tmp("localstate");
        assert_eq!(last_used_profile(&d), "Default");
        std::fs::write(d.join("Local State"), r#"{"profile":{"last_used":"Profile 1"}}"#).unwrap();
        assert_eq!(last_used_profile(&d), "Profile 1");
        std::fs::write(d.join("Local State"), "garbage").unwrap();
        assert_eq!(last_used_profile(&d), "Default");
        std::fs::remove_dir_all(&d).ok();
        for bad in ["", "..", "a/b", "a\\b"] {
            assert!(check_profile_name(bad).is_err(), "{bad:?}");
        }
        // Passing the profile pins it in argv.
        let a = chrome_args(1, &profile(), &LaunchConfig::default(), Some("Profile 1"));
        assert!(a.contains(&"--profile-directory=Profile 1".to_string()));
    }

    #[test]
    fn deny_edits_the_last_used_profile_of_two_and_restores_it() {
        let d = tmp("two-profiles");
        std::fs::create_dir_all(d.join("Default")).unwrap();
        std::fs::create_dir_all(d.join("Profile 1")).unwrap();
        std::fs::write(d.join("Default/Preferences"), r#"{"who":"default"}"#).unwrap();
        std::fs::write(d.join("Profile 1/Preferences"), r#"{"who":"p1"}"#).unwrap();
        std::fs::write(d.join("Local State"), r#"{"profile":{"last_used":"Profile 1"}}"#).unwrap();
        let name = last_used_profile(&d);
        let notice = apply_download_restriction(&d, &name, true, true).unwrap().unwrap();
        assert!(notice.contains("\"Profile 1\""), "{notice}");
        let read = |p: &str| std::fs::read_to_string(d.join(p)).unwrap();
        assert_eq!(read("Profile 1/Preferences"), r#"{"download_restrictions":3,"who":"p1"}"#);
        assert_eq!(read("Default/Preferences"), r#"{"who":"default"}"#);
        // Restore goes back to the profile that was edited, even if
        // last_used moved meanwhile.
        std::fs::write(d.join("Local State"), r#"{"profile":{"last_used":"Default"}}"#).unwrap();
        let notice = apply_download_restriction(&d, "Default", false, true).unwrap().unwrap();
        assert!(notice.contains("\"Profile 1\""), "{notice}");
        assert_eq!(read("Profile 1/Preferences"), r#"{"who":"p1"}"#);
        assert_eq!(read("Default/Preferences"), r#"{"who":"default"}"#);
        assert!(!d.join(DOWNLOAD_MARKER).exists());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn restoring_into_damaged_preferences_leaves_them_and_goes_on() {
        let d = tmp("dl-damaged");
        write_prefs(&d, r#"{"a":1}"#);
        apply_download_restriction(&d, "Default", true, false).unwrap();
        // A crash truncates the file.
        std::fs::write(d.join("Default/Preferences"), "").unwrap();
        let notice = apply_download_restriction(&d, "Default", false, false)
            .unwrap()
            .expect("a notice");
        assert!(notice.contains(DOWNLOAD_MARKER), "{notice}");
        assert_eq!(prefs_text(&d), "", "left alone");
        // With deny set it still fails closed.
        assert!(apply_download_restriction(&d, "Default", true, false).is_err());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn refuses_chrome_default_data_folders() {
        let home = tmp("home");
        let local = tmp("local");
        let defaults = default_chrome_data_dirs(Some(&home), Some(&local));
        assert!(!defaults.is_empty());
        for def in &defaults {
            // The folder itself and anything inside it.
            assert!(default_chrome_data_dir_in(def, &defaults).is_some(), "{}", def.display());
            assert!(
                default_chrome_data_dir_in(&def.join("Default"), &defaults).is_some(),
                "{}",
                def.display()
            );
        }
        #[cfg(target_os = "macos")]
        {
            let stable = home.join("Library/Application Support/Google/Chrome");
            assert!(defaults.contains(&stable));
            // Case and a trailing "." don't get around it.
            let odd = home.join("Library/Application Support/google/CHROME/.");
            assert!(default_chrome_data_dir_in(&odd, &defaults).is_some());
            assert!(defaults.contains(&home.join("Library/Application Support/Google/Chrome Canary")));
            assert!(defaults.contains(&home.join("Library/Application Support/Chromium")));
        }
        // A sibling or a separate automation folder is fine.
        assert!(default_chrome_data_dir_in(&home.join("agent-profiles/research"), &defaults).is_none());
        #[cfg(target_os = "macos")]
        assert!(default_chrome_data_dir_in(
            &home.join("Library/Application Support/Google/Chrome-automation"),
            &defaults
        )
        .is_none());
        std::fs::remove_dir_all(&home).ok();
        std::fs::remove_dir_all(&local).ok();
    }

    #[test]
    fn prepare_refuses_the_real_default_folder_before_writing() {
        let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else { return };
        let defaults = default_chrome_data_dirs(Some(&home), None);
        let Some(def) = defaults.first() else { return };
        // A subfolder that does not exist yet: refused, and not created.
        let probe = def.join(format!("ac-test-never-created-{}", std::process::id()));
        let e = prepare_profile_dir(&probe, true).unwrap_err().to_string();
        assert!(e.contains("default data folder"), "{e}");
        assert!(!probe.exists());
    }

    #[test]
    fn removes_a_last_or_only_member_cleanly() {
        assert_eq!(
            set_top_level(r#"{"a":1,"download_restrictions":3}"#, "download_restrictions", None),
            r#"{"a":1}"#
        );
        assert_eq!(
            set_top_level(r#"{"download_restrictions":3}"#, "download_restrictions", None),
            r#"{}"#
        );
        assert_eq!(
            set_top_level("{}", "download_restrictions", Some("3")),
            r#"{"download_restrictions":3}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn reads_the_pid_from_singleton_lock() {
        let d = tmp("lock");
        assert_eq!(singleton_pid(&d), None);
        std::os::unix::fs::symlink("my-host.local-4242", d.join("SingletonLock")).unwrap();
        assert_eq!(singleton_pid(&d), Some(4242));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn ownership_needs_the_lock_pid_to_be_the_browser_pid() {
        let info = |pid: u64| serde_json::json!({ "processInfo": [
            { "type": "browser", "id": pid, "cpuTime": 0.9 },
        ]});
        // Ours: the browser on the port is the one holding our profile.
        assert!(is_owner(Some(99996), &info(99996)));
        // Foreign: another session's Chrome answers on the port.
        assert!(!is_owner(Some(99996), &info(74023)));
        // No lock in our profile (or unreadable info): can't confirm.
        assert!(!is_owner(None, &info(74023)));
        assert!(!is_owner(Some(99996), &serde_json::json!({})));
    }

    #[test]
    fn finds_the_browser_pid_in_process_info() {
        let info = serde_json::json!({ "processInfo": [
            { "type": "renderer", "id": 7, "cpuTime": 0.1 },
            { "type": "browser", "id": 99996, "cpuTime": 0.9 },
        ]});
        assert_eq!(browser_pid(&info), Some(99996));
        assert_eq!(browser_pid(&serde_json::json!({})), None);
    }

    fn profile() -> PathBuf {
        PathBuf::from("/tmp/ac/sessions/chrome-default/profile")
    }

    #[test]
    fn default_argv_is_unchanged() {
        assert_eq!(
            chrome_args(9412, &profile(), &LaunchConfig::default(), None),
            vec![
                "--remote-debugging-port=9412",
                "--user-data-dir=/tmp/ac/sessions/chrome-default/profile",
                "--no-first-run",
                "--no-default-browser-check",
                "--remote-allow-origins=*",
                "--window-size=1360,800",
                "about:blank",
            ]
        );
    }

    #[test]
    fn disable_extensions_and_sync_add_their_flags() {
        let l = LaunchConfig {
            disable_extensions: Some(true),
            ..Default::default()
        };
        let a = chrome_args(1, &profile(), &l, None);
        assert!(a.contains(&"--disable-extensions".to_string()));
        assert!(!a.contains(&"--disable-sync".to_string()));
        let l = LaunchConfig {
            disable_sync: Some(true),
            ..Default::default()
        };
        let a = chrome_args(1, &profile(), &l, None);
        assert!(a.contains(&"--disable-sync".to_string()));
        assert!(!a.contains(&"--disable-extensions".to_string()));
        // Explicit false is the same as unset.
        let l = LaunchConfig {
            disable_sync: Some(false),
            disable_extensions: Some(false),
            ..Default::default()
        };
        assert_eq!(
            chrome_args(1, &profile(), &l, None),
            chrome_args(1, &profile(), &LaunchConfig::default(), None)
        );
    }

    #[test]
    fn allow_origins_is_one_argv_entry() {
        let l = LaunchConfig {
            remote_allow_origins: Some(vec![
                "http://localhost:3000".into(),
                "https://example.com".into(),
            ]),
            ..Default::default()
        };
        let a = chrome_args(1, &profile(), &l, None);
        assert!(a.contains(&"--remote-allow-origins=http://localhost:3000,https://example.com".to_string()));
        assert!(!a.contains(&"--remote-allow-origins=*".to_string()));
    }

    #[test]
    fn profile_dir_goes_into_user_data_dir() {
        let dir = PathBuf::from("/Users/x/My Profiles/research");
        let a = chrome_args(1, &dir, &LaunchConfig::default(), None);
        // A space stays inside the one argv entry.
        assert_eq!(a[1], "--user-data-dir=/Users/x/My Profiles/research");
    }

    #[test]
    fn extra_args_still_come_last_before_the_page() {
        let l = LaunchConfig {
            disable_sync: Some(true),
            args: vec!["--disable-gpu".into()],
            ..Default::default()
        };
        let a = chrome_args(1, &profile(), &l, None);
        let n = a.len();
        assert_eq!(a[n - 2], "--disable-gpu");
        assert_eq!(a[n - 1], "about:blank");
    }

    #[test]
    fn chosen_profile_folder_is_created_or_refused() {
        let tmp = std::env::temp_dir().join(format!("ac-chrome-prof-{}", std::process::id()));
        std::fs::remove_dir_all(&tmp).ok();
        // Creatable: created.
        let dir = tmp.join("p");
        prepare_profile_dir(&dir, true).unwrap();
        assert!(dir.is_dir());
        // Held by a running Chrome (SingletonLock present): refused.
        #[cfg(unix)]
        {
            // A stale lock (its process is gone) does not block.
            std::os::unix::fs::symlink("host-4000000", dir.join("SingletonLock")).unwrap();
            prepare_profile_dir(&dir, true).unwrap();
            std::fs::remove_file(dir.join("SingletonLock")).unwrap();
            // A live Chrome holder does, and the error names the lock.
            lock_with_live_pid(&dir);
            let e = prepare_profile_dir_with(&dir, true, |_| LockHolder::Chrome)
                .unwrap_err()
                .to_string();
            assert!(e.contains("in use by a running Chrome"), "{e}");
            assert!(e.contains("SingletonLock"), "{e}");
            assert!(e.contains("can be removed"), "{e}");
            // A pid reused by a program that clearly isn't a browser is a
            // stale lock.
            prepare_profile_dir_with(&dir, true, |_| LockHolder::Other).unwrap();
            // One that might be a browser still blocks.
            assert!(prepare_profile_dir_with(&dir, true, |_| LockHolder::Unknown).is_err());
        }
        // A file: refused.
        let file = tmp.join("f");
        std::fs::write(&file, b"x").unwrap();
        let e = prepare_profile_dir(&file, true).unwrap_err().to_string();
        assert!(e.contains("not a directory"), "{e}");
        // Not creatable (parent is a file): refused with a clear error.
        let e = prepare_profile_dir(&file.join("sub"), true)
            .unwrap_err()
            .to_string();
        assert!(e.contains("user_data_dir"), "{e}");
        std::fs::remove_dir_all(&tmp).ok();
    }
}
