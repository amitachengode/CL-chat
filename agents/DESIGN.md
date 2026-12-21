# clchat — Design

## Architecture

```
TUI (app.rs state machine + ui.rs rendering)
   |  bounded tokio::sync::mpsc only
   v
net::manager — single tokio actor (no locks, serialized state)
   |-- mod.rs      public API (NetCommand/NetEvent/NetConfig), Actor core,
   |               command dispatch, inbound dispatch, periodic sweep
   |-- host.rs     channel hosting: accept, handshake validation, member
   |               frames, rate limiting, member removal, channel destroy
   |-- client.rs   outbound side: join by code/direct, send chat, leave,
   |               client handshake/frame handling
   |-- announce.rs discovery cache, pending-join resolution, announcement
   |               fan-out (UDP broadcast + same-host file registry)
   `-- tasks.rs    spawned connection tasks (accept loop, per-conn reader,
                   writer, client connect/join waiter) — socket I/O only,
                   report to the actor via `Inbound`
```

**Why a single actor:** a LAN chat has a handful of channels and ≤64 members
per room — per-channel actors or a service mesh would add coordination
complexity for zero benefit. One actor serializes all state transitions
(channels, rosters, pending joins, heartbeats) so races are impossible by
construction. The actor is split into submodules by *role* (host / client /
discovery / io-tasks) to keep each file focused; all `impl Actor` blocks share
the same private state.

Connection tasks never touch actor state — they only send `Inbound` messages
and are aborted via their `JoinHandle`s on teardown.

## Onboarding Flow

```
PromptUsername -> ChannelSelect -> RoomChat | P2pChat
```

1. **PromptUsername** — centered prompt; 1–32 chars, stored as the nickname used
   in handshakes and chat messages.
2. **ChannelSelect** — menu: *Create Room Chat*, *Create P2P Chat*, *Join by Code*.
   "Join by Code" switches to a code-entry sub-state.
3. **RoomChat / P2pChat** — identical chat surface; only the mode badge differs.

## Channel Modes

- **Room Chat (1-to-N):** multi-peer LAN channel, one immutable code
  (`RM-XXXX-XXX`). Members are capped at a generous bound (64) purely to limit
  resource usage; excess joiners get `ChannelFull`.
- **Peer-to-Peer (1-to-1):** strict 2-participant cap, immutable code
  (`P2-XXXX-XXX`). The 3rd+ joiner is rejected during the handshake with
  `CHANNEL_FULL`.

## Discovery & Handshake

- Every running channel periodically announces itself over **UDP broadcast**
  (default port `47820`) with `channel_id`, `code_hash`, `mode`, TCP `addr:port`,
  and `member_count`.
- **Same-host fallback:** announcements are also written as owner-prefixed
  JSON files to a shared local registry (`$XDG_RUNTIME_DIR/clchat`,
  `~/.clchat`, or `CLCHAT_DISCOVERY_DIR`), so multiple clchat instances on one
  machine discover each other when broadcast/multicast is filtered. Files
  carry timestamps, are refreshed every sweep, and are ignored/deleted when
  stale; each instance only manages its own files.
- The joiner types a code; the client normalizes it (trim, case-insensitive),
  hashes it, and passively listens for a matching announcement — **no manual IP
  entry**. On match it connects over framed TCP.
- Handshake (`src/net/protocol.rs`): versioned `Envelope`, 4-byte big-endian
  length-prefixed JSON. `HandshakeReq` → `HandshakeAck` (member id + member
  roster) or `HandshakeReject` with reason `BadVersion`, `BadCode`,
  `ChannelFull`, or `ChannelDestroyed`.
- Connection codes are mode-prefixed, human-typable, drawn from an unambiguous
  alphabet (no `0/O`, `1/I/L`): 7 chars ≈ 3.4e10 combinations.

## Ephemeral Lifecycle

- Every connection sends `Heartbeat` frames; any inbound frame refreshes
  `last_seen`. Members silent beyond the timeout are evicted.
- Clean `Leave` frames remove members immediately.
- When the last member leaves or times out (grace period elapsed), the channel
  is destroyed: TCP listener aborted, announcements stop (UDP + registry file
  removed immediately), announcement cache purged, pending joins for that code
  fail with `ChannelDestroyed`. A fresh join attempt then reports *no channel
  found*.
- A hosted channel may outlive its creator if peers remain connected; it dies
  with the process otherwise.

## Visual Style

Minimalist monochrome palette (white/gray) with restrained status accents:
connected = green, error = red, unread = yellow, self/away = dim. Monospace,
compact blocks, no heavy chrome.
