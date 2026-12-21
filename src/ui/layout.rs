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
    /// Capacity-aware: split (right/left) in 2-person rooms, stream elsewhere.
    Auto,
    /// Self messages right-aligned, peer messages left-aligned — the default.
    #[default]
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
    /// Right-align the whole card to the viewport's right edge.
    pub align_right: bool,
    /// Cap the total card width in columns (self bubbles); `None` = full
    /// message-area width.
    pub max_wrap: Option<usize>,
    /// `[name]` header color — cyan for self, muted palette for peers.
    pub sender_color: Option<Color>,
    /// Center the line (system notices).
    pub centered: bool,
    /// True for messages sent by ourselves.
    pub is_self: bool,
}

impl LinePlan {
    fn plain(kind: LineKind) -> Self {
        Self {
            kind,
            align_right: false,
            max_wrap: None,
            sender_color: None,
            centered: false,
            is_self: false,
        }
    }
}

/// Compute the placement plan for every stored chat line.
///
/// - `max_capacity`: the room's participant limit (`Some(2)` enables split in
///   `Auto` mode).
/// - `mode`: the user's `/align` selection.
/// - `viewport_cols`: current message-area width in columns.
///
/// Self detection uses [`ChatLine::is_self`], captured when the message
/// arrived — rejoining assigns a fresh member id, which must not restyle
/// our older messages.
pub fn plan(
    lines: &[ChatLine],
    max_capacity: Option<u16>,
    mode: AlignMode,
    viewport_cols: usize,
) -> Vec<LinePlan> {
    let eff = effective(mode, max_capacity);
    let narrow = viewport_cols < MIN_BUBBLE_COLS;
    let mut out = Vec::with_capacity(lines.len());
    for l in lines.iter() {
        match l.kind {
            LineKind::Chat => {
                let is_self = l.is_self;
                // Right bubbles only for self, only in split mode, only when
                // the viewport is wide enough.
                let align_right = eff == AlignMode::Split && is_self && !narrow;
                let sender_color = Some(if is_self {
                    theme::SELF
                } else {
                    l.sender_id
                        .map(theme::sender_color)
                        .unwrap_or(Color::DarkGray)
                });
                out.push(LinePlan {
                    kind: l.kind,
                    align_right,
                    max_wrap: align_right.then(|| self_bubble_width(viewport_cols)),
                    sender_color,
                    centered: false,
                    is_self,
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

    fn chat(is_self: bool, sender: Uuid, text: &str) -> ChatLine {
        ChatLine {
            kind: LineKind::Chat,
            ts: 1,
            text: text.into(),
            sender: Some("n".into()),
            sender_id: Some(sender),
            is_self,
        }
    }

    fn sys(text: &str) -> ChatLine {
        ChatLine {
            kind: LineKind::System,
            ts: 1,
            text: text.into(),
            sender: None,
            sender_id: None,
            is_self: false,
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
            chat(true, me, "hi"),
            chat(false, peer, "hello"),
            chat(true, me, "yo"),
        ];
        let plans = plan(&lines, Some(2), AlignMode::Auto, 120);
        assert!(plans[0].align_right && plans[0].is_self);
        assert!(!plans[1].align_right && !plans[1].is_self);
        assert!(plans[1].sender_color.is_some());
        assert!(plans[2].align_right);
        // Self card capped at ~65% of 120 cols.
        assert_eq!(plans[0].max_wrap, Some(78));
    }

    #[test]
    fn group_room_falls_back_to_stream() {
        let me = Uuid::new_v4();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let lines = vec![
            chat(true, me, "hi all"),
            chat(false, a, "a1"),
            chat(false, a, "a2"),
            chat(false, b, "b1"),
            chat(false, a, "a3"),
        ];
        let plans = plan(&lines, None, AlignMode::Auto, 120);
        assert!(plans.iter().all(|p| !p.align_right));
        assert!(plans[0].is_self);
        assert!(plans[1..].iter().all(|p| !p.is_self));
        // Sender colors are deterministic per sender id (a1 and a3 share `a`).
        assert!(plans[1].sender_color.is_some());
        assert_eq!(plans[1].sender_color, plans[4].sender_color);
    }

    #[test]
    fn typical_terminal_width_splits() {
        // 80-col terminal minus the 24-col sidebar = 56-col message area.
        let me = Uuid::new_v4();
        let lines = vec![chat(true, me, "hi")];
        let plans = plan(&lines, Some(2), AlignMode::Auto, 56);
        assert!(plans[0].align_right);
        assert!(plans[0].max_wrap.is_some());
    }

    #[test]
    fn narrow_terminal_disables_bubbles() {
        let me = Uuid::new_v4();
        let lines = vec![chat(true, me, "hi")];
        let plans = plan(&lines, Some(2), AlignMode::Auto, 40);
        assert!(!plans[0].align_right);
        assert!(plans[0].max_wrap.is_none());
        assert!(plans[0].is_self); // self marker remains
    }

    #[test]
    fn system_lines_centered() {
        let plans = plan(&[sys("bob joined")], None, AlignMode::Auto, 120);
        assert!(plans[0].centered);
        assert!(!plans[0].align_right);
    }

    #[test]
    fn explicit_stream_in_private_room() {
        let me = Uuid::new_v4();
        let lines = vec![chat(true, me, "hi")];
        let plans = plan(&lines, Some(2), AlignMode::Stream, 120);
        assert!(!plans[0].align_right);
    }
}
