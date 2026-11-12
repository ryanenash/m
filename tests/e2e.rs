//! End-to-end: start a real server in a private socket/state dir and drive it through the CLI.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

struct Env {
    dir: PathBuf,
}

impl Env {
    fn new(name: &str) -> Self {
        // Under /tmp, not $TMPDIR: socket paths are limited to ~104 bytes, and macOS's $TMPDIR
        // (/var/folders/…/T/) uses up most of that.
        let dir = PathBuf::from("/tmp").join(format!("m-e2e-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        Env {
            dir: std::fs::canonicalize(&dir).unwrap(),
        }
    }

    fn m(&self, args: &[&str]) -> String {
        let out = self.m_raw(args);
        assert!(
            out.status.success(),
            "m {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn m_raw(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_m"))
            .args(args)
            .env("M_SOCKET", self.dir.join("m.sock"))
            .env("M_STATE_DIR", self.dir.join("state"))
            .env("CLAUDE_CONFIG_DIR", self.dir.join("claude-config"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.dir.join("bin").display(),
                    std::env::var("PATH").unwrap()
                ),
            )
            .env("SHELL", "/bin/sh")
            .env("M_CONFIG", self.dir.join("config.toml"))
            .output()
            .unwrap()
    }

    /// Speak the socket protocol directly, as any client may.
    fn connect(
        &self,
    ) -> (
        std::os::unix::net::UnixStream,
        BufReader<std::os::unix::net::UnixStream>,
    ) {
        self.m(&["ls"]); // make sure the server is up
        let s = std::os::unix::net::UnixStream::connect(self.dir.join("m.sock")).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let r = BufReader::new(s.try_clone().unwrap());
        (s, r)
    }

    fn server_pid(&self) -> i32 {
        let lock = std::fs::read_to_string(self.dir.join("state/server.lock")).unwrap();
        lock.trim().parse().unwrap()
    }

    fn crash_server(&self) {
        let pid = self.server_pid();
        unsafe { libc::kill(pid, libc::SIGKILL) };
        wait_until("server to die", || unsafe { libc::kill(pid, 0) } != 0);
    }

