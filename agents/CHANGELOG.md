# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Optional `max_capacity` on room creation: unlimited by default, a "private
  chat (max 2)" preset, or an arbitrary limit via a new capacity prompt
  (blank/`0`/`none`/`unlimited` = uncapped). Occupancy shown in the status bar
  (`cur/cap` or `cur/∞`); `P2-` codes mark capacity-2 rooms.
- Project scaffold with `agents/` documentation (AGENT, DESIGN, ROADMAP, CHANGELOG).
- Connection-code generation, parsing, normalization, and hashing (`src/net/code.rs`).
- Versioned wire protocol with length-prefixed JSON framing (`src/net/protocol.rs`).
- LAN UDP broadcast discovery (`src/net/discovery.rs`) and TCP transport (`src/net/transport.rs`).
- Network actor: channel lifecycle, handshake validation, heartbeats, grace-period eviction, zero-peer teardown (`src/net/manager.rs`).
- Application state machine and slash commands (`src/app.rs`).
- Ratatui/crossterm TUI with terminal-state guard (`src/ui/`, `src/main.rs`).
- Unit tests (codes, protocol, framing, capacity) and loopback integration tests (`tests/integration.rs`).
- README with multi-terminal instructions and LAN/firewall notes.
- Same-host discovery fallback: per-instance JSON announcement files in a shared
  local registry (`CLCHAT_DISCOVERY_DIR`, `$XDG_RUNTIME_DIR/clchat`, or
  `~/.clchat`), so multiple instances on one machine find each other even when
  UDP broadcast/multicast is filtered.
- Chat input cursor movement (arrow keys, Home/End, insert mid-string).
- Chat messages render as guttered cards (`▎ [name]` / body / `▎ HH:MM`)
  for both sent and received messages; sender names are colored (cyan self,
  muted per-sender palette for peers).
- Capacity-aware message layout: right-aligned self cards in split mode
  (~65% width cap, disabled only on very narrow terminals), unified
  left-aligned stream in stream mode, centered system notices, and a
  `/align` (`/layout`) toggle cycling split (default) → stream → auto.
  `src/ui.rs` split into `src/ui/{mod,layout,theme}.rs` with pure,
  unit-tested layout planning.

### Fixed

- Channel-select footer overlapped the menu list; it now renders in its own row.
- Long chat messages overflowed the viewport; messages are now word-wrapped.
- Sidebar/control characters in nicknames and chat text are sanitized; chat text
  is truncated server-side and per-member rate limiting added.
- A superseded pending join could resolve to the wrong channel; new joins now
  cancel stale pending joins.
- Destroyed channels left stale discovery cache entries, so retrying a dead code
  produced "connection refused"; the announcement cache is now purged on
  destroy and pending joins fail fast with `ChannelDestroyed`.
- Registry files are owner-prefixed so concurrent instances sharing the
  directory no longer delete each other's announcements.

### Changed

- **Unified room model:** the separate P2P mode was consolidated into rooms
  with `max_capacity`. `ChannelMode` removed from the wire protocol
  (`PROTOCOL_VERSION` bumped to 2); `HandshakeReq` drops `mode`,
  `HandshakeAck` and discovery `Announcement`s carry `max_capacity` instead.
  `AppState::RoomChat`/`P2pChat` merged into `AppState::Chat`.
- Network actor split into `src/net/manager/` submodules by role —
  `mod.rs` (public API, actor core, sweep), `host.rs` (channel hosting,
  handshake, members, teardown), `client.rs` (joins, chat, leave),
  `announce.rs` (discovery fan-out), `tasks.rs` (spawned connection I/O).
  Same single-actor architecture; no behavior change.
