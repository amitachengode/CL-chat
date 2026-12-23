# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2026-12-23

### Added

- Protocol v4: server-authoritative nicknames. The host rewrites every chat
  frame's `nickname` to the roster name (no impersonation, no oversized
  names), and `/nick` now propagates for real via a new `SetNick` envelope +
  `SystemKind::Nick` roster update instead of only changing local echo text.
- Connect-generation counter: handshake results from connect attempts that
  were superseded mid-flight (join/create/leave/cancel) are dropped, fixing
  a race where a slow connect could silently rejoin a channel after `/leave`.
- Multi-line chat input: Shift+Enter (or Alt+Enter / Ctrl+J) inserts a
  newline instead of submitting. The input bar word-wraps and grows up to 6
  rows (scrolling to keep the cursor visible), and multi-line messages keep
  their line breaks end-to-end — message cards render one body row per line.
- clchat now **re-launches itself in a fresh terminal window by default**
  and exits the launcher process. Platform detection: `$TERMINAL`, then
  konsole/gnome-terminal/alacritty/wezterm/kitty/foot/xterm/etc. on Linux,
  Terminal.app via AppleScript on macOS, `wt`/`cmd /c start` on Windows.
  `--no-window`/`--inline` forces running in place; `--new-window`/
  `--new-terminal`/`-n` remain as explicit aliases. A `CLCHAT_INNER` env
  marker prevents infinite re-launch recursion, and when no emulator is
  available it falls back to inline running (headless/SSH unaffected).
- Mouse-wheel scrolling now works: the app enables crossterm mouse capture
  (and keyboard-enhancement disambiguation so Shift+Enter reports its
  modifier on supporting terminals). PageUp/PageDown/arrow keys still
  scroll; `/help` documents both.
- **Vertical scrolling actually works now**: `Paragraph::scroll` takes a
  `(y, x)` tuple but the chat passed `(0, scroll_up)`, so every scroll
  panned the messages *horizontally* instead of vertically. Fixed to
  `(scroll_up, 0)` — verified PageUp/PageDown/wheel now move through
  history correctly on all terminals (keyboard scrolling needs no mouse
  support; horizontal wheel codes map onto the vertical axis for
  axis-swapped devices).

### Fixed

- Post-release audit: chat `nickname` is now length-capped server-side like
  `text` (a hostile peer could previously broadcast an uncapped nickname that
  every client stored per rendered line).
- `registry_scan_loop` used a timestamp frozen at startup, so registry file
  ages and announcement freshness were never re-evaluated — files are now
  aged against a per-pass `now`, and implausibly large (`>64 KiB`) registry
  files are skipped instead of loaded into memory.
- Orphan re-hosting now keeps remote collision checks enabled: the dead
  host's announcements are already excluded by embedded-`ts` freshness, while
  a *live* re-host by another survivor correctly blocks a duplicate channel
  (split-brain). Non-zero ranks also get a per-rank stagger after the
  fallback delay so survivors don't re-host in the same window.
- `/ignore` self-match bug: `MembersChanged` no longer overwrites our roster
  nickname with the raw username unless `/nick` was actually used — the
  server-assigned display name (echo `name-2` dedup) is authoritative, and the
  old overwrite could make `/ignore <name>` match our own member id.
- `ChannelDestroyed` is only handled when it refers to the channel being
  viewed (hosted channels we already left no longer trigger spurious
  "echo chamber closed" / "channel destroyed" messages).
- Channels that never complete a handshake are destroyed after a 10s grace
  period — a failed create/self-join previously leaked a listener and its
  announcements for the app's lifetime.
- Esc (`CancelJoin`) now also aborts an in-flight Echo Chamber probe instead
  of letting it resolve into a join anyway.
- Announcement freshness constant unified in `discovery.rs`
  (`ANNOUNCE_FRESH_SECS`) and shared by the manager, `registry_has_code`, and
  echo beacon checks; `/code` reports "echo chamber (no code)"; menu `j`/`k`
  navigation ignores Ctrl-modified keys.

## [0.2.0] - 2026-12-23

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
- Per-sender card backgrounds (dark cyan self, muted palette per peer).
- Scroll system: PageUp/PageDown, arrow keys, and mouse-wheel scrolling with
  display-row anchoring and an unread badge.
- Custom (vanity) connection codes: 3–32 char slugs with reserved-prefix and
  `ECHO` protection, remote + registry collision checks.
- Orphan re-hosting: rooms survive host process death via rank-staggered
  recovery — lowest survivor re-hosts with the same code, others rejoin.
- **Echo Chamber**: zero-code LAN lobby — UDP probe window, deterministic
  `(created_at_ms, node_id)` join-or-create and split-brain tie-break,
  `ECHO` status badge, forced stream layout, `--echo` flag, 5 msg/2 s rate
  limit, deterministic nickname dedup (`-2`, `-3`, …), and `/ignore` +
  `/unignore` local peer muting.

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
- Host process death no longer strands room members: survivors rejoin or
  re-host automatically instead of reporting "connection lost".
- Orphan recovery could never re-host generated `RM-`/`P2-` codes because
  re-hosting validated them as custom slugs; it now uses `code::parse`.
- Actor shutdown now deletes its own registry announcement files so peers
  don't try to join dead addresses during the registry TTL window.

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
- `PROTOCOL_VERSION` bumped to 3: `HandshakeAck` gained `is_echo`,
  announcements gained `kind`/`echo` metadata, and the discovery socket
  carries `EchoProbe` packets.
