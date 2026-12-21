//! Host side of the actor: creating/listening channels, handshake
//! validation, member frame handling, rate limiting, and teardown.

use super::*;

impl Actor {
    pub(super) async fn create_channel(
        &mut self,
        max_capacity: Option<u16>,
    ) -> std::io::Result<(String, u16, Option<u16>)> {
        // `Some(0)` is meaningless — treat it as unlimited.
        let max_capacity = max_capacity.filter(|n| *n > 0);
        let (listener, bind_addr) = transport::bind_listener().await?;
        let port = bind_addr.port();
        let code = code::generate(max_capacity);
        let channel_id = Uuid::new_v4();
        let inbound_tx = self.inbound_tx.clone();
        let accept_task = tokio::spawn(tasks::accept_loop(listener, channel_id, inbound_tx));
        self.channels.insert(
            channel_id,
            Channel {
                id: channel_id,
                code_hash: code::hash(&code),
                code,
                max_capacity,
                tcp_port: port,
                accept_task,
                members: HashMap::new(),
                ever_established: false,
            },
        );
        self.push_announcements().await;
        Ok((self.channels[&channel_id].code.clone(), port, max_capacity))
    }

    pub(super) fn on_accepted(&mut self, channel_id: Uuid, stream: TcpStream) {
        if !self.channels.contains_key(&channel_id) {
            return; // channel destroyed between accept and dispatch
        }
        if self.pending_conns.len() >= MAX_PENDING_CONNS {
            return; // shed load from half-open connection floods
        }
        let token = Uuid::new_v4();
        let inbound_tx = self.inbound_tx.clone();
        let handle = tokio::spawn(tasks::conn_task(channel_id, token, stream, inbound_tx));
        self.pending_conns.insert(
            token,
            PendingConn {
                handle,
                created: Instant::now(),
            },
        );
    }

    pub(super) async fn on_handshake_req(
        &mut self,
        token: Uuid,
        channel_id: Uuid,
        mut write: OwnedWriteHalf,
        req: HandshakeReq,
        decision: oneshot::Sender<Result<Uuid, RejectReason>>,
    ) {
        let pending = self.pending_conns.remove(&token);
        match self.validate_handshake(channel_id, &req) {
            Ok((member_id, members, code, max_capacity)) => {
                let (out_tx, out_rx) = mpsc::channel::<Envelope>(self.cfg.conn_queue);
                let info = MemberInfo {
                    id: member_id,
                    nickname: sanitize_nickname(&req.nickname),
                };
                let reader = pending
                    .map(|p| p.handle)
                    .unwrap_or_else(|| tokio::spawn(async {}));
                if let Some(ch) = self.channels.get_mut(&channel_id) {
                    ch.ever_established = true;
                    ch.members.insert(
                        member_id,
                        Member {
                            info: info.clone(),
                            out: out_tx.clone(),
                            last_seen: Instant::now(),
                            reader,
                            chat_times: VecDeque::new(),
                        },
                    );
                }
                let ack = HandshakeAck {
                    channel_id,
                    code,
                    max_capacity,
                    member_id,
                    members,
                };
                if transport::write_envelope(&mut write, &Envelope::HandshakeAck(ack))
                    .await
                    .is_err()
                {
                    let _ = decision.send(Err(RejectReason::ChannelDestroyed));
                    return;
                }
                tokio::spawn(tasks::writer_task(write, out_rx));
                let _ = decision.send(Ok(member_id));
                let sys = SystemMessage {
                    kind: SystemKind::Join,
                    member: Some(info.clone()),
                    text: format!("{} joined", info.nickname),
                    ts: now_ts(),
                };
                if let Some(ch) = self.channels.get(&channel_id) {
                    broadcast(ch, &Envelope::System(sys));
                }
                self.push_announcements().await;
            }
            Err(reason) => {
                let _ = transport::write_envelope(
                    &mut write,
                    &Envelope::HandshakeReject(HandshakeReject { reason }),
                )
                .await;
                let _ = decision.send(Err(reason));
            }
        }
    }

    /// Pure-ish validation: channel lookup + version + code + capacity.
    /// Capacity is enforced atomically here — the member is only inserted
    /// after this returns `Ok`, so a rejected join mutates nothing.
    fn validate_handshake(
        &self,
        channel_id: Uuid,
        req: &HandshakeReq,
    ) -> Result<(Uuid, Vec<MemberInfo>, String, Option<u16>), RejectReason> {
        let Some(ch) = self.channels.get(&channel_id) else {
            return Err(RejectReason::ChannelDestroyed);
        };
        protocol::check_version(req.protocol_version)?;
        let normalized = code::parse(&req.code).map_err(|_| RejectReason::BadCode)?;
        if normalized != ch.code {
            return Err(RejectReason::BadCode);
        }
        channel::admit(ch.max_capacity, ch.members.len())?;
        let member_id = Uuid::new_v4();
        let mut members: Vec<MemberInfo> = ch.members.values().map(|m| m.info.clone()).collect();
        members.push(MemberInfo {
            id: member_id,
            nickname: sanitize_nickname(&req.nickname),
        });
        Ok((member_id, members, ch.code.clone(), ch.max_capacity))
    }

