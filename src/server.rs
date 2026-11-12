//! The server: owns every PTY, serves clients over the Unix socket and persists the layout.
//!
//! It runs in its own session (see `client::start_server`), so closing the terminal, dropping
//! SSH or detaching never touches the panes. If the server itself dies, the next start reads
//! `state.json` and rebuilds the same workspaces, tabs and splits with fresh shells.

use crate::agent::Agent;
use crate::config::Config;
use crate::model::{self, PaneSpec, State};
use crate::pane::{self, Launch, PaneEvent, PaneHandle, PaneMsg};
use crate::paths::Paths;
use crate::protocol::{Event, PaneInfo, Request, Response, read_msg, write_msg};
use crate::{claude, keys, notify, procinfo};
use anyhow::{Context, anyhow, bail};
use std::collections::{HashMap, VecDeque};
use std::io::{BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// How often pane working directories are re-read and saved if they changed.
const CWD_POLL: Duration = Duration::from_secs(2);
const DEFAULT_SIZE: (u16, u16) = (80, 24);
/// Exits remembered for `wait` requests that arrive after the pane is already gone.
const RECENT_EXITS: usize = 64;

pub struct Server {
    paths: Paths,
    config: Config,
    inner: Mutex<Inner>,
    next_client: AtomicU64,
}

#[derive(Default)]
struct Inner {
    state: State,
    panes: HashMap<String, PaneHandle>,
    titles: HashMap<String, String>,
    agents: HashMap<String, Agent>,
    focused: Option<String>,
    /// Connections streaming `m events`.
    event_subs: Vec<Sender<Response>>,
    /// Connections waiting for a pane to exit, by pane id.
    waiters: HashMap<String, Vec<Sender<Response>>>,
    recent_exits: VecDeque<Response>,
}

pub fn run(paths: Paths) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    // One server per state dir. The lock dies with the process, so a crash never leaves it stale.
    let mut lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(paths.lock_file())?;
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!(
            "an m server is already running for {}",
            paths.state_dir.display()
        );
    }
    lock.set_len(0)?;
    writeln!(lock, "{}", std::process::id())?;
    // Holding the lock means any socket file left behind belongs to a dead server.
    let _ = std::fs::remove_file(&paths.socket);
    let listener = UnixListener::bind(&paths.socket)
        .with_context(|| format!("binding {}", paths.socket.display()))?;
    std::fs::set_permissions(&paths.socket, std::fs::Permissions::from_mode(0o600))?;

    let saved = match model::load(&paths.state_file()) {
        Ok(s) => s.unwrap_or_default(),
        Err(e) => {
            // Keep the unreadable file for inspection rather than overwriting it.
            let bad = paths.state_file().with_extension("json.bad");
            eprintln!(
                "cannot read saved state ({e}); moved it to {}",
                bad.display()
            );
            let _ = std::fs::rename(paths.state_file(), bad);
            State::default()
        }
    };
    // The server reads the same file as the TUI, for the notification settings.
    let config = crate::config::load().unwrap_or_else(|e| {
        eprintln!("{e:#}; using default settings");
        Config::default()
    });
    let server = Arc::new(Server {
        paths: paths.clone(),
        config,
        inner: Mutex::new(Inner::default()),
        next_client: AtomicU64::new(1),
    });
    server.restore(saved);
    eprintln!(
        "m server {} listening on {}",
        std::process::id(),
        paths.socket.display()
    );

    let poller = server.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(CWD_POLL);
            poller.refresh_cwds();
        }
    });

    for conn in listener.incoming() {
        match conn {
            Ok(stream) => {
                let s = server.clone();
                std::thread::spawn(move || s.serve(stream));
            }
            Err(e) => eprintln!("accept failed: {e}"),
        }
    }
    drop(lock);
    Ok(())
}

