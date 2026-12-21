# clchat

LAN-only terminal chat. Rust + `tokio` + `ratatui` + `crossterm`.

- **Unified rooms** — one channel kind with optional `max_capacity`: unlimited
  group chat (`RM-XXXX-XXX`) or private 1-on-1 (`P2-XXXX-XXX`, capacity 2),
  or any custom limit via the capacity prompt
- **Discovery** — UDP broadcast plus a same-host file registry; join by code, no IPs to type
- **Ephemeral** — heartbeats + grace period; channels die at zero members

## Build & test

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
cargo run --release
```

## Trying it with multiple terminals

**Private chat (2 terminals):**

```sh
# terminal 1
cargo run
# → nickname → "Create Private Chat (max 2)" → note the P2-… code

# terminal 2 (same LAN)
cargo run
# → nickname → "Join by Code" → type the P2-… code
```

**Group room (3 terminals):**

```sh
# terminal 1: "Create Room Chat" → note RM-… code
# terminals 2 & 3: "Join by Code" → type the RM-… code
```

**Capped room (custom limit):** choose *Create Room with Limit…* and enter a
number (`2`, `5`, …); blank/`0`/`none`/`unlimited` means no limit. A 3rd joiner
to a full room gets `join failed: channel is full`.

In chat: `Enter` sends, `/help` lists commands (`/code`, `/peers`, `/nick`,
`/leave`, `/clear`, `/align`, `/quit`). `PgUp`/`PgDn` scroll history, `End` jumps to
latest. `Ctrl+C` quits.

## How it works

- `src/net/code.rs` — capacity-tagged codes (`RM-`/`P2-`), unambiguous alphabet,
  normalization, stable hash (the hash — never the raw code — is broadcast).
- `src/net/protocol.rs` — versioned `Envelope`, length-prefixed JSON framing,
  handshake reject reasons (`BadVersion`, `BadCode`, `ChannelFull`,
  `ChannelDestroyed`).
- `src/net/discovery.rs` — UDP broadcast announcements on port **47820**
  (`channel_id`, `code_hash`, `max_capacity`, `addr:port`, `member_count`) plus a
  same-host file registry for broadcast-filtered networks.
- `src/net/transport.rs` — framed TCP I/O, client handshake.
- `src/net/manager/` — single actor owning channels/members/connections,
  split by role (`mod.rs` core + `host.rs`/`client.rs`/`announce.rs`/`tasks.rs`);
  the UI talks to it only via bounded mpsc channels.
- `src/app.rs`, `src/ui/`, `src/main.rs` — state machine, rendering, and the
  terminal guard (RAII + panic hook).

## LAN / firewall notes & trade-offs

- **UDP 47820** must be allowed inbound *and* outbound on every host for
  discovery. Broadcast (`255.255.255.255`) doesn't cross routers/VLANs — all
  participants must be on the same L2 segment (or same host).
- Some networks/APs filter broadcast/multicast. **Same-host fallback:** every
  instance also writes announcement files to a shared local registry
  (`$XDG_RUNTIME_DIR/clchat`, or `~/.clchat`; override with
  `CLCHAT_DISCOVERY_DIR`), so multiple clchat processes on one machine still
  discover each other when broadcast is filtered. Across *different* hosts on
  a broadcast-filtering LAN there is still no fallback — check the firewall
  (`sudo ufw allow 47820/udp`) and that all clients share a subnet.
- Announcements carry the host's primary outbound IPv4 (best-effort route
  lookup). Multi-homed hosts announce one address; peers on the "wrong"
  interface won't be reachable.
- The discovery socket binds `0.0.0.0:47820` with `SO_REUSEADDR`/`SO_REUSEPORT`
  so multiple clchat instances on one machine coexist.
- Codes are bearer secrets within the LAN: anyone who learns a code can join
  (rooms) or take a free slot in a capped room. No authentication — treat
  codes like passwords and don't post them publicly.
- Messages are plain JSON over TCP — fine for a trusted LAN, not for hostile
  networks.
- Chat text is capped at 4 KiB per message; frames at 256 KiB; member rosters
  at 64 for rooms.

## Tests

`cargo test` runs unit tests (codes, capacity parsing, protocol
round-trip/framing, capacity admission, state transitions) plus loopback
integration tests covering the full flow: username → create (unlimited,
private cap-2, and custom-limit rooms) → discovery join → chat →
`CHANNEL_FULL` rejection → zero-member teardown.
