//! The server: owns every PTY, serves clients over the Unix socket and persists the layout.
//!
//! It runs in its own session (see `client::start_server`), so closing the terminal, dropping
//! SSH or detaching never touches the panes. If the server itself dies, the next start reads
//! `state.json` and rebuilds the same workspaces, tabs and splits with fresh shells.

use crate::model::{self, PaneSpec, State};
use crate::pane::{self, Launch, PaneHandle, PaneMsg};
use crate::paths::Paths;
use crate::protocol::{Request, Response, read_msg, write_msg};
use crate::{claude, procinfo};
use anyhow::{Context, anyhow, bail};
use base64::Engine;
use std::collections::HashMap;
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

pub struct Server {
    paths: Paths,
    inner: Mutex<Inner>,
    next_client: AtomicU64,
}

struct Inner {
    state: State,
    panes: HashMap<String, PaneHandle>,
    last_attached: Option<String>,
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
    let server = Arc::new(Server {
        paths: paths.clone(),
        inner: Mutex::new(Inner {
            state: State::default(),
            panes: HashMap::new(),
            last_attached: None,
        }),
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

    /// Bring back every pane from a previous server with a fresh process in its old directory.
    fn restore(self: &Arc<Self>, mut state: State) {
        let mut inner = self.lock();
        let specs: Vec<PaneSpec> = state.panes().cloned().collect();
        for spec in specs {
            let argv = spec.command.as_ref().map(|cmd| {
                if claude::is_claude(cmd) {
                    claude::relaunch(cmd, spec.claude_session.as_deref())
                } else {
                    cmd.clone()
                }
            });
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
            move || {
                if let Some(server) = weak.upgrade() {
                    server.pane_exited(&pane_id);
                }
            },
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

    fn pane_exited(&self, id: &str) {
        let mut inner = self.lock();
        inner.panes.remove(id);
        if inner.last_attached.as_deref() == Some(id) {
            inner.last_attached = None;
        }
        if inner.state.remove_pane(id) {
            eprintln!("{id} exited");
            self.save(&inner);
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
        let mut attached: Option<Sender<PaneMsg>> = None;
        let detach = |attached: &mut Option<Sender<PaneMsg>>| {
            if let Some(pane) = attached.take() {
                let _ = pane.send(PaneMsg::Unsubscribe(client));
            }
        };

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
                Request::Attach {
                    pane,
                    cwd,
                    cols,
                    rows,
                } => {
                    detach(&mut attached);
                    match self.attach_target(pane, &cwd) {
                        Ok((id, pane_tx)) => {
                            let _ = tx.send(Response::Attached { pane: id });
                            let _ = pane_tx.send(PaneMsg::Resize(cols, rows));
                            let _ = pane_tx.send(PaneMsg::Subscribe(client, tx.clone()));
                            attached = Some(pane_tx);
                        }
                        Err(e) => {
                            let _ = tx.send(Response::Error {
                                message: e.to_string(),
                            });
                        }
                    }
                }
                Request::Input { data } => {
                    if let (Some(pane), Ok(bytes)) = (
                        &attached,
                        base64::engine::general_purpose::STANDARD.decode(data),
                    ) {
                        let _ = pane.send(PaneMsg::Input(bytes));
                    }
                }
                Request::Resize { cols, rows } => {
                    if let Some(pane) = &attached {
                        let _ = pane.send(PaneMsg::Resize(cols, rows));
                    }
                }
                Request::Detach => {
                    detach(&mut attached);
                    let _ = tx.send(Response::Detached {
                        reason: "detached".into(),
                    });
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
        detach(&mut attached);
    }

    fn attach_target(
        self: &Arc<Self>,
        pane: Option<String>,
        cwd: &Path,
    ) -> anyhow::Result<(String, Sender<PaneMsg>)> {
        let mut inner = self.lock();
        let id = match pane {
            Some(id) => id,
            None => {
                let last = inner
                    .last_attached
                    .clone()
                    .filter(|id| inner.panes.contains_key(id));
                match last.or_else(|| inner.state.panes().next().map(|p| p.id.clone())) {
                    Some(id) => id,
                    None => {
                        let spec = self.new_pane(&mut inner, cwd, None)?;
                        let id = spec.id.clone();
                        inner.state.add_tab(cwd, spec);
                        self.save(&inner);
                        id
                    }
                }
            }
        };
        let tx = inner
            .panes
            .get(&id)
            .map(|h| h.tx.clone())
            .ok_or_else(|| anyhow!("no such pane: {id}"))?;
        inner.last_attached = Some(id.clone());
        Ok((id, tx))
    }

    fn request(self: &Arc<Self>, req: Request) -> anyhow::Result<Response> {
        Ok(match req {
            Request::Ls => Response::Ls {
                state: self.lock().state.clone(),
            },
            Request::New { cwd, command } => {
                let mut inner = self.lock();
                let spec = self.new_pane(&mut inner, &cwd, command)?;
                let id = spec.id.clone();
                inner.state.add_tab(&cwd, spec);
                self.save(&inner);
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
                self.save(&inner);
                Response::Created { pane: id }
            }
            Request::Kill { pane } => {
                let mut handle = {
                    let mut inner = self.lock();
                    let handle = inner
                        .panes
                        .remove(&pane)
                        .ok_or_else(|| anyhow!("no such pane: {pane}"))?;
                    inner.state.remove_pane(&pane);
                    self.save(&inner);
                    handle
                };
                handle.kill();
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
            Request::Attach { .. }
            | Request::Input { .. }
            | Request::Resize { .. }
            | Request::Detach
            | Request::Shutdown => {
                unreachable!("handled in serve")
            }
        })
    }
}
