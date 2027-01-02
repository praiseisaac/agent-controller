# firefox controller

Controls Firefox over **WebDriver BiDi** (the modern, standardized bidirectional
protocol). Vendored from `agent-browser-firefox`.

- Crate: `crates/firefox` (`agent-controller-firefox`)
- Backend id: `firefox`
- Session id: `firefox/<instance-name>` (`--session`, default `default`)

## Why a daemon

A BiDi session is **bound to its WebSocket connection** — when the connection
closes, Firefox ends the session and a fresh connection cannot reclaim it (it
hits "maximum number of active sessions"). Since each CLI invocation is ephemeral,
a long-lived **daemon** owns the WebSocket + session for the browser's lifetime;
CLI invocations are thin clients over a localhost TCP socket.

```
CLI (FirefoxController)  ──line-JSON over localhost TCP──▶  firefox daemon  ──BiDi ws──▶  Firefox
   navigate/snapshot/...                                  owns BidiSession            (isolated profile)
```

## Transport & implementation

| Concern | Mechanism | File |
|---|---|---|
| Daemon (owns ws + session) | `agent-controller __firefox-daemon` (hidden), localhost-TCP server | `src/daemon.rs`, `src/ipc.rs` |
| BiDi WebSocket client | multiplexed id/oneshot routing | `src/bidi/client.rs` |
| BiDi session ops | navigate/evaluate/screenshot/input | `src/bidi/session.rs` |
| Launch + endpoint discovery | `--remote-debugging-port`, poll TCP, isolated profile | `src/launch.rs` |
| Snapshot / click | injected JS tagging `data-abf-ref` (via `eval`) | `src/lib.rs` |

The daemon exposes thin ops (`navigate`, `eval`, `type`, `press`, `scroll`,
`screenshot`); the controller builds the snapshot/click JS and calls `eval`.

## Prerequisites & setup

- Firefox installed (Nightly / Developer Edition / stable, or `$FIREFOX_BIN`).
  Resolved automatically; no permission prompts.
- No manual setup. The daemon + an isolated automation profile are created on
  first use (telemetry/first-run/update nags disabled via a generated `user.js`).

## Session / persistence model

`--session <name>` → an isolated profile + a debug port + a daemon, all under
the session dir. Multiple named instances coexist
(`--session work`, `--session personal`). `@ref`s are the page's `data-abf-ref`
attributes (persist in the live DOM across invocations), so no `refs.json` cache.
`runtime.endpoint` is the daemon socket.

**Which ports, and whose daemon.** The daemon address and BiDi port come from
the session record (`config.daemon`, `config.port`), else from hashes of the
name (daemon 9700–9799, BiDi 9300–9399). Two names can hash to the same ports,
so the daemon answers `ping` with whose it is: session name, profile folder and
BiDi port. The CLI uses a daemon only when the name and profile folder match
(the profile path is unique per session store).

- Another session's daemon on the address → this session starts its own daemon
  and Firefox on free ports (`note:` on stderr) and records both.
- A daemon from an older agent-controller (its `ping` carries no identity) →
  refused: it can't say whose it is. Quit the Firefox it drives (the daemon
  exits with it) and retry.
- The daemon takes its address before launching Firefox, so when two
  colliding sessions start together the loser fails before any Firefox exists.
  It only ever launches Firefox; it never attaches to a browser already on its
  BiDi port (that is an error). If Firefox starts but the BiDi session can't
  be set up, the daemon stops that Firefox instead of leaving it on the profile.
- No daemon of ours, but this session's Firefox still runs on its profile (the
  daemon was killed or crashed) → refused with that Firefox's pid and profile:
  a second Firefox can't open the profile, so quit that one and retry.
- The profile path in the identity is absolute and canonical, so two projects
  with a relative store (`AGENT_CONTROLLER_HOME=.ac`) never match each other.

Records from older builds already hold `config.port` and `config.daemon` (the
hashes), so they get the same identity check; a record without them uses the
hashes.

## Launch settings

On cold start the window is sized per the shared launch config (see
[session-management.md](../session-management.md#user-config-configtoml)):
default **1360x800**, a ~1.7:1 landscape window. The CLI resolves the settings
and hands them to the daemon (`--launch <json>`), which launches Firefox with
`--width W --height H` (and `--headless` when headless) plus any extra `args`.
Firefox has no launch-time position flag, so `x`/`y` are ignored. A running
Firefox is never resized on resume.

```sh
agent-controller --backend firefox --window-size 1600x900 use example.com
agent-controller --backend firefox --headless --session ci use example.com
```

## Capabilities

| eval | network | menus | coordinates | screenshot |
|---|---|---|---|---|
| ✓ | ✓ | ✗ | ✓ | ✓ |

## Commands & examples

```sh
agent-controller --backend firefox use example.com     # launches Firefox + navigates
agent-controller --backend firefox snapshot
agent-controller --backend firefox click @e2           # by ref
agent-controller --backend firefox click "Learn more"  # by text
agent-controller --backend firefox click "css:#submit" # by CSS selector
agent-controller --backend firefox type "query"
agent-controller --backend firefox press Enter
agent-controller --backend firefox screenshot page.png
agent-controller --backend firefox --session work use github.com   # second instance
```

## Limitations & troubleshooting

- **Daemon lifecycle:** the daemon is `current_exe`. If you reinstall the binary
  while a daemon runs, the old daemon keeps the old binary; `pkill -f
  __firefox-daemon` to refresh. (See the repo's install note about `rm`+`cp`.)
- **Daemon not ready** → check `/tmp/agent-controller/firefox-daemon-<name>.log`.
- Network interception / console logs exist in the vendored session but aren't
  exposed as `Controller` verbs yet.
