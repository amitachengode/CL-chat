//! Network actor: owns all channels, TCP connections, discovery, heartbeats,
//! and teardown. The TUI never performs network I/O — it only exchanges
//! [`NetCommand`] / [`NetEvent`] over bounded mpsc channels.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time;
use tracing::{debug, info, warn};
use uuid::Uuid;

use super::channel;
use super::code;
use super::discovery::{
    self, AnnKind, Announcement, DiscoveryConfig, DiscoveryEvent, EchoMeta, EchoProbe,
    ANNOUNCE_FRESH_SECS,
};
use super::protocol::{
    self, ChatMessage, Envelope, HandshakeAck, HandshakeReject, HandshakeReq, Heartbeat,
    MemberInfo, RejectReason, SystemKind, SystemMessage,
};
use super::transport;

mod announce;
mod client;
mod echo;
mod host;
mod tasks;

/// Timing/queue configuration for the network actor.
#[derive(Debug, Clone)]
pub struct NetConfig {
    pub discovery: DiscoveryConfig,
    /// Interval between heartbeat frames sent to every connection.
    pub heartbeat_interval: Duration,
    /// A member/connection silent for this long is evicted (grace period).
    pub member_timeout: Duration,
    /// How often the actor sweeps for timeouts, dead channels, and refreshes
    /// discovery announcements.
    pub sweep_interval: Duration,
    /// How long `JoinChannel` waits for a matching LAN announcement.
    pub join_wait: Duration,
    /// TCP connect timeout.
    pub connect_timeout: Duration,
    /// Timeout for handshake read/write.
    pub io_timeout: Duration,
    /// Bound for per-connection outbound queues.
    pub conn_queue: usize,
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            discovery: DiscoveryConfig::default(),
            heartbeat_interval: Duration::from_secs(5),
            member_timeout: Duration::from_secs(15),
            sweep_interval: Duration::from_millis(500),
            join_wait: Duration::from_secs(5),
            connect_timeout: Duration::from_secs(5),
            io_timeout: Duration::from_secs(10),
            conn_queue: 256,
        }
    }
}

/// Commands from the app into the network actor.
#[derive(Debug)]
pub enum NetCommand {
    /// Create and host a new room, then connect to it locally.
    /// `max_capacity`: `None` = unlimited, `Some(n)` = capped at `n` members.
    /// `custom_code`: `Some` = user-chosen vanity code, `None` = generated.
    CreateChannel {
        max_capacity: Option<u16>,
        nickname: String,
        custom_code: Option<String>,
    },
    /// Resolve `code` via LAN discovery and join it.
    JoinChannel { code: String, nickname: String },
    /// Join the LAN-wide Echo Chamber: probe for a live beacon, join the
    /// deterministic winner, or create+beacon a new chamber locally.
    JoinEcho { nickname: String },
    /// Join `code` at a known address, bypassing discovery (tests/admin).
    JoinDirect {
        code: String,
        nickname: String,
        addr: SocketAddr,
    },
    /// Send a chat message on the active connection.
    SendChat { text: String },
    /// Update the nickname used in future chat messages.
    SetNickname { nickname: String },
    /// Leave the active channel cleanly.
    LeaveChannel,
    /// Cancel any join still waiting on LAN discovery.
    CancelJoin,
    /// Shut the actor down.
    Shutdown,
}

/// Why a join attempt failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinError {
    /// Code failed to parse/normalize.
    InvalidCode,
    /// No LAN announcement matched the code in time.
    NotFound,
    /// Host rejected the handshake.
    Rejected(RejectReason),
    /// Already connected to a channel.
    AlreadyInChannel,
    /// A newer join/create/leave superseded this pending join.
    Superseded,
    /// Transport/protocol failure.
    Io(String),
}

