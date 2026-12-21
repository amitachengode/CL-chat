//! Pure layout planning for the chat viewport: alignment-mode resolution,
//! per-line placement plans, sender grouping, and width caps.
//!
//! No ratatui rendering happens here — [`super::mod`] executes the returned
//! [`LinePlan`]s. Everything in this module is deterministic and unit-tested.

use ratatui::style::Color;

use crate::app::{ChatLine, LineKind};
use crate::ui::theme;

/// User-selectable message layout, cycled by `/align`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AlignMode {
    /// Capacity-aware default: split (right/left) in 2-person rooms,
    /// unified stream everywhere else.
    #[default]
    Auto,
    /// Self messages right-aligned, peer messages left-aligned.
    Split,
    /// Unified left-aligned stream with per-sender color tags.
    Stream,
}

impl AlignMode {
    /// Advance to the next mode in the cycle Auto → Split → Stream → Auto.
    pub fn next(self) -> Self {
        match self {
            AlignMode::Auto => AlignMode::Split,
            AlignMode::Split => AlignMode::Stream,
            AlignMode::Stream => AlignMode::Auto,
        }
    }

    /// Short description shown by `/align`.
    pub fn describe(self) -> &'static str {
        match self {
            AlignMode::Auto => "auto (split in 1-on-1 rooms, stream otherwise)",
            AlignMode::Split => "split (self right, peers left)",
            AlignMode::Stream => "stream (all left-aligned)",
        }
    }
}

/// Resolve `Auto` against the room's participant limit.
pub fn effective(mode: AlignMode, max_capacity: Option<u16>) -> AlignMode {
    match mode {
        AlignMode::Auto => {
            if max_capacity == Some(2) {
                AlignMode::Split
            } else {
                AlignMode::Stream
            }
        }
        m => m,
    }
}

/// Below this many message-area columns, right-aligned bubbles are disabled
/// and everything falls back to full-width left-aligned text. The message
/// area is `terminal width − 24` (peer sidebar), so 48 cols engages split
/// mode on terminals as narrow as ~72 columns.
pub const MIN_BUBBLE_COLS: usize = 48;
/// Self-message blocks may occupy at most this fraction of the viewport.
pub const SELF_BUBBLE_PCT: usize = 65;

/// Wrap-width cap for right-aligned self blocks.
pub fn self_bubble_width(viewport_cols: usize) -> usize {
    (viewport_cols * SELF_BUBBLE_PCT / 100).max(20)
}

/// How one logical chat line should be placed in the viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LinePlan {
    pub kind: LineKind,
    /// Right-align every wrapped row to the viewport's right edge.
    pub align_right: bool,
    /// Cap the body wrap width (self bubbles); `None` = full width.
    pub max_wrap: Option<usize>,
    /// Render the sender label — only on the head of a same-sender run.
    pub show_sender: bool,
    /// Sender-label color for peer messages.
    pub sender_color: Option<Color>,
    /// Center the line (system notices).
    pub centered: bool,
    /// Thin `▎` gutter + cyan timestamp marking self messages.
    pub self_gutter: bool,
}

impl LinePlan {
    fn plain(kind: LineKind) -> Self {
        Self {
            kind,
            align_right: false,
            max_wrap: None,
            show_sender: false,
            sender_color: None,
            centered: false,
            self_gutter: false,
        }
    }
}