    fn state(&self) -> serde_json::Value {
        serde_json::from_str(&self.m(&["ls", "--json"])).unwrap()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Ok(lock) = std::fs::read_to_string(self.dir.join("state/server.lock"))
            && let Ok(pid) = lock.trim().parse::<i32>()
        {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        if std::env::var_os("M_KEEP").is_none() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "timed out waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn pane_ids(state: &serde_json::Value) -> Vec<String> {
    fn walk(l: &serde_json::Value, out: &mut Vec<String>) {
        if l["type"] == "pane" {
            out.push(l["id"].as_str().unwrap().into());
        } else {
            walk(&l["first"], out);
            walk(&l["second"], out);
        }
    }
    let mut out = vec![];
    for w in state["workspaces"].as_array().unwrap() {
        for t in w["tabs"].as_array().unwrap() {
            walk(&t["layout"], &mut out);
        }
    }
    out
}

#[test]
fn panes_survive_a_server_crash_with_layout_and_cwd() {
    let env = Env::new("crash");
    let work = env.dir.join("work");
    std::fs::create_dir_all(work.join("sub")).unwrap();
    let p1 = env
        .m(&["new", "-c", work.to_str().unwrap()])
        .trim()
        .to_owned();
    let p2 = env.m(&["split", &p1, "--down"]).trim().to_owned();
    env.m(&["send", &p1, "cd sub", "--enter"]);
    // The server polls each shell's cwd and saves it.
    let saved = env.dir.join("state/state.json");
    wait_until("cwd to be saved", || {
        std::fs::read_to_string(&saved)
            .unwrap()
            .contains("work/sub\"")
    });

    env.crash_server();
    let state = env.state(); // starts a fresh server, which restores
    assert_eq!(pane_ids(&state), [p1.clone(), p2]);
    let layout = &state["workspaces"][0]["tabs"][0]["layout"];
    assert_eq!(layout["type"], "split");
    assert_eq!(layout["direction"], "down");

    env.m(&["send", &p1, "echo here=$(pwd)", "--enter"]);
    let want = format!("here={}", work.join("sub").display());
    wait_until("restored shell to answer", || {
        env.m(&["capture", &p1]).contains(&want)
    });
}

#[test]
fn exited_and_killed_panes_leave_the_layout() {
    let env = Env::new("exit");
    let work = env.dir.join("work");
    let p1 = env
        .m(&["new", "-c", work.to_str().unwrap()])
        .trim()
        .to_owned();
    let p2 = env.m(&["split", &p1]).trim().to_owned();
    let p3 = env.m(&["split", &p2]).trim().to_owned();
    env.m(&["send", &p2, "exit", "--enter"]);
    wait_until("p2 to go", || {
        pane_ids(&env.state()) == [p1.clone(), p3.clone()]
    });
    env.m(&["kill", &p1]);
    assert_eq!(pane_ids(&env.state()), std::slice::from_ref(&p3));
    env.m(&["kill", &p3]);
    assert!(env.state()["workspaces"].as_array().unwrap().is_empty());
}

#[test]
fn claude_panes_resume_their_session() {
    let env = Env::new("claude");
    // A stand-in `claude` that prints how it was launched, then waits.
    let bin = env.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let stub = bin.join("claude");
    std::fs::write(&stub, "#!/bin/sh\necho \"args: $*\"\nexec sleep 600\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

    let work = env.dir.join("work");
    let p = env
        .m(&[
            "new",
            "-c",
            work.to_str().unwrap(),
            "--",
            "claude",
            "--model",
            "opus",
        ])
        .trim()
        .to_owned();
    let session = env.state()["workspaces"][0]["tabs"][0]["layout"]["claude_session"]
        .as_str()
        .unwrap()
        .to_owned();
    let first = format!("args: --model opus --session-id {session}");
    wait_until("first launch", || env.m(&["capture", &p]).contains(&first));

    // Once Claude has written a transcript, a restart resumes it.
    let project = env.dir.join("claude-config/projects/some-project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join(format!("{session}.jsonl")), "").unwrap();
    env.crash_server();
    env.state();
    let resumed = format!("args: --model opus --resume {session}");
    wait_until("resume", || env.m(&["capture", &p]).contains(&resumed));
}

#[test]
fn run_wait_prints_output_and_exits_with_the_code() {
    let env = Env::new("run");
    let out = env.m_raw(&["run", "--wait", "--", "sh", "-c", "seq 1 300; exit 3"]);
    assert_eq!(out.status.code(), Some(3));
    let text = String::from_utf8(out.stdout).unwrap();
    // Nothing lost at either end, even though the process exits right after writing.
    assert!(
        text.starts_with("1\n2\n") && text.ends_with("\n300\n"),
        "{text}"
    );

    // A big burst right before exit: the final capture must include the very last line.
    let out = env.m_raw(&["run", "--wait", "--", "seq", "1", "100000"]);
    assert!(
        String::from_utf8(out.stdout)
            .unwrap()
            .ends_with("\n100000\n")
    );

    // `wait` on a pane that already finished still gets its result.
    let p = env
        .m(&["run", "--", "sh", "-c", "echo quick"])
        .trim()
        .to_owned();
    std::thread::sleep(Duration::from_millis(500));
    let out = env.m_raw(&["wait", &p]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "quick\n");
}

#[test]
fn send_key_interrupts_and_capture_tails() {
    let env = Env::new("keys");
    let work = env.dir.join("work");
    let p = env
        .m(&["new", "-c", work.to_str().unwrap()])
        .trim()
        .to_owned();
    env.m(&["send", &p, "sleep 600", "--enter"]);
    std::thread::sleep(Duration::from_millis(300));
    env.m(&["send-key", &p, "C-c"]);
    env.m(&["send", &p, "echo after-interrupt", "--enter"]);
    wait_until("the shell to come back", || {
        env.m(&["capture", &p, "-n", "2"])
            .contains("after-interrupt")
    });
    assert!(env.m_raw(&["send-key", &p, "NoSuchKey"]).status.code() == Some(1));
}

#[test]
fn events_stream_over_the_socket() {
    let env = Env::new("events");
    let (mut s, mut r) = env.connect();
    s.write_all(b"{\"type\":\"events\"}\n").unwrap();
    let mut next = || {
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()
    };
    assert_eq!(next()["type"], "ok");

    let p = env
        .m(&["run", "--", "sh", "-c", "exit 7"])
        .trim()
        .to_owned();
    let mut seen = vec![];
    while !seen
        .iter()
        .any(|e: &serde_json::Value| e["event"] == "pane_exited")
    {
        let msg = next();
        assert_eq!(msg["type"], "event");
        seen.push(msg);
    }
    let kinds: Vec<_> = seen
        .iter()
        .map(|e| e["event"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(kinds[..2], ["pane_created", "layout_changed"]);
    assert!(kinds.contains(&"layout_changed".into()));
    let exit = seen.last().unwrap();
    assert_eq!(
        (exit["pane"].as_str(), exit["code"].as_i64()),
        (Some(p.as_str()), Some(7))
    );
}

#[test]
fn tabs_and_workspaces_rename_and_close() {
    let env = Env::new("tabs");
    let work = env.dir.join("work");
    let w = work.to_str().unwrap();
    env.m(&["new", "-c", w]);
    env.m(&["new", "-c", w]);
    let state = env.state();
    let ws = &state["workspaces"][0];
    let (ws_id, tab2) = (
        ws["id"].as_str().unwrap(),
        ws["tabs"][1]["id"].as_str().unwrap(),
    );

    env.m(&["rename", tab2, "logs"]);
    env.m(&["rename", ws_id, "api"]);
    let state = env.state();
    assert_eq!(state["workspaces"][0]["name"], "api");
    assert_eq!(state["workspaces"][0]["tabs"][1]["name"], "logs");

    env.m(&["kill", tab2]);
    assert_eq!(pane_ids(&env.state()).len(), 1);
    env.m(&["kill", ws_id]);
    assert!(env.state()["workspaces"].as_array().unwrap().is_empty());
    assert!(env.m_raw(&["kill", "w999"]).status.code() == Some(1));
}

#[test]
fn other_commands_come_back_as_shells() {
    let env = Env::new("cmd");
    let work = env.dir.join("work");
    let p = env
        .m(&["new", "-c", work.to_str().unwrap(), "--", "sleep", "600"])
        .trim()
        .to_owned();
    env.crash_server();
    let state = env.state();
    assert!(state["workspaces"][0]["tabs"][0]["layout"]["command"].is_null());
    env.m(&["send", &p, "echo i-am-a-shell", "--enter"]);
    wait_until("a shell", || {
        env.m(&["capture", &p]).contains("i-am-a-shell")
    });
}

/// The real TUI in a PTY, with libghostty as the terminal: it parses the TUI's output and
/// answers the queries the TUI sends at startup, just as the user's terminal would.
struct Tui {
    writer: Box<dyn Write + Send>,
    output: std::sync::mpsc::Receiver<Vec<u8>>,
    term: libghostty_vt::Terminal<'static, 'static>,
    replies: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

impl Tui {
    fn start(env: &Env) -> Tui {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        let (cols, rows) = (100, 30);
        let pty = native_pty_system()
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_m"));
        cmd.cwd(env.dir.join("work"));
        cmd.env("M_SOCKET", env.dir.join("m.sock"));
        cmd.env("M_STATE_DIR", env.dir.join("state"));
        cmd.env("M_CONFIG", env.dir.join("none.toml"));
        cmd.env("SHELL", "/bin/sh");
        cmd.env("TERM", "xterm-256color");
        let child = pty.slave.spawn_command(cmd).unwrap();
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().unwrap();
        let (tx, output) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n @ 1..) = std::io::Read::read(&mut reader, &mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let replies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let r = replies.clone();
        let mut term = libghostty_vt::Terminal::new(cols, rows).unwrap();
        term.on_pty_write(move |_, data| r.lock().unwrap().extend_from_slice(data))
            .unwrap();
        // Keep the master alive for the life of the test, or the PTY hangs up.
        let writer = pty.master.take_writer().unwrap();
        std::mem::forget(pty.master);
        Tui {
            writer,
            output,
            term,
            replies,
            child,
        }
    }

    fn screen(&mut self) -> String {
        while let Ok(bytes) = self.output.try_recv() {
            self.term.vt_write(&bytes);
        }
        let replies: Vec<u8> = std::mem::take(&mut *self.replies.lock().unwrap());
        if !replies.is_empty() {
            self.writer.write_all(&replies).unwrap();
        }
        let mut f = libghostty_vt::fmt::Formatter::new(&self.term).unwrap();
        f.set_format(libghostty_vt::fmt::Format::Plain).unwrap();
        String::from_utf8_lossy(&f.format_alloc(None).unwrap()).into_owned()
    }

    fn wait_for(&mut self, text: &str) {
        let start = Instant::now();
        loop {
            let screen = self.screen();
            if screen.contains(text) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "no {text:?} on screen:\n{screen}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn typed(&mut self, bytes: &str) {
        self.writer.write_all(bytes.as_bytes()).unwrap();
    }
}

#[test]
fn tui_types_splits_and_detaches_leaving_panes_running() {
    let env = Env::new("tui");
    let mut tui = Tui::start(&env);
    tui.wait_for("C-b ? for help");
    tui.wait_for("p1 shell");

    tui.typed("echo tui-$((40+2))\r");
    tui.wait_for("tui-42");

    tui.typed("\x02%"); // prefix, then split side by side
    wait_until("two panes", || pane_ids(&env.state()).len() == 2);
    let right = pane_ids(&env.state())[1].clone();
    tui.wait_for(&format!("{right} shell"));
    // The new pane has the focus, and its PTY is sized to its share of the screen: half the
    // 71-column body less the divider, by 30 rows less tab bar, status line and title bar.
    tui.typed("stty size\r");
    tui.wait_for("27 35");

    tui.typed("\x02d"); // detach
    wait_until("the TUI to exit", || {
        matches!(tui.child.try_wait(), Ok(Some(_)))
    });
    assert_eq!(pane_ids(&env.state()).len(), 2, "panes outlive the TUI");
}

#[test]
fn agent_state_from_osc_7501_with_notifications() {
    let env = Env::new("agent");
    let notified = env.dir.join("notified.log");
    std::fs::write(
        env.dir.join("config.toml"),
        format!(
            "notify_command = [\"sh\", \"-c\", \"echo \\\"$1 | $2\\\" >> {}\", \"notify\"]\n",
            notified.display()
        ),
    )
    .unwrap();
    // A stand-in agent: probe, check the exact reply, then report states as Claude does.
    let script = r#"
        stty raw -echo
        printf '\033]7501;?\007'
        reply=$(dd bs=1 count=9 2>/dev/null | od -An -c | tr -d ' \n')
        stty sane
        [ "$reply" = '033]7501;?\a' ] && echo probe-ok || echo "probe-bad:$reply"
        printf '\033]7501;state=working:app=claude-code\007'
        sleep 0.3
        printf '\033]7501;state=blocked:app=claude-code:kind=permission:msg=%s\007' "$(printf 'allow rm?' | base64)"
        sleep 600
    "#;
    let (mut s, mut r) = env.connect();
    s.write_all(b"{\"type\":\"events\"}\n").unwrap();
    let mut next = || {
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        serde_json::from_str::<serde_json::Value>(&line).unwrap()
    };
    assert_eq!(next()["type"], "ok");
    let work = env.dir.join("work");
    let p = env
        .m(&[
            "new",
            "-c",
            work.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            script,
        ])
        .trim()
        .to_owned();

    let mut states = vec![];
    while states.len() < 2 {
        let msg = next();
        if msg["event"] == "agent" {
            assert_eq!(msg["pane"], p.as_str());
            states.push(msg["agent"].clone());
        }
    }
    assert_eq!(states[0]["state"], "working");
    assert_eq!(
        (
            states[1]["state"].as_str(),
            states[1]["kind"].as_str(),
            states[1]["msg"].as_str()
        ),
        (Some("blocked"), Some("permission"), Some("allow rm?"))
    );
    wait_until("probe answered in order", || {
        env.m(&["capture", &p]).contains("probe-ok")
    });
    assert_eq!(env.state()["panes"][&p]["agent"]["state"], "blocked");
    wait_until("notification", || {
        std::fs::read_to_string(&notified).is_ok_and(|n| n.contains(" · p1 | needs you: allow rm?"))
    });
}

#[test]
fn skill_setup_installs_into_claude_config() {
    let env = Env::new("skill");
    let out = env.m(&["skill", "setup"]);
    let path = env.dir.join("claude-config/skills/m/SKILL.md");
    assert_eq!(out.trim(), format!("installed {}", path.display()));
    assert!(
        std::fs::read_to_string(&path)
            .unwrap()
            .starts_with("---\nname: m\n")
    );
    assert!(env.m(&["skill", "setup"]).contains("is up to date"));
}

#[test]
fn wait_agent_follows_turns() {
    let env = Env::new("waitagent");
    let script = r#"
        stty raw -echo
        printf '\033]7501;?\007'
        dd bs=1 count=9 >/dev/null 2>&1
        stty sane
        sleep 1
        printf '\033]7501;state=idle:app=claude-code\007'
        sleep 1.5
        printf '\033]7501;state=working:app=claude-code\007'
        sleep 0.5
        printf '\033]7501;state=done:app=claude-code:msg=%s\007' "$(printf 'all good' | base64)"
        sleep 1
        printf '\033]7501;state=blocked:app=claude-code:kind=permission\007'
        sleep 600
    "#;
    let work = env.dir.join("work");
    let p = env
        .m(&[
            "new",
            "-c",
            work.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            script,
        ])
        .trim()
        .to_owned();
    let wait = || {
        let out = env.m_raw(&["wait", &p, "--agent", "--timeout", "10"]);
        (
            out.status.code(),
            String::from_utf8(out.stdout).unwrap().trim().to_owned(),
        )
    };
    // Not reported yet: ready at its first idle.
    assert_eq!(wait(), (Some(0), "idle".into()));
    // Already idle: waits for a whole turn.
    assert_eq!(wait(), (Some(0), "done: all good".into()));
    // Blocked is exit code 2.
    assert_eq!(wait(), (Some(2), "blocked: permission".into()));
    let out = env.m_raw(&["wait", "p999", "--agent"]);
    assert_eq!(out.status.code(), Some(1));
}
