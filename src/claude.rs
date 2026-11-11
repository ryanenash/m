//! Making Claude Code panes restorable.
//!
//! `m` starts Claude with a session id it chooses (`--session-id`), so after a server restart
//! it can `claude --resume <id>` that exact conversation. Plain `--continue` would pick the
//! newest conversation in the directory, which is wrong when two Claude panes share one.

use crate::model::program_name;
use std::path::PathBuf;

/// Markers Claude Code puts in its children's environment. When the server is autostarted
/// by an agent, panes would inherit them, and Claude in a pane would then think it is a
/// child session and stop saving transcripts, so `--resume` would find nothing.
/// They also carry the parent session's messaging socket and token.
pub const INHERITED_SESSION_VARS: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_PID",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
];

pub fn is_claude(argv: &[String]) -> bool {
    program_name(argv) == "claude"
}

/// Session-selecting flags in `argv`: (explicit id if any, whether any were present).
fn session_flags(argv: &[String]) -> (Option<String>, bool) {
    let mut it = argv.iter().skip(1).peekable();
    let (mut id, mut any) = (None, false);
    while let Some(a) = it.next() {
        if let Some(v) = a
            .strip_prefix("--session-id=")
            .or_else(|| a.strip_prefix("--resume="))
        {
            (id, any) = (Some(v.to_owned()), true);
        } else if matches!(a.as_str(), "--session-id" | "--resume" | "-r") {
            any = true;
            // `--resume` alone opens a picker; only a following non-flag is an id.
            if let Some(v) = it.next_if(|v| !v.starts_with('-')) {
                id = Some(v.clone());
            }
        } else if matches!(a.as_str(), "--continue" | "-c") {
            any = true;
        }
    }
    (id, any)
}

fn strip_session_flags(argv: &[String]) -> Vec<String> {
    let mut out = vec![];
    let mut it = argv.iter().peekable();
    while let Some(a) = it.next() {
        if a.starts_with("--session-id=")
            || a.starts_with("--resume=")
            || matches!(a.as_str(), "--continue" | "-c")
        {
            continue;
        }
        if matches!(a.as_str(), "--session-id" | "--resume" | "-r") {
            it.next_if(|v| !v.starts_with('-'));
            continue;
        }
        out.push(a.clone());
    }
    out
}

/// For a new pane: the argv to run and the session id to remember.
pub fn launch(argv: &[String]) -> (Vec<String>, Option<String>) {
    match session_flags(argv) {
        (Some(id), _) => (argv.to_vec(), Some(id)),
        // The user chose `--continue` or the picker; we can't know the id in advance.
        (None, true) => (argv.to_vec(), None),
        (None, false) => {
            let id = uuid::Uuid::new_v4().to_string();
            let mut v = argv.to_vec();
            v.extend(["--session-id".into(), id.clone()]);
            (v, Some(id))
        }
    }
}

/// For a pane being restored after a server restart.
pub fn relaunch(argv: &[String], session: Option<&str>) -> Vec<String> {
    let mut v = strip_session_flags(argv);
    match session {
        // `--resume` fails for a conversation that never got a message (no transcript yet),
        // so reuse the id for a fresh one instead.
        Some(id) if transcript_exists(id) => v.extend(["--resume".into(), id.into()]),
        Some(id) => v.extend(["--session-id".into(), id.into()]),
        None => v.push("--continue".into()),
    }
    v
}

fn transcript_exists(id: &str) -> bool {
    let config = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::home().join(".claude"));
    let file = format!("{id}.jsonl");
    std::fs::read_dir(config.join("projects"))
        .into_iter()
        .flatten()
        .flatten()
        .any(|project| project.path().join(&file).exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn new_pane_gets_a_session_id() {
        let (argv, id) = launch(&v("claude --model opus"));
        let id = id.unwrap();
        assert_eq!(argv, v(&format!("claude --model opus --session-id {id}")));
    }

    #[test]
    fn explicit_ids_are_kept() {
        assert_eq!(launch(&v("claude --resume abc")).1.as_deref(), Some("abc"));
        assert_eq!(
            launch(&v("claude --session-id=xyz")).1.as_deref(),
            Some("xyz")
        );
        assert_eq!(launch(&v("claude -c")), (v("claude -c"), None));
        assert_eq!(launch(&v("claude --resume --model x")).1, None);
    }

    #[test]
    fn relaunch_replaces_session_flags() {
        assert_eq!(
            relaunch(&v("claude --model x --session-id old"), None),
            v("claude --model x --continue")
        );
        // No transcript for this id exists, so it is reused as a fresh session id.
        assert_eq!(
            relaunch(&v("claude -c --resume --model x"), Some("00000000-none")),
            v("claude --model x --session-id 00000000-none")
        );
    }
}
