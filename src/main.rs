//! clchat — LAN-only terminal chat.
//!
//! Architecture: the TUI owns rendering + input only. All networking lives in
//! a dedicated tokio actor (`net::manager`), reached exclusively through
//! bounded mpsc channels.

use std::io;
use std::time::Duration;

use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers,
    KeyboardEnhancementFlags, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::Terminal;
use tokio::sync::mpsc;
use tracing_subscriber::EnvFilter;

use clchat::app::App;
use clchat::net::manager::{NetCommand, NetEndpoints};

/// Restore the terminal to a sane state. Idempotent — safe to call from the
/// panic hook and the RAII guard.
fn restore_terminal() {
    let _ = disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        LeaveAlternateScreen,
        DisableMouseCapture,
        PopKeyboardEnhancementFlags,
        crossterm::cursor::Show
    );
}

/// RAII guard: restores terminal state on drop, including panic unwinding
/// (the panic hook handles the abort case before this runs).
struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal();
    }
}

fn init_logging() {
    let log_path = std::env::temp_dir().join("clchat.log");
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    else {
        return;
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .with_writer(move || file.try_clone().expect("log file clone"))
        .with_ansi(false)
        .with_target(false)
        .try_init();
}

enum UiMsg {
    Key(KeyEvent),
    /// Mouse-wheel scroll: positive = up (older), negative = down.
    Scroll(i32),
    Quit,
    Resize,
}

/// Args controlling which terminal clchat runs in — stripped before re-exec
/// so the child never re-launches or misreads them.
const LAUNCH_FLAGS: [&str; 5] = [
    "--new-window",
    "--new-terminal",
    "-n",
    "--no-window",
    "--inline",
];

/// Forwarded args with the launcher flags stripped.
fn forwarded_args() -> Vec<String> {
    std::env::args()
        .skip(1)
        .filter(|a| !LAUNCH_FLAGS.contains(&a.as_str()))
        .collect()
}

#[tokio::main]
async fn main() -> io::Result<()> {
    init_logging();

    // Default: re-exec inside a fresh terminal window and let this process
    // exit. `--no-window`/`--inline` (or the CLCHAT_INNER marker set on the
    // re-exec'd child) forces running in place; when no terminal emulator
    // is available we also fall back to running inline (headless/SSH use
    // is unaffected).
    let inline = std::env::var_os("CLCHAT_INNER").is_some()
        || std::env::args().any(|a| matches!(a.as_str(), "--no-window" | "--inline"));
    if !inline {
        // Children inherit this and skip re-launching — prevents an
        // infinite window-spawning recursion.
        std::env::set_var("CLCHAT_INNER", "1");
        if let Ok(()) = launch_in_new_terminal() {
            return Ok(());
        }
    }

    // Panic hook: restore the terminal before the default hook prints.
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        default_hook(info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(
        stdout,
        EnterAlternateScreen,
        EnableMouseCapture,
        // Let terminals report key modifiers (Shift+Enter etc.) — ignored by
        // terminals without kitty keyboard protocol support.
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        crossterm::cursor::Hide
    )?;
    let _guard = TerminalGuard;

    let endpoints = NetEndpoints::spawn(clchat::net::manager::NetConfig::default())
        .await
        .map_err(|e| io::Error::other(format!("network init failed: {e}")))?;

    let auto_echo = std::env::args().any(|a| a == "--echo");
    let mut app = App::new(endpoints.commands.clone());
    app.auto_echo = auto_echo;
    let mut net_rx = endpoints.events;

    // crossterm is blocking; pump events from a dedicated thread. Ctrl+C is
    // translated to a quit message here so it works in every screen.
    let (ui_tx, mut ui_rx) = mpsc::channel::<UiMsg>(512);
    tokio::task::spawn_blocking(move || loop {
        match crossterm::event::read() {
            Ok(Event::Key(k)) if k.kind != KeyEventKind::Release => {
                let is_ctrl_c = k.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(k.code, KeyCode::Char('c'));
                let msg = if is_ctrl_c {
                    UiMsg::Quit
                } else {
                    UiMsg::Key(k)
                };
                if ui_tx.blocking_send(msg).is_err() {
                    break;
                }
            }
            Ok(Event::Mouse(m)) => {
                // Some wheels/trackpads/terminal configs emit axis-swapped
                // scroll events (vertical intent arrives as ScrollLeft /
                // ScrollRight). The app has no horizontal scroll, so map
                // horizontal codes onto the vertical axis too.
                let delta = match m.kind {
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollLeft => Some(1),
                    MouseEventKind::ScrollDown | MouseEventKind::ScrollRight => Some(-1),
                    _ => None,
                };
                if let Some(d) = delta {
                    if ui_tx.blocking_send(UiMsg::Scroll(d)).is_err() {
                        break;
                    }
                }
            }
            Ok(Event::Resize(_, _)) => {
                if ui_tx.blocking_send(UiMsg::Resize).is_err() {
                    break;
                }
            }
            Ok(_) => {}
            Err(_) => break,
        }
    });

    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut tick = tokio::time::interval(Duration::from_millis(200));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            msg = ui_rx.recv() => match msg {
                Some(UiMsg::Key(k)) => app.handle_key(k),
                Some(UiMsg::Scroll(d)) => app.handle_scroll(d),
                Some(UiMsg::Quit) => app.quit(),
                Some(UiMsg::Resize) => {}
                None => break,
            },
            ev = net_rx.recv() => match ev {
                Some(ev) => app.handle_net_event(ev),
                None => break,
            },
            _ = tick.tick() => {}
        }
        terminal.draw(|f| clchat::ui::draw(f, &mut app))?;
        if app.quitting {
            break;
        }
    }

    // Graceful shutdown: leave the channel (if any) then stop the actor.
    if app.state.is_chat() {
        let _ = endpoints.commands.send(NetCommand::LeaveChannel).await;
    }
    let _ = endpoints.commands.send(NetCommand::Shutdown).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    Ok(())
}

