//! Ratatui rendering. Pure presentation — all state lives in [`App`].

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::app::{sanitize, App, AppState, ChatLine, LineKind};

/// Draw the whole frame for the current app state.
pub fn draw(frame: &mut Frame, app: &App) {
    match app.state {
        AppState::PromptUsername => draw_username(frame, app),
        AppState::ChannelSelect => draw_select(frame, app),
        AppState::Chat => draw_chat(frame, app),
    }
}

fn centered_rect(area: Rect, percent_x: u16, percent_y: u16) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(v[1])[1]
}

fn draw_username(frame: &mut Frame, app: &App) {
    let area = centered_rect(frame.area(), 50, 30);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            " clchat ",
            Style::default().add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            " lan-only terminal chat ",
            Style::default().fg(Color::DarkGray),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let lines = vec![
        Line::from(""),
        Line::from("enter your nickname"),
        Line::from(""),
        Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::Cyan)),
            Span::raw(&app.username_input),
            Span::styled("█", Style::default().fg(Color::DarkGray)),
        ]),
        Line::from(""),
        Line::from(Span::styled(
            "[enter] continue",
            Style::default().fg(Color::DarkGray),
        )),
    ];
    frame.render_widget(Paragraph::new(Text::from(lines)), inner);
}

fn draw_select(frame: &mut Frame, app: &App) {
    let area = centered_rect(frame.area(), 56, 46);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(
            " clchat ",
            Style::default().add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Span::styled(
            format!(" signed in as {} ", app.username),
            Style::default().fg(Color::DarkGray),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    // Split: menu list on top, hints+status pinned to the bottom so the
    // footer never overlaps the items.
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(3)])
        .split(inner);

    if app.entering_capacity {
        let lines = vec![
            Line::from("create room with a participant limit"),
            Line::from(""),
            Line::from(vec![
                Span::styled("> ", Style::default().fg(Color::Cyan)),
                Span::raw(&app.capacity_input),
                Span::styled("█", Style::default().fg(Color::DarkGray)),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                "e.g. 2 for private, 5 for a small group",
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(Span::styled(
                "blank/0/none/unlimited = no limit",
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(Span::styled(
                "[enter] create  [esc] back",
                Style::default().fg(Color::DarkGray),
            )),
        ];
        frame.render_widget(
            Paragraph::new(Text::from(lines)).alignment(Alignment::Center),
            rows[0],
        );
        return;
    }

    if app.entering_code {
        let lines = vec![
            Line::from("join by connection code"),
            Line::from(""),
            Line::from(vec![
                Span::styled("> ", Style::default().fg(Color::Cyan)),
                Span::raw(&app.code_input),
                Span::styled("█", Style::default().fg(Color::DarkGray)),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                "e.g. RM-ABCD-234 or P2-ABCD-234",
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(Span::styled(
                "[enter] join  [esc] back",
                Style::default().fg(Color::DarkGray),
            )),
        ];
        frame.render_widget(
            Paragraph::new(Text::from(lines)).alignment(Alignment::Center),
            rows[0],
        );
        return;
    }

    let items: Vec<ListItem> = app
        .menu_items()
        .iter()
        .map(|m| ListItem::new(Line::from(*m)))
        .collect();
    let mut state = ListState::default().with_selected(Some(app.menu_index));
    let list = List::new(items)
        .highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .highlight_symbol("> ");
    frame.render_stateful_widget(list, rows[0], &mut state);

    let footer = Paragraph::new(vec![
        Line::from(""),
        Line::from(Span::styled(
            "[↑↓/jk] select  [enter] choose  [esc] cancel join",
            Style::default().fg(Color::DarkGray),
        )),
        status_line(&app.select_status),
    ]);
    frame.render_widget(footer, rows[1]);
}

fn status_line(text: &str) -> Line<'static> {
    if text.is_empty() {
        return Line::from("");
    }
    let is_error = text.contains("fail") || text.contains("lost") || text.contains("destroyed");
    let color = if is_error { Color::Red } else { Color::Yellow };
    Line::from(Span::styled(format!(" {text}"), Style::default().fg(color)))
}

fn draw_chat(frame: &mut Frame, app: &App) {
    let root = frame.area();
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1), // status bar
            Constraint::Min(3),    // body
            Constraint::Length(1), // input bar
        ])
        .split(root);

    draw_status_bar(frame, vertical[0], app);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(24), Constraint::Min(10)])
        .split(vertical[1]);
    draw_sidebar(frame, body[0], app);
    draw_messages(frame, body[1], app);
    draw_input(frame, vertical[2], app);
}

fn draw_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    // Private rooms (exactly 2 participants allowed) get their own badge;
    // every other room is a group room.
    let badge = if app.chat.max_capacity == Some(2) {
        "PRIVATE"
    } else {
        "ROOM"
    };
    let cap_text = match app.chat.max_capacity {
        Some(n) => format!("{}/{}", app.chat.members.len(), n),
        None => format!("{}/∞", app.chat.members.len()),
    };

    let status_color = if app.chat.status == "connected" {
        Color::Green
    } else if app.chat.status.contains("lost") || app.chat.status.contains("fail") {
        Color::Red
    } else {
        Color::Yellow
    };

    let mut spans = vec![
        Span::styled(
            format!(" {badge} "),
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" {}", app.chat.code)),
        Span::styled(
            format!("  ·  {cap_text} peers"),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("  ·  {}", app.chat.status),
            Style::default().fg(status_color),
        ),
    ];
    if app.chat.unread > 0 {
        spans.push(Span::styled(
            format!("  ·  {} new", app.chat.unread),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    let line = Line::from(spans);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::Black)),
        area,
    );
}

