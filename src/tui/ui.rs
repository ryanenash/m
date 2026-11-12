//! TUI state: everything the screen shows, and how input changes it.
//!
//! `Ui` does no I/O. Server messages, keys and mouse clicks go in; the requests to send come
//! out. That keeps the behaviour unit-testable without a terminal or a server.

use crate::config::Config;
use crate::keys::{KeyCode, KeySpec, Named};
use crate::model::{Layout, State};
use crate::protocol::{Direction, Event, Frame, PaneInfo, Request, Response, Run};
use ratatui::layout::Rect;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Scrolling far enough in one go reaches the bottom; libghostty clamps.
const TO_BOTTOM: i32 = i32::MAX / 2;

pub enum Mode {
    Normal,
    /// The prefix key was pressed; the next key is a command.
    Prefix,
    Prompt {
        action: PromptAction,
        input: String,
    },
    Confirm {
        action: ConfirmAction,
    },
    /// Browsing the focused pane's scrollback.
    Scroll,
    Help,
}

pub enum PromptAction {
    RenameTab(String),
    RenameWorkspace(String),
    NewWorkspace,
}

pub enum ConfirmAction {
    KillPane(String),
    KillTab(String),
}

/// Client-side copy of a pane's screen, patched by frames.
#[derive(Default)]
pub struct PaneScreen {
    pub rows: Vec<Vec<Run>>,
    pub cursor: Option<(u16, u16)>,
    pub scrolled: u64,
}

impl PaneScreen {
    fn apply(&mut self, f: Frame) {
        if f.full || self.rows.len() != f.rows as usize {
            self.rows = vec![vec![]; f.rows as usize];
        }
        for line in f.lines {
            if let Some(row) = self.rows.get_mut(line.y as usize) {
                *row = line.runs;
            }
        }
        self.cursor = f.cursor;
        self.scrolled = f.scrolled;
    }
}

/// Where everything goes on screen, recomputed whenever state or size changes.
#[derive(Default, Debug, PartialEq)]
pub struct ScreenLayout {
    pub sidebar: Option<Rect>,
    pub tabbar: Rect,
    pub status: Rect,
    /// Each visible pane's area, including its one-row title bar.
    pub panes: Vec<(String, Rect)>,
    /// One-column lines between side-by-side panes.
    pub separators: Vec<Rect>,
}

/// One line of the sidebar, shared by drawing and mouse hit-testing.
pub struct SidebarRow {
    pub text: String,
    pub pane: Option<String>,
    pub workspace: bool,
    /// The agent's reported state, for panes running one.
    pub state: Option<String>,
}

pub struct Ui {
    pub cfg: Config,
    prefix: KeySpec,
    pub state: State,
    pub live: BTreeMap<String, PaneInfo>,
    pub screens: HashMap<String, PaneScreen>,
    pub focus: Option<String>,
    pub mode: Mode,
    pub zoom: bool,
    pub sidebar: bool,
    pub message: Option<String>,
    /// Panes that rang the bell since they were last focused.
    pub bells: HashSet<String>,
    pub quit: bool,
    pub layout: ScreenLayout,
    size: (u16, u16),
    cwd: PathBuf,
    /// The pane `m attach PANE` asked for, used once the first listing arrives.
    wanted: Option<String>,
    started: bool,
    /// Last focused pane per tab, so switching tabs returns to it.
    tab_focus: HashMap<String, String>,
    /// Size each viewed pane was last requested at.
    viewed: HashMap<String, (u16, u16)>,
}

impl Ui {
    pub fn new(
        cfg: Config,
        size: (u16, u16),
        cwd: PathBuf,
        wanted: Option<String>,
    ) -> anyhow::Result<Self> {
        Ok(Ui {
            prefix: cfg.prefix_key()?,
            sidebar: cfg.sidebar,
            cfg,
            state: State::default(),
            live: BTreeMap::new(),
            screens: HashMap::new(),
            focus: None,
            mode: Mode::Normal,
            zoom: false,
            message: None,
            bells: HashSet::new(),
            quit: false,
            layout: ScreenLayout::default(),
            size,
            cwd,
            wanted,
            started: false,
            tab_focus: HashMap::new(),
            viewed: HashMap::new(),
        })
    }

    /// Requests the TUI sends when it starts.
    pub fn hello() -> Vec<Request> {
        vec![Request::Events, Request::Ls]
    }

