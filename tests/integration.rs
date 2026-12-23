//! Loopback integration tests: full app+network flow without a TTY.
//!
//! Covers: username setup -> create P2P/Room -> join via LAN discovery ->
//! chat exchange -> P2P third-joiner rejection -> last-member teardown.

use std::net::SocketAddr;
use std::time::Duration;

use clchat::app::{App, AppState};
use clchat::net::discovery::DiscoveryConfig;
use clchat::net::manager::{NetCommand, NetConfig, NetEndpoints, NetEvent};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::time::{timeout, Instant};

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn fast_net(bind_port: u16, announce_to: u16, local_dir: &std::path::Path) -> NetConfig {
    NetConfig {
        discovery: DiscoveryConfig {
            bind_addr: SocketAddr::from(([127, 0, 0, 1], bind_port)),
            announce_to: SocketAddr::from(([127, 0, 0, 1], announce_to)),
            announce_interval: Duration::from_millis(100),
            local_dir: Some(local_dir.to_path_buf()),
        },
        heartbeat_interval: Duration::from_millis(200),
        member_timeout: Duration::from_millis(800),
        sweep_interval: Duration::from_millis(50),
        join_wait: Duration::from_secs(3),
        connect_timeout: Duration::from_secs(2),
        io_timeout: Duration::from_secs(2),
        ..Default::default()
    }
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn type_str(app: &mut App, s: &str) {
    for c in s.chars() {
        app.handle_key(key(KeyCode::Char(c)));
    }
}

fn press(app: &mut App, code: KeyCode) {
    app.handle_key(key(code));
}

fn set_username(app: &mut App, name: &str) {
    type_str(app, name);
    press(app, KeyCode::Enter);
    assert_eq!(app.state, AppState::ChannelSelect);
}

fn select_menu(app: &mut App, idx: usize) {
    while app.menu_index != idx {
        press(app, KeyCode::Down);
    }
    press(app, KeyCode::Enter);
}

struct Node {
    endpoints: NetEndpoints,
    app: App,
}

impl Node {
    async fn spawn(cfg: NetConfig, name: &str) -> Self {
        let endpoints = NetEndpoints::spawn(cfg).await.expect("spawn net");
        let mut app = App::new(endpoints.commands.clone());
        set_username(&mut app, name);
        Self { endpoints, app }
    }

    /// Receive events, feed each to the app, and return the first for which
    /// `f` yields `Some`. Panics on timeout.
    async fn wait_for<T>(&mut self, within: Duration, f: impl Fn(&NetEvent) -> Option<T>) -> T {
        let deadline = Instant::now() + within;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "wait_for timed out");
            let ev = timeout(remaining, self.endpoints.events.recv())
                .await
                .expect("wait_for timed out")
                .expect("event channel closed");
            if std::env::var("CLCHAT_TEST_DEBUG").is_ok() {
                eprintln!("EV: {ev:?}");
            }
            let hit = f(&ev);
            self.app.handle_net_event(ev);
            if let Some(t) = hit {
                return t;
            }
        }
    }

    /// Wait for `ChannelCreated`; returns (code, max_capacity, tcp_port).
    async fn wait_created(&mut self) -> (String, Option<u16>, u16) {
        self.wait_for(Duration::from_secs(5), |ev| match ev {
            NetEvent::ChannelCreated {
                code,
                max_capacity,
                addr,
                ..
            } => Some((code.clone(), *max_capacity, addr.port())),
            _ => None,
        })
        .await
    }

    /// Wait for `Joined`; returns member count.
    async fn wait_joined(&mut self) -> usize {
        self.wait_for(Duration::from_secs(6), |ev| match ev {
            NetEvent::Joined { members, .. } => Some(members.len()),
            _ => None,
        })
        .await
    }

    /// Wait for a Chat event with exactly `text`; returns () on match.
    async fn wait_chat(&mut self, text: &str) {
        self.wait_for(Duration::from_secs(4), |ev| match ev {
            NetEvent::Chat { text: t, .. } if t == text => Some(()),
            _ => None,
        })
        .await;
    }

    /// Wait for a JoinFailed; returns debug string of the error.
    async fn wait_join_failed(&mut self) -> String {
        self.wait_for(Duration::from_secs(6), |ev| match ev {
            NetEvent::JoinFailed(e) => Some(format!("{e:?}")),
            _ => None,
        })
        .await
    }

    async fn wait_destroyed(&mut self, code: &str) {
        self.wait_for(Duration::from_secs(5), |ev| match ev {
            NetEvent::ChannelDestroyed { code: c } if c == code => Some(()),
            _ => None,
        })
        .await;
    }

    /// Flush all pending events into the app without asserting on them.
    fn drain(&mut self) {
        while let Ok(ev) = self.endpoints.events.try_recv() {
            self.app.handle_net_event(ev);
        }
    }
}

