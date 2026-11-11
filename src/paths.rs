//! Where the socket, the saved layout and the server log live.

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Paths {
    pub socket: PathBuf,
    pub state_dir: PathBuf,
}

impl Paths {
    /// `M_SOCKET` and `M_STATE_DIR` override the defaults, so tests and a second
    /// instance never touch the real server.
    pub fn from_env() -> Self {
        let socket = std::env::var_os("M_SOCKET")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let dir = std::env::var_os("XDG_RUNTIME_DIR")
                    .map(|d| PathBuf::from(d).join("m"))
                    .unwrap_or_else(|| {
                        PathBuf::from(format!("/tmp/m-{}", unsafe { libc::getuid() }))
                    });
                dir.join("default.sock")
            });
        let state_dir = std::env::var_os("M_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                std::env::var_os("XDG_STATE_HOME")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| home().join(".local/state"))
                    .join("m")
            });
        Paths { socket, state_dir }
    }

    pub fn state_file(&self) -> PathBuf {
        self.state_dir.join("state.json")
    }

    pub fn lock_file(&self) -> PathBuf {
        self.state_dir.join("server.lock")
    }

    pub fn log_file(&self) -> PathBuf {
        self.state_dir.join("server.log")
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        // The socket accepts keystrokes for every shell, so only we may reach it.
        b.recursive(true).mode(0o700);
        if let Some(dir) = self.socket.parent() {
            b.create(dir)?;
        }
        b.create(&self.state_dir)
    }
}

pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}
