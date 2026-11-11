//! `m`: one binary that is the server, the CLI and (later) the TUI.

mod claude;
mod client;
mod model;
mod pane;
mod paths;
mod procinfo;
mod protocol;
mod screen;
mod server;

use anyhow::bail;
use clap::{Parser, Subcommand};
use client::Conn;
use model::{Layout, State};
use paths::Paths;
use protocol::{Direction, Request, Response};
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
    /// Show a pane full-screen; detach with Ctrl-b d
    Attach { pane: Option<String> },
    /// Type text into a pane
    Send {
        pane: String,
        text: String,
        /// Press Enter afterwards
        #[arg(short, long)]
        enter: bool,
    },
    /// Print a pane's scrollback and screen as text
    Capture { pane: String },
    /// Close a pane and end its process
    Kill { pane: String },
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
        None => return client::attach(&paths, None),
        Some(Cmd::Attach { pane }) => return client::attach(&paths, pane),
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
    let json = matches!(cmd, Cmd::Ls { json: true });
    let command = |c: Vec<String>| (!c.is_empty()).then_some(c);
    let req = match cmd {
        Cmd::Ls { .. } => Request::Ls,
        Cmd::New { cwd, command: c } => {
            let cwd = cwd.unwrap_or(std::env::current_dir()?);
            Request::New {
                cwd: std::fs::canonicalize(&cwd)?,
                command: command(c),
            }
        }
        Cmd::Split {
            pane,
            down,
            command: c,
        } => Request::Split {
            pane,
            direction: if down {
                Direction::Down
            } else {
                Direction::Right
            },
            command: command(c),
        },
        Cmd::Send {
            pane,
            mut text,
            enter,
        } => {
            if enter {
                text.push('\r');
            }
            Request::Send { pane, text }
        }
        Cmd::Capture { pane } => Request::Capture { pane },
        Cmd::Kill { pane } => Request::Kill { pane },
        Cmd::Server { .. } | Cmd::Attach { .. } => unreachable!(),
    };
    match conn.call(&req)? {
        Response::Ok => {}
        Response::Created { pane } => println!("{pane}"),
        Response::Capture { text } => print!("{text}"),
        Response::Ls { state } if json => println!("{}", serde_json::to_string_pretty(&state)?),
        Response::Ls { state } => print_tree(&state),
        other => bail!("unexpected reply from the m server: {other:?}"),
    }
    Ok(())
}

fn print_tree(state: &State) {
    if state.workspaces.is_empty() {
        println!("no panes; `m` or `m new` starts one");
    }
    for w in &state.workspaces {
        println!("{} {}  {}", w.id, w.name, w.root.display());
        for t in &w.tabs {
            println!("  {} {}", t.id, t.name);
            print_layout(&t.layout, 4);
        }
    }
}

fn print_layout(layout: &Layout, indent: usize) {
    match layout {
        Layout::Pane(p) => {
            let what = p.command.as_ref().map_or("shell".into(), |c| c.join(" "));
            println!("{:indent$}{} {}  {}", "", p.id, what, p.cwd.display());
        }
        Layout::Split {
            direction,
            first,
            second,
            ..
        } => {
            println!("{:indent$}split {direction:?}", "");
            print_layout(first, indent + 2);
            print_layout(second, indent + 2);
        }
    }
}
