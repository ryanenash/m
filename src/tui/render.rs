//! Drawing the `Ui` with ratatui. Pure: same `Ui`, same screen.

use super::ui::{ConfirmAction, Mode, PromptAction, Ui};
use crate::protocol::{self, attr};
use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph};

const HELP: &[(&str, &str)] = &[
    ("c", "new tab"),
    ("% |", "split side by side"),
    ("\" -", "split stacked"),
    ("arrows hjkl", "move between panes"),
    ("o", "next pane"),
    ("n p 1-9", "next, previous, numbered tab"),
    ("( )", "previous, next workspace"),
    ("W", "new workspace (directory)"),
    (", $", "rename tab, workspace"),
    ("x &", "close pane, tab"),
    ("z", "zoom pane"),
    ("[ PgUp", "scrollback (q to leave)"),
    ("s", "toggle sidebar"),
    ("d", "detach (everything keeps running)"),
    ("prefix", "send the prefix key itself"),
];

pub fn draw(f: &mut Frame, ui: &Ui) {
    let l = &ui.layout;
    if let Some(side) = l.sidebar {
        sidebar(f, ui, side);
    }
    tabbar(f, ui, l.tabbar);
    for (id, r) in &l.panes {
        pane(f, ui, id, *r);
    }
    for sep in &l.separators {
        let line: Vec<Line> = (0..sep.height).map(|_| Line::raw("│")).collect();
        f.render_widget(Paragraph::new(line).style(dim()), *sep);
    }
    status(f, ui, l.status);
    if matches!(ui.mode, Mode::Help) {
        help(f);
    }
}

fn dim() -> Style {
    Style::new().add_modifier(Modifier::DIM)
}

fn selected() -> Style {
    Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD)
}

