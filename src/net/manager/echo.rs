//! Echo Chamber: the code-less LAN lobby.
//!
//! `JoinEcho` broadcasts a short probe; hosts answer with their beacon.
//! After [`ECHO_PROBE_WINDOW`] we join the deterministic winner — smallest
//! `(created_at_ms, node_id)` — or create a chamber locally when the LAN is
//! silent. Two chambers that form simultaneously (split-brain) converge via
//! the same ordering: the loser destroys its listener and re-probes, which
//! lands it in the winner's chamber.

use super::*;

/// Milliseconds since epoch — coarse tie-break clock for echo beacons.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// A beacon is "live" only while its announcement timestamp is fresh —
/// dead hosts' registry files linger for the full registry TTL and must
/// not win candidacy or trigger migration.
fn echo_beacon_fresh(ann: &Announcement) -> bool {
    ann.ts.saturating_add(ANNOUNCE_FRESH_SECS) >= now_ts()
}

impl Actor {
    /// `JoinEcho`: probe the LAN for a live Echo Chamber beacon, then join
    /// the deterministic winner or create a chamber locally.
    pub(super) fn join_echo(&mut self) {
        if self.client.is_some() {
            self.emit(NetEvent::JoinFailed(JoinError::AlreadyInChannel));
            return;
        }
        if self.echo_probe.is_some() {
            return; // a probe is already in flight
        }
        self.emit(NetEvent::Notice("searching for echo chamber…".into()));
        let node_id = self.instance_id;
        if self.disc_probe_tx.try_send(EchoProbe { node_id }).is_err() {
            debug!("echo probe dropped — discovery queue full");
        }
        self.echo_probe = Some(EchoProbeState {
            deadline: Instant::now() + ECHO_PROBE_WINDOW,
            candidates: Vec::new(),
        });
    }

    /// Probe window elapsed: join the winning beacon, or create + beacon a
    /// new Echo Chamber when nothing answered.
    pub(super) async fn resolve_echo_probe(&mut self) {
        let Some(probe) = self.echo_probe.take() else {
            return;
        };
        // Deterministic winner: smallest (created_at_ms, node_id).
        let winner = probe
            .candidates
            .iter()
            .min_by(|a, b| (a.1.created_at_ms, a.1.node_id).cmp(&(b.1.created_at_ms, b.1.node_id)))
            .map(|(addr, _, _)| *addr);
        match winner {
            Some(addr) => {
                info!(%addr, "echo probe resolved — joining existing chamber");
                // If the beacon was stale the connect fails; retry the probe
                // a couple of times before surfacing an error.
                self.echo_join_retries = 2;
                self.join_at(ECHO_CODE, addr);
            }
            None => {
                info!("no echo beacon heard — creating chamber");
                self.echo_join_retries = 0;
                match self.create_echo_channel().await {
                    Ok(port) => {
                        self.emit(NetEvent::ChannelCreated {
                            code: ECHO_CODE.to_string(),
                            max_capacity: None,
                            is_echo: true,
                            addr: SocketAddr::from(([0, 0, 0, 0], port)),
                        });
                        // Connect to ourselves so hosting counts as membership.
                        let req = transport::make_handshake_req(ECHO_CODE, &self.nickname);
                        tasks::spawn_client_connect(
                            SocketAddr::from(([127, 0, 0, 1], port)),
                            req,
                            self.inbound_tx.clone(),
                            self.cfg.clone(),
                            self.client_gen,
                        );
                    }
                    Err(e) => {
                        warn!("echo channel create failed: {e}");
                        self.emit(NetEvent::CreateFailed(e));
                    }
                }
            }
        }
    }

    /// Handle an Echo Chamber beacon. While probing it feeds candidacy;
    /// otherwise it drives the split-brain tie-break against a chamber we
    /// host ourselves.
    pub(super) async fn handle_echo_announcement(&mut self, ann: Announcement) {
        let Some(meta) = ann.echo else {
            return;
        };
        if !echo_beacon_fresh(&ann) {
            return;
        }
        if let Some(probe) = &mut self.echo_probe {
            if !probe
                .candidates
                .iter()
                .any(|(_, _, id)| *id == ann.channel_id)
            {
                probe.candidates.push((ann.addr, meta, ann.channel_id));
            }
            return;
        }
        // Split-brain: we host an echo chamber and a *foreign* beacon
        // arrived. Same channel / same node means it's our own echo.
        let ours = self
            .channels
            .iter()
            .find(|(_, c)| c.is_echo)
            .map(|(id, c)| (*id, c.echo.unwrap_or(meta)));
        let Some((our_id, our_meta)) = ours else {
            return;
        };
        if ann.channel_id == our_id || meta.node_id == self.instance_id {
            return;
        }
        if meta.wins_over(&our_meta) {
            info!("echo tie-break: foreign beacon wins — migrating to winner");
            self.emit(NetEvent::Notice(
                "another echo chamber found — moving".into(),
            ));
            self.destroy_channel(our_id);
            // Stop beaconing immediately rather than waiting for a sweep.
            self.push_announcements().await;
        }
    }

    /// Create + host an Echo Chamber: fixed sentinel code, unlimited
    /// capacity, echo rate limit, beacon metadata for tie-breaks.
    async fn create_echo_channel(&mut self) -> Result<u16, String> {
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
                code_hash: code::hash(ECHO_CODE),
                code: ECHO_CODE.to_string(),
                max_capacity: None,
                is_echo: true,
                echo: Some(EchoMeta {
                    created_at_ms: now_ms(),
                    node_id: self.instance_id,
                }),
                tcp_port: port,
                accept_task,
                members: HashMap::new(),
                ever_established: false,
                created: Instant::now(),
                rate_max: ECHO_RATE_MAX,
                rate_window: ECHO_RATE_WINDOW,
            },
        );
        self.push_announcements().await;
        Ok(port)
    }
}
