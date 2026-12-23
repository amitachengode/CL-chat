//! Host side of the actor: creating/listening channels, handshake
//! validation, member frame handling, rate limiting, and teardown.

use super::*;

/// Result of a successful handshake validation — everything the accept path
/// needs to admit the member and build the ack.
struct HandshakeValidation {
    member_id: Uuid,
    /// Roster including the joiner; the last entry carries the
    /// deduplicated display nickname.
    members: Vec<MemberInfo>,
    code: String,
    max_capacity: Option<u16>,
    is_echo: bool,
}

impl Actor {
    /// Create a channel. `custom_code` selects a user-chosen vanity code
    /// (validated + collision-checked); `None` generates a random one.
    /// `check_remote` controls whether LAN/registry announcements count as
    /// code collisions — orphan re-hosting passes `false` so the dead
    /// host's stale announcements don't block recovery.
    /// Returns `(code, tcp_port, max_capacity, channel_id)` or a user-facing
    /// error.
    pub(super) async fn create_channel(
        &mut self,
        max_capacity: Option<u16>,
        custom_code: Option<String>,
        check_remote: bool,
    ) -> Result<(String, u16, Option<u16>, Uuid), String> {
        // `Some(0)` is meaningless — treat it as unlimited.
        let max_capacity = max_capacity.filter(|n| *n > 0);
        let code = match custom_code {
            // `parse` (not `parse_custom`) so orphan re-hosting can reuse a
            // generated `RM-`/`P2-` code verbatim; it still rejects malformed
            // reserved-prefix input like "RM-FOO".
            Some(raw) => code::parse(&raw)
                .map_err(|_| "invalid code — use 3–32 letters/digits/hyphens".to_string())?,
            None => code::generate(max_capacity),
        };
        // The Echo Chamber sentinel is reserved — rooms can't claim it.
        if code == ECHO_CODE {
            return Err("that code is reserved".to_string());
        }
        if self.code_in_use(&code, check_remote).await {
            return Err("that code is already in use on this network".to_string());
        }
        let (listener, bind_addr) = transport::bind_listener()
            .await
            .map_err(|e| format!("bind failed: {e}"))?;
        let port = bind_addr.port();
        let channel_id = Uuid::new_v4();
        let inbound_tx = self.inbound_tx.clone();
        let accept_task = tokio::spawn(tasks::accept_loop(listener, channel_id, inbound_tx));
        self.channels.insert(
            channel_id,
            Channel {
                id: channel_id,
                code_hash: code::hash(&code),
                code: code.clone(),
                max_capacity,
                is_echo: false,
                echo: None,
                tcp_port: port,
                accept_task,
                members: HashMap::new(),
                ever_established: false,
                created: Instant::now(),
                rate_max: CHAT_RATE_LIMIT,
                rate_window: Duration::from_secs(1),
            },
        );
        self.push_announcements().await;
        Ok((code, port, max_capacity, channel_id))
    }

