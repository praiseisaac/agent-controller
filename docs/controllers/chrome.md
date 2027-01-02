# chrome controller

Controls Chrome over the **DevTools Protocol (CDP)**.

- Crate: `crates/chrome` (`agent-controller-chrome`)
- Backend id: `chrome`
- Session id: `chrome/<instance-name>` (`--session`, default `default`)

## No daemon needed

Unlike Firefox's BiDi, **CDP permits transient connections** and doesn't bind an
exclusive session to one socket. So each CLI invocation simply reconnects to the
persistent Chrome process — no daemon. This is the simplest browser backend.

## Transport & implementation

| Concern | Mechanism | File |
|---|---|---|
| CDP WebSocket client | multiplexed `{id,method,params}` → `{id,result}` | `src/cdp.rs` |
| Launch + target discovery | `--remote-debugging-port`, `GET /json` for the page ws | `src/launch.rs` |
| Navigate | `Page.navigate` + poll `document.readyState` | `src/lib.rs` |
| Snapshot / click | `Runtime.evaluate` (JS tagging `data-abf-ref`) | `src/lib.rs` |
| Type | `Input.insertText` (realistic: `Input.dispatchKeyEvent` per key) | `src/lib.rs` |
| Press | `Input.dispatchKeyEvent` (modifier bitmask + key codes) | `src/lib.rs` |
| Scroll | `Runtime.evaluate` `window.scrollBy` | `src/lib.rs` |
| Screenshot | `Page.captureScreenshot` → PNG | `src/lib.rs` |

Chrome is launched in its **own process group** so its many helper processes
don't keep the launching CLI's pipe/process-group alive.

## Prerequisites & setup

- Google Chrome installed (`/Applications/Google Chrome.app`), Chromium, or
  Chrome Canary — or set `$CHROME_BIN`. No permission prompts; launched
  automatically with an isolated `--user-data-dir`.

## Session / persistence model

`--session <name>` → isolated profile + a debug port. `@ref`s are the page's
`data-abf-ref` attributes. `runtime.endpoint` is the page WebSocket URL.

**Which port, and whose browser.** The session looks for its Chrome on the port
in its record (`config.port`), else on a hash of its name in 9400–9499. Two
names can hash to the same port, so a Chrome answering there is attached to
only if it is **this session's**: the pid in the session profile's
`SingletonLock` must equal the browser pid CDP reports
(`SystemInfo.getProcessInfo`). That match is the whole proof: the browser's
executable name is not checked, so a renamed build, `CHROME_BIN` pointing at
another Chromium, or a Linux binary replaced by an update still resumes. When
no live process holds the session's profile lock, the browser on the port
can't be ours and is not contacted at all.

- Port free → launch there.
- Port taken by another browser or program, this session's Chrome not running →
  launch on the next free port (`note:` on stderr) and record it in
  `config.port`; later calls go straight there.
- Port taken by another browser while this session's own Chrome still holds its
  profile → refused with an error (a second launch on that profile would just
  hand off to the running Chrome). Quit this session's Chrome and retry.
- Profile held but nothing answers yet (another call for this session is
  launching it) → waits up to 15 seconds (as long as a launch itself waits)
  for it to come up, then resumes it, or refuses if it never answers.
- After a cold start, the browser answering is checked again. If it is not the
  Chrome just started (a program grabbed the port in between), that new Chrome
  is stopped and the call errors; nothing is attached.
- The chosen port is saved to the session before Chrome is launched, and the
  pid as soon as it is up, so a slow launch, a later error or a second call
  made meanwhile finds this Chrome on the right port instead of refusing. If
  the launch times out, the Chrome it left holding the profile is stopped
  (never one that held the profile before the launch).

Records from older builds already hold `config.port` (the hash), so they get
the same ownership check; a record with none uses the hash. Where Chrome keeps
no `SingletonLock` (Windows), ownership is the browser pid CDP reports being
one this session launched (`runtime.pids`); a recorded port alone is not
trusted.

## Launch settings

