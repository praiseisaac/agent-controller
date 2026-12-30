//! User configuration: browser launch settings (window geometry, headless,
//! extra args), layered from `<home>/config.toml` → environment → per-call
//! overrides (CLI flags / MCP args). Backends read the resolved
//! [`LaunchConfig`] off [`crate::Options::launch`] when they cold-start a browser.
//!
//! Window size is opinionated: with nothing configured, browsers open at
//! [`DEFAULT_WIDTH`]×[`DEFAULT_HEIGHT`] — a [`DEFAULT_ASPECT`] (≈1.7:1)
//! landscape window. Configure only one dimension and the other is derived at
//! that same ratio, so the aspect holds unless both are set explicitly.

use crate::{anyhow, Backend, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Width : height ratio used to fill in a missing dimension.
pub const DEFAULT_ASPECT: f64 = 1.7;
/// Default window width in logical pixels.
pub const DEFAULT_WIDTH: u32 = 1360;
/// Default window height in logical pixels (`DEFAULT_WIDTH / DEFAULT_ASPECT`).
pub const DEFAULT_HEIGHT: u32 = 800;

/// File name of the user config, relative to the session-store home.
pub const CONFIG_FILE: &str = "config.toml";

/// Env var: `WxH` (or `W,H`) window size, e.g. `AGENT_CONTROLLER_WINDOW_SIZE=1360x800`.
pub const ENV_WINDOW_SIZE: &str = "AGENT_CONTROLLER_WINDOW_SIZE";
/// Env var: `X,Y` window position, e.g. `AGENT_CONTROLLER_WINDOW_POSITION=0,0`.
pub const ENV_WINDOW_POSITION: &str = "AGENT_CONTROLLER_WINDOW_POSITION";
/// Env var: `1`/`true` to launch headless (chrome/firefox).
pub const ENV_HEADLESS: &str = "AGENT_CONTROLLER_HEADLESS";

/// How a browser window is created on cold start. Every field is optional so
/// layers can be merged; call [`LaunchConfig::window_size`] for the effective
/// geometry. Applies to the browser backends (chrome/firefox/safari); other
/// backends ignore it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LaunchConfig {
    /// Window width in logical pixels.
    pub width: Option<u32>,
    /// Window height in logical pixels.
    pub height: Option<u32>,
    /// Window left edge (chrome/safari; firefox has no launch-time position).
    pub x: Option<i32>,
    /// Window top edge (chrome/safari).
    pub y: Option<i32>,
    /// Launch without a visible window (chrome/firefox; safari cannot).
    pub headless: Option<bool>,
    /// Extra command-line arguments appended to the browser launch
    /// (chrome/firefox). Layers concatenate rather than replace.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Chrome profile folder (`--user-data-dir`). Unset → the session's own
    /// isolated profile under the session store. Must not be a profile a
    /// running Chrome holds. A leading `~/` is expanded; otherwise absolute.
    /// Chrome only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_data_dir: Option<PathBuf>,
    /// Refuse every download (CDP `Browser.setDownloadBehavior` `deny`), set on
    /// each connection, so it holds on resume too. Chrome only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny_downloads: Option<bool>,
    /// Pass `--disable-extensions`. Chrome only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_extensions: Option<bool>,
    /// Pass `--disable-sync`. Chrome only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_sync: Option<bool>,
    /// Origins allowed to open the DevTools WebSocket
    /// (`--remote-allow-origins`). Unset → `*` (as before). Chrome only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_allow_origins: Option<Vec<String>>,
}

/// Value Chrome gets for `--remote-allow-origins` when none is configured.
pub const DEFAULT_REMOTE_ALLOW_ORIGINS: &str = "*";

impl LaunchConfig {
    /// Layer `over` on top of `self`: set fields in `over` win, `args` append.
    pub fn merge(&self, over: &LaunchConfig) -> LaunchConfig {
        let mut args = self.args.clone();
        args.extend(over.args.iter().cloned());
        LaunchConfig {
            width: over.width.or(self.width),
            height: over.height.or(self.height),
            x: over.x.or(self.x),
            y: over.y.or(self.y),
            headless: over.headless.or(self.headless),
            args,
            user_data_dir: over.user_data_dir.clone().or_else(|| self.user_data_dir.clone()),
            deny_downloads: over.deny_downloads.or(self.deny_downloads),
            disable_extensions: over.disable_extensions.or(self.disable_extensions),
            disable_sync: over.disable_sync.or(self.disable_sync),
            remote_allow_origins: over
                .remote_allow_origins
                .clone()
                .or_else(|| self.remote_allow_origins.clone()),
        }
    }

