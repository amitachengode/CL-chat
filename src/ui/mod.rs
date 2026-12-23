//! Ratatui rendering. Pure presentation — all state lives in [`App`].
//! Message placement is planned by [`layout`] (pure, unit-tested) and colored
//! by [`theme`].

pub mod layout;
pub mod theme;

use ratatui::layout::{Alignment, Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, List, ListItem, ListState, Paragraph};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::app::{sanitize, App, AppState, ChatLine, LineKind};
use crate::ui::layout::LinePlan;

/// Draw the whole frame for the current app state.
pub fn draw(frame: &mut Frame, app: &mut App) {
    match app.state {
        AppState::PromptUsername => draw_username(frame, app),
        AppState::ChannelSelect => draw_select(frame, app),
        AppState::Chat => draw_chat(frame, app),
    }
}

/// Number of display rows a chat line will occupy at `width` columns.
/// The app uses this to keep scroll anchored when lines arrive while the
/// viewport is scrolled up.
pub(crate) fn chat_line_height(
    line: &ChatLine,
    max_capacity: Option<u16>,
    mode: layout::AlignMode,
    width: usize,
) -> usize {
    let width = width.max(1);
    let plans = layout::plan(std::slice::from_ref(line), max_capacity, mode, width);
    render_chat_line(line, &plans[0], width).len()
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

    if app.entering_custom_code {
        let lines = vec![
            Line::from("create a room with your own connection code"),
            Line::from(""),
            Line::from(vec![
                Span::styled("> ", Style::default().fg(Color::Cyan)),
                Span::raw(&app.custom_code_input),
                Span::styled("█", Style::default().fg(Color::DarkGray)),
            ]),
            Line::from(""),
            Line::from(Span::styled(
                "3–32 letters/digits/hyphens, e.g. game-night",
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(Span::styled(
                "[enter] next  [esc] back",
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

/// One visual row of the chat input bar.
pub(crate) struct InputRow {
    pub text: String,
    /// Byte range in `app.chat.input` this row displays.
    pub byte_start: usize,
    pub byte_end: usize,
}

/// Max rows the input bar may occupy before it scrolls.
pub(crate) const MAX_INPUT_LINES: usize = 6;

/// Wrap the chat input into display rows: one wrapped row per `'\n'`
/// segment, word-wrapped to `inner_w` columns (excluding the `"> "` gutter).
pub(crate) fn input_rows(app: &App, inner_w: usize) -> Vec<InputRow> {
    let input = &app.chat.input;
    let mut rows = Vec::new();
    let mut seg_start = 0usize;
    for seg in input.split('\n') {
        for (text, lo, hi) in wrap_text_tracked(seg, inner_w.max(1)) {
            rows.push(InputRow {
                text,
                byte_start: seg_start + lo,
                byte_end: seg_start + hi,
            });
        }
        seg_start += seg.len() + 1; // +1 for the '\n' itself
    }
    if rows.is_empty() {
        rows.push(InputRow {
            text: String::new(),
            byte_start: 0,
            byte_end: 0,
        });
    }
    rows
}

/// Locate the cursor: `(row_index, byte_offset_within_row)`.
fn cursor_offset(rows: &[InputRow], cursor: usize) -> (usize, usize) {
    let mut idx = 0;
    for (i, r) in rows.iter().enumerate() {
        if r.byte_start <= cursor {
            idx = i;
        } else {
            break;
        }
    }
    let r = &rows[idx];
    // Clamp into the row — the cursor can sit in a gap (space/'\n') after
    // the row's last word, which displays as the row's end.
    let off = cursor
        .saturating_sub(r.byte_start)
        .min(r.byte_end.saturating_sub(r.byte_start));
    (idx, off)
}

fn draw_chat(frame: &mut Frame, app: &mut App) {
    let root = frame.area();
    // Input bar height depends on wrapped row count — compute it before the
    // vertical split so the chat body shrinks to fit.
    let inner_w = root.width.saturating_sub(2).max(1) as usize;
    let input_h = input_rows(app, inner_w).len().clamp(1, MAX_INPUT_LINES) as u16;
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),       // status bar
            Constraint::Min(3),          // body
            Constraint::Length(input_h), // input bar
        ])
        .split(root);

    draw_status_bar(frame, vertical[0], app);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(24), Constraint::Min(10)])
        .split(vertical[1]);
    draw_sidebar(frame, body[0], app);
    // Record the message-area width so the app can compute rendered line
    // heights for scroll anchoring.
    app.msg_width = body[1].width.max(1) as usize;
    draw_messages(frame, body[1], app);
    draw_input(frame, vertical[2], app);
}

fn draw_status_bar(frame: &mut Frame, area: Rect, app: &App) {
    // Echo Chamber gets its own badge; private rooms (cap 2) get PRIVATE;
    // every other room is a group room.
    let badge = if app.chat.is_echo {
        "ECHO"
    } else if app.chat.max_capacity == Some(2) {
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

    let mut spans = vec![Span::styled(
        format!(" {badge} "),
        Style::default()
            .fg(Color::Black)
            .bg(Color::White)
            .add_modifier(Modifier::BOLD),
    )];
    // Echo Chamber has no connection code to show.
    if !app.chat.is_echo {
        spans.push(Span::raw(format!(" {}", app.chat.code)));
    }
    spans.extend([
        Span::styled(
            format!("  ·  {cap_text} peers"),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(
            format!("  ·  {}", app.chat.status),
            Style::default().fg(status_color),
        ),
    ]);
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
    // Echo Chamber forces the unified stream layout regardless of /align.
    let mode = if app.chat.is_echo {
        layout::AlignMode::Stream
    } else {
        app.layout
    };
    let plans = layout::plan(&app.chat.lines, app.chat.max_capacity, mode, width);
    let rows: Vec<Line> = app
        .chat
        .lines
        .iter()
        .zip(plans.iter())
        .flat_map(|(l, p)| render_chat_line(l, p, width))
        .collect();
    let total = rows.len();
    let bottom_y = total.saturating_sub(height);
    // scroll_up counts display rows hidden below the viewport.
    let y = bottom_y.saturating_sub(app.chat.scroll_up as usize);
    // Paragraph::scroll takes (y, x) — vertical lines first, then columns.
    frame.render_widget(Paragraph::new(Text::from(rows)).scroll((y as u16, 0)), area);
}

/// Horizontal placement decided by [`LinePlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HAlign {
    Left,
    Center,
}

/// Render one chat line into display rows according to its [`LinePlan`]:
/// prefix (gutter/timestamp/sender label), body wrapped against the width
/// left after the prefix, then positioned left/right/center.
fn render_chat_line(l: &ChatLine, p: &LinePlan, width: usize) -> Vec<Line<'static>> {
    match l.kind {
        LineKind::Chat => render_chat_card(l, p, width),
        LineKind::System => render_rows(
            vec![Span::styled(
                "* ",
                Style::default()
                    .fg(theme::SYSTEM)
                    .add_modifier(Modifier::ITALIC),
            )],
            Style::default()
                .fg(theme::SYSTEM)
                .add_modifier(Modifier::ITALIC),
            &l.text,
            None,
            width,
            HAlign::Center,
        ),
        LineKind::Local => render_rows(
            vec![Span::styled("> ", Style::default().fg(theme::LOCAL))],
            Style::default().fg(theme::LOCAL),
            &l.text,
            None,
            width,
            HAlign::Left,
        ),
        LineKind::Error => render_rows(
            vec![Span::styled("! ", Style::default().fg(theme::ERROR))],
            Style::default().fg(theme::ERROR),
            &l.text,
            None,
            width,
            HAlign::Left,
        ),
    }
}

/// Render a chat message as a guttered card:
///
/// ```text
/// ▎ [name]
/// ▎ message body (word-wrapped)
/// ▎ HH:MM
/// ```
///
/// Every row carries the `▎` gutter so it forms a clean vertical line. For
/// right-aligned (self) cards the pad is computed once from the widest row
/// and applied uniformly, keeping the gutter aligned.
fn render_chat_card(l: &ChatLine, p: &LinePlan, width: usize) -> Vec<Line<'static>> {
    let card_cap = p.max_wrap.unwrap_or(width).min(width).max(3);
    let body_wrap = card_cap.saturating_sub(2).max(1);
    let gutter_color = if p.is_self {
        theme::SELF
    } else {
        theme::SYSTEM
    };
    // Card background tinted by sender: self gets a cyan-dark bg, peers get
    // the dark variant of their deterministic palette color.
    let bg = if p.is_self {
        theme::SELF_BG
    } else {
        l.sender_id.map(theme::sender_bg).unwrap_or(Color::Black)
    };
    let bg_style = Style::default().bg(bg);
    let gutter = || Span::styled("▎ ", Style::default().fg(gutter_color).bg(bg));
    let name = l.sender.clone().unwrap_or_default();
    let name_color = p.sender_color.unwrap_or(Color::DarkGray);

    let mut rows: Vec<Vec<Span<'static>>> = Vec::new();
    rows.push(vec![
        gutter(),
        Span::styled(format!("[{name}]"), Style::default().fg(name_color).bg(bg)),
    ]);
    for seg in l.text.split('\n') {
        for part in wrap_text(seg, body_wrap) {
            rows.push(vec![gutter(), Span::styled(part, Style::default().bg(bg))]);
        }
    }
    rows.push(vec![
        gutter(),
        Span::styled(
            fmt_ts(l.ts),
            Style::default().fg(theme::TIMESTAMP_PEER).bg(bg),
        ),
    ]);

    let block_w = rows.iter().map(|r| spans_width(r)).max().unwrap_or(0);
    let pad = if p.align_right {
        width.saturating_sub(block_w)
    } else {
        0
    };
    rows.into_iter()
        .map(|mut spans| {
            if pad > 0 {
                spans.insert(0, Span::styled(" ".repeat(pad), bg_style));
            }
            // Fill the rest of the row so the tinted background spans the
            // full message-area width.
            let row_w = spans_width(&spans);
            if row_w < width {
                spans.push(Span::styled(" ".repeat(width - row_w), bg_style));
            }
            Line::from(spans)
        })
        .collect()
}

/// Wrap `text` against the width remaining after `prefix`, then place every
/// row per `align`. Continuation rows are indented to the prefix width so
/// wrapped blocks stay visually coherent; right-aligned rows pad to the
/// viewport's right edge.
fn render_rows(
    prefix: Vec<Span<'static>>,
    text_style: Style,
    text: &str,
    max_wrap: Option<usize>,
    width: usize,
    align: HAlign,
) -> Vec<Line<'static>> {
    let prefix_w = spans_width(&prefix);
    let wrap_w = max_wrap
        .unwrap_or(width)
        .min(width.saturating_sub(prefix_w + 1))
        .max(1);
    let indent: Vec<Span<'static>> = vec![Span::raw(" ".repeat(prefix_w))];
    wrap_text(text, wrap_w)
        .into_iter()
        .enumerate()
        .map(|(i, part)| {
            let row_w = prefix_w + UnicodeWidthStr::width(part.as_str());
            let pad = match align {
                HAlign::Left => 0,
                HAlign::Center => width.saturating_sub(row_w) / 2,
            };
            let mut spans: Vec<Span<'static>> = Vec::new();
            if pad > 0 {
                spans.push(Span::raw(" ".repeat(pad)));
            }
            spans.extend(if i == 0 {
                prefix.clone()
            } else {
                indent.clone()
            });
            spans.push(Span::styled(part, text_style));
            Line::from(spans)
        })
        .collect()
}