    pub(super) async fn on_member_frame(
        &mut self,
        channel_id: Uuid,
        member_id: Uuid,
        env: Envelope,
    ) {
        // Any inbound frame counts as a heartbeat.
        if let Some(ch) = self.channels.get_mut(&channel_id) {
            if let Some(m) = ch.members.get_mut(&member_id) {
                m.last_seen = Instant::now();
            }
        }
        match env {
            Envelope::Leave => {
                self.remove_member(channel_id, member_id, SystemKind::Leave)
                    .await;
            }
            Envelope::Chat(mut msg) => {
                // The connection's member id is authoritative; text is
                // re-truncated server-side (clients can't be trusted).
                msg.member_id = member_id;
                msg.text = msg.text.chars().take(MAX_CHAT_TEXT).collect();
                if self.chat_rate_limited(channel_id, member_id) {
                    return;
                }
                if let Some(ch) = self.channels.get(&channel_id) {
                    broadcast(ch, &Envelope::Chat(msg));
                }
            }
            _ => {}
        }
    }

    /// Sliding-window rate limit: max CHAT_RATE_LIMIT msgs/sec per member.
    /// Returns true when the message should be dropped.
    fn chat_rate_limited(&mut self, channel_id: Uuid, member_id: Uuid) -> bool {
        let Some(ch) = self.channels.get_mut(&channel_id) else {
            return false;
        };
        let Some(m) = ch.members.get_mut(&member_id) else {
            return false;
        };
        let now = Instant::now();
        while m
            .chat_times
            .front()
            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1))
        {
            m.chat_times.pop_front();
        }
        if m.chat_times.len() >= CHAT_RATE_LIMIT {
            let _ = m.out.try_send(Envelope::System(SystemMessage {
                kind: SystemKind::Info,
                member: None,
                text: "slow down".into(),
                ts: now_ts(),
            }));
            return true;
        }
        m.chat_times.push_back(now);
        false
    }

    /// Remove a member; `kind` describes why (Leave vs Timeout).
    pub(super) async fn remove_member(
        &mut self,
        channel_id: Uuid,
        member_id: Uuid,
        kind: SystemKind,
    ) {
        let removed = self
            .channels
            .get_mut(&channel_id)
            .and_then(|ch| ch.members.remove(&member_id).map(|m| (m.info.clone(), m)));
        let Some((info, member)) = removed else {
            return;
        };
        member.reader.abort();
        drop(member.out);
        let verb = match kind {
            SystemKind::Timeout => "timed out",
            _ => "left",
        };
        let sys = SystemMessage {
            kind,
            member: Some(info.clone()),
            text: format!("{} {}", info.nickname, verb),
            ts: now_ts(),
        };
        let mut destroy = false;
        if let Some(ch) = self.channels.get(&channel_id) {
            broadcast(ch, &Envelope::System(sys));
            destroy = channel::should_destroy(ch.ever_established, ch.members.len());
        }
        if destroy {
            self.destroy_channel(channel_id);
        }
        // Always refresh: on destroy this stops announcements and removes the
        // registry file immediately rather than waiting for the next sweep.
        self.push_announcements().await;
    }

    /// Destroy a channel completely: abort accept task + member readers, drop
    /// state. Announcements stop because the channel leaves the map.
    pub(super) fn destroy_channel(&mut self, channel_id: Uuid) {
        if let Some(ch) = self.channels.remove(&channel_id) {
            info!(code = %ch.code, "channel destroyed (zero members)");
            ch.accept_task.abort();
            for (_, m) in ch.members {
                m.reader.abort();
            }
            // Drop the cached announcement so joiners can't resolve the dead
            // endpoint, and fail pending joins for this code immediately.
            self.seen_announcements.remove(&ch.code_hash);
            let mut i = 0;
            while i < self.pending_joins.len() {
                if self.pending_joins[i].code_hash == ch.code_hash {
                    let p = self.pending_joins.remove(i);
                    let _ = p
                        .reply
                        .send(Err(JoinError::Rejected(RejectReason::ChannelDestroyed)));
                } else {
                    i += 1;
                }
            }
            self.emit(NetEvent::ChannelDestroyed { code: ch.code });
        }
    }
}
