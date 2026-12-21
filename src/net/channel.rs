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
}
