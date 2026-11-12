# Untested

Things that are written but not yet verified, and where. Development and every test so far ran on
Ubuntu 24.04 x86_64. Remove an entry once it has been checked for real.

## macOS (nothing has run on macOS yet)

- **Build:** libghostty-vt-sys builds Ghostty with Zig 0.17 for the host. Not tried on a Mac, nor on
  Ryan's work Mac, whose toolchain policy is also unknown.
- **Compiles, never linked or run:** `cargo check --target aarch64-apple-darwin --all-targets` passes on
  Linux (Zig cross-builds libghostty; the macOS-only code type-checks). That includes `procinfo::cwd`
  (`proc_pidinfo`) and the `osascript` notifier. The macOS CI job will be the first real run.
- **Server detach:** `setsid` in `client::start_server`. Should behave as on Linux, but closing
  Terminal.app/iTerm while attached hasn't been tried.
- **Socket location:** macOS has no `XDG_RUNTIME_DIR`, so the socket lands in `/tmp/m-<uid>/`. The path
  must stay under the ~104-byte `sun_path` limit.
- **Login shell:** `CommandBuilder::new_default_prog` (zsh by default on macOS).
- **Notifications:** `osascript -e 'display notification …'` has never run. Its quoting of `"` and
  `\` in agent messages is untested. macOS may also need Script Editor allowed to send notifications.
- **The TUI in Mac terminals** (Terminal.app, iTerm2, Ghostty): keyboard enhancement, mouse, and
  Option as Alt (`M-x` arrives only if the terminal is set to send Option as Meta/Esc).
- **Config path:** `~/.config/m/config.toml` on macOS too, not `~/Library/Application Support`.

## Everywhere

- **Several clients of different sizes on one pane** (two TUIs, or a TUI plus the Mac app later): the
  last one to resize wins, and the other clips its view. Only reasoned about.
- **Claude panes started with `-c`/`--continue` or a bare `--resume`:** the session id can't be known,
  so a restore uses `--continue`. Unit-tested only.
- **`claude` started by hand inside a shell pane:** shown as `claude` once it reports via OSC 7501,
  but a restore brings back only the shell. OSC 7501 carries no session id (its `id` names
  subagents/tasks), so there is nothing to `--resume`.
- **Claude `/clear` inside a pane:** starts a new session id, which `m` doesn't learn, so a restore
  resumes the old conversation.
- **State file from a future version:** an unreadable `state.json` is moved to `state.json.bad` and the
  server starts empty. Verified only by reading the code.
- **Long-running load:** many panes, or a stuck client. Frames and events queue without bound per
  client. Single-pane throughput is measured: about 58 MB/s feed (`feed_throughput` bench).
- **`send-key` beyond the unit-tested set:** modifier combinations on named keys under the kitty
  keyboard protocol (e.g. `C-S-Up`). Non-ASCII characters are sent as text with no physical key.
  Keys are assumed to be a US layout.
- **`run --wait` / `wait` output** is the pane's final scrollback plus screen, capped by the 10 MB
  scrollback (about 13k lines at 80 columns). Older output is dropped, not an error. Programs that
  redraw (progress bars, TUIs) return their last screen, not a log.
- **Drain at exit:** if a background job keeps the PTY open, `run --wait` returns 300 ms after the
  output goes quiet. Only reasoned about, not tested.
- **Title events are noisy:** Claude animates its title with a spinner, so `events` sees several
  `title_changed` per second while it works. Agent state (milestone 4) is meant to be the real signal.
- **Several `m events` / `m wait` clients at once**, and a client that disconnects mid-wait.

## TUI (milestone 3)

Covered: unit tests for the state machine, insta snapshots of the rendering, one end-to-end test
that runs the real TUI in a PTY (libghostty as the terminal), and a manual run in tmux driving vim,
bash and Claude Code (colours, zoom, scrollback, detach and reattach).

- **Keyboard enhancement (kitty protocol) on the outer terminal:** never exercised. tmux and the test
  harness don't advertise it, so the fallback path is all that has run. Shift-Enter reaching Claude as
  a newline depends on it.
- **Mouse:** click to focus, sidebar click, and wheel are unit-tested, but not clicked in a real
  terminal. With mouse capture on, selecting text needs Shift held (terminal-dependent).
- **Pasting through the TUI:** the libghostty paste encoder is unit-tested, but nothing has been pasted
  into a real terminal running the TUI.
- **Width mismatches:** ratatui measures text with `unicode-width`, while panes are laid out by
  libghostty. Emoji or ambiguous-width characters on which they disagree may shift the rest of a row.
- **W (new workspace) and the rename prompts in a live session:** unit-tested only.
- **Tiny terminals:** below about 60x10 the layout degrades (sidebar hides, panes get one row).
  Nothing crashed in tests, but it hasn't been tried.
- **Redraw cost:** every batch of input redraws the whole screen (ratatui diffs what it sends). Not
  measured with several busy panes.
- **Long titles crowd the sidebar:** shells put user@host:path in the title, and it is simply cut off.

## Agent state and notifications (milestone 4)

Covered: the probe/reply format and ordering were read from Claude Code 2.1.322's own source. A real
Claude in a pane went idle → working → done → working → blocked (question) and back to done after
answering through the TUI. Notifications fired through `notify_command`. Unit tests cover the
scanner (byte-at-a-time), the parser and the notification rules. An end-to-end test uses a stand-in
agent that checks the probe reply byte for byte.

- **Linux desktop notifications:** `notify-send` is wired up, but this box is headless (no D-Bus
  session), so no notification has actually appeared on a desktop. A failure is logged once in
  `server.log`.
- **Other Claude Code versions:** the probe handshake is from 2.1.322. If a later version changes the
  reply it accepts, panes silently stop reporting state (nothing breaks, the glyphs just go away).
- **Subagent and background-task statuses** (reports with `id=`): stored and shown in `ls --json`, but
  no real Claude run here produced one, and the TUI doesn't display them yet.
- **`progress` and `title` fields:** parsed, never seen from real Claude, not shown.
- **`CLAUDE_CODE_DISABLE_TERMINAL_TITLE`:** said to turn the reports off. Not tried.
- **Notification noise:** every `working → done` notifies, including for the pane you are looking at.
  No "don't notify for the focused pane" rule yet.


## Agent skill (milestone 5)

Covered: a real Claude Code (isolated: no MCP, project and local settings only) with the skill
installed via `m skill setup --project` loaded it on its own and ran `m run --wait -- seq 1 3` in a
new pane. `m wait --agent` followed that turn to `done`. Install, refresh and refusing to clobber
are unit-tested; `wait --agent` is tested end to end against a stand-in agent.

- **`m skill setup` into the real `~/.claude`:** deliberately not run on this box, because it is
  shared by every lane. Only the `--project` and `$CLAUDE_CONFIG_DIR` paths have run.
- **An agent coordinating other agents with the skill** (new → send → `wait --agent` → capture):
  each step is tested, but no real Claude has run the whole loop, to save tokens.
- **Permission prompts for `m` commands:** the run above was in auto mode, which allowed `m`. In
  default mode Claude asks before each `m` call. Not tried.
- **The skill's rules** (don't answer another agent's permission prompt, don't touch the user's
  panes, never `m server stop`) are only instructions; nothing enforces them.

## CI, release and README

- **Neither workflow has run.** Both pass actionlint with shellcheck. The release job's Linux build,
  packaging, checksum and the README's install steps were run locally.
- **The x86_64-apple-darwin cross-build** on an Apple-silicon runner: expected to work (the build
  script passes the target to Zig), but never tried. Its binary isn't smoke-tested, since it
  can't run there.
- **Linux release binary:** built on ubuntu-latest, so it needs a glibc at least that new. No
  musl build.
- **macOS binaries are unsigned.** `curl` downloads aren't quarantined; browser downloads are.
  Signing and Homebrew wait until the repo is public.
- **README mermaid diagram:** not rendered locally (no mermaid CLI here). Check it on GitHub.
- **`cargo install --git` from the private repo** needs git credentials until it is public.

