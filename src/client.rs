//! Talking to the server: connect (starting it if needed), one-shot requests, and attach.

use crate::paths::Paths;
use crate::protocol::{Frame, Modes, Request, Response, read_msg, write_msg};
use anyhow::{Context, bail};
use base64::Engine;
use std::fmt::Write as _;
use std::io::{BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Ctrl-b, as in tmux. Configurable once the config file lands (milestone 3).
const PREFIX: u8 = 0x02;

pub struct Conn {
    reader: BufReader<UnixStream>,
    writer: Arc<Mutex<UnixStream>>,
}

impl Conn {
    fn new(stream: UnixStream) -> anyhow::Result<Self> {
        Ok(Conn {
            reader: BufReader::new(stream.try_clone()?),
            writer: Arc::new(Mutex::new(stream)),
        })
    }

    /// Connect, starting the server first if nothing is listening.
    pub fn connect(paths: &Paths) -> anyhow::Result<Self> {
        if let Some(c) = Self::connect_existing(paths)? {
            return Ok(c);
        }
        start_server(paths)?;
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(50));
            if let Some(c) = Self::connect_existing(paths)? {
                return Ok(c);
            }
        }
        bail!(
            "the m server did not start; see {}",
            paths.log_file().display()
        )
    }

    /// None when no server is running.
    pub fn connect_existing(paths: &Paths) -> anyhow::Result<Option<Self>> {
        use std::io::ErrorKind::{ConnectionRefused, NotFound};
        match UnixStream::connect(&paths.socket) {
            Ok(s) => Self::new(s).map(Some),
            Err(e) if matches!(e.kind(), NotFound | ConnectionRefused) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("connecting to {}", paths.socket.display())),
        }
    }

    pub fn send(&self, req: &Request) -> anyhow::Result<()> {
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        write_msg(&mut *w, req).context("sending to the m server")
    }

    pub fn recv(&mut self) -> anyhow::Result<Option<Response>> {
        Ok(read_msg(&mut self.reader)?)
    }

    /// Send a request and return its reply, turning server errors into `Err`.
    pub fn call(&mut self, req: &Request) -> anyhow::Result<Response> {
        self.send(req)?;
        match self.recv()? {
            Some(Response::Error { message }) => bail!(message),
            Some(r) => Ok(r),
            None => bail!("the m server closed the connection"),
        }
    }
}

fn start_server(paths: &Paths) -> anyhow::Result<()> {
    paths.ensure_dirs()?;
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.log_file())?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("server")
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    // Its own session, with no controlling terminal: closing this terminal or dropping SSH
    // sends SIGHUP to this session only, never to the server or the panes it owns.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("starting the m server")?;
    Ok(())
}

/// Full-screen view of one pane until the user detaches (prefix, then `d`) or it exits.
pub fn attach(paths: &Paths, pane: Option<String>) -> anyhow::Result<()> {
    let mut conn = Conn::connect(paths)?;
    let (cols, rows) = crossterm::terminal::size()?;
    conn.send(&Request::Attach {
        pane,
        cwd: std::env::current_dir()?,
        cols,
        rows,
    })?;
    let pane = match conn.recv()? {
        Some(Response::Attached { pane }) => pane,
        Some(Response::Error { message }) => bail!(message),
        other => bail!("unexpected reply from the m server: {other:?}"),
    };

    let guard = RawScreen::enter()?;
    let input = conn.writer.clone();
    std::thread::spawn(move || forward_input(&input));
    let resize = conn.writer.clone();
    let mut signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGWINCH])?;
    std::thread::spawn(move || {
        for _ in signals.forever() {
            if let Ok((cols, rows)) = crossterm::terminal::size() {
                let mut w = resize.lock().unwrap_or_else(|e| e.into_inner());
                let _ = write_msg(&mut *w, &Request::Resize { cols, rows });
            }
        }
    });

    let mut out = std::io::stdout().lock();
    let mut modes = Modes::default();
    let reason = loop {
        match conn.recv()? {
            Some(Response::Frame(f)) => {
                out.write_all(draw(&f, &mut modes).as_bytes())?;
                out.flush()?;
            }
            Some(Response::Detached { reason }) => break reason,
            Some(_) => {}
            None => break "the m server went away".into(),
        }
    };
    drop(out);
    drop(guard);
    println!("[detached from {pane}: {reason}]");
    // The input thread is parked in a blocking stdin read; exiting is the clean way out.
    std::process::exit(0);
}