/// Events from the network actor to the app.
#[derive(Debug)]
pub enum NetEvent {
    /// A hosted channel's listener is up (self-join still in flight).
    ChannelCreated {
        code: String,
        max_capacity: Option<u16>,
        is_echo: bool,
        addr: SocketAddr,
    },
    /// Our client connection completed the handshake.
    Joined {
        max_capacity: Option<u16>,
        is_echo: bool,
        code: String,
        member_id: Uuid,
        members: Vec<MemberInfo>,
    },
    /// A join attempt failed.
    JoinFailed(JoinError),
    /// Channel creation failed (bad custom code, code in use, bind error).
    CreateFailed(String),
    /// Our connection dropped unexpectedly; the actor is attempting to
    /// rejoin (or re-host) the room automatically.
    Reconnecting,
    /// A chat message arrived.
    Chat {
        member_id: Uuid,
        nickname: String,
        text: String,
        ts: u64,
    },
    /// A system notice arrived (peer join/leave/timeout).
    System {
        kind: SystemKind,
        member: Option<MemberInfo>,
        text: String,
    },
    /// The member roster changed.
    MembersChanged { members: Vec<MemberInfo> },
    /// Our connection was lost (remote close or heartbeat timeout).
    Disconnected,
    /// A hosted channel was destroyed (zero members).
    ChannelDestroyed { code: String },
    /// Transient status notice for the UI.
    Notice(String),
}

/// Endpoint handles for talking to the network actor.
pub struct NetEndpoints {
    pub commands: mpsc::Sender<NetCommand>,
    pub events: mpsc::Receiver<NetEvent>,
}

impl NetEndpoints {
    /// Spawn the actor with `config`.
    pub async fn spawn(config: NetConfig) -> std::io::Result<Self> {
        let discovery_handle = discovery::spawn(config.discovery.clone()).await?;
        let (cmd_tx, cmd_rx) = mpsc::channel::<NetCommand>(64);
        let (evt_tx, evt_rx) = mpsc::channel::<NetEvent>(256);
        let (inbound_tx, inbound_rx) = mpsc::channel::<Inbound>(512);
        let announce_ip = outbound_ip(config.discovery.announce_to);
        let actor = Actor::new(
            config,
            cmd_rx,
            evt_tx,
            inbound_tx,
            inbound_rx,
            discovery_handle.update_tx,
            discovery_handle.probe_tx,
            discovery_handle.events,
            announce_ip,
        );
        tokio::spawn(actor.run());
        Ok(Self {
            commands: cmd_tx,
            events: evt_rx,
        })
    }
}

/// Best-effort detection of the primary outbound IPv4 for announcements.
/// UDP `connect` performs no traffic — it only does a route lookup.
fn outbound_ip(target: SocketAddr) -> IpAddr {
    let candidates = [
        target,
        SocketAddr::from(([8, 8, 8, 8], 53)),
        SocketAddr::from(([1, 1, 1, 1], 53)),
    ];
    for addr in candidates {
        if let Ok(s) = std::net::UdpSocket::bind("0.0.0.0:0") {
            if s.connect(addr).is_ok() {
                if let Ok(local) = s.local_addr() {
                    let ip = local.ip();
                    if !ip.is_unspecified() {
                        return ip;
                    }
                }
            }
        }
    }
    IpAddr::V4(Ipv4Addr::UNSPECIFIED)
}

// ---------------------------------------------------------------------------
// Internal plumbing
// ---------------------------------------------------------------------------

/// A live hosted channel. The TCP listener itself lives inside the accept
/// task; aborting that task closes the port.
struct Channel {
    id: Uuid,
    /// Immutable connection code (normalized). Never mutated after creation.
    /// Echo Chambers use the fixed sentinel [`ECHO_CODE`].
    code: String,
    code_hash: String,
    /// Participant limit chosen at creation; `None` = unlimited.
    max_capacity: Option<u16>,
    /// True for the LAN-wide Echo Chamber lobby.
    is_echo: bool,
    /// Echo tie-breaker identity (created_at_ms + node_id), `Some` iff
    /// `is_echo`.
    echo: Option<EchoMeta>,
    /// TCP listen port (bound on 0.0.0.0).
    tcp_port: u16,
    accept_task: JoinHandle<()>,
    members: HashMap<Uuid, Member>,
    /// Becomes true on first member join; gates zero-member destruction.
    ever_established: bool,
    /// When the channel was created — never-established channels are
    /// destroyed after a grace period so a failed self-join can't leak a
    /// listener + announcements forever.
    created: Instant,
    /// Chat rate limit: max `rate_max` messages per `rate_window` per member.
    rate_max: usize,
    rate_window: Duration,
}