    /// Effective `(width, height)`: both when set; one derives the other at
    /// [`DEFAULT_ASPECT`]; neither → the defaults.
    pub fn window_size(&self) -> (u32, u32) {
        match (self.width, self.height) {
            (Some(w), Some(h)) => (w, h),
            (Some(w), None) => (w, ((w as f64) / DEFAULT_ASPECT).round().max(1.0) as u32),
            (None, Some(h)) => (((h as f64) * DEFAULT_ASPECT).round().max(1.0) as u32, h),
            (None, None) => (DEFAULT_WIDTH, DEFAULT_HEIGHT),
        }
    }

    /// Effective position, if any was configured.
    pub fn window_position(&self) -> Option<(i32, i32)> {
        match (self.x, self.y) {
            (None, None) => None,
            (x, y) => Some((x.unwrap_or(0), y.unwrap_or(0))),
        }
    }

    pub fn is_headless(&self) -> bool {
        self.headless.unwrap_or(false)
    }

    pub fn denies_downloads(&self) -> bool {
        self.deny_downloads.unwrap_or(false)
    }

    pub fn disables_extensions(&self) -> bool {
        self.disable_extensions.unwrap_or(false)
    }

    pub fn disables_sync(&self) -> bool {
        self.disable_sync.unwrap_or(false)
    }

    /// The `--remote-allow-origins` value: the configured origins joined with
    /// `,`, or [`DEFAULT_REMOTE_ALLOW_ORIGINS`].
    pub fn remote_allow_origins_value(&self) -> String {
        match &self.remote_allow_origins {
            Some(list) => list.join(","),
            None => DEFAULT_REMOTE_ALLOW_ORIGINS.to_string(),
        }
    }

    /// Reject settings a browser can't use: zero-sized windows, a profile
    /// folder that is relative or not a directory, an empty or malformed
    /// origin list.
    pub fn validate(&self) -> Result<()> {
        if self.width == Some(0) || self.height == Some(0) {
            return Err(anyhow!("launch window size must be non-zero"));
        }
        if let Some(dir) = &self.user_data_dir {
            Self::check_user_data_dir(dir)?;
        }
        if let Some(list) = &self.remote_allow_origins {
            if list.is_empty() {
                return Err(anyhow!(
                    "remote_allow_origins must list at least one origin (leave it unset for the default \"*\")"
                ));
            }
            for o in list {
                Self::check_origin(o)?;
            }
        }
        Ok(())
    }

    /// A profile folder must be an absolute path that is a directory or does
    /// not exist yet (it is created at launch).
    pub fn check_user_data_dir(dir: &Path) -> Result<()> {
        if dir.as_os_str().is_empty() {
            return Err(anyhow!("user_data_dir must not be empty"));
        }
        if !dir.is_absolute() {
            return Err(anyhow!(
                "user_data_dir {} must be an absolute path (or start with ~/)",
                dir.display()
            ));
        }
        match std::fs::metadata(dir) {
            Ok(m) if !m.is_dir() => Err(anyhow!(
                "user_data_dir {} exists but is not a directory",
                dir.display()
            )),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(anyhow!("user_data_dir {}: {e}", dir.display())),
        }
    }