    /// Whether `code` is already taken: by a channel we host, and — when
    /// `check_remote` — by a fresh LAN announcement or another clchat
    /// instance's registry file on this host. Only announcements whose
    /// embedded `ts` is fresh count, so a crashed host's lingering
    /// registry file can't block recovery while a *live* re-host can.
    async fn code_in_use(&self, code: &str, check_remote: bool) -> bool {
        if self.channels.values().any(|c| c.code == code) {
            return true;
        }
        if !check_remote {
            return false;
        }
        let hash = code::hash(code);
        if self
            .seen_announcements
            .get(&hash)
            .is_some_and(|(seen, ann)| {
                seen.elapsed() < ANNOUNCE_TTL
                    && now_ts().saturating_sub(ann.ts) <= ANNOUNCE_FRESH_SECS
            })
        {
            return true;
        }
        if let Some(dir) = &self.cfg.discovery.local_dir {
            return discovery::registry_has_code(dir, &hash).await;
        }
        false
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
            Ok(HandshakeValidation {
                member_id,
                members,
                code,
                max_capacity,
                is_echo,
            }) => {
                let (out_tx, out_rx) = mpsc::channel::<Envelope>(self.cfg.conn_queue);
                // The roster's last entry is our deduplicated display name.
                let display_nick = members
                    .last()
                    .map(|m| m.nickname.clone())
                    .unwrap_or_else(|| sanitize_nickname(&req.nickname));
                let info = MemberInfo {
                    id: member_id,
                    nickname: display_nick,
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
                    is_echo,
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
    ) -> Result<HandshakeValidation, RejectReason> {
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
        let base = sanitize_nickname(&req.nickname);
        // Duplicate names get a deterministic "-N" suffix instead of a
        // rejection — important for the open Echo Chamber lobby.
        let display =
            channel::unique_nickname(&base, ch.members.values().map(|m| m.info.nickname.as_str()));
        let mut members: Vec<MemberInfo> = ch.members.values().map(|m| m.info.clone()).collect();
        members.push(MemberInfo {
            id: member_id,
            nickname: display,
        });
        Ok(HandshakeValidation {
            member_id,
            members,
            code: ch.code.clone(),
            max_capacity: ch.max_capacity,
            is_echo: ch.is_echo,
        })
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
                // The connection's member id and roster nickname are
                // authoritative — clients can't be trusted to name
                // themselves (impersonation + uncapped-length defense).
                msg.member_id = member_id;
                msg.nickname = self
                    .channels
                    .get(&channel_id)
                    .and_then(|ch| ch.members.get(&member_id))
                    .map(|m| m.info.nickname.clone())
                    .unwrap_or_else(|| sanitize_nickname(&msg.nickname));
                msg.text = msg.text.chars().take(MAX_CHAT_TEXT).collect();
                if self.chat_rate_limited(channel_id, member_id) {
                    return;
                }
                if let Some(ch) = self.channels.get(&channel_id) {
                    broadcast(ch, &Envelope::Chat(msg));
                }
            }
            Envelope::SetNick { nickname } => {
                // Nick changes are member-originated broadcasts — same
                // flood budget as chat.
                if self.chat_rate_limited(channel_id, member_id) {
                    return;
                }
                let Some(ch) = self.channels.get_mut(&channel_id) else {
                    return;
                };
                let base = sanitize_nickname(&nickname);
                // Dedup against everyone *except* ourselves.
                let display = channel::unique_nickname(
                    &base,
                    ch.members
                        .values()
                        .filter(|o| o.info.id != member_id)
                        .map(|o| o.info.nickname.as_str()),
                );
                let Some(m) = ch.members.get_mut(&member_id) else {
                    return;
                };
                if display == m.info.nickname {
                    return; // no-op rename
                }
                m.info.nickname = display.clone();
                let sys = SystemMessage {
                    kind: SystemKind::Nick,
                    member: Some(MemberInfo {
                        id: member_id,
                        nickname: display.clone(),
                    }),
                    text: format!("{display} is the new name"),
                    ts: now_ts(),
                };
                broadcast(ch, &Envelope::System(sys));
            }
            _ => {}
        }
    }

    /// Sliding-window rate limit per channel policy (rooms: 10/s, echo: 5/2s).
    /// Returns true when the message should be dropped.
    fn chat_rate_limited(&mut self, channel_id: Uuid, member_id: Uuid) -> bool {
        let Some(ch) = self.channels.get_mut(&channel_id) else {
            return false;
        };
        let Some(m) = ch.members.get_mut(&member_id) else {
            return false;
        };
        let now = Instant::now();
        if channel::rate_limited(&mut m.chat_times, now, ch.rate_max, ch.rate_window) {
            let _ = m.out.try_send(Envelope::System(SystemMessage {
                kind: SystemKind::Info,
                member: None,
                text: "slow down".into(),
                ts: now_ts(),
            }));
            return true;
        }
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