fn draw_sidebar(frame: &mut Frame, area: Rect, app: &App) {
    let block = Block::default().borders(Borders::RIGHT).title(Span::styled(
        format!(" peers {} ", app.chat.members.len()),
        Style::default().fg(Color::DarkGray),
    ));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.chat.members.is_empty() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " waiting…",
                Style::default().fg(Color::DarkGray),
            ))),
            inner,
        );
        return;
    }
    let items: Vec<ListItem> = app
        .chat
        .members
        .iter()
        .map(|m| {
            let is_self = Some(m.id) == app.chat.self_id;
            let style = if is_self {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default()
            };
            let nick = sanitize(&m.nickname);
            let label = if is_self {
                format!("{nick} (you)")
            } else {
                nick
            };
            ListItem::new(Line::from(Span::styled(label, style)))
        })
        .collect();
    frame.render_widget(List::new(items), inner);
}

fn draw_messages(frame: &mut Frame, area: Rect, app: &App) {
    let height = area.height as usize;
    let width = area.width.max(1) as usize;
    let rows: Vec<Line> = app
        .chat
        .lines
        .iter()
        .flat_map(|l| render_chat_line(l, width))
        .collect();
    let total = rows.len();
    let bottom_y = total.saturating_sub(height);
    // scroll_up counts display rows hidden below the viewport.
    let y = bottom_y.saturating_sub(app.chat.scroll_up as usize);
    frame.render_widget(Paragraph::new(Text::from(rows)).scroll((0, y as u16)), area);
}

/// Word-wrap `text` to `width` display columns; hard-splits overlong words.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![text.to_string()];
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for word in text.split(' ') {
        let ww = UnicodeWidthStr::width(word);
        if cur_w == 0 {
            // start new line with this word (may itself be too long)
            if ww <= width {
                cur.push_str(word);
                cur_w = ww;
            } else {
                // hard-split the long word by display width
                let mut part = String::new();
                let mut pw = 0usize;
                for ch in word.chars() {
                    let cw = UnicodeWidthStr::width(ch.to_string().as_str());
                    if pw + cw > width && !part.is_empty() {
                        out.push(std::mem::take(&mut part));
                        pw = 0;
                    }
                    part.push(ch);
                    pw += cw;
                }
                cur = part;
                cur_w = pw;
            }
            continue;
        }
        if cur_w + 1 + ww <= width {
            cur.push(' ');
            cur.push_str(word);
            cur_w += 1 + ww;
        } else {
            out.push(std::mem::take(&mut cur));
            cur_w = 0;
            // reprocess this word on the fresh line
            if ww <= width {
                cur.push_str(word);
                cur_w = ww;
            } else {
                for ch in word.chars() {
                    let cw = UnicodeWidthStr::width(ch.to_string().as_str());
                    if cur_w + cw > width && !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                        cur_w = 0;
                    }
                    cur.push(ch);
                    cur_w += cw;
                }
            }
        }
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

/// Render one chat line, word-wrapped to `width` display rows.
fn render_chat_line(l: &ChatLine, width: usize) -> Vec<Line<'static>> {
    let style = match l.kind {
        LineKind::Chat => Style::default(),
        LineKind::System => Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC),
        LineKind::Local => Style::default().fg(Color::Cyan),
        LineKind::Error => Style::default().fg(Color::Red),
    };
    let prefix = match l.kind {
        LineKind::Chat => format!("{} ", fmt_ts(l.ts)),
        LineKind::System => "* ".to_string(),
        LineKind::Local => "> ".to_string(),
        LineKind::Error => "! ".to_string(),
    };
    let body_width = width.saturating_sub(UnicodeWidthStr::width(prefix.as_str()));
    let wrapped = wrap_text(&l.text, body_width.max(1));
    let mut rows = Vec::with_capacity(wrapped.len());
    for (i, part) in wrapped.iter().enumerate() {
        if i == 0 {
            rows.push(Line::from(vec![
                Span::styled(prefix.clone(), Style::default().fg(Color::DarkGray)),
                Span::styled(part.clone(), style),
            ]));
        } else {
            rows.push(Line::from(Span::styled(part.clone(), style)));
        }
    }
    rows
}

fn draw_input(frame: &mut Frame, area: Rect, app: &App) {
    let hint = if app.chat.connected {
        "/help for commands"
    } else {
        ""
    };
    // Render input with the cursor at its byte position.
    let cursor = app.chat.cursor.min(app.chat.input.len());
    let (before, after) = app.chat.input.split_at(cursor);
    let line = Line::from(vec![
        Span::styled("> ", Style::default().fg(Color::Cyan)),
        Span::raw(before.to_string()),
        Span::styled("█", Style::default().fg(Color::White)),
        Span::raw(after.to_string()),
    ]);
    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(Color::Black)),
        area,
    );
    if !hint.is_empty() {
        // Right-aligned hint on the same row.
        let w = hint.len() as u16 + 2;
        let hint_area = Rect {
            x: area.x + area.width.saturating_sub(w),
            y: area.y,
            width: w.min(area.width),
            height: 1,
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                hint,
                Style::default().fg(Color::DarkGray),
            ))),
            hint_area,
        );
    }
}

fn fmt_ts(ts: u64) -> String {
    chrono::DateTime::from_timestamp(ts as i64, 0)
        .map(|d| d.with_timezone(&chrono::Local).format("%H:%M").to_string())
        .unwrap_or_default()
}
