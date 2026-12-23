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
   |               client handshake/frame handling, orphan-room recovery
   |-- echo.rs     Echo Chamber: probe window, join-or-create decision,
   |               split-brain tie-break, echo channel creation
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
   *Create Room with Custom Code…* (vanity slug + optional limit),
   *Join by Code*, *Echo Chamber (LAN Lobby)*. The limit prompt accepts a
   positive integer or blank/`0`/`none`/`unlimited` for uncapped; invalid
   input is rejected with a status message. `clchat --echo` skips the menu
   and joins the Echo Chamber right after the username prompt.
3. **Chat** — unified chat surface for every room. The status bar shows the
   badge (`ECHO`, `PRIVATE` when capacity is exactly 2, else `ROOM`), the
   immutable code (omitted for Echo), occupancy (`cur/cap` or `cur/∞`), and
   connection status.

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

## Custom (vanity) Codes

Room creators can pick their own connection code via *Create Room with
Custom Code…*: a 3–32 char slug of `A-Z`/`0-9`/`-` (alphanumeric at both
ends, no double hyphens) after normalization. The reserved `RM-`/`P2-`
prefixes belong to generated codes, and the `ECHO` sentinel is reserved for
the Echo Chamber — neither can be claimed as a vanity code. Custom codes are
collision-checked against locally hosted channels, fresh LAN announcements,
and same-host registry files before the listener binds; the code is then
immutable like any other. Orphan re-hosting reuses `code::parse` (which
accepts generated codes verbatim) so a re-hosted room keeps its exact code.

## Echo Chamber (LAN lobby)

A zero-code, LAN-wide chat room for open lobbies — no connection code, no
capacity cap, deterministic membership.

- **Probe → join-or-create** (`JoinEcho`, ~1200 ms window): the actor
  broadcasts an `EchoProbe` packet; hosts answer with their beacon
  (`kind: Echo` announcement carrying `echo: {created_at_ms, node_id}`). Beacons
  also arrive via the normal announcement stream (UDP every interval +
  same-host registry). At the deadline the actor joins the candidate with
  the smallest `(created_at_ms, node_id)` — or creates and starts beaconing
  a chamber locally when the LAN is silent.
- **Split-brain tie-break:** two chambers created simultaneously both
  beacon; each host compares `(created_at_ms, node_id)` and the loser
  destroys its listener, stops beaconing, and re-probes — landing in the
  winner's chamber. Members of the losing chamber see their connections
  drop and re-probe on their own side, so the whole partition converges.
- **Freshness guard:** beacons older than ~5 s (`ann.ts`) are ignored, so a
  dead host's lingering registry file can't win candidacy or trigger a
  migration to a dead address. Failed echo joins (stale beacon) re-probe up
  to twice before surfacing `JoinFailed`.
- **Identity:** the chamber uses the fixed sentinel code `ECHO` (never
  shown in the UI, reserved from room creation) and reports `is_echo` in
  `HandshakeAck` (protocol v4).
- **Flood protection:** per-member sliding-window rate limit of 5 messages
  per 2 s (rooms keep 10/s) plus the existing 4 KiB payload cap; excess
  messages are dropped with a "slow down" system notice, never a disconnect.
- **Nickname dedup:** duplicate join names get a deterministic `-2`, `-3`, …
  suffix at handshake time (case-insensitive) instead of rejection.
- **Authoritative nicknames (v4):** the host rewrites every chat frame's
  `nickname` to the member's roster name, so peers can't impersonate each
  other or smuggle oversized names. `/nick` sends `SetNick`; the host
  sanitizes + dedups it, updates the roster, and broadcasts
  `SystemKind::Nick` so every client's member list stays in sync.
- **Recovery:** an echo client's unexpected disconnect re-runs the probe
  (there is no stable host to re-host for), converging on whatever chamber
  is live — including a freshly formed one after total churn.
- **UI:** `ECHO` status badge with `N/∞` occupancy and no code, forced
  unified stream layout regardless of `/align`, and `/ignore` +
  `/unignore <name>` for locally muting noisy peers (matched by member id
  and nickname, session-local).

## Discovery & Handshake

- Every running channel periodically announces itself over **UDP broadcast**
  (default port `47820`) with `channel_id`, `code_hash`, `max_capacity`, TCP
  `addr:port`, and `member_count`.
- **Same-host fallback:** announcements are also written as owner-prefixed
  JSON files to a shared local registry (`$XDG_RUNTIME_DIR/clchat` on Linux,
  `%LOCALAPPDATA%\clchat` on Windows, `~/.clchat` elsewhere, or
  `CLCHAT_DISCOVERY_DIR`), so multiple clchat instances on one
  machine discover each other when broadcast/multicast is filtered. Files
  carry timestamps, are refreshed every sweep, and are ignored/deleted when
  stale; each instance only manages its own files.
- **Platform scope:** discovery and transport are **IPv4-only** (UDP
  broadcast `255.255.255.255` + TCP on `0.0.0.0`). This covers typical LANs
  on Windows/macOS/Linux, but not IPv6-only networks. Under **WSL2** the
  VM's NAT means broadcast never reaches the Windows host or LAN — run
  clchat on the Windows side or use the same-host registry within one WSL
  instance.
- The joiner types a code; the client normalizes it (trim, case-insensitive),
  hashes it, and passively listens for a matching announcement — **no manual IP
  entry**. On match it connects over framed TCP.
- Handshake (`src/net/protocol.rs`): versioned `Envelope`, 4-byte big-endian
  length-prefixed JSON. `HandshakeReq` (version + code + nickname) →
  `HandshakeAck` (member id + member roster + `max_capacity` + `is_echo`) or
  `HandshakeReject` with reason `BadVersion`, `BadCode`, `ChannelFull`, or
  `ChannelDestroyed`. Mid-session `SetNick` frames carry rename requests;
  the host answers with a `System(Nick)` roster update.
- **Connect generations:** every client connect attempt is tagged with a
  generation counter bumped on join/create/leave/cancel. Handshake results
  from superseded generations are dropped, so a slow connect can't resurrect
  a channel the user already left.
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
- **Orphan re-hosting:** if our connection drops unexpectedly (host process
  exited, network blip), surviving members auto-recover instead of seeing
  "connection lost". Rank-staggered by roster position, the lowest survivor
  re-hosts the room with the *same immutable code* once no fresh
  announcement appears (non-zero ranks wait ~5 s first in case the dead host
  held rank 0); everyone else rejoins through normal discovery. Recovery
  gives up after ~60 s and only then reports `Disconnected`. `CLCHAT_ORPHAN_DEBUG=1`
  prints step-by-step diagnostics to stderr.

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

Each chat card also gets a **sender-tinted background**: self messages use a
dark cyan fill, peers a dark variant of their deterministic palette color —
the tint spans the full message-area width on every card row.

### Scrolling

- `PageUp`/`PageDown` scroll 10 display rows, `↑`/`↓` scroll 1, mouse wheel
  scrolls ~3 rows per notch (SGR mouse events in `main.rs`).
- `scroll_up` counts *display rows* hidden below the viewport; when new
  messages arrive while scrolled up, the offset grows by each line's rendered
  height (`chat_line_height` re-plans the line at the current width) so the
  visible region stays anchored, and an `· N new` unread badge appears.
- `End`/`Ctrl+End` returns to the tail and clears the unread count.
