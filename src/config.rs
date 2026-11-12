//! The one config file: `$M_CONFIG`, else `$XDG_CONFIG_HOME/m/config.toml`, else
//! `~/.config/m/config.toml` (on macOS too, like most terminal tools). Every key is optional.
//!
//! ```toml
//! prefix = "C-b"       # tmux-style key name, see `m send-key --help`
//! sidebar = true
//! sidebar_width = 28
//! mouse = true         # click to focus, wheel to scroll; hold Shift to select text
//! notifications = true # when an agent needs you or finishes
//! notify_command = ["ntfy", "publish", "mytopic"]  # optional: gets title and body appended
//! ```

use crate::keys::{self, KeySpec};
use anyhow::Context;
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Deserialize, Debug, Clone, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub prefix: String,
    pub sidebar: bool,
    pub sidebar_width: u16,
    pub mouse: bool,
    pub notifications: bool,
    pub notify_command: Option<Vec<String>>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            prefix: "C-b".into(),
            sidebar: true,
            sidebar_width: 28,
            mouse: true,
            notifications: true,
            notify_command: None,
        }
    }
}

impl Config {
    pub fn prefix_key(&self) -> anyhow::Result<KeySpec> {
        keys::parse(&self.prefix).map_err(|e| anyhow::anyhow!("config `prefix`: {e}"))
    }
}

pub fn path() -> PathBuf {
    if let Some(p) = std::env::var_os("M_CONFIG") {
        return p.into();
    }
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::paths::home().join(".config"))
        .join("m/config.toml")
}

/// The defaults when there is no file; an error for a file that is there but wrong, so a typo
/// is reported instead of silently ignored.
pub fn load() -> anyhow::Result<Config> {
    let path = path();
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let cfg = parse(&text).with_context(|| format!("in {}", path.display()))?;
    Ok(cfg)
}

fn parse(text: &str) -> anyhow::Result<Config> {
    let cfg: Config = toml::from_str(text)?;
    cfg.prefix_key()?;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_file_keeps_defaults() {
        let cfg = parse("prefix = \"C-a\"\nmouse = false\n").unwrap();
        assert_eq!(cfg.prefix_key().unwrap(), keys::parse("C-a").unwrap());
        assert!(!cfg.mouse && cfg.sidebar);
    }

    #[test]
    fn mistakes_are_errors() {
        assert!(parse("prefx = \"C-a\"").is_err());
        assert!(parse("prefix = \"C-Nope\"").is_err());
    }
}
