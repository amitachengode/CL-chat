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
use tracing::{info, warn};
use uuid::Uuid;

use super::channel;
use super::code;
use super::discovery::{self, Announcement, DiscoveryConfig};
use super::protocol::{
    self, ChannelMode, ChatMessage, Envelope, HandshakeAck, HandshakeReject, HandshakeReq,
    Heartbeat, MemberInfo, RejectReason, SystemKind, SystemMessage,
};
use super::transport;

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
    /// Create and host a new channel, then connect to it locally.
    CreateChannel { mode: ChannelMode, nickname: String },
    /// Resolve `code` via LAN discovery and join it.
    JoinChannel { code: String, nickname: String },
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
        mode: ChannelMode,
        addr: SocketAddr,
    },
    /// Our client connection completed the handshake.
    Joined {
        mode: ChannelMode,
        code: String,
        member_id: Uuid,
        members: Vec<MemberInfo>,
    },
    /// A join attempt failed.
    JoinFailed(JoinError),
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
    code: String,
    code_hash: String,
    mode: ChannelMode,
    /// TCP listen port (bound on 0.0.0.0).
    tcp_port: u16,
    accept_task: JoinHandle<()>,
    members: HashMap<Uuid, Member>,
    /// Becomes true on first member join; gates zero-member destruction.
    ever_established: bool,
}

struct Member {
    info: MemberInfo,
    out: mpsc::Sender<Envelope>,
    last_seen: Instant,
    reader: JoinHandle<()>,
    /// Timestamps of recent chat messages for rate limiting (1s window).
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
        read: OwnedReadHalf,
        write: OwnedWriteHalf,
        ack: HandshakeAck,
    },
    Failed(JoinError),
}

struct Actor {
    cfg: NetConfig,
    cmd_rx: mpsc::Receiver<NetCommand>,
    evt_tx: mpsc::Sender<NetEvent>,
    inbound_tx: mpsc::Sender<Inbound>,
    inbound_rx: mpsc::Receiver<Inbound>,
    disc_update_tx: mpsc::Sender<Vec<Announcement>>,
    disc_rx: mpsc::Receiver<Announcement>,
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
    last_beat: Instant,
}

const ANNOUNCE_TTL: Duration = Duration::from_secs(10);
const MAX_CHAT_TEXT: usize = 4096;
const MAX_NICKNAME: usize = 32;
const PENDING_CONN_TTL: Duration = Duration::from_secs(15);
const MAX_PENDING_CONNS: usize = 128;
const MAX_SEEN_ANNOUNCEMENTS: usize = 4096;
/// Max chat messages per member per second (sliding window).
const CHAT_RATE_LIMIT: usize = 10;

