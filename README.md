# m

A terminal multiplexer for AI coding agents. Named after M, who runs the agents.

`m` keeps your shells and Claude Code sessions running in a server that outlives your terminal,
your SSH connection and its own crashes. It shows them as workspaces, tabs and split panes, with
a sidebar that tells you which agent is working, which is done and which is **waiting for you**.
It notifies you when one needs an answer. Agents can drive it too: one Claude can start others,
run commands beside itself and wait for results.

![m running four Claude Code sessions: one blocks on a permission, gets approved, and all four finish](docs/demo.gif)

A sketch of the TUI, with three agents and a shell:

```
proj                        │ 1 api  2 claude                                                  proj
 ● p3 claude Fix parser     │ p1 shell                          │ p3 claude · blocked: allow Bash: …
 ◐ p4 claude Write tests    │$ cargo test                       │
 ✓ p5 claude Review docs    │running 51 tests                   │ Claude wants to run:
   p1 shell                 │...                                │   cargo test --workspace
                            │test result: ok. 51 passed         │ ❯ 1. Yes
 waiting for you: p3
```

## Why

Running several coding agents at once means juggling terminals and checking each one to see
whether it is stuck on a question. `m` answers that directly. Claude Code reports its own state
through a terminal escape sequence (OSC 7501), so there's no screen-scraping and there are no hooks.

## Install

