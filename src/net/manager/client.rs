//! Client side of the actor: joining channels (via discovery or direct),
//! sending chat, leaving, and handling our own connection's frames.

use super::*;

impl Actor {
    pub(super) fn join_by_code(&mut self, raw_code: &str) {
        if self.client.is_some() {
            self.emit(NetEvent::JoinFailed(JoinError::AlreadyInChannel));
            return;
        }
        let (mode, normalized) = match code::parse(raw_code) {
            Ok(v) => v,
            Err(_) => {
                self.emit(NetEvent::JoinFailed(JoinError::InvalidCode));
                return;
            }
        };
        let hash = code::hash(&normalized);
        // Fast path: fresh announcement already cached.
        if let Some((seen, ann)) = self.seen_announcements.get(&hash) {
            if seen.elapsed() < ANNOUNCE_TTL {
                let req = transport::make_handshake_req(mode, &normalized, &self.nickname);
                tasks::spawn_client_connect(
                    ann.addr,
                    req,
                    self.inbound_tx.clone(),
                    self.cfg.clone(),
                );
                return;
            }
        }
        let req = transport::make_handshake_req(mode, &normalized, &self.nickname);
        let (reply, rx) = oneshot::channel();
        self.pending_joins.push(PendingJoin {
            code_hash: hash,
            created: Instant::now(),
            reply,
        });
        tasks::spawn_join_waiter(rx, req, self.inbound_tx.clone(), self.cfg.clone());
    }

    pub(super) fn join_at(&mut self, raw_code: &str, addr: SocketAddr) {
        if self.client.is_some() {
            self.emit(NetEvent::JoinFailed(JoinError::AlreadyInChannel));
            return;
        }
        let (mode, normalized) = match code::parse(raw_code) {
            Ok(v) => v,
            Err(_) => {
                self.emit(NetEvent::JoinFailed(JoinError::InvalidCode));
                return;
            }
        };
        let req = transport::make_handshake_req(mode, &normalized, &self.nickname);
        tasks::spawn_client_connect(addr, req, self.inbound_tx.clone(), self.cfg.clone());
    }

    pub(super) fn send_chat(&mut self, text: &str) {
        let Some(client) = &self.client else {
            return;
        };
        let text: String = text.chars().take(MAX_CHAT_TEXT).collect();
        if text.trim().is_empty() {
            return;
        }
        let msg = ChatMessage {
            id: Uuid::new_v4(),
            member_id: client.member_id,
            nickname: self.nickname.clone(),
            text,
            ts: now_ts(),
        };
        if client.out.try_send(Envelope::Chat(msg)).is_err() {
            self.emit(NetEvent::Notice("send queue full — message dropped".into()));
        }
    }

    pub(super) fn leave_channel(&mut self) {
        self.cleanup_client();
    }

    pub(super) fn cleanup_client(&mut self) {
        if let Some(client) = self.client.take() {
            // Queue a clean Leave first; dropping `out` then ends the writer,
            // which closes the socket shortly after.
            let _ = client.out.try_send(Envelope::Leave);
            client.reader.abort();
            drop(client.out);
        }
    }

    pub(super) async fn on_client_handshake(&mut self, result: ClientHsResult) {
        match result {
            ClientHsResult::Accepted { read, write, ack } => {
                self.cleanup_client();
                let (out_tx, out_rx) = mpsc::channel::<Envelope>(self.cfg.conn_queue);
                let reader = tokio::spawn(tasks::client_reader(read, self.inbound_tx.clone()));
                tokio::spawn(tasks::writer_task(write, out_rx));
                self.client = Some(ClientConn {
                    out: out_tx,
                    member_id: ack.member_id,
                    members: ack.members.clone(),
                    last_recv: Instant::now(),
                    reader,
                });
                self.emit(NetEvent::Joined {
                    mode: ack.mode,
                    code: ack.code,
                    member_id: ack.member_id,
                    members: ack.members,
                });
            }
            ClientHsResult::Failed(e) => {
                self.emit(NetEvent::JoinFailed(e));
            }
        }
    }

    pub(super) fn on_client_frame(&mut self, env: Envelope) {
        let mut events = Vec::new();
        if let Some(client) = self.client.as_mut() {
            client.last_recv = Instant::now();
            match env {
                Envelope::Chat(msg) => {
                    events.push(NetEvent::Chat {
                        member_id: msg.member_id,
                        nickname: msg.nickname,
                        text: msg.text,
                        ts: msg.ts,
                    });
                }
                Envelope::System(sys) => {
                    let changed = apply_system_member(&mut client.members, &sys);
                    events.push(NetEvent::System {
                        kind: sys.kind,
                        member: sys.member.clone(),
                        text: sys.text,
                    });
                    if changed {
                        events.push(NetEvent::MembersChanged {
                            members: client.members.clone(),
                        });
                    }
                }
                _ => {}
            }
        }
        for ev in events {
            self.emit(ev);
        }
    }
}
