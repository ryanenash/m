//! Agent state from OSC 7501, the program-status sequence Claude Code emits.
//!
//! Claude only reports its state once its probe `OSC 7501 ; ?` gets a reply, so `m` answers
//! the probe and then reads what Claude says about itself: no screen-scraping, no hooks.
//! Claude batches the probe with a DA1 query as a sentinel and treats the probe as unanswered
//! if the DA1 reply arrives first. The reply must therefore go out at the probe's exact place
//! in the output stream, which is why the scanner reports where each sequence ends.
//!
//! Format, fields joined by colons (`title` and `msg` are base64):
//! `OSC 7501 ; state=<s>:app=claude-code[:id=…][:kind=…][:progress=0-100][:title=…][:msg=…]`
//! and `state=clear[:id=…]`. Statuses with an `id` are subagents or background tasks.

use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What a terminal answers to the probe; Claude accepts any OSC 7501 starting with `?`.
pub const PROBE_REPLY: &[u8] = b"\x1b]7501;?\x07";

/// Longest OSC we buffer while looking for 7501; longer ones are let through unexamined.
const MAX_OSC: usize = 8 * 1024;

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// `working`, `blocked`, `done`, `idle`, `error`, or whatever a newer agent sends.
    pub state: String,
    /// Why it is blocked: `permission`, `question`, `auth`, …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
}

/// An agent running in a pane: its own status, plus any subagents or tasks it reports.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct Agent {
    pub app: String,
    #[serde(flatten)]
    pub status: Status,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tasks: BTreeMap<String, Status>,
}

/// One parsed OSC 7501 payload (the part after `7501;`).
#[derive(Debug, PartialEq)]
pub enum Report {
    Probe,
    Set {
        app: Option<String>,
        id: Option<String>,
        status: Status,
    },
    Clear {
        id: Option<String>,
    },
}

pub fn parse(payload: &str) -> Option<Report> {
    if payload.starts_with('?') {
        return Some(Report::Probe);
    }
    let mut fields = BTreeMap::new();
    for part in payload.split(':') {
        let (k, v) = part.split_once('=')?;
        fields.insert(k, v);
    }
    let text = |k: &str| {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(fields.get(k)?)
            .ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    };
    let id = fields.get("id").map(|s| s.to_string());
    let state = fields.get("state")?.to_string();
    if state == "clear" {
        return Some(Report::Clear { id });
    }
    Some(Report::Set {
        app: fields.get("app").map(|s| s.to_string()),
        id,
        status: Status {
            state,
            kind: fields.get("kind").map(|s| s.to_string()),
            progress: fields.get("progress").and_then(|p| p.parse().ok()),
            title: text("title"),
            msg: text("msg"),
        },
    })
}

/// Apply a report to a pane's agent. Returns true if anything changed.
pub fn apply(agent: &mut Option<Agent>, report: Report) -> bool {
    let before = agent.clone();
    match report {
        Report::Probe => return false,
        Report::Clear { id: None } => *agent = None,
        Report::Clear { id: Some(id) } => {
            if let Some(a) = agent {
                a.tasks.remove(&id);
            }
        }
        Report::Set {
            app,
            id: None,
            status,
        } => {
            let a = agent.get_or_insert_with(Agent::default);
            if let Some(app) = app {
                a.app = app;
            }
            a.status = status;
        }
        Report::Set {
            app,
            id: Some(id),
            status,
        } => {
            let a = agent.get_or_insert_with(|| Agent {
                app: app.unwrap_or_default(),
                ..Default::default()
            });
            a.tasks.insert(id, status);
        }
    }
    *agent != before
}

