//! Framed TCP transport: length-prefixed envelope I/O and connection helpers.
//!
//! Rendering never touches this code — it is only used by network tasks inside
//! the actor (`manager.rs`).

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use super::code;
use super::protocol::{self, Envelope, HandshakeReq, PROTOCOL_VERSION};

/// Maximum accepted frame payload (256 KiB). Chat text is capped far below
/// this; the bound exists to stop memory exhaustion from hostile frames.
pub const MAX_FRAME: usize = 256 * 1024;

/// Serialize and write one framed envelope: `u32 BE length || JSON payload`.
pub async fn write_envelope<W>(w: &mut W, env: &Envelope) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let payload = protocol::encode(env).map_err(io::Error::other)?;
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "outgoing frame too large",
        ));
    }
    w.write_u32(payload.len() as u32).await?;
    w.write_all(&payload).await?;
    w.flush().await
}

/// Read one framed envelope. Tolerates partial reads via `read_exact`.
pub async fn read_envelope<R>(r: &mut R) -> io::Result<Envelope>
where
    R: AsyncRead + Unpin,
{
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("bad frame length {len}"),
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload).await?;
    protocol::decode(&payload)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad envelope: {e}")))
}

/// Outcome of a client-side handshake attempt.
pub enum ClientHandshake {
    /// Connected and accepted; halves are ready for reader/writer tasks.
    Accepted {
        read: tokio::net::tcp::OwnedReadHalf,
        write: tokio::net::tcp::OwnedWriteHalf,
        ack: super::protocol::HandshakeAck,
    },
    /// Rejected by the host.
    Rejected(super::protocol::RejectReason),
    /// Transport/protocol failure.
    Failed(String),
}

/// Connect to `addr`, perform the client side of the handshake, and return the
/// result. `req` is built by the caller (code already normalized).
pub async fn client_handshake(
    addr: SocketAddr,
    req: HandshakeReq,
    connect_timeout: Duration,
    io_timeout: Duration,
) -> ClientHandshake {
    let stream = match timeout(connect_timeout, TcpStream::connect(addr)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return ClientHandshake::Failed(format!("connect: {e}")),
        Err(_) => return ClientHandshake::Failed("connect timed out".into()),
    };
    let _ = stream.set_nodelay(true);
    let (mut read, mut write) = stream.into_split();

    let hs = async {
        write_envelope(&mut write, &Envelope::HandshakeReq(req)).await?;
        read_envelope(&mut read).await
    };
    match timeout(io_timeout, hs).await {
        Ok(Ok(Envelope::HandshakeAck(ack))) => ClientHandshake::Accepted { read, write, ack },
        Ok(Ok(Envelope::HandshakeReject(r))) => ClientHandshake::Rejected(r.reason),
        Ok(Ok(_)) => ClientHandshake::Failed("unexpected handshake response".into()),
        Ok(Err(e)) => ClientHandshake::Failed(format!("handshake io: {e}")),
        Err(_) => ClientHandshake::Failed("handshake timed out".into()),
    }
}

/// Build a `HandshakeReq` for `code`/`nickname`. `code` must already be
/// normalized (use `code::parse` first).
pub fn make_handshake_req(
    mode: super::protocol::ChannelMode,
    code: &str,
    nickname: &str,
) -> HandshakeReq {
    HandshakeReq {
        protocol_version: PROTOCOL_VERSION,
        mode,
        code: code::normalize(code),
        nickname: nickname.to_string(),
    }
}

/// Bind a TCP listener on all interfaces with an ephemeral port.
pub async fn bind_listener() -> io::Result<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind("0.0.0.0:0").await?;
    let addr = listener.local_addr()?;
    Ok((listener, addr))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::protocol::{ChatMessage, MemberInfo, SystemKind, SystemMessage};
    use tokio::io::duplex;
    use uuid::Uuid;

    fn chat_env() -> Envelope {
        Envelope::Chat(ChatMessage {
            id: Uuid::new_v4(),
            member_id: Uuid::new_v4(),
            nickname: "amit".into(),
            text: "hello".into(),
            ts: 42,
        })
    }

    #[tokio::test]
    async fn frame_roundtrip() {
        let (mut w, mut r) = duplex(1024);
        let env = chat_env();
        write_envelope(&mut w, &env).await.unwrap();
        let back = read_envelope(&mut r).await.unwrap();
        assert_eq!(env, back);
    }

    #[tokio::test]
    async fn survives_partial_reads() {
        let env = chat_env();
        let payload = protocol::encode(&env).unwrap();
        let mut bytes = (payload.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(&payload);

        let (mut w, mut r) = duplex(8); // tiny buffer forces partial writes
        let writer = tokio::spawn(async move {
            for chunk in bytes.chunks(3) {
                w.write_all(chunk).await.unwrap();
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        let back = read_envelope(&mut r).await.unwrap();
        writer.await.unwrap();
        assert_eq!(env, back);
    }

    #[tokio::test]
    async fn rejects_oversized_frame() {
        let (mut w, mut r) = duplex(64);
        w.write_all(&(MAX_FRAME as u32 + 1).to_be_bytes())
            .await
            .unwrap();
        let err = read_envelope(&mut r).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn rejects_malformed_payload() {
        let (mut w, mut r) = duplex(64);
        let payload = b"this is not json";
        w.write_all(&(payload.len() as u32).to_be_bytes())
            .await
            .unwrap();
        w.write_all(payload).await.unwrap();
        let err = read_envelope(&mut r).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn rejects_zero_length() {
        let (mut w, mut r) = duplex(64);
        w.write_all(&0u32.to_be_bytes()).await.unwrap();
        assert!(read_envelope(&mut r).await.is_err());
    }

    #[tokio::test]
    async fn system_envelope_roundtrip() {
        let env = Envelope::System(SystemMessage {
            kind: SystemKind::Join,
            member: Some(MemberInfo {
                id: Uuid::new_v4(),
                nickname: "bob".into(),
            }),
            text: "bob joined".into(),
            ts: 7,
        });
        let (mut w, mut r) = duplex(1024);
        write_envelope(&mut w, &env).await.unwrap();
        assert_eq!(read_envelope(&mut r).await.unwrap(), env);
    }
}
