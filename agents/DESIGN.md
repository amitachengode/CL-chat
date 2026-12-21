# clchat — Design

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
  is destroyed: TCP listener aborted, announcements stop, state purged — no
  stale resurrection. A fresh join attempt then fails (refused / `BadCode`).
- A hosted channel may outlive its creator if peers remain connected; it dies
  with the process otherwise.

## Visual Style

Minimalist monochrome palette (white/gray) with restrained status accents:
connected = green, error = red, unread = yellow, self/away = dim. Monospace,
compact blocks, no heavy chrome.