struct Member {
    info: MemberInfo,
    out: mpsc::Sender<Envelope>,
    last_seen: Instant,
    reader: JoinHandle<()>,
    /// Timestamps of recent chat messages for rate limiting.
    chat_times: VecDeque<Instant>,
}

/// Our outbound client connection to a channel (used for both hosted-self and
/// remote joins — one TCP conn = one membership).
struct ClientConn {
    out: mpsc::Sender<Envelope>,
    member_id: Uuid,
    members: Vec<MemberInfo>,
    last_recv: Instant,
    reader: JoinHandle<()>,
    /// Room code + capacity from the handshake ack — needed to rejoin or
    /// re-host if this connection drops unexpectedly.
    code: String,
    max_capacity: Option<u16>,
    /// True for the Echo Chamber — recovery re-probes instead of using the
    /// orphaned-room rehost path (echo has no stable code/host).
    is_echo: bool,
}

/// A room we were disconnected from unexpectedly. The actor tries to rejoin
/// it (someone else re-hosted) or re-host it ourselves (lowest-ranked
/// survivor), so the room survives the original host's process exiting.
struct OrphanedRoom {
    code: String,
    max_capacity: Option<u16>,
    /// Position of ourselves in the last seen roster (sorted by member id).
    /// Only rank 0 re-hosts the room; higher ranks wait and rejoin.
    rank: usize,
    /// When the connection dropped — announcements seen *after* this moment
    /// come from a live re-host, not the dead host's stale cache entry.
    lost_at: Instant,
    /// When the next recovery attempt is due. Rank-staggered at creation:
    /// the lowest-ranked survivor re-hosts first, others rejoin after.
    next_attempt: Instant,
    /// Recovery attempts made so far.
    attempts: u32,
    /// True while an auto-initiated join is in flight (its failure should
    /// be retried silently, not surfaced as `JoinFailed`).
    auto_join: bool,
}

/// A server-side TCP connection that has been accepted but not yet
/// handshaken. `handle` aborts the per-connection task on teardown.
struct PendingConn {
    handle: JoinHandle<()>,
    created: Instant,
}

/// A join waiting for a matching LAN announcement.
struct PendingJoin {
    code_hash: String,
    created: Instant,
    reply: oneshot::Sender<Result<SocketAddr, JoinError>>,
}

/// Echo Chamber probe in progress. Beacons heard during the window are
/// collected as candidates; at the deadline we join the deterministic
/// winner or create a chamber locally.
struct EchoProbeState {
    deadline: Instant,
    /// Beacon candidates: (channel endpoint, tie-break meta).
    candidates: Vec<(SocketAddr, EchoMeta, Uuid)>,
}

/// Messages produced by connection/discovery tasks for the actor.
enum Inbound {
    /// A listener accepted a TCP connection.
    Accepted { channel_id: Uuid, stream: TcpStream },
    /// Per-connection task needs a handshake decision. Owns the write half
    /// until the actor responds; carries a oneshot for the member id.
    HandshakeReq {
        token: Uuid,
        channel_id: Uuid,
        write: OwnedWriteHalf,
        req: HandshakeReq,
        decision: oneshot::Sender<Result<Uuid, RejectReason>>,
    },
    /// Per-connection task exited before completing a handshake.
    HandshakeAbort { token: Uuid },
    /// A frame from an established server-side member.
    Frame {
        channel_id: Uuid,
        member_id: Uuid,
        env: Envelope,
    },
    /// A server-side member connection closed.
    MemberClosed { channel_id: Uuid, member_id: Uuid },
    /// Client-side handshake completed (accepted, rejected, or failed).
    ClientHandshake(ClientHsResult),
    /// A frame from our client connection.
    ClientFrame(Envelope),
    /// Our client connection closed.
    ClientClosed,
}

