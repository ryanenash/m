//! The layout the server persists: workspaces contain tabs, tabs contain a tree of split panes.
//!
//! This is everything needed to rebuild the session after the server dies. Running state
//! (PTYs, screens, attached clients) lives in the server and is never saved.

use crate::protocol::Direction;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct State {
    pub next_id: u64,
    pub workspaces: Vec<Workspace>,
}

/// One per project directory.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Workspace {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub tabs: Vec<Tab>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Tab {
    pub id: String,
    pub name: String,
    pub layout: Layout,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Layout {
    Pane(PaneSpec),
    Split {
        direction: Direction,
        /// Share of the space given to `first`.
        ratio: f32,
        first: Box<Layout>,
        second: Box<Layout>,
    },
}

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct PaneSpec {
    pub id: String,
    pub cwd: PathBuf,
    /// None means the user's login shell.
    pub command: Option<Vec<String>>,
    /// Set for Claude Code panes so a restart can `claude --resume` the same conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_session: Option<String>,
}

impl Layout {
    pub fn panes(&self) -> Vec<&PaneSpec> {
        match self {
            Layout::Pane(p) => vec![p],
            Layout::Split { first, second, .. } => {
                let mut v = first.panes();
                v.extend(second.panes());
                v
            }
        }
    }

    pub fn pane_mut(&mut self, id: &str) -> Option<&mut PaneSpec> {
        match self {
            Layout::Pane(p) => (p.id == id).then_some(p),
            Layout::Split { first, second, .. } => {
                first.pane_mut(id).or_else(|| second.pane_mut(id))
            }
        }
    }

    /// Replace pane `target` with a split holding it and `new`. False if `target` isn't here.
    pub fn split(&mut self, target: &str, direction: Direction, new: PaneSpec) -> bool {
        match self {
            Layout::Pane(p) if p.id == target => {
                let old = std::mem::take(p);
                *self = Layout::Split {
                    direction,
                    ratio: 0.5,
                    first: Box::new(Layout::Pane(old)),
                    second: Box::new(Layout::Pane(new)),
                };
                true
            }
            Layout::Pane(_) => false,
            Layout::Split { first, second, .. } => {
                first.split(target, direction, new.clone()) || second.split(target, direction, new)
            }
        }
    }

    /// Remove a pane, collapsing its parent split. None when nothing is left.
    fn without(self, id: &str) -> Option<Layout> {
        match self {
            Layout::Pane(p) if p.id == id => None,
            Layout::Pane(p) => Some(Layout::Pane(p)),
            Layout::Split {
                direction,
                ratio,
                first,
                second,
            } => match (first.without(id), second.without(id)) {
                (Some(a), Some(b)) => Some(Layout::Split {
                    direction,
                    ratio,
                    first: Box::new(a),
                    second: Box::new(b),
                }),
                (Some(only), None) | (None, Some(only)) => Some(only),
                (None, None) => None,
            },
        }
    }
}

impl State {
    pub fn alloc_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}{}", self.next_id)
    }

    pub fn panes(&self) -> impl Iterator<Item = &PaneSpec> {
        self.workspaces
            .iter()
            .flat_map(|w| &w.tabs)
            .flat_map(|t| t.layout.panes())
    }

    pub fn pane_mut(&mut self, id: &str) -> Option<&mut PaneSpec> {
        self.workspaces
            .iter_mut()
            .flat_map(|w| &mut w.tabs)
            .find_map(|t| t.layout.pane_mut(id))
    }

    pub fn tab_of_pane_mut(&mut self, id: &str) -> Option<&mut Tab> {
        self.workspaces
            .iter_mut()
            .flat_map(|w| &mut w.tabs)
            .find(|t| t.layout.panes().iter().any(|p| p.id == id))
    }

    /// Drop a pane, then any tab and workspace left empty. True if it existed.
    pub fn remove_pane(&mut self, id: &str) -> bool {
        let Some(tab) = self.tab_of_pane_mut(id) else {
            return false;
        };
        let placeholder = Layout::Pane(PaneSpec::default());
        let tab_id = tab.id.clone();
        match std::mem::replace(&mut tab.layout, placeholder).without(id) {
            Some(rest) => tab.layout = rest,
            None => {
                for w in &mut self.workspaces {
                    w.tabs.retain(|t| t.id != tab_id);
                }
                self.workspaces.retain(|w| !w.tabs.is_empty());
            }
        }
        true
    }

    /// The panes inside a pane, tab or workspace id. None if no such id.
    pub fn panes_under(&self, id: &str) -> Option<Vec<String>> {
        let ids = |tabs: &[Tab]| -> Vec<String> {
            tabs.iter()
                .flat_map(|t| t.layout.panes())
                .map(|p| p.id.clone())
                .collect()
        };
        if let Some(w) = self.workspaces.iter().find(|w| w.id == id) {
            return Some(ids(&w.tabs));
        }
        let tabs = self.workspaces.iter().flat_map(|w| &w.tabs);
        if let Some(t) = tabs.clone().find(|t| t.id == id) {
            return Some(ids(std::slice::from_ref(t)));
        }
        tabs.flat_map(|t| t.layout.panes())
            .any(|p| p.id == id)
            .then(|| vec![id.to_owned()])
    }

    /// Rename a tab or workspace. False if no such id.
    pub fn rename(&mut self, id: &str, name: &str) -> bool {
        for w in &mut self.workspaces {
            if w.id == id {
                w.name = name.into();
                return true;
            }
            if let Some(t) = w.tabs.iter_mut().find(|t| t.id == id) {
                t.name = name.into();
                return true;
            }
        }
        false
    }

    /// Add a tab to the workspace rooted at `root`, creating the workspace if needed.
    pub fn add_tab(&mut self, root: &Path, pane: PaneSpec) {
        let tab_id = self.alloc_id("t");
        let name = tab_name(&pane);
        let idx = match self.workspaces.iter().position(|w| w.root == root) {
            Some(i) => i,
            None => {
                let id = self.alloc_id("w");
                let name = root
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.display().to_string());
                self.workspaces.push(Workspace {
                    id,
                    name,
                    root: root.to_owned(),
                    tabs: vec![],
                });
                self.workspaces.len() - 1
            }
        };
        self.workspaces[idx].tabs.push(Tab {
            id: tab_id,
            name,
            layout: Layout::Pane(pane),
        });
    }
}