On cold start the window is sized per the shared launch config (see
[session-management.md](../session-management.md#user-config-configtoml)):
default **1360x800**, a ~1.7:1 landscape window. Chrome gets
`--window-size=W,H` (plus `--window-position=X,Y` when set and `--headless=new`
when headless), and the bounds are pinned again over CDP
(`Browser.setWindowBounds`) right after launch. Extra `args` are appended to the
command line. A running Chrome is never resized on resume.

```sh
agent-controller --backend chrome --window-size 1600x900 use example.com
agent-controller --backend chrome --headless --session ci use example.com
```

### Hardening options

Five more launch settings let a caller lock the browser down. Each is a
`config.toml` key (in `[launch]` or `[launch.chrome]`), a global CLI flag, and an
MCP tool argument. **Every default keeps today's behaviour.** Only Chrome honours
them; firefox and safari ignore them (see the table below).

| config key | CLI flag | MCP arg | default | what it does |
|---|---|---|---|---|
| `user_data_dir = "/path"` | `--user-data-dir DIR` | `user_data_dir` | the session's own isolated profile | the Chrome profile folder (`--user-data-dir`) |
| `deny_downloads = true` | `--deny-downloads` | `deny_downloads` | `false` (downloads allowed) | refuse every download |
| `disable_extensions = true` | `--disable-extensions` | `disable_extensions` | `false` | pass `--disable-extensions` |
| `disable_sync = true` | `--disable-sync` | `disable_sync` | `false` | pass `--disable-sync` |
| `remote_allow_origins = ["http://localhost:3000"]` | `--remote-allow-origins A,B` | `remote_allow_origins` (`"A,B"`) | `*` | origins allowed to open the DevTools socket (`--remote-allow-origins`) |

```sh
agent-controller --backend chrome --session research \
  --deny-downloads --disable-extensions --disable-sync \
  --remote-allow-origins http://localhost:3000 use example.com
```

All of them except `deny_downloads` apply on **cold start only**, like the
window size. A later call on the same `--session` reuses the running Chrome
as-is, so to change them, quit that Chrome first. Each flag is passed to Chrome
as its own argv entry; nothing goes through a shell.

**Why tighten them.** Chrome is driven over its DevTools port, which gives full
control of the browser to whoever can connect.

- **`remote_allow_origins`.** With `*`, any web page the machine opens may try to
  open a WebSocket to the debugging port from JavaScript. Chrome then refuses
  only on Host checks. A list of origins makes Chrome reject a WebSocket whose
  `Origin` is not on it (it answers 403). agent-controller's own client sends no
  `Origin`, so it keeps working with any list. Accepts `*` or
  `scheme://host[:port]` entries, comma-separated; an empty value, a path, a
  query, a user part or spaces are errors.
- **`deny_downloads`.** A page the agent visits can't drop files on disk:
  executables, documents or anything else a person might later open.
- **`disable_extensions`.** Runs no extensions, so nothing third-party in the
  profile sees or changes the pages the agent drives.
- **`disable_sync`.** Turns off Chrome Sync, so the profile doesn't sync
  history, passwords, bookmarks or the agent's browsing with a Google account. It
  does not stop a page (or the agent) from signing in to Google; use a profile
  that has no account in it if that matters.

**`user_data_dir`: the profile folder.** By default every session gets an
isolated profile under the session store, and that stays the default. Set this
only to reuse a profile on purpose (for example, one kept signed in to a test
account). Rules:

- It must be an absolute path (a leading `~/` is expanded; on the CLI a relative
  path is taken from the current directory). It must be a directory or creatable,
  or the call fails with a clear error.
- **Never point it at a profile a running Chrome holds.** agent-controller
  refuses a folder whose `SingletonLock` names a running browser process:
  Chrome would hand the launch to that instance and the debugging port would
  never come up. When unsure, it treats the lock as held. A lock is stale, and
  does not block, only when its process is gone or its pid now belongs to a
  program that is clearly not a browser (a pid reused after a crash or reboot).
  A known Chrome/Chromium name, the file name of `$CHROME_BIN` (Brave, Edge and
  so on), a binary Linux marks `(deleted)` after an upgrade, and any name that
  looks like a browser all count as holders. The error names the lock file and
  says it can be removed if that pid isn't a browser.
- **Windows:** there is no `SingletonLock`. A `lockfile` in the folder counts as
  held (Chrome keeps it there while running). Its holder can't be identified, so
  a stale `lockfile` left by a crash blocks until you delete it.
- **Chrome's own default data folder is refused**, and so is anything inside it:
  `~/Library/Application Support/Google/Chrome` (and its Beta, Dev, Canary,
  "for Testing" and `Chromium` siblings) on macOS, `~/.config/google-chrome`
  (`-beta`, `-unstable`, `chromium`) on Linux, and `%LOCALAPPDATA%\Google\Chrome\User
  Data` (Beta, Dev, `Chrome SxS`, `Chromium`) on Windows. Chrome 136 and later
  ignore `--remote-debugging-port` there, and it is the person's everyday profile.
  The check runs before anything is written.
- **Avoid your everyday Chrome profile** even when it lives elsewhere. The agent
  gets full control of it: cookies, signed-in sessions, saved passwords, history.
  Use a profile made for automation.

**How `deny_downloads` holds.** CDP's `Browser.setDownloadBehavior` lasts only
while the connection that set it is open, and agent-controller connects afresh
on each command, so it cannot be the only layer. Two layers apply:

1. **On cold start**, agent-controller sets Chrome's `download_restrictions`
   preference to `3` (block all downloads) in the Preferences of the profile
   Chrome will open inside the folder. That profile is the `--profile-directory`
   you pass in `args`, else the folder's last-used profile (`profile.last_used`
   in `Local State`), else `Default`. When you didn't pass one, agent-controller
   adds `--profile-directory=<that profile>`, so Chrome opens exactly the profile
   it edited.
   This holds for the browser's whole life, between commands too. It records
   the value it replaced in `<profile>/.agent-controller-download-restrictions`.
   The next cold start of that profile without `deny_downloads` puts the old
   value back and removes the marker.
2. **On every call**, it also sends `Browser.setDownloadBehavior` `deny`. On a
   resumed session it does so only after confirming that the browser on the port
   is this session's: the pid in the session profile's `SingletonLock` must be
   the browser pid CDP reports (`SystemInfo.getProcessInfo`). If that can't be
   confirmed, it sends nothing, and:
   - when the call itself asks for denial (the flag, the MCP argument, or
     `config.toml`), the call **fails with an error**. A caller who asked for
     downloads to be refused never gets a silent success;
   - when only the session's record asks (an earlier launch denied downloads),
     the call goes on with a warning: on stderr for the CLI, and as an extra
     text item in the MCP tool result.

Once a session has denied downloads it keeps denying them on resume, flag or
not. Asking for `--deny-downloads` on a resume of a session launched without it
denies downloads **only while each command runs**; for full coverage, cold-start
with it.

Because the profile may be a person's real one, the preference write is careful:

- It never edits a profile a live Chrome holds; it refuses the launch instead.
- It edits the JSON text in place, so every other byte stays as it was, and it
  replaces the file atomically (temp file + rename).
- On a caller-chosen profile, a missing or unparsable `Default/Preferences` is
  an error, not a file made up for it. Start that profile once without
  `--deny-downloads` so Chrome creates one.
- When it changes a caller-chosen profile it gives a one-line notice saying so
  and how the value is restored: on stderr for the CLI, and as an extra text
  item in the MCP tool result, including an error result.
- If the profile's `Default/Preferences` is gone when the value would be
  restored (for example, the profile was reset), there is nothing to restore:
  the marker is removed and the launch goes on.
- It keeps the file's permissions (Chrome usually makes it `0600`).
- The notice names the profile it changed. The restore goes back to that same
  profile (recorded in the marker), even if another profile was used since.
- If the Preferences can't be parsed when the value would be restored (for
  example, a crash truncated it), the file is left alone and the launch goes on
  with a warning that names the marker file. With `deny_downloads` set, a file
  that can't be parsed is still an error.