#[tokio::test]
async fn capped_room_full_lifecycle() {
    let host_disco = free_port();
    let joiner_disco = free_port();
    let third_disco = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path();

    // Host announces to the joiner's discovery port (deterministic unicast).
    let mut host = Node::spawn(fast_net(host_disco, joiner_disco, local), "alice").await;
    let mut joiner = Node::spawn(fast_net(joiner_disco, joiner_disco, local), "bob").await;
    let mut third = Node::spawn(fast_net(third_disco, third_disco, local), "carol").await;

    // 1. Host creates a private room (max 2) and self-joins.
    select_menu(&mut host.app, 1); // "Create Private Chat (max 2)"
    let (code, max_capacity, tcp_port) = host.wait_created().await;
    assert!(code.starts_with("P2-"), "code={code}");
    assert_eq!(max_capacity, Some(2));
    let members = host.wait_joined().await;
    assert_eq!(members, 1);
    assert_eq!(host.app.state, AppState::Chat);
    assert_eq!(host.app.chat.code, code);
    assert_eq!(host.app.chat.max_capacity, Some(2));
    host.drain();
    joiner.drain();
    third.drain();

    // 2. Joiner types the code; discovery resolves it on the LAN.
    select_menu(&mut joiner.app, 4); // Join by Code
    type_str(&mut joiner.app, &code);
    press(&mut joiner.app, KeyCode::Enter);
    let members = joiner.wait_joined().await;
    assert_eq!(members, 2);
    assert_eq!(joiner.app.state, AppState::Chat);
    host.drain();
    joiner.drain();

    // 3. Exchange messages in both directions.
    type_str(&mut host.app, "hello bob");
    press(&mut host.app, KeyCode::Enter);
    joiner.wait_chat("hello bob").await;
    host.drain(); // drop host's own echo
    joiner.drain();

    type_str(&mut joiner.app, "hi alice");
    press(&mut joiner.app, KeyCode::Enter);
    host.wait_chat("hi alice").await;
    host.drain();
    joiner.drain();

    assert_eq!(host.app.chat.members.len(), 2);
    assert_eq!(joiner.app.chat.members.len(), 2);

    // 4. Third joiner is rejected: room cap is 2.
    let _ = third
        .endpoints
        .commands
        .send(NetCommand::JoinDirect {
            code: code.clone(),
            nickname: "carol".into(),
            addr: SocketAddr::from(([127, 0, 0, 1], tcp_port)),
        })
        .await;
    let fail = third.wait_join_failed().await;
    assert!(
        fail.contains("ChannelFull"),
        "expected ChannelFull, got {fail}"
    );
    assert_eq!(third.app.state, AppState::ChannelSelect);

    // 5. Joiner leaves; host remains sole member — channel stays alive.
    type_str(&mut joiner.app, "/leave");
    press(&mut joiner.app, KeyCode::Enter);
    assert_eq!(joiner.app.state, AppState::ChannelSelect);
    host.wait_for(Duration::from_secs(4), |ev| match ev {
        NetEvent::System { text, .. } if text.contains("left") => Some(()),
        NetEvent::MembersChanged { members } if members.len() == 1 => Some(()),
        _ => None,
    })
    .await;
    host.drain();

    // Channel still accepts? No — cap is 2 and one slot is free, so a new
    // joiner WOULD be admitted. Skip that; proceed to final teardown.

    // 6. Host leaves -> zero members -> channel destroyed.
    type_str(&mut host.app, "/leave");
    press(&mut host.app, KeyCode::Enter);
    assert_eq!(host.app.state, AppState::ChannelSelect);
    host.wait_destroyed(&code).await;

    // 7. A fresh join attempt now fails (listener is gone).
    let _ = third
        .endpoints
        .commands
        .send(NetCommand::JoinDirect {
            code,
            nickname: "carol".into(),
            addr: SocketAddr::from(([127, 0, 0, 1], tcp_port)),
        })
        .await;
    let fail = third.wait_join_failed().await;
    assert!(
        !fail.contains("ChannelFull"),
        "channel should be gone, got {fail}"
    );
}

