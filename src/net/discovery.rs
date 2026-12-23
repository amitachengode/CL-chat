//! LAN discovery: UDP broadcast announcements plus a same-host file registry.
//!
//! Each active channel periodically announces itself; joiners listen for an
//! announcement whose `code_hash` matches the code they typed. No manual IP
//! entry is required. The raw connection code is never broadcast — only its
//! hash.
//!
//! Two transports feed the same announcement stream:
//! - **UDP** to `announce_to` (broadcast in production) for real LANs.
//! - **Local registry**: announcement JSON files in a shared directory, so
//!   multiple clchat instances on the *same machine* discover each other even
//!   when broadcast/multicast is filtered (AP isolation, firewalls, sandboxed
//!   networks). Files carry a timestamp and are ignored/removed when stale.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::fs;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{self, MissedTickBehavior};
use tracing::{debug, warn};
use uuid::Uuid;

/// UDP port used for discovery announcements in production.
pub const DISCOVERY_PORT: u16 = 47820;

/// How stale a registry file may be before it is ignored and deleted.
const REGISTRY_TTL_SECS: u64 = 15;
/// Max age of an announcement's embedded `ts` for it to count as coming
/// from a live host. Live hosts rewrite announcements every sweep (~0.5s)
/// / UDP interval (~1.5s); a dead host's `ts` freezes at death, so files
/// and beacons older than this are stale even while still inside
/// [`REGISTRY_TTL_SECS`]. Shared with the manager's freshness checks.
pub const ANNOUNCE_FRESH_SECS: u64 = 5;
/// How often the registry directory is scanned.
const REGISTRY_SCAN: Duration = Duration::from_millis(500);

/// How discovery sockets are bound and where announcements are sent.
///
/// In production: bind `0.0.0.0:47820`, announce to `255.255.255.255:47820`.
/// Tests can point `announce_to` at a unicast loopback address to stay
/// deterministic.
#[derive(Debug, Clone)]
pub struct DiscoveryConfig {
    /// Local address/port the discovery socket binds (receives announcements).
    pub bind_addr: SocketAddr,
    /// Where announcements are sent (broadcast in production, unicast in tests).
    pub announce_to: SocketAddr,
    /// How often local announcements are (re)sent.
    pub announce_interval: Duration,
    /// Directory for same-host announcement files. `None` disables the
    /// local registry.
    pub local_dir: Option<PathBuf>,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::from(([0, 0, 0, 0], DISCOVERY_PORT)),
            announce_to: SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT)),
            announce_interval: Duration::from_millis(1500),
            local_dir: Some(default_local_dir()),
        }
    }
}

/// Default per-user registry directory, cross-platform:
/// `$CLCHAT_DISCOVERY_DIR` override → `$XDG_RUNTIME_DIR/clchat` (Linux tmpfs)
/// → `%LOCALAPPDATA%\clchat` (Windows) → `~/.clchat` (macOS, *BSD) →
/// `temp_dir()/clchat` as a last resort.
pub fn default_local_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CLCHAT_DISCOVERY_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        return PathBuf::from(rt).join("clchat");
    }
    // Only set on Windows — per-user roaming-safe app data.
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("clchat");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".clchat");
    }
    std::env::temp_dir().join("clchat")
}

/// Kind of channel an announcement describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AnnKind {
    /// Ordinary room (generated or custom code).
    #[default]
    Room,
    /// LAN-wide Echo Chamber lobby — no code, deterministic tie-break.
    Echo,
}

/// Tie-breaker identity for Echo Chamber beacons: the chamber with the
/// lexicographically smaller `(created_at_ms, node_id)` wins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EchoMeta {
    /// Milliseconds since epoch when the chamber was created.
    pub created_at_ms: u64,
    /// Id of the hosting clchat instance.
    pub node_id: Uuid,
}

impl EchoMeta {
    /// True when `self` beats `other` in the split-brain tie-break.
    pub fn wins_over(&self, other: &EchoMeta) -> bool {
        (self.created_at_ms, self.node_id) < (other.created_at_ms, other.node_id)
    }
}

/// A single channel announcement heard on the LAN (or local registry).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Announcement {
    pub channel_id: Uuid,
    /// Hash of the connection code — the raw code is never broadcast.
    pub code_hash: String,
    /// Participant limit chosen at creation; `None` = unlimited.
    pub max_capacity: Option<u16>,
    /// TCP endpoint (`ip:port`) joiners should connect to.
    pub addr: SocketAddr,
    pub member_count: u32,
    /// Unix seconds when the announcing host sent this.
    pub ts: u64,
    /// Room vs Echo Chamber.
    #[serde(default)]
    pub kind: AnnKind,
    /// Present only on Echo Chamber beacons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo: Option<EchoMeta>,
}

