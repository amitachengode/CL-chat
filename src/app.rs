//! Application state machine and slash commands.
//!
//! Pure UI-facing logic: the app never touches sockets. It sends
//! [`NetCommand`]s into the network actor and consumes [`NetEvent`]s.

use std::collections::HashSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::net::code;
use crate::net::manager::{JoinError, NetCommand, NetEvent};
use crate::net::protocol::{MemberInfo, RejectReason};
use crate::ui::layout::AlignMode;

/// Top-level screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    PromptUsername,
    ChannelSelect,
    /// Unified room chat — capacity (`max_capacity`) distinguishes private
    /// (2) and group rooms; there is no separate P2P mode anymore.
    Chat,
}

impl AppState {
    pub fn is_chat(self) -> bool {
        matches!(self, AppState::Chat)
    }
}

/// What a chat-history line represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    Chat,
    System,
    Local,
    Error,
}

#[derive(Debug, Clone)]
pub struct ChatLine {
    pub kind: LineKind,
    pub ts: u64,
    /// Message body only for `Chat` lines (sender info lives in the fields
    /// below); full display text for all other kinds.
    pub text: String,
    /// Sender nickname for `Chat` lines.
    pub sender: Option<String>,
    /// Sender member id — used for coloring and grouping.
    pub sender_id: Option<Uuid>,
    /// True when this message was sent by ourselves. Stored at arrival time
    /// so rejoining (which assigns a fresh member id) doesn't restyle our
    /// old messages as peer messages.
    pub is_self: bool,
}

/// Everything the chat screen needs.
#[derive(Debug, Default)]
pub struct ChatState {
    /// Participant limit of the active room; `None` = unlimited.
    pub max_capacity: Option<u16>,
    /// True while the active channel is the Echo Chamber lobby.
    pub is_echo: bool,
    pub code: String,
    /// Transient status shown in the status bar ("connecting…", "connected"…).
    pub status: String,
    pub connected: bool,
    pub members: Vec<MemberInfo>,
    pub self_id: Option<Uuid>,
    pub lines: Vec<ChatLine>,
    pub input: String,
    /// Byte index of the input cursor within `input`.
    pub cursor: usize,
    /// How many lines the viewport is scrolled up from the bottom.
    pub scroll_up: u16,
    /// Messages that arrived while scrolled up.
    pub unread: usize,
}

impl ChatState {
    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = prev_boundary(&self.input, self.cursor);
        self.input.drain(prev..self.cursor);
        self.cursor = prev;
    }

    fn delete_forward(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let next = next_boundary(&self.input, self.cursor);
        self.input.drain(self.cursor..next);
    }

    fn cursor_left(&mut self) {
        self.cursor = prev_boundary(&self.input, self.cursor);
    }

    fn cursor_right(&mut self) {
        if self.cursor < self.input.len() {
            self.cursor = next_boundary(&self.input, self.cursor);
        }
    }

    fn cursor_home(&mut self) {
        self.cursor = 0;
    }

    fn cursor_end(&mut self) {
        self.cursor = self.input.len();
    }
}