/// Re-exec this binary inside a new terminal window. Returns `Err` when no
/// suitable terminal emulator is installed so the caller can run inline.
fn launch_in_new_terminal() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let args = forwarded_args();
    spawn_in_terminal(&exe, &args)
}

/// Unix/Linux/*BSD: probe well-known terminal emulators in order. `$TERMINAL`
/// (set by many desktop environments) is tried first; each entry is
/// `(program, argv-prefix)` where the prefix is the emulator's "run command"
/// flag (`-e`, `--`, `start --`, or none for positional-command emulators).
#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_in_terminal(exe: &std::path::Path, args: &[String]) -> io::Result<()> {
    use std::process::Command;

    let mut candidates: Vec<(String, Vec<String>)> = Vec::new();
    if let Ok(term) = std::env::var("TERMINAL") {
        let mut it = term.split_whitespace();
        if let Some(prog) = it.next() {
            candidates.push((prog.to_string(), it.map(str::to_string).collect()));
        }
    }
    for (prog, prefix) in [
        ("gnome-terminal", vec!["--"]),
        ("konsole", vec!["-e"]),
        ("alacritty", vec!["-e"]),
        ("wezterm", vec!["start", "--"]),
        ("kitty", vec![]),
        ("foot", vec![]),
        ("xterm", vec!["-e"]),
        ("tilix", vec!["-e"]),
        ("terminator", vec!["-e"]),
        ("lxterminal", vec!["-e"]),
        ("x-terminal-emulator", vec!["-e"]),
    ] {
        candidates.push((
            prog.to_string(),
            prefix.iter().map(|s| s.to_string()).collect(),
        ));
    }

    for (prog, prefix) in candidates {
        let spawned = Command::new(&prog)
            .args(&prefix)
            .arg(exe)
            .args(args)
            // Detach stdio — the emulator owns the new window's tty.
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if spawned.is_ok() {
            return Ok(());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no terminal emulator found",
    ))
}

/// macOS: drive Terminal.app via AppleScript (`do script` opens a new window
/// running the command in the user's default shell).
#[cfg(target_os = "macos")]
fn spawn_in_terminal(exe: &std::path::Path, args: &[String]) -> io::Result<()> {
    use std::process::Command;

    let mut cmdline = format!("\"{}\"", exe.display());
    for a in args {
        cmdline.push(' ');
        cmdline.push_str(a);
    }
    // Escape for embedding inside an AppleScript double-quoted string.
    let cmdline = cmdline.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "tell application \"Terminal\" to activate\n\
         tell application \"Terminal\" to do script \"{cmdline}\""
    );
    Command::new("osascript")
        .args(["-e", &script])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Windows: prefer Windows Terminal (`wt`), fall back to `cmd /c start`.
#[cfg(windows)]
fn spawn_in_terminal(exe: &std::path::Path, args: &[String]) -> io::Result<()> {
    use std::process::Command;

    if Command::new("wt")
        .arg("new-tab")
        .arg(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok()
    {
        return Ok(());
    }
    // `start` treats its first quoted arg as a window title — supply one,
    // then the quoted exe path, then the forwarded args (our own flags
    // never contain spaces or quotes).
    let mut line = format!("start \"clchat\" \"{}\"", exe.display());
    for a in args {
        line.push(' ');
        line.push_str(a);
    }
    Command::new("cmd")
        .args(["/C", &line])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}