/// Broadcast probe asking Echo Chamber hosts to re-announce themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EchoProbe {
    pub node_id: Uuid,
}

/// Inbound discovery traffic delivered to the actor.
#[derive(Debug)]
pub enum DiscoveryEvent {
    /// A channel announcement (room or echo beacon).
    Announce(Announcement),
    /// An Echo Chamber probe from another instance (`from` = sender addr).
    EchoProbe { node_id: Uuid, from: SocketAddr },
}

/// Handle to the discovery task.
pub struct Discovery {
    /// Send the current set of locally-hosted channel announcements.
    /// The task re-broadcasts them every `announce_interval`.
    pub update_tx: mpsc::Sender<Vec<Announcement>>,
    /// Trigger an Echo Chamber probe broadcast.
    pub probe_tx: mpsc::Sender<EchoProbe>,
    /// Stream of announcements and probes heard from other hosts.
    pub events: mpsc::Receiver<DiscoveryEvent>,
}

/// Spawn the discovery task (UDP socket + optional local registry scanner).
pub async fn spawn(config: DiscoveryConfig) -> std::io::Result<Discovery> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::DGRAM,
        Some(socket2::Protocol::UDP),
    )?;
    socket.set_broadcast(true)?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.bind(&config.bind_addr.into())?;
    socket.set_nonblocking(true)?;
    let udp = UdpSocket::from_std(socket.into())?;

    let (update_tx, mut update_rx) = mpsc::channel::<Vec<Announcement>>(16);
    let (probe_tx, mut probe_rx) = mpsc::channel::<EchoProbe>(8);
    let (event_tx, event_rx) = mpsc::channel::<DiscoveryEvent>(256);

    // Local registry scanner: reads announcement files written by other
    // clchat instances on this machine.
    if let Some(dir) = config.local_dir.clone() {
        let tx = event_tx.clone();
        tokio::spawn(async move {
            registry_scan_loop(dir, tx).await;
        });
    }

    tokio::spawn(async move {
        let mut announcements: Vec<Announcement> = Vec::new();
        let mut buf = vec![0u8; 2048];
        let mut tick = time::interval(config.announce_interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                Some(list) = update_rx.recv() => {
                    announcements = list;
                }
                Some(probe) = probe_rx.recv() => {
                    // Broadcast the probe; hosts answer via the actor (the
                    // actor owns the beacon content and re-announces).
                    if let Ok(payload) = serde_json::to_vec(&probe) {
                        let _ = udp.send_to(&payload, config.announce_to).await;
                    }
                }
                res = udp.recv_from(&mut buf) => {
                    match res {
                        Ok((len, from)) => {
                            let payload = &buf[..len];
                            if let Ok(ann) = serde_json::from_slice::<Announcement>(payload) {
                                debug!(channel = %ann.channel_id, "discovery: udp announcement");
                                let _ = event_tx.try_send(DiscoveryEvent::Announce(ann));
                            } else if let Ok(probe) = serde_json::from_slice::<EchoProbe>(payload) {
                                debug!("discovery: echo probe");
                                // Reply unicast with our echo beacon, if any.
                                if let Some(echo_ann) = announcements
                                    .iter()
                                    .find(|a| a.kind == AnnKind::Echo)
                                {
                                    if let Ok(payload) = serde_json::to_vec(echo_ann) {
                                        let _ = udp.send_to(&payload, from).await;
                                    }
                                }
                                let _ = event_tx.try_send(DiscoveryEvent::EchoProbe {
                                    node_id: probe.node_id,
                                    from,
                                });
                            } else {
                                debug!("discovery: bad announcement");
                            }
                        }
                        Err(e) => warn!("discovery: recv error: {e}"),
                    }
                }
                _ = tick.tick() => {
                    // Exit when the actor is gone (all update senders dropped).
                    if update_rx.is_closed() {
                        break;
                    }
                    for ann in &announcements {
                        let payload = match serde_json::to_vec(ann) {
                            Ok(p) => p,
                            Err(e) => {
                                warn!("discovery: encode announcement: {e}");
                                continue;
                            }
                        };
                        if let Err(e) = udp.send_to(&payload, config.announce_to).await {
                            debug!("discovery: announce send failed: {e}");
                        }
                    }
                }
            }
        }
    });

    Ok(Discovery {
        update_tx,
        probe_tx,
        events: event_rx,
    })
}

// ---------------------------------------------------------------------------
// Local file registry (same-host discovery)
// ---------------------------------------------------------------------------