fn spans_width(spans: &[Span<'static>]) -> usize {
    spans
        .iter()
        .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
        .sum()
}

/// Word-wrap `text` to `width` display columns; hard-splits overlong words.
fn wrap_text(text: &str, width: usize) -> Vec<String> {
    wrap_text_tracked(text, width)
        .into_iter()
        .map(|(row, _, _)| row)
        .collect()
}

/// [`wrap_text`] plus the byte range of `text` each row was built from —
/// used to place the input cursor on the correct wrapped row.
fn wrap_text_tracked(text: &str, width: usize) -> Vec<(String, usize, usize)> {
    if width == 0 {
        return vec![(text.to_string(), 0, text.len())];
    }
    let mut out: Vec<(String, usize, usize)> = Vec::new();
    let mut cur = String::new();
    let mut cur_lo = 0usize;
    let mut cur_hi = 0usize;
    let mut cur_w = 0usize;
    let mut pos = 0usize;
    for word in text.split(' ') {
        let ww = UnicodeWidthStr::width(word);
        let wlo = pos;
        pos += word.len() + 1; // account for the separating space
        let whi = wlo + word.len();
        if cur_w == 0 {
            // start new line with this word (may itself be too long)
            if ww <= width {
                cur.push_str(word);
                cur_lo = wlo;
                cur_hi = whi;
                cur_w = ww;
            } else {
                // hard-split the long word by display width
                let mut part = String::new();
                let mut plo = wlo;
                let mut phi = wlo;
                let mut pw = 0usize;
                for (ci, ch) in word.char_indices() {
                    let cw = UnicodeWidthStr::width(ch.to_string().as_str());
                    if pw + cw > width && !part.is_empty() {
                        out.push((std::mem::take(&mut part), plo, phi));
                        plo = phi;
                        pw = 0;
                    }
                    part.push(ch);
                    phi = wlo + ci + ch.len_utf8();
                    pw += cw;
                }
                cur = part;
                cur_lo = plo;
                cur_hi = phi;
                cur_w = pw;
            }
            continue;
        }
        if cur_w + 1 + ww <= width {
            cur.push(' ');
            cur.push_str(word);
            cur_hi = whi;
            cur_w += 1 + ww;
        } else {
            out.push((std::mem::take(&mut cur), cur_lo, cur_hi));
            cur_w = 0;
            // reprocess this word on the fresh line
            if ww <= width {
                cur.push_str(word);
                cur_lo = wlo;
                cur_hi = whi;
                cur_w = ww;
            } else {
                for (ci, ch) in word.char_indices() {
                    let cw = UnicodeWidthStr::width(ch.to_string().as_str());
                    if cur_w + cw > width && !cur.is_empty() {
                        out.push((std::mem::take(&mut cur), cur_lo, cur_hi));
                        cur_w = 0;
                    }
                    if cur.is_empty() {
                        cur_lo = wlo + ci;
                    }
                    cur.push(ch);
                    cur_hi = wlo + ci + ch.len_utf8();
                    cur_w += cw;
                }
            }
        }
    }
    if !cur.is_empty() || out.is_empty() {
        out.push((cur, cur_lo, cur_hi));
    }
    out
}

fn draw_input(frame: &mut Frame, area: Rect, app: &App) {
    let hint = if app.chat.connected {
        "/help for commands"
    } else {
        ""
    };
    let inner_w = area.width.saturating_sub(2).max(1) as usize;
    let rows = input_rows(app, inner_w);
    let cap = (MAX_INPUT_LINES as u16).min(area.height.max(1)).max(1) as usize;
    let (cur_row, cur_off) = cursor_offset(&rows, app.chat.cursor);
    // Keep the cursor row visible when the input exceeds the bar height.
    let scroll = if rows.len() > cap {
        cur_row.saturating_sub(cap - 1).min(rows.len() - cap)
    } else {
        0
    };
    let mut lines: Vec<Line> = Vec::new();
    for (i, r) in rows.iter().skip(scroll).take(cap).enumerate() {
        let gi = scroll + i;
        let mut spans = vec![Span::styled(
            if gi == 0 { "> " } else { "  " },
            Style::default().fg(Color::Cyan),
        )];
        if gi == cur_row {
            // Insert the block cursor at the byte offset within the row.
            let (before, after) = r.text.split_at(cur_off.min(r.text.len()));
            spans.push(Span::raw(before.to_string()));
            spans.push(Span::styled("█", Style::default().fg(Color::White)));
            spans.push(Span::raw(after.to_string()));
        } else {
            spans.push(Span::raw(r.text.clone()));
        }
        lines.push(Line::from(spans));
    }
    frame.render_widget(
        Paragraph::new(Text::from(lines)).style(Style::default().bg(Color::Black)),
        area,
    );
    if !hint.is_empty() {
        // Right-aligned hint on the first row.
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    #[test]
    fn render_rows_wraps_within_prefix_width() {
        // "> " prefix (2 cols), width 10 → body wraps at 10-2-1 = 7.
        let rows = render_rows(
            vec![Span::raw("> ")],
            Style::default(),
            "aaa bbb ccc",
            None,
            10,
            HAlign::Left,
        );
        assert_eq!(rows.len(), 2);
        for r in &rows {
            let w: usize = r
                .spans
                .iter()
                .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                .sum();
            assert!(w <= 10, "row {w} cols exceeds viewport");
        }
        // Continuation row is indented to the prefix width.
        assert_eq!(rows[1].spans[0].content.as_ref(), "  ");
    }

    #[test]
    fn render_rows_centers_system_lines() {
        // "* hi" = 4 cols in 20 → pad (20-4)/2 = 8.
        let rows = render_rows(
            vec![Span::raw("* ")],
            Style::default(),
            "hi",
            None,
            20,
            HAlign::Center,
        );
        assert_eq!(rows[0].spans[0].content.as_ref(), " ".repeat(8));
    }

    fn chat_line(text: &str) -> ChatLine {
        ChatLine {
            kind: LineKind::Chat,
            ts: 3600,
            text: text.into(),
            sender: Some("bob".into()),
            sender_id: Some(uuid::Uuid::new_v4()),
            is_self: false,
        }
    }

    fn chat_plan(align_right: bool) -> LinePlan {
        LinePlan {
            kind: LineKind::Chat,
            align_right,
            max_wrap: None,
            sender_color: Some(Color::Indexed(6)),
            centered: false,
            is_self: align_right,
        }
    }

    #[test]
    fn chat_card_has_header_body_footer() {
        let rows = render_chat_card(&chat_line("hello"), &chat_plan(false), 40);
        assert_eq!(rows.len(), 3);
        // Header: "▎ [bob]"
        assert_eq!(rows[0].spans[0].content.as_ref(), "▎ ");
        assert_eq!(rows[0].spans[1].content.as_ref(), "[bob]");
        // Body
        assert_eq!(rows[1].spans[1].content.as_ref(), "hello");
        // Footer: timestamp, no leading pad on left-aligned cards
        assert_eq!(rows[2].spans[0].content.as_ref(), "▎ ");
    }

    #[test]
    fn chat_card_wraps_body() {
        let rows = render_chat_card(&chat_line("aaa bbb ccc ddd"), &chat_plan(false), 14);
        // card_cap = 14 → body wraps at 12: "aaa bbb" / "ccc ddd"? width 12 →
        // "aaa bbb" (7) + " ccc" would be 11, + " ddd" = 15 > 12 → 2 body rows.
        assert!(rows.len() >= 4); // header + ≥2 body + footer
    }

    #[test]
    fn chat_card_right_align_pads_uniformly() {
        // Widest row is "▎ [bob]" = 7 cols; width 40 → pad 33 on every row.
        let rows = render_chat_card(&chat_line("hi"), &chat_plan(true), 40);
        assert_eq!(rows.len(), 3);
        for r in &rows {
            assert_eq!(r.spans[0].content.as_ref(), " ".repeat(33));
            // gutter lands on the same column for every row
            assert_eq!(r.spans[1].content.as_ref(), "▎ ");
        }
    }

    #[test]
    fn chat_card_splits_multiline_text() {
        // "one\ntwo" → header + 2 body rows + footer = 4 rows.
        let rows = render_chat_card(&chat_line("one\ntwo"), &chat_plan(false), 40);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].spans[1].content.as_ref(), "one");
        assert_eq!(rows[2].spans[1].content.as_ref(), "two");
    }

    #[test]
    fn input_rows_wrap_and_track_bytes() {
        let mut a = App::new(mpsc::channel(1).0);
        a.chat.input = "aaa bbb\nccc".into();
        a.chat.cursor = a.chat.input.len();
        // inner_w = 7 → "aaa bbb" is 7 cols (fits), "ccc" on its own segment.
        let rows = input_rows(&a, 7);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "aaa bbb");
        assert_eq!(rows[1].text, "ccc");
        // Byte ranges are global offsets into the input.
        assert_eq!(rows[1].byte_start, 8);
        // Cursor at end → last row, offset 3.
        let (ri, off) = cursor_offset(&rows, a.chat.cursor);
        assert_eq!((ri, off), (1, 3));
        // Cursor on the '\n' (byte 7) clamps to end of row 0.
        let (ri, off) = cursor_offset(&rows, 7);
        assert_eq!((ri, off), (0, 7));
    }

    #[test]
    fn input_rows_empty_input_has_one_row() {
        let a = App::new(mpsc::channel(1).0);
        let rows = input_rows(&a, 10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, "");
        assert_eq!(cursor_offset(&rows, 0), (0, 0));
    }
}