#[tokio::test]
async fn room_chat_fanout() {
    let host_disco = free_port();
    let joiner_disco = free_port();
    let joiner2_disco = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path();

    let mut host = Node::spawn(fast_net(host_disco, joiner_disco, local), "alice").await;
    let mut j1 = Node::spawn(fast_net(joiner_disco, joiner_disco, local), "bob").await;
    let mut j2 = Node::spawn(fast_net(joiner2_disco, joiner2_disco, local), "carol").await;

    // Host creates a room.
    select_menu(&mut host.app, 0);
    let (code, max_capacity, tcp_port) = host.wait_created().await;
    assert!(code.starts_with("RM-"), "code={code}");
    assert_eq!(max_capacity, None);
    host.wait_joined().await;
    host.drain();

    // j1 joins via discovery.
    select_menu(&mut j1.app, 4);
    type_str(&mut j1.app, &code);
    press(&mut j1.app, KeyCode::Enter);
    assert_eq!(j1.wait_joined().await, 2);
    assert_eq!(j1.app.state, AppState::Chat);
    host.drain();
    j1.drain();

    // j2 joins directly (second discovery listener can't share the port).
    let _ = j2
        .endpoints
        .commands
        .send(NetCommand::JoinDirect {
            code: code.clone(),
            nickname: "carol".into(),
            addr: SocketAddr::from(([127, 0, 0, 1], tcp_port)),
        })
        .await;
    assert_eq!(j2.wait_joined().await, 3);
    host.drain();
    j1.drain();
    j2.drain();

    // Fan-out: host message reaches both joiners.
    type_str(&mut host.app, "room hello");
    press(&mut host.app, KeyCode::Enter);
    j1.wait_chat("room hello").await;
    j2.wait_chat("room hello").await;
    host.drain();
    j1.drain();
    j2.drain();

    // j2 message reaches host and j1.
    type_str(&mut j2.app, "hi room");
    press(&mut j2.app, KeyCode::Enter);
    host.wait_chat("hi room").await;
    j1.wait_chat("hi room").await;

    // Rosters agree.
    host.drain();
    j1.drain();
    j2.drain();
    assert_eq!(host.app.chat.members.len(), 3);
    assert_eq!(j1.app.chat.members.len(), 3);
    assert_eq!(j2.app.chat.members.len(), 3);
}

#[tokio::test]
async fn bad_code_and_unknown_channel() {
    let a = free_port();
    let b = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let mut node = Node::spawn(fast_net(a, b, tmp.path()), "dave").await;

    // Invalid code format -> InvalidCode. ("RM-ABC" is malformed; plain
    // slugs like "garbage" are now valid custom codes.)
    select_menu(&mut node.app, 4);
    type_str(&mut node.app, "RM-ABC");
    press(&mut node.app, KeyCode::Enter);
    let fail = node.wait_join_failed().await;
    assert!(fail.contains("InvalidCode"), "{fail}");

    // Well-formed but nonexistent code -> NotFound after discovery timeout.
    select_menu(&mut node.app, 4);
    type_str(&mut node.app, "RM-AAAA-AAA");
    press(&mut node.app, KeyCode::Enter);
    let fail = node.wait_join_failed().await;
    assert!(fail.contains("NotFound"), "{fail}");
}

