//! Pure channel state-transition rules — no I/O, fully unit-testable.

use super::protocol::RejectReason;

/// Absolute hard bound on members in any room, applied even when the room was
/// created with `max_capacity = None` ("unbounded"). This is a resource
/// safety ceiling, not a product limit — LAN rooms are expected to stay far
/// below it.
pub const ROOM_CAP: usize = 64;

/// Effective participant limit for a room: the user-chosen `max_capacity`
/// (`None` = unlimited) clamped to the absolute [`ROOM_CAP`] ceiling.
pub fn effective_capacity(max_capacity: Option<u16>) -> usize {
    max_capacity
        .map(|n| n as usize)
        .unwrap_or(usize::MAX)
        .min(ROOM_CAP)
}

/// Decide whether a new member may join a room that currently has
/// `current_members` members. Pure function — the actor applies the result.
pub fn admit(max_capacity: Option<u16>, current_members: usize) -> Result<(), RejectReason> {
    if current_members >= effective_capacity(max_capacity) {
        Err(RejectReason::ChannelFull)
    } else {
        Ok(())
    }
}

/// A channel is destroyed once it has been established and has zero members.
/// `ever_established` guards the brief window between listener bind and the
/// creator's own connection completing.
pub fn should_destroy(ever_established: bool, current_members: usize) -> bool {
    ever_established && current_members == 0
}

/// Assign a unique display nickname inside a room: if `base` (already
/// sanitized) collides case-insensitively with an existing member, append
/// `-2`, `-3`, … until free. Deterministic — the first suffix that is
/// unused wins, so two joiners racing the same name still resolve
/// consistently per arrival order.
pub fn unique_nickname<'a>(base: &str, existing: impl Iterator<Item = &'a str>) -> String {
    let taken: std::collections::HashSet<String> = existing.map(|n| n.to_lowercase()).collect();
    if !taken.contains(&base.to_lowercase()) {
        return base.to_string();
    }
    for i in 2.. {
        let candidate = format!("{base}-{i}");
        if !taken.contains(&candidate.to_lowercase()) {
            return candidate;
        }
    }
    unreachable!()
}

/// Sliding-window rate limit check. `times` holds the member's recent send
/// timestamps; entries older than `window` are evicted. Returns true when
/// the message should be dropped (limit reached).
pub fn rate_limited(
    times: &mut std::collections::VecDeque<std::time::Instant>,
    now: std::time::Instant,
    max: usize,
    window: std::time::Duration,
) -> bool {
    while times
        .front()
        .is_some_and(|t| now.duration_since(*t) > window)
    {
        times.pop_front();
    }
    if times.len() >= max {
        return true;
    }
    times.push_back(now);
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_two_room() {
        assert!(admit(Some(2), 0).is_ok());
        assert!(admit(Some(2), 1).is_ok());
        assert_eq!(admit(Some(2), 2), Err(RejectReason::ChannelFull));
        assert_eq!(admit(Some(2), 3), Err(RejectReason::ChannelFull));
    }

    #[test]
    fn arbitrary_capacity() {
        assert!(admit(Some(3), 0).is_ok());
        assert!(admit(Some(3), 1).is_ok());
        assert!(admit(Some(3), 2).is_ok());
        assert_eq!(admit(Some(3), 3), Err(RejectReason::ChannelFull));
        assert_eq!(admit(Some(1), 1), Err(RejectReason::ChannelFull));
    }

    #[test]
    fn unlimited_room_uses_hard_ceiling() {
        assert!(admit(None, 0).is_ok());
        assert!(admit(None, ROOM_CAP - 1).is_ok());
        assert_eq!(admit(None, ROOM_CAP), Err(RejectReason::ChannelFull));
        // An explicit cap above ROOM_CAP is clamped to the ceiling.
        assert_eq!(admit(Some(1000), ROOM_CAP), Err(RejectReason::ChannelFull));
        assert_eq!(effective_capacity(Some(1000)), ROOM_CAP);
    }

    #[test]
    fn destroy_only_when_established_and_empty() {
        assert!(!should_destroy(false, 0)); // pre-join window
        assert!(!should_destroy(true, 1));
        assert!(should_destroy(true, 0));
        assert!(!should_destroy(false, 2));
    }

    #[test]
    fn nickname_dedup() {
        let existing = ["alice".to_string(), "bob".to_string(), "bob-2".to_string()];
        let it = || existing.iter().map(|s| s.as_str());
        assert_eq!(unique_nickname("carol", it()), "carol");
        // Case-insensitive collision.
        assert_eq!(unique_nickname("ALICE", it()), "ALICE-2");
        assert_eq!(unique_nickname("bob", it()), "bob-3");
        // "bob-2" is taken too -> next suffix.
        assert_eq!(unique_nickname("BOB-2", it()), "BOB-2-2");
    }

    #[test]
    fn rate_limit_window() {
        use std::time::{Duration, Instant};
        let mut times = std::collections::VecDeque::new();
        let t0 = Instant::now();
        // 5 allowed, 6th dropped inside a 2s window.
        for i in 0..5 {
            assert!(!rate_limited(
                &mut times,
                t0 + Duration::from_millis(i * 100),
                5,
                Duration::from_secs(2)
            ));
        }
        assert!(rate_limited(
            &mut times,
            t0 + Duration::from_millis(500),
            5,
            Duration::from_secs(2)
        ));
        // After the window slides past the oldest entries, sends are allowed.
        assert!(!rate_limited(
            &mut times,
            t0 + Duration::from_secs(3),
            5,
            Duration::from_secs(2)
        ));
    }
}
