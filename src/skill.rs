//! `m skill setup`: install the Claude Code skill that teaches agents to drive `m`.
//!
//! The skill text is `skill/SKILL.md` in the repo, built into the binary so it always matches
//! the commands this binary has.

use anyhow::{Context, bail};
use std::path::{Path, PathBuf};

pub const SKILL: &str = include_str!("../skill/SKILL.md");

/// Marks a file as ours, so setup may refresh it; without it, the file is the user's.
const MARKER: &str = "<!-- Installed by `m skill setup`, which rewrites this file. Delete this line to keep your edits. -->";

pub fn content() -> String {
    format!("{SKILL}\n{MARKER}\n")
}

/// Where skills live: `./.claude` for one project, else `$CLAUDE_CONFIG_DIR` or `~/.claude`.
pub fn config_dir(project: bool) -> anyhow::Result<PathBuf> {
    if project {
        return Ok(std::env::current_dir()?.join(".claude"));
    }
    Ok(std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::home().join(".claude")))
}

pub enum Outcome {
    Installed(PathBuf),
    UpToDate(PathBuf),
}

pub fn install(config_dir: &Path, force: bool) -> anyhow::Result<Outcome> {
    let path = config_dir.join("skills/m/SKILL.md");
    let new = content();
    match std::fs::read_to_string(&path) {
        Ok(old) if old == new => return Ok(Outcome::UpToDate(path)),
        Ok(old) if !old.contains(MARKER) && !force => bail!(
            "{} exists and was not written by m (or its marker line was removed to keep edits); \
             use --force to replace it",
            path.display()
        ),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    }
    std::fs::create_dir_all(path.parent().expect("has a parent"))?;
    std::fs::write(&path, new).with_context(|| format!("writing {}", path.display()))?;
    Ok(Outcome::Installed(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skill_has_frontmatter_claude_code_needs() {
        let front = SKILL
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .unwrap()
            .0;
        assert!(front.lines().any(|l| l == "name: m"));
        assert!(
            front
                .lines()
                .any(|l| l.starts_with("description: ") && l.len() > 60)
        );
    }

    #[test]
    fn refreshes_its_own_file_but_not_the_users() {
        let dir = std::env::temp_dir().join(format!("m-skill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(
            install(&dir, false).unwrap(),
            Outcome::Installed(_)
        ));
        assert!(matches!(
            install(&dir, false).unwrap(),
            Outcome::UpToDate(_)
        ));
        let path = dir.join("skills/m/SKILL.md");

        // An older version of our own file is replaced.
        std::fs::write(&path, format!("old\n{MARKER}\n")).unwrap();
        assert!(matches!(
            install(&dir, false).unwrap(),
            Outcome::Installed(_)
        ));

        // A file the user owns is left alone unless forced.
        std::fs::write(&path, "my own notes").unwrap();
        assert!(install(&dir, false).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "my own notes");
        assert!(matches!(
            install(&dir, true).unwrap(),
            Outcome::Installed(_)
        ));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