    /// Expand a leading `~` / `~/` against `$HOME`; other paths are returned
    /// as-is.
    pub fn expand_home(dir: &Path) -> PathBuf {
        let Some(s) = dir.to_str() else { return dir.to_path_buf() };
        let rest = if s == "~" {
            ""
        } else if let Some(r) = s.strip_prefix("~/") {
            r
        } else {
            return dir.to_path_buf();
        };
        match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home).join(rest),
            _ => dir.to_path_buf(),
        }
    }

    /// One allowed origin: `*`, or `scheme://host[:port]` with no path,
    /// query, whitespace or comma.
    fn check_origin(o: &str) -> Result<()> {
        let bad = |why: &str| {
            anyhow!(
                "invalid remote_allow_origins entry {o:?}: {why} (expected * or scheme://host[:port], e.g. http://localhost:3000)"
            )
        };
        if o == "*" {
            return Ok(());
        }
        let Some((scheme, rest)) = o.split_once("://") else {
            return Err(bad("missing scheme://"));
        };
        let scheme_ok = scheme
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic())
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        if !scheme_ok {
            return Err(bad("bad scheme"));
        }
        if rest.is_empty() {
            return Err(bad("missing host"));
        }
        if rest
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#' | ',' | '@' | '"' | '\''))
        {
            return Err(bad("an origin has no path, query, user or spaces"));
        }
        Ok(())
    }

    /// Parse a comma-separated origin list (`--remote-allow-origins`), e.g.
    /// `http://localhost:3000,https://example.com`. Whitespace around entries
    /// is trimmed; an empty value or an empty entry is an error.
    pub fn parse_origins(s: &str) -> Result<Vec<String>> {
        if s.trim().is_empty() {
            return Err(anyhow!(
                "--remote-allow-origins needs at least one origin, e.g. http://localhost:3000"
            ));
        }
        let list: Vec<String> = s.split(',').map(|p| p.trim().to_string()).collect();
        if list.iter().any(String::is_empty) {
            return Err(anyhow!("invalid --remote-allow-origins {s:?}: empty entry"));
        }
        for o in &list {
            Self::check_origin(o)?;
        }
        Ok(list)
    }

    /// Parse `WxH` / `W,H` / `W×H` (whitespace tolerated) into `(width, height)`.
    pub fn parse_size(s: &str) -> Result<(u32, u32)> {
        let norm = s.trim().to_ascii_lowercase();
        let parts: Vec<&str> = norm
            .split(|c| c == 'x' || c == ',' || c == '×' || c == '*')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .collect();
        let bad = || anyhow!("invalid window size {s:?}: expected WIDTHxHEIGHT, e.g. 1360x800");
        if parts.len() != 2 {
            return Err(bad());
        }
        let w: u32 = parts[0].parse().map_err(|_| bad())?;
        let h: u32 = parts[1].parse().map_err(|_| bad())?;
        if w == 0 || h == 0 {
            return Err(anyhow!(
                "invalid window size {s:?}: dimensions must be non-zero"
            ));
        }
        Ok((w, h))
    }

    /// Parse `X,Y` (whitespace tolerated) into `(x, y)`.
    pub fn parse_position(s: &str) -> Result<(i32, i32)> {
        let bad = || anyhow!("invalid window position {s:?}: expected X,Y, e.g. 0,0");
        let parts: Vec<&str> = s.split(',').map(str::trim).collect();
        if parts.len() != 2 {
            return Err(bad());
        }
        Ok((
            parts[0].parse().map_err(|_| bad())?,
            parts[1].parse().map_err(|_| bad())?,
        ))
    }

    /// The layer contributed by environment variables
    /// ([`ENV_WINDOW_SIZE`], [`ENV_WINDOW_POSITION`], [`ENV_HEADLESS`]).
    pub fn from_env() -> Result<LaunchConfig> {
        let mut c = LaunchConfig::default();
        if let Ok(v) = std::env::var(ENV_WINDOW_SIZE) {
            if !v.trim().is_empty() {
                let (w, h) = Self::parse_size(&v).map_err(|e| anyhow!("{ENV_WINDOW_SIZE}: {e}"))?;
                c.width = Some(w);
                c.height = Some(h);
            }
        }
        if let Ok(v) = std::env::var(ENV_WINDOW_POSITION) {
            if !v.trim().is_empty() {
                let (x, y) =
                    Self::parse_position(&v).map_err(|e| anyhow!("{ENV_WINDOW_POSITION}: {e}"))?;
                c.x = Some(x);
                c.y = Some(y);
            }
        }
        if let Ok(v) = std::env::var(ENV_HEADLESS) {
            c.headless = Some(matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            ));
        }
        Ok(c)
    }

    /// Resolve the effective launch config for `backend`: config file
    /// (`[launch]` then `[launch.<backend>]`) → environment → `overrides`
    /// (CLI flags / MCP args, highest precedence).
    pub fn resolve(
        home: &Path,
        backend: Backend,
        overrides: &LaunchConfig,
    ) -> Result<LaunchConfig> {
        let file = ConfigFile::load(home)?;
        let mut resolved = file
            .launch_for(backend)
            .merge(&Self::from_env()?)
            .merge(overrides);
        if let Some(dir) = &resolved.user_data_dir {
            resolved.user_data_dir = Some(Self::expand_home(dir));
        }
        resolved.validate()?;
        Ok(resolved)
    }
}

