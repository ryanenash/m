//! Talking to the server: connect, starting it if needed, and exchange messages.

use crate::paths::Paths;
use crate::protocol::{Request, Response, read_msg, write_msg};
use anyhow::{Context, bail};
use std::io::BufReader;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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

    /// A second handle for sending, e.g. from another thread. Sends are serialised.
    pub fn sender(&self) -> Sender {
        Sender(self.writer.clone())
    }

    /// Make `recv` give up after `d`; None waits forever.
    pub fn set_timeout(&self, d: Option<Duration>) -> anyhow::Result<()> {
        Ok(self.reader.get_ref().set_read_timeout(d)?)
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

#[derive(Clone)]
pub struct Sender(Arc<Mutex<UnixStream>>);

impl Sender {
    pub fn send(&self, req: &Request) -> anyhow::Result<()> {
        let mut w = self.0.lock().unwrap_or_else(|e| e.into_inner());
        write_msg(&mut *w, req).context("sending to the m server")
    }
}
