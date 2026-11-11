//! End-to-end: start a real server in a private socket/state dir and drive it through the CLI.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

struct Env {
    dir: PathBuf,
}

impl Env {
    fn new(name: &str) -> Self {
        // Kept short: Unix socket paths are limited to ~104 bytes.
        let dir = std::env::temp_dir().join(format!("m-e2e-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        Env {
            dir: std::fs::canonicalize(&dir).unwrap(),
        }
    }

    fn m(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_m"))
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
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "m {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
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
        let _ = std::fs::remove_dir_all(&self.dir);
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