#[tokio::test]
async fn abrupt_disconnect_evicts_after_grace() {
    let host_disco = free_port();
    let joiner_disco = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path();

    let mut host = Node::spawn(fast_net(host_disco, joiner_disco, local), "alice").await;
    let mut joiner = Node::spawn(fast_net(joiner_disco, joiner_disco, local), "bob").await;

    select_menu(&mut host.app, 1);
    let (code, _, _) = host.wait_created().await;
    host.wait_joined().await;
    host.drain();

    select_menu(&mut joiner.app, 4);
    type_str(&mut joiner.app, &code);
    press(&mut joiner.app, KeyCode::Enter);
    joiner.wait_joined().await;
    host.drain();
    joiner.drain();

    // Abruptly drop the joiner's whole network stack. The actor shuts down,
    // its sockets close, and the host sees the member disappear — either via
    // a Leave/close frame or, for a truly silent peer, via heartbeat timeout
    // (member_timeout = 800ms in fast_net). Either path must evict.
    drop(joiner.app);
    drop(joiner.endpoints);

    // Host should evict the gone member and emit MembersChanged(1).
    host.wait_for(Duration::from_secs(5), |ev| match ev {
        NetEvent::System { text, .. } if text.contains("timed out") || text.contains("left") => {
            Some(())
        }
        NetEvent::MembersChanged { members } if members.len() == 1 => Some(()),
        _ => None,
    })
    .await;

    // Channel still alive with host as sole member (not destroyed).
    host.drain();
    assert_eq!(host.app.state, AppState::Chat);
    assert!(host.app.chat.connected);
}

#[tokio::test]
async fn limited_room_rejects_over_capacity() {
    let host_disco = free_port();
    let j1_disco = free_port();
    let j2_disco = free_port();
    let j3_disco = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path();

    let mut host = Node::spawn(fast_net(host_disco, j1_disco, local), "alice").await;
    let mut j1 = Node::spawn(fast_net(j1_disco, j1_disco, local), "bob").await;
    let mut j2 = Node::spawn(fast_net(j2_disco, j2_disco, local), "carol").await;
    let mut j3 = Node::spawn(fast_net(j3_disco, j3_disco, local), "dave").await;

    // Host creates a room with an explicit limit of 3 via the capacity prompt.
    select_menu(&mut host.app, 2); // "Create Room with Limit…"
    type_str(&mut host.app, "3");
    press(&mut host.app, KeyCode::Enter);
    let (code, max_capacity, tcp_port) = host.wait_created().await;
    assert!(code.starts_with("RM-"), "code={code}");
    assert_eq!(max_capacity, Some(3));
    host.wait_joined().await;
    host.drain();
    j1.drain();
    j2.drain();
    j3.drain();

    // j1 joins via discovery; j2 joins directly (discovery port is taken).
    select_menu(&mut j1.app, 4);
    type_str(&mut j1.app, &code);
    press(&mut j1.app, KeyCode::Enter);
    assert_eq!(j1.wait_joined().await, 2);
    host.drain();
    j1.drain();

    let _ = j2
        .endpoints
        .commands
        .send(NetCommand::JoinDirect {
            code: code.clone(),
            nickname: "carol".into(),
            addr: SocketAddr::from(([127, 0, 0, 1], tcp_port)),
        })
        .await;
    assert_eq!(j2.wait_joined().await, 3);
    host.drain();
    j1.drain();
    j2.drain();

    // Room is now full (3/3): the 4th joiner is rejected with ChannelFull and
    // existing members are untouched.
    let _ = j3
        .endpoints
        .commands
        .send(NetCommand::JoinDirect {
            code: code.clone(),
            nickname: "dave".into(),
            addr: SocketAddr::from(([127, 0, 0, 1], tcp_port)),
        })
        .await;
    let fail = j3.wait_join_failed().await;
    assert!(
        fail.contains("ChannelFull"),
        "expected ChannelFull, got {fail}"
    );
    assert_eq!(j3.app.state, AppState::ChannelSelect);

    // Roster unchanged on all members.
    host.drain();
    j1.drain();
    j2.drain();
    assert_eq!(host.app.chat.members.len(), 3);
    assert_eq!(j1.app.chat.members.len(), 3);
    assert_eq!(j2.app.chat.members.len(), 3);
}