/// The `[launch]` table: defaults for every browser plus per-backend overrides.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LaunchSection {
    #[serde(flatten)]
    pub all: LaunchConfig,
    pub chrome: LaunchConfig,
    pub firefox: LaunchConfig,
    pub safari: LaunchConfig,
}

/// Contents of `<home>/config.toml`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigFile {
    pub launch: LaunchSection,
}

impl ConfigFile {
    /// Where the config file lives for a store rooted at `home`.
    pub fn path(home: &Path) -> PathBuf {
        home.join(CONFIG_FILE)
    }

    /// Load `<home>/config.toml`; a missing file is the default config, a
    /// malformed one is an error naming the path.
    pub fn load(home: &Path) -> Result<ConfigFile> {
        let path = Self::path(home);
        match std::fs::read_to_string(&path) {
            Ok(s) => Self::parse(&s).map_err(|e| anyhow!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ConfigFile::default()),
            Err(e) => Err(anyhow!("reading {}: {e}", path.display())),
        }
    }

    pub fn parse(s: &str) -> Result<ConfigFile> {
        toml::from_str(s).map_err(|e| anyhow!("{}", e.message()))
    }

    /// `[launch]` merged with `[launch.<backend>]`. Non-browser backends get
    /// the shared `[launch]` values only (they ignore them anyway).
    pub fn launch_for(&self, backend: Backend) -> LaunchConfig {
        let per = match backend {
            Backend::Chrome => &self.launch.chrome,
            Backend::Firefox => &self.launch.firefox,
            Backend::Safari => &self.launch.safari,
            _ => return self.launch.all.clone(),
        };
        self.launch.all.merge(per)
    }