fn prev_boundary(s: &str, idx: usize) -> usize {
    s[..idx]
        .char_indices()
        .next_back()
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn next_boundary(s: &str, idx: usize) -> usize {
    s[idx..]
        .chars()
        .next()
        .map(|c| idx + c.len_utf8())
        .unwrap_or(s.len())
}

/// Strip control characters (terminal escape injection defense). Peer-supplied
/// text is never rendered raw.
pub fn sanitize(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// Like [`sanitize`] but preserves `'\n'` — used for chat message bodies so
/// multi-line messages keep their line breaks.
pub fn sanitize_multiline(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect()
}

/// Parsed slash command (pure — unit tested).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashCommand {
    Code,
    Peers,
    Nick(Option<String>),
    Leave,
    Clear,
    /// Cycle the message layout: auto → split → stream.
    Align,
    /// Hide a peer's messages locally: `/ignore <name>`.
    Ignore(Option<String>),
    /// Stop hiding a peer: `/unignore <name>`.
    Unignore(Option<String>),
    Help,
    Quit,
    Unknown(String),
}

/// Parse input starting with `/`. Returns `None` for normal chat text.
pub fn parse_slash(input: &str) -> Option<SlashCommand> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        return None;
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let cmd = parts.next().unwrap_or("").to_ascii_lowercase();
    let rest = parts.next().unwrap_or("").trim();
    Some(match cmd.as_str() {
        "/code" => SlashCommand::Code,
        "/peers" => SlashCommand::Peers,
        "/nick" => SlashCommand::Nick(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "/leave" => SlashCommand::Leave,
        "/clear" => SlashCommand::Clear,
        "/align" | "/layout" => SlashCommand::Align,
        "/ignore" => SlashCommand::Ignore(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "/unignore" => SlashCommand::Unignore(if rest.is_empty() {
            None
        } else {
            Some(rest.to_string())
        }),
        "/help" => SlashCommand::Help,
        "/quit" | "/exit" => SlashCommand::Quit,
        other => SlashCommand::Unknown(other.to_string()),
    })
}

const MAX_INPUT: usize = 1024;
const MAX_NICK: usize = 32;
const MAX_LINES: usize = 1000;
const MENU: [&str; 6] = [
    "Create Room Chat",
    "Create Private Chat (max 2)",
    "Create Room with Limit…",
    "Create Room with Custom Code…",
    "Join by Code",
    "Echo Chamber (LAN Lobby)",
];

/// Error returned by [`parse_capacity`] for unparseable input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidCapacity;

/// Parse the optional capacity entered at the "Create Room with Limit…"
/// prompt. Blank, `0`, `none`, or `unlimited` mean uncapped (`Ok(None)`);
/// a positive integer means `Some(n)`. Anything else is an error.
pub fn parse_capacity(input: &str) -> Result<Option<u16>, InvalidCapacity> {
    let t = input.trim().to_lowercase();
    if t.is_empty() || t == "none" || t == "unlimited" || t == "inf" || t == "∞" {
        return Ok(None);
    }
    match t.parse::<u16>() {
        Ok(0) => Ok(None),
        Ok(n) => Ok(Some(n)),
        Err(_) => Err(InvalidCapacity),
    }
}

pub struct App {
    pub state: AppState,
    /// Current nickname (set at username prompt, changeable via /nick).
    pub username: String,
    pub username_input: String,
    /// Status line shown on the ChannelSelect screen.
    pub select_status: String,
    pub menu_index: usize,
    /// True while the "Join by Code" entry field is active.
    pub entering_code: bool,
    pub code_input: String,
    /// True while the "Create Room with Limit…" capacity field is active.
    pub entering_capacity: bool,
    pub capacity_input: String,
    /// True while the "Create Room with Custom Code…" field is active.
    pub entering_custom_code: bool,
    pub custom_code_input: String,
    /// Validated custom code awaiting the optional capacity prompt.
    pending_custom_code: Option<String>,
    /// Message-area width in columns, refreshed every frame — used to keep
    /// scroll anchored when new lines arrive while scrolled up.
    pub msg_width: usize,
    /// Message layout preference (`/align`); persists across channels.
    pub layout: AlignMode,
    /// `--echo` CLI flag: jump straight into the Echo Chamber after the
    /// username prompt.
    pub auto_echo: bool,
    /// Member ids hidden via `/ignore` (session-local).
    ignored_ids: HashSet<Uuid>,
    /// Lowercased nicknames hidden via `/ignore` — catches peers we haven't
    /// seen a roster entry for yet.
    ignored_names: HashSet<String>,
    /// True after `/nick`. The server roster keeps the join-time nickname,
    /// so `MembersChanged` only rewrites our entry in that case — otherwise
    /// the server-assigned display name (e.g. echo `name-2` dedup) is
    /// authoritative and must not be overwritten by the pre-dedup username.
    nick_overridden: bool,
    pub chat: ChatState,
    pub quitting: bool,
    net: mpsc::Sender<NetCommand>,
}

impl App {
    pub fn new(net: mpsc::Sender<NetCommand>) -> Self {
        Self {
            state: AppState::PromptUsername,
            username: String::new(),
            username_input: String::new(),
            select_status: String::new(),
            menu_index: 0,
            entering_code: false,
            code_input: String::new(),
            entering_capacity: false,
            capacity_input: String::new(),
            entering_custom_code: false,
            custom_code_input: String::new(),
            pending_custom_code: None,
            msg_width: 80,
            layout: AlignMode::default(),
            auto_echo: false,
            ignored_ids: HashSet::new(),
            ignored_names: HashSet::new(),
            nick_overridden: false,
            chat: ChatState::default(),
            quitting: false,
            net,
        }
    }

    // -- key handling ------------------------------------------------------

    pub fn handle_key(&mut self, key: KeyEvent) {
        if self.quitting {
            return;
        }
        match self.state {
            AppState::PromptUsername => self.key_username(key),
            AppState::ChannelSelect => self.key_select(key),
            AppState::Chat => self.key_chat(key),
        }
    }

    fn key_username(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char(c) if !ctrl(key) && !c.is_control() => {
                if self.username_input.len() < MAX_NICK {
                    self.username_input.push(c);
                }
            }
            KeyCode::Backspace => {
                self.username_input.pop();
            }
            KeyCode::Enter => {
                let name = self.username_input.trim().to_string();
                if name.is_empty() {
                    return;
                }
                self.username = name;
                self.username_input.clear();
                self.state = AppState::ChannelSelect;
                self.select_status = String::new();
                if self.auto_echo {
                    self.auto_echo = false;
                    self.select_status = "joining echo chamber…".into();
                    let _ = self.net.try_send(NetCommand::JoinEcho {
                        nickname: self.username.clone(),
                    });
                }
            }
            _ => {}
        }
    }

    fn key_select(&mut self, key: KeyEvent) {
        if self.entering_capacity {
            match key.code {
                KeyCode::Char(c) if !ctrl(key) && !c.is_control() => {
                    if self.capacity_input.len() < 8 {
                        self.capacity_input.push(c);
                    }
                }
                KeyCode::Backspace => {
                    self.capacity_input.pop();
                }
                KeyCode::Enter => {
                    let input = self.capacity_input.trim().to_string();
                    self.capacity_input.clear();
                    match parse_capacity(&input) {
                        Ok(cap) => {
                            self.entering_capacity = false;
                            let custom = self.pending_custom_code.take();
                            self.start_create(cap, custom);
                        }
                        Err(InvalidCapacity) => {
                            self.entering_capacity = false;
                            self.pending_custom_code = None;
                            self.select_status =
                                "invalid limit — enter a number, 0, or 'unlimited'".into();
                        }
                    }
                }
                KeyCode::Esc => {
                    self.entering_capacity = false;
                    self.capacity_input.clear();
                    self.pending_custom_code = None;
                }
                _ => {}
            }
            return;
        }
        if self.entering_custom_code {
            match key.code {
                KeyCode::Char(c) if !ctrl(key) && !c.is_control() => {
                    if self.custom_code_input.len() < 32 {
                        self.custom_code_input.push(c);
                    }
                }
                KeyCode::Backspace => {
                    self.custom_code_input.pop();
                }
                KeyCode::Enter => {
                    let input = self.custom_code_input.trim().to_string();
                    match code::parse_custom(&input) {
                        Ok(normalized) => {
                            self.custom_code_input.clear();
                            self.entering_custom_code = false;
                            self.pending_custom_code = Some(normalized.clone());
                            // Second step: optional participant limit.
                            self.entering_capacity = true;
                            self.capacity_input.clear();
                            self.select_status =
                                format!("code {normalized} — optional limit (blank = unlimited)");
                        }
                        Err(_) => {
                            self.select_status =
                                "invalid code — 3–32 letters/digits/hyphens".into();
                        }
                    }
                }
                KeyCode::Esc => {
                    self.entering_custom_code = false;
                    self.custom_code_input.clear();
                }
                _ => {}
            }
            return;
        }
        if self.entering_code {
            match key.code {
                KeyCode::Char(c) if !ctrl(key) && !c.is_control() => {
                    if self.code_input.len() < 32 {
                        self.code_input.push(c);
                    }
                }
                KeyCode::Backspace => {
                    self.code_input.pop();
                }
                KeyCode::Enter => {
                    let code = self.code_input.trim().to_string();
                    self.code_input.clear();
                    if code.is_empty() {
                        return;
                    }
                    self.entering_code = false;
                    self.select_status = format!("joining {code}…");
                    let _ = self.net.try_send(NetCommand::JoinChannel {
                        code,
                        nickname: self.username.clone(),
                    });
                }
                KeyCode::Esc => {
                    self.entering_code = false;
                    self.code_input.clear();
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if !ctrl(key) => {
                self.menu_index = (self.menu_index + MENU.len() - 1) % MENU.len();
            }
            KeyCode::Down | KeyCode::Char('j') if !ctrl(key) => {
                self.menu_index = (self.menu_index + 1) % MENU.len();
            }
            KeyCode::Enter => match self.menu_index {
                0 => self.start_create(None, None),
                1 => self.start_create(Some(2), None),
                2 => {
                    self.entering_capacity = true;
                    self.capacity_input.clear();
                    self.pending_custom_code = None;
                    self.select_status = String::new();
                }
                3 => {
                    self.entering_custom_code = true;
                    self.custom_code_input.clear();
                    self.select_status = String::new();
                }
                4 => {
                    self.entering_code = true;
                    self.code_input.clear();
                    self.select_status = String::new();
                }
                _ => {
                    // "Echo Chamber (LAN Lobby)" — no code, probe + auto-join.
                    self.select_status = "joining echo chamber…".into();
                    let _ = self.net.try_send(NetCommand::JoinEcho {
                        nickname: self.username.clone(),
                    });
                }
            },
            KeyCode::Esc => {
                // Abort any join still waiting on discovery.
                let _ = self.net.try_send(NetCommand::CancelJoin);
                self.select_status = String::new();
            }
            _ => {}
        }
    }

    fn key_chat(&mut self, key: KeyEvent) {
        match key.code {
            // Shift+Enter / Alt+Enter insert a newline; plain Enter submits.
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                if self.chat.input.len() < MAX_INPUT {
                    self.chat.insert_char('\n');
                }
            }
            KeyCode::Enter => self.submit_chat_input(),
            // Ctrl+J is the line-feed character in most terminals.
            KeyCode::Char('j') if ctrl(key) => {
                if self.chat.input.len() < MAX_INPUT {
                    self.chat.insert_char('\n');
                }
            }
            KeyCode::Char(c) if !ctrl(key) && !c.is_control() => {
                if self.chat.input.len() < MAX_INPUT {
                    self.chat.insert_char(c);
                }
            }
            KeyCode::Backspace => self.chat.backspace(),
            KeyCode::Delete => self.chat.delete_forward(),
            KeyCode::Left => self.chat.cursor_left(),
            KeyCode::Right => self.chat.cursor_right(),
            KeyCode::Home if ctrl(key) => self.chat.scroll_up = u16::MAX,
            KeyCode::End if ctrl(key) => {
                self.chat.scroll_up = 0;
                self.chat.unread = 0;
            }
            KeyCode::Home => self.chat.cursor_home(),
            KeyCode::End => {
                self.chat.cursor_end();
                self.chat.scroll_up = 0;
                self.chat.unread = 0;
            }
            KeyCode::PageUp => self.scroll_by(10),
            KeyCode::PageDown => self.scroll_by(-10),
            KeyCode::Up => self.scroll_by(1),
            KeyCode::Down => self.scroll_by(-1),
            _ => {}
        }
    }

    fn scroll_by(&mut self, delta: i32) {
        let cur = self.chat.scroll_up as i32;
        self.chat.scroll_up = (cur + delta).clamp(0, i32::from(u16::MAX)) as u16;
        if self.chat.scroll_up == 0 {
            self.chat.unread = 0;
        }
    }

    // -- chat input ---------------------------------------------------------

    fn submit_chat_input(&mut self) {
        let input = std::mem::take(&mut self.chat.input);
        self.chat.cursor = 0;
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(cmd) = parse_slash(trimmed) {
            self.handle_slash(cmd);
            return;
        }
        let _ = self.net.try_send(NetCommand::SendChat {
            text: trimmed.to_string(),
        });
    }

    fn handle_slash(&mut self, cmd: SlashCommand) {
        match cmd {
            SlashCommand::Code => {
                let text = if self.chat.is_echo {
                    "echo chamber (no code)".to_string()
                } else if self.chat.code.is_empty() {
                    "no active channel".to_string()
                } else {
                    format!("channel code: {}", self.chat.code)
                };
                self.push_line(LineKind::Local, text);
            }
            SlashCommand::Peers => {
                let names: Vec<String> = self
                    .chat
                    .members
                    .iter()
                    .map(|m| {
                        let nick = sanitize(&m.nickname);
                        if Some(m.id) == self.chat.self_id {
                            format!("{nick} (you)")
                        } else {
                            nick
                        }
                    })
                    .collect();
                let text = if names.is_empty() {
                    "no peers".to_string()
                } else {
                    format!("peers ({}): {}", names.len(), names.join(", "))
                };
                self.push_line(LineKind::Local, text);
            }
            SlashCommand::Nick(name) => match name {
                Some(name) => {
                    let name = name.trim().to_string();
                    if name.is_empty() || name.chars().count() > MAX_NICK {
                        self.push_line(
                            LineKind::Error,
                            format!("nickname must be 1–{MAX_NICK} chars"),
                        );
                    } else {
                        self.username = name.clone();
                        self.nick_overridden = true;
                        let _ = self.net.try_send(NetCommand::SetNickname {
                            nickname: name.clone(),
                        });
                        // Reflect locally in the roster too.
                        if let Some(id) = self.chat.self_id {
                            if let Some(m) = self.chat.members.iter_mut().find(|m| m.id == id) {
                                m.nickname = name.clone();
                            }
                        }
                        self.push_line(LineKind::Local, format!("nickname set to {name}"));
                    }
                }
                None => self.push_line(LineKind::Error, "usage: /nick <name>".into()),
            },
            SlashCommand::Leave => {
                let _ = self.net.try_send(NetCommand::LeaveChannel);
                self.enter_select("left channel".into());
            }
            SlashCommand::Clear => {
                self.chat.lines.clear();
                self.chat.scroll_up = 0;
                self.chat.unread = 0;
            }
            SlashCommand::Align => {
                self.layout = self.layout.next();
                self.push_line(
                    LineKind::Local,
                    format!("layout: {}", self.layout.describe()),
                );
            }
            SlashCommand::Ignore(name) => self.cmd_ignore(name),
            SlashCommand::Unignore(name) => self.cmd_unignore(name),
            SlashCommand::Help => {
                for h in [
                    "/code — show channel code",
                    "/peers — list channel members",
                    "/nick <name> — change nickname",
                    "/leave — leave channel",
                    "/clear — clear history",
                    "/align — cycle layout (auto/split/stream)",
                    "/ignore <name> — hide a peer's messages",
                    "/unignore <name> — show them again",
                    "pgup/pgdn/wheel — scroll · shift+enter — new line",
                    "/help — this help",
                    "/quit — exit clchat",
                ] {
                    self.push_line(LineKind::Local, h.to_string());
                }
            }
            SlashCommand::Quit => self.quit(),
            SlashCommand::Unknown(c) => {
                self.push_line(LineKind::Error, format!("unknown command {c} — try /help"));
            }
        }
    }

    /// `/ignore <name>`: hide a peer locally. Resolves against the roster
    /// for a stable member id, and always records the nickname so peers we
    /// haven't seen yet are hidden too.
    fn cmd_ignore(&mut self, name: Option<String>) {
        let Some(raw) = name else {
            if self.ignored_names.is_empty() {
                self.push_line(LineKind::Local, "no ignored peers".into());
            } else {
                let mut names: Vec<&String> = self.ignored_names.iter().collect();
                names.sort();
                self.push_line(
                    LineKind::Local,
                    format!(
                        "ignoring: {}",
                        names
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                );
            }
            return;
        };
        let target = raw.trim();
        if target.is_empty() {
            self.push_line(LineKind::Error, "usage: /ignore <name>".into());
            return;
        }
        let lower = target.to_lowercase();
        self.ignored_names.insert(lower.clone());
        if let Some(m) = self
            .chat
            .members
            .iter()
            .find(|m| m.nickname.eq_ignore_ascii_case(target))
        {
            self.ignored_ids.insert(m.id);
            // Also ignore the exact display name — covers dedup suffixes
            // (`alice-2`) the user may not have typed.
            self.ignored_names.insert(m.nickname.to_lowercase());
        }
        self.push_line(LineKind::Local, format!("ignoring {target}"));
    }

    fn cmd_unignore(&mut self, name: Option<String>) {
        let Some(raw) = name else {
            self.push_line(LineKind::Error, "usage: /unignore <name>".into());
            return;
        };
        let target = raw.trim();
        let lower = target.to_lowercase();
        self.ignored_names.remove(&lower);
        if let Some(m) = self
            .chat
            .members
            .iter()
            .find(|m| m.nickname.eq_ignore_ascii_case(target))
        {
            self.ignored_ids.remove(&m.id);
            // Remove the display-name entry too (see cmd_ignore).
            self.ignored_names.remove(&m.nickname.to_lowercase());
        }
        // Also drop any id whose roster nickname matches (peer may have left).
        self.ignored_ids.retain(|id| {
            !self
                .chat
                .members
                .iter()
                .any(|m| m.id == *id && m.nickname.eq_ignore_ascii_case(target))
        });
        self.push_line(LineKind::Local, format!("unignored {target}"));
    }

    /// True when a chat message should be hidden by `/ignore`.
    fn is_ignored(&self, member_id: Uuid, nickname: &str) -> bool {
        self.ignored_ids.contains(&member_id)
            || self.ignored_names.contains(&nickname.to_lowercase())
    }

    /// Quit the app (sends Leave + relies on main to send Shutdown).
    pub fn quit(&mut self) {
        if self.state.is_chat() {
            let _ = self.net.try_send(NetCommand::LeaveChannel);
        }
        self.quitting = true;
    }

    fn start_create(&mut self, max_capacity: Option<u16>, custom_code: Option<String>) {
        self.select_status = match (&custom_code, max_capacity) {
            (Some(code), None) => format!("creating room {code}…"),
            (Some(code), Some(n)) => format!("creating room {code} (max {n})…"),
            (None, None) => "creating room…".into(),
            (None, Some(2)) => "creating private channel (max 2)…".into(),
            (None, Some(n)) => format!("creating room (max {n})…"),
        };
        let _ = self.net.try_send(NetCommand::CreateChannel {
            max_capacity,
            nickname: self.username.clone(),
            custom_code,
        });
    }

    fn enter_select(&mut self, status: String) {
        self.state = AppState::ChannelSelect;
        self.select_status = status;
        self.entering_code = false;
        self.code_input.clear();
        self.entering_capacity = false;
        self.capacity_input.clear();
        self.entering_custom_code = false;
        self.custom_code_input.clear();
        self.pending_custom_code = None;
        self.chat.connected = false;
        self.chat.members.clear();
        self.chat.self_id = None;
        self.chat.max_capacity = None;
        self.chat.is_echo = false;
        self.chat.status.clear();
        self.chat.code.clear();
        self.nick_overridden = false;
    }

    // -- network events -----------------------------------------------------

    pub fn handle_net_event(&mut self, ev: NetEvent) {
        match ev {
            NetEvent::ChannelCreated {
                code,
                max_capacity,
                is_echo,
                ..
            } => {
                self.chat.code = code;
                self.chat.max_capacity = max_capacity;
                self.chat.is_echo = is_echo;
                self.chat.status = "waiting for connection…".into();
            }
            NetEvent::Joined {
                max_capacity,
                is_echo,
                code,
                member_id,
                members,
            } => {
                // Rejoining the same room after a dropped connection keeps
                // the existing history; a genuinely new channel resets it.
                let rejoin = self.state.is_chat() && self.chat.code == code;
                if !rejoin {
                    self.chat.lines.clear();
                    self.chat.input.clear();
                    self.chat.cursor = 0;
                }
                self.chat.max_capacity = max_capacity;
                self.chat.is_echo = is_echo;
                self.chat.code = code.clone();
                self.chat.members = members;
                self.chat.self_id = Some(member_id);
                self.chat.connected = true;
                self.chat.status = "connected".into();
                self.chat.scroll_up = 0;
                self.chat.unread = 0;
                self.nick_overridden = false;
                self.state = AppState::Chat;
                let n = self.chat.members.len();
                let what = if is_echo { "echo chamber" } else { "channel" };
                self.push_line(
                    LineKind::System,
                    format!(
                        "{} {what} ({n} member{})",
                        if rejoin {
                            "reconnected to"
                        } else {
                            "connected to"
                        },
                        if n == 1 { "" } else { "s" }
                    ),
                );
            }
            NetEvent::JoinFailed(e) => {
                if matches!(e, JoinError::Superseded) {
                    return; // silently replaced by a newer join attempt
                }
                self.enter_select(format!("join failed: {}", join_error_text(&e)));
            }
            NetEvent::CreateFailed(e) => {
                self.enter_select(format!("create failed: {e}"));
            }
            NetEvent::Reconnecting => {
                // Connection dropped; the actor is auto-rejoining or
                // re-hosting the room. Keep the chat view and history.
                if self.state.is_chat() {
                    self.chat.status = "reconnecting".into();
                    self.chat.connected = false;
                    self.push_line(
                        LineKind::System,
                        "connection lost — trying to rejoin the room…".into(),
                    );
                }
            }
            NetEvent::Chat {
                member_id,
                nickname,
                text,
                ts,
            } => {
                if self.is_ignored(member_id, &nickname) {
                    return;
                }
                self.push_chat_line(ts, member_id, nickname, text);
                if self.chat.scroll_up > 0 {
                    self.chat.unread += 1;
                }
            }
            NetEvent::System { text, .. } => {
                self.push_line(LineKind::System, text);
            }
            NetEvent::MembersChanged { members } => {
                // Prune ignore ids for peers no longer in the roster —
                // rejoiners get fresh member ids anyway, and the name
                // filter still covers them.
                self.ignored_ids
                    .retain(|id| members.iter().any(|m| m.id == *id));
                self.chat.members = members;
                // Only after /nick does the server roster go stale for us —
                // then reflect the new name locally. Otherwise the
                // server-assigned display name (echo dedup suffix etc.) is
                // authoritative; overwriting it with the raw username could
                // even make /ignore match our own messages.
                if self.nick_overridden {
                    if let Some(id) = self.chat.self_id {
                        if let Some(m) = self.chat.members.iter_mut().find(|m| m.id == id) {
                            m.nickname = self.username.clone();
                        }
                    }
                }
            }
            NetEvent::Disconnected => {
                if self.state.is_chat() {
                    self.enter_select("connection lost".into());
                } else {
                    self.select_status = "connection lost".into();
                }
            }
            NetEvent::ChannelDestroyed { code } => {
                // Only react when it's the channel we're viewing — we can
                // host channels we're no longer a member of.
                if self.chat.code == code {
                    if self.chat.is_echo {
                        // Our hosted echo chamber lost a split-brain or
                        // emptied — the actor re-probes and rejoins/creates.
                        self.push_line(
                            LineKind::System,
                            "echo chamber closed — finding a new one…".into(),
                        );
                    } else {
                        self.enter_select(format!("channel {code} was destroyed"));
                    }
                }
            }
            NetEvent::Notice(text) => {
                self.push_line(LineKind::Local, text);
            }
        }
    }

    // -- helpers ------------------------------------------------------------

    fn push_line(&mut self, kind: LineKind, text: String) {
        self.push_line_ts(kind, now_ts(), text);
    }

    fn push_line_ts(&mut self, kind: LineKind, ts: u64, text: String) {
        let line = ChatLine {
            kind,
            ts,
            text: sanitize(&text),
            sender: None,
            sender_id: None,
            is_self: false,
        };
        let h = self.line_height(&line);
        self.chat.lines.push(line);
        self.anchor_for_new_rows(h);
        self.trim_lines();
    }

    /// Store a peer/self chat message with structured sender info so the UI
    /// can align, color, and group it.
    fn push_chat_line(&mut self, ts: u64, sender_id: Uuid, sender: String, text: String) {
        let is_self = Some(sender_id) == self.chat.self_id;
        let line = ChatLine {
            kind: LineKind::Chat,
            ts,
            text: sanitize_multiline(&text),
            sender: Some(sanitize(&sender)),
            sender_id: Some(sender_id),
            is_self,
        };
        let h = self.line_height(&line);
        self.chat.lines.push(line);
        self.anchor_for_new_rows(h);
        self.trim_lines();
    }

    /// Display-row height a line will occupy at the current viewport width.
    fn line_height(&self, line: &ChatLine) -> usize {
        crate::ui::chat_line_height(
            line,
            self.chat.max_capacity,
            self.effective_layout(),
            self.msg_width,
        )
    }

    /// Echo Chamber always uses the unified left-aligned stream, whatever
    /// `/align` is set to.
    fn effective_layout(&self) -> AlignMode {
        if self.chat.is_echo {
            AlignMode::Stream
        } else {
            self.layout
        }
    }

    /// Keep the viewport anchored when scrolled up: rows appended at the
    /// bottom would otherwise shift what is visible. `scroll_up` counts
    /// display rows hidden below the viewport, so it grows by the height of
    /// each newly added line.
    fn anchor_for_new_rows(&mut self, rows: usize) {
        if self.chat.scroll_up > 0 && rows > 0 {
            self.chat.scroll_up = self
                .chat
                .scroll_up
                .saturating_add(rows.min(u16::MAX as usize) as u16);
        }
    }

    /// Mouse-wheel scroll: positive delta scrolls up (older), negative down.
    pub fn handle_scroll(&mut self, delta: i32) {
        if self.state.is_chat() {
            // ~3 display rows per wheel notch.
            self.scroll_by(delta.signum() * 3);
        }
    }

    fn trim_lines(&mut self) {
        if self.chat.lines.len() > MAX_LINES {
            let excess = self.chat.lines.len() - MAX_LINES;
            self.chat.lines.drain(..excess);
        }
        // Auto-follow: if at bottom already, nothing to do — scroll_up stays 0.
    }

    pub fn menu_items(&self) -> [&'static str; 6] {
        MENU
    }
}

fn ctrl(key: KeyEvent) -> bool {
    key.modifiers.contains(KeyModifiers::CONTROL)
}

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn join_error_text(e: &JoinError) -> String {
    match e {
        JoinError::InvalidCode => "invalid connection code".into(),
        JoinError::NotFound => "no channel found on this network".into(),
        JoinError::Rejected(RejectReason::BadVersion) => "incompatible protocol version".into(),
        JoinError::Rejected(RejectReason::BadCode) => "bad connection code".into(),
        JoinError::Rejected(RejectReason::ChannelFull) => "channel is full".into(),
        JoinError::Rejected(RejectReason::ChannelDestroyed) => "channel no longer exists".into(),
        JoinError::AlreadyInChannel => "already in a channel".into(),
        JoinError::Superseded => "join superseded".into(),
        JoinError::Io(msg) => format!("network error: {msg}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_str(app: &mut App, s: &str) {
        for c in s.chars() {
            app.handle_key(key(KeyCode::Char(c)));
        }
    }

    fn app() -> App {
        let (tx, _rx) = mpsc::channel(8);
        App::new(tx)
    }

    #[test]
    fn slash_parsing() {
        assert_eq!(parse_slash("hello"), None);
        assert_eq!(parse_slash("/code"), Some(SlashCommand::Code));
        assert_eq!(
            parse_slash("  /nick   alice smith "),
            Some(SlashCommand::Nick(Some("alice smith".into())))
        );
        assert_eq!(parse_slash("/nick"), Some(SlashCommand::Nick(None)));
        assert_eq!(parse_slash("/quit"), Some(SlashCommand::Quit));
        assert_eq!(parse_slash("/align"), Some(SlashCommand::Align));
        assert_eq!(parse_slash("/layout"), Some(SlashCommand::Align));
        assert_eq!(
            parse_slash("/ignore bob"),
            Some(SlashCommand::Ignore(Some("bob".into())))
        );
        assert_eq!(parse_slash("/ignore"), Some(SlashCommand::Ignore(None)));
        assert_eq!(
            parse_slash("/unignore bob"),
            Some(SlashCommand::Unignore(Some("bob".into())))
        );
        assert_eq!(
            parse_slash("/bogus"),
            Some(SlashCommand::Unknown("/bogus".into()))
        );
    }

    #[test]
    fn username_flow() {
        let mut a = app();
        assert_eq!(a.state, AppState::PromptUsername);
        type_str(&mut a, "amit");
        a.handle_key(key(KeyCode::Enter));
        assert_eq!(a.state, AppState::ChannelSelect);
        assert_eq!(a.username, "amit");
    }

    #[test]
    fn empty_username_rejected() {
        let mut a = app();
        a.handle_key(key(KeyCode::Enter));
        assert_eq!(a.state, AppState::PromptUsername);
    }

    #[test]
    fn menu_navigation() {
        let mut a = app();
        type_str(&mut a, "x");
        a.handle_key(key(KeyCode::Enter));
        assert_eq!(a.menu_index, 0);
        a.handle_key(key(KeyCode::Down));
        assert_eq!(a.menu_index, 1);
        a.handle_key(key(KeyCode::Up));
        a.handle_key(key(KeyCode::Up));
        assert_eq!(a.menu_index, 5); // wraps (6 items)
    }

    #[test]
    fn join_by_code_entry() {
        let mut a = app();
        type_str(&mut a, "x");
        a.handle_key(key(KeyCode::Enter));
        // select "Join by Code" (index 4)
        for _ in 0..4 {
            a.handle_key(key(KeyCode::Down));
        }
        a.handle_key(key(KeyCode::Enter));
        assert!(a.entering_code);
        type_str(&mut a, "RM-ABCD-234");
        a.handle_key(key(KeyCode::Enter));
        assert!(!a.entering_code);
        assert!(a.select_status.contains("joining"));
    }

    #[test]
    fn chat_scrollback_and_unread() {
        let mut a = app();
        a.state = AppState::Chat;
        a.chat.scroll_up = 5;
        a.handle_net_event(NetEvent::Chat {
            member_id: Uuid::new_v4(),
            nickname: "bob".into(),
            text: "hi".into(),
            ts: 1,
        });
        assert_eq!(a.chat.unread, 1);
        a.handle_key(key(KeyCode::End));
        assert_eq!(a.chat.scroll_up, 0);
        assert_eq!(a.chat.unread, 0);
    }

    #[test]
    fn align_command_cycles_layout() {
        let mut a = app();
        a.state = AppState::Chat;
        assert_eq!(a.layout, AlignMode::Split);
        for expected in [AlignMode::Stream, AlignMode::Auto, AlignMode::Split] {
            type_str(&mut a, "/align");
            a.handle_key(key(KeyCode::Enter));
            assert_eq!(a.layout, expected);
        }
    }

    #[test]
    fn chat_line_stores_sender_info() {
        let mut a = app();
        a.state = AppState::Chat;
        let id = Uuid::new_v4();
        a.handle_net_event(NetEvent::Chat {
            member_id: id,
            nickname: "bob".into(),
            text: "hi".into(),
            ts: 1,
        });
        let line = a.chat.lines.last().unwrap();
        assert_eq!(line.kind, LineKind::Chat);
        assert_eq!(line.sender_id, Some(id));
        assert_eq!(line.sender.as_deref(), Some("bob"));
        assert_eq!(line.text, "hi"); // body only — no "bob:" prefix baked in
    }

    #[test]
    fn quit_sends_leave_in_chat() {
        let mut a = app();
        a.state = AppState::Chat;
        a.quit();
        assert!(a.quitting);
    }

    #[test]
    fn capacity_parsing() {
        // Unlimited spellings.
        for s in ["", "  ", "0", "none", "None", "unlimited", "inf", "∞"] {
            assert_eq!(parse_capacity(s), Ok(None), "input={s:?}");
        }
        // Positive integers.
        assert_eq!(parse_capacity("2"), Ok(Some(2)));
        assert_eq!(parse_capacity("  5 "), Ok(Some(5)));
        assert_eq!(parse_capacity("64"), Ok(Some(64)));
        // Invalid input.
        for s in ["abc", "-1", "1.5", "99999", "2x"] {
            assert_eq!(parse_capacity(s), Err(InvalidCapacity), "input={s:?}");
        }
    }

    #[test]
    fn capacity_prompt_flow() {
        let mut a = app();
        type_str(&mut a, "x");
        a.handle_key(key(KeyCode::Enter));
        // "Create Room with Limit…" is index 2.
        a.handle_key(key(KeyCode::Down));
        a.handle_key(key(KeyCode::Down));
        a.handle_key(key(KeyCode::Enter));
        assert!(a.entering_capacity);
        type_str(&mut a, "3");
        a.handle_key(key(KeyCode::Enter));
        assert!(!a.entering_capacity);
        assert!(a.select_status.contains("max 3"));
    }

    #[test]
    fn capacity_prompt_rejects_garbage() {
        let mut a = app();
        type_str(&mut a, "x");
        a.handle_key(key(KeyCode::Enter));
        a.handle_key(key(KeyCode::Down));
        a.handle_key(key(KeyCode::Down));
        a.handle_key(key(KeyCode::Enter));
        type_str(&mut a, "abc");
        a.handle_key(key(KeyCode::Enter));
        assert!(!a.entering_capacity);
        assert!(a.select_status.contains("invalid"));
    }

    #[test]
    fn custom_code_flow_then_capacity() {
        let mut a = app();
        type_str(&mut a, "x");
        a.handle_key(key(KeyCode::Enter));
        // "Create Room with Custom Code…" is index 3.
        for _ in 0..3 {
            a.handle_key(key(KeyCode::Down));
        }
        a.handle_key(key(KeyCode::Enter));
        assert!(a.entering_custom_code);
        type_str(&mut a, "game-night");
        a.handle_key(key(KeyCode::Enter));
        // Valid code → optional capacity prompt.
        assert!(!a.entering_custom_code);
        assert!(a.entering_capacity);
        assert_eq!(a.pending_custom_code.as_deref(), Some("GAME-NIGHT"));
        // Blank capacity = unlimited.
        a.handle_key(key(KeyCode::Enter));
        assert!(!a.entering_capacity);
        assert!(a.pending_custom_code.is_none());
        assert!(a.select_status.contains("GAME-NIGHT"));
    }

    #[test]
    fn custom_code_rejects_bad_slugs() {
        let mut a = app();
        type_str(&mut a, "x");
        a.handle_key(key(KeyCode::Enter));
        for _ in 0..3 {
            a.handle_key(key(KeyCode::Down));
        }
        a.handle_key(key(KeyCode::Enter));
        for bad in ["ab", "RM-FOO", "a--b", "a_b"] {
            type_str(&mut a, bad);
            a.handle_key(key(KeyCode::Enter));
            assert!(a.entering_custom_code, "{bad} should stay in prompt");
            assert!(a.select_status.contains("invalid"));
            // Clear the field for the next case.
            for _ in 0..bad.len() {
                a.handle_key(key(KeyCode::Backspace));
            }
        }
    }

    #[test]
    fn scroll_anchor_compensates_for_new_rows() {
        let mut a = app();
        a.state = AppState::Chat;
        a.msg_width = 60;
        // Fill enough history that a chat card is ~3 rows.
        for i in 0..30 {
            a.handle_net_event(NetEvent::Chat {
                member_id: Uuid::new_v4(),
                nickname: format!("u{i}"),
                text: "hello there".into(),
                ts: i as u64,
            });
        }
        a.chat.scroll_up = 10;
        let before = a.chat.scroll_up;
        a.handle_net_event(NetEvent::Chat {
            member_id: Uuid::new_v4(),
            nickname: "bob".into(),
            text: "new message while scrolled".into(),
            ts: 99,
        });
        // scroll_up grew by the new card's rendered height (≥3).
        assert!(
            a.chat.scroll_up > before + 2,
            "{} -> {}",
            before,
            a.chat.scroll_up
        );
        // At the bottom, scroll_up stays 0 (auto-follow).
        a.chat.scroll_up = 0;
        a.handle_net_event(NetEvent::Chat {
            member_id: Uuid::new_v4(),
            nickname: "bob".into(),
            text: "tail".into(),
            ts: 100,
        });
        assert_eq!(a.chat.scroll_up, 0);
    }

    #[test]
    fn mouse_scroll_only_in_chat() {
        let mut a = app();
        a.handle_scroll(1);
        assert_eq!(a.chat.scroll_up, 0); // select screen: ignored
        a.state = AppState::Chat;
        a.handle_scroll(1);
        assert_eq!(a.chat.scroll_up, 3);
        a.handle_scroll(-1);
        assert_eq!(a.chat.scroll_up, 0);
    }

    #[test]
    fn reconnecting_keeps_history_and_chat_state() {
        let mut a = app();
        a.state = AppState::Chat;
        a.chat.code = "RM-AAAA-111".into();
        a.handle_net_event(NetEvent::Chat {
            member_id: Uuid::new_v4(),
            nickname: "bob".into(),
            text: "before drop".into(),
            ts: 1,
        });
        a.handle_net_event(NetEvent::Reconnecting);
        assert_eq!(a.state, AppState::Chat);
        assert_eq!(a.chat.status, "reconnecting");
        assert_eq!(a.chat.lines.len(), 2); // chat + system notice
                                           // Rejoin with the same code keeps history.
        a.handle_net_event(NetEvent::Joined {
            max_capacity: None,
            is_echo: false,
            code: "RM-AAAA-111".into(),
            member_id: Uuid::new_v4(),
            members: vec![],
        });
        assert_eq!(a.state, AppState::Chat);
        assert!(a.chat.lines.iter().any(|l| l.text.contains("before drop")));
        assert_eq!(a.chat.status, "connected");
    }

    #[test]
    fn echo_menu_joins_without_code() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut a = App::new(tx);
        type_str(&mut a, "x");
        a.handle_key(key(KeyCode::Enter));
        // "Echo Chamber (LAN Lobby)" is the last menu item (index 5).
        for _ in 0..5 {
            a.handle_key(key(KeyCode::Down));
        }
        a.handle_key(key(KeyCode::Enter));
        assert!(a.select_status.contains("echo"));
        match rx.try_recv() {
            Ok(NetCommand::JoinEcho { nickname }) => assert_eq!(nickname, "x"),
            other => panic!("expected JoinEcho, got {other:?}"),
        }
    }

    #[test]
    fn echo_forces_stream_layout() {
        let mut a = app();
        a.state = AppState::Chat;
        a.layout = AlignMode::Split;
        a.chat.is_echo = true;
        assert_eq!(a.effective_layout(), AlignMode::Stream);
        a.chat.is_echo = false;
        assert_eq!(a.effective_layout(), AlignMode::Split);
    }

    #[test]
    fn ignore_hides_and_unignore_restores_chat() {
        let mut a = app();
        a.state = AppState::Chat;
        let id = Uuid::new_v4();
        a.chat.self_id = Some(Uuid::new_v4());
        a.chat.members = vec![MemberInfo {
            id,
            nickname: "bob".into(),
        }];
        let spam = || NetEvent::Chat {
            member_id: id,
            nickname: "bob".into(),
            text: "spam".into(),
            ts: 1,
        };
        type_str(&mut a, "/ignore bob");
        a.handle_key(key(KeyCode::Enter));
        a.handle_net_event(spam());
        assert!(a.chat.lines.iter().all(|l| l.text != "spam"));

        type_str(&mut a, "/unignore bob");
        a.handle_key(key(KeyCode::Enter));
        a.handle_net_event(spam());
        assert!(a.chat.lines.iter().any(|l| l.text == "spam"));
    }

    #[test]
    fn shift_enter_inserts_newline_plain_enter_submits() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut a = App::new(tx);
        a.state = AppState::Chat;
        type_str(&mut a, "line one");
        a.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(a.chat.input, "line one\n");
        type_str(&mut a, "line two");
        // Plain Enter submits and clears the input.
        a.handle_key(key(KeyCode::Enter));
        assert!(a.chat.input.is_empty());
        // The multi-line text was sent as one chat message.
        match rx.try_recv() {
            Ok(NetCommand::SendChat { text }) => assert_eq!(text, "line one\nline two"),
            other => panic!("expected SendChat, got {other:?}"),
        }
    }

    #[test]
    fn ctrl_j_inserts_newline() {
        let mut a = app();
        a.state = AppState::Chat;
        type_str(&mut a, "a");
        a.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        type_str(&mut a, "b");
        assert_eq!(a.chat.input, "a\nb");
    }

    #[test]
    fn sanitize_multiline_preserves_newlines() {
        assert_eq!(sanitize_multiline("a\nb\x07c"), "a\nb c");
        assert_eq!(sanitize("a\nb"), "a b");
    }
}
