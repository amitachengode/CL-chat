//! Connection-code generation, parsing, normalization, and hashing.
//!
//! Codes are human-typable, mode-prefixed, and immutable for the lifetime of a
//! channel. The hash is what actually travels in LAN discovery announcements,
//! so the raw code is never broadcast.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use rand::Rng;

use super::protocol::ChannelMode;

/// Prefix for room (1-to-N) channel codes.
pub const ROOM_PREFIX: &str = "RM";
/// Prefix for peer-to-peer (1-to-1) channel codes.
pub const P2P_PREFIX: &str = "P2";

/// Unambiguous alphabet: no `0/O`, `1/I/L`, `U/V`-style lookalikes.
const ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";
const BODY_LEN: usize = 7; // XXXX-XXX
const GROUP_A: usize = 4;

/// Errors produced when parsing a user-entered connection code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeError {
    /// Input was empty or only whitespace.
    Empty,
    /// Input did not match `XX-XXXX-XXX` shape or contained bad characters.
    BadFormat,
    /// Prefix was not a known mode prefix (`RM` or `P2`).
    UnknownPrefix,
}

/// Generate a fresh collision-resistant connection code for `mode`.
pub fn generate(mode: ChannelMode) -> String {
    let mut rng = rand::rng();
    let prefix = match mode {
        ChannelMode::Room => ROOM_PREFIX,
        ChannelMode::P2p => P2P_PREFIX,
    };
    let mut body = String::with_capacity(BODY_LEN + 1);
    for i in 0..BODY_LEN {
        if i == GROUP_A {
            body.push('-');
        }
        let idx = rng.random_range(0..ALPHABET.len());
        body.push(ALPHABET[idx] as char);
    }
    format!("{prefix}-{body}")
}

/// Normalize user input: trim whitespace, uppercase, and drop interior spaces.
/// Does not validate structure — use [`parse`] for that.
pub fn normalize(input: &str) -> String {
    input
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(|c| c.to_uppercase())
        .collect()
}

/// Parse and normalize a user-entered code. Returns the canonical code and its
/// channel mode derived from the prefix.
pub fn parse(input: &str) -> Result<(ChannelMode, String), CodeError> {
    let normalized = normalize(input);
    if normalized.is_empty() {
        return Err(CodeError::Empty);
    }
    let mode = match normalized.get(..2) {
        Some(ROOM_PREFIX) => ChannelMode::Room,
        Some(P2P_PREFIX) => ChannelMode::P2p,
        _ => return Err(CodeError::UnknownPrefix),
    };
    if normalized.len() != 2 + 1 + BODY_LEN + 1 || normalized.as_bytes()[2] != b'-' {
        return Err(CodeError::BadFormat);
    }
    let body = &normalized[3..];
    let bytes = body.as_bytes();
    if bytes[GROUP_A] != b'-' {
        return Err(CodeError::BadFormat);
    }
    let alphabet_ok = bytes
        .iter()
        .enumerate()
        .all(|(i, &b)| i == GROUP_A || ALPHABET.contains(&b));
    if !alphabet_ok {
        return Err(CodeError::BadFormat);
    }
    Ok((mode, normalized))
}

/// Stable hash of a normalized code, used in discovery announcements so the
/// raw code is never broadcast on the LAN.
pub fn hash(code: &str) -> String {
    let mut hasher = DefaultHasher::new();
    "clchat-v1".hash(&mut hasher);
    normalize(code).hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generate_produces_prefixed_codes() {
        for _ in 0..200 {
            let room = generate(ChannelMode::Room);
            assert!(room.starts_with("RM-"), "{room}");
            assert_eq!(room.len(), 11);
            let (mode, code) = parse(&room).unwrap();
            assert_eq!(mode, ChannelMode::Room);
            assert_eq!(code, room);

            let p2p = generate(ChannelMode::P2p);
            assert!(p2p.starts_with("P2-"), "{p2p}");
            let (mode, _) = parse(&p2p).unwrap();
            assert_eq!(mode, ChannelMode::P2p);
        }
    }

    #[test]
    fn codes_are_collision_resistant_enough() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10_000 {
            assert!(seen.insert(generate(ChannelMode::Room)));
        }
    }

    #[test]
    fn parse_normalizes_case_and_whitespace() {
        let (mode, code) = parse("  rm-abcd-234 ").unwrap();
        assert_eq!(mode, ChannelMode::Room);
        assert_eq!(code, "RM-ABCD-234");

        let (mode, code) = parse("p2-zzzz-999").unwrap();
        assert_eq!(mode, ChannelMode::P2p);
        assert_eq!(code, "P2-ZZZZ-999");

        // interior spaces are stripped
        let (_, code) = parse("RM- ABCD-234").unwrap();
        assert_eq!(code, "RM-ABCD-234");
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert_eq!(parse("   "), Err(CodeError::Empty));
        assert_eq!(parse("XX-ABCD-234"), Err(CodeError::UnknownPrefix));
        assert_eq!(parse("RM-ABC-234"), Err(CodeError::BadFormat));
        assert_eq!(parse("RM-ABCDE-234"), Err(CodeError::BadFormat));
        assert_eq!(parse("RM-ABCD-23"), Err(CodeError::BadFormat));
        assert_eq!(parse("RM-0BCD-234"), Err(CodeError::BadFormat)); // '0' not in alphabet
        assert_eq!(parse("RM-ABCD-01I"), Err(CodeError::BadFormat));
    }

    #[test]
    fn hash_is_stable_and_normalized() {
        let h1 = hash("RM-ABCD-234");
        let h2 = hash("  rm-abcd-234 ");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16);
        assert_ne!(h1, hash("RM-ABCD-235"));
        assert_ne!(h1, hash("P2-ABCD-234"));
    }
}
