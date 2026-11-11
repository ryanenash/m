//! The screen model behind every pane.
//!
//! libghostty-vt is pre-1.0, so the rest of `m` talks to this small trait and only this file
//! knows the libghostty API. Swapping or upgrading the backend means touching one file.

use crate::protocol::{Frame, Line, Modes, Run};
use libghostty_vt::fmt::{Format, Formatter};
use libghostty_vt::mode::Mode;
use libghostty_vt::render::{CellIterator, Dirty, RowIterator};
use libghostty_vt::screen::CellWide;
use libghostty_vt::style::{StyleColor, Underline};
use libghostty_vt::{RenderState, Terminal};

pub trait Screen {
    /// Feed bytes read from the PTY.
    fn feed(&mut self, bytes: &[u8]);
    fn resize(&mut self, cols: u16, rows: u16);
    fn size(&self) -> (u16, u16);
    /// Rows changed since the last call, or every row when `full`. None if nothing changed.
    fn frame(&mut self, full: bool) -> Option<Frame>;
    /// Scrollback plus screen as plain text.
    fn text(&self) -> String;
}

/// Replies the terminal must send back to the program (cursor position reports, device
/// attributes and so on). The server answers these, not the user's terminal, because
/// the pane may have no client attached at all.
pub type ReplyFn = Box<dyn FnMut(&[u8])>;

pub struct GhosttyScreen {
    // Field order matters: the render objects must drop before the terminal they read.
    render: RenderState<'static>,
    rows_it: RowIterator<'static>,
    cells_it: CellIterator<'static>,
    term: Terminal<'static, 'static>,
}

impl GhosttyScreen {
    pub fn new(cols: u16, rows: u16, mut reply: ReplyFn) -> anyhow::Result<Self> {
        let mut term = Terminal::new(cols, rows)?;
        term.on_pty_write(move |_term, data| reply(data))?;
        Ok(GhosttyScreen {
            render: RenderState::new()?,
            rows_it: RowIterator::new()?,
            cells_it: CellIterator::new()?,
            term,
        })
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
            Box::new(move |d| r.borrow_mut().extend_from_slice(d)),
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
}