/// Finds OSC 7501 sequences in a PTY byte stream, across read boundaries.
#[derive(Default)]
pub struct Scanner {
    state: ScanState,
    osc: Vec<u8>,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum ScanState {
    #[default]
    Ground,
    Esc,
    Osc,
    /// ESC seen inside an OSC: `\` makes it the ST terminator.
    OscEsc,
    /// An OSC too long to be ours, skipped until it ends.
    Skip,
}

impl Scanner {
    /// The OSC 7501 payloads completed in `bytes`, each with the offset just past its end.
    pub fn scan(&mut self, bytes: &[u8]) -> Vec<(usize, String)> {
        use ScanState::*;
        let mut found = vec![];
        for (i, &b) in bytes.iter().enumerate() {
            self.state = match (self.state, b) {
                (Ground, 0x1b) => Esc,
                (Ground, _) => Ground,
                (Esc, b']') => {
                    self.osc.clear();
                    Osc
                }
                (Esc, 0x1b) => Esc,
                (Esc, _) => Ground,
                (Osc | Skip, 0x07) | (OscEsc, b'\\') => {
                    if self.state != Skip
                        && let Some(payload) = self.osc.strip_prefix(b"7501;")
                    {
                        found.push((i + 1, String::from_utf8_lossy(payload).into_owned()));
                    }
                    Ground
                }
                (Osc, 0x1b) => OscEsc,
                (Skip, 0x1b) => OscEsc,
                // ESC followed by anything but `\` cancels the OSC and starts a new sequence.
                (OscEsc, b']') => {
                    self.osc.clear();
                    Osc
                }
                (OscEsc, _) => Ground,
                (Osc, _) if self.osc.len() >= MAX_OSC => Skip,
                (Osc, b) => {
                    self.osc.push(b);
                    Osc
                }
                (Skip, _) => Skip,
            };
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    #[test]
    fn finds_sequences_split_across_reads() {
        let mut s = Scanner::default();
        let mut all = vec![];
        let stream =
            b"hi\x1b]0;title\x07\x1b]7501;?\x07\x1b[c\x1b]7501;state=idle:app=claude-code\x1b\\x";
        // Feed one byte at a time: the worst case for a streaming parser.
        for (i, byte) in stream.iter().enumerate() {
            for (end, p) in s.scan(std::slice::from_ref(byte)) {
                all.push((i + end, p));
            }
        }
        assert_eq!(
            all,
            [
                (21, "?".to_string()),
                (59, "state=idle:app=claude-code".to_string())
            ]
        );
        assert_eq!(&stream[..21], b"hi\x1b]0;title\x07\x1b]7501;?\x07");
    }

    #[test]
    fn parses_claude_reports() {
        let p = format!(
            "state=blocked:app=claude-code:kind=permission:progress=40:msg={}",
            b64("Bash: rm -rf x")
        );
        let Some(Report::Set { app, id, status }) = parse(&p) else {
            panic!()
        };
        assert_eq!((app.as_deref(), id), (Some("claude-code"), None));
        assert_eq!(status.kind.as_deref(), Some("permission"));
        assert_eq!(status.progress, Some(40));
        assert_eq!(status.msg.as_deref(), Some("Bash: rm -rf x"));
        assert_eq!(parse("?"), Some(Report::Probe));
        assert_eq!(
            parse("state=clear:id=t1"),
            Some(Report::Clear {
                id: Some("t1".into())
            })
        );
        assert_eq!(parse("garbage"), None);
    }

    #[test]
    fn tasks_and_clear() {
        let mut agent = None;
        let set = |state: &str, id: Option<&str>| {
            parse(&format!(
                "state={state}:app=claude-code{}",
                id.map(|i| format!(":id={i}")).unwrap_or_default()
            ))
            .unwrap()
        };
        assert!(apply(&mut agent, set("working", None)));
        assert!(apply(&mut agent, set("working", Some("a1"))));
        assert!(!apply(&mut agent, set("working", Some("a1"))), "no change");
        assert_eq!(agent.as_ref().unwrap().tasks.len(), 1);
        assert!(apply(&mut agent, parse("state=clear:id=a1").unwrap()));
        assert!(agent.as_ref().unwrap().tasks.is_empty());
        assert!(apply(&mut agent, parse("state=clear").unwrap()));
        assert!(agent.is_none());
    }

    #[test]
    fn long_foreign_osc_is_skipped() {
        let mut s = Scanner::default();
        let mut long = b"\x1b]52;c;".to_vec();
        long.extend(std::iter::repeat_n(b'A', MAX_OSC * 2));
        long.extend(b"\x07\x1b]7501;?\x07");
        assert_eq!(s.scan(&long).len(), 1);
    }
}
