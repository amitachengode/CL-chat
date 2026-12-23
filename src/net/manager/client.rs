//! Client side of the actor: joining channels (via discovery or direct),
//! sending chat, leaving, and handling our own connection's frames.

use super::*;

impl Actor {
    pub(super) fn join_by_code(&mut self, raw_code: &str) {
        if self.client.is_some() {
            self.emit(NetEvent::JoinFailed(JoinError::AlreadyInChannel));
            return;
        }
        let normalized = match code::parse(raw_code) {
            Ok(v) => v,
            Err(_) => {
                self.emit(NetEvent::JoinFailed(JoinError::InvalidCode));
                return;
            }
        };
        let hash = code::hash(&normalized);
        // A join for this code is already waiting on discovery — don't
        // stack a second one (would produce duplicate connect attempts).
        if self.pending_joins.iter().any(|p| p.code_hash == hash) {
            debug!(%normalized, "join already pending — ignoring duplicate");
            return;
        }
        // Fast path: fresh announcement already cached. The embedded ts must
        // be fresh too — a crashed host's registry file lingers for its TTL
        // but its ts is frozen, so it can't send joiners to a dead address.
        if let Some((seen, ann)) = self.seen_announcements.get(&hash) {
            if seen.elapsed() < ANNOUNCE_TTL
                && now_ts().saturating_sub(ann.ts) <= ANNOUNCE_FRESH_SECS
            {
                let req = transport::make_handshake_req(&normalized, &self.nickname);
                tasks::spawn_client_connect(
                    ann.addr,
                    req,
                    self.inbound_tx.clone(),
                    self.cfg.clone(),
                    self.client_gen,
                );
                return;
            }
        }
        let req = transport::make_handshake_req(&normalized, &self.nickname);
        let (reply, rx) = oneshot::channel();
        self.pending_joins.push(PendingJoin {
            code_hash: hash,
            created: Instant::now(),
            reply,
        });
        tasks::spawn_join_waiter(
            rx,
            req,
            self.inbound_tx.clone(),
            self.cfg.clone(),
            self.client_gen,
        );
    }