fn sidebar(f: &mut Frame, ui: &Ui, area: Rect) {
    let lines: Vec<Line> = ui
        .sidebar_rows()
        .into_iter()
        .map(|row| {
            let style = match (&row.pane, row.workspace) {
                (_, true) => Style::new().add_modifier(Modifier::BOLD),
                (Some(p), _) if Some(p) == ui.focus.as_ref() => selected(),
                _ => Style::new(),
            };
            if row.workspace {
                return Line::styled(row.text, style);
            }
            let (glyph, glyph_style) = match row.state.as_deref() {
                Some(state) => state_glyph(state),
                None => (" ", Style::new()),
            };
            Line::from(vec![
                Span::raw(" "),
                Span::styled(glyph, glyph_style),
                Span::styled(format!(" {}", row.text), style),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
    let sep = Rect {
        x: area.right(),
        width: 1,
        ..area
    };
    let line: Vec<Line> = (0..sep.height).map(|_| Line::raw("│")).collect();
    f.render_widget(Paragraph::new(line).style(dim()), sep);
}

fn tabbar(f: &mut Frame, ui: &Ui, area: Rect) {
    let Some((wi, ti)) = ui.current() else { return };
    let w = &ui.state.workspaces[wi];
    let mut spans = vec![];
    for (i, t) in w.tabs.iter().enumerate() {
        let style = if i == ti { selected() } else { Style::new() };
        spans.push(Span::styled(format!(" {} {} ", i + 1, t.name), style));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
    let label = format!("{} ", w.name);
    let width = label.chars().count() as u16;
    if width < area.width {
        let r = Rect {
            x: area.right() - width,
            width,
            ..area
        };
        f.render_widget(
            Paragraph::new(label).style(Style::new().add_modifier(Modifier::BOLD)),
            r,
        );
    }
}

fn pane(f: &mut Frame, ui: &Ui, id: &str, area: Rect) {
    if area.height == 0 {
        return;
    }
    let focused = ui.focus.as_deref() == Some(id);
    let screen = ui.screens.get(id);
    let spec = ui.state.panes().find(|p| p.id == id);
    let what = spec.map_or("shell".into(), |p| ui.label(p));
    let info = ui.live.get(id);
    let title = info.map(|i| i.title.as_str()).unwrap_or("");
    // Flags before the title: titles are long and get cut off at the right edge.
    let mut head = format!(" {id} {what}");
    if let Some(a) = info.and_then(|i| i.agent.as_ref()) {
        head.push_str(&format!(" · {}", a.status.state));
        if a.status.state == "blocked"
            && let Some(why) = a.status.msg.as_ref().or(a.status.kind.as_ref())
        {
            head.push_str(&format!(": {why}"));
        }
    }
    if let Some(s) = screen.filter(|s| s.scrolled > 0) {
        head.push_str(&format!(" · scrolled {} up", s.scrolled));
    }
    if ui.zoom && focused {
        head.push_str(" · zoomed");
    }
    if !title.is_empty() {
        head.push_str(&format!(" · {title}"));
    }
    let head_style = if focused {
        selected()
    } else {
        dim().add_modifier(Modifier::REVERSED)
    };
    let bar = Rect { height: 1, ..area };
    f.render_widget(Paragraph::new(head).style(head_style), bar);

    let body = Rect {
        y: area.y + 1,
        height: area.height - 1,
        ..area
    };
    let Some(screen) = screen else { return };
    let buf = f.buffer_mut();
    for (y, runs) in screen.rows.iter().enumerate().take(body.height as usize) {
        let row_y = body.y + y as u16;
        let mut x = body.x;
        for run in runs {
            if x >= body.right() {
                break;
            }
            let max = (body.right() - x) as usize;
            (x, _) = buf.set_stringn(x, row_y, &run.text, max, style(run.style));
        }
    }
    if focused
        && matches!(ui.mode, Mode::Normal)
        && screen.scrolled == 0
        && let Some((cx, cy)) = screen.cursor
    {
        let pos = Position::new(body.x + cx, body.y + cy);
        if body.contains(pos) {
            f.set_cursor_position(pos);
        }
    }
}

fn style(s: protocol::Style) -> Style {
    let color = |c: Option<protocol::Color>| match c {
        Some(protocol::Color::Indexed(i)) => Some(Color::Indexed(i)),
        Some(protocol::Color::Rgb([r, g, b])) => Some(Color::Rgb(r, g, b)),
        None => None,
    };
    let mut out = Style::new();
    if let Some(fg) = color(s.fg) {
        out = out.fg(fg);
    }
    if let Some(bg) = color(s.bg) {
        out = out.bg(bg);
    }
    let mods = [
        (attr::BOLD, Modifier::BOLD),
        (attr::FAINT, Modifier::DIM),
        (attr::ITALIC, Modifier::ITALIC),
        (attr::UNDERLINE, Modifier::UNDERLINED),
        (attr::BLINK, Modifier::SLOW_BLINK),
        (attr::INVERSE, Modifier::REVERSED),
        (attr::INVISIBLE, Modifier::HIDDEN),
        (attr::STRIKETHROUGH, Modifier::CROSSED_OUT),
    ];
    for (bit, m) in mods {
        if s.attrs & bit != 0 {
            out = out.add_modifier(m);
        }
    }
    out
}

fn status(f: &mut Frame, ui: &Ui, area: Rect) {
    let prefix = &ui.cfg.prefix;
    let (text, style) = match &ui.mode {
        Mode::Prefix => (format!(" {prefix} … (? for help)"), selected()),
        Mode::Prompt { action, input } => {
            let label = match action {
                PromptAction::RenameTab(_) => "rename tab",
                PromptAction::RenameWorkspace(_) => "rename workspace",
                PromptAction::NewWorkspace => "new workspace in",
            };
            let text = format!(" {label}: {input}");
            f.set_cursor_position(Position::new(area.x + text.chars().count() as u16, area.y));
            (text, Style::new())
        }
        Mode::Confirm { action } => {
            let what = match action {
                ConfirmAction::KillPane(id) => format!("close pane {id}"),
                ConfirmAction::KillTab(id) => format!("close tab {id} and all its panes"),
            };
            (format!(" {what}? y to confirm"), selected())
        }
        Mode::Scroll => (
            " scrollback: ↑↓ jk, PgUp PgDn, g top, q back to live".into(),
            selected(),
        ),
        Mode::Normal | Mode::Help => match (&ui.message, ui.blocked()) {
            (Some(m), _) => (format!(" {m}"), Style::new().add_modifier(Modifier::BOLD)),
            (None, blocked) if !blocked.is_empty() => (
                format!(" waiting for you: {}", blocked.join(" ")),
                state_glyph("blocked").1.add_modifier(Modifier::REVERSED),
            ),
            (None, _) => (format!(" m · {prefix} ? for help"), dim()),
        },
    };
    f.render_widget(Paragraph::new(text).style(style), area);
}

/// A one-cell marker for an agent's state. Palette colours, so the user's theme applies.
fn state_glyph(state: &str) -> (&'static str, Style) {
    let color = |i| Style::new().fg(Color::Indexed(i));
    match state {
        "working" => ("◐", color(3)),
        "blocked" => ("●", color(1).add_modifier(Modifier::BOLD)),
        "done" => ("✓", color(2)),
        "error" => ("✗", color(1)),
        "idle" => ("·", dim()),
        _ => ("?", dim()),
    }
}

fn help(f: &mut Frame) {
    let width = 52;
    let height = HELP.len() as u16 + 2;
    let area = f.area();
    let r = Rect {
        x: area.x + area.width.saturating_sub(width) / 2,
        y: area.y + area.height.saturating_sub(height) / 2,
        width: width.min(area.width),
        height: height.min(area.height),
    };
    let lines: Vec<Line> = HELP
        .iter()
        .map(|(k, what)| {
            Line::from(vec![
                Span::styled(
                    format!(" {k:<13}"),
                    Style::new().add_modifier(Modifier::BOLD),
                ),
                Span::raw(*what),
            ])
        })
        .collect();
    f.render_widget(Clear, r);
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title(" after the prefix key ")),
        r,
    );
}

#[cfg(test)]
mod tests {
    use super::super::ui::tests::{key, ui};
    use crate::protocol::{
        Color as PColor, Frame as PFrame, Line as PLine, Response, Run, Style as PStyle,
    };
    use ratatui::{Terminal, backend::TestBackend};

    fn render(ui: &super::Ui) -> String {
        let mut t = Terminal::new(TestBackend::new(100, 30)).unwrap();
        t.draw(|f| super::draw(f, ui)).unwrap();
        format!("{}", t.backend())
    }

    fn screen_text(ui: &mut super::Ui, pane: &str, lines: &[&str]) {
        let lines = lines
            .iter()
            .enumerate()
            .map(|(y, t)| PLine {
                y: y as u16,
                runs: vec![Run {
                    text: (*t).into(),
                    style: PStyle::default(),
                }],
            })
            .collect();
        let frame = PFrame {
            cols: 35,
            rows: 27,
            full: true,
            lines,
            cursor: Some((2, 1)),
            scrolled: 0,
        };
        ui.on_response(Response::Frame {
            pane: pane.into(),
            frame,
        });
    }

    #[test]
    fn split_tab_with_sidebar() {
        let mut ui = ui();
        screen_text(&mut ui, "p1", &["$ echo hi", "hi", "$"]);
        screen_text(&mut ui, "p2", &["top - 10:00"]);
        ui.live.get_mut("p3").unwrap().title = "✳ Claude Code".into();
        let agent = |state: &str, msg: Option<&str>| {
            Some(crate::agent::Agent {
                app: "claude-code".into(),
                status: crate::agent::Status {
                    state: state.into(),
                    msg: msg.map(String::from),
                    ..Default::default()
                },
                ..Default::default()
            })
        };
        ui.live.get_mut("p3").unwrap().agent = agent("blocked", Some("allow Bash: cargo test?"));
        ui.live.get_mut("p4").unwrap().agent = agent("working", None);
        ui.live.get_mut("p5").unwrap().agent = agent("done", None);
        insta::assert_snapshot!(render(&ui));
    }

    #[test]
    fn help_and_prefix_status() {
        let mut ui = ui();
        ui.on_key(key("C-b"));
        let prefix = render(&ui);
        assert!(
            prefix
                .lines()
                .last()
                .unwrap()
                .contains("C-b … (? for help)")
        );
        ui.on_key(key("?"));
        insta::assert_snapshot!(render(&ui));
    }

    #[test]
    fn styles_map_to_ratatui() {
        let s = super::style(PStyle {
            fg: Some(PColor::Indexed(1)),
            bg: Some(PColor::Rgb([1, 2, 3])),
            attrs: crate::protocol::attr::BOLD,
        });
        assert_eq!(
            s,
            ratatui::style::Style::new()
                .fg(ratatui::style::Color::Indexed(1))
                .bg(ratatui::style::Color::Rgb(1, 2, 3))
                .add_modifier(ratatui::style::Modifier::BOLD)
        );
    }
}
