//! Desktop notifications when an agent needs you or finishes.
//!
//! macOS uses `osascript`, Linux `notify-send`. A `notify_command` in the config replaces
//! both; it gets the title and body as its last two arguments.

use crate::agent::Agent;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

/// What to say about a change in an agent's state, if it is worth interrupting someone for.
pub fn message(before: Option<&Agent>, after: Option<&Agent>) -> Option<String> {
    let was = before.map(|a| a.status.state.as_str());
    let now = after?;
    let detail = |fallback: &str| {
        now.status
            .msg
            .clone()
            .or(now.status.kind.clone())
            .unwrap_or_else(|| fallback.to_owned())
    };
    match (was, now.status.state.as_str()) {
        (Some("blocked"), "blocked") => None,
        (_, "blocked") => Some(format!("needs you: {}", detail("waiting"))),
        (Some("working"), "done") => Some(match &now.status.msg {
            Some(m) => format!("finished: {m}"),
            None => "finished".into(),
        }),
        (Some("working"), "error") => Some(format!("failed: {}", detail("error"))),
        _ => None,
    }
}

pub fn send(command: Option<&[String]>, title: &str, body: &str) {
    let mut cmd = match command {
        Some([prog, args @ ..]) => {
            let mut c = Command::new(prog);
            c.args(args).args([title, body]);
            c
        }
        _ => platform(title, body),
    };
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // Off the caller's thread: notifiers can be slow, and the child must be waited for.
    std::thread::spawn(move || {
        static WARNED: AtomicBool = AtomicBool::new(false);
        let failed = match cmd.output() {
            Ok(out) if out.status.success() => None,
            Ok(out) => Some(String::from_utf8_lossy(&out.stderr).trim().to_owned()),
            Err(e) => Some(e.to_string()),
        };
        // Once per server: a headless box without a notification daemon fails every time.
        if let Some(why) = failed
            && !WARNED.swap(true, Ordering::Relaxed)
        {
            eprintln!("notification failed ({why}); further failures are not logged");
        }
    });
}

#[cfg(target_os = "macos")]
fn platform(title: &str, body: &str) -> Command {
    let quote = |s: &str| format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""));
    let mut c = Command::new("osascript");
    c.arg("-e").arg(format!(
        "display notification {} with title {}",
        quote(body),
        quote(title)
    ));
    c
}

#[cfg(not(target_os = "macos"))]
fn platform(title: &str, body: &str) -> Command {
    let mut c = Command::new("notify-send");
    c.args(["--app-name=m", title, body]);
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::Status;

    fn agent(state: &str, msg: Option<&str>) -> Agent {
        Agent {
            app: "claude-code".into(),
            status: Status {
                state: state.into(),
                msg: msg.map(String::from),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn only_transitions_worth_a_ping() {
        let working = agent("working", None);
        let blocked = agent("blocked", Some("Bash: cargo test"));
        assert_eq!(
            message(Some(&working), Some(&blocked)).as_deref(),
            Some("needs you: Bash: cargo test")
        );
        assert_eq!(
            message(Some(&blocked), Some(&blocked)),
            None,
            "still blocked"
        );
        assert_eq!(
            message(None, Some(&agent("blocked", None))).as_deref(),
            Some("needs you: waiting")
        );
        assert_eq!(
            message(Some(&working), Some(&agent("done", None))).as_deref(),
            Some("finished")
        );
        assert_eq!(
            message(Some(&working), Some(&agent("error", Some("rate limited")))).as_deref(),
            Some("failed: rate limited")
        );
        assert_eq!(message(Some(&agent("idle", None)), Some(&working)), None);
        assert_eq!(
            message(Some(&agent("done", None)), Some(&agent("idle", None))),
            None
        );
        assert_eq!(message(Some(&working), None), None, "cleared");
    }
}
