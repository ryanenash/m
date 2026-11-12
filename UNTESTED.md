# Untested

Things that are written but not yet verified, and where. Development and every test so far ran on
Ubuntu 24.04 x86_64. Remove an entry once it has been checked for real.

## macOS (nothing has run on macOS yet)

- **Build:** libghostty-vt-sys builds Ghostty with Zig 0.17 for the host. Not tried on a Mac, nor on
  Ryan's work Mac, whose toolchain policy is also unknown.
- **`procinfo::cwd`:** the `proc_pidinfo(PROC_PIDVNODEPATHINFO)` path that saves each shell's directory.
  Has never been compiled.
- **Server detach:** `setsid` in `client::start_server`. Should behave as on Linux, but closing
  Terminal.app/iTerm while attached hasn't been tried.
- **Socket location:** macOS has no `XDG_RUNTIME_DIR`, so the socket lands in `/tmp/m-<uid>/`. The path
  must stay under the ~104-byte `sun_path` limit.
- **Login shell:** `CommandBuilder::new_default_prog` (zsh by default on macOS).
- **Notifications** (milestone 4): not written yet.

## Everywhere

- **Several clients of different sizes on one pane:** the last one to resize wins. A smaller client
  clips its view; this has only been reasoned about.
- **Mouse and kitty keyboard protocol through `m attach`:** not passed through. Apps fall back to
  legacy key encoding. Due with the milestone 3 TUI.
- **Claude panes started with `-c`/`--continue` or a bare `--resume`:** the session id can't be known,
  so a restore uses `--continue`. Unit-tested only.
- **`claude` started by hand inside a shell pane:** restores as a shell. Milestone 4 (OSC 7501) can
  detect it.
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