/// Periodically scan `dir` for `*.json` announcement files and forward fresh
/// ones into the event stream. Stale files are deleted.
async fn registry_scan_loop(dir: PathBuf, event_tx: mpsc::Sender<DiscoveryEvent>) {
    if fs::create_dir_all(&dir).await.is_err() {
        warn!("discovery: cannot create registry dir {dir:?}");
        return;
    }
    let mut tick = time::interval(REGISTRY_SCAN);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        // Fresh timestamp per pass — a frozen `now` would make every file
        // look eternally new/old and break staleness handling.
        let now = now_ts();
        let mut entries = match fs::read_dir(&dir).await {
            Ok(e) => e,
            Err(_) => continue,
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let meta = match entry.metadata().await {
                Ok(m) => m,
                Err(_) => continue,
            };
            let age = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| now.saturating_sub(d.as_secs()))
                .unwrap_or(u64::MAX);
            if age > REGISTRY_TTL_SECS {
                let _ = fs::remove_file(&path).await;
                continue;
            }
            // Announcements are small JSON; skip anything implausibly large
            // rather than pulling it into memory.
            if meta.len() > 64 * 1024 {
                continue;
            }
            let Ok(bytes) = fs::read(&path).await else {
                continue;
            };
            match serde_json::from_slice::<Announcement>(&bytes) {
                Ok(ann) if now.saturating_sub(ann.ts) <= REGISTRY_TTL_SECS => {
                    let _ = event_tx.try_send(DiscoveryEvent::Announce(ann));
                }
                _ => {
                    let _ = fs::remove_file(&path).await;
                }
            }
        }
        if event_tx.is_closed() {
            break;
        }
    }
}

/// Check whether any *fresh* registry file in `dir` announces `code_hash`.
/// Used to reject custom codes that would collide with another clchat
/// instance on the same host. Best-effort: unreadable files are ignored.
pub async fn registry_has_code(dir: &std::path::Path, code_hash: &str) -> bool {
    let Ok(mut entries) = fs::read_dir(dir).await else {
        return false;
    };
    let now = now_ts();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path).await else {
            continue;
        };
        if let Ok(ann) = serde_json::from_slice::<Announcement>(&bytes) {
            if ann.code_hash == code_hash && now.saturating_sub(ann.ts) <= ANNOUNCE_FRESH_SECS {
                return true;
            }
        }
    }
    false
}

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Sync the local registry with the current channel set: write/refresh one
/// JSON file per channel and delete files for channels that are gone.
/// Files are named `{owner}-{channel_id}.json` and only files owned by
/// `owner` are managed, so concurrent clchat instances sharing the directory
/// never delete each other's announcements.
pub async fn sync_local_registry(
    dir: &std::path::Path,
    owner: Uuid,
    announcements: &[Announcement],
) {
    if fs::create_dir_all(dir).await.is_err() {
        return;
    }
    let prefix = format!("{owner}-");
    let live: std::collections::HashSet<String> = announcements
        .iter()
        .map(|a| format!("{prefix}{}", a.channel_id))
        .collect();

    // Remove stale files this instance previously wrote (destroyed channels,
    // crashed runs of the same instance id are impossible, but belt & braces).
    if let Ok(mut entries) = fs::read_dir(dir).await {
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_string();
            if stem.starts_with(&prefix) && !live.contains(&stem) {
                let _ = fs::remove_file(&path).await;
            }
        }
    }

    for ann in announcements {
        let path = dir.join(format!("{prefix}{}.json", ann.channel_id));
        if let Ok(payload) = serde_json::to_vec(ann) {
            // Write-then-rename so scanners never see a partial file.
            let tmp = dir.join(format!(".{prefix}{}.tmp", ann.channel_id));
            if fs::write(&tmp, &payload).await.is_ok() {
                let _ = fs::rename(&tmp, &path).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_tie_break_is_deterministic() {
        let a = EchoMeta {
            created_at_ms: 1000,
            node_id: Uuid::from_u128(1),
        };
        let b = EchoMeta {
            created_at_ms: 1000,
            node_id: Uuid::from_u128(2),
        };
        let later = EchoMeta {
            created_at_ms: 2000,
            node_id: Uuid::from_u128(0),
        };
        // Older created_at_ms wins regardless of node_id.
        assert!(a.wins_over(&later));
        assert!(!later.wins_over(&a));
        // Equal timestamps: smaller node_id wins.
        assert!(a.wins_over(&b));
        assert!(!b.wins_over(&a));
        // Antisymmetry: exactly one side wins (never equal metas here).
        assert!(a.wins_over(&b) != b.wins_over(&a));
    }
}