    // ---- where things are ------------------------------------------------------------------

    /// (workspace index, tab index) of the focused pane.
    pub fn current(&self) -> Option<(usize, usize)> {
        let focus = self.focus.as_deref()?;
        self.state
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(wi, w)| {
                w.tabs
                    .iter()
                    .position(|t| t.layout.panes().iter().any(|p| p.id == focus))
                    .map(|ti| (wi, ti))
            })
    }

    fn current_root(&self) -> PathBuf {
        self.current()
            .map(|(wi, _)| self.state.workspaces[wi].root.clone())
            .unwrap_or_else(|| self.cwd.clone())
    }

    fn first_pane(layout: &Layout) -> String {
        layout.panes()[0].id.clone()
    }

    pub fn sidebar_rows(&self) -> Vec<SidebarRow> {
        let mut rows = vec![];
        for w in &self.state.workspaces {
            rows.push(SidebarRow {
                text: w.name.clone(),
                pane: None,
                workspace: true,
                state: None,
            });
            for t in &w.tabs {
                for p in t.layout.panes() {
                    let what = self.label(p);
                    let info = self.live.get(&p.id);
                    let title = info.map(|i| i.title.as_str()).unwrap_or("");
                    let bell = if self.bells.contains(&p.id) { "! " } else { "" };
                    let text = format!("{bell}{} {what} {title}", p.id);
                    rows.push(SidebarRow {
                        text,
                        pane: Some(p.id.clone()),
                        workspace: false,
                        state: info
                            .and_then(|i| i.agent.as_ref())
                            .map(|a| a.status.state.clone()),
                    });
                }
            }
        }
        rows
    }

    /// What runs in a pane: the agent if one reports itself (even if started by hand in a
    /// shell), else the command, else "shell".
    pub fn label(&self, p: &crate::model::PaneSpec) -> String {
        if let Some(a) = self.live.get(&p.id).and_then(|i| i.agent.as_ref()) {
            return a.app.strip_suffix("-code").unwrap_or(&a.app).to_owned();
        }
        match &p.command {
            Some(cmd) => crate::model::program_name(cmd),
            None => "shell".into(),
        }
    }

    /// Panes whose agent is waiting for an answer, other than the one in front of you.
    pub fn blocked(&self) -> Vec<&str> {
        self.live
            .iter()
            .filter(|(id, i)| {
                Some(id.as_str()) != self.focus.as_deref()
                    && i.agent
                        .as_ref()
                        .is_some_and(|a| a.status.state == "blocked")
            })
            .map(|(id, _)| id.as_str())
            .collect()
    }

    /// Lay out the screen for the current size and focus.
    pub fn compute_layout(&self) -> ScreenLayout {
        let (w, h) = self.size;
        let mut out = ScreenLayout::default();
        let mut x = 0;
        // The sidebar gives way on narrow terminals rather than squeezing the panes.
        if self.sidebar && w >= self.cfg.sidebar_width + 30 {
            out.sidebar = Some(Rect::new(0, 0, self.cfg.sidebar_width, h.saturating_sub(1)));
            x = self.cfg.sidebar_width + 1;
        }
        let right = w.saturating_sub(x);
        out.tabbar = Rect::new(x, 0, right, 1.min(h));
        out.status = Rect::new(0, h.saturating_sub(1), w, 1.min(h));
        let body = Rect::new(x, 1, right, h.saturating_sub(2));
        if let Some((wi, ti)) = self.current() {
            let tab = &self.state.workspaces[wi].tabs[ti];
            match (&self.focus, self.zoom) {
                (Some(f), true) => out.panes.push((f.clone(), body)),
                _ => split_rects(&tab.layout, body, &mut out.panes, &mut out.separators),
            }
        }
        out
    }

    fn pane_at(&self, x: u16, y: u16) -> Option<&str> {
        let pos = ratatui::layout::Position::new(x, y);
        self.layout
            .panes
            .iter()
            .find(|(_, r)| r.contains(pos))
            .map(|(id, _)| id.as_str())
    }

    // ---- focus -----------------------------------------------------------------------------

    fn set_focus(&mut self, pane: String) -> Vec<Request> {
        if let Some((wi, ti)) = self.locate(&pane) {
            let tab = self.state.workspaces[wi].tabs[ti].id.clone();
            self.tab_focus.insert(tab, pane.clone());
        }
        self.bells.remove(&pane);
        if self.focus.as_deref() == Some(pane.as_str()) {
            return vec![];
        }
        self.focus = Some(pane.clone());
        self.zoom = false;
        vec![Request::Focus { pane }]
    }

    fn locate(&self, pane: &str) -> Option<(usize, usize)> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .find_map(|(wi, w)| {
                w.tabs
                    .iter()
                    .position(|t| t.layout.panes().iter().any(|p| p.id == pane))
                    .map(|ti| (wi, ti))
            })
    }

    fn focus_tab(&mut self, wi: usize, ti: usize) -> Vec<Request> {
        let Some(tab) = self.state.workspaces.get(wi).and_then(|w| w.tabs.get(ti)) else {
            return vec![];
        };
        let remembered = self
            .tab_focus
            .get(&tab.id)
            .filter(|p| tab.layout.panes().iter().any(|s| &s.id == *p));
        let pane = remembered
            .cloned()
            .unwrap_or_else(|| Self::first_pane(&tab.layout));
        self.set_focus(pane)
    }

    /// Move focus to the nearest pane in a direction, by on-screen geometry.
    fn focus_dir(&mut self, dx: i32, dy: i32) -> Vec<Request> {
        let Some(focus) = &self.focus else {
            return vec![];
        };
        let Some(cur) = self
            .layout
            .panes
            .iter()
            .find(|(id, _)| id == focus)
            .map(|(_, r)| *r)
        else {
            return vec![];
        };
        let best = self
            .layout
            .panes
            .iter()
            .filter(|(id, _)| id != focus)
            .filter_map(|(id, r)| {
                let (gap, overlap) = if dx != 0 {
                    let gap = if dx > 0 {
                        r.x as i32 - cur.right() as i32
                    } else {
                        cur.x as i32 - r.right() as i32
                    };
                    (gap, overlap(cur.y, cur.bottom(), r.y, r.bottom()))
                } else {
                    let gap = if dy > 0 {
                        r.y as i32 - cur.bottom() as i32
                    } else {
                        cur.y as i32 - r.bottom() as i32
                    };
                    (gap, overlap(cur.x, cur.right(), r.x, r.right()))
                };
                (gap >= 0 && overlap > 0).then_some((gap, -overlap, id.clone()))
            })
            .min();
        match best {
            Some((_, _, id)) => self.set_focus(id),
            None => vec![],
        }
    }

    // ---- input from the server -------------------------------------------------------------

    pub fn on_response(&mut self, resp: Response) -> Vec<Request> {
        match resp {
            Response::Ls {
                state,
                panes,
                focused,
            } => {
                let old = self.current();
                self.state = state;
                self.live = panes;
                self.screens.retain(|id, _| self.live.contains_key(id));
                self.bells.retain(|id| self.live.contains_key(id));
                self.on_layout(old, focused)
            }
            Response::Event(Event::LayoutChanged) => vec![Request::Ls],
            Response::Event(Event::TitleChanged { pane, title }) => {
                self.live.entry(pane).or_default().title = title;
                vec![]
            }
            Response::Event(Event::Agent { pane, agent }) => {
                self.live.entry(pane).or_default().agent = agent;
                vec![]
            }
            Response::Event(Event::Bell { pane }) => {
                if self.focus.as_deref() != Some(pane.as_str()) {
                    self.bells.insert(pane);
                }
                vec![]
            }
            Response::Event(Event::PaneExited { pane, .. }) => {
                self.screens.remove(&pane);
                self.viewed.remove(&pane);
                vec![]
            }
            Response::Frame { pane, frame } => {
                self.screens.entry(pane).or_default().apply(frame);
                vec![]
            }
            // Our own new tab or split: follow it.
            Response::Created { pane } => self.set_focus(pane),
            Response::Error { message } => {
                self.message = Some(message);
                vec![]
            }
            _ => vec![],
        }
    }

    /// After a new listing: settle focus, or start a first pane, or quit when all are gone.
    fn on_layout(
        &mut self,
        old: Option<(usize, usize)>,
        server_focus: Option<String>,
    ) -> Vec<Request> {
        if !self.started {
            self.started = true;
            if self.state.workspaces.is_empty() {
                return vec![Request::New {
                    cwd: self.cwd.clone(),
                    command: None,
                }];
            }
            let wanted = self.wanted.take();
            if let Some(pane) = [wanted, server_focus]
                .into_iter()
                .flatten()
                .find(|p| self.locate(p).is_some())
            {
                return self.set_focus(pane);
            }
        }
        if self
            .focus
            .as_ref()
            .is_some_and(|p| self.locate(p).is_some())
        {
            return vec![];
        }
        if self.state.workspaces.is_empty() {
            self.quit = true;
            return vec![];
        }
        // The focused pane went away: stay as close to where it was as possible.
        let (wi, ti) = old.unwrap_or((0, 0));
        let wi = wi.min(self.state.workspaces.len() - 1);
        let ti = ti.min(self.state.workspaces[wi].tabs.len() - 1);
        self.focus = None;
        self.focus_tab(wi, ti)
    }

    // ---- input from the user ---------------------------------------------------------------

    pub fn on_key(&mut self, key: KeySpec) -> Vec<Request> {
        self.message = None;
        match std::mem::replace(&mut self.mode, Mode::Normal) {
            Mode::Normal if key == self.prefix => {
                self.mode = Mode::Prefix;
                vec![]
            }
            Mode::Normal => self.to_pane(|pane| Request::Key { pane, key }),
            Mode::Prefix => self.command(key),
            Mode::Help => vec![],
            Mode::Prompt { action, mut input } => {
                match key.code {
                    KeyCode::Named(Named::Enter) => return self.submit(action, input),
                    KeyCode::Named(Named::Escape) => return vec![],
                    KeyCode::Named(Named::Backspace) => {
                        input.pop();
                    }
                    KeyCode::Char(c) if !key.ctrl && !key.alt => input.push(c),
                    KeyCode::Named(Named::Space) => input.push(' '),
                    _ => {}
                }
                self.mode = Mode::Prompt { action, input };
                vec![]
            }
            Mode::Confirm { action } => match (key.code, action) {
                (KeyCode::Char('y'), ConfirmAction::KillPane(id) | ConfirmAction::KillTab(id)) => {
                    vec![Request::Kill { id }]
                }
                _ => vec![],
            },
            Mode::Scroll => self.scroll_key(key),
        }
    }

    pub fn on_paste(&mut self, text: String) -> Vec<Request> {
        match &mut self.mode {
            Mode::Prompt { input, .. } => {
                input.push_str(text.lines().next().unwrap_or(""));
                vec![]
            }
            Mode::Normal => self.to_pane(|pane| Request::Paste { pane, text }),
            _ => vec![],
        }
    }

    pub fn on_click(&mut self, x: u16, y: u16) -> Vec<Request> {
        if let Some(side) = self.layout.sidebar
            && side.contains(ratatui::layout::Position::new(x, y))
        {
            let row = self.sidebar_rows().into_iter().nth((y - side.y) as usize);
            return match row.and_then(|r| r.pane) {
                Some(pane) => self.set_focus(pane),
                None => vec![],
            };
        }
        match self.pane_at(x, y).map(str::to_owned) {
            Some(pane) => self.set_focus(pane),
            None => vec![],
        }
    }

    /// Mouse wheel over a pane: lines < 0 scrolls up into history.
    pub fn on_wheel(&mut self, x: u16, y: u16, lines: i32) -> Vec<Request> {
        match self.pane_at(x, y) {
            Some(pane) => vec![Request::Scroll {
                pane: pane.to_owned(),
                lines,
            }],
            None => vec![],
        }
    }

    pub fn on_resize(&mut self, w: u16, h: u16) {
        self.size = (w, h);
    }

    fn to_pane(&self, req: impl FnOnce(String) -> Request) -> Vec<Request> {
        self.focus.clone().map(req).into_iter().collect()
    }

    fn page(&self) -> i32 {
        let rows = self
            .focus
            .as_ref()
            .and_then(|f| self.viewed.get(f))
            .map_or(10, |s| s.1);
        i32::from(rows.saturating_sub(1).max(1))
    }

    fn scroll_key(&mut self, key: KeySpec) -> Vec<Request> {
        let lines = match key.code {
            KeyCode::Named(Named::Up) | KeyCode::Char('k') => -1,
            KeyCode::Named(Named::Down) | KeyCode::Char('j') => 1,
            KeyCode::Named(Named::PageUp) | KeyCode::Char('u') => -self.page(),
            KeyCode::Named(Named::PageDown) | KeyCode::Char('d') => self.page(),
            KeyCode::Char('g') => -TO_BOTTOM,
            KeyCode::Char('G') => TO_BOTTOM,
            KeyCode::Char('q') | KeyCode::Named(Named::Escape) => {
                return self.to_pane(|pane| Request::Scroll {
                    pane,
                    lines: TO_BOTTOM,
                });
            }
            // Anything else leaves scrollback and goes to the app, as typing does.
            _ => return self.on_key(key),
        };
        self.mode = Mode::Scroll;
        self.to_pane(|pane| Request::Scroll { pane, lines })
    }

    /// A key pressed after the prefix.
    fn command(&mut self, key: KeySpec) -> Vec<Request> {
        if key == self.prefix {
            return self.to_pane(|pane| Request::Key { pane, key });
        }
        let cur = self.current();
        match key.code {
            KeyCode::Char('c') => vec![Request::New {
                cwd: self.current_root(),
                command: None,
            }],
            KeyCode::Char('%' | '|') => self.split(Direction::Right),
            KeyCode::Char('"' | '-') => self.split(Direction::Down),
            KeyCode::Named(Named::Left) | KeyCode::Char('h') => self.focus_dir(-1, 0),
            KeyCode::Named(Named::Right) | KeyCode::Char('l') => self.focus_dir(1, 0),
            KeyCode::Named(Named::Up) | KeyCode::Char('k') => self.focus_dir(0, -1),
            KeyCode::Named(Named::Down) | KeyCode::Char('j') => self.focus_dir(0, 1),
            KeyCode::Char('o') => {
                let ids: Vec<String> = self.layout.panes.iter().map(|(id, _)| id.clone()).collect();
                let i = ids
                    .iter()
                    .position(|id| Some(id) == self.focus.as_ref())
                    .unwrap_or(0);
                match ids.get((i + 1) % ids.len().max(1)) {
                    Some(next) => self.set_focus(next.clone()),
                    None => vec![],
                }
            }
            KeyCode::Char(c @ ('n' | 'p')) => match cur {
                Some((wi, ti)) => {
                    let n = self.state.workspaces[wi].tabs.len();
                    let ti = if c == 'n' {
                        (ti + 1) % n
                    } else {
                        (ti + n - 1) % n
                    };
                    self.focus_tab(wi, ti)
                }
                None => vec![],
            },
            KeyCode::Char(c @ '1'..='9') => match cur {
                Some((wi, _)) => self.focus_tab(wi, c as usize - '1' as usize),
                None => vec![],
            },
            KeyCode::Char(c @ ('(' | ')')) => match cur {
                Some((wi, _)) => {
                    let n = self.state.workspaces.len();
                    let wi = if c == ')' {
                        (wi + 1) % n
                    } else {
                        (wi + n - 1) % n
                    };
                    self.focus_tab(wi, 0)
                }
                None => vec![],
            },
            KeyCode::Char('x') => {
                if let Some(pane) = self.focus.clone() {
                    self.mode = Mode::Confirm {
                        action: ConfirmAction::KillPane(pane),
                    };
                }
                vec![]
            }
            KeyCode::Char('&') => {
                if let Some((wi, ti)) = cur {
                    let tab = self.state.workspaces[wi].tabs[ti].id.clone();
                    self.mode = Mode::Confirm {
                        action: ConfirmAction::KillTab(tab),
                    };
                }
                vec![]
            }
            KeyCode::Char(',') => {
                if let Some((wi, ti)) = cur {
                    let tab = &self.state.workspaces[wi].tabs[ti];
                    let action = PromptAction::RenameTab(tab.id.clone());
                    self.mode = Mode::Prompt {
                        action,
                        input: tab.name.clone(),
                    };
                }
                vec![]
            }
            KeyCode::Char('$') => {
                if let Some((wi, _)) = cur {
                    let w = &self.state.workspaces[wi];
                    let action = PromptAction::RenameWorkspace(w.id.clone());
                    self.mode = Mode::Prompt {
                        action,
                        input: w.name.clone(),
                    };
                }
                vec![]
            }
            KeyCode::Char('W') => {
                let input = tilde(&self.cwd);
                self.mode = Mode::Prompt {
                    action: PromptAction::NewWorkspace,
                    input,
                };
                vec![]
            }
            KeyCode::Char('z') => {
                self.zoom = !self.zoom;
                vec![]
            }
            KeyCode::Char('s') => {
                self.sidebar = !self.sidebar;
                vec![]
            }
            KeyCode::Char('[') => {
                self.mode = Mode::Scroll;
                vec![]
            }
            KeyCode::Named(Named::PageUp) => {
                self.mode = Mode::Scroll;
                let lines = -self.page();
                self.to_pane(|pane| Request::Scroll { pane, lines })
            }
            KeyCode::Char('d') => {
                self.quit = true;
                vec![]
            }
            KeyCode::Char('?') => {
                self.mode = Mode::Help;
                vec![]
            }
            _ => {
                self.message = Some(format!(
                    "{} then that key does nothing; {} ? for help",
                    self.cfg.prefix, self.cfg.prefix
                ));
                vec![]
            }
        }
    }

    fn split(&self, direction: Direction) -> Vec<Request> {
        self.to_pane(|pane| Request::Split {
            pane,
            direction,
            command: None,
        })
    }

    fn submit(&mut self, action: PromptAction, input: String) -> Vec<Request> {
        let input = input.trim().to_owned();
        if input.is_empty() {
            return vec![];
        }
        match action {
            PromptAction::RenameTab(id) | PromptAction::RenameWorkspace(id) => {
                vec![Request::Rename { id, name: input }]
            }
            PromptAction::NewWorkspace => {
                let dir = untilde(&input);
                match std::fs::canonicalize(&dir) {
                    Ok(cwd) if cwd.is_dir() => vec![Request::New { cwd, command: None }],
                    _ => {
                        self.message = Some(format!("not a directory: {input}"));
                        vec![]
                    }
                }
            }
        }
    }

    // ---- keeping the server in step -------------------------------------------------------

    /// Re-lay out the screen and tell the server which panes to stream, at what size.
    pub fn sync(&mut self) -> Vec<Request> {
        self.layout = self.compute_layout();
        let mut reqs = vec![];
        let mut visible = HashSet::new();
        for (pane, r) in &self.layout.panes {
            visible.insert(pane.clone());
            // One row of each pane's area is its title bar.
            let size = (r.width.max(1), r.height.saturating_sub(1).max(1));
            if self.viewed.get(pane) != Some(&size) {
                self.viewed.insert(pane.clone(), size);
                reqs.push(Request::View {
                    pane: pane.clone(),
                    cols: size.0,
                    rows: size.1,
                });
            }
        }
        // Panes on other tabs stop streaming; viewing them again brings a full frame.
        let hidden: Vec<String> = self
            .viewed
            .keys()
            .filter(|p| !visible.contains(*p))
            .cloned()
            .collect();
        for pane in hidden {
            self.viewed.remove(&pane);
            reqs.push(Request::Unview { pane });
        }
        reqs
    }
}

