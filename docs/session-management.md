# Session management — design overview

## Goal

Give `agent-controller` **persistent, auto-resuming sessions, one per controllable
item**. A session is not an arbitrary name you invent — it *is* the item: a
specific simulator (by UDID), a specific browser instance (by profile), a mac app
(by bundle id). Re-running against the same item resumes its session. Each session
owns its config, its live backend process, its `@ref` cache, and its **artifacts**
(screenshots, pulled/pushed files, logs).

Today the only persisted state is the ios-sim ref cache in the temp dir; this
generalizes it into a first-class, per-item store.

## Session identity = backend + instance key

The session id is `"<backend>/<instance-key>"`, where the instance key is whatever
naturally and stably identifies one item of that type:

| Backend  | Instance key                | Resolves from |
|----------|-----------------------------|---------------|
| ios-sim  | simulator **UDID**          | `--udid`, else the single booted sim |
| mac      | app **bundle id** (or pid)  | `--app` / bundle id |
| chrome   | **profile/instance name**   | `--session` (default `default`) → isolated profile + debug port |
| firefox  | **profile/instance name**   | `--session` (default `default`) |
| safari   | **instance name**           | `--session` (default `default`) |

Items with a natural identity (a sim UDID, a mac bundle id) need no naming — the
session is intrinsic and resumes automatically. Items you can run many of
(browsers) take an instance name that maps to an isolated profile, so
`--session work` and `--session personal` are two separate, independently
resumable Chrome sessions. The factory derives the id *before* touching disk
(e.g. resolves the booted UDID), so the right session dir is found deterministically.

## Where it lives

Resolution order (first match wins): `--home`/`AGENT_CONTROLLER_HOME` → a
project-local `.agent-controller/` found by walking up from cwd (like `.git`) →
`~/.agent-controller/`.

```
.agent-controller/
├── config.toml
└── sessions/
    ├── ios-sim/
    │   └── ABE64737-51F2-.../          # one dir per simulator
    │       ├── session.json            # source of truth
    │       ├── refs.json               # last snapshot: @ref → element
    │       ├── screenshots/            # capture history, timestamped
    │       ├── files/                  # files pulled from / pushed to the device
    │       └── companion.log
    ├── chrome/
    │   ├── default/
    │   │   ├── session.json
    │   │   ├── refs.json
    │   │   ├── screenshots/
    │   │   ├── downloads/
    │   │   ├── profile/                # the isolated browser profile
    │   │   └── daemon.log
    │   └── work/...
    ├── firefox/<instance>/...
    └── mac/com.apple.Preferences/...
```

`sessions ls` reads `sessions/*/*/session.json` (grouped by type) — no index file
to drift.

## What a session records

```jsonc
// sessions/ios-sim/<udid>/session.json
{
  "id": "ios-sim/ABE64737-51F2-...",
  "backend": "ios-sim",
  "target": "ABE64737-51F2-...",          // udid | url | bundle-id | app
  "created_at": 1733180000,
  "last_used_at": 1733180500,
  "runtime": {                             // how to re-attach to the live backend
    "endpoint": "http://127.0.0.1:11423",  // companion gRPC / daemon socket
    "pids": [70123],                        // processes WE manage
    "alive": true
  },
  "config": { "grpc_port": 11423 },         // backend-specific, opaque to core
  "last": { "screen": "Settings ▸ General", "snapshot_at": 1733180500 },
  "artifacts": { "screenshots": 12, "files": 3 }  // counts/breadcrumbs
}
```

`config` is an opaque `serde_json::Value` to core — each backend defines its shape
(ios-sim: gRPC port; browsers: the debug port actually in use plus the `launch`
settings the running browser was started with; mac: pid/bundle). See "Ports"
below for how the port is chosen and checked.

## User config (`config.toml`)

`<home>/config.toml` (next to `sessions/`) holds user settings; today that is
browser **launch settings**: the window geometry, headless mode, and extra
command-line args a browser is cold-started with (chrome, firefox, safari).
`agent-controller config init` writes a commented template, `config show` prints
the effective values per browser, `config path` prints the location.

```toml
[launch]            # every browser
width = 1360        # default 1360x800 — a ~1.7:1 landscape window
height = 800        # set only one and the other is derived at that ratio
# x = 0             # position (chrome/safari; firefox ignores)
# y = 0
# headless = false  # chrome/firefox; safari cannot
# args = []         # extra browser CLI args (chrome/firefox)

# Chrome-only hardening; firefox/safari ignore these. Defaults keep today's
# behaviour. See docs/controllers/chrome.md "Hardening options".
# user_data_dir = "~/agent-profiles/research"  # default: per-session isolated profile
# deny_downloads = false                       # true: refuse every download
# disable_extensions = false                   # true: --disable-extensions
# disable_sync = false                         # true: --disable-sync
# remote_allow_origins = ["http://localhost:3000"]  # default "*"

[launch.chrome]     # per-backend overrides, same keys; args concatenate
args = ["--disable-gpu"]
[launch.firefox]
headless = true
```

