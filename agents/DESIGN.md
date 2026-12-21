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
PromptUsername -> ChannelSelect -> Chat
```

1. **PromptUsername** — centered prompt; 1–32 chars, stored as the nickname used
   in handshakes and chat messages.
2. **ChannelSelect** — menu: *Create Room Chat* (unlimited), *Create Private
   Chat (max 2)*, *Create Room with Limit…* (numeric capacity prompt),
   *Join by Code*. The limit prompt accepts a positive integer or
   blank/`0`/`none`/`unlimited` for uncapped; invalid input is rejected with a
   status message.
3. **Chat** — unified chat surface for every room. The status bar shows the
   badge (`PRIVATE` when capacity is exactly 2, else `ROOM`), the immutable
   code, occupancy (`cur/cap` or `cur/∞`), and connection status.

## Room Model (unified capacity)

There is **one channel kind: the room**, with an optional participant limit
`max_capacity: Option<u16>` chosen at creation and immutable for the room's
lifetime (like its code). The former separate P2P mode was consolidated — a
"private chat" is simply a room with `max_capacity = 2`.

- **Unlimited rooms** (`max_capacity = None`): multi-peer 1-to-N chat, code
  `RM-XXXX-XXX`. Still bounded by a hard resource ceiling (`ROOM_CAP = 64`)
  purely to limit resource usage; excess joiners get `ChannelFull`.
- **Capped rooms** (`Some(n)`): at most `n` members; the `n`+1-th joiner is
  rejected during the handshake with `CHANNEL_FULL` without mutating
  membership. `n = 2` is the private-chat preset.
- **Code prefix** is cosmetic: rooms with exactly capacity 2 get `P2-XXXX-XXX`
  so private invites are recognizable; everything else gets `RM-`. Both
  prefixes parse identically — the prefix carries no protocol meaning.
- Capacity is enforced **atomically** in `validate_handshake`: admission is
  checked before the member is inserted, so a rejected join mutates nothing
  and existing connections are untouched.

## Discovery & Handshake

- Every running channel periodically announces itself over **UDP broadcast**
  (default port `47820`) with `channel_id`, `code_hash`, `max_capacity`, TCP
  `addr:port`, and `member_count`.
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
  length-prefixed JSON. `HandshakeReq` (version + code + nickname) →
  `HandshakeAck` (member id + member roster + `max_capacity`) or
  `HandshakeReject` with reason `BadVersion`, `BadCode`, `ChannelFull`, or
  `ChannelDestroyed`.
- Connection codes are prefix-tagged (`RM-` unlimited, `P2-` private/cap-2),
  human-typable, drawn from an unambiguous alphabet (no `0/O`, `1/I/L`):
  7 chars ≈ 3.4e10 combinations.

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
connected = green, error = red, unread = yellow, self = cyan. Monospace,
compact blocks, no heavy chrome.

### Message Layout (`src/ui/layout.rs`, `src/ui/theme.rs`)

Self vs. peer messages are rendered as guttered cards — `▎ [name]` header,
word-wrapped body, `▎ HH:MM` footer — with the sender name colored (cyan for
self, muted deterministic palette for peers) and never heavy row fills.
Placement is capacity-aware:

- **`max_capacity == 2` (private room):** self messages right-align to a
  bubble capped at ~65% of the viewport width; peer messages stay left.
- **Group rooms (`None` or `> 2`):** unified left-aligned stream; consecutive
  messages from the same sender suppress the repeated `name:` label, and each
  sender gets a deterministic muted color (`theme::sender_color`).
- **Narrow viewports (< ~48 columns of message width, i.e. terminals under
  ~72 columns):** bubbles are disabled and everything falls back to
  full-width left-aligned text.
- System/join/leave notices render muted and centered.

`/align` (alias `/layout`) cycles the layout: `split` (default — self right,
peers left in every room) → `stream` → `auto` (capacity-aware: split only in
2-person rooms). Message bodies are word-wrapped against
the width remaining after the prefix *before* right-aligned offsets are
computed, so wrapped blocks never clip or overflow.