fn tab_name(pane: &PaneSpec) -> String {
    match &pane.command {
        Some(cmd) => program_name(cmd),
        None => "shell".into(),
    }
}

pub fn program_name(cmd: &[String]) -> String {
    cmd.first()
        .map(|c| {
            Path::new(c)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or(c.clone())
        })
        .unwrap_or_default()
}

pub fn load(path: &Path) -> anyhow::Result<Option<State>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Write via a temp file and rename, so a crash mid-write never leaves half a layout.
pub fn save(path: &Path, state: &State) -> anyhow::Result<()> {
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(state)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(id: &str) -> PaneSpec {
        PaneSpec {
            id: id.into(),
            cwd: "/".into(),
            ..Default::default()
        }
    }

    #[test]
    fn split_then_remove_collapses() {
        let mut s = State::default();
        s.add_tab(Path::new("/proj"), pane("p1"));
        let tab = s.tab_of_pane_mut("p1").unwrap();
        assert!(tab.layout.split("p1", Direction::Right, pane("p2")));
        assert!(tab.layout.split("p2", Direction::Down, pane("p3")));
        let ids = |s: &State| s.panes().map(|p| p.id.clone()).collect::<Vec<_>>();
        assert_eq!(ids(&s), ["p1", "p2", "p3"]);

        assert!(s.remove_pane("p2"));
        assert_eq!(ids(&s), ["p1", "p3"]);
        assert!(matches!(
            s.workspaces[0].tabs[0].layout,
            Layout::Split { .. }
        ));

        s.remove_pane("p1");
        assert!(matches!(s.workspaces[0].tabs[0].layout, Layout::Pane(_)));
        s.remove_pane("p3");
        assert!(s.workspaces.is_empty());
    }

    #[test]
    fn ids_resolve_to_their_panes() {
        let mut s = State::default();
        s.add_tab(Path::new("/a"), pane("p1")); // creates t1, w2
        s.add_tab(Path::new("/a"), pane("p2")); // t3
        assert_eq!(s.panes_under("w2").unwrap(), ["p1", "p2"]);
        assert_eq!(s.panes_under("t3").unwrap(), ["p2"]);
        assert_eq!(s.panes_under("p1").unwrap(), ["p1"]);
        assert!(s.panes_under("x9").is_none());
        assert!(s.rename("t3", "logs") && s.rename("w2", "api"));
        assert!(!s.rename("p1", "nope"));
        assert_eq!(
            (
                s.workspaces[0].name.as_str(),
                s.workspaces[0].tabs[1].name.as_str()
            ),
            ("api", "logs")
        );
    }

    #[test]
    fn one_workspace_per_root() {
        let mut s = State::default();
        s.add_tab(Path::new("/a"), pane("p1"));
        s.add_tab(Path::new("/a"), pane("p2"));
        s.add_tab(Path::new("/b"), pane("p3"));
        assert_eq!(s.workspaces.len(), 2);
        assert_eq!(s.workspaces[0].tabs.len(), 2);
    }
}