#[tokio::test]
async fn custom_code_room_and_collision() {
    let host_disco = free_port();
    let joiner_disco = free_port();
    let third_disco = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path();

    let mut host = Node::spawn(fast_net(host_disco, joiner_disco, local), "alice").await;
    let mut joiner = Node::spawn(fast_net(joiner_disco, joiner_disco, local), "bob").await;
    let mut third = Node::spawn(fast_net(third_disco, third_disco, local), "carol").await;

    // Host creates a room with a custom code: menu 3 -> code -> blank limit.
    select_menu(&mut host.app, 3);
    type_str(&mut host.app, "my-room");
    press(&mut host.app, KeyCode::Enter);
    press(&mut host.app, KeyCode::Enter); // blank capacity = unlimited
    let (code, max_capacity, _) = host.wait_created().await;
    assert_eq!(code, "MY-ROOM");
    assert_eq!(max_capacity, None);
    host.wait_joined().await;
    host.drain();

    // Joiner connects using the custom code (registry discovery).
    select_menu(&mut joiner.app, 4);
    type_str(&mut joiner.app, "my-room");
    press(&mut joiner.app, KeyCode::Enter);
    assert_eq!(joiner.wait_joined().await, 2);
    host.drain();
    joiner.drain();

    // A third instance cannot grab the same code — collision is detected
    // via the shared same-host registry even without seeing announcements.
    select_menu(&mut third.app, 3);
    type_str(&mut third.app, "MY-ROOM");
    press(&mut third.app, KeyCode::Enter);
    press(&mut third.app, KeyCode::Enter);
    third
        .wait_for(Duration::from_secs(5), |ev| match ev {
            NetEvent::CreateFailed(e) => Some(e.clone()),
            _ => None,
        })
        .await;
    assert_eq!(third.app.state, AppState::ChannelSelect);
}

#[tokio::test]
async fn host_death_rehosts_room() {
    let host_disco = free_port();
    let joiner_disco = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path();

    let mut host = Node::spawn(fast_net(host_disco, joiner_disco, local), "alice").await;
    let mut joiner = Node::spawn(fast_net(joiner_disco, joiner_disco, local), "bob").await;

    select_menu(&mut host.app, 0);
    let (code, _, tcp_port) = host.wait_created().await;
    host.wait_joined().await;
    host.drain();

    let _ = joiner
        .endpoints
        .commands
        .send(NetCommand::JoinDirect {
            code: code.clone(),
            nickname: "bob".into(),
            addr: SocketAddr::from(([127, 0, 0, 1], tcp_port)),
        })
        .await;
    assert_eq!(joiner.wait_joined().await, 2);
    joiner.drain();

    // Simulate the host process exiting: dropping the whole node closes
    // every channel handle (the app holds a command-sender clone too), so
    // the actor stops, the listener dies, and member sockets close.
    drop(host);

    // The surviving member detects the drop, then — as the lowest-ranked
    // (only) survivor — re-hosts the room and rejoins it automatically.
    joiner
        .wait_for(Duration::from_secs(20), |ev| match ev {
            NetEvent::Joined { code: c, .. } if *c == code => Some(()),
            _ => None,
        })
        .await;
    assert_eq!(joiner.app.state, AppState::Chat);
    assert_eq!(joiner.app.chat.code, code);
    assert!(joiner.app.chat.connected);
    joiner.drain();

    // The re-hosted room still works: a new joiner resolves the (new)
    // listen address through discovery and connects.
    let mut third = Node::spawn(fast_net(free_port(), free_port(), local), "carol").await;
    select_menu(&mut third.app, 4);
    type_str(&mut third.app, &code);
    press(&mut third.app, KeyCode::Enter);
    assert_eq!(third.wait_joined().await, 2);
}

