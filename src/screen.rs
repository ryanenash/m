//! The screen model behind every pane.
//!
//! libghostty-vt is pre-1.0, so the rest of `m` talks to this small trait and only this file
//! knows the libghostty API. Swapping or upgrading the backend means touching one file.

use crate::keys::{KeyCode, KeySpec, Named};
use crate::protocol::{Frame, Line, Modes, Run};
use libghostty_vt::fmt::{Format, Formatter};
use libghostty_vt::key::{self, Key, Mods};
use libghostty_vt::mode::Mode;
use libghostty_vt::render::{CellIterator, Dirty, RowIterator};
use libghostty_vt::screen::CellWide;
use libghostty_vt::style::{StyleColor, Underline};
use libghostty_vt::{RenderState, Terminal};

const SCROLLBACK_BYTES: usize = 10_000_000;

pub trait Screen {
    /// Feed bytes read from the PTY.
    fn feed(&mut self, bytes: &[u8]);
    fn resize(&mut self, cols: u16, rows: u16);
    fn size(&self) -> (u16, u16);
    /// Rows changed since the last call, or every row when `full`. None if nothing changed.
    fn frame(&mut self, full: bool) -> Option<Frame>;
    /// Scrollback plus screen as plain text.
    fn text(&self) -> String;
    /// The bytes this key sends, given the modes the app has set.
    fn encode_key(&mut self, key: &KeySpec) -> Vec<u8>;
}

pub enum ScreenEvent<'a> {
    /// A reply the terminal must send back to the program (cursor position report, device
    /// attributes and so on). The server answers these, not the user's terminal, because
    /// the pane may have no client attached at all.
    Reply(&'a [u8]),
    Title(String),
    Bell,
}