/// Compute the placement plan for every stored chat line.
///
/// - `self_id`: our member id (self messages get the gutter/right alignment).
/// - `max_capacity`: the room's participant limit (`Some(2)` enables split in
///   `Auto` mode).
/// - `mode`: the user's `/align` selection.
/// - `viewport_cols`: current message-area width in columns.
pub fn plan(
    lines: &[ChatLine],
    self_id: Option<uuid::Uuid>,
    max_capacity: Option<u16>,
    mode: AlignMode,
    viewport_cols: usize,
) -> Vec<LinePlan> {
    let eff = effective(mode, max_capacity);
    let narrow = viewport_cols < MIN_BUBBLE_COLS;
    let mut out = Vec::with_capacity(lines.len());
    for (i, l) in lines.iter().enumerate() {
        match l.kind {
            LineKind::Chat => {
                let is_self = l.sender_id.is_some() && l.sender_id == self_id;
                // Right bubbles only for self, only in split mode, only when
                // the viewport is wide enough.
                let align_right = eff == AlignMode::Split && is_self && !narrow;
                // Sender label shows on the head of a run: the previous line
                // must not be a chat from the same sender.
                let show_sender = !is_self
                    && !matches!(
                        lines[..i].last(),
                        Some(prev) if prev.kind == LineKind::Chat
                            && prev.sender_id == l.sender_id
                    );
                out.push(LinePlan {
                    kind: l.kind,
                    align_right,
                    max_wrap: align_right.then(|| self_bubble_width(viewport_cols)),
                    show_sender,
                    sender_color: l.sender_id.map(theme::sender_color),
                    centered: false,
                    self_gutter: is_self,
                });
            }
            LineKind::System => {
                let mut p = LinePlan::plain(l.kind);
                p.centered = true;
                out.push(p);
            }
            LineKind::Local | LineKind::Error => out.push(LinePlan::plain(l.kind)),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::LineKind;
    use uuid::Uuid;

    fn chat(sender: Uuid, _self_id: Uuid, text: &str) -> ChatLine {
        ChatLine {
            kind: LineKind::Chat,
            ts: 1,
            text: text.into(),
            sender: Some("n".into()),
            sender_id: Some(sender),
        }
    }

    fn sys(text: &str) -> ChatLine {
        ChatLine {
            kind: LineKind::System,
            ts: 1,
            text: text.into(),
            sender: None,
            sender_id: None,
        }
    }

    #[test]
    fn auto_resolves_by_capacity() {
        assert_eq!(effective(AlignMode::Auto, Some(2)), AlignMode::Split);
        assert_eq!(effective(AlignMode::Auto, Some(3)), AlignMode::Stream);
        assert_eq!(effective(AlignMode::Auto, None), AlignMode::Stream);
        // Explicit modes ignore capacity.
        assert_eq!(effective(AlignMode::Split, None), AlignMode::Split);
        assert_eq!(effective(AlignMode::Stream, Some(2)), AlignMode::Stream);
    }

    #[test]
    fn align_mode_cycles() {
        assert_eq!(AlignMode::Auto.next(), AlignMode::Split);
        assert_eq!(AlignMode::Split.next(), AlignMode::Stream);
        assert_eq!(AlignMode::Stream.next(), AlignMode::Auto);
    }

    #[test]
    fn two_person_room_splits_left_right() {
        let me = Uuid::new_v4();
        let peer = Uuid::new_v4();
        let lines = vec![
            chat(me, me, "hi"),
            chat(peer, me, "hello"),
            chat(me, me, "yo"),
        ];
        let plans = plan(&lines, Some(me), Some(2), AlignMode::Auto, 120);
        assert!(plans[0].align_right && plans[0].self_gutter);
        assert!(!plans[0].show_sender); // self never shows a label
        assert!(!plans[1].align_right && plans[1].show_sender);
        assert!(plans[1].sender_color.is_some());
        assert!(plans[2].align_right);
        // Self bubble capped at ~65% of 120 cols.
        assert_eq!(plans[0].max_wrap, Some(78));
    }

    #[test]
    fn group_room_falls_back_to_stream() {
        let me = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let lines = vec![
            chat(me, me, "hi all"),
            chat(a, me, "a1"),
            chat(a, me, "a2"), // same sender run → label suppressed
            chat(b, me, "b1"),
            chat(a, me, "a3"), // new run after b → label shown again
        ];
        let plans = plan(&lines, Some(me), None, AlignMode::Auto, 120);
        assert!(plans.iter().all(|p| !p.align_right));
        // Sender labels only on run heads.
        assert!(plans[1].show_sender);
        assert!(!plans[2].show_sender);
        assert!(plans[3].show_sender);
        assert!(plans[4].show_sender);
        // Sender colors are deterministic per sender id (a1 and a3 share `a`).
        assert!(plans[1].sender_color.is_some());
        assert_eq!(plans[1].sender_color, plans[4].sender_color);
    }

    #[test]
    fn typical_terminal_width_splits() {
        // 80-col terminal minus the 24-col sidebar = 56-col message area.
        let me = Uuid::new_v4();
        let lines = vec![chat(me, me, "hi")];
        let plans = plan(&lines, Some(me), Some(2), AlignMode::Auto, 56);
        assert!(plans[0].align_right);
        assert!(plans[0].max_wrap.is_some());
    }

    #[test]
    fn narrow_terminal_disables_bubbles() {
        let me = Uuid::new_v4();
        let lines = vec![chat(me, me, "hi")];
        let plans = plan(&lines, Some(me), Some(2), AlignMode::Auto, 40);
        assert!(!plans[0].align_right);
        assert!(plans[0].max_wrap.is_none());
        assert!(plans[0].self_gutter); // gutter marker remains
    }

    #[test]
    fn system_lines_centered() {
        let plans = plan(&[sys("bob joined")], None, None, AlignMode::Auto, 120);
        assert!(plans[0].centered);
        assert!(!plans[0].align_right);
    }

    #[test]
    fn explicit_stream_in_private_room() {
        let me = Uuid::new_v4();
        let lines = vec![chat(me, me, "hi")];
        let plans = plan(&lines, Some(me), Some(2), AlignMode::Stream, 120);
        assert!(!plans[0].align_right);
    }
}