fn overlap(a0: u16, a1: u16, b0: u16, b1: u16) -> i32 {
    a1.min(b1) as i32 - a0.max(b0) as i32
}

/// Split a tab's area along its layout tree. Side-by-side panes get a separator column;
/// stacked panes are divided by the lower pane's title bar.
fn split_rects(layout: &Layout, area: Rect, panes: &mut Vec<(String, Rect)>, seps: &mut Vec<Rect>) {
    match layout {
        Layout::Pane(p) => panes.push((p.id.clone(), area)),
        Layout::Split {
            direction,
            ratio,
            first,
            second,
        } => match direction {
            Direction::Right => {
                let avail = area.width.saturating_sub(1);
                let a = ((avail as f32 * ratio).round() as u16).clamp(1.min(avail), avail);
                split_rects(first, Rect { width: a, ..area }, panes, seps);
                seps.push(Rect {
                    x: area.x + a,
                    width: 1.min(area.width),
                    ..area
                });
                let b = Rect {
                    x: area.x + a + 1,
                    width: avail - a,
                    ..area
                };
                split_rects(second, b, panes, seps);
            }
            Direction::Down => {
                let a = ((area.height as f32 * ratio).round() as u16)
                    .clamp(1.min(area.height), area.height);
                split_rects(first, Rect { height: a, ..area }, panes, seps);
                let b = Rect {
                    y: area.y + a,
                    height: area.height - a,
                    ..area
                };
                split_rects(second, b, panes, seps);
            }
        },
    }
}