enum ClientHsResult {
    Accepted {
        /// Generation of the connect attempt — stale results are dropped.
        gen: u64,
        read: OwnedReadHalf,
        write: OwnedWriteHalf,
        ack: HandshakeAck,
    },
    Failed {
        gen: u64,
        error: JoinError,
    },
}

struct Actor {
    cfg: NetConfig,
    cmd_rx: mpsc::Receiver<NetCommand>,
    evt_tx: mpsc::Sender<NetEvent>,
    inbound_tx: mpsc::Sender<Inbound>,
    inbound_rx: mpsc::Receiver<Inbound>,
    disc_update_tx: mpsc::Sender<Vec<Announcement>>,
    disc_probe_tx: mpsc::Sender<EchoProbe>,
    disc_rx: mpsc::Receiver<DiscoveryEvent>,
    announce_ip: IpAddr,
    nickname: String,
    /// Unique per actor instance; prefixes local-registry files so one
    /// instance never deletes another's announcements.
    instance_id: Uuid,
    channels: HashMap<Uuid, Channel>,
    pending_conns: HashMap<Uuid, PendingConn>,
    pending_joins: Vec<PendingJoin>,
    /// code_hash -> (last seen, announcement)
    seen_announcements: HashMap<String, (Instant, Announcement)>,
    client: Option<ClientConn>,
    /// Room we lost unexpectedly and are trying to recover.
    orphan: Option<OrphanedRoom>,
    /// In-flight Echo Chamber probe: collecting beacons before deciding
    /// join-vs-create.
    echo_probe: Option<EchoProbeState>,
    /// Re-probe retries left after an echo join attempt fails (stale beacon
    /// pointed at a dead listener). Zero for non-echo joins.
    echo_join_retries: u8,
    /// Connect-attempt generation. Bumped whenever pending work is
    /// superseded (new join/create/leave/cancel) so handshake results from
    /// before the bump are dropped instead of resurrecting a connection
    /// the user already moved on from.
    client_gen: u64,
    last_beat: Instant,
}

const ANNOUNCE_TTL: Duration = Duration::from_secs(10);
const MAX_CHAT_TEXT: usize = 4096;
const MAX_NICKNAME: usize = 32;
const PENDING_CONN_TTL: Duration = Duration::from_secs(15);
const MAX_PENDING_CONNS: usize = 128;
const MAX_SEEN_ANNOUNCEMENTS: usize = 4096;
/// Echo Chambers use this fixed sentinel code — it never appears in the UI
/// and is only meaningful between clchat instances.
pub const ECHO_CODE: &str = "ECHO";
/// How long `JoinEcho` listens for beacons before creating a chamber.
const ECHO_PROBE_WINDOW: Duration = Duration::from_millis(1200);
/// Echo Chamber rate limit: 5 messages per 2 seconds per member.
const ECHO_RATE_MAX: usize = 5;
const ECHO_RATE_WINDOW: Duration = Duration::from_secs(2);
/// Max chat messages per member per second (sliding window) for rooms.
const CHAT_RATE_LIMIT: usize = 10;
/// Orphaned-room recovery: first attempt after ~0.8s + rank stagger, retries
/// every 2s, give up after ~60s.
const ORPHAN_BASE_DELAY: Duration = Duration::from_millis(800);
const ORPHAN_STAGGER: Duration = Duration::from_millis(1500);
const ORPHAN_RETRY: Duration = Duration::from_secs(2);
/// How long non-zero ranks wait for rank 0's re-host announcement before
/// re-hosting themselves (covers the dead host holding rank 0).
const ORPHAN_FALLBACK_DELAY: Duration = Duration::from_secs(5);
const ORPHAN_MAX_ATTEMPTS: u32 = 30;
/// A channel that never completed a handshake is destroyed after this long
/// (covers create-then-self-join failure without racing the join window).
const EMPTY_CHANNEL_GRACE: Duration = Duration::from_secs(10);

