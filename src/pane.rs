//! One running pane: a PTY, the process in it and the screen model fed from its output.
//!
//! The libghostty terminal is not `Send`, so each pane gets an actor thread that owns its
//! screen, and everything else talks to it through a channel. Two helper threads feed that
//! channel: one reads PTY output, one waits for the process to exit.

use crate::protocol::Response;
use crate::screen::{GhosttyScreen, Screen};
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::cell::RefCell;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

/// Output is batched for this long before a frame goes out, so a burst of output costs
/// one redraw instead of hundreds.
const FRAME_DELAY: Duration = Duration::from_millis(8);

pub enum PaneMsg {
    Output(Vec<u8>),
    Input(Vec<u8>),
    Resize(u16, u16),
    /// Start streaming frames to a client. It gets a full frame first.
    Subscribe(u64, Sender<Response>),
    Unsubscribe(u64),
    Capture(Sender<String>),
    Exited,
}

pub struct PaneHandle {
    pub tx: Sender<PaneMsg>,
    pub pid: Option<u32>,
    killer: Box<dyn ChildKiller + Send + Sync>,
}

impl PaneHandle {
    pub fn kill(&mut self) {
        let _ = self.killer.kill();
    }
}

pub struct Launch {
    pub id: String,
    pub cwd: PathBuf,
    /// None runs the user's login shell.
    pub argv: Option<Vec<String>>,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

pub fn spawn(l: Launch, on_exit: impl FnOnce() + Send + 'static) -> anyhow::Result<PaneHandle> {
    let size = PtySize {
        rows: l.rows,
        cols: l.cols,
        pixel_width: 0,
        pixel_height: 0,
    };
    let pty = native_pty_system().openpty(size)?;
    let mut cmd = match &l.argv {
        None => CommandBuilder::new_default_prog(),
        Some(argv) => {
            let mut c = CommandBuilder::new(&argv[0]);
            c.args(&argv[1..]);
            c
        }
    };
    cmd.cwd(&l.cwd);
    // The server inherits the first client's environment; when that client ran inside tmux,
    // shells in m would otherwise believe they are in tmux too.
    cmd.env_remove("TMUX");
    cmd.env_remove("TMUX_PANE");
    for var in crate::claude::INHERITED_SESSION_VARS {
        cmd.env_remove(var);
    }
    for (k, v) in &l.env {
        cmd.env(k, v);
    }
    let mut child = pty.slave.spawn_command(cmd)?;
    drop(pty.slave);

    let pid = child.process_id();
    let killer = child.clone_killer();
    let mut reader = pty.master.try_clone_reader()?;
    let writer = pty.master.take_writer()?;
    let (tx, rx) = mpsc::channel();

    let out = tx.clone();
    std::thread::Builder::new()
        .name(format!("{}-read", l.id))
        .spawn(move || {
            let mut buf = vec![0u8; 64 * 1024];
            // Ends with EIO once the last process holding the PTY exits.
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                if out.send(PaneMsg::Output(buf[..n].to_vec())).is_err() {
                    break;
                }
            }
        })?;
    let done = tx.clone();
    std::thread::Builder::new()
        .name(format!("{}-wait", l.id))
        .spawn(move || {
            let _ = child.wait();
            let _ = done.send(PaneMsg::Exited);
        })?;
    let (id, cols, rows) = (l.id, l.cols, l.rows);
    std::thread::Builder::new()
        .name(id.clone())
        .spawn(move || run(&id, pty.master, writer, cols, rows, rx, on_exit))?;
    Ok(PaneHandle { tx, pid, killer })
}

fn run(
    id: &str,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    cols: u16,
    rows: u16,
    rx: Receiver<PaneMsg>,
    on_exit: impl FnOnce(),
) {
    // Shared with the screen, which writes replies to terminal queries into the PTY.
    let writer = Rc::new(RefCell::new(writer));
    let replies = writer.clone();
    let mut screen = match GhosttyScreen::new(
        cols,
        rows,
        Box::new(move |data| {
            let _ = replies.borrow_mut().write_all(data);
        }),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{id}: cannot create screen: {e}");
            return;
        }
    };
    let mut subs: Vec<(u64, Sender<Response>)> = vec![];
    let mut frame_due: Option<Instant> = None;
    let mut full_due = false;

    loop {
        let msg = match frame_due {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(due) => rx.recv_timeout(due.saturating_duration_since(Instant::now())),
        };
        let msg = match msg {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => {
                if let Some(f) = screen.frame(full_due) {
                    subs.retain(|(_, tx)| tx.send(Response::Frame(f.clone())).is_ok());
                }
                (frame_due, full_due) = (None, false);
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match msg {
            PaneMsg::Output(bytes) => screen.feed(&bytes),
            PaneMsg::Input(bytes) => {
                let _ = writer.borrow_mut().write_all(&bytes);
            }
            PaneMsg::Resize(cols, rows) => {
                if (cols, rows) != screen.size() && cols > 0 && rows > 0 {
                    let size = PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    };
                    if let Err(e) = master.resize(size) {
                        eprintln!("{id}: pty resize failed: {e}");
                    }
                    screen.resize(cols, rows);
                    full_due = true;
                }
            }
            PaneMsg::Subscribe(client, tx) => {
                subs.push((client, tx));
                // Everyone gets the full frame: rendering it consumes the dirty rows the
                // existing subscribers were still owed.
                full_due = true;
            }
            PaneMsg::Unsubscribe(client) => subs.retain(|(c, _)| *c != client),
            PaneMsg::Capture(reply) => {
                let _ = reply.send(screen.text());
            }
            PaneMsg::Exited => {
                for (_, tx) in &subs {
                    let _ = tx.send(Response::Detached {
                        reason: "pane exited".into(),
                    });
                }
                on_exit();
                return;
            }
        }
        if !subs.is_empty() && frame_due.is_none() {
            frame_due = Some(Instant::now() + FRAME_DELAY);
        }
    }
}
