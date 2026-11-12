//! One running pane: a PTY, the process in it and the screen model fed from its output.
//!
//! The libghostty terminal is not `Send`, so each pane gets an actor thread that owns its
//! screen, and everything else talks to it through a channel. Two helper threads feed that
//! channel: one reads PTY output, one waits for the process to exit.

use crate::agent::{self, Agent, Report};
use crate::keys::KeySpec;
use crate::protocol::Response;
use crate::screen::{GhosttyScreen, Screen, ScreenEvent};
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

/// After the process exits, how long to wait for more output before giving up on EOF. Bounded
/// because a background job can hold the PTY open long after the main process is gone.
/// Counted from the last message, so a queued backlog is always fed in full.
const DRAIN_LIMIT: Duration = Duration::from_millis(300);

pub enum PaneMsg {
    Output(Vec<u8>),
    /// Nothing more will come from the PTY.
    Eof,
    Input(Vec<u8>),
    Keys(Vec<KeySpec>),
    Paste(String),
    /// Lines to scroll the view (negative is up), or None for back to the bottom.
    Scroll(Option<isize>),
    Resize(u16, u16),
    /// Start streaming frames to a client. It gets a full frame first.
    Subscribe(u64, Sender<Response>),
    Unsubscribe(u64),
    Capture(Sender<String>),
    /// The exit code, or None when a signal ended the process.
    Exited(Option<i32>),
}

/// What a pane tells the server about itself.
pub enum PaneEvent {
    Title(String),
    /// The agent in the pane reported a new state (None: it cleared its state).
    Agent(Option<Agent>),
    Bell,
    /// The process ended. `text` is the final scrollback and screen.
    Exited {
        code: Option<i32>,
        text: String,
    },
}

pub type NotifyFn = Box<dyn Fn(PaneEvent) + Send>;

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

pub fn spawn(l: Launch, notify: NotifyFn) -> anyhow::Result<PaneHandle> {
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
                    return;
                }
            }
            let _ = out.send(PaneMsg::Eof);
        })?;
    let done = tx.clone();
    std::thread::Builder::new()
        .name(format!("{}-wait", l.id))
        .spawn(move || {
            let code = match child.wait() {
                Ok(status) if status.signal().is_none() => Some(status.exit_code() as i32),
                _ => None,
            };
            let _ = done.send(PaneMsg::Exited(code));
        })?;
    let (id, cols, rows) = (l.id, l.cols, l.rows);
    std::thread::Builder::new()
        .name(id.clone())
        .spawn(move || run(&id, pty.master, writer, cols, rows, rx, notify))?;
    Ok(PaneHandle { tx, pid, killer })
}

fn run(
    id: &str,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    cols: u16,
    rows: u16,
    rx: Receiver<PaneMsg>,
    notify: NotifyFn,
) {
    // Both shared with the screen, which writes replies to terminal queries into the PTY and
    // reports title changes and bells.
    let writer = Rc::new(RefCell::new(writer));
    let notify = Rc::new(notify);
    let (replies, screen_notify) = (writer.clone(), notify.clone());
    let mut screen = match GhosttyScreen::new(
        cols,
        rows,
        Box::new(move |event| match event {
            ScreenEvent::Reply(data) => {
                let _ = replies.borrow_mut().write_all(data);
            }
            ScreenEvent::Title(t) => screen_notify(PaneEvent::Title(t)),
            ScreenEvent::Bell => screen_notify(PaneEvent::Bell),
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
    let mut eof = false;
    let mut scanner = agent::Scanner::default();
    let mut agent: Option<Agent> = None;
    // Set once the process has exited: its code, and when to stop waiting for output.
    let mut exited: Option<(Option<i32>, Instant)> = None;

    loop {
        if let Some((code, _)) = exited
            && eof
        {
            return finish(&notify, &screen, code);
        }
        let deadline = frame_due.into_iter().chain(exited.map(|(_, d)| d)).min();
        let msg = match deadline {
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            Some(due) => rx.recv_timeout(due.saturating_duration_since(Instant::now())),
        };
        let msg = match msg {
            Ok(m) => m,
            Err(RecvTimeoutError::Timeout) => {
                // Exited, and the PTY has been quiet for a while without reaching EOF.
                if let Some((code, until)) = exited
                    && until <= Instant::now()
                {
                    return finish(&notify, &screen, code);
                }
                if frame_due.is_some_and(|d| d <= Instant::now()) {
                    if let Some(f) = screen.frame(full_due) {
                        subs.retain(|(_, tx)| {
                            let frame = f.clone();
                            tx.send(Response::Frame {
                                pane: id.to_owned(),
                                frame,
                            })
                            .is_ok()
                        });
                    }
                    (frame_due, full_due) = (None, false);
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match msg {
            PaneMsg::Output(bytes) => {
                // Feed up to each OSC 7501, then act on it, so a probe reply lands in order.
                let mut start = 0;
                for (end, payload) in scanner.scan(&bytes) {
                    screen.feed(&bytes[start..end]);
                    start = end;
                    match agent::parse(&payload) {
                        Some(Report::Probe) => {
                            let _ = writer.borrow_mut().write_all(agent::PROBE_REPLY);
                        }
                        Some(report) => {
                            if agent::apply(&mut agent, report) {
                                notify(PaneEvent::Agent(agent.clone()));
                            }
                        }
                        None => eprintln!("{id}: unreadable OSC 7501: {payload:?}"),
                    }
                }
                screen.feed(&bytes[start..]);
            }
            PaneMsg::Eof => eof = true,
            // Typing into a pane jumps its view back to the live screen, as in Ghostty.
            PaneMsg::Input(bytes) => {
                screen.scroll(None);
                let _ = writer.borrow_mut().write_all(&bytes);
            }
            PaneMsg::Keys(keys) => {
                screen.scroll(None);
                let bytes: Vec<u8> = keys.iter().flat_map(|k| screen.encode_key(k)).collect();
                let _ = writer.borrow_mut().write_all(&bytes);
            }
            PaneMsg::Paste(text) => {
                screen.scroll(None);
                let _ = writer.borrow_mut().write_all(&screen.encode_paste(&text));
            }
            PaneMsg::Scroll(lines) => screen.scroll(lines),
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
            PaneMsg::Exited(code) => exited = Some((code, Instant::now())),
        }
        if let Some((code, _)) = exited {
            exited = Some((code, Instant::now() + DRAIN_LIMIT));
        }
        if !subs.is_empty() && frame_due.is_none() {
            frame_due = Some(Instant::now() + FRAME_DELAY);
        }
    }
}

fn finish(notify: &NotifyFn, screen: &impl Screen, code: Option<i32>) {
    notify(PaneEvent::Exited {
        code,
        text: screen.text(),
    });
}
