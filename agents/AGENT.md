# clchat — Agent Guide

LAN-only terminal chat client/server written in Rust (`tokio` + `ratatui` + `crossterm`).

## Build & Verification

```sh
cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test
```

Run the TUI with `cargo run`. See `README.md` for multi-terminal test instructions.

## Hard Architecture Rules

- **Never mix `ratatui` rendering with network I/O.** The TUI renders synchronously;
  all networking lives in a dedicated tokio actor (`src/net/manager/`). UI and
  network communicate **only** through bounded `tokio::sync::mpsc` channels.
- **Always restore terminal state** (raw mode, alternate screen, cursor visibility)
  via an RAII guard *and* a panic hook installed before the alternate screen is
  entered (`src/main.rs`).
- **Protocol types and version checks are isolated in `src/net/protocol.rs`.**
  Other modules must not redefine wire types.
- **Pure, testable functions** are required for connection-code validation
  (`src/net/code.rs`), command parsing (`src/app.rs`), and state transitions
  (e.g. channel admission in `src/net/channel.rs`). No I/O inside these helpers.
- **A channel's connection code is immutable for its entire lifetime.** It is
  generated once at creation and can never be rotated or mutated afterwards.
- **When `active_peers == 0`** (after the grace period on abrupt disconnects),
  the channel must be destroyed completely: listener shut down, UDP announcements
  stopped, channel state purged. No stale resurrection.
- **Cross-platform by default.** clchat targets Windows, macOS, and Linux.
  Never use Unix-only APIs (`std::os::unix`, `termios`, `libc`, `signal`)
  without a `#[cfg]` gate and a portable fallback; prefer `crossterm`,
  `socket2`, `std::env::temp_dir`, and env-var-based paths over hardcoded
  Unix locations (`$HOME`, `/tmp`, `XDG_*`). Keyboard/mouse handling must
  degrade gracefully where the terminal lacks the feature (e.g. no mouse
  reporting → keyboard scrolling must still work).

## Git Conventions

- **Commit after each logical change.** Every completed fix, feature, or
  refactor gets its own Conventional Commit before moving on to the next task —
  do not batch unrelated changes into one commit.
- **Conventional Commits**: `feat:`, `fix:`, `refactor:`, `docs:`, `test:` prefixes.
- **SemVer tags** for releases (`v0.1.0`, `v0.2.0`, ...).

## Release Procedure

CI (`.github/workflows/ci.yml`) runs fmt + clippy + tests on Linux,
Windows, and macOS for every push/PR. Releases are automated:

1. Ensure `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test` is green.
2. Move `agents/CHANGELOG.md` `[Unreleased]` entries under a new `## [X.Y.Z] - YYYY-MM-DD` heading.
3. Bump `version` in `Cargo.toml` (SemVer: breaking wire/protocol or UX changes → minor+; the wire protocol version in `src/net/protocol.rs` is tracked separately).
4. Commit (`chore: release vX.Y.Z`), tag `vX.Y.Z`, push commit + tag.
5. `.github/workflows/release.yml` verifies the tag matches `Cargo.toml`,
   builds release binaries for linux-x86_64, windows-x86_64,
   macos-aarch64, and macos-x86_64, and publishes a GitHub release with
   the matching CHANGELOG section as notes. Watch it with
   `gh run watch` / `gh release view vX.Y.Z`.
6. Manual fallback (only if CI is unavailable): `cargo build --release`
   and `gh release create vX.Y.Z --title "vX.Y.Z" --notes-file <notes> <binary>`.

## Doc Hygiene

- Keep `agents/ROADMAP.md` checkboxes and `agents/CHANGELOG.md` updated as
  milestones complete. `CHANGELOG.md` follows Keep a Changelog.