impl Actor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        cfg: NetConfig,
        cmd_rx: mpsc::Receiver<NetCommand>,
        evt_tx: mpsc::Sender<NetEvent>,
        inbound_tx: mpsc::Sender<Inbound>,
        inbound_rx: mpsc::Receiver<Inbound>,
        disc_update_tx: mpsc::Sender<Vec<Announcement>>,
        disc_rx: mpsc::Receiver<Announcement>,
        announce_ip: IpAddr,
    ) -> Self {
        Self {
            cfg,
            cmd_rx,
            evt_tx,
            inbound_tx,
            inbound_rx,
            disc_update_tx,
            disc_rx,
            announce_ip,
            nickname: String::new(),
            instance_id: Uuid::new_v4(),
            channels: HashMap::new(),
            pending_conns: HashMap::new(),
            pending_joins: Vec::new(),
            seen_announcements: HashMap::new(),
            client: None,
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
                Some(ann) = self.disc_rx.recv() => {
                    self.handle_announcement(ann);
                }
                _ = sweep.tick() => self.sweep().await,
            }
        }
        self.shutdown().await;
    }

    async fn shutdown(&mut self) {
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
        // Any new channel action supersedes joins still waiting on discovery.
        match &cmd {
            NetCommand::CreateChannel { .. }
            | NetCommand::JoinChannel { .. }
            | NetCommand::JoinDirect { .. }
            | NetCommand::LeaveChannel
            | NetCommand::Shutdown => self.cancel_pending_joins(),
            NetCommand::CancelJoin => self.cancel_pending_joins(),
            _ => {}
        }
        match cmd {
            NetCommand::CreateChannel { mode, nickname } => {
                self.nickname = nickname;
                if self.client.is_some() {
                    self.emit(NetEvent::JoinFailed(JoinError::AlreadyInChannel));
                    return true;
                }
                match self.create_channel(mode).await {
                    Ok((code, port)) => {
                        self.emit(NetEvent::ChannelCreated {
                            code: code.clone(),
                            mode,
                            addr: SocketAddr::from(([0, 0, 0, 0], port)),
                        });
                        // Connect to ourselves so hosting counts as membership.
                        let req = transport::make_handshake_req(mode, &code, &self.nickname);
                        spawn_client_connect(
                            SocketAddr::from(([127, 0, 0, 1], port)),
                            req,
                            self.inbound_tx.clone(),
                            self.cfg.clone(),
                        );
                    }
                    Err(e) => {
                        warn!("create channel failed: {e}");
                        self.emit(NetEvent::JoinFailed(JoinError::Io(format!(
                            "bind failed: {e}"
                        ))));
                    }
                }
            }
            NetCommand::JoinChannel { code, nickname } => {
                self.nickname = nickname;
                self.join_by_code(&code);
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
                self.nickname = nickname;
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

    async fn create_channel(&mut self, mode: ChannelMode) -> std::io::Result<(String, u16)> {
        let (listener, bind_addr) = transport::bind_listener().await?;
        let port = bind_addr.port();
        let code = code::generate(mode);
        let channel_id = Uuid::new_v4();
        let inbound_tx = self.inbound_tx.clone();
        let accept_task = tokio::spawn(accept_loop(listener, channel_id, inbound_tx));
        self.channels.insert(
            channel_id,
            Channel {
                id: channel_id,
                code_hash: code::hash(&code),
                code,
                mode,
                tcp_port: port,
                accept_task,
                members: HashMap::new(),
                ever_established: false,
            },
        );
        self.push_announcements().await;
        Ok((self.channels[&channel_id].code.clone(), port))
    }

    fn join_by_code(&mut self, raw_code: &str) {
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
                spawn_client_connect(ann.addr, req, self.inbound_tx.clone(), self.cfg.clone());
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
        spawn_join_waiter(rx, req, self.inbound_tx.clone(), self.cfg.clone());
    }

    fn join_at(&mut self, raw_code: &str, addr: SocketAddr) {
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
        spawn_client_connect(addr, req, self.inbound_tx.clone(), self.cfg.clone());
    }

    fn send_chat(&mut self, text: &str) {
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

    fn leave_channel(&mut self) {
        self.cleanup_client();
    }

    fn cleanup_client(&mut self) {
        if let Some(client) = self.client.take() {
            // Queue a clean Leave first; dropping `out` then ends the writer,
            // which closes the socket shortly after.
            let _ = client.out.try_send(Envelope::Leave);
            client.reader.abort();
            drop(client.out);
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
                if self.client.take().is_some() {
                    self.emit(NetEvent::Disconnected);
                }
            }
        }
    }

    fn on_accepted(&mut self, channel_id: Uuid, stream: TcpStream) {
        if !self.channels.contains_key(&channel_id) {
            return; // channel destroyed between accept and dispatch
        }
        if self.pending_conns.len() >= MAX_PENDING_CONNS {
            return; // shed load from half-open connection floods
        }
        let token = Uuid::new_v4();
        let inbound_tx = self.inbound_tx.clone();
        let handle = tokio::spawn(conn_task(channel_id, token, stream, inbound_tx));
        self.pending_conns.insert(
            token,
            PendingConn {
                handle,
                created: Instant::now(),
            },
        );
    }

    async fn on_handshake_req(
        &mut self,
        token: Uuid,
        channel_id: Uuid,
        mut write: OwnedWriteHalf,
        req: HandshakeReq,
        decision: oneshot::Sender<Result<Uuid, RejectReason>>,
    ) {
        let pending = self.pending_conns.remove(&token);
        match self.validate_handshake(channel_id, &req) {
            Ok((member_id, members, mode, code)) => {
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
                    mode,
                    code,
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
                tokio::spawn(writer_task(write, out_rx));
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
    fn validate_handshake(
        &self,
        channel_id: Uuid,
        req: &HandshakeReq,
    ) -> Result<(Uuid, Vec<MemberInfo>, ChannelMode, String), RejectReason> {
        let Some(ch) = self.channels.get(&channel_id) else {
            return Err(RejectReason::ChannelDestroyed);
        };
        protocol::check_version(req.protocol_version)?;
        let (req_mode, normalized) = code::parse(&req.code).map_err(|_| RejectReason::BadCode)?;
        if req.mode != ch.mode || req_mode != ch.mode || normalized != ch.code {
            return Err(RejectReason::BadCode);
        }
        channel::admit(ch.mode, ch.members.len())?;
        let member_id = Uuid::new_v4();
        let mut members: Vec<MemberInfo> = ch.members.values().map(|m| m.info.clone()).collect();
        members.push(MemberInfo {
            id: member_id,
            nickname: sanitize_nickname(&req.nickname),
        });
        Ok((member_id, members, ch.mode, ch.code.clone()))
    }

    async fn on_member_frame(&mut self, channel_id: Uuid, member_id: Uuid, env: Envelope) {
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
    async fn remove_member(&mut self, channel_id: Uuid, member_id: Uuid, kind: SystemKind) {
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
    fn destroy_channel(&mut self, channel_id: Uuid) {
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

    async fn on_client_handshake(&mut self, result: ClientHsResult) {
        match result {
            ClientHsResult::Accepted { read, write, ack } => {
                self.cleanup_client();
                let (out_tx, out_rx) = mpsc::channel::<Envelope>(self.cfg.conn_queue);
                let reader = tokio::spawn(client_reader(read, self.inbound_tx.clone()));
                tokio::spawn(writer_task(write, out_rx));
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

    fn on_client_frame(&mut self, env: Envelope) {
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

    // -- discovery --------------------------------------------------------

    fn handle_announcement(&mut self, ann: Announcement) {
        // Bound the cache against announcement floods.
        if self.seen_announcements.len() >= MAX_SEEN_ANNOUNCEMENTS {
            self.seen_announcements.clear();
        }
        self.seen_announcements
            .insert(ann.code_hash.clone(), (Instant::now(), ann.clone()));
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

    /// Build the current announcement set and fan it out: UDP broadcast via
    /// the discovery task, plus same-host JSON files in the local registry.
    async fn push_announcements(&self) {
        let list: Vec<Announcement> = self
            .channels
            .values()
            .map(|ch| Announcement {
                channel_id: ch.id,
                code_hash: ch.code_hash.clone(),
                mode: ch.mode,
                addr: SocketAddr::new(self.announce_ip, ch.tcp_port),
                member_count: ch.members.len() as u32,
                ts: now_ts(),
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

        // Destroy channels that established then hit zero members.
        let dead: Vec<Uuid> = self
            .channels
            .iter()
            .filter(|(_, c)| channel::should_destroy(c.ever_established, c.members.len()))
            .map(|(id, _)| *id)
            .collect();
        for id in dead {
            self.destroy_channel(id);
        }

        // Client-side silence => assume dead connection.
        let client_dead = self
            .client
            .as_ref()
            .is_some_and(|c| now.duration_since(c.last_recv) > timeout);
        if client_dead {
            self.cleanup_client();
            self.emit(NetEvent::Disconnected);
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
// Connection tasks (spawned; they only talk to the actor via `Inbound`)
// ---------------------------------------------------------------------------

/// Accept loop for one channel. The `TcpListener` lives here; aborting this
/// task releases the port.
async fn accept_loop(listener: TcpListener, channel_id: Uuid, inbound: mpsc::Sender<Inbound>) {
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
async fn conn_task(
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
async fn client_reader(mut read: OwnedReadHalf, inbound: mpsc::Sender<Inbound>) {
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
async fn writer_task(mut write: OwnedWriteHalf, mut rx: mpsc::Receiver<Envelope>) {
    while let Some(env) = rx.recv().await {
        if transport::write_envelope(&mut write, &env).await.is_err() {
            break;
        }
    }
    let _ = write.shutdown().await;
}

/// Spawn a client connect+handshake and report the result to the actor.
fn spawn_client_connect(
    addr: SocketAddr,
    req: HandshakeReq,
    inbound: mpsc::Sender<Inbound>,
    cfg: NetConfig,
) {
    tokio::spawn(async move {
        let hs = transport::client_handshake(addr, req, cfg.connect_timeout, cfg.io_timeout).await;
        let result = match hs {
            transport::ClientHandshake::Accepted { read, write, ack } => {
                ClientHsResult::Accepted { read, write, ack }
            }
            transport::ClientHandshake::Rejected(r) => {
                ClientHsResult::Failed(JoinError::Rejected(r))
            }
            transport::ClientHandshake::Failed(e) => ClientHsResult::Failed(JoinError::Io(e)),
        };
        let _ = inbound.send(Inbound::ClientHandshake(result)).await;
    });
}

/// Wait for a discovery resolution, then connect.
fn spawn_join_waiter(
    rx: oneshot::Receiver<Result<SocketAddr, JoinError>>,
    req: HandshakeReq,
    inbound: mpsc::Sender<Inbound>,
    cfg: NetConfig,
) {
    tokio::spawn(async move {
        match rx.await {
            Ok(Ok(addr)) => spawn_client_connect(addr, req, inbound, cfg),
            Ok(Err(e)) => {
                let _ = inbound
                    .send(Inbound::ClientHandshake(ClientHsResult::Failed(e)))
                    .await;
            }
            Err(_) => {
                let _ = inbound
                    .send(Inbound::ClientHandshake(ClientHsResult::Failed(
                        JoinError::Io("discovery waiter dropped".into()),
                    )))
                    .await;
            }
        }
    });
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
        SystemKind::Info => false,
    }
}
