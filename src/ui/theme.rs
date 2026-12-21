//! Muted per-sender palette for peer labels in group rooms, plus the
//! self/system/error accent colors. Deterministic per member id so a sender
//! keeps the same color across messages and clients.
//!
//! Palette entries use `Color::Indexed` base ANSI colors (not the bright
//! variants) so tags stay muted against the monochrome UI and self (`Cyan`,
//! bright) remains visually distinct.

use ratatui::style::Color;
use uuid::Uuid;

/// Self messages: gutter, timestamp, and local echoes.
pub const SELF: Color = Color::Cyan;
/// Slash-command output and other local notices.
pub const LOCAL: Color = Color::Cyan;
/// Errors and join failures.
pub const ERROR: Color = Color::Red;
/// System notices (join/leave/timeout/info) — always muted.
pub const SYSTEM: Color = Color::DarkGray;
/// Peer timestamps stay neutral; the sender label carries the color.
pub const TIMESTAMP_PEER: Color = Color::DarkGray;
/// Self card background — a dark cyan tint paired with [`SELF`].
pub const SELF_BG: Color = Color::Rgb(9, 30, 38);

/// Muted base-color palette: cyan, yellow, green, magenta, blue.
const SENDER_PALETTE: &[Color] = &[
    Color::Indexed(6),
    Color::Indexed(3),
    Color::Indexed(2),
    Color::Indexed(5),
    Color::Indexed(4),
];

/// Dark background tints paired index-for-index with [`SENDER_PALETTE`] —
/// each sender's card gets a subtle background derived from their color.
const SENDER_BGS: &[Color] = &[
    Color::Rgb(10, 32, 40), // cyan
    Color::Rgb(40, 34, 10), // yellow
    Color::Rgb(10, 36, 20), // green
    Color::Rgb(38, 14, 42), // magenta
    Color::Rgb(10, 24, 46), // blue
];

/// Deterministic muted color for a peer sender id.
pub fn sender_color(id: Uuid) -> Color {
    SENDER_PALETTE[(id.as_u128() % SENDER_PALETTE.len() as u128) as usize]
}

/// Deterministic card background tint for a peer sender id.
pub fn sender_bg(id: Uuid) -> Color {
    SENDER_BGS[(id.as_u128() % SENDER_BGS.len() as u128) as usize]
}