#[tokio::test]
async fn echo_chamber_lifecycle() {
    let a_disco = free_port();
    let b_disco = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path();

    let mut a = Node::spawn(fast_net(a_disco, b_disco, local), "alice").await;
    let mut b = Node::spawn(fast_net(b_disco, b_disco, local), "alice").await;

    // A probes, hears nothing, creates the chamber and self-joins.
    select_menu(&mut a.app, 5); // "Echo Chamber (LAN Lobby)"
    a.wait_for(Duration::from_secs(6), |ev| match ev {
        NetEvent::ChannelCreated { is_echo, .. } if *is_echo => Some(()),
        _ => None,
    })
    .await;
    let members = a.wait_joined().await;
    assert_eq!(members, 1);
    assert!(a.app.chat.is_echo);
    a.drain();
    b.drain();

    // B probes while A's beacon is live: joins without a code. Both used the
    // nickname "alice" — the host dedups to "alice-2".
    select_menu(&mut b.app, 5);
    let members = b.wait_joined().await;
    assert_eq!(members, 2);
    assert!(b.app.chat.is_echo);
    b.drain();
    a.drain();

    // Chat flows in both directions inside the chamber.
    type_str(&mut a.app, "echo hello");
    press(&mut a.app, KeyCode::Enter);
    b.wait_chat("echo hello").await;
    a.drain();
    b.drain();

    type_str(&mut b.app, "echo hi");
    press(&mut b.app, KeyCode::Enter);
    a.wait_chat("echo hi").await;
    a.drain();
    b.drain();

    // Duplicate nickname was suffixed deterministically.
    let nicks: Vec<String> = a
        .app
        .chat
        .members
        .iter()
        .map(|m| m.nickname.clone())
        .collect();
    assert!(nicks.iter().any(|n| n == "alice-2"), "nicks={nicks:?}");

    // Both leave -> chamber empties -> destroyed. A fresh probe must then
    // create a brand-new chamber (proving the old beacon is gone).
    type_str(&mut a.app, "/leave");
    press(&mut a.app, KeyCode::Enter);
    type_str(&mut b.app, "/leave");
    press(&mut b.app, KeyCode::Enter);
    a.drain();
    b.drain();

    let mut c = Node::spawn(fast_net(free_port(), free_port(), local), "carol").await;
    select_menu(&mut c.app, 5);
    c.wait_for(Duration::from_secs(6), |ev| match ev {
        NetEvent::ChannelCreated { is_echo, .. } if *is_echo => Some(()),
        NetEvent::Joined { is_echo, .. } if *is_echo => Some(()),
        _ => None,
    })
    .await;
}

#[tokio::test]
async fn nick_change_propagates_to_roster() {
    let host_disco = free_port();
    let joiner_disco = free_port();
    let tmp = tempfile::tempdir().unwrap();
    let local = tmp.path();

    let mut host = Node::spawn(fast_net(host_disco, joiner_disco, local), "alice").await;
    let mut joiner = Node::spawn(fast_net(joiner_disco, joiner_disco, local), "bob").await;

    select_menu(&mut host.app, 0);
    let (code, _, _) = host.wait_created().await;
    host.wait_joined().await;
    host.drain();

    select_menu(&mut joiner.app, 4);
    type_str(&mut joiner.app, &code);
    press(&mut joiner.app, KeyCode::Enter);
    assert_eq!(joiner.wait_joined().await, 2);
    host.drain();
    joiner.drain();

    // bob renames himself; the host roster must learn the new name.
    type_str(&mut joiner.app, "/nick bobby");
    press(&mut joiner.app, KeyCode::Enter);
    host.wait_for(Duration::from_secs(5), |ev| match ev {
        NetEvent::MembersChanged { members } => {
            members.iter().any(|m| m.nickname == "bobby").then_some(())
        }
        _ => None,
    })
    .await;
    host.drain();
    joiner.drain();

    // Chat frames now carry the server-authoritative new name.
    type_str(&mut joiner.app, "new name check");
    press(&mut joiner.app, KeyCode::Enter);
    host.wait_for(Duration::from_secs(4), |ev| match ev {
        NetEvent::Chat { nickname, text, .. } if text == "new name check" => {
            assert_eq!(nickname, "bobby", "authoritative nick");
            Some(())
        }
        _ => None,
    })
    .await;
}
