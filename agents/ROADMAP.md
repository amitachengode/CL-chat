# clchat — Roadmap

## v0.1 — Scaffold & Foundations

- [x] `agents/` documentation (`AGENT.md`, `DESIGN.md`, `ROADMAP.md`, `CHANGELOG.md`)
- [x] Cargo project scaffold (`tokio`, `ratatui`, `crossterm`, `serde`, `serde_json`, `rand`, `uuid`, `tracing`)
- [x] Terminal guard (RAII + panic hook) in `src/main.rs`
- [x] Username prompt (`PromptUsername`)
- [x] Connection-code generator/parser/hasher (`src/net/code.rs`)

## v0.2 — LAN Transport & Chat

- [x] LAN UDP discovery (announcements + code resolution)
- [x] TCP handshake/framing (`Envelope`, length-prefixed JSON)
- [x] Room Chat (1-to-N fan-out)
- [x] Peer-to-Peer Chat with 2-peer capacity cap (`CHANNEL_FULL`)
- [x] ChannelSelect menu + join-by-code flow
- [x] Chat TUI: status bar, peer sidebar, scrollable history, input bar
- [x] Slash commands: `/code` `/peers` `/nick` `/leave` `/clear` `/help` `/quit`

## v0.3 — Lifecycle & Polish

- [x] Ephemeral zero-peer teardown + grace-period eviction
- [x] Unread markers, timestamps, status accents
- [x] Integration tests over loopback (P2P cap, room fan-out, teardown)
- [x] README with multi-terminal instructions + LAN/firewall notes
- [x] Network actor modularization (`src/net/manager/` split by role)
- [x] Unified room model with optional `max_capacity` (P2P consolidated into capped rooms)
- [x] Capacity-aware message alignment + sender colors (`/align` toggle, `src/ui/layout.rs`)
- [x] Guttered chat cards with per-sender background tints
- [x] Scroll system: PageUp/Down, arrows, mouse wheel, scroll anchoring + unread badge
- [x] Custom (vanity) connection codes with collision checks
- [x] Orphan re-hosting: rooms survive host process death (rank-staggered recovery)
- [x] Echo Chamber: code-less LAN lobby (probe, deterministic tie-break, flood guards)
- [x] `/ignore` + `/unignore` local peer muting; `--echo` CLI flag