impl Actor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        cfg: NetConfig,
        cmd_rx: mpsc::Receiver<NetCommand>,
        evt_tx: mpsc::Sender<NetEvent>,
        inbound_tx: mpsc::Sender<Inbound>,
        inbound_rx: mpsc::Receiver<Inbound>,
        disc_update_tx: mpsc::Sender<Vec<Announcement>>,
        disc_probe_tx: mpsc::Sender<EchoProbe>,
        disc_rx: mpsc::Receiver<DiscoveryEvent>,
        announce_ip: IpAddr,
    ) -> Self {
        Self {
            cfg,
            cmd_rx,
            evt_tx,
            inbound_tx,
            inbound_rx,
            disc_update_tx,
            disc_probe_tx,
            disc_rx,
            announce_ip,
            nickname: String::new(),
            instance_id: Uuid::new_v4(),
            channels: HashMap::new(),
            pending_conns: HashMap::new(),
            pending_joins: Vec::new(),
            seen_announcements: HashMap::new(),
            client: None,
            orphan: None,
            echo_probe: None,
            echo_join_retries: 0,
            client_gen: 0,
            last_beat: Instant::now(),
        }
    }

    async fn run(mut self) {
        let mut sweep = time::interval(self.cfg.sweep_interval);
        sweep.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                cmd = self.cmd_rx.recv() => match cmd {
                    Some(cmd) => {
                        if !self.handle_command(cmd).await {
                            break;
                        }
                    }
                    None => break,
                },
                Some(inc) = self.inbound_rx.recv() => {
                    self.handle_inbound(inc).await;
                }
                Some(ev) = self.disc_rx.recv() => {
                    match ev {
                        DiscoveryEvent::Announce(ann) => self.handle_announcement(ann).await,
                        DiscoveryEvent::EchoProbe { .. } => {
                            // Hosts answer probes inside the discovery task;
                            // the actor only needs announcements.
                        }
                    }
                }
                _ = sweep.tick() => self.sweep().await,
            }
        }
        self.shutdown().await;
    }

    async fn shutdown(&mut self) {
        // Remove our registry announcement files immediately — otherwise
        // same-host peers keep "seeing" this instance's channels as alive
        // for the full registry TTL and try to join dead addresses.
        if let Some(dir) = &self.cfg.discovery.local_dir {
            discovery::sync_local_registry(dir, self.instance_id, &[]).await;
        }
        for (_, ch) in self.channels.drain() {
            ch.accept_task.abort();
            for (_, m) in ch.members {
                m.reader.abort();
            }
        }
        for (_, p) in self.pending_conns.drain() {
            p.handle.abort();
        }
        self.cancel_pending_joins();
        self.cleanup_client();
        info!("network actor shut down");
    }

    // -- commands ---------------------------------------------------------

    /// Returns false when the actor should shut down.
    async fn handle_command(&mut self, cmd: NetCommand) -> bool {
        // Any new channel action supersedes joins still waiting on discovery
        // and abandons orphan recovery (the user moved on deliberately).
        match &cmd {
            NetCommand::CreateChannel { .. }
            | NetCommand::JoinChannel { .. }
            | NetCommand::JoinDirect { .. }
            | NetCommand::JoinEcho { .. }
            | NetCommand::LeaveChannel
            | NetCommand::Shutdown => {
                self.cancel_pending_joins();
                self.orphan = None;
                self.echo_probe = None;
                self.echo_join_retries = 0;
                // Invalidate connect attempts already in flight — without
                // this a slow handshake can complete *after* the user left
                // and silently rejoin the channel.
                self.client_gen = self.client_gen.wrapping_add(1);
            }
            NetCommand::CancelJoin => {
                self.cancel_pending_joins();
                // Esc also aborts an in-flight Echo Chamber probe and any
                // connect that discovery already resolved.
                self.echo_probe = None;
                self.echo_join_retries = 0;
                self.client_gen = self.client_gen.wrapping_add(1);
            }
            _ => {}
        }
        match cmd {
            NetCommand::CreateChannel {
                max_capacity,
                nickname,
                custom_code,
            } => {
                self.nickname = nickname;
                if self.client.is_some() {
                    self.emit(NetEvent::JoinFailed(JoinError::AlreadyInChannel));
                    return true;
                }
                match self.create_channel(max_capacity, custom_code, true).await {
                    Ok((code, port, cap, _id)) => {
                        self.emit(NetEvent::ChannelCreated {
                            code: code.clone(),
                            max_capacity: cap,
                            is_echo: false,
                            addr: SocketAddr::from(([0, 0, 0, 0], port)),
                        });
                        // Connect to ourselves so hosting counts as membership.
                        let req = transport::make_handshake_req(&code, &self.nickname);
                        tasks::spawn_client_connect(
                            SocketAddr::from(([127, 0, 0, 1], port)),
                            req,
                            self.inbound_tx.clone(),
                            self.cfg.clone(),
                            self.client_gen,
                        );
                    }
                    Err(e) => {
                        warn!("create channel failed: {e}");
                        self.emit(NetEvent::CreateFailed(e));
                    }
                }
            }
            NetCommand::JoinChannel { code, nickname } => {
                self.nickname = nickname;
                self.join_by_code(&code);
            }
            NetCommand::JoinEcho { nickname } => {
                self.nickname = nickname;
                self.join_echo();
            }
            NetCommand::JoinDirect {
                code,
                nickname,
                addr,
            } => {
                self.nickname = nickname;
                self.join_at(&code, addr);
            }
            NetCommand::SendChat { text } => self.send_chat(&text),
            NetCommand::SetNickname { nickname } => {
                self.nickname = nickname.clone();
                // Propagate to peers: the host sanitizes/dedups and
                // broadcasts the authoritative name to the whole roster.
                if let Some(client) = &self.client {
                    let _ = client.out.try_send(Envelope::SetNick { nickname });
                }
            }
            NetCommand::LeaveChannel => {
                self.leave_channel();
            }
            NetCommand::CancelJoin => {}
            NetCommand::Shutdown => return false,
        }
        true
    }

    /// Fail all pending discovery joins as superseded.
    fn cancel_pending_joins(&mut self) {
        for p in self.pending_joins.drain(..) {
            let _ = p.reply.send(Err(JoinError::Superseded));
        }
    }

    // -- inbound events ---------------------------------------------------

    async fn handle_inbound(&mut self, inc: Inbound) {
        match inc {
            Inbound::Accepted { channel_id, stream } => self.on_accepted(channel_id, stream),
            Inbound::HandshakeReq {
                token,
                channel_id,
                write,
                req,
                decision,
            } => {
                self.on_handshake_req(token, channel_id, write, req, decision)
                    .await
            }
            Inbound::HandshakeAbort { token } => {
                if let Some(p) = self.pending_conns.remove(&token) {
                    p.handle.abort();
                }
            }
            Inbound::Frame {
                channel_id,
                member_id,
                env,
            } => self.on_member_frame(channel_id, member_id, env).await,
            Inbound::MemberClosed {
                channel_id,
                member_id,
            } => {
                self.remove_member(channel_id, member_id, SystemKind::Leave)
                    .await
            }
            Inbound::ClientHandshake(result) => self.on_client_handshake(result).await,
            Inbound::ClientFrame(env) => self.on_client_frame(env),
            Inbound::ClientClosed => {
                if let Some(client) = self.client.take() {
                    self.client_lost(client);
                }
            }
        }
    }

    // -- periodic sweep ---------------------------------------------------

    async fn sweep(&mut self) {
        let now = Instant::now();

        // Heartbeats to every connection.
        if now.duration_since(self.last_beat) >= self.cfg.heartbeat_interval {
            let hb = Envelope::Heartbeat(Heartbeat { ts: now_ts() });
            if let Some(c) = &self.client {
                let _ = c.out.try_send(hb.clone());
            }
            for ch in self.channels.values() {
                for m in ch.members.values() {
                    let _ = m.out.try_send(hb.clone());
                }
            }
            self.last_beat = now;
        }

        // Evict silent members (grace period elapsed).
        let timeout = self.cfg.member_timeout;
        let mut evict: Vec<(Uuid, Uuid)> = Vec::new();
        for ch in self.channels.values() {
            for (id, m) in &ch.members {
                if now.duration_since(m.last_seen) > timeout {
                    evict.push((ch.id, *id));
                }
            }
        }
        for (cid, mid) in evict {
            self.remove_member(cid, mid, SystemKind::Timeout).await;
        }

        // Destroy channels that established then hit zero members, plus
        // never-established ones past the grace period (zombie listeners).
        let dead: Vec<Uuid> = self
            .channels
            .iter()
            .filter(|(_, c)| {
                channel::should_destroy(c.ever_established, c.members.len())
                    || (!c.ever_established
                        && c.members.is_empty()
                        && c.created.elapsed() > EMPTY_CHANNEL_GRACE)
            })
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            self.destroy_channel(id);
        }

        // Orphaned-room recovery: rejoin a re-hosted room or re-host it
        // ourselves once our rank's stagger delay has elapsed.
        self.orphan_step().await;

        // Echo Chamber probe window elapsed: join the winner or create one.
        if self
            .echo_probe
            .as_ref()
            .is_some_and(|p| Instant::now() >= p.deadline)
        {
            self.resolve_echo_probe().await;
        }

        // Client-side silence => assume dead connection (only when not
        // already orphaned — ClientClosed handles that path).
        let client_dead = self
            .client
            .as_ref()
            .is_some_and(|c| now.duration_since(c.last_recv) > timeout);
        if client_dead {
            if let Some(client) = self.client.take() {
                self.client_lost(client);
            }
        }

        // Expire stale announcement cache entries.
        self.seen_announcements
            .retain(|_, (seen, _)| seen.elapsed() < ANNOUNCE_TTL);

        // Expire joins still waiting for a LAN announcement.
        let join_wait = self.cfg.join_wait;
        let mut i = 0;
        while i < self.pending_joins.len() {
            if self.pending_joins[i].created.elapsed() > join_wait {
                let p = self.pending_joins.remove(i);
                let _ = p.reply.send(Err(JoinError::NotFound));
            } else {
                i += 1;
            }
        }

        // Expire half-open handshake attempts that never completed.
        let pending_ttl = PENDING_CONN_TTL;
        let stale: Vec<Uuid> = self
            .pending_conns
            .iter()
            .filter(|(_, p)| p.created.elapsed() > pending_ttl)
            .map(|(t, _)| *t)
            .collect();
        for t in stale {
            if let Some(p) = self.pending_conns.remove(&t) {
                p.handle.abort();
            }
        }

        // Refresh announcements (member counts change over time).
        self.push_announcements().await;
    }

    fn emit(&self, ev: NetEvent) {
        let _ = self.evt_tx.try_send(ev);
    }
}