From source (needs Rust, and [Zig 0.17](https://ziglang.org/download/) at build time only):

```sh
cargo install --locked --git https://github.com/ryanenash/m m-agents
```

Or a prebuilt binary for Apple silicon, Intel Macs or x86_64 Linux, checksum-verified:

```sh
target="$(uname -m | sed s/arm64/aarch64/)-$([ "$(uname -s)" = Darwin ] && echo apple-darwin || echo unknown-linux-gnu)"
cd "$(mktemp -d)" &&
curl -fsSLO "https://github.com/ryanenash/m/releases/latest/download/m-$target.tar.gz" &&
curl -fsSLO https://github.com/ryanenash/m/releases/latest/download/SHA256SUMS &&
grep " m-$target.tar.gz\$" SHA256SUMS | shasum -a 256 -c &&
mkdir -p ~/.local/bin && tar -xzf "m-$target.tar.gz" -C ~/.local/bin
```

While the repository is private, fetch the files with
`gh release download --repo ryanenash/m --pattern "m-$target.tar.gz" --pattern SHA256SUMS` instead
of `curl`. The macOS binaries are not signed yet. A download made with `curl` isn't quarantined;
if a browser download is blocked, run `xattr -d com.apple.quarantine ~/.local/bin/m`.

## Quickstart

```sh
m                      # open the TUI (starts the server; reopens where you left off)
```

Inside, press **Ctrl-b** and then:

| key | does |
|---|---|
| `c` | new tab |
| `%` `\|` / `"` `-` | split side by side / stacked |
| arrows, `hjkl`, `o` | move between panes |
| `n` `p` `1`–`9` | next, previous, numbered tab |
| `(` `)` | previous / next workspace; `W` opens one for a directory |
| `,` `$` | rename tab / workspace |
| `x` `&` | close pane / tab (asks first) |
| `z` | zoom the pane |
| `[` or PgUp | scrollback (`q` to return) |
| `s` | toggle the sidebar |
| `d` | detach (everything keeps running) |
| `?` | help |

Mouse: click to focus, wheel to scroll. Everything is also a command:

```sh
m new -c ~/code/api -- claude            # a Claude Code pane in the "api" workspace
m ls                                     # workspaces, tabs, panes, each agent's state
m run --wait -- cargo test               # run in a new pane; print its output, exit with its code
m send p4 "add a test for the parser" --enter
m send-key p4 Escape                     # keys are encoded the way the app in the pane expects
m capture p4 -n 40                       # last 40 lines of a pane
m wait p4 --agent                        # until it's done (0), blocked (2) or fails (1)
m events --json                          # live stream: panes, layout, titles, agent states
m kill t2                                # a pane, a tab or a whole workspace
```

Teach Claude Code to use it: `m skill setup` installs a skill under `~/.claude/skills/m`.

### Config

Optional, at `~/.config/m/config.toml`:

```toml
prefix = "C-b"
sidebar = true
sidebar_width = 28
mouse = true
notifications = true                              # osascript on macOS, notify-send on Linux
notify_command = ["ntfy", "publish", "my-topic"]  # optional: called with title and body
```

## How it works

```mermaid
flowchart LR
    subgraph clients [Clients]
        TUI["m (TUI)<br/>ratatui"]
        CLI["m ls / run / send …"]
        Agent["Claude Code<br/>via the m skill"]
    end
    subgraph server ["m server (one per user, own session)"]
        Socket["Unix socket<br/>JSON lines"]
        State["layout<br/>workspaces > tabs > splits"]
        subgraph pane ["each pane: an actor thread"]
            PTY["PTY + process"]
            Scan["OSC 7501 scanner<br/>(answers Claude's probe)"]
            VT["libghostty-vt<br/>screen model"]
        end
    end
    Disk[("state.json")]
    Notify["desktop<br/>notifications"]

    TUI & CLI & Agent <--> Socket
    Socket <--> State
    State <--> pane
    PTY -- output --> Scan --> VT
    VT -- dirty rows as frames --> Socket
    Socket -- structured keys --> VT -- encoded for the app's modes --> PTY
    State --> Disk
    Scan -- agent state --> Notify
```

Notes on the design:

- **One binary, three roles.** The first `m` command starts the server in its own session
  (`setsid`), so closing a terminal or losing SSH never reaches the panes. Clients talk JSON lines
  over a `0600` Unix socket, which is easy to script with `socat`.
- **The server is the terminal.** Each pane's output feeds a [libghostty-vt](https://ghostty.org)
  screen through [libghostty-rs](https://github.com/uzaaft/libghostty-rs). The server answers the
  app's terminal queries itself, since a pane often has no client attached. Clients get rendered
  frames (only the rows that changed), never raw PTY bytes, so the real terminal never sees or
  answers the app's queries.
- **Keys are encoded where the modes are.** The TUI sends structured keys (`C-c`, `S-Enter`, `Up`),
  and each pane's libghostty key encoder turns them into bytes using whatever that app set:
  application cursor keys for vim, the kitty keyboard protocol for Claude Code. Pastes go through
  libghostty's paste encoder (bracketed, unsafe bytes stripped).
- **libghostty is behind a trait.** It is pre-1.0, so `m` pins one revision and only
  `src/screen.rs` knows its API.
- **Agent state without scraping.** Claude Code emits OSC 7501 once its probe is answered, and
  it treats the probe as unanswered if a DA1 reply sent after it arrives first. The pane actor
  therefore scans output for OSC 7501, feeds libghostty only up to the end of each sequence and
  answers right there, so the reply always comes first.
- **Crash-proof layout.** Workspaces, tabs, splits and each shell's working directory (read from
  the OS, not from OSC 7) are saved atomically on every change. A new server rebuilds them with
  fresh shells. Claude panes start with a session id `m` chooses, so they come back as
  `claude --resume <id>`, with the right conversation even when two share a directory. Other
  commands come back as shells and are not re-run, so a crash in the middle of a deploy doesn't
  repeat it.
- **Testable TUI.** `Ui` is a pure state machine (input in, requests out). Rendering is
  snapshot-tested, and an end-to-end test runs the real TUI in a PTY with libghostty as the terminal.

## Developing

```sh
cargo test                     # unit, snapshot and end-to-end tests (each e2e test starts its own server)
M_SOCKET=/tmp/dev.sock M_STATE_DIR=/tmp/dev-state cargo run   # a private server, away from yours
```

Needs Zig 0.17 on `PATH` (the Ghostty revision libghostty-rs pins requires it). In dev builds
libghostty is still compiled optimized (see `Cargo.toml`); in Zig's Debug mode it parses about
3 KB/s. What hasn't been verified yet, notably anything on macOS, is listed in
[UNTESTED.md](UNTESTED.md).

## Status

Early, and built in the open as a learning project about how agent harnesses work. Claude Code
is the only agent `m` understands so far. A native macOS app on Ghostty's XCFramework is planned.