    /// A commented starter file showing every launch key at its default.
    pub fn template() -> String {
        format!(
            r#"# agent-controller configuration.
# Browser launch settings apply when a browser is cold-started (chrome, firefox,
# safari). Precedence: [launch.<backend>] > [launch] > built-in defaults; the
# {ENV_WINDOW_SIZE} / {ENV_WINDOW_POSITION} / {ENV_HEADLESS}
# env vars and the --window-size / --window-position / --headless flags (and the
# chrome flags below) override this file.

[launch]
# Window size in logical pixels. Default {w}x{h} (a {aspect}:1 landscape window).
# Set only one and the other is derived at that same ratio.
width = {w}
height = {h}
# Window position (chrome/safari; firefox ignores it).
# x = 0
# y = 0
# Launch without a visible window (chrome/firefox; safari cannot).
# headless = false
# Extra browser command-line arguments (chrome/firefox).
# args = []

# Chrome-only hardening (firefox/safari ignore these). Defaults keep today's
# behaviour. They apply on cold start, except deny_downloads (every call).
# Profile folder (--user-data-dir). Default: the session's own isolated profile.
# Never a profile a running Chrome holds; avoid your everyday profile.
# user_data_dir = "~/agent-profiles/research"
# Refuse every download.
# deny_downloads = false
# disable_extensions = false
# disable_sync = false
# Origins allowed to open the DevTools socket. Default ["*"].
# remote_allow_origins = ["http://localhost:3000"]

# Per-backend overrides use the same keys:
# [launch.chrome]
# args = ["--disable-gpu"]
# [launch.firefox]
# headless = true
# [launch.safari]
# width = 1200
"#,
            w = DEFAULT_WIDTH,
            h = DEFAULT_HEIGHT,
            aspect = DEFAULT_ASPECT,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_landscape_at_aspect() {
        let (w, h) = LaunchConfig::default().window_size();
        assert_eq!((w, h), (DEFAULT_WIDTH, DEFAULT_HEIGHT));
        assert!(((w as f64 / h as f64) - DEFAULT_ASPECT).abs() < 0.01);
    }

    #[test]
    fn missing_dimension_is_derived_at_aspect() {
        let c = LaunchConfig {
            width: Some(1700),
            ..Default::default()
        };
        assert_eq!(c.window_size(), (1700, 1000));
        let c = LaunchConfig {
            height: Some(1000),
            ..Default::default()
        };
        assert_eq!(c.window_size(), (1700, 1000));
        let c = LaunchConfig {
            width: Some(1000),
            height: Some(1000),
            ..Default::default()
        };
        assert_eq!(c.window_size(), (1000, 1000));
    }

    #[test]
    fn merge_prefers_overlay_and_appends_args() {
        let base = LaunchConfig {
            width: Some(1000),
            height: Some(500),
            headless: Some(false),
            args: vec!["--a".into()],
            ..Default::default()
        };
        let over = LaunchConfig {
            width: Some(1360),
            headless: Some(true),
            args: vec!["--b".into()],
            ..Default::default()
        };
        let m = base.merge(&over);
        assert_eq!(m.width, Some(1360));
        assert_eq!(m.height, Some(500));
        assert_eq!(m.headless, Some(true));
        assert_eq!(m.args, vec!["--a", "--b"]);
    }

    #[test]
    fn parses_sizes_and_positions() {
        assert_eq!(LaunchConfig::parse_size("1360x800").unwrap(), (1360, 800));
        assert_eq!(
            LaunchConfig::parse_size(" 1360 , 800 ").unwrap(),
            (1360, 800)
        );
        assert_eq!(LaunchConfig::parse_size("1360X800").unwrap(), (1360, 800));
        assert!(LaunchConfig::parse_size("1360").is_err());
        assert!(LaunchConfig::parse_size("0x800").is_err());
        assert!(LaunchConfig::parse_size("wide").is_err());
        assert_eq!(LaunchConfig::parse_position("10,-20").unwrap(), (10, -20));
        assert!(LaunchConfig::parse_position("10").is_err());
    }

    #[test]
    fn toml_layers_per_backend_over_shared() {
        let f = ConfigFile::parse(
            r#"
[launch]
width = 1500
headless = false
args = ["--shared"]

[launch.chrome]
height = 600
args = ["--chrome-only"]

[launch.firefox]
headless = true
"#,
        )
        .unwrap();
        let chrome = f.launch_for(Backend::Chrome);
        assert_eq!(chrome.window_size(), (1500, 600));
        assert_eq!(chrome.headless, Some(false));
        assert_eq!(chrome.args, vec!["--shared", "--chrome-only"]);
        let firefox = f.launch_for(Backend::Firefox);
        assert_eq!(firefox.window_size(), (1500, 882));
        assert_eq!(firefox.headless, Some(true));
        assert_eq!(firefox.args, vec!["--shared"]);
        let safari = f.launch_for(Backend::Safari);
        assert_eq!(safari.window_size(), (1500, 882));
        // Non-browser backends get the shared values only.
        assert_eq!(f.launch_for(Backend::Mac).width, Some(1500));
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(ConfigFile::parse("[launch]\nwidht = 100\n").is_err());
        assert!(ConfigFile::parse("[lunch]\nwidth = 100\n").is_err());
    }

    #[test]
    fn template_parses_to_defaults() {
        let f = ConfigFile::parse(&ConfigFile::template()).unwrap();
        assert_eq!(
            f.launch_for(Backend::Chrome).window_size(),
            (DEFAULT_WIDTH, DEFAULT_HEIGHT)
        );
    }

    #[test]
    fn empty_and_missing_files() {
        assert_eq!(ConfigFile::parse("").unwrap(), ConfigFile::default());
        let dir = std::env::temp_dir().join(format!("ac-config-test-{}", std::process::id()));
        assert_eq!(ConfigFile::load(&dir).unwrap(), ConfigFile::default());
    }
    #[test]
    fn hardening_defaults_keep_todays_behaviour() {
        let c = LaunchConfig::default();
        assert_eq!(c.user_data_dir, None);
        assert!(!c.denies_downloads());
        assert!(!c.disables_extensions());
        assert!(!c.disables_sync());
        assert_eq!(c.remote_allow_origins_value(), "*");
        c.validate().unwrap();
    }

    #[test]
    fn toml_parses_hardening_keys_and_layers_them() {
        let f = ConfigFile::parse(
            r#"
[launch]
deny_downloads = true
disable_sync = true

[launch.chrome]
user_data_dir = "/tmp/ac-profile"
disable_extensions = true
remote_allow_origins = ["http://localhost:3000", "https://example.com"]
"#,
        )
        .unwrap();
        let c = f.launch_for(Backend::Chrome);
        assert_eq!(c.user_data_dir, Some(PathBuf::from("/tmp/ac-profile")));
        assert!(c.denies_downloads());
        assert!(c.disables_extensions());
        assert!(c.disables_sync());
        assert_eq!(
            c.remote_allow_origins_value(),
            "http://localhost:3000,https://example.com"
        );
        let ff = f.launch_for(Backend::Firefox);
        assert_eq!(ff.user_data_dir, None);
        assert!(ff.denies_downloads());
        assert!(!ff.disables_extensions());
        // Typos in the new keys are rejected like the old ones.
        assert!(ConfigFile::parse("[launch]\ndeny_download = true\n").is_err());
    }

    #[test]
    fn merge_overlays_hardening_keys() {
        let base = LaunchConfig {
            deny_downloads: Some(true),
            remote_allow_origins: Some(vec!["https://a.test".into()]),
            user_data_dir: Some("/a".into()),
            ..Default::default()
        };
        let over = LaunchConfig {
            deny_downloads: Some(false),
            disable_sync: Some(true),
            user_data_dir: Some("/b".into()),
            ..Default::default()
        };
        let m = base.merge(&over);
        assert_eq!(m.deny_downloads, Some(false));
        assert_eq!(m.disable_sync, Some(true));
        assert_eq!(m.disable_extensions, None);
        assert_eq!(m.user_data_dir, Some(PathBuf::from("/b")));
        assert_eq!(m.remote_allow_origins, Some(vec!["https://a.test".to_string()]));
    }

    #[test]
    fn parses_origin_lists() {
        assert_eq!(
            LaunchConfig::parse_origins("http://localhost:3000, https://example.com").unwrap(),
            vec!["http://localhost:3000", "https://example.com"]
        );
        assert_eq!(LaunchConfig::parse_origins("*").unwrap(), vec!["*"]);
        assert_eq!(
            LaunchConfig::parse_origins("chrome-extension://abcdef").unwrap(),
            vec!["chrome-extension://abcdef"]
        );
        for bad in [
            "",
            "   ",
            ",",
            "http://a.test,",
            "localhost:3000",
            "http://",
            "http://a.test/path",
            "http://a.test?x",
            "http://a b",
            "1http://a.test",
            "http://user@a.test",
            "http://a.test;rm -rf /",
        ] {
            assert!(
                LaunchConfig::parse_origins(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
        let e = LaunchConfig::parse_origins("").unwrap_err().to_string();
        assert!(e.contains("at least one origin"), "{e}");
    }

    #[test]
    fn validate_rejects_empty_or_bad_origin_lists_from_config() {
        let empty = LaunchConfig {
            remote_allow_origins: Some(vec![]),
            ..Default::default()
        };
        let e = empty.validate().unwrap_err().to_string();
        assert!(e.contains("at least one origin"), "{e}");
        let bad = LaunchConfig {
            remote_allow_origins: Some(vec!["".into()]),
            ..Default::default()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn validate_checks_the_profile_folder() {
        let tmp = std::env::temp_dir().join(format!("ac-udd-test-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        // An existing directory and a not-yet-created one are both fine.
        LaunchConfig::check_user_data_dir(&tmp).unwrap();
        LaunchConfig::check_user_data_dir(&tmp.join("new/profile")).unwrap();
        // A file is not a profile folder.
        let file = tmp.join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let e = LaunchConfig::check_user_data_dir(&file).unwrap_err().to_string();
        assert!(e.contains("not a directory"), "{e}");
        // Relative and empty paths are refused.
        let e = LaunchConfig::check_user_data_dir(Path::new("rel/profile"))
            .unwrap_err()
            .to_string();
        assert!(e.contains("absolute"), "{e}");
        assert!(LaunchConfig::check_user_data_dir(Path::new("")).is_err());
        // And validate() applies the same check.
        let c = LaunchConfig {
            user_data_dir: Some(file.clone()),
            ..Default::default()
        };
        assert!(c.validate().is_err());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn expands_a_leading_tilde() {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let got = LaunchConfig::expand_home(Path::new("~/profiles/x"));
        match home {
            Some(h) if !h.as_os_str().is_empty() => assert_eq!(got, h.join("profiles/x")),
            _ => assert_eq!(got, PathBuf::from("~/profiles/x")),
        }
        assert_eq!(
            LaunchConfig::expand_home(Path::new("/abs/~/x")),
            PathBuf::from("/abs/~/x")
        );
        assert_eq!(
            LaunchConfig::expand_home(Path::new("~other/x")),
            PathBuf::from("~other/x")
        );
    }
}
