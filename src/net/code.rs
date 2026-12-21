//! Connection-code generation, parsing, normalization, and hashing.
//!
//! Codes are human-typable, mode-prefixed, and immutable for the lifetime of a
//! channel. The hash is what actually travels in LAN discovery announcements,
//! so the raw code is never broadcast.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use rand::Rng;

/// Prefix for unlimited/group room codes.
pub const ROOM_PREFIX: &str = "RM";
/// Prefix for two-participant (private) room codes.
pub const P2P_PREFIX: &str = "P2";
/// Capacity that earns the private `P2-` prefix.
pub const PRIVATE_CAPACITY: u16 = 2;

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
    /// Prefix was not `RM` or `P2`.
    UnknownPrefix,
}

/// Generate a fresh collision-resistant connection code. Rooms capped at
/// exactly [`PRIVATE_CAPACITY`] participants get the `P2-` prefix so private
/// invites are recognizable; everything else gets `RM-`.
pub fn generate(max_capacity: Option<u16>) -> String {
    let mut rng = rand::rng();
    let prefix = if max_capacity == Some(PRIVATE_CAPACITY) {
        P2P_PREFIX
    } else {
        ROOM_PREFIX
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

/// True when the normalized code uses a reserved generated-code prefix.
/// Custom codes may not use `RM-`/`P2-` — those namespaces belong to
/// [`generate`].
fn has_reserved_prefix(normalized: &str) -> bool {
    normalized.starts_with("RM-") || normalized.starts_with("P2-")
}

/// Parse and normalize a user-entered code, returning the canonical code.
///
/// Two accepted shapes:
/// - **Generated codes** (`RM-XXXX-XXX` / `P2-XXXX-XXX`): strict format.
/// - **Custom codes**: any 3–32 char slug of `A-Z`/`0-9`/`-` (see
///   [`parse_custom`]) that does not use the reserved prefixes.
pub fn parse(input: &str) -> Result<String, CodeError> {
    let normalized = normalize(input);
    if normalized.is_empty() {
        return Err(CodeError::Empty);
    }
    if !has_reserved_prefix(&normalized) {
        return parse_custom(&normalized);
    }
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
    Ok(normalized)
}

/// Parse and normalize a user-chosen ("vanity") connection code.
///
/// Canonical form: 3–32 chars of `A-Z`/`0-9`/`-` after normalization,
/// alphanumeric at both ends, no double hyphens, and not using the reserved
/// `RM-`/`P2-` prefixes.
pub fn parse_custom(input: &str) -> Result<String, CodeError> {
    let n = normalize(input);
    let valid = n.len() >= 3
        && n.len() <= 32
        && !has_reserved_prefix(&n)
        && n.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && n.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && n.bytes().last().is_some_and(|b| b.is_ascii_alphanumeric())
        && !n.contains("--");
    if valid {
        Ok(n)
    } else {
        Err(CodeError::BadFormat)
    }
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
            let room = generate(None);
            assert!(room.starts_with("RM-"), "{room}");
            assert_eq!(room.len(), 11);
            assert_eq!(parse(&room).unwrap(), room);

            let capped = generate(Some(5));
            assert!(capped.starts_with("RM-"), "{capped}");

            let private = generate(Some(PRIVATE_CAPACITY));
            assert!(private.starts_with("P2-"), "{private}");
            assert_eq!(parse(&private).unwrap(), private);
        }
    }

    #[test]
    fn codes_are_collision_resistant_enough() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..10_000 {
            assert!(seen.insert(generate(None)));
        }
    }

    #[test]
    fn parse_normalizes_case_and_whitespace() {
        let code = parse("  rm-abcd-234 ").unwrap();
        assert_eq!(code, "RM-ABCD-234");

        let code = parse("p2-zzzz-999").unwrap();
        assert_eq!(code, "P2-ZZZZ-999");

        // interior spaces are stripped
        let code = parse("RM- ABCD-234").unwrap();
        assert_eq!(code, "RM-ABCD-234");
    }

    #[test]
    fn parse_rejects_bad_input() {
        assert_eq!(parse("   "), Err(CodeError::Empty));
        assert_eq!(parse("RM-ABC-234"), Err(CodeError::BadFormat));
        assert_eq!(parse("RM-ABCDE-234"), Err(CodeError::BadFormat));
        assert_eq!(parse("RM-ABCD-23"), Err(CodeError::BadFormat));
        assert_eq!(parse("RM-0BCD-234"), Err(CodeError::BadFormat)); // '0' not in alphabet
        assert_eq!(parse("RM-ABCD-01I"), Err(CodeError::BadFormat));
        // Reserved prefixes can't be used as custom codes either.
        assert_eq!(parse_custom("RM-FOO"), Err(CodeError::BadFormat));
        assert_eq!(parse_custom("p2-bar"), Err(CodeError::BadFormat));
    }

    #[test]
    fn parse_accepts_custom_codes() {
        assert_eq!(parse("my-room").unwrap(), "MY-ROOM");
        assert_eq!(parse("  game night  ").unwrap(), "GAMENIGHT");
        assert_eq!(parse_custom("TEAM42").unwrap(), "TEAM42");
        // Non-prefixed input that used to be UnknownPrefix is now a slug.
        assert_eq!(parse("XX-ABCD-234").unwrap(), "XX-ABCD-234");
    }

    #[test]
    fn parse_custom_rejects_bad_slugs() {
        assert_eq!(parse_custom(""), Err(CodeError::BadFormat));
        assert_eq!(parse_custom("ab"), Err(CodeError::BadFormat)); // too short
        assert_eq!(parse_custom(&"A".repeat(33)), Err(CodeError::BadFormat)); // too long
        assert_eq!(parse_custom("-abc"), Err(CodeError::BadFormat));
        assert_eq!(parse_custom("abc-"), Err(CodeError::BadFormat));
        assert_eq!(parse_custom("a--b"), Err(CodeError::BadFormat));
        assert_eq!(parse_custom("a_b"), Err(CodeError::BadFormat));
        assert_eq!(parse_custom("a b!"), Err(CodeError::BadFormat));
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