pub type EventFn = Box<dyn FnMut(ScreenEvent<'_>)>;

pub struct GhosttyScreen {
    // Field order matters: the render objects must drop before the terminal they read.
    render: RenderState<'static>,
    rows_it: RowIterator<'static>,
    cells_it: CellIterator<'static>,
    term: Terminal<'static, 'static>,
    keys: key::Encoder<'static>,
}

impl GhosttyScreen {
    pub fn new(cols: u16, rows: u16, events: EventFn) -> anyhow::Result<Self> {
        let mut term = Terminal::new(cols, rows)?;
        // libghostty's own default keeps under a thousand lines; match the Ghostty app instead.
        term.set_scrollback_max_bytes(Some(SCROLLBACK_BYTES))?;
        // Three callbacks share one sink; they all run on this thread, inside `vt_write`.
        let events = std::rc::Rc::new(std::cell::RefCell::new(events));
        let (on_reply, on_title, on_bell) = (events.clone(), events.clone(), events);
        term.on_pty_write(move |_term, data| on_reply.borrow_mut()(ScreenEvent::Reply(data)))?;
        term.on_title_changed(move |term| {
            let title = String::from_utf8_lossy(term.title().unwrap_or_default()).into_owned();
            on_title.borrow_mut()(ScreenEvent::Title(title));
        })?;
        term.on_bell(move |_term| on_bell.borrow_mut()(ScreenEvent::Bell))?;
        Ok(GhosttyScreen {
            render: RenderState::new()?,
            rows_it: RowIterator::new()?,
            cells_it: CellIterator::new()?,
            term,
            keys: key::Encoder::new()?,
        })
    }

    fn try_encode_key(&mut self, spec: &KeySpec) -> anyhow::Result<Vec<u8>> {
        let mut mods = Mods::empty();
        mods.set(Mods::CTRL, spec.ctrl);
        mods.set(Mods::ALT, spec.alt);
        mods.set(Mods::SHIFT, spec.shift);
        let mut ev = key::Event::new()?;
        ev.set_action(key::Action::Press);
        match spec.code {
            KeyCode::Named(n) => {
                ev.set_key(named_key(n));
                if n == Named::Space {
                    ev.set_utf8(Some(" "));
                }
            }
            KeyCode::Char(c) => {
                let base = c.to_ascii_lowercase();
                ev.set_key(char_key(base));
                ev.set_unshifted_codepoint(base);
                if c.is_ascii_uppercase() {
                    // The text already carries the shift; tell the encoder it was used up.
                    mods |= Mods::SHIFT;
                    ev.set_consumed_mods(Mods::SHIFT);
                }
                if !c.is_control() {
                    ev.set_utf8(Some(c.to_string()));
                }
            }
        }
        ev.set_mods(mods);
        let mut out = vec![];
        self.keys
            .set_options_from_terminal(&self.term)
            .encode_to_vec(&ev, &mut out)?;
        Ok(out)
    }

    fn modes(&self) -> Modes {
        let on = |m| self.term.mode(m).unwrap_or(false);
        Modes {
            app_cursor: on(Mode::DECCKM),
            bracketed_paste: on(Mode::BRACKETED_PASTE),
            focus_events: on(Mode::FOCUS_EVENT),
        }
    }

    fn try_frame(&mut self, full: bool) -> anyhow::Result<Option<Frame>> {
        let modes = self.modes();
        let snap = self.render.update(&self.term)?;
        let dirty = snap.dirty()?;
        if dirty == Dirty::Clean && !full {
            return Ok(None);
        }
        let full = full || dirty == Dirty::Full;
        let cursor = snap.cursor()?;
        let mut frame = Frame {
            cols: snap.cols()?,
            rows: snap.rows()?,
            full,
            lines: vec![],
            cursor: cursor
                .viewport
                .filter(|_| cursor.visible)
                .map(|c| (c.x, c.y)),
            modes,
        };

        let mut rows = self.rows_it.update(&snap)?;
        let mut y = 0u16;
        let mut grapheme = String::new();
        while let Some(row) = rows.next() {
            if full || row.dirty()? {
                let mut runs: Vec<Run> = vec![];
                let mut cells = self.cells_it.update(row)?;
                while let Some(cell) = cells.next() {
                    // The right half of a wide character: the left half already covers it.
                    if cell.raw_cell()?.wide()? == CellWide::SpacerTail {
                        continue;
                    }
                    let sgr = sgr(&cell.style()?);
                    cell.graphemes_utf8(&mut grapheme)?;
                    let text = if grapheme.is_empty() {
                        " "
                    } else {
                        grapheme.as_str()
                    };
                    match runs.last_mut() {
                        Some(last) if last.sgr == sgr => last.text.push_str(text),
                        _ => runs.push(Run {
                            sgr,
                            text: text.to_owned(),
                        }),
                    }
                }
                // Trailing unstyled blanks are implied: the client clears to end of line.
                if let Some(last) = runs.last_mut().filter(|r| r.sgr.is_empty()) {
                    last.text.truncate(last.text.trim_end_matches(' ').len());
                    if last.text.is_empty() {
                        runs.pop();
                    }
                }
                frame.lines.push(Line { y, runs });
                row.set_dirty(false)?;
            }
            y += 1;
        }
        snap.set_dirty(Dirty::Clean)?;
        Ok(Some(frame))
    }
}

impl Screen for GhosttyScreen {
    fn feed(&mut self, bytes: &[u8]) {
        self.term.vt_write(bytes);
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        // Pixel sizes are unknown to a text client; libghostty only uses them for image protocols.
        if let Err(e) = self.term.resize(cols, rows, 0, 0) {
            eprintln!("resize to {cols}x{rows} failed: {e}");
        }
    }

    fn size(&self) -> (u16, u16) {
        (self.term.cols().unwrap_or(0), self.term.rows().unwrap_or(0))
    }

    fn frame(&mut self, full: bool) -> Option<Frame> {
        self.try_frame(full).unwrap_or_else(|e| {
            eprintln!("render failed: {e}");
            None
        })
    }

    fn text(&self) -> String {
        let fmt = Formatter::new(&self.term).and_then(|mut f| {
            f.set_format(Format::Plain)?.set_trim(true)?;
            f.format_alloc(None)
                .map(|b| String::from_utf8_lossy(&b).into_owned())
        });
        fmt.unwrap_or_else(|e| format!("capture failed: {e}\n"))
    }

    fn encode_key(&mut self, key: &KeySpec) -> Vec<u8> {
        self.try_encode_key(key).unwrap_or_else(|e| {
            eprintln!("cannot encode {key:?}: {e}");
            vec![]
        })
    }
}

fn named_key(n: Named) -> Key {
    match n {
        Named::Enter => Key::Enter,
        Named::Tab => Key::Tab,
        Named::Escape => Key::Escape,
        Named::Space => Key::Space,
        Named::Backspace => Key::Backspace,
        Named::Delete => Key::Delete,
        Named::Insert => Key::Insert,
        Named::Home => Key::Home,
        Named::End => Key::End,
        Named::PageUp => Key::PageUp,
        Named::PageDown => Key::PageDown,
        Named::Up => Key::ArrowUp,
        Named::Down => Key::ArrowDown,
        Named::Left => Key::ArrowLeft,
        Named::Right => Key::ArrowRight,
        Named::F(n) => offset(Key::F1, n - 1),
    }
}

/// The US-layout physical key for an unshifted character. The encoder derives Ctrl and Alt
/// sequences from this, not from the text.
fn char_key(c: char) -> Key {
    match c {
        'a'..='z' => offset(Key::A, c as u8 - b'a'),
        '0'..='9' => offset(Key::Digit0, c as u8 - b'0'),
        ' ' => Key::Space,
        '-' => Key::Minus,
        '=' => Key::Equal,
        '[' => Key::BracketLeft,
        ']' => Key::BracketRight,
        '\\' => Key::Backslash,
        ';' => Key::Semicolon,
        '\'' => Key::Quote,
        ',' => Key::Comma,
        '.' => Key::Period,
        '/' => Key::Slash,
        '`' => Key::Backquote,
        _ => Key::Unidentified,
    }
}

/// Letters, digits and F-keys are contiguous in libghostty's key enum.
fn offset(first: Key, n: u8) -> Key {
    Key::try_from(first as i32 + i32::from(n)).unwrap_or(Key::Unidentified)
}

/// SGR parameters for a cell style, keeping palette colours as indices so the user's
/// terminal theme still applies.
fn sgr(s: &libghostty_vt::style::Style) -> String {
    let mut p: Vec<String> = vec![];
    let flags = [
        (s.bold, "1"),
        (s.faint, "2"),
        (s.italic, "3"),
        (s.blink, "5"),
        (s.inverse, "7"),
        (s.invisible, "8"),
        (s.strikethrough, "9"),
        (s.overline, "53"),
    ];
    p.extend(
        flags
            .iter()
            .filter(|(on, _)| *on)
            .map(|(_, code)| code.to_string()),
    );
    match s.underline {
        Underline::None => {}
        Underline::Single => p.push("4".into()),
        Underline::Double => p.push("4:2".into()),
        Underline::Curly => p.push("4:3".into()),
        Underline::Dotted => p.push("4:4".into()),
        Underline::Dashed => p.push("4:5".into()),
        _ => p.push("4".into()),
    }
    color(&mut p, s.fg_color, 30, 90, "38");
    color(&mut p, s.bg_color, 40, 100, "48");
    color(&mut p, s.underline_color, 0, 0, "58");
    p.join(";")
}

fn color(p: &mut Vec<String>, c: StyleColor, base: u8, bright: u8, ext: &str) {
    match c {
        StyleColor::None => {}
        // The 16 basic colours use their short codes, which every terminal understands.
        StyleColor::Palette(i) if i.0 < 8 && base != 0 => p.push((base + i.0).to_string()),
        StyleColor::Palette(i) if i.0 < 16 && base != 0 => p.push((bright + i.0 - 8).to_string()),
        StyleColor::Palette(i) => p.push(format!("{ext};5;{}", i.0)),
        StyleColor::Rgb(c) => p.push(format!("{ext};2;{};{};{}", c.r, c.g, c.b)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(cols: u16, rows: u16) -> GhosttyScreen {
        GhosttyScreen::new(cols, rows, Box::new(|_| {})).unwrap()
    }

    fn row_text(f: &Frame, y: u16) -> String {
        f.lines
            .iter()
            .find(|l| l.y == y)
            .map(|l| l.runs.iter().map(|r| r.text.as_str()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn styled_runs_and_cursor() {
        let mut s = screen(20, 3);
        s.feed(b"\x1b[1;31mred\x1b[0m plain\r\n\x1b[38;2;1;2;3mrgb");
        let f = s.frame(true).unwrap();
        assert!(f.full);
        assert_eq!(f.lines.len(), 3);
        assert_eq!(
            f.lines[0].runs,
            [
                Run {
                    sgr: "1;31".into(),
                    text: "red".into()
                },
                Run {
                    sgr: "".into(),
                    text: " plain".into()
                },
            ]
        );
        assert_eq!(f.lines[1].runs[0].sgr, "38;2;1;2;3");
        assert_eq!(f.cursor, Some((3, 1)));
    }

    #[test]
    fn only_dirty_rows_after_first_frame() {
        let mut s = screen(10, 4);
        s.feed(b"a\r\nb\r\nc");
        s.frame(true);
        assert!(s.frame(false).is_none(), "nothing changed");
        s.feed(b"\x1b[2;1Hx");
        let f = s.frame(false).unwrap();
        assert!(!f.full);
        // Row 2 is dirty too: libghostty marks the row the cursor left.
        assert_eq!(f.lines.iter().map(|l| l.y).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(row_text(&f, 1), "x");
    }

    #[test]
    fn wide_chars_take_one_slot() {
        let mut s = screen(10, 1);
        s.feed("日本x".as_bytes());
        assert_eq!(row_text(&s.frame(true).unwrap(), 0), "日本x");
    }

    #[test]
    fn answers_cursor_position_report() {
        let replies = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let r = replies.clone();
        let mut s = GhosttyScreen::new(
            10,
            5,
            Box::new(move |e| {
                if let ScreenEvent::Reply(d) = e {
                    r.borrow_mut().extend_from_slice(d)
                }
            }),
        )
        .unwrap();
        s.feed(b"\x1b[3;4H\x1b[6n");
        assert_eq!(&*replies.borrow(), b"\x1b[3;4R");
    }

    #[test]
    fn modes_follow_the_app() {
        let mut s = screen(10, 2);
        s.feed(b"\x1b[?1h\x1b[?2004h");
        let m = s.frame(true).unwrap().modes;
        assert!(m.app_cursor && m.bracketed_paste && !m.focus_events);
    }

    fn keys(s: &mut GhosttyScreen, spec: &str) -> Vec<u8> {
        s.encode_key(&crate::keys::parse(spec).unwrap())
    }

    #[test]
    fn keys_follow_the_apps_modes() {
        let mut s = screen(10, 2);
        assert_eq!(keys(&mut s, "Enter"), b"\r");
        assert_eq!(keys(&mut s, "C-c"), b"\x03");
        assert_eq!(keys(&mut s, "M-x"), b"\x1bx");
        assert_eq!(keys(&mut s, "A"), b"A");
        assert_eq!(keys(&mut s, "Space"), b" ");
        assert_eq!(keys(&mut s, "Up"), b"\x1b[A");
        assert_eq!(keys(&mut s, "F5"), b"\x1b[15~");
        s.feed(b"\x1b[?1h"); // application cursor keys, as vim sets
        assert_eq!(keys(&mut s, "Up"), b"\x1bOA");
        s.feed(b"\x1b[>1u"); // kitty keyboard: disambiguate, as Claude Code sets
        assert_eq!(keys(&mut s, "Escape"), b"\x1b[27u");
    }

    #[test]
    fn reports_title_and_bell() {
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let r = seen.clone();
        let mut s = GhosttyScreen::new(
            10,
            2,
            Box::new(move |e| match e {
                ScreenEvent::Title(t) => r.borrow_mut().push(t),
                ScreenEvent::Bell => r.borrow_mut().push("bell".into()),
                ScreenEvent::Reply(_) => {}
            }),
        )
        .unwrap();
        s.feed(b"\x1b]2;hello\x07\x07");
        assert_eq!(*seen.borrow(), ["hello", "bell"]);
    }
}
/// `cargo test --bin m feed_throughput -- --ignored --nocapture` (PROBE_N lines, default 20k).
/// A debug-mode libghostty once made this take minutes; see the profile note in Cargo.toml.
#[cfg(test)]
mod bench {
    use super::{GhosttyScreen, Screen};

    #[test]
    #[ignore]
    fn feed_throughput() {
        let n: usize = std::env::var("PROBE_N").map_or(20_000, |v| v.parse().unwrap());
        let mut s = GhosttyScreen::new(80, 24, Box::new(|_| {})).unwrap();
        let data: String = (1..=n).map(|i| format!("{i}\r\n")).collect();
        let t = std::time::Instant::now();
        for chunk in data.as_bytes().chunks(4096) {
            s.feed(chunk);
        }
        eprintln!("fed {} bytes in {:?}", data.len(), t.elapsed());
        let t = std::time::Instant::now();
        let text = s.text();
        eprintln!(
            "text() in {:?}: {} lines kept",
            t.elapsed(),
            text.lines().count()
        );
        assert_eq!(text.trim_end().lines().last(), Some(n.to_string().as_str()));
    }
}
