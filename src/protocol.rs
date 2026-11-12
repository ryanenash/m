//! Messages between clients and the server: one JSON object per line over the Unix socket.
//!
//! Every client (the CLI, the attach view, later the TUI, the Mac app and agents) speaks this,
//! so it stays plain JSON that is easy to drive by hand with `socat`.

use crate::model::State;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Side by side.
    Right,
    /// Stacked.
    Down,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Ls,
    /// New tab with one pane, in the workspace whose root is `cwd`.
    New {
        cwd: PathBuf,
        command: Option<Vec<String>>,
    },
    Split {
        pane: String,
        direction: Direction,
        command: Option<Vec<String>>,
    },
    /// Close a pane, or every pane in a tab or workspace.
    Kill {
        id: String,
    },
    /// Rename a tab or workspace.
    Rename {
        id: String,
        name: String,
    },
    Send {
        pane: String,
        text: String,
    },
    /// Named keys (`Enter`, `C-c`, `Up`), encoded the way the app in the pane expects.
    SendKeys {
        pane: String,
        keys: Vec<String>,
    },
    /// Reply with `Exited` once the pane's process ends.
    Wait {
        pane: String,
    },
    /// Turn this connection into a stream of `Event`s.
    Events,
    Capture {
        pane: String,
    },
    /// Switch this connection into attached mode. With no pane, attach to the last one used,
    /// or create one in `cwd` when there are none.
    Attach {
        pane: Option<String>,
        cwd: PathBuf,
        cols: u16,
        rows: u16,
    },
    /// Keystrokes from an attached client, base64 because raw mode yields arbitrary bytes.
    Input {
        data: String,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
    Detach,
    Shutdown,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Error {
        message: String,
    },
    Ls {
        state: State,
        /// Runtime facts about each live pane, keyed by pane id.
        panes: BTreeMap<String, PaneInfo>,
    },
    Created {
        pane: String,
    },
    Exited {
        pane: String,
        code: Option<i32>,
        text: String,
    },
    Event(Event),
    Capture {
        text: String,
    },
    Attached {
        pane: String,
    },
    Frame(Frame),
    Detached {
        reason: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct PaneInfo {
    pub pid: Option<u32>,
    pub title: String,
}

/// Things that happen without a client asking, for `m events`. Agent state joins in milestone 4.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    PaneCreated {
        pane: String,
    },
    /// `code` is None when a signal ended the process (including `m kill`).
    PaneExited {
        pane: String,
        code: Option<i32>,
    },
    /// Panes, tabs or workspaces were added, removed, split or renamed.
    LayoutChanged,
    TitleChanged {
        pane: String,
        title: String,
    },
    Bell {
        pane: String,
    },
}

/// Screen contents for an attached client. Rows not listed are unchanged since the last frame.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Frame {
    pub cols: u16,
    pub rows: u16,
    /// Every row is included; the client should clear first.
    pub full: bool,
    pub lines: Vec<Line>,
    /// (x, y) in cells, or None when the cursor is hidden or off-screen.
    pub cursor: Option<(u16, u16)>,
    pub modes: Modes,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Line {
    pub y: u16,
    pub runs: Vec<Run>,
}

/// Text sharing one style. `sgr` is the SGR parameter list, e.g. "1;38;5;2"; empty is default.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct Run {
    pub sgr: String,
    pub text: String,
}

/// Input modes the app inside the pane asked for. The attach client mirrors them onto the
/// real terminal so it encodes keys and pastes the way the app expects.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Modes {
    pub app_cursor: bool,
    pub bracketed_paste: bool,
    pub focus_events: bool,
}

pub fn write_msg<T: Serialize>(w: &mut impl Write, msg: &T) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(msg)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

/// Ok(None) on a clean EOF.
pub fn read_msg<T: for<'de> Deserialize<'de>>(r: &mut impl BufRead) -> std::io::Result<Option<T>> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(std::io::Error::other)
}