/// Copy keystrokes to the server, catching the prefix key on the way.
fn forward_input(writer: &Mutex<UnixStream>) {
    let mut stdin = std::io::stdin().lock();
    let mut buf = [0u8; 4096];
    let mut after_prefix = false;
    let send = |req: &Request| {
        let mut w = writer.lock().unwrap_or_else(|e| e.into_inner());
        write_msg(&mut *w, req).is_ok()
    };
    while let Ok(n @ 1..) = stdin.read(&mut buf) {
        let mut keys = Vec::with_capacity(n);
        for &b in &buf[..n] {
            if after_prefix {
                after_prefix = false;
                match b {
                    b'd' => {
                        if !keys.is_empty() {
                            send(&input(&keys));
                        }
                        send(&Request::Detach);
                        return;
                    }
                    // Prefix twice sends the prefix key itself through to the pane.
                    PREFIX => keys.push(PREFIX),
                    _ => {}
                }
            } else if b == PREFIX {
                after_prefix = true;
            } else {
                keys.push(b);
            }
        }
        if !keys.is_empty() && !send(&input(&keys)) {
            return;
        }
    }
}

fn input(bytes: &[u8]) -> Request {
    Request::Input {
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    }
}

/// Turn a frame into escape sequences for the real terminal.
fn draw(f: &Frame, modes: &mut Modes) -> String {
    let rows = crossterm::terminal::size()
        .map(|(_, r)| r)
        .unwrap_or(f.rows);
    // Synchronized output: terminals that support it show the frame all at once.
    let mut s = String::from("\x1b[?2026h\x1b[?25l");
    if f.full {
        s.push_str("\x1b[0m\x1b[2J");
    }
    // Another client may have made the pane taller than this terminal; drop rows we can't show.
    for line in f.lines.iter().filter(|l| l.y < rows) {
        let _ = write!(s, "\x1b[{};1H", line.y + 1);
        for run in &line.runs {
            let _ = write!(s, "\x1b[0;{}m{}", run.sgr, run.text);
        }
        s.push_str("\x1b[0m\x1b[K");
    }
    let mut toggle = |on: bool, was: &mut bool, mode: u16| {
        if on != *was {
            let _ = write!(s, "\x1b[?{mode}{}", if on { 'h' } else { 'l' });
            *was = on;
        }
    };
    toggle(f.modes.app_cursor, &mut modes.app_cursor, 1);
    toggle(f.modes.bracketed_paste, &mut modes.bracketed_paste, 2004);
    toggle(f.modes.focus_events, &mut modes.focus_events, 1004);
    if let Some((x, y)) = f.cursor {
        let _ = write!(s, "\x1b[{};{}H\x1b[?25h", y + 1, x + 1);
    }
    s.push_str("\x1b[?2026l");
    s
}

/// Raw mode on the alternate screen, undone on drop even if attach fails midway.
struct RawScreen;

impl RawScreen {
    fn enter() -> anyhow::Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        // Autowrap off: a pane wider than this terminal gets clipped instead of wrapped.
        print!("\x1b[?1049h\x1b[?7l");
        std::io::stdout().flush()?;
        Ok(RawScreen)
    }
}

impl Drop for RawScreen {
    fn drop(&mut self) {
        print!("\x1b[?1l\x1b[?2004l\x1b[?1004l\x1b[?7h\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = std::io::stdout().flush();
        let _ = crossterm::terminal::disable_raw_mode();
    }
}
