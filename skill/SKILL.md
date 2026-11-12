---
name: m
description: Drive the m terminal multiplexer. Run commands in panes beside you, start and coordinate other Claude Code agents, wait for them, and read their output. Use when running inside m (the M_PANE environment variable is set), or when asked to run something in an m pane or to fan work out to other agents.
---

# m: panes and agents from the command line

`m` is the terminal multiplexer you may be running in. When `M_PANE` is set, it holds your own
pane's id, and every `m` command talks to the server that owns your pane. Ids look like `p4`
(pane), `t2` (tab) and `w3` (workspace).

## Look around

```bash
m ls                 # workspaces > tabs > panes, with each agent's state
m ls --json          # .workspaces (layout) and .panes[id].agent.state
m capture p4 -n 40   # the last 40 lines of a pane's screen and scrollback
```

## Run a command beside you

```bash
m run --wait -- cargo test                # new tab; prints the output, exits with its code
m run --split "$M_PANE" --down -- npm run dev   # long-running: stays visible next to you
m wait p7                                  # later: its output and exit code
```

Use `run --wait` for anything whose output you need. Use a split for servers and watchers you'll
check on with `m capture`. Output older than about 13,000 lines is dropped.

## Start and coordinate another Claude Code agent

```bash
p=$(m new -c /path/to/repo -- claude)     # its own tab; resumable after restarts
m wait "$p" --agent --timeout 60          # wait for its prompt box to be ready (idle)
m send "$p" "Fix the failing test in parser.rs; run cargo test before finishing."
m send-key "$p" Enter
m wait "$p" --agent                       # until it finishes, fails, or needs someone
m capture "$p" -n 60                      # read what it did
```

`m wait --agent` exits 0 when the agent is done or idle, 2 when it is **blocked** (it is asking a
question or for permission), and 1 on error, when the pane exits, or on timeout. For an agent
that started by itself, it waits for a fresh turn to start and end. Its last line is the state
and message, e.g. `blocked: allow Bash: rm -rf build?`.

## Typing into panes

- `m send PANE "text"` types literally. Add `--enter`, or follow with `m send-key PANE Enter`.
  `m send PANE -` reads the text from stdin.
- `m send-key PANE C-c`. Other key names: `Enter`, `Escape`, `Tab`, `Up`/`Down`, `PageUp`, `F1`–`F12`,
  `M-x`, `S-Tab`.

## Rules

- **A blocked agent is waiting for a human decision.** Do not answer permission prompts or
  questions for another agent unless the user told you to. Report what it is asking and let the
  user decide.
- Only type into, kill or rename panes you created, unless the user asks. The others are the
  user's.
- Close what you started when you're done with it: `m kill PANE`. `m kill t2` closes a whole tab.
- Never run `m server stop`. It stops every pane's process, not only yours (layouts come back
  with fresh shells).
- For live progress across many panes, use `m events --json`. It streams one JSON object per line:
  `pane_created`, `pane_exited` (with `code`), `agent` (with `agent.state`), `layout_changed`,
  `title_changed`, `bell`. It never exits on its own, so run it with a timeout.
