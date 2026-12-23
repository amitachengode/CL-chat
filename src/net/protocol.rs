//! Versioned wire protocol: types, serialization, and version checks.
//!
//! This module is the single source of truth for everything that goes on the
//! wire. Framing (length-prefixed transport) lives in `transport.rs`; pure
//! encode/decode helpers live here so they stay unit-testable.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Current protocol version. Bumped on any breaking wire change.
/// v2: unified room model — `mode` removed, `max_capacity` added to
/// `HandshakeAck` and discovery announcements.
/// v3: `is_echo` added to `HandshakeAck`; announcements gained `kind`/`echo`.
/// v4: `SetNick` envelope + `SystemKind::Nick` — nicknames are now
/// server-authoritative (chat `nickname` fields are rewritten by the host).
pub const PROTOCOL_VERSION: u16 = 4;

/// A connected member as seen by peers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberInfo {
    pub id: Uuid,
    pub nickname: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeReq {
    pub protocol_version: u16,
    /// Normalized connection code, e.g. `RM-ABCD-234` or `P2-ABCD-234`.
    pub code: String,
    pub nickname: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeAck {
    pub channel_id: Uuid,
    pub code: String,
    /// Participant limit chosen at creation; `None` = unlimited.
    pub max_capacity: Option<u16>,
    /// True when this channel is the LAN-wide Echo Chamber lobby.
    pub is_echo: bool,
    /// Server-assigned id for this connection.
    pub member_id: Uuid,
    /// Current member roster (includes the joiner).
    pub members: Vec<MemberInfo>,
}

/// Reasons a handshake can be rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    /// Peer speaks an incompatible protocol version.
    BadVersion,
    /// Code did not match the channel.
    BadCode,
    /// Channel is at its participant limit.
    ChannelFull,
    /// Channel was destroyed while the join was in flight.
    ChannelDestroyed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeReject {
    pub reason: RejectReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    /// Unix seconds; informational only.
    pub ts: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: Uuid,
    pub member_id: Uuid,
    pub nickname: String,
    pub text: String,
    pub ts: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemKind {
    /// A member joined the channel.
    Join,
    /// A member left cleanly.
    Leave,
    /// A member was evicted after missing heartbeats.
    Timeout,
    /// A member changed their display nickname.
    Nick,
    /// Informational notice.
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemMessage {
    pub kind: SystemKind,
    /// Member the event refers to, when applicable.
    pub member: Option<MemberInfo>,
    pub text: String,
    pub ts: u64,
}

/// Every frame on the wire is an `Envelope`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Envelope {
    HandshakeReq(HandshakeReq),
    HandshakeAck(HandshakeAck),
    HandshakeReject(HandshakeReject),
    Heartbeat(Heartbeat),
    Leave,
    Chat(ChatMessage),
    /// Request a display-nickname change. The host sanitizes, deduplicates,
    /// and broadcasts the result as `SystemKind::Nick` — the nickname field
    /// inside `ChatMessage` is display-only and always rewritten by the host.
    SetNick {
        nickname: String,
    },
    System(SystemMessage),
}

/// Serialize an envelope to its JSON payload (no length prefix).
pub fn encode(env: &Envelope) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(env)
}

/// Deserialize an envelope from a JSON payload.
pub fn decode(payload: &[u8]) -> Result<Envelope, serde_json::Error> {
    serde_json::from_slice(payload)
}

/// Validate a peer's declared protocol version.
pub fn check_version(version: u16) -> Result<(), RejectReason> {
    if version == PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(RejectReason::BadVersion)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Envelope> {
        vec![
            Envelope::HandshakeReq(HandshakeReq {
                protocol_version: PROTOCOL_VERSION,
                code: "RM-ABCD-234".into(),
                nickname: "amit".into(),
            }),
            Envelope::HandshakeAck(HandshakeAck {
                channel_id: Uuid::new_v4(),
                code: "P2-ABCD-234".into(),
                max_capacity: Some(2),
                is_echo: false,
                member_id: Uuid::new_v4(),
                members: vec![MemberInfo {
                    id: Uuid::new_v4(),
                    nickname: "amit".into(),
                }],
            }),
            Envelope::HandshakeReject(HandshakeReject {
                reason: RejectReason::ChannelFull,
            }),
            Envelope::Heartbeat(Heartbeat { ts: 1_700_000_000 }),
            Envelope::Leave,
            Envelope::Chat(ChatMessage {
                id: Uuid::new_v4(),
                member_id: Uuid::new_v4(),
                nickname: "amit".into(),
                text: "hello lan".into(),
                ts: 1_700_000_001,
            }),
            Envelope::SetNick {
                nickname: "amita".into(),
            },
            Envelope::System(SystemMessage {
                kind: SystemKind::Nick,
                member: Some(MemberInfo {
                    id: Uuid::new_v4(),
                    nickname: "amita".into(),
                }),
                text: "amita is the new name".into(),
                ts: 1_700_000_002,
            }),
            Envelope::System(SystemMessage {
                kind: SystemKind::Join,
                member: Some(MemberInfo {
                    id: Uuid::new_v4(),
                    nickname: "bob".into(),
                }),
                text: "bob joined".into(),
                ts: 1_700_000_002,
            }),
        ]
    }

    #[test]
    fn round_trip_all_variants() {
        for env in sample() {
            let bytes = encode(&env).unwrap();
            let back = decode(&bytes).unwrap();
            assert_eq!(env, back);
        }
    }

    #[test]
    fn wire_format_is_tagged() {
        let bytes = encode(&Envelope::Leave).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["type"], "leave");
    }

    #[test]
    fn malformed_payloads_rejected() {
        assert!(decode(b"not json").is_err());
        assert!(decode(b"{\"type\":\"nonsense\"}").is_err());
        assert!(decode(b"{\"type\":\"chat\",\"data\":{\"id\":\"x\"}}").is_err());
    }

    #[test]
    fn version_check() {
        assert!(check_version(PROTOCOL_VERSION).is_ok());
        assert_eq!(
            check_version(PROTOCOL_VERSION + 1),
            Err(RejectReason::BadVersion)
        );
    }
}
