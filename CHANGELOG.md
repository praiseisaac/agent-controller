# Changelog

All notable changes to `agent-controller` are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/); versions follow
[Semantic Versioning](https://semver.org/) (pre-1.0: minor bumps may break).

The running binary reports its version with `agent-controller --version`
(`version --json` for a machine-readable record with git commit + build date).

## [Unreleased]

### Fixed
- **chrome: a browser that crashed between calls is said, recovered once, and
  logged.** A renderer killed between two calls (macOS does this under memory
  pressure and leaves no crash report) used to leave the next call on a dead
  page, where every command hung or the tab read as blank. A Chrome that died
  whole was relaunched at `about:blank` without a word. Now the next call:
  - sees a crashed renderer (`Inspector.targetCrashed`, which a crashed page
    sends in reply to `Inspector.enable` and a busy one does not), reloads it,
    and prints `agent-controller: renderer crashed, reloaded <url>`;
  - sees a browser that is gone though the session used it within 10 min,
    relaunches it at the page's last URL, and prints
    `agent-controller: browser exited, relaunched at <url>`;
  - appends `{"at","kind","url"}` to the session's `crashes.jsonl`;
  - on a second crash within 10 min still recovers, then fails the call with
    `browser crashed again within 10 min (…): environment, not the app`.
  Which browser starts, and its flags, are unchanged. The session record also
  keeps the page's URL and when it was last used (`config.url`, `config.seen`).
  Only an http, https or file URL is ever restored, and `crashes.jsonl` is
  opened with `O_NOFOLLOW` and mode 0600.

### Added
- **chrome: a headless-only browser, `$AGENT_CONTROLLER_HEADLESS_CHROME_BIN`.**
  A headless launch runs it when it is set and the file exists (before
  `$CHROME_BIN` and the installed Chrome); a headed launch never reads it.
  Point it at Chrome for Testing's `chrome-headless-shell`: on macOS each launch
  of `/Applications/Google Chrome.app` leaves a code-sign clone of the whole app
  (~2.2 GiB) under `/private/var/folders/…/X/com.google.Chrome.code_sign_clone/`
  that is never removed; the headless shell leaves none. A set but missing path
  falls back to today's choice.

### Security
- **An `@ref` is only letters, digits, `_` or `-`** (1–64). `Locator::parse`
  now returns `Result` and refuses any other ref, and the CLI and MCP parse the
  locator before a backend is created, so a bad ref fails before anything
  starts and no backend receives it. chrome, firefox and safari also check a
  `Locator::Ref` they are handed directly before splicing it into page JS or a
  selector. The error is `not an @ref: …`. Snapshots' refs (`e12`) are
  unaffected.
  `Locator` no longer derives `Deserialize`, so nothing can build a `Ref`
  past `parse`.

### Added
- **Chrome: `select <locator> <value|label>`** (MCP tool `select`,
  `capabilities.select`). Chooses an option of a native `<select>` in-band:
  the options are read, one is picked by value, then label, then either
  ignoring case (ambiguous, unknown or disabled choices fail, listing the
  options), it is set by index, and `input` then `change` fire, bubbling. The
  browser's option popup, which nothing in the page can pick from, is never
  opened. Other backends report `select: false` and return an error.

### Fixed
- **ios-sim builds without an installed protoc.** Its build script compiles
  `idb.proto` with the protoc bundled by `protoc-bin-vendored` (3.3, protoc
  36.2) unless `PROTOC` names one, so a broken Homebrew protoc (abseil
  upgraded under protoc 29.3) no longer fails the build. An explicit, non-empty
  `PROTOC` still wins. The descriptor set for `idb.proto` is byte-identical
  from Homebrew's protoc 35.0 and the bundled 36.2, so the generated code is
  unchanged.
  The bundled protoc sits behind the `vendored-protoc` feature (on by default,
  on both `agent-controller` and `agent-controller-ios-sim`): a build with
  `--no-default-features` leaves its prebuilt binaries out of the dependency
  graph, and then needs `PROTOC`.
- **A click works on an SVG element.** `click @ref`, `css:`, a label or a role
  threw `el.click is not a function` on an SVG `<path>`, `<circle>` or `<g>`
  (`click()` exists only on HTML elements), in chrome, firefox and safari.
- **Chrome clicks are trusted, fast input.** Every chrome click (ref, css,
  label, role, point) is now real mouse input, `Input.dispatchMouseEvent`
  (move, press, release), so the page sees `isTrusted` events, as from a
  person. One evaluate first finds the element, scrolls it to the centre
  without animation, and hit-tests (`elementFromPoint`, through open shadow
  roots) that its centre, else one of four inner points, reaches it or a
  descendant; then the three events, no waits. A click used to be an
  untrusted script event that took up to 1.5 s, so a re-render during it
  could lose it.
- **A click on a disabled target fails clearly.** chrome refuses an element
  that is `aria-disabled="true"` (or inside one) with `target is
  aria-disabled`, and a `:disabled` one with `target is disabled`, where it
  used to do nothing silently. It also names why else it cannot press:
  `target is covered by <div#modal>`, `target has no size`, `target is
  outside the viewport`.
- firefox and safari, with no trusted input path here, dispatch the press
  sequence a person's makes — `pointerdown`, `mousedown`, `pointerup`,
  `mouseup`, `click`, bubbling and composed, with `clientX/Y` at the
  element's centre (`agent_controller_core::dom`) — so HTML and SVG both
  take it; a cancelled `pointerdown` drops the mouse events, as in a browser.
- **Chrome: a session never drives another program's browser.** A session's
  DevTools port is a hash of its name into 9400–9499, so two names can share
  one, and `open` reused whatever answered `/json/version` there. Now a port is
  reused only when the browser on it reports the browser target path the
  session recorded at launch (`config.browser`), or the port's listener runs
  with the session's `--user-data-dir`; a port anything else holds is skipped
  (the next one in the range is tried) and never connected to. At launch the
  endpoint counts only when the port's listener is the Chrome just spawned;
  with no `lsof` to read it, the launch fails closed. `lsof` and `ps -ww` run
  by absolute path only, and a profile folder holding ` --` is refused.
  Nothing reads `DevToolsActivePort`, which Chrome 158 does not write for a
  fixed `--remote-debugging-port`. The port a session launched on is kept in
  `config.port` and tried first next time. A launch whose Chrome exits, or
  whose port answers as another program, fails at once with the port and its
  holder (`pid … (command, profile …/name/profile)`: the profile's last two
  parts only, never the home folder's path).

### Changed
- **Chrome: the realistic cursor runs in an isolated world.** Its script and
  state are no longer in the page's main world (`window.__acCursor`,
  `__acDriving`, `__acCursorAt` are gone): the overlay runs in the
  `agent-controller-cursor` world, and what it shares between calls is on the
  cursor element (`data-driving`). The page sees only the two `aria-hidden`
  elements.

### Added
- **Chrome: realistic input (`AGENT_CONTROLLER_REALISTIC=1`).** Clicks glide a
  pointer along a curved, eased path (long moves overshoot and settle) and wait
  a short beat before pressing with real mouse events; typing comes one key at a
  time in an uneven rhythm; a drawn cursor, hidden from snapshots, shows in a
  screencast and hides when the person's own pointer moves. Off by default, and
  off is the instant input it was. `AGENT_CONTROLLER_REALISTIC_SEED` fixes the
  timings.
- **`AGENT_CONTROLLER_BUILD_SHA`.** A build of source vendored into another
  repository names its commit with this variable. `git` is not asked, so the
  binary reports the vendored commit, not the host repository's. Anything but
  7-40 lowercase hex digits fails the build.
- **`AGENT_CONTROLLER_DISCLAIM=1` (at build time): the grants it uses are its own.**
  macOS judges Accessibility and Screen Recording on a process's *responsible*
  process. Started by an orchestrator's session, that is whatever launched the
  session, whose grant covers every process the session runs. A binary built
  with this variable runs every call again with responsibility disclaimed, except
  a closed list that touches no grant (`version`, `sessions`, `session`,
  `config`), so the grant is agent-controller's own, at its own path. A call
  added later disclaims too, unless it is added to that list. The decision is fixed when the binary
  is built, never at run time. The loop guard is the state itself: a re-run that
  is still not responsible for itself, or a caller that presets the marker, is
  refused and nothing runs. Without the variable, nothing changes. Hidden
  `__responsibility` prints whose grant a call would use (a read).
- **`doctor --no-prompt`.** Reads the permissions `--backend` needs and never
  asks for anything: preflight calls only (`AXIsProcessTrusted` with no options,
  `CGPreflightScreenCaptureAccess`). It makes no request, does not open System
  Settings, and brings up no window. Each check not run is listed as skipped,
  with why. The Safari Remote Automation probe opens a Safari window, so it runs
  only with `--probe-safari`. `--json` prints `{backend, prompted: false, checks,
  skipped, ready}`. For callers running unattended (test runners,
  orchestrators). The plain `doctor` is unchanged.

## [0.2.0] - 2026-09-24

### Added
- **Browser launch settings.** chrome/firefox/safari cold-start in a 1360x800
  (~1.7:1) window by default. Configurable via `<home>/config.toml`
  (`[launch]`, `[launch.<backend>]`), env (`AGENT_CONTROLLER_WINDOW_SIZE`,
  `AGENT_CONTROLLER_WINDOW_POSITION`, `AGENT_CONTROLLER_HEADLESS`), and flags
  (`--window-size`, `--window-position`, `--headless`; MCP `window_size` /
  `headless`). One configured dimension derives the other at 1.7:1.
- `config show|init|path` subcommands.
- **Versioning.** `--version` / `version` print the semver, git commit (with
  `-dirty`), build date and platform; `version --json` and `status --json`
  carry the same; the MCP `serverInfo` includes `git` and `build_date`.
  Release procedure in `CONTRIBUTING.md`.

### Changed
- `session.json` for browser sessions records the `launch` settings the running
  browser was started with.
- Workspace version bumped from 0.1.0 to 0.2.0.

## [0.1.0] - 2026-06-05

Initial release: the backend-agnostic `Controller` trait + factory + session
store; `mac`, `ios-sim`, `firefox`, `chrome`, `safari`, `android-emu`, `windows`
backends; CLI (`use/snapshot/click/type/press/scroll/screenshot/menu/upload/
status`, sessions, `displays`, `doctor`); MCP server; `--pid` instance targeting;
in-band file upload; firefox daemon self-heal; `install.sh`.

[Unreleased]: https://github.com/praiseisaac/agent-controller/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/praiseisaac/agent-controller/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/praiseisaac/agent-controller/releases/tag/v0.1.0
