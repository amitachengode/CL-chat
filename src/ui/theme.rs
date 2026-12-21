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

/// Muted base-color palette: cyan, yellow, green, magenta, blue.
const SENDER_PALETTE: &[Color] = &[
    Color::Indexed(6),
    Color::Indexed(3),
    Color::Indexed(2),
    Color::Indexed(5),
    Color::Indexed(4),
];

/// Deterministic muted color for a peer sender id.
pub fn sender_color(id: Uuid) -> Color {
    SENDER_PALETTE[(id.as_u128() % SENDER_PALETTE.len() as u128) as usize]
}