// ---------------------------------------------------------------------------
// Pure helpers
// ---------------------------------------------------------------------------

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Server-side nickname hygiene: trim, require non-empty ("anon" fallback),
/// cap length. Peers' input is never trusted.
fn sanitize_nickname(raw: &str) -> String {
    let trimmed: String = raw.trim().chars().take(MAX_NICKNAME).collect();
    if trimmed.is_empty() {
        "anon".to_string()
    } else {
        trimmed
    }
}

fn broadcast(ch: &Channel, env: &Envelope) {
    for m in ch.members.values() {
        let _ = m.out.try_send(env.clone());
    }
}

/// Apply a system message's member delta to a roster. Returns true if changed.
fn apply_system_member(members: &mut Vec<MemberInfo>, sys: &SystemMessage) -> bool {
    let Some(member) = &sys.member else {
        return false;
    };
    match sys.kind {
        SystemKind::Join => {
            if members.iter().any(|m| m.id == member.id) {
                return false;
            }
            members.push(member.clone());
            true
        }
        SystemKind::Leave | SystemKind::Timeout => {
            let before = members.len();
            members.retain(|m| m.id != member.id);
            members.len() != before
        }
        SystemKind::Nick => {
            if let Some(m) = members.iter_mut().find(|m| m.id == member.id) {
                if m.nickname != member.nickname {
                    m.nickname = member.nickname.clone();
                    return true;
                }
            }
            false
        }
        SystemKind::Info => false,
    }
}
