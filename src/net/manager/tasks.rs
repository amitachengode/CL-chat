//! Spawned connection tasks. They perform socket I/O and only talk to the
//! actor through the `Inbound` channel — they never touch actor state.

use super::*;

/// Accept loop for one channel. The `TcpListener` lives here; aborting this
/// task releases the port.
pub(super) async fn accept_loop(
    listener: TcpListener,
    channel_id: Uuid,
    inbound: mpsc::Sender<Inbound>,
) {
    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let _ = stream.set_nodelay(true);
                if inbound
                    .send(Inbound::Accepted { channel_id, stream })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(e) => {
                warn!("accept error: {e}");
                time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// Per-connection server-side task: reads the handshake request, waits for the
/// actor's decision, then forwards frames until the connection dies.
pub(super) async fn conn_task(
    channel_id: Uuid,
    token: Uuid,
    stream: TcpStream,
    inbound: mpsc::Sender<Inbound>,
) {
    let (mut read, mut write) = stream.into_split();

    let first = time::timeout(Duration::from_secs(10), transport::read_envelope(&mut read)).await;
    let req = match first {
        Ok(Ok(Envelope::HandshakeReq(req))) => req,
        Ok(Ok(_)) => {
            let _ = transport::write_envelope(
                &mut write,
                &Envelope::HandshakeReject(HandshakeReject {
                    reason: RejectReason::BadCode,
                }),
            )
            .await;
            let _ = inbound.send(Inbound::HandshakeAbort { token }).await;
            return;
        }
        _ => {
            let _ = inbound.send(Inbound::HandshakeAbort { token }).await;
            return;
        }
    };

    let (decision_tx, decision_rx) = oneshot::channel();
    if inbound
        .send(Inbound::HandshakeReq {
            token,
            channel_id,
            write,
            req,
            decision: decision_tx,
        })
        .await
        .is_err()
    {
        return;
    }

    let member_id = match decision_rx.await {
        Ok(Ok(id)) => id,
        _ => return, // rejected or actor gone
    };

    loop {
        match transport::read_envelope(&mut read).await {
            Ok(env) => {
                if inbound
                    .send(Inbound::Frame {
                        channel_id,
                        member_id,
                        env,
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Err(_) => {
                let _ = inbound
                    .send(Inbound::MemberClosed {
                        channel_id,
                        member_id,
                    })
                    .await;
                break;
            }
        }
    }
}

/// Reader half of our client connection.
pub(super) async fn client_reader(mut read: OwnedReadHalf, inbound: mpsc::Sender<Inbound>) {
    loop {
        match transport::read_envelope(&mut read).await {
            Ok(env) => {
                if inbound.send(Inbound::ClientFrame(env)).await.is_err() {
                    break;
                }
            }
            Err(_) => {
                let _ = inbound.send(Inbound::ClientClosed).await;
                break;
            }
        }
    }
}

/// Writer half of any connection: drains the outbound queue then shuts down.
pub(super) async fn writer_task(mut write: OwnedWriteHalf, mut rx: mpsc::Receiver<Envelope>) {
    while let Some(env) = rx.recv().await {
        if transport::write_envelope(&mut write, &env).await.is_err() {
            break;
        }
    }
    let _ = write.shutdown().await;
}

/// Spawn a client connect+handshake and report the result to the actor.
/// `gen` tags the attempt so the actor can drop results that were
/// superseded while the connect was in flight.
pub(super) fn spawn_client_connect(
    addr: SocketAddr,
    req: HandshakeReq,
    inbound: mpsc::Sender<Inbound>,
    cfg: NetConfig,
    gen: u64,
) {
    tokio::spawn(async move {
        let hs = transport::client_handshake(addr, req, cfg.connect_timeout, cfg.io_timeout).await;
        let result = match hs {
            transport::ClientHandshake::Accepted { read, write, ack } => ClientHsResult::Accepted {
                gen,
                read,
                write,
                ack,
            },
            transport::ClientHandshake::Rejected(r) => ClientHsResult::Failed {
                gen,
                error: JoinError::Rejected(r),
            },
            transport::ClientHandshake::Failed(e) => ClientHsResult::Failed {
                gen,
                error: JoinError::Io(e),
            },
        };
        let _ = inbound.send(Inbound::ClientHandshake(result)).await;
    });
}

/// Wait for a discovery resolution, then connect.
pub(super) fn spawn_join_waiter(
    rx: oneshot::Receiver<Result<SocketAddr, JoinError>>,
    req: HandshakeReq,
    inbound: mpsc::Sender<Inbound>,
    cfg: NetConfig,
    gen: u64,
) {
    tokio::spawn(async move {
        match rx.await {
            Ok(Ok(addr)) => spawn_client_connect(addr, req, inbound, cfg, gen),
            Ok(Err(e)) => {
                let _ = inbound
                    .send(Inbound::ClientHandshake(ClientHsResult::Failed {
                        gen,
                        error: e,
                    }))
                    .await;
            }
            Err(_) => {
                let _ = inbound
                    .send(Inbound::ClientHandshake(ClientHsResult::Failed {
                        gen,
                        error: JoinError::Io("discovery waiter dropped".into()),
                    }))
                    .await;
            }
        }
    });
}