impl Server {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A panicking client thread must not take the whole server down with it.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, inner: &Inner) {
        if let Err(e) = model::save(&self.paths.state_file(), &inner.state) {
            eprintln!("saving state failed: {e}");
        }
    }

    fn emit(&self, inner: &mut Inner, event: Event) {
        inner
            .event_subs
            .retain(|tx| tx.send(Response::Event(event.clone())).is_ok());
    }

    /// Save and announce a structural change.
    fn layout_changed(&self, inner: &mut Inner) {
        self.save(inner);
        self.emit(inner, Event::LayoutChanged);
    }

    fn created(&self, inner: &mut Inner, pane: &str) {
        self.emit(inner, Event::PaneCreated { pane: pane.into() });
        self.layout_changed(inner);
    }

    /// Bring back every pane from a previous server in its old directory: Claude panes resume
    /// their conversation, everything else gets a fresh shell. Re-running other commands could
    /// repeat something with side effects (a deploy, a migration) that was cut off by the crash.
    fn restore(self: &Arc<Self>, mut state: State) {
        let mut inner = self.lock();
        let specs: Vec<PaneSpec> = state.panes().cloned().collect();
        for spec in specs {
            let argv = match &spec.command {
                Some(cmd) if claude::is_claude(cmd) => {
                    Some(claude::relaunch(cmd, spec.claude_session.as_deref()))
                }
                _ => None,
            };
            if argv.is_none()
                && let Some(p) = state.pane_mut(&spec.id)
            {
                p.command = None;
            }
            match self.launch(&spec.id, &spec.cwd, argv) {
                Ok(h) => {
                    inner.panes.insert(spec.id.clone(), h);
                }
                Err(e) => {
                    eprintln!("could not restore {}: {e}", spec.id);
                    state.remove_pane(&spec.id);
                }
            }
        }
        eprintln!("restored {} panes", inner.panes.len());
        inner.state = state;
        self.save(&inner);
    }

    fn launch(
        self: &Arc<Self>,
        id: &str,
        cwd: &Path,
        argv: Option<Vec<String>>,
    ) -> anyhow::Result<PaneHandle> {
        // A directory deleted while the server was down falls back to home rather than failing.
        let cwd = if cwd.is_dir() {
            cwd.to_owned()
        } else {
            crate::paths::home()
        };
        let env = vec![
            ("TERM".into(), "xterm-256color".into()),
            ("COLORTERM".into(), "truecolor".into()),
            ("M_PANE".into(), id.into()),
            ("M_SOCKET".into(), self.paths.socket.display().to_string()),
        ];
        let (cols, rows) = DEFAULT_SIZE;
        // Weak: a pane must not keep the server alive, and the server owns the panes.
        let weak = Arc::downgrade(self);
        let pane_id = id.to_owned();
        pane::spawn(
            Launch {
                id: id.into(),
                cwd,
                argv,
                env,
                cols,
                rows,
            },
            Box::new(move |event| {
                if let Some(server) = weak.upgrade() {
                    server.pane_event(&pane_id, event);
                }
            }),
        )
    }

    /// Start a pane process for a brand-new pane and return its spec.
    fn new_pane(
        self: &Arc<Self>,
        inner: &mut Inner,
        cwd: &Path,
        command: Option<Vec<String>>,
    ) -> anyhow::Result<PaneSpec> {
        let id = inner.state.alloc_id("p");
        let (argv, claude_session) = match &command {
            Some(cmd) if claude::is_claude(cmd) => {
                let (argv, session) = claude::launch(cmd);
                (Some(argv), session)
            }
            other => (other.clone(), None),
        };
        let handle = self.launch(&id, cwd, argv)?;
        inner.panes.insert(id.clone(), handle);
        Ok(PaneSpec {
            id,
            cwd: cwd.to_owned(),
            command,
            claude_session,
        })
    }

    fn pane_event(&self, id: &str, event: PaneEvent) {
        let mut inner = self.lock();
        match event {
            PaneEvent::Title(title) => {
                inner.titles.insert(id.into(), title.clone());
                self.emit(
                    &mut inner,
                    Event::TitleChanged {
                        pane: id.into(),
                        title,
                    },
                );
            }
            PaneEvent::Bell => self.emit(&mut inner, Event::Bell { pane: id.into() }),
            PaneEvent::Agent(agent) => {
                let before = match &agent {
                    Some(a) => inner.agents.insert(id.into(), a.clone()),
                    None => inner.agents.remove(id),
                };
                let state = agent
                    .as_ref()
                    .map_or("cleared", |a| a.status.state.as_str());
                if before.as_ref().map(|a| a.status.state.as_str()) != Some(state) {
                    eprintln!("{id} agent: {state}");
                }
                if self.config.notifications
                    && let Some(body) = notify::message(before.as_ref(), agent.as_ref())
                {
                    let place = inner
                        .state
                        .workspaces
                        .iter()
                        .find(|w| {
                            w.tabs
                                .iter()
                                .any(|t| t.layout.panes().iter().any(|p| p.id == id))
                        })
                        .map_or(String::new(), |w| format!(" {}", w.name));
                    let title = format!("m{place} · {id}");
                    notify::send(self.config.notify_command.as_deref(), &title, &body);
                }
                self.emit(
                    &mut inner,
                    Event::Agent {
                        pane: id.into(),
                        agent,
                    },
                );
            }
            PaneEvent::Exited { code, text } => {
                eprintln!("{id} exited with {code:?}");
                inner.panes.remove(id);
                inner.titles.remove(id);
                inner.agents.remove(id);
                if inner.focused.as_deref() == Some(id) {
                    inner.focused = None;
                }
                // Already gone from the layout if it was killed.
                if inner.state.remove_pane(id) {
                    self.layout_changed(&mut inner);
                }
                self.emit(
                    &mut inner,
                    Event::PaneExited {
                        pane: id.into(),
                        code,
                    },
                );
                let exit = Response::Exited {
                    pane: id.into(),
                    code,
                    text,
                };
                for tx in inner.waiters.remove(id).unwrap_or_default() {
                    let _ = tx.send(exit.clone());
                }
                if inner.recent_exits.len() == RECENT_EXITS {
                    inner.recent_exits.pop_front();
                }
                inner.recent_exits.push_back(exit);
            }
        }
    }

    fn refresh_cwds(&self) {
        let mut inner = self.lock();
        let live: Vec<(String, PathBuf)> = inner
            .panes
            .iter()
            .filter_map(|(id, h)| Some((id.clone(), procinfo::cwd(h.pid?)?)))
            .collect();
        let mut changed = false;
        for (id, cwd) in live {
            if let Some(spec) = inner.state.pane_mut(&id).filter(|s| s.cwd != cwd) {
                spec.cwd = cwd;
                changed = true;
            }
        }
        if changed {
            self.save(&inner);
        }
    }

    fn pane_tx(&self, id: &str) -> anyhow::Result<Sender<PaneMsg>> {
        let inner = self.lock();
        inner
            .panes
            .get(id)
            .map(|h| h.tx.clone())
            .ok_or_else(|| anyhow!("no such pane: {id}"))
    }

    /// One client connection. All replies go through a channel to a writer thread, so frames
    /// streamed by a pane and replies to requests never interleave on the socket.
    fn serve(self: Arc<Self>, stream: UnixStream) {
        let client = self.next_client.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel::<Response>();
        let Ok(mut out) = stream.try_clone() else {
            return;
        };
        let writer = std::thread::spawn(move || {
            for msg in rx {
                if write_msg(&mut out, &msg).is_err() {
                    break;
                }
            }
        });
        let mut reader = BufReader::new(stream);
        // Panes this connection is viewing; their actors stream frames straight to `tx`.
        let mut viewing: HashMap<String, Sender<PaneMsg>> = HashMap::new();

        loop {
            let req = match read_msg::<Request>(&mut reader) {
                Ok(Some(r)) => r,
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(Response::Error {
                        message: format!("bad request: {e}"),
                    });
                    break;
                }
            };
            match req {
                // Interactive requests get no reply on success: a TUI sends one per keystroke.
                Request::View { pane, cols, rows } => {
                    if let Some(pane_tx) = viewing.get(&pane) {
                        let _ = pane_tx.send(PaneMsg::Resize(cols, rows));
                        continue;
                    }
                    match self.pane_tx(&pane) {
                        Ok(pane_tx) => {
                            // Resize first, so the full frame the new subscriber gets is at its size.
                            let _ = pane_tx.send(PaneMsg::Resize(cols, rows));
                            let _ = pane_tx.send(PaneMsg::Subscribe(client, tx.clone()));
                            viewing.insert(pane, pane_tx);
                        }
                        Err(e) => {
                            let _ = tx.send(Response::Error {
                                message: e.to_string(),
                            });
                        }
                    }
                }
                Request::Unview { pane } => {
                    if let Some(pane_tx) = viewing.remove(&pane) {
                        let _ = pane_tx.send(PaneMsg::Unsubscribe(client));
                    }
                }
                Request::Key { .. }
                | Request::Paste { .. }
                | Request::Scroll { .. }
                | Request::Focus { .. } => {
                    if let Err(e) = self.interact(req) {
                        let _ = tx.send(Response::Error {
                            message: e.to_string(),
                        });
                    }
                }
                Request::Wait { pane } => {
                    let mut inner = self.lock();
                    let done = inner
                        .recent_exits
                        .iter()
                        .find(|e| matches!(e, Response::Exited { pane: p, .. } if *p == pane))
                        .cloned();
                    if let Some(exit) = done {
                        let _ = tx.send(exit);
                    } else if inner.panes.contains_key(&pane) {
                        inner.waiters.entry(pane).or_default().push(tx.clone());
                    } else {
                        let _ = tx.send(Response::Error {
                            message: format!("no such pane: {pane}"),
                        });
                    }
                }
                Request::Events => {
                    // Acknowledge first, so a client knows nothing after this point is missed.
                    let _ = tx.send(Response::Ok);
                    self.lock().event_subs.push(tx.clone());
                }
                Request::Shutdown => {
                    {
                        let inner = self.lock();
                        self.save(&inner);
                    }
                    let _ = std::fs::remove_file(&self.paths.socket);
                    let _ = tx.send(Response::Ok);
                    drop(tx);
                    let _ = writer.join();
                    eprintln!("shutting down on request; layout saved");
                    // Exiting closes every PTY master, which hangs up the shells.
                    std::process::exit(0);
                }
                other => {
                    let resp = self.request(other).unwrap_or_else(|e| Response::Error {
                        message: e.to_string(),
                    });
                    let _ = tx.send(resp);
                }
            }
        }
        for (_, pane_tx) in viewing {
            let _ = pane_tx.send(PaneMsg::Unsubscribe(client));
        }
    }

    fn interact(&self, req: Request) -> anyhow::Result<()> {
        match req {
            Request::Key { pane, key } => self.pane_tx(&pane)?.send(PaneMsg::Keys(vec![key]))?,
            Request::Paste { pane, text } => self.pane_tx(&pane)?.send(PaneMsg::Paste(text))?,
            Request::Scroll { pane, lines } => self
                .pane_tx(&pane)?
                .send(PaneMsg::Scroll(Some(lines as isize)))?,
            Request::Focus { pane } => {
                let mut inner = self.lock();
                if !inner.panes.contains_key(&pane) {
                    bail!("no such pane: {pane}");
                }
                inner.focused = Some(pane);
            }
            _ => unreachable!("not an interactive request"),
        }
        Ok(())
    }

    fn request(self: &Arc<Self>, req: Request) -> anyhow::Result<Response> {
        Ok(match req {
            Request::Ls => {
                let inner = self.lock();
                let panes = inner
                    .panes
                    .iter()
                    .map(|(id, h)| {
                        let title = inner.titles.get(id).cloned().unwrap_or_default();
                        let agent = inner.agents.get(id).cloned();
                        (
                            id.clone(),
                            PaneInfo {
                                pid: h.pid,
                                title,
                                agent,
                            },
                        )
                    })
                    .collect();
                Response::Ls {
                    state: inner.state.clone(),
                    panes,
                    focused: inner.focused.clone(),
                }
            }
            Request::New { cwd, command } => {
                let mut inner = self.lock();
                let spec = self.new_pane(&mut inner, &cwd, command)?;
                let id = spec.id.clone();
                inner.state.add_tab(&cwd, spec);
                self.created(&mut inner, &id);
                Response::Created { pane: id }
            }
            Request::Split {
                pane,
                direction,
                command,
            } => {
                let mut inner = self.lock();
                let target = inner
                    .panes
                    .get(&pane)
                    .ok_or_else(|| anyhow!("no such pane: {pane}"))?;
                // New splits open where the target pane's shell is now, like tmux.
                let cwd = target
                    .pid
                    .and_then(procinfo::cwd)
                    .or_else(|| {
                        inner
                            .state
                            .panes()
                            .find(|p| p.id == pane)
                            .map(|p| p.cwd.clone())
                    })
                    .unwrap_or_else(crate::paths::home);
                let spec = self.new_pane(&mut inner, &cwd, command)?;
                let id = spec.id.clone();
                let tab = inner
                    .state
                    .tab_of_pane_mut(&pane)
                    .expect("live pane is in the layout");
                tab.layout.split(&pane, direction, spec);
                self.created(&mut inner, &id);
                Response::Created { pane: id }
            }
            Request::Kill { id } => {
                let handles: Vec<PaneHandle> = {
                    let mut inner = self.lock();
                    let ids = inner
                        .state
                        .panes_under(&id)
                        .ok_or_else(|| anyhow!("no such pane, tab or workspace: {id}"))?;
                    for pane in &ids {
                        inner.state.remove_pane(pane);
                    }
                    self.layout_changed(&mut inner);
                    ids.iter().filter_map(|p| inner.panes.remove(p)).collect()
                };
                // Outside the lock: each exit reports back through `pane_event`.
                for mut h in handles {
                    h.kill();
                }
                Response::Ok
            }
            Request::Rename { id, name } => {
                let mut inner = self.lock();
                if !inner.state.rename(&id, &name) {
                    bail!("no such tab or workspace: {id}");
                }
                self.layout_changed(&mut inner);
                Response::Ok
            }
            Request::SendKeys { pane, keys } => {
                let keys = keys
                    .iter()
                    .map(|k| keys::parse(k))
                    .collect::<Result<Vec<_>, _>>();
                self.pane_tx(&pane)?
                    .send(PaneMsg::Keys(keys.map_err(|e| anyhow!(e))?))?;
                Response::Ok
            }
            Request::Send { pane, text } => {
                self.pane_tx(&pane)?
                    .send(PaneMsg::Input(text.into_bytes()))?;
                Response::Ok
            }
            Request::Capture { pane } => {
                // Wait outside the lock: the pane may be exiting, which needs the lock too.
                let (reply_tx, reply_rx) = mpsc::channel();
                self.pane_tx(&pane)?.send(PaneMsg::Capture(reply_tx))?;
                let text = reply_rx
                    .recv_timeout(Duration::from_secs(5))
                    .context("pane did not answer")?;
                Response::Capture { text }
            }
            Request::View { .. }
            | Request::Unview { .. }
            | Request::Key { .. }
            | Request::Paste { .. }
            | Request::Scroll { .. }
            | Request::Focus { .. }
            | Request::Wait { .. }
            | Request::Events
            | Request::Shutdown => {
                unreachable!("handled in serve")
            }
        })
    }
}