On Windows there is no `SingletonLock` symlink, so the ownership check can't
confirm a resumed browser. A resumed call that asks for `deny_downloads` fails
there; a resume without it gets the warning, and the preference layer set at
cold start still blocks downloads.

| option | chrome | firefox | safari |
|---|---|---|---|
| `user_data_dir` | yes | ignored (it always uses its own per-session profile) | ignored |
| `deny_downloads` | yes | ignored | ignored |
| `disable_extensions` | yes | ignored | ignored |
| `disable_sync` | yes | ignored | ignored |
| `remote_allow_origins` | yes | ignored (it already limits connections with `--remote-allow-hosts localhost,127.0.0.1`) | n/a |

## Realistic input

`AGENT_CONTROLLER_REALISTIC=1` drives the page the way a person would, for demos
and for recordings someone watches (`src/realistic.rs`). Unset or `0`, every
verb is today's instant input.

| Verb | Realistic | Instant (default) |
|---|---|---|
| click | finds the element, glides a pointer to near its centre with `Input.dispatchMouseEvent` (a curved, eased path with a small wobble; a move over 120 px overshoots by 4-10 px and settles back), waits 120-280 ms, presses and releases | `el.click()` in the page |
| type | one key at a time (`Input.dispatchKeyEvent`), in uneven bursts with a longer gap after spaces, symbols and each burst; a character with no key is inserted as text | `Input.insertText` |
| press | holds the key 25-90 ms | down and up at once |

A drawn cursor (13x17 px, an orange ring on each click) is put into every
document (`Page.addScriptToEvaluateOnNewDocument`, and drawn again after each
call), so a screencast of the tab shows the pointer. It is `aria-hidden`,
`pointer-events:none`, `inert` and has no role, so snapshots and `@ref`s never
include it. It hides when a mouse move the driver did not make comes in. Its
script runs in an isolated world (`agent-controller-cursor`), never the page's:
the page sees the two elements and no global or function. Its state (whether
the driver is moving, where it is) is on the element, since each call is a new
CDP session and so a new world. The
pointer's last place is kept in the session folder (`pointer.json`), so the next
call glides on from there. Nothing brings the window to the front.

`AGENT_CONTROLLER_REALISTIC_SEED=<n>` fixes the timings, for reproducible demos.

## Capabilities

| eval | network | menus | coordinates | screenshot |
|---|---|---|---|---|
| ✓ | ✓ | ✗ | ✓ | ✓ |

## Commands & examples

```sh
agent-controller --backend chrome use example.com
agent-controller --backend chrome snapshot
agent-controller --backend chrome click @e2
agent-controller --backend chrome click "css:#search"
agent-controller --backend chrome type "hello"
agent-controller --backend chrome press "Cmd+A"
agent-controller --backend chrome screenshot page.png
agent-controller --backend chrome --session work use github.com
```

## Limitations & troubleshooting

- **Chrome not found** → install Chrome or set `$CHROME_BIN`.
- If launched alongside your everyday Chrome, this uses a separate profile/port,
  so it won't touch your normal browsing session.
- Network interception (`Network.*`) is available in CDP but not yet exposed as a
  `Controller` verb.