Precedence, lowest to highest: built-in defaults → `[launch]` → `[launch.<backend>]`
→ env (`AGENT_CONTROLLER_WINDOW_SIZE=WxH`, `AGENT_CONTROLLER_WINDOW_POSITION=X,Y`,
`AGENT_CONTROLLER_HEADLESS=1`) → per-call flags (`--window-size`,
`--window-position`, `--headless`; MCP `window_size` / `headless` args). The
factory resolves this once per invocation into `Options.launch`, so backends
never read the file or environment. Unknown keys are an error, not ignored.

The Chrome hardening keys have matching flags (`--user-data-dir DIR`,
`--deny-downloads`, `--disable-extensions`, `--disable-sync`,
`--remote-allow-origins A,B`) and MCP args (`user_data_dir`, `deny_downloads`,
`disable_extensions`, `disable_sync`, `remote_allow_origins`). They have no
environment variables. Defaults and why one would set each:

| key | default | set it to |
|---|---|---|
| `user_data_dir` | the session's own isolated profile | reuse a profile made for automation. Never one a running Chrome holds (refused); Chrome's own default data folder is refused too; avoid your everyday profile, since the agent gets its cookies and saved logins |
| `deny_downloads` | `false` | stop pages from putting files on disk. Holds between commands (a profile preference set on cold start) and is re-sent over CDP on each call; a resumed call that asks for it fails if the browser can't be confirmed as the session's |
| `disable_extensions` | `false` | keep third-party extensions in the profile away from the pages the agent drives |
| `disable_sync` | `false` | turn off Chrome Sync, so the profile doesn't sync with a Google account (it does not prevent signing in to Google) |
| `remote_allow_origins` | `*` | limit which web origins may open the DevTools socket; `*` lets any page try |

A bad value is an error, not ignored: a relative or non-directory
`user_data_dir`, an empty `remote_allow_origins`, or an entry that is not `*` or
`scheme://host[:port]`.

Launch settings apply only when a browser is **cold-started**; a resumed session
keeps its running window as-is (its `session.json` records the `launch` values
it started under). The exception is `deny_downloads`: it is applied on every
call, and once a session has denied downloads it keeps denying them.

## Artifacts are filed per session

The store hands each backend per-session artifact directories, and the default
output paths point there:

- **Screenshots** — `screenshot` with no path writes
  `sessions/<backend>/<key>/screenshots/<timestamp>.png` and returns the path
  (and in `--json`). A `--path` still overrides. So capture history accrues per
  item automatically.
- **Files** — backends that can move files (ios-sim `pull`/`push`, browser
  downloads) land them in the session's `files/` (or `downloads/`).
- **refs.json / logs** — the `@ref` cache and backend process log live here too.

Core API:

```rust
impl SessionStore {
    fn screenshots_dir(&self, id: &str) -> PathBuf;  // ensured to exist
    fn files_dir(&self, id: &str) -> PathBuf;
    fn refs_path(&self, id: &str) -> PathBuf;
    fn log_path(&self, id: &str) -> PathBuf;
}
```

## Core API

```rust
pub struct SessionStore { home: PathBuf }
impl SessionStore {
    pub fn discover() -> Result<Self>;            // applies the resolution order
    pub fn load(&self, id: &str) -> Result<Option<SessionRecord>>;
    pub fn save(&self, rec: &SessionRecord) -> Result<()>;   // atomic: temp + rename
    pub fn list(&self) -> Result<Vec<SessionRecord>>;        // walks sessions/*/*
    pub fn remove(&self, id: &str) -> Result<()>;            // record + artifacts
    pub fn lock(&self, id: &str) -> Result<SessionLock>;     // per-session advisory flock
    // + the artifact-path helpers above
}
```

Writes are atomic (temp + rename); mutations take a per-session lock so concurrent
invocations on the *same* item don't race, while different items never block.

## How it plugs into the trait + factory

`Controller` stays pure (UI actions). Persistence wraps it:

```rust
#[async_trait]
pub trait BackendFactory {
    fn backend(&self) -> Backend;
    /// Derive the session id from inputs WITHOUT spawning (e.g. resolve booted udid).
    async fn session_id(&self, opts: &Options) -> Result<String>;
    /// Resume if runtime is live, else cold-start; update runtime in `rec`.
    async fn open(&self, rec: &mut SessionRecord, store: &SessionStore)
        -> Result<Box<dyn Controller>>;
}
```

`factory::create` becomes session-aware:

```
discover store
  → backend.session_id(opts)            // "ios-sim/<udid>" or "chrome/work"
  → store.load(id)  (or new record)
  → backend.open(&mut rec, &store)      // reuse live process, or spawn + record
  → store.save(rec)  → Box<dyn Controller>
```

