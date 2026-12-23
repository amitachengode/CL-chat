//! Discovery fan-out for the actor: caching heard announcements, resolving
//! pending joins, and publishing the hosted-channel announcement set over
//! both UDP broadcast and the same-host file registry.

use super::*;

impl Actor {
    pub(super) async fn handle_announcement(&mut self, ann: Announcement) {
        // Bound the cache against announcement floods.
        if self.seen_announcements.len() >= MAX_SEEN_ANNOUNCEMENTS {
            self.seen_announcements.clear();
        }
        self.seen_announcements
            .insert(ann.code_hash.clone(), (Instant::now(), ann.clone()));
        // Echo beacons also feed probe candidacy / split-brain handling.
        if ann.kind == AnnKind::Echo {
            self.handle_echo_announcement(ann.clone()).await;
        }
        // Stale announcements (dead host's lingering registry file — its
        // embedded ts froze at death) must not satisfy pending joins;
        // live hosts refresh ts every announce interval/sweep.
        let live = now_ts().saturating_sub(ann.ts) <= ANNOUNCE_FRESH_SECS;
        if live {
            let mut i = 0;
            while i < self.pending_joins.len() {
                if self.pending_joins[i].code_hash == ann.code_hash {
                    let p = self.pending_joins.remove(i);
                    let _ = p.reply.send(Ok(ann.addr));
                } else {
                    i += 1;
                }
            }
        }
    }

    /// Build the current announcement set and fan it out: UDP broadcast via
    /// the discovery task, plus same-host JSON files in the local registry.
    pub(super) async fn push_announcements(&self) {
        let list: Vec<Announcement> = self
            .channels
            .values()
            .map(|ch| Announcement {
                channel_id: ch.id,
                code_hash: ch.code_hash.clone(),
                max_capacity: ch.max_capacity,
                addr: SocketAddr::new(self.announce_ip, ch.tcp_port),
                member_count: ch.members.len() as u32,
                ts: now_ts(),
                kind: if ch.is_echo {
                    AnnKind::Echo
                } else {
                    AnnKind::Room
                },
                echo: ch.echo,
            })
            .collect();
        let _ = self.disc_update_tx.try_send(list.clone());
        if let Some(dir) = &self.cfg.discovery.local_dir {
            // Registry entries are only read locally, so loopback is correct
            // and works even when the LAN IP is unreachable from this host.
            let local: Vec<Announcement> = list
                .iter()
                .map(|a| Announcement {
                    addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), a.addr.port()),
                    ..a.clone()
                })
                .collect();
            discovery::sync_local_registry(dir, self.instance_id, &local).await;
        }
    }
}