fn tilde(p: &Path) -> String {
    let home = crate::paths::home();
    match p.strip_prefix(&home) {
        Ok(rest) if home != Path::new("/") => format!("~/{}", rest.display()),
        _ => p.display().to_string(),
    }
}

fn untilde(s: &str) -> PathBuf {
    match s.strip_prefix("~") {
        Some(rest) => crate::paths::home().join(rest.trim_start_matches('/')),
        None => PathBuf::from(s),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::model::PaneSpec;
    use crate::protocol::Line;

    pub fn pane(id: &str) -> PaneSpec {
        PaneSpec {
            id: id.into(),
            cwd: "/proj".into(),
            ..Default::default()
        }
    }

    /// Two workspaces; the first has a tab split p1 | (p2 / p3) and a second tab with p4.
    pub fn ui() -> Ui {
        let mut s = State::default();
        s.add_tab(Path::new("/proj"), pane("p1"));
        let tab = s.tab_of_pane_mut("p1").unwrap();
        tab.layout.split("p1", Direction::Right, pane("p2"));
        tab.layout.split("p2", Direction::Down, pane("p3"));
        s.add_tab(Path::new("/proj"), pane("p4"));
        s.add_tab(Path::new("/other"), pane("p5"));
        let live = s
            .panes()
            .map(|p| (p.id.clone(), PaneInfo::default()))
            .collect();
        let mut ui = Ui::new(Config::default(), (100, 30), "/proj".into(), None).unwrap();
        ui.on_response(Response::Ls {
            state: s,
            panes: live,
            focused: Some("p1".into()),
        });
        ui.sync();
        ui
    }

    pub fn key(s: &str) -> KeySpec {
        crate::keys::parse(s).unwrap()
    }

    fn prefixed(ui: &mut Ui, k: &str) -> Vec<Request> {
        assert!(ui.on_key(key("C-b")).is_empty());
        ui.on_key(key(k))
    }

    fn json(reqs: &[Request]) -> Vec<String> {
        reqs.iter()
            .map(|r| serde_json::to_string(r).unwrap())
            .collect()
    }

    #[test]
    fn layout_splits_the_body() {
        let ui = ui();
        let l = &ui.layout;
        assert_eq!(l.sidebar, Some(Rect::new(0, 0, 28, 29)));
        // Body is x=29.., y=1..29: 71 wide, 28 tall; p1 | sep | (p2 over p3).
        assert_eq!(
            l.panes,
            [
                ("p1".to_string(), Rect::new(29, 1, 35, 28)),
                ("p2".to_string(), Rect::new(65, 1, 35, 14)),
                ("p3".to_string(), Rect::new(65, 15, 35, 14)),
            ]
        );
        assert_eq!(l.separators, [Rect::new(64, 1, 1, 28)]);
    }

    #[test]
    fn views_follow_what_is_visible() {
        let mut ui = ui();
        // Tab 2 shows only p4: views for p1..p3 end.
        let reqs = json(&prefixed(&mut ui, "2"));
        assert_eq!(reqs, [r#"{"type":"focus","pane":"p4"}"#]);
        let reqs = json(&ui.sync());
        assert!(reqs.contains(&r#"{"type":"view","pane":"p4","cols":71,"rows":27}"#.to_string()));
        assert_eq!(reqs.iter().filter(|r| r.contains("unview")).count(), 3);
        assert!(ui.sync().is_empty(), "nothing changed");
    }

    #[test]
    fn keys_go_to_the_focused_pane_unless_prefixed() {
        let mut ui = ui();
        assert_eq!(
            json(&ui.on_key(key("a"))),
            [
                r#"{"type":"key","pane":"p1","key":{"code":{"char":"a"},"ctrl":false,"alt":false,"shift":false}}"#
            ]
        );
        assert_eq!(
            json(&prefixed(&mut ui, "%")),
            [r#"{"type":"split","pane":"p1","direction":"right","command":null}"#]
        );
        // Prefix twice sends the prefix key itself.
        assert_eq!(prefixed(&mut ui, "C-b").len(), 1);
        assert!(matches!(ui.mode, Mode::Normal));
    }

    #[test]
    fn arrows_move_focus_by_geometry() {
        let mut ui = ui();
        prefixed(&mut ui, "Right");
        assert_eq!(ui.focus.as_deref(), Some("p2"));
        prefixed(&mut ui, "Down");
        assert_eq!(ui.focus.as_deref(), Some("p3"));
        prefixed(&mut ui, "Left");
        assert_eq!(ui.focus.as_deref(), Some("p1"));
        assert!(prefixed(&mut ui, "Left").is_empty(), "nothing further left");
    }

    #[test]
    fn tabs_remember_their_focus() {
        let mut ui = ui();
        prefixed(&mut ui, "l"); // p2
        prefixed(&mut ui, "n"); // tab 2: p4
        assert_eq!(ui.focus.as_deref(), Some("p4"));
        prefixed(&mut ui, "p");
        assert_eq!(ui.focus.as_deref(), Some("p2"));
        prefixed(&mut ui, ")"); // next workspace
        assert_eq!(ui.focus.as_deref(), Some("p5"));
    }

    #[test]
    fn kill_asks_first() {
        let mut ui = ui();
        assert!(prefixed(&mut ui, "x").is_empty());
        assert!(ui.on_key(key("n")).is_empty(), "anything but y cancels");
        prefixed(&mut ui, "x");
        assert_eq!(json(&ui.on_key(key("y"))), [r#"{"type":"kill","id":"p1"}"#]);
    }

    #[test]
    fn rename_prompt_edits_the_current_name() {
        let mut ui = ui();
        prefixed(&mut ui, ",");
        for k in [
            "BSpace", "BSpace", "BSpace", "BSpace", "BSpace", "l", "o", "g", "s",
        ] {
            ui.on_key(key(k));
        }
        assert_eq!(
            json(&ui.on_key(key("Enter"))),
            [r#"{"type":"rename","id":"t1","name":"logs"}"#]
        );
    }

    #[test]
    fn focus_survives_the_focused_pane_exiting() {
        let mut ui = ui();
        prefixed(&mut ui, "l");
        let mut state = ui.state.clone();
        state.remove_pane("p2");
        let live = state
            .panes()
            .map(|p| (p.id.clone(), PaneInfo::default()))
            .collect();
        ui.on_response(Response::Ls {
            state,
            panes: live,
            focused: None,
        });
        assert_eq!(ui.focus.as_deref(), Some("p1"), "same tab, first pane");
    }

    #[test]
    fn first_start_with_no_panes_creates_one_and_quits_when_all_close() {
        let mut ui = Ui::new(Config::default(), (80, 24), "/here".into(), None).unwrap();
        let reqs = ui.on_response(Response::Ls {
            state: State::default(),
            panes: BTreeMap::new(),
            focused: None,
        });
        assert_eq!(
            json(&reqs),
            [r#"{"type":"new","cwd":"/here","command":null}"#]
        );
        let mut ui = super::tests::ui();
        ui.on_response(Response::Ls {
            state: State::default(),
            panes: BTreeMap::new(),
            focused: None,
        });
        assert!(ui.quit);
    }

    #[test]
    fn frames_patch_rows() {
        let mut ui = ui();
        let run = |t: &str| Run {
            text: t.into(),
            style: Default::default(),
        };
        let frame = |full, lines: Vec<Line>| Frame {
            cols: 3,
            rows: 2,
            full,
            lines,
            ..Default::default()
        };
        ui.on_response(Response::Frame {
            pane: "p1".into(),
            frame: frame(
                true,
                vec![
                    Line {
                        y: 0,
                        runs: vec![run("a")],
                    },
                    Line {
                        y: 1,
                        runs: vec![run("b")],
                    },
                ],
            ),
        });
        ui.on_response(Response::Frame {
            pane: "p1".into(),
            frame: frame(
                false,
                vec![Line {
                    y: 1,
                    runs: vec![run("c")],
                }],
            ),
        });
        let rows = &ui.screens["p1"].rows;
        assert_eq!(
            (rows[0][0].text.as_str(), rows[1][0].text.as_str()),
            ("a", "c")
        );
    }

    #[test]
    fn click_and_wheel() {
        let mut ui = ui();
        assert_eq!(
            json(&ui.on_click(70, 20)),
            [r#"{"type":"focus","pane":"p3"}"#]
        );
        // Sidebar row 0 is the workspace, rows 1..4 its panes.
        ui.on_click(2, 4);
        assert_eq!(ui.focus.as_deref(), Some("p4"));
        assert_eq!(
            json(&ui.on_wheel(40, 5, -3)),
            [r#"{"type":"scroll","pane":"p1","lines":-3}"#]
        );
    }
}
