//! Pure channel state-transition rules — no I/O, fully unit-testable.

use super::protocol::{ChannelMode, RejectReason};

/// Maximum members in a room channel. Generous bound to limit resource use;
/// not a product requirement.
pub const ROOM_CAP: usize = 64;
/// Strict capacity of a peer-to-peer channel.
pub const P2P_CAP: usize = 2;

/// Capacity for a mode.
pub fn capacity(mode: ChannelMode) -> usize {
    match mode {
        ChannelMode::Room => ROOM_CAP,
        ChannelMode::P2p => P2P_CAP,
    }
}

/// Decide whether a new member may join a channel that currently has
/// `current_members` members. Pure function — the actor applies the result.
pub fn admit(mode: ChannelMode, current_members: usize) -> Result<(), RejectReason> {
    if current_members >= capacity(mode) {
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
    fn p2p_cap_is_two() {
        assert!(admit(ChannelMode::P2p, 0).is_ok());
        assert!(admit(ChannelMode::P2p, 1).is_ok());
        assert_eq!(admit(ChannelMode::P2p, 2), Err(RejectReason::ChannelFull));
        assert_eq!(admit(ChannelMode::P2p, 3), Err(RejectReason::ChannelFull));
    }

    #[test]
    fn room_cap_is_generous() {
        assert!(admit(ChannelMode::Room, 0).is_ok());
        assert!(admit(ChannelMode::Room, ROOM_CAP - 1).is_ok());
        assert_eq!(
            admit(ChannelMode::Room, ROOM_CAP),
            Err(RejectReason::ChannelFull)
        );
    }

    #[test]
    fn destroy_only_when_established_and_empty() {
        assert!(!should_destroy(false, 0)); // pre-join window
        assert!(!should_destroy(true, 1));
        assert!(should_destroy(true, 0));
        assert!(!should_destroy(false, 2));
    }
}