    pub(super) fn join_at(&mut self, raw_code: &str, addr: SocketAddr) {
        if self.client.is_some() {
            self.emit(NetEvent::JoinFailed(JoinError::AlreadyInChannel));
            return;
        }
        let normalized = match code::parse(raw_code) {
            Ok(v) => v,
            Err(_) => {
                self.emit(NetEvent::JoinFailed(JoinError::InvalidCode));
                return;
            }
        };
        let req = transport::make_handshake_req(&normalized, &self.nickname);
        tasks::spawn_client_connect(
            addr,
            req,
            self.inbound_tx.clone(),
            self.cfg.clone(),
            self.client_gen,
        );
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

    // -- orphan recovery ----------------------------------------------------

    /// Our connection dropped (or went silent). Echo Chambers have no stable
    /// host — re-probe and rejoin/create; rooms use orphan recovery.
    pub(super) fn client_lost(&mut self, client: ClientConn) {
        if client.is_echo {
            info!("echo connection lost — re-probing for a chamber");
            self.join_echo();
        } else {
            self.orphan_room(client);
        }
    }

    /// Our connection dropped unexpectedly. Rather than reporting
    /// `Disconnected` immediately, record the room and let [`Self::orphan_step`]
    /// try to rejoin it (another member may re-host) or re-host it ourselves.
    pub(super) fn orphan_room(&mut self, client: ClientConn) {
        let mut ids: Vec<Uuid> = client.members.iter().map(|m| m.id).collect();
        ids.sort();
        let Some(rank) = ids.iter().position(|id| *id == client.member_id) else {
            // We aren't even in the last roster — nothing to recover.
            self.emit(NetEvent::Disconnected);
            return;
        };
        info!(code = %client.code, rank, "connection lost — attempting room recovery");
        self.orphan = Some(OrphanedRoom {
            code: client.code,
            max_capacity: client.max_capacity,
            rank,
            lost_at: Instant::now(),
            next_attempt: Instant::now() + ORPHAN_BASE_DELAY + rank as u32 * ORPHAN_STAGGER,
            attempts: 0,
            auto_join: false,
        });
        self.emit(NetEvent::Reconnecting);
    }

    /// One recovery step, called from the periodic sweep. The lowest-ranked
    /// survivor re-hosts the room once its stagger delay elapses; everyone
    /// else (and retries) first looks for a fresh announcement of the code —
    /// which appears as soon as anyone re-hosts — and rejoins through the
    /// normal discovery path.
    pub(super) async fn orphan_step(&mut self) {
        let due = self
            .orphan
            .as_ref()
            .is_some_and(|o| Instant::now() >= o.next_attempt && !o.auto_join);
        if !due {
            return;
        }
        if self
            .orphan
            .as_ref()
            .is_some_and(|o| o.attempts >= ORPHAN_MAX_ATTEMPTS)
        {
            self.orphan = None;
            self.emit(NetEvent::Disconnected);
            return;
        }

        let (code, max_capacity, rank, lost_at) = {
            let o = self.orphan.as_ref().unwrap();
            (o.code.clone(), o.max_capacity, o.rank, o.lost_at)
        };
        let hash = code::hash(&code);
        // Only an announcement that is both recently *received* (after the
        // disconnect — the dead host's cache entries linger for ANNOUNCE_TTL)
        // and freshly *timestamped* proves a live re-host. The ts check
        // matters for crashes: a SIGKILLed host can't delete its registry
        // file, which keeps re-emitting a stale announcement for the full
        // registry TTL while its embedded `ts` stays frozen.
        let announced = self
            .seen_announcements
            .get(&hash)
            .is_some_and(|(seen, ann)| {
                seen.elapsed() < ANNOUNCE_TTL
                    && *seen > lost_at
                    && now_ts().saturating_sub(ann.ts) <= ANNOUNCE_FRESH_SECS
            });

        if announced {
            if std::env::var("CLCHAT_ORPHAN_DEBUG").is_ok() {
                eprintln!("orphan: fresh announcement -> join {code}");
            }
            // Someone (re)hosted the room — take the normal join path.
            if let Some(o) = self.orphan.as_mut() {
                o.auto_join = true;
                o.attempts += 1;
                o.next_attempt = Instant::now() + ORPHAN_RETRY;
            }
            self.cancel_pending_joins();
            self.join_by_code(&code);
            return;
        }

        // Non-zero ranks give rank 0 a head start to re-host — but only for
        // ORPHAN_FALLBACK_DELAY plus a per-rank stagger, so survivors don't
        // all fire re-host attempts in the same window. The dead host may
        // itself have held rank 0, in which case the lowest-ranked
        // *survivor* must re-host instead of waiting forever.
        let fallback = ORPHAN_FALLBACK_DELAY + rank.min(4) as u32 * ORPHAN_RETRY;
        if rank != 0 && lost_at.elapsed() < fallback {
            if let Some(o) = self.orphan.as_mut() {
                o.next_attempt = Instant::now() + ORPHAN_RETRY;
            }
            return;
        }

        // Re-host the room ourselves. Remote checks stay ON: the dead
        // host's announcements are excluded by ts-freshness anyway, while a
        // *live* re-host by another survivor correctly blocks a duplicate
        // channel with the same code (split-brain prevention).
        if std::env::var("CLCHAT_ORPHAN_DEBUG").is_ok() {
            eprintln!("orphan: re-hosting {code} (rank {rank})");
        }
        match self
            .create_channel(max_capacity, Some(code.clone()), true)
            .await
        {
            Ok((code, port, _cap, _id)) => {
                info!(%code, "re-hosted orphaned room");
                if std::env::var("CLCHAT_ORPHAN_DEBUG").is_ok() {
                    eprintln!("orphan: re-hosted on port {port}");
                }
                let req = transport::make_handshake_req(&code, &self.nickname);
                tasks::spawn_client_connect(
                    SocketAddr::from(([127, 0, 0, 1], port)),
                    req,
                    self.inbound_tx.clone(),
                    self.cfg.clone(),
                    self.client_gen,
                );
                // Keep `orphan` until the self-join handshake completes;
                // mark it as an auto-join so failures retry silently.
                if let Some(o) = self.orphan.as_mut() {
                    o.auto_join = true;
                    o.attempts += 1;
                    o.next_attempt = Instant::now() + ORPHAN_RETRY;
                }
            }
            Err(e) => {
                debug!("orphan re-host failed: {e}");
                if std::env::var("CLCHAT_ORPHAN_DEBUG").is_ok() {
                    eprintln!("orphan: re-host failed: {e}");
                }
                if let Some(o) = self.orphan.as_mut() {
                    o.attempts += 1;
                    o.next_attempt = Instant::now() + ORPHAN_RETRY;
                }
            }
        }
    }

    pub(super) async fn on_client_handshake(&mut self, result: ClientHsResult) {
        // Drop results from connect attempts that were superseded while in
        // flight (user joined/left/cancelled meanwhile). Without this a
        // slow handshake could resurrect a connection the user moved on
        // from — or kill the newer connection via cleanup_client.
        let gen = match &result {
            ClientHsResult::Accepted { gen, .. } | ClientHsResult::Failed { gen, .. } => *gen,
        };
        if gen != self.client_gen {
            debug!(
                gen,
                current = self.client_gen,
                "dropping superseded handshake result"
            );
            return;
        }
        match result {
            ClientHsResult::Accepted {
                gen: _,
                read,
                write,
                ack,
            } => {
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
                    code: ack.code.clone(),
                    max_capacity: ack.max_capacity,
                    is_echo: ack.is_echo,
                });
                // A successful (re)join ends orphan recovery and echo retries.
                self.orphan = None;
                self.echo_join_retries = 0;
                self.emit(NetEvent::Joined {
                    max_capacity: ack.max_capacity,
                    is_echo: ack.is_echo,
                    code: ack.code,
                    member_id: ack.member_id,
                    members: ack.members,
                });
            }
            ClientHsResult::Failed { error: e, .. } => {
                // Auto-initiated orphan joins fail silently — the orphan
                // scheduler retries; the user only sees Reconnecting.
                if self.orphan.as_ref().is_some_and(|o| o.auto_join) {
                    // Retry on the already-armed schedule; `attempts` was
                    // counted when the join was initiated.
                    if let Some(o) = self.orphan.as_mut() {
                        o.auto_join = false;
                    }
                } else if self.echo_join_retries > 0 {
                    // Echo join hit a stale beacon — re-probe; a dead
                    // chamber won't be fresh next window, so we create one.
                    self.echo_join_retries -= 1;
                    self.join_echo();
                } else {
                    self.emit(NetEvent::JoinFailed(e));
                }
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
