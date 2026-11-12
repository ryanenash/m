//! Messages between clients and the server: one JSON object per line over the Unix socket.
//!
//! Every client (the CLI, the TUI, later the Mac app, and agents) speaks this, so it stays
//! plain JSON that is easy to drive by hand with `socat`.

use crate::agent::Agent;
use crate::keys::KeySpec;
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
    /// Stream `Frame`s of a pane to this connection, sized to the client's view of it. Sending
    /// it again with a new size resizes the pane. A connection can view many panes at once.
    View {
        pane: String,
        cols: u16,
        rows: u16,
    },
    Unview {
        pane: String,
    },
    /// A key pressed in a client. The server encodes it using the pane's modes.
    Key {
        pane: String,
        key: KeySpec,
    },
    /// Pasted text; bracketed if the app asked for it, with unsafe control bytes stripped.
    Paste {
        pane: String,
        text: String,
    },
    /// Move the pane's view into scrollback: negative is up. Any key returns to the bottom.
    Scroll {
        pane: String,
        lines: i32,
    },
    /// Remember the pane a client is looking at, so the next `m` opens there.
    Focus {
        pane: String,
    },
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
        /// The pane a client last focused.
        focused: Option<String>,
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
    Frame {
        pane: String,
        frame: Frame,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct PaneInfo {
    pub pid: Option<u32>,
    pub title: String,
    /// What the agent in the pane last reported about itself, if it reports (OSC 7501).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<Agent>,
}

/// Things that happen without a client asking, for `m events`.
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
    /// An agent reported a new state; None when it cleared it.
    Agent {
        pane: String,
        agent: Option<Agent>,
    },
}

/// Screen contents of a viewed pane. Rows not listed are unchanged since the last frame.
#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Frame {
    pub cols: u16,
    pub rows: u16,
    /// Every row is included; the client should clear first.
    pub full: bool,
    pub lines: Vec<Line>,
    /// (x, y) in cells, or None when the cursor is hidden or off-screen.
    pub cursor: Option<(u16, u16)>,
    /// How many rows the view is scrolled up from the bottom; 0 when following output.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub scrolled: u64,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct Line {
    pub y: u16,
    pub runs: Vec<Run>,
}

/// Text sharing one style. Wide characters take two columns; the text has no filler for them.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq)]
pub struct Run {
    pub text: String,
    #[serde(default, skip_serializing_if = "Style::is_default")]
    pub style: Style,
}

/// A cell style. Fields at their default are left out of the JSON to keep frames small.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fg: Option<Color>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bg: Option<Color>,
    /// Bit set of the `attr` constants.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attrs: u16,
}

impl Style {
    pub fn is_default(&self) -> bool {
        *self == Style::default()
    }
}

pub mod attr {
    pub const BOLD: u16 = 1;
    pub const FAINT: u16 = 1 << 1;
    pub const ITALIC: u16 = 1 << 2;
    pub const UNDERLINE: u16 = 1 << 3;
    pub const BLINK: u16 = 1 << 4;
    pub const INVERSE: u16 = 1 << 5;
    pub const INVISIBLE: u16 = 1 << 6;
    pub const STRIKETHROUGH: u16 = 1 << 7;
}

/// A palette index (kept as an index so the user's theme applies) or an RGB triple.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(untagged)]
pub enum Color {
    Indexed(u8),
    Rgb([u8; 3]),
}

fn is_zero<T: Default + PartialEq>(v: &T) -> bool {
    *v == T::default()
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
