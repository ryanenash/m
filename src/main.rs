//! `m`: one binary that is the server, the CLI and the TUI.

mod agent;
mod claude;
mod client;
mod config;
mod keys;
mod model;
mod notify;
mod pane;
mod paths;
mod procinfo;
mod protocol;
mod screen;
mod server;
mod tui;

use anyhow::bail;
use clap::{Parser, Subcommand};
use client::Conn;
use model::{Layout, State};
use paths::Paths;
use protocol::{Direction, Event, PaneInfo, Request, Response};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "m",
    version,
    about = "A terminal multiplexer for AI coding agents"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the server in the foreground (it normally starts on its own)
    Server {
        #[command(subcommand)]
        action: Option<ServerAction>,
    },
    /// List workspaces, tabs and panes
    Ls {
        #[arg(long)]
        json: bool,
    },
    /// Open a new tab with one pane, in the workspace for DIR (default: here)
    New {
        #[arg(short = 'c', long, value_name = "DIR")]
        cwd: Option<PathBuf>,
        /// Command to run instead of your shell
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Split a pane, opening a new one beside it (or below with --down)
    Split {
        pane: String,
        #[arg(long)]
        down: bool,
        #[arg(last = true)]
        command: Vec<String>,
    },
    /// Run a command in a new pane; with --wait, print its output and exit with its code
    Run {
        #[arg(short = 'c', long, value_name = "DIR", conflicts_with = "split")]
        cwd: Option<PathBuf>,
        /// Open it as a split of PANE instead of a new tab
        #[arg(long, value_name = "PANE")]
        split: Option<String>,
        #[arg(long, requires = "split")]
        down: bool,
        #[arg(short, long)]
        wait: bool,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Wait for a pane's process to exit, print its output and exit with its code
    Wait { pane: String },
    /// Open the TUI focused on a pane (plain `m` opens it where you left off)
    Attach { pane: Option<String> },
    /// Type text into a pane ("-" reads it from stdin)
    Send {
        pane: String,
        text: String,
        /// Press Enter afterwards
        #[arg(short, long)]
        enter: bool,
    },
    /// Press named keys in a pane: Enter, Tab, Escape, Up, F5, C-c, M-x, S-Tab, a...
    SendKey {
        pane: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Print a pane's scrollback and screen as text
    Capture {
        pane: String,
        /// Only the last N lines
        #[arg(short = 'n', long, value_name = "N")]
        lines: Option<usize>,
    },
    /// Stream events (panes created/exited, layout, titles, bells) until interrupted
    Events {
        #[arg(long)]
        json: bool,
    },
    /// Close a pane, or every pane in a tab or workspace
    Kill { id: String },
    /// Rename a tab or workspace
    Rename { id: String, name: String },
}

#[derive(Subcommand)]
enum ServerAction {
    /// Stop the server; the layout is saved and comes back on next use
    Stop,
}

fn main() {
    if let Err(e) = run(Cli::parse()) {
        eprintln!("m: {e:#}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let paths = Paths::from_env();
    let cmd = match cli.cmd {
        None => return tui::run(&paths, None),
        Some(Cmd::Attach { pane }) => return tui::run(&paths, pane),
        Some(Cmd::Server { action: None }) => return server::run(paths),
        Some(Cmd::Server {
            action: Some(ServerAction::Stop),
        }) => {
            match Conn::connect_existing(&paths)? {
                Some(mut c) => c.call(&Request::Shutdown).map(|_| ())?,
                None => eprintln!("m: no server running"),
            }
            return Ok(());
        }
        Some(cmd) => cmd,
    };

    let mut conn = Conn::connect(&paths)?;
    let command = |c: Vec<String>| (!c.is_empty()).then_some(c);
    let direction = |down| {
        if down {
            Direction::Down
        } else {
            Direction::Right
        }
    };
    let here = |cwd: Option<PathBuf>| -> anyhow::Result<PathBuf> {
        Ok(std::fs::canonicalize(
            cwd.unwrap_or(std::env::current_dir()?),
        )?)
    };
    match cmd {
        Cmd::Ls { json } => {
            let Response::Ls { state, panes, .. } = conn.call(&Request::Ls)? else {
                bail!("unexpected reply")
            };
            if json {
                let out = serde_json::json!({ "workspaces": state.workspaces, "panes": panes });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print_tree(&state, &panes);
            }
        }
        Cmd::New { cwd, command: c } => {
            let pane = created(conn.call(&Request::New {
                cwd: here(cwd)?,
                command: command(c),
            })?)?;
            println!("{pane}");
        }
        Cmd::Split {
            pane,
            down,
            command: c,
        } => {
            let req = Request::Split {
                pane,
                direction: direction(down),
                command: command(c),
            };
            println!("{}", created(conn.call(&req)?)?);
        }
        Cmd::Run {
            cwd,
            split,
            down,
            wait,
            command: c,
        } => {
            let req = match split {
                Some(pane) => Request::Split {
                    pane,
                    direction: direction(down),
                    command: command(c),
                },
                None => Request::New {
                    cwd: here(cwd)?,
                    command: command(c),
                },
            };
            let pane = created(conn.call(&req)?)?;
            if wait {
                wait_for(&mut conn, pane)?;
            } else {
                println!("{pane}");
            }
        }
        Cmd::Wait { pane } => wait_for(&mut conn, pane)?,
        Cmd::Send {
            pane,
            mut text,
            enter,
        } => {
            if text == "-" {
                text.clear();
                std::io::stdin().read_to_string(&mut text)?;
            }
            if enter {
                text.push('\r');
            }
            conn.call(&Request::Send { pane, text })?;
        }
        Cmd::SendKey { pane, keys } => {
            conn.call(&Request::SendKeys { pane, keys })?;
        }
        Cmd::Capture { pane, lines } => {
            let Response::Capture { text } = conn.call(&Request::Capture { pane })? else {
                bail!("unexpected reply")
            };
            print!("{}", tail(&text, lines));
        }
        Cmd::Events { json } => {
            conn.call(&Request::Events)?;
            while let Some(resp) = conn.recv()? {
                let Response::Event(event) = resp else {
                    continue;
                };
                if json {
                    println!("{}", serde_json::to_string(&event)?);
                } else {
                    println!("{}", describe(&event));
                }
            }
        }
        Cmd::Kill { id } => {
            conn.call(&Request::Kill { id })?;
        }
        Cmd::Rename { id, name } => {
            conn.call(&Request::Rename { id, name })?;
        }
        Cmd::Server { .. } | Cmd::Attach { .. } => unreachable!("handled above"),
    }
    Ok(())
}

fn created(resp: Response) -> anyhow::Result<String> {
    match resp {
        Response::Created { pane } => Ok(pane),
        other => bail!("unexpected reply from the m server: {other:?}"),
    }
}

/// Block until the pane exits, print what it left on screen, and exit with its code.
fn wait_for(conn: &mut Conn, pane: String) -> anyhow::Result<()> {
    let Response::Exited { code, text, .. } = conn.call(&Request::Wait { pane })? else {
        bail!("unexpected reply from the m server")
    };
    print!("{}", tail(&text, None));
    std::io::stdout().flush()?;
    std::process::exit(match code {
        Some(code) => code,
        None => {
            eprintln!("m: killed by a signal");
            1
        }
    });
}

/// Drop trailing blank lines (the unused part of the screen), then keep the last `n`.
fn tail(text: &str, n: Option<usize>) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    let start = n.map_or(0, |n| lines.len().saturating_sub(n));
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn describe(event: &Event) -> String {
    match event {
        Event::PaneCreated { pane } => format!("{pane} created"),
        Event::PaneExited {
            pane,
            code: Some(code),
        } => format!("{pane} exited with {code}"),
        Event::PaneExited { pane, code: None } => format!("{pane} killed"),
        Event::LayoutChanged => "layout changed".into(),
        Event::TitleChanged { pane, title } => format!("{pane} title: {title}"),
        Event::Bell { pane } => format!("{pane} bell"),
        Event::Agent {
            pane,
            agent: Some(a),
        } => {
            let mut line = format!("{pane} {} {}", a.app, a.status.state);
            for extra in [&a.status.kind, &a.status.msg].into_iter().flatten() {
                line.push_str(&format!(" · {extra}"));
            }
            line
        }
        Event::Agent { pane, agent: None } => format!("{pane} agent cleared"),
    }
}

fn print_tree(state: &State, live: &BTreeMap<String, PaneInfo>) {
    if state.workspaces.is_empty() {
        println!("no panes; `m` or `m new` starts one");
    }
    for w in &state.workspaces {
        println!("{} {}  {}", w.id, w.name, w.root.display());
        for t in &w.tabs {
            println!("  {} {}", t.id, t.name);
            print_layout(&t.layout, 4, live);
        }
    }
}

fn print_layout(layout: &Layout, indent: usize, live: &BTreeMap<String, PaneInfo>) {
    match layout {
        Layout::Pane(p) => {
            let what = p.command.as_ref().map_or("shell".into(), |c| c.join(" "));
            let state = live.get(&p.id).and_then(|i| i.agent.as_ref());
            let state = state
                .map(|a| format!("  [{}]", a.status.state))
                .unwrap_or_default();
            let title = live
                .get(&p.id)
                .map(|i| i.title.as_str())
                .filter(|t| !t.is_empty());
            let title = title.map(|t| format!("  \"{t}\"")).unwrap_or_default();
            println!(
                "{:indent$}{} {}{state}  {}{title}",
                "",
                p.id,
                what,
                p.cwd.display()
            );
        }
        Layout::Split {
            direction,
            first,
            second,
            ..
        } => {
            println!("{:indent$}split {direction:?}", "");
            print_layout(first, indent + 2, live);
            print_layout(second, indent + 2, live);
        }
    }
}
