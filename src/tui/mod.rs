//! The full-screen client: workspaces, tabs, split panes, a sidebar, and a tmux-style prefix.
//!
//! Two threads feed one channel: one reads server messages, one reads terminal input. The
//! main loop hands each to `Ui`, sends the requests it returns, and redraws. Keys are sent
//! to the server as structured keys and encoded there with each pane's own modes, so the
//! real terminal's key encoding never has to match what the app inside expects.

mod render;
mod ui;

use crate::client::Conn;
use crate::config;
use crate::keys::{KeyCode as K, KeySpec, Named};
use crate::paths::Paths;
use crate::protocol::Response;
use ratatui::crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, KeyboardEnhancementFlags, MouseButton,
    MouseEventKind, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::{execute, terminal};
use std::sync::mpsc;
use ui::Ui;

/// Lines per mouse wheel notch.
const WHEEL_LINES: i32 = 3;

enum Input {
    Server(Response),
    ServerGone,
    Term(Event),
}

pub fn run(paths: &Paths, pane: Option<String>) -> anyhow::Result<()> {
    let cfg = config::load()?;
    let mouse = cfg.mouse;
    let mut conn = Conn::connect(paths)?;
    let server = conn.sender();
    let (tx, rx) = mpsc::channel();

    let from_server = tx.clone();
    std::thread::spawn(move || {
        while let Ok(Some(resp)) = conn.recv() {
            if from_server.send(Input::Server(resp)).is_err() {
                return;
            }
        }
        let _ = from_server.send(Input::ServerGone);
    });

    let size = terminal::size()?;
    let mut ui = Ui::new(cfg, size, std::env::current_dir()?, pane)?;
    let mut term = ratatui::init();
    // Disambiguated keys let Shift-Enter, Ctrl-i vs Tab and friends reach the apps in panes.
    let enhanced = terminal::supports_keyboard_enhancement().unwrap_or(false);
    let _restore = Restore { mouse, enhanced };
    execute!(std::io::stdout(), EnableBracketedPaste)?;
    if mouse {
        execute!(std::io::stdout(), EnableMouseCapture)?;
    }
    if enhanced {
        execute!(
            std::io::stdout(),
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        )?;
    }
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if tx.send(Input::Term(ev)).is_err() {
                return;
            }
        }
    });

    for req in Ui::hello() {
        server.send(&req)?;
    }
    let mut gone = false;
    while !ui.quit && !gone {
        // Handle everything queued before drawing once.
        let mut next = Some(rx.recv()?);
        while let Some(input) = next {
            let reqs = match input {
                Input::Server(resp) => ui.on_response(resp),
                Input::ServerGone => {
                    gone = true;
                    vec![]
                }
                Input::Term(ev) => on_term(&mut ui, ev),
            };
            for req in reqs {
                server.send(&req)?;
            }
            next = rx.try_recv().ok();
        }
        for req in ui.sync() {
            server.send(&req)?;
        }
        term.draw(|f| render::draw(f, &ui))?;
    }
    drop(_restore);
    if gone {
        eprintln!("m: the server went away");
    }
    Ok(())
}

fn on_term(ui: &mut Ui, ev: Event) -> Vec<crate::protocol::Request> {
    match ev {
        Event::Key(k) if k.kind != KeyEventKind::Release => {
            key_spec(k).map(|k| ui.on_key(k)).unwrap_or_default()
        }
        Event::Paste(text) => ui.on_paste(text),
        Event::Resize(w, h) => {
            ui.on_resize(w, h);
            vec![]
        }
        Event::Mouse(m) => match m.kind {
            MouseEventKind::Down(MouseButton::Left) => ui.on_click(m.column, m.row),
            MouseEventKind::ScrollUp => ui.on_wheel(m.column, m.row, -WHEEL_LINES),
            MouseEventKind::ScrollDown => ui.on_wheel(m.column, m.row, WHEEL_LINES),
            _ => vec![],
        },
        _ => vec![],
    }
}

/// A crossterm key as our structured key, or None for keys we don't forward.
fn key_spec(k: KeyEvent) -> Option<KeySpec> {
    let m = k.modifiers;
    let mut shift = m.contains(KeyModifiers::SHIFT);
    let code = match k.code {
        // The character already carries Shift ('A', '!'); flagging it again would double it.
        KeyCode::Char(' ') => K::Named(Named::Space),
        KeyCode::Char(c) => {
            shift = false;
            K::Char(c)
        }
        KeyCode::Enter => K::Named(Named::Enter),
        KeyCode::Tab => K::Named(Named::Tab),
        KeyCode::BackTab => {
            shift = true;
            K::Named(Named::Tab)
        }
        KeyCode::Esc => K::Named(Named::Escape),
        KeyCode::Backspace => K::Named(Named::Backspace),
        KeyCode::Delete => K::Named(Named::Delete),
        KeyCode::Insert => K::Named(Named::Insert),
        KeyCode::Home => K::Named(Named::Home),
        KeyCode::End => K::Named(Named::End),
        KeyCode::PageUp => K::Named(Named::PageUp),
        KeyCode::PageDown => K::Named(Named::PageDown),
        KeyCode::Up => K::Named(Named::Up),
        KeyCode::Down => K::Named(Named::Down),
        KeyCode::Left => K::Named(Named::Left),
        KeyCode::Right => K::Named(Named::Right),
        KeyCode::F(n @ 1..=12) => K::Named(Named::F(n)),
        _ => return None,
    };
    Some(KeySpec {
        code,
        ctrl: m.contains(KeyModifiers::CONTROL),
        alt: m.contains(KeyModifiers::ALT),
        shift,
    })
}

/// Undo terminal modes on the way out, including on errors.
struct Restore {
    mouse: bool,
    enhanced: bool,
}

impl Drop for Restore {
    fn drop(&mut self) {
        let mut out = std::io::stdout();
        if self.enhanced {
            let _ = execute!(out, PopKeyboardEnhancementFlags);
        }
        if self.mouse {
            let _ = execute!(out, DisableMouseCapture);
        }
        let _ = execute!(out, DisableBracketedPaste);
        ratatui::restore();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(code: KeyCode, m: KeyModifiers) -> Option<KeySpec> {
        key_spec(KeyEvent::new(code, m))
    }

    #[test]
    fn crossterm_keys_become_specs() {
        let p = |s| crate::keys::parse(s).ok();
        assert_eq!(ev(KeyCode::Char('b'), KeyModifiers::CONTROL), p("C-b"));
        assert_eq!(ev(KeyCode::Char('A'), KeyModifiers::SHIFT), p("A"));
        assert_eq!(ev(KeyCode::BackTab, KeyModifiers::SHIFT), p("S-Tab"));
        assert_eq!(ev(KeyCode::Enter, KeyModifiers::SHIFT), p("S-Enter"));
        assert_eq!(ev(KeyCode::Char(' '), KeyModifiers::NONE), p("Space"));
        assert_eq!(ev(KeyCode::F(13), KeyModifiers::NONE), None);
    }
}
