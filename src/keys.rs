//! Key names for `m send-key`, tmux style: `Enter`, `C-c`, `M-x`, `S-Tab`, `Up`, `F5`, `a`.
//!
//! Parsing lives here; turning a key into bytes is the screen's job, because the right bytes
//! depend on modes the app in the pane has set (application cursor keys, kitty keyboard).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Named {
    Enter,
    Tab,
    Escape,
    Space,
    Backspace,
    Delete,
    Insert,
    Home,
    End,
    PageUp,
    PageDown,
    Up,
    Down,
    Left,
    Right,
    F(u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyCode {
    Named(Named),
    Char(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeySpec {
    pub code: KeyCode,
    #[serde(default)]
    pub ctrl: bool,
    #[serde(default)]
    pub alt: bool,
    #[serde(default)]
    pub shift: bool,
}

pub fn parse(spec: &str) -> Result<KeySpec, String> {
    let (mut ctrl, mut alt, mut shift) = (false, false, false);
    let mut rest = spec;
    // A lone "-" or "C--" is the minus key, not a modifier prefix.
    while rest.len() > 2 && rest.as_bytes()[1] == b'-' {
        match rest.as_bytes()[0].to_ascii_uppercase() {
            b'C' => ctrl = true,
            b'M' | b'A' => alt = true,
            b'S' => shift = true,
            _ => break,
        }
        rest = &rest[2..];
    }
    let mut chars = rest.chars();
    let code = match (chars.next(), chars.next()) {
        (Some(c), None) => KeyCode::Char(c),
        _ => KeyCode::Named(named(rest).ok_or_else(|| format!("unknown key: {spec}"))?),
    };
    Ok(KeySpec {
        code,
        ctrl,
        alt,
        shift,
    })
}

fn named(name: &str) -> Option<Named> {
    use Named::*;
    Some(match name.to_ascii_lowercase().as_str() {
        "enter" | "return" | "cr" => Enter,
        "tab" => Tab,
        "escape" | "esc" => Escape,
        "space" => Space,
        "bspace" | "backspace" | "bs" => Backspace,
        "delete" | "del" | "dc" => Delete,
        "insert" | "ic" => Insert,
        "home" => Home,
        "end" => End,
        "pageup" | "pgup" | "ppage" => PageUp,
        "pagedown" | "pgdn" | "npage" => PageDown,
        "up" => Up,
        "down" => Down,
        "left" => Left,
        "right" => Right,
        f if f.starts_with('f') => match f[1..].parse() {
            Ok(n @ 1..=12) => F(n),
            _ => return None,
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, ctrl: bool, alt: bool, shift: bool) -> KeySpec {
        KeySpec {
            code,
            ctrl,
            alt,
            shift,
        }
    }

    #[test]
    fn parses_tmux_style_names() {
        assert_eq!(
            parse("Enter"),
            Ok(key(KeyCode::Named(Named::Enter), false, false, false))
        );
        assert_eq!(
            parse("C-c"),
            Ok(key(KeyCode::Char('c'), true, false, false))
        );
        assert_eq!(
            parse("C-M-Up"),
            Ok(key(KeyCode::Named(Named::Up), true, true, false))
        );
        assert_eq!(
            parse("S-Tab"),
            Ok(key(KeyCode::Named(Named::Tab), false, false, true))
        );
        assert_eq!(
            parse("f12"),
            Ok(key(KeyCode::Named(Named::F(12)), false, false, false))
        );
        assert_eq!(parse("-"), Ok(key(KeyCode::Char('-'), false, false, false)));
        assert_eq!(
            parse("C--"),
            Ok(key(KeyCode::Char('-'), true, false, false))
        );
        assert!(parse("F13").is_err());
        assert!(parse("Bogus").is_err());
    }
}