The controller carries a `SessionHandle { store, id }` so it writes breadcrumbs as
it works: `snapshot()` → `refs.json` + `last.snapshot_at`; `screenshot()` →
`screenshots/`; every command bumps `last_used_at`.

## Ports: chosen, recorded, owned

Every backend that keeps a server between calls listens on a local port:
Chrome's CDP port, Firefox's BiDi port and its daemon, `safaridriver`, ios-sim's
`idb_companion`. A session's **first choice** is a hash of its name (UDID for
ios-sim) into a small block. A hash can collide: two different names can land
on the same port. So:

- **Whatever answers on a port is never assumed to be this session's.** Each
  backend proves ownership before attaching (table below). A server it can't
  prove is left alone: nothing is sent to it beyond the probe.
- **Cold start on a taken port picks another one** (`core::ports::choose_port`:
  the next free port in the block, then any port the OS gives). It prints a
  `note:` naming both ports.
- **The port in use is recorded** in `session.json` (`config.port`; ios-sim
  `config.grpc_port`; Firefox also `config.daemon`), and later calls look there
  first. A port is saved as soon as its server starts, so a call that fails
  later (or is interrupted) leaves a server the next call finds, not a
  stranded one. Records from older builds already hold a port (the hash), so
  they get the same ownership check; a record with no port uses the hash.
- **"Free" means nothing binds or answers on 127.0.0.1**: a bind alone misses
  a server on the wildcard address on macOS (`SO_REUSEADDR`), so a connect is
  tried too.

| backend | ports | ownership proof | when it can't be proven |
|---|---|---|---|
| chrome | CDP, 9400–9499 | the pid in the session profile's `SingletonLock` is the browser pid CDP reports (`SystemInfo.getProcessInfo`). If no live Chrome holds the profile, the browser on the port is not contacted at all | refuses if this session's own Chrome is still alive (a second launch on its profile would hand off to it); otherwise cold-starts on a free port. Waits up to 15 s first when its profile is held but the port is silent (a launch in progress). Windows (no `SingletonLock`): the CDP browser pid must be one in the session's `runtime.pids` |
| firefox | BiDi 9300–9399, daemon 9700–9799 | the daemon answers `ping` with its session name, profile folder and BiDi port; the name and profile must match | another session's daemon: start our own on free ports. A daemon from an older build (no identity), or this session's Firefox still running after its daemon died: refused, naming that Firefox |
| safari | safaridriver 9500–9599 (9599 is `doctor`'s probe) | the stored WebDriver `sessionId` is alive there (only this session knows it), or the safaridriver there is the pid this session spawned on its recorded port | start our own safaridriver on a free port |
| ios-sim | companion 11000–11999 | the companion's `describe` reports this simulator's UDID | start a companion for this simulator on a free port |

Widening the blocks would only make collisions rarer; the ownership check is
what makes them harmless.

## Liveness & reuse (the payoff)

`runtime.endpoint`/`pids` let a new invocation **re-attach to the already-running
backend** rather than cold-starting:

- ios-sim: probe the recorded gRPC port (else the UDID hash); reuse if the
  companion there serves this UDID, else spawn one on a free port and record it.
- browsers (later): recorded daemon socket/pid, mirroring agent-browser-firefox's
  instance registry, plus the isolated `profile/` under the session.

`sessions prune` reconciles dead `pids`/`endpoint`s (mark `alive:false` or remove
with `--max-age`).

## CLI surface

```
# globals
--session <name>   # only meaningful for multi-instance backends (browsers); default "default"
--udid <udid>      # ios-sim instance selector
--app <bundle>     # mac instance selector
--backend <name>   --home <dir>

# management
agent-controller sessions                  # ls grouped by type: backend/key · target · alive · last-used
agent-controller session show <id>
agent-controller session rm   <id>         # removes record + artifacts
agent-controller session prune [--max-age 7d]
agent-controller session path <id>         # print the session dir (for scripting)
```

`use <target>` updates the current session's `target`. Two simulators or two named
browser profiles are fully independent sessions with their own live process, ref
cache, and artifact history.

## What changes in the current code

- **new** `core::session` (`SessionStore`, `SessionRecord`, `Runtime`,
  `SessionLock`, artifact-dir helpers).
- **ios-sim**: implement `BackendFactory` (`session_id` = `ios-sim/<resolved-udid>`);
  move the temp-dir ref cache to `store.refs_path(id)`; default screenshots into
  `store.screenshots_dir(id)`; record companion port/pid in `runtime`.
- **app**: session-aware `factory::create`; `--session`/`--home`/`--app` globals;
  `sessions`/`session` subcommands; a `Backend → &dyn BackendFactory` registry.

## Non-goals / cautions

- No secrets in `session.json` (targets/URLs only).
- Per-session locks, never global — different items never block each other.
- Project-local discovery is opt-in via a present `.agent-controller/` dir.
- `session rm` deletes artifacts too — confirm or require `--force`.
```
