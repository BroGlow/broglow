use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use anyhow::Context;
use notify::{EventKind, RecursiveMode, Watcher};
use tao::event::Event;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use tao::event::WindowEvent;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
#[cfg(target_os = "macos")]
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, TrayIconBuilder};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

use crate::config;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use crate::popover::{Popover, PopoverMsg};
#[cfg(any(test, not(any(target_os = "macos", target_os = "windows"))))]
use crate::session::DisplaySession;
#[cfg(any(test, not(any(target_os = "macos", target_os = "windows"))))]
use crate::state::Status;
use crate::state::{self, aggregate, read_display_state, Aggregate, HookState};
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
use crate::usage;

pub(crate) const ICON_GREEN: &[u8] = include_bytes!("../assets/icons/broglow-green.png");
pub(crate) const ICON_YELLOW: &[u8] = include_bytes!("../assets/icons/broglow-yellow.png");
pub(crate) const ICON_RED: &[u8] = include_bytes!("../assets/icons/broglow-red.png");
pub(crate) const ICON_NONE: &[u8] = include_bytes!("../assets/icons/broglow-none.png");

fn update_icon(tray: &tray_icon::TrayIcon, current: &mut Aggregate, state: &HookState) {
    let next = aggregate(state, config::read_config().yellow_mode);
    if next != *current {
        if let Ok(icon) = icon_for(next) {
            if tray.set_icon(Some(icon)).is_ok() {
                *current = next;
            }
        }
    }
}

fn icon_for(agg: Aggregate) -> anyhow::Result<Icon> {
    let bytes = match agg {
        Aggregate::Red => ICON_RED,
        Aggregate::Yellow => ICON_YELLOW,
        Aggregate::Green => ICON_GREEN,
        Aggregate::None => ICON_NONE,
    };
    let img = image::load_from_memory(bytes).context("Decoding embedded icon PNG")?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Icon::from_rgba(rgba.into_raw(), w, h).context("Building tray icon")
}

// ---------------------------------------------------------------------------
// Daemon liveness / start — used by the TUI's `t` key and tray status chip
// ---------------------------------------------------------------------------

/// Darwin reports flock conflicts through F_GETLK. Merely query the
/// existing lock: taking it, even briefly, could prevent a tray launch.
#[cfg(target_os = "macos")]
fn tray_lock_held(path: &std::path::Path) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    let file = match std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    let mut query = libc::flock {
        l_type: libc::F_RDLCK as _,
        l_whence: libc::SEEK_SET as _,
        l_start: 0,
        l_len: 0,
        l_pid: 0,
    };
    // SAFETY: F_GETLK fills the writable flock while the descriptor is live.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut query) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(query.l_type != libc::F_UNLCK as libc::c_short)
}

/// Whether a login or foreground tray is running. On macOS avoid spawning
/// a system-wide process listing on every dashboard status check.
#[cfg(unix)]
pub fn is_running() -> bool {
    #[cfg(target_os = "macos")]
    {
        let paths = [
            instance_lock_path(),
            config::data_dir().join(".menubar.lock"),
            config::default_data_dir().join(".menubar.lock"),
        ];
        let mut failed = false;
        for path in paths {
            match tray_lock_held(&path) {
                Ok(true) => return true,
                Ok(false) => {}
                Err(_) => failed = true,
            }
        }
        if !failed {
            return false;
        }
    }
    let Ok(out) = std::process::Command::new("ps")
        .args(["-axo", "command="])
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(is_menubar_cmdline)
}

/// `ps` prints the binary path unquoted, so a home directory with a space
/// (`/Users/Jo Doe/Applications/BroGlow.app/.../broglow menubar`) splits
/// across tokens; match the `broglow` token immediately before `menubar`
/// instead of assuming the path is the first token.
#[cfg(unix)]
fn is_menubar_cmdline(line: &str) -> bool {
    let parts: Vec<&str> = line.split_whitespace().collect();
    parts
        .windows(2)
        .any(|w| (w[0] == "broglow" || w[0].ends_with("/broglow")) && w[1] == "menubar")
}

#[cfg(all(test, unix))]
mod cmdline_tests {
    use super::is_menubar_cmdline;

    #[cfg(target_os = "macos")]
    #[test]
    fn dashboard_probe_observes_tray_lifetime_without_taking_the_lock() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("tray.lock");
        assert!(!super::tray_lock_held(&path).unwrap());
        assert!(!path.exists());
        let tray = std::fs::File::create_new(&path).unwrap();
        tray.try_lock().unwrap();
        assert!(super::tray_lock_held(&path).unwrap());
        assert!(std::fs::File::open(&path).unwrap().try_lock().is_err());
        drop(tray);
        assert!(!super::tray_lock_held(&path).unwrap());
        std::fs::File::open(&path).unwrap().try_lock().unwrap();
    }

    #[test]
    fn tray_respects_legacy_locks_in_default_and_custom_data_dirs() {
        const NAME: &str =
            "menubar::cmdline_tests::tray_respects_legacy_locks_in_default_and_custom_data_dirs";
        if std::env::var_os("BROGLOW_TEST_LEGACY_LOCK").is_none() {
            let home = tempfile::tempdir().unwrap();
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env("HOME", home.path())
                .env("BROGLOW_HOME", home.path().join("custom"))
                .env("BROGLOW_TEST_LEGACY_LOCK", "1")
                .status()
                .unwrap();
            assert!(child.success());
            return;
        }
        for dir in [crate::config::default_data_dir(), crate::config::data_dir()] {
            std::fs::create_dir_all(&dir).unwrap();
            let old = std::fs::File::create_new(dir.join(".menubar.lock")).unwrap();
            old.lock().unwrap();
            #[cfg(target_os = "macos")]
            assert!(super::is_running());
            assert!(super::acquire_instance_lock().is_err());
            drop(old);
            #[cfg(target_os = "macos")]
            assert!(!super::is_running());
            let _current = super::acquire_instance_lock().unwrap();
            let old = std::fs::File::open(dir.join(".menubar.lock")).unwrap();
            assert!(matches!(
                old.try_lock(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }
    }

    #[test]
    fn tray_lock_is_shared_across_data_dirs_without_marking_setup_complete() {
        const NAME: &str = "menubar::cmdline_tests::tray_lock_is_shared_across_data_dirs_without_marking_setup_complete";
        if let Ok(mode) = std::env::var("BROGLOW_TEST_TRAY_LOCK") {
            assert!(!crate::already_set_up());
            if mode == "second" {
                #[cfg(target_os = "macos")]
                assert!(super::is_running());
                assert!(super::acquire_instance_lock().is_err());
                return;
            }
            let _lock = super::acquire_instance_lock().unwrap();
            assert!(!crate::already_set_up());
            let second = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME])
                .env_remove("BROGLOW_HOME")
                .env("BROGLOW_TEST_TRAY_LOCK", "second")
                .status()
                .unwrap();
            assert!(second.success());
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let first = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME])
            .env("HOME", home.path())
            .env("BROGLOW_HOME", home.path().join("custom"))
            .env("BROGLOW_TEST_TRAY_LOCK", "first")
            .status()
            .unwrap();
        assert!(first.success());
    }

    #[test]
    fn menubar_daemon_is_recognized_even_with_spaces_in_its_path() {
        assert!(is_menubar_cmdline("broglow menubar"));
        assert!(is_menubar_cmdline("/usr/local/bin/broglow menubar"));
        assert!(is_menubar_cmdline(
            "/Users/Jo Doe/Applications/BroGlow.app/Contents/MacOS/broglow menubar"
        ));
        assert!(!is_menubar_cmdline("broglow"));
        assert!(!is_menubar_cmdline("/usr/local/bin/broglow hook"));
        assert!(!is_menubar_cmdline("vim notes/broglow menubar.md"));
        assert!(!is_menubar_cmdline("my-broglow menubar"));
    }
}

/// Per-session named mutex the daemon holds for its lifetime.
#[cfg(windows)]
const MUTEX_NAME: &str = "Local\\broglow-menubar";

/// Windows: the daemon holds a named mutex for its lifetime (see
/// `acquire_single_instance_lock`); probing it is the liveness check.
#[cfg(windows)]
pub fn is_running() -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::OpenMutexW;
    const SYNCHRONIZE: u32 = 0x0010_0000;

    let name: Vec<u16> = MUTEX_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let handle = OpenMutexW(SYNCHRONIZE, 0, name.as_ptr());
        if handle.is_null() {
            false
        } else {
            CloseHandle(handle);
            true
        }
    }
}

/// Start the tray daemon if it isn't running; returns a status-bar message.
/// macOS prefers launchd (restarts the installed LaunchAgent, so there is
/// never a second instance); elsewhere — or when no agent is installed — the
/// daemon is spawned detached, guarded by [`is_running`] (and by the named
/// mutex on Windows).
pub fn ensure_running() -> String {
    if is_running() {
        return "Tray daemon is already running.".to_string();
    }

    #[cfg(target_os = "macos")]
    {
        if crate::launch_agent_path().exists() {
            if let Ok(uid) = crate::current_uid() {
                let service = format!("gui/{uid}/{}", crate::LAUNCH_AGENT_LABEL);
                let started = std::process::Command::new("launchctl")
                    .args(["kickstart", &service])
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
                // Not loaded (e.g. booted out): load the agent, which starts
                // it via RunAtLoad.
                if !started {
                    let _ = std::process::Command::new("launchctl")
                        .args(["bootstrap", &format!("gui/{uid}")])
                        .arg(crate::launch_agent_path())
                        .output();
                    let _ = std::process::Command::new("launchctl")
                        .args(["kickstart", &service])
                        .output();
                }
                return "Started the menu bar daemon.".to_string();
            }
        }
    }

    // No launchd agent (never installed) or non-macOS: spawn directly.
    let Ok(exe) = std::env::current_exe() else {
        return "Couldn't locate the broglow binary.".to_string();
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("menubar")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::spawn::configure_detached(&mut cmd);
    match cmd.spawn() {
        Ok(_) => "Started the tray daemon (run `broglow install` for login autostart).".to_string(),
        Err(e) => format!("Couldn't start the tray daemon: {e}"),
    }
}

/// Session display name: the auto-namer's title when present, else a
/// truncated session id. Char-based truncation — ids are ours, but keep the
/// repo-wide rule of never byte-slicing. The popover's; the Linux menu takes
/// its names from `session::load_all_sessions`.
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
pub(crate) fn display_name(id: &str, s: &state::SessionStatus) -> String {
    s.name
        .as_deref()
        .map(crate::session::display_title)
        .unwrap_or_else(|| {
            let prefix: String = id.chars().take(8).collect();
            format!("Session {prefix}")
        })
}

/// One row of the Linux tray menu's session list.
#[cfg(any(test, not(any(target_os = "macos", target_os = "windows"))))]
enum MenuRow {
    /// A disabled project heading (grouped by project only).
    Heading(String),
    /// A clickable row and the session it focuses.
    Session { text: String, id: String },
}

/// The Linux menu's session rows from the shared order and labels
/// (`session::load_all_sessions`), live sessions only. Grouped by project, a
/// `📁 label` heading opens each project and the rows beneath are indented
/// and drop the project from their text.
#[cfg(any(test, not(any(target_os = "macos", target_os = "windows"))))]
fn menu_rows(
    sessions: &[DisplaySession],
    group_by_project: bool,
    show_names: bool,
) -> Vec<MenuRow> {
    let mut rows = Vec::new();
    let mut current: Option<&str> = None;
    for s in sessions.iter().filter(|s| s.status != Status::Done) {
        let (prefix, badge) = match s.status {
            Status::NeedsHelp if s.capacity_blocked => ("🔴", "Model at capacity"),
            Status::NeedsHelp => ("🔴", "needs help"),
            Status::Active => ("🟢", "working"),
            Status::Inactive => ("🟠", "paused"),
            Status::Done => ("⚪", "done"),
        };
        let agent = crate::harness::agent(s.harness.as_deref()).text_prefix(show_names);
        let text = if group_by_project {
            if current != Some(s.project_path.as_str()) {
                current = Some(&s.project_path);
                rows.push(MenuRow::Heading(format!("📁 {}", s.project_name)));
            }
            let agent = agent.trim_end_matches([' ', '·']);
            format!("  {prefix} {} ({badge}) — {agent}", s.name)
        } else {
            format!("{prefix} {} ({badge}) — {agent}{}", s.name, s.project_name)
        };
        rows.push(MenuRow::Session {
            text,
            id: s.session_id.clone(),
        });
    }
    rows
}

struct MenuIds {
    open_broglow: MenuId,
    quit: MenuId,
    /// Menu id → session id for the per-session rows (Linux native menu
    /// only); clicking one focuses that session's terminal window.
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    sessions: Vec<(MenuId, String)>,
}

/// Full native tray menu — Linux only. macOS and Windows render sessions in
/// the custom popover instead and keep just a minimal right-click menu.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn build_menu(state: &HookState) -> anyhow::Result<(Menu, MenuIds)> {
    let menu = Menu::new();

    let mut needs_help = 0u32;
    let mut active = 0u32;
    let mut inactive = 0u32;
    for s in state.sessions.values() {
        match s.status {
            Status::NeedsHelp => needs_help += 1,
            Status::Active => active += 1,
            Status::Inactive => inactive += 1,
            Status::Done => {}
        }
    }

    let header = MenuItem::new("Sessions", false, None);
    menu.append(&header)?;
    menu.append(&MenuItem::new(format!("  Active: {active}"), false, None))?;
    menu.append(&MenuItem::new(
        format!("  Inactive: {inactive}"),
        false,
        None,
    ))?;
    menu.append(&MenuItem::new(
        format!("  Needs Help: {needs_help}"),
        false,
        None,
    ))?;
    menu.append(&PredefinedMenuItem::separator())?;

    let cfg = config::read_config();
    let mut sessions = crate::session::load_all_sessions(state, cfg.group_by_project);
    // The menu shows live sessions only, so label over those: a done session
    // the TUI would still list must not lengthen a live label here.
    sessions.retain(|s| s.status != Status::Done);
    crate::session::relabel(&mut sessions);
    let rows = menu_rows(&sessions, cfg.group_by_project, cfg.show_agent_names);

    let mut session_ids = Vec::new();
    if rows.is_empty() {
        menu.append(&MenuItem::new("No live sessions", false, None))?;
    }
    for row in rows {
        match row {
            MenuRow::Heading(text) => menu.append(&MenuItem::new(text, false, None))?,
            MenuRow::Session { text, id } => {
                // Clickable: focus the session's terminal window (best-effort).
                let item = MenuItem::new(text, true, None);
                menu.append(&item)?;
                session_ids.push((item.id().clone(), id));
            }
        }
    }

    menu.append(&PredefinedMenuItem::separator())?;
    let open_broglow = MenuItem::new("Open BroGlow", true, None);
    let quit = MenuItem::new("Quit", true, None);
    let ids = MenuIds {
        open_broglow: open_broglow.id().clone(),
        quit: quit.id().clone(),
        sessions: session_ids,
    };
    if cfg.show_dashboard_button {
        menu.append(&open_broglow)?;
    }
    menu.append(&quit)?;

    Ok((menu, ids))
}

/// Minimal right-click menu for macOS/Windows: the sessions live in the
/// popover (left click); this stays as a safety hatch so Quit is always
/// reachable even if the webview fails.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn build_fallback_menu(show_dashboard: bool) -> anyhow::Result<(Menu, MenuIds)> {
    let menu = Menu::new();
    let open_broglow = MenuItem::new("Open Dashboard", true, None);
    let quit = MenuItem::new("Quit BroGlow", true, None);
    let ids = MenuIds {
        open_broglow: open_broglow.id().clone(),
        quit: quit.id().clone(),
    };
    if show_dashboard {
        menu.append(&open_broglow)?;
        menu.append(&PredefinedMenuItem::separator())?;
    }
    menu.append(&quit)?;
    Ok((menu, ids))
}

/// Tao drains user events before returning to AppKit. Keep a single wake
/// queued and do the work at MainEventsCleared, even under continuous writes.
#[derive(Default)]
struct TrayRefresh {
    pending: AtomicU8,
}

#[derive(Debug, PartialEq, Eq)]
enum Refresh {
    Sessions,
    Lamp,
}

fn is_write(ev: &notify::Event) -> bool {
    matches!(
        ev.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    )
}

/// Atomic saves report temporary files too. Check both ends of a rename.
pub(crate) fn sessions_changed(ev: &notify::Event) -> bool {
    ev.need_rescan()
        || (is_write(ev)
            && ev
                .paths
                .iter()
                .any(|path| path.ends_with("state.json") || path.ends_with("config.json")))
}

impl TrayRefresh {
    const STATE: u8 = 1;
    const LAMP: u8 = 2;

    fn file_changed(&self, ev: &notify::Event, wake: impl FnOnce()) {
        let changes = if sessions_changed(ev) {
            Self::STATE
        } else if is_write(ev)
            && ev
                .paths
                .iter()
                .any(|path| path.ends_with("lamp-status.json"))
        {
            Self::LAMP
        } else {
            return;
        };
        if self.pending.fetch_or(changes, Ordering::Relaxed) == 0 {
            wake();
        }
    }

    fn request_sessions(&self) {
        self.pending.fetch_or(Self::STATE, Ordering::Relaxed);
    }

    fn take(&self, popover_open: bool) -> Option<Refresh> {
        // Clear before reading so a write during the read schedules another pass.
        let changes = self.pending.swap(0, Ordering::Relaxed);
        if changes & Self::STATE != 0 {
            Some(Refresh::Sessions)
        } else if popover_open && changes & Self::LAMP != 0 {
            Some(Refresh::Lamp)
        } else {
            None
        }
    }
}

/// One reader preserves snapshot order. A busy reader only needs a single
/// follow-up request, regardless of how many changes arrive in the meantime.
struct SessionReader(mpsc::SyncSender<()>);

impl SessionReader {
    fn start(
        read: impl Fn() -> HookState + Send + 'static,
        deliver: impl Fn(Box<HookState>) -> bool + Send + 'static,
    ) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(1);
        thread::Builder::new()
            .name("broglow-sessions".into())
            .spawn(move || {
                while rx.recv().is_ok() {
                    if !deliver(Box::new(read())) {
                        break;
                    }
                }
            })?;
        Ok(Self(tx))
    }

    fn request(&self) {
        let _ = self.0.try_send(());
    }
}

#[cfg(test)]
mod refresh_tests {
    use super::*;
    use notify::event::{CreateKind, ModifyKind, RenameMode};

    #[test]
    fn atomic_writes_cannot_queue_a_refresh_per_notification_ahead_of_clicks() {
        let refresh = TrayRefresh::default();
        let mut wakes = 0;
        // A single atomic save can generate several events for both names.
        let temp = notify::Event::new(EventKind::Create(CreateKind::File))
            .add_path(".state.42.tmp".into());
        let rename = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(".state.42.tmp".into())
            .add_path("state.json".into());
        for _ in 0..100 {
            refresh.file_changed(&temp, || wakes += 1);
            refresh.file_changed(&rename, || wakes += 1);
        }
        assert_eq!(wakes, 1, "only one wake before macOS can handle input");
        assert_eq!(refresh.take(false), Some(Refresh::Sessions));
        // Another save while that snapshot is being read must not be lost.
        refresh.file_changed(&rename, || wakes += 1);
        assert_eq!(wakes, 2);
        assert_eq!(refresh.take(false), Some(Refresh::Sessions));
        assert_eq!(refresh.take(false), None);
    }

    #[test]
    fn lamp_heartbeats_only_refresh_an_open_popover_and_cannot_mask_state_changes() {
        let refresh = TrayRefresh::default();
        let changed = |name: &str| {
            notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(name.into())
        };
        for name in [
            ".state.lock",
            ".state.42.tmp",
            "lamp-status.42.tmp",
            "menubar.log",
        ] {
            refresh.file_changed(&changed(name), || panic!("irrelevant write"));
        }
        let lamp = changed("lamp-status.json");
        refresh.file_changed(&lamp, || {});
        assert_eq!(refresh.take(false), None);
        refresh.file_changed(&lamp, || {});
        assert_eq!(refresh.take(true), Some(Refresh::Lamp));
        refresh.file_changed(&lamp, || {});
        refresh.file_changed(&changed("config.json"), || panic!("already awake"));
        assert_eq!(refresh.take(false), Some(Refresh::Sessions));
        refresh.request_sessions();
        assert_eq!(refresh.take(false), Some(Refresh::Sessions));
        assert_eq!(refresh.take(true), None);
    }

    #[test]
    fn missed_notifications_and_removals_recheck_sessions() {
        let refresh = TrayRefresh::default();
        let mut wakes = 0;
        for event in [
            notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan),
            notify::Event::new(EventKind::Remove(notify::event::RemoveKind::File))
                .add_path("state.json".into()),
        ] {
            refresh.file_changed(&event, || wakes += 1);
            assert_eq!(refresh.take(false), Some(Refresh::Sessions));
        }
        assert_eq!(wakes, 2);
    }

    #[test]
    fn slow_session_read_leaves_input_free_and_keeps_one_follow_up() {
        let (started, reads) = mpsc::channel();
        let (release, stalled) = mpsc::channel();
        let (publish, snapshots) = mpsc::channel();
        let timeout = Duration::from_secs(3);
        let reader = SessionReader::start(
            move || {
                started.send(thread::current().id()).unwrap();
                stalled
                    .recv_timeout(timeout)
                    .expect("reader was not released")
            },
            move |state| publish.send(state).is_ok(),
        )
        .unwrap();
        reader.request();
        assert_ne!(reads.recv_timeout(timeout).unwrap(), thread::current().id());
        // Hold the first read across many event-loop passes. The UI must
        // finish all requests without waiting on the worker or growing a queue.
        for _ in 0..10_000 {
            reader.request();
        }
        drop(reader);
        release.send(HookState::default()).unwrap();
        let mut latest = HookState::default();
        latest.codex_side_chats.insert("latest".into());
        release.send(latest).unwrap();
        assert!(snapshots
            .recv_timeout(timeout)
            .unwrap()
            .codex_side_chats
            .is_empty());
        assert!(snapshots
            .recv_timeout(timeout)
            .unwrap()
            .codex_side_chats
            .contains("latest"));
        reads.recv_timeout(timeout).unwrap();
        assert_eq!(
            reads.recv_timeout(timeout),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
    }
}

enum UserEvent {
    Wake,
    Sessions(Box<HookState>),
    /// Periodic re-evaluation. Session state can go stale with no file write to
    /// watch for — a session's Claude Code process can exit without a
    /// SessionEnd hook (window closed, crash, SIGKILL), so `read_display_state`
    /// reaps it only when something asks. This tick makes the tray icon (and an
    /// open popover) recompute on a timer so a stuck-red light clears itself.
    Tick,
    Menu(MenuEvent),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    Tray(TrayIconEvent),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    Popover(PopoverMsg),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    LampSetupFinished(Option<String>),
    /// Bytes written so far and the total, from the firmware thread.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    FirmwareProgress(usize, usize),
    /// The firmware thread ended: the outcome text, or the failure.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    FirmwareFinished(Result<String, String>),
    /// The background INFO probe of the lamp on USB answered (or did not).
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    UsbLampProbed(String, anyhow::Result<Option<crate::flash::LampInfo>>),
    /// The update check finished: the latest release, or why it failed.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    UpdateChecked(Result<crate::update::Latest, String>),
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    UpgradeFinished(Result<(), String>),
    /// The usage refresher produced a new snapshot (design 1a/1c readout).
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    UsageChanged,
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn start_lamp_setup(
    popover: &mut Popover,
    proxy: &tao::event_loop::EventLoopProxy<UserEvent>,
    mode: crate::ble::SetupMode,
) {
    if popover.setup_busy || popover.flash_busy {
        return;
    }
    popover.setup_busy = true;
    popover.push_state();
    let proxy = proxy.clone();
    thread::spawn(move || {
        let error = crate::ble::pair_from_app(mode).err().map(|e| e.to_string());
        let _ = proxy.send_event(UserEvent::LampSetupFinished(error));
    });
}

/// Write the bundled firmware to the single USB lamp in the background. The
/// flash code pauses mirroring itself; the tray only serializes it against
/// USB setup and lamp edits.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn start_firmware_update(
    popover: &mut Popover,
    proxy: &tao::event_loop::EventLoopProxy<UserEvent>,
    force: bool,
    probe_id: Option<u64>,
) {
    if popover.setup_busy || popover.flash_busy {
        return;
    }
    let mode = match (&popover.usb_lamp, probe_id) {
        (Some(board), Some(id)) => board.flash_mode(id, force),
        (None, None) if !force => {
            // Only USB mirroring can offer Check and update without a probe.
            let cfg = config::read_config();
            (cfg.led_enabled && cfg.led_transport == config::LedTransport::Usb)
                .then_some(crate::flash::FlashMode::Update)
        }
        _ => None,
    };
    let Some(mode) = mode else {
        popover.firmware_result(Err("USB device changed. Check the board again.".into()));
        return;
    };
    popover.firmware_started();
    let proxy = proxy.clone();
    thread::spawn(move || {
        let progress = proxy.clone();
        let result = crate::flash::update(
            None,
            None,
            mode,
            &mut |_, _| Ok(true),
            &mut |done, total| {
                let _ = progress.send_event(UserEvent::FirmwareProgress(done, total));
            },
        )
        .map(|outcome| outcome.to_string())
        .map_err(|error| format!("{error:#}"));
        let _ = proxy.send_event(UserEvent::FirmwareFinished(result));
    });
}

/// Ask GitHub for the latest release on a thread; Settings shows the answer.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn start_update_check(popover: &mut Popover, proxy: &tao::event_loop::EventLoopProxy<UserEvent>) {
    if popover.update.checking || popover.update.upgrading {
        return;
    }
    popover.update.checking = true;
    popover.push_state();
    let proxy = proxy.clone();
    thread::spawn(move || {
        let result = crate::update::check().map_err(|error| format!("{error:#}"));
        let _ = proxy.send_event(UserEvent::UpdateChecked(result));
    });
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
fn start_app_upgrade(popover: &mut Popover, proxy: &tao::event_loop::EventLoopProxy<UserEvent>) {
    if !popover.update.begin_upgrade() {
        return;
    }
    popover.push_state();
    let proxy = proxy.clone();
    thread::spawn(move || {
        let result = crate::update::upgrade_with_homebrew().map_err(|error| format!("{error:#}"));
        let _ = proxy.send_event(UserEvent::UpgradeFinished(result));
    });
}

/// Quotas belong to each agent; never combine percentages across providers.
#[cfg(any(test, target_os = "macos", target_os = "windows"))]
fn snapshot_readout(u: &usage::UsageSnapshot) -> Option<String> {
    let quotas: Vec<String> = u
        .agents
        .iter()
        .filter_map(|agent| {
            let limit = agent.limits.first()?;
            Some(format!("{} {:.0}%", agent.label, limit.used_percent))
        })
        .collect();
    if quotas.is_empty() {
        (u.today_tokens > 0).then(|| format!("{} tok", usage::compact_tokens(u.today_tokens)))
    } else {
        Some(quotas.join(" · "))
    }
}

/// Hiding the readout leaves opt-in collection and popover usage untouched.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn apply_readout(tray: &tray_icon::TrayIcon) {
    let cfg = config::read_config();
    let snapshot = (cfg.usage_enabled && cfg.show_usage_in_menu_bar)
        .then(usage::latest)
        .flatten();
    let text = snapshot.as_ref().and_then(snapshot_readout);
    #[cfg(target_os = "macos")]
    crate::menubar_usage::set_readout(tray, snapshot.as_ref(), text.as_deref());
    #[cfg(target_os = "windows")]
    {
        let tooltip = match text {
            Some(t) => format!("BroGlow — {t}"),
            None => "BroGlow".to_string(),
        };
        let _ = tray.set_tooltip(Some(tooltip));
    }
}

pub fn run(_show_on_launch: bool) -> anyhow::Result<()> {
    // Guard against running a second tray daemon (e.g. re-running
    // `broglow install`, or a user manually launching `broglow menubar`
    // while the autostart instance is already up). Two daemons means two
    // tray icons and two LED/net background threads fighting over the same
    // serial port.
    #[cfg(target_os = "windows")]
    if !acquire_single_instance_lock() {
        println!("broglow tray is already running — not starting a second instance.");
        return Ok(());
    }

    // On Windows this binary is a console app (it also hosts the TUI), so the
    // tray daemon would otherwise leave an empty console window open. Hide it.
    #[cfg(target_os = "windows")]
    hide_console_window();

    // Fail before writing hooks if this session cannot run a graphical tray.
    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();

    // One tray per user: `install` and the TUI's `t` spawn the daemon
    // without checking first, so a second launch must exit. Taken only once
    // a graphical session exists, so a headless launch touches no files.
    // Windows uses the named mutex above.
    #[cfg(unix)]
    let _instance_lock = acquire_instance_lock()?;

    // If the daemon is up but the hooks were never registered (e.g. launched
    // manually before `broglow install`), wire them in so sessions report
    // status. Hooks only — never autostart from here, or we'd spawn a duplicate
    // tray (see first_run_setup_daemon).
    crate::first_run_setup_daemon();

    // macOS: keep the daemon out of the Dock / app switcher (menu-bar only).
    #[cfg(target_os = "macos")]
    event_loop.set_activation_policy(ActivationPolicy::Accessory);

    let proxy_for_menu = event_loop.create_proxy();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        let _ = proxy_for_menu.send_event(UserEvent::Menu(event));
    }));

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let proxy_for_tray = event_loop.create_proxy();
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            let _ = proxy_for_tray.send_event(UserEvent::Tray(event));
        }));
    }

    // Drive enabled lamps in the background; USB setup separately pauses this
    // worker and acquires its lease before identifying a newly attached board.
    thread::spawn(|| crate::led::run_daemon());

    let proxy = event_loop.create_proxy();
    let reader = SessionReader::start(read_display_state, move |state| {
        proxy.send_event(UserEvent::Sessions(state)).is_ok()
    })?;
    reader.request();

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut dashboard_visible = config::read_config().show_dashboard_button;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let (menu, mut ids) = build_fallback_menu(dashboard_visible)?;
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let (menu, mut ids) = build_menu(&HookState::default())?;

    #[allow(unused_mut)]
    let mut tray_builder = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_icon(icon_for(Aggregate::None)?)
        .with_tooltip("BroGlow");
    // Left click opens the popover; the native menu stays on right click.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        tray_builder = tray_builder.with_menu_on_left_click(false);
    }
    let tray = tray_builder.build().context("Building tray icon")?;

    // Hooks name a Claude session only on its next turn; title idle ones now.
    // The state watcher re-renders once the names land.
    std::thread::spawn(|| {
        let _ = crate::hook::backfill_claude_titles();
    });

    // Usage readout (design 1a/1c): a background thread scans the transcript
    // JSONLs / plan endpoint and wakes the loop whenever a snapshot lands.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        let proxy = event_loop.create_proxy();
        usage::spawn_refresher(move || {
            let _ = proxy.send_event(UserEvent::UsageChanged);
        });
    }

    // One quiet update check per start, a little after launch; failures are
    // simply shown as "not checked" in Settings until the next start or click.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let startup_update_check = config::read_config().check_updates_on_startup;

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut popover = {
        let proxy = event_loop.create_proxy();
        Popover::new(&event_loop, move |msg| {
            let _ = proxy.send_event(UserEvent::Popover(msg));
        })?
    };
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    if startup_update_check {
        popover.update.checking = true;
        let proxy = event_loop.create_proxy();
        thread::spawn(move || {
            thread::sleep(std::time::Duration::from_secs(10));
            let result = crate::update::check().map_err(|error| format!("{error:#}"));
            let _ = proxy.send_event(UserEvent::UpdateChecked(result));
        });
    }

    // Dev aid: open the popover immediately at a synthetic anchor so it can
    // be inspected/screenshotted without clicking the real tray icon. The
    // anchor mimics where the real icon lives — top of the screen on macOS
    // (menu bar), bottom on Windows (taskbar tray). The card opens on the
    // opposite side of the anchor, so a top-of-screen anchor on Windows
    // would push it off-screen above the monitor, where per-monitor DPI
    // assignment is ambiguous and flip-flops.
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    if std::env::var_os(crate::popover::DEBUG_ENV).is_some() {
        #[cfg(target_os = "macos")]
        let anchor_y = 0.0;
        #[cfg(target_os = "windows")]
        let anchor_y = {
            #[link(name = "user32")]
            extern "system" {
                fn GetSystemMetrics(index: i32) -> i32;
            }
            // SM_CYSCREEN: primary monitor height — anchor at its bottom edge
            // like a real tray icon.
            f64::from(unsafe { GetSystemMetrics(1) }) - 48.0
        };
        popover.open_at(tray_icon::Rect {
            position: tao::dpi::PhysicalPosition::new(1200.0, anchor_y),
            size: tao::dpi::PhysicalSize::new(48, 48),
        });
    }

    let refresh = Arc::new(TrayRefresh::default());
    let watched = Arc::clone(&refresh);
    let proxy_for_watcher = event_loop.create_proxy();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(ev) = res {
            watched.file_changed(&ev, || {
                let _ = proxy_for_watcher.send_event(UserEvent::Wake);
            });
        }
    });
    if let (Ok(watcher), Some(dir)) = (&mut watcher, state::state_file_path().parent()) {
        let _ = std::fs::create_dir_all(dir);
        let _ = watcher.watch(dir, RecursiveMode::NonRecursive);
    }

    // Periodic tick so the tray recomputes even when no file event fires — the
    // case that leaves a killed session's light stuck (its process exited
    // without a SessionEnd hook, so nothing writes state.json again). Matches
    // the TUI's 5s refresh cadence.
    let proxy_for_tick = event_loop.create_proxy();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(5));
        if proxy_for_tick.send_event(UserEvent::Tick).is_err() {
            break; // event loop gone; stop ticking.
        }
    });

    let mut current_icon = Aggregate::None;
    let mut tray_holder = Some(tray);
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let setup_proxy = event_loop.create_proxy();
    #[cfg(target_os = "macos")]
    let mut usb_auto_pair = crate::ble::UsbAutoPair::default();
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut usb_probe_in_flight = false;
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    let mut usb_probe_id = 0;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        // Finder/Spotlight should reveal the controls, including an already-running app.
        #[cfg(target_os = "macos")]
        if matches!(event, Event::Reopen { .. })
            || (_show_on_launch && matches!(event, Event::NewEvents(tao::event::StartCause::Init)))
        {
            if let Some(rect) = tray_holder.as_ref().and_then(|tray| tray.rect()) {
                popover.open_at(rect);
                refresh.request_sessions();
            }
        }

        match event {
            Event::MainEventsCleared => {
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                let popover_open = popover.is_open_or_opening();
                #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                let popover_open = false;
                match refresh.take(popover_open) {
                    Some(Refresh::Sessions) => reader.request(),
                    Some(Refresh::Lamp) => {
                        #[cfg(any(target_os = "macos", target_os = "windows"))]
                        popover.push_state();
                    }
                    None => {}
                }
            }
            Event::UserEvent(UserEvent::Sessions(state)) => {
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                {
                    let visible = config::read_config().show_dashboard_button;
                    if visible != dashboard_visible {
                        if let Ok((menu, new_ids)) = build_fallback_menu(visible) {
                            if let Some(tray) = tray_holder.as_ref() {
                                tray.set_menu(Some(Box::new(menu)));
                            }
                            ids = new_ids;
                            dashboard_visible = visible;
                        }
                    }
                }
                if let Some(tray) = tray_holder.as_ref() {
                    update_icon(tray, &mut current_icon, &state);
                }
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                {
                    popover.state = state;
                    if popover.is_open_or_opening() {
                        popover.push_state();
                    }
                }
                #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                if let Ok((menu, new_ids)) = build_menu(&state) {
                    if let Some(tray) = tray_holder.as_ref() {
                        tray.set_menu(Some(Box::new(menu)));
                    }
                    ids = new_ids;
                }
            }
            Event::UserEvent(UserEvent::Tick) => {
                // Five-second polling can miss a faster unplug/replug; switch
                // to USB hotplug events if that ever matters.
                #[cfg(target_os = "macos")]
                if !popover.setup_busy && !popover.flash_busy && !usb_probe_in_flight {
                    if let Some(mode) = usb_auto_pair.poll() {
                        start_lamp_setup(&mut popover, &setup_proxy, mode);
                    }
                }
                // Name the lamp on USB and learn its firmware for Lamp details.
                // One probe per attachment, refreshed each minute; never while
                // setup or a flash owns the cable, nor while USB mirroring does.
                #[cfg(any(target_os = "macos", target_os = "windows"))]
                if !popover.setup_busy && !popover.flash_busy && !usb_probe_in_flight {
                    match crate::flash::usb_lamp_port() {
                        Ok(port) => {
                            let cfg = config::read_config();
                            let cable_held =
                                cfg.led_enabled && cfg.led_transport == config::LedTransport::Usb;
                            let fresh = popover.usb_lamp.as_ref().is_some_and(|lamp| {
                                lamp.port == port
                                    && lamp.info.is_ok() // Retry a failed read on the next tick.
                                    && lamp.at.elapsed() < std::time::Duration::from_secs(60)
                            });
                            if cable_held {
                                if popover.usb_lamp.is_some() {
                                    popover.set_usb_lamp(None);
                                }
                            } else if !fresh {
                                if popover
                                    .usb_lamp
                                    .as_ref()
                                    .is_some_and(|lamp| lamp.port != port)
                                {
                                    popover.set_usb_lamp(None);
                                }
                                usb_probe_in_flight = true;
                                let proxy = setup_proxy.clone();
                                thread::spawn(move || {
                                    let info = crate::flash::probe(&port);
                                    let _ = proxy.send_event(UserEvent::UsbLampProbed(port, info));
                                });
                            }
                        }
                        Err(_) => {
                            if popover.usb_lamp.is_some() {
                                popover.set_usb_lamp(None);
                            }
                        }
                    }
                }
                refresh.request_sessions();
            }
            Event::UserEvent(UserEvent::Menu(ev)) => {
                if ev.id == ids.open_broglow {
                    open_dashboard();
                } else if ev.id == ids.quit {
                    tray_holder.take();
                    std::process::exit(0);
                } else {
                    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                    if let Some((_, sid)) = ids.sessions.iter().find(|(mid, _)| *mid == ev.id) {
                        let sid = sid.clone();
                        thread::spawn(move || {
                            if let Some(s) = read_display_state().sessions.get(&sid) {
                                let _ = crate::terminal::focus(
                                    &sid,
                                    s.harness.as_deref(),
                                    s.terminal.as_ref(),
                                    s.project_path.as_deref(),
                                );
                            }
                        });
                    }
                }
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::UsageChanged) => {
                if let Some(tray) = tray_holder.as_ref() {
                    apply_readout(tray);
                }
                // The popover payload embeds the snapshot; refresh it so an
                // open popover's usage section tracks the readout.
                if popover.is_open_or_opening() {
                    popover.push_state();
                }
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::Tray(TrayIconEvent::Click {
                rect,
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            })) => {
                if popover.is_visible() {
                    popover.hide();
                } else if !popover.just_dismissed() {
                    popover.open_at(rect);
                    refresh.request_sessions();
                }
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::LampSetupFinished(error)) => {
                popover.lamp_setup_result(error);
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::FirmwareProgress(done, total)) => {
                popover.firmware_progress(done, total);
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::FirmwareFinished(result)) => {
                popover.firmware_result(result);
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::UpdateChecked(result)) => {
                popover.update_checked(result);
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::UpgradeFinished(result)) => {
                popover.update.finish_upgrade(result);
                popover.push_state();
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::UsbLampProbed(port, info)) => {
                usb_probe_in_flight = false;
                usb_probe_id += 1;
                popover.set_usb_lamp(Some(crate::popover::UsbLamp {
                    probe_id: usb_probe_id,
                    port,
                    info,
                    at: std::time::Instant::now(),
                }));
            }
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::UserEvent(UserEvent::Popover(msg)) => match msg {
                PopoverMsg::AddLamp => {
                    start_lamp_setup(&mut popover, &setup_proxy, crate::ble::SetupMode::Manual);
                }
                PopoverMsg::UpdateFirmware { force, probe_id } => {
                    start_firmware_update(&mut popover, &setup_proxy, force, probe_id);
                }
                PopoverMsg::SetLed { .. }
                | PopoverMsg::ForgetLamp { .. }
                | PopoverMsg::RenameLamp { .. }
                | PopoverMsg::IdentifyLamp { .. }
                | PopoverMsg::SetBrightness { .. }
                | PopoverMsg::SetLampBrightness { .. }
                | PopoverMsg::PreviewBrightness { .. }
                    if popover.setup_busy || popover.flash_busy => {}
                PopoverMsg::Ready => popover.push_state(),
                PopoverMsg::Resize { height, dpr } => popover.on_resize(height, dpr),
                PopoverMsg::Focus { id } => {
                    popover.hide();
                    focus_session(&id, popover.state.sessions.get(&id));
                }
                PopoverMsg::ClearSession { .. } | PopoverMsg::ClearPaused => {
                    let result = if let PopoverMsg::ClearSession { id } = msg {
                        state::clear_session(&id)
                    } else {
                        state::clear_paused_sessions()
                    };
                    let error = result
                        .err()
                        .map(|error| format!("Could not dismiss sessions: {error}"));
                    refresh.request_sessions();
                    popover.config_action_result(error);
                }
                PopoverMsg::Dashboard => {
                    popover.hide();
                    open_dashboard();
                }
                PopoverMsg::Quit => {
                    tray_holder.take();
                    std::process::exit(0);
                }
                PopoverMsg::Hide => popover.hide(),
                PopoverMsg::SetYellowMode { mode } => {
                    let error = config::update_config(|cfg| {
                        cfg.yellow_mode = mode;
                        Ok(())
                    })
                    .err()
                    .map(|error| format!("Could not save yellow mode: {error}"));
                    // The config write also lands in the watched directory and
                    // triggers a refresh, but update directly so the icon
                    // and popover can't lag behind the click.
                    if let Some(tray) = tray_holder.as_ref() {
                        update_icon(tray, &mut current_icon, &popover.state);
                    }
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetDashboardButton { enabled } => {
                    let error = config::set_dashboard_button(enabled)
                        .err()
                        .map(|error| format!("Could not save Dashboard setting: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetAgentNames { enabled } => {
                    let error = config::set_agent_names(enabled)
                        .err()
                        .map(|error| format!("Could not save agent name setting: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetGroupByProject { enabled } => {
                    let error = config::set_group_by_project(enabled)
                        .err()
                        .map(|error| format!("Could not save project grouping: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetPopoverReset { enabled } => {
                    let error = config::update_config(|cfg| {
                        cfg.popover_reset_enabled = enabled;
                        Ok(())
                    })
                    .err()
                    .map(|error| format!("Could not save popover reset setting: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetPopoverResetMinutes { minutes } => {
                    let error = config::update_config(|cfg| {
                        cfg.popover_reset_minutes = minutes;
                        Ok(())
                    })
                    .err()
                    .map(|error| format!("Could not save popover reset timeout: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetAutoAddForgottenUsb { enabled } => {
                    let error = config::update_config(|cfg| {
                        cfg.auto_add_forgotten_usb = enabled;
                        Ok(())
                    })
                    .err()
                    .map(|error| format!("Could not save USB lamp setting: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetUsage { enabled } => {
                    let error = config::update_config(|cfg| {
                        cfg.usage_enabled = enabled;
                        Ok(())
                    })
                    .err()
                    .map(|error| format!("Could not save usage settings: {error}"));
                    // Flip the tray readout and the popover's usage section
                    // immediately. When enabling, the readout stays blank until
                    // the first scan lands (seconds later); when disabling, it
                    // clears now instead of waiting for the refresher.
                    if let Some(tray) = tray_holder.as_ref() {
                        apply_readout(tray);
                    }
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetCheckUpdatesOnStartup { enabled } => {
                    let error = config::update_config(|cfg| {
                        cfg.check_updates_on_startup = enabled;
                        Ok(())
                    })
                    .err()
                    .map(|error| format!("Could not save update-check setting: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::CheckUpdates => start_update_check(&mut popover, &setup_proxy),
                PopoverMsg::UpgradeApp => start_app_upgrade(&mut popover, &setup_proxy),
                PopoverMsg::OpenReleaseNotes => {
                    let url = popover
                        .update
                        .latest
                        .as_ref()
                        .map(|latest| latest.url.clone())
                        .unwrap_or_else(|| crate::update::RELEASES_LATEST.to_string());
                    let error = crate::update::open_url(&url)
                        .err()
                        .map(|error| format!("Could not open the release page: {error:#}"));
                    popover.config_action_result(error);
                }
                PopoverMsg::SetUsageInMenuBar { enabled } => {
                    let error = config::update_config(|cfg| {
                        cfg.show_usage_in_menu_bar = enabled;
                        Ok(())
                    })
                    .err()
                    .map(|error| format!("Could not save menu-bar usage setting: {error}"));
                    if let Some(tray) = tray_holder.as_ref() {
                        apply_readout(tray);
                    }
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetLed { enabled } => {
                    let error = config::update_config(|cfg| {
                        cfg.led_enabled = enabled;
                        Ok(())
                    })
                    .err()
                    .map(|error| format!("Could not save lamp setting: {error}"));
                    // The LED daemon thread re-reads config on its own poll and
                    // (dis)connects within a couple of seconds; refresh the
                    // popover now so the footer indicator flips immediately.
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::ForgetLamp { id } => {
                    let error = crate::ble::command(crate::ble::BleCommand::Remove { id })
                        .err()
                        .map(|error| format!("Could not forget lamp: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::RenameLamp { id, name } => {
                    let error = crate::ble::command(crate::ble::BleCommand::Rename { id, name })
                        .err()
                        .map(|error| format!("Could not save lamp name: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::IdentifyLamp { id } => {
                    let error = crate::ble::identify_lamp(&id)
                        .err()
                        .map(|error| format!("Could not identify lamp: {error}"));
                    popover.config_action_result(error);
                }
                PopoverMsg::SetBrightness { percent } => {
                    let error = crate::ble::command(crate::ble::BleCommand::Brightness {
                        percent,
                        id: None,
                    })
                    .err()
                    .map(|error| format!("Could not save light brightness: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::SetLampBrightness { id, percent } => {
                    let error = crate::ble::command(crate::ble::BleCommand::Brightness {
                        percent,
                        id: Some(id),
                    })
                    .err()
                    .map(|error| format!("Could not save lamp brightness: {error}"));
                    popover.push_state();
                    popover.config_action_result(error);
                }
                PopoverMsg::PreviewBrightness { id, percent } => {
                    if let Some(id) = id {
                        if let Err(error) = crate::ble::preview_lamp_brightness(&id, percent) {
                            eprintln!("Could not preview lamp brightness: {error}");
                        }
                    } else {
                        crate::ble::preview_brightness(percent);
                    }
                }
            },
            // Dismiss like a real popover: losing focus (clicking anywhere
            // else) hides it.
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Focused(false),
                ..
            } if window_id == popover.window_id() => popover.on_focus_lost(),
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            Event::WindowEvent {
                window_id,
                event: WindowEvent::CloseRequested,
                ..
            } if window_id == popover.window_id() => popover.hide(),
            // Windows: when the popover crosses (or is assigned) a monitor
            // DPI boundary, tao rescales it to the monitor's DPI — but
            // WebView2 renders at its own devicePixelRatio, which can differ
            // (e.g. a stale system DPI from logon). Keep the window at the
            // size derived from the page's reported ratio; overriding
            // new_inner_size here replaces tao's suggested rescale.
            #[cfg(target_os = "windows")]
            Event::WindowEvent {
                window_id,
                event: WindowEvent::ScaleFactorChanged { new_inner_size, .. },
                ..
            } if window_id == popover.window_id() => {
                if let Some(want) = popover.wanted_physical() {
                    *new_inner_size = want;
                }
            }
            // Belt to the veto's suspenders: if a resize still lands off the
            // wanted size (tao's DPI rescale ignoring the override above),
            // snap back.
            #[cfg(target_os = "windows")]
            Event::WindowEvent {
                window_id,
                event: WindowEvent::Resized(new_size),
                ..
            } if window_id == popover.window_id() => popover.on_window_resized(new_size),
            _ => {}
        }
    })
}

/// Bring the terminal window or desktop task hosting a session to the front, using the
/// identity the hook captured (tty / terminal session ids / host app /
/// ancestor processes — see `terminal::focus`). Falls back to opening the
/// dashboard when enabled and the window can't be found.
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn focus_session(session_id: &str, session: Option<&state::SessionStatus>) {
    let session_id = session_id.to_owned();
    let session = session.cloned();
    // Focusing shells out (osascript/open can take a few hundred ms); keep it
    // off the event loop.
    thread::spawn(move || {
        let focused = session.as_ref().is_some_and(|s| {
            crate::terminal::focus(
                &session_id,
                s.harness.as_deref(),
                s.terminal.as_ref(),
                s.project_path.as_deref(),
            )
        });
        if !focused {
            open_dashboard();
        }
    });
}

fn open_dashboard() {
    if config::read_config().show_dashboard_button {
        launch_dashboard();
    }
}

/// Launch the TUI dashboard in a fresh terminal window from the tray menu.
#[cfg(target_os = "macos")]
fn launch_dashboard() {
    let (Ok(exe), Ok(data), Ok(t3)) = (
        std::env::current_exe(),
        std::path::absolute(config::data_dir()),
        crate::absolute_t3_home(),
    ) else {
        return;
    };
    // Terminal starts a fresh shell. Pass the command as data to AppleScript
    // and quote each argument separately for that shell.
    let _ = std::process::Command::new("osascript")
        .args([
            "-e",
            r#"on run argv
    tell application "Terminal"
        do script (item 1 of argv)
        activate
    end tell
end run"#,
        ])
        .arg(dashboard_command(&exe, &data, t3.as_deref()))
        .spawn();
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn dashboard_command(
    exe: &std::path::Path,
    data: &std::path::Path,
    t3: Option<&std::path::Path>,
) -> String {
    let quote =
        |path: &std::path::Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
    let source = t3.map_or_else(
        || "-u T3CODE_HOME".to_owned(),
        |path| format!("T3CODE_HOME={}", quote(path)),
    );
    format!(
        "/usr/bin/env {source} BROGLOW_HOME={} {}",
        quote(data),
        quote(exe)
    )
}

#[cfg(all(test, unix))]
#[test]
fn dashboard_uses_the_tray_paths_even_in_a_different_shell() {
    use std::path::Path;
    let data = Path::new("/test/Jo's $data; echo wrong");
    let t3 = Path::new("/test/$(false) home");
    for home in [Some(t3), None] {
        let cmd = dashboard_command(Path::new("/usr/bin/env"), data, home);
        let result = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(cmd)
            .env_clear()
            .env("T3CODE_HOME", "other")
            .output()
            .unwrap();
        assert!(result.status.success());
        let output = String::from_utf8(result.stdout).unwrap();
        assert!(output
            .lines()
            .any(|line| line == format!("BROGLOW_HOME={}", data.display())));
        assert_eq!(
            output
                .lines()
                .find_map(|line| line.strip_prefix("T3CODE_HOME=")),
            home.and_then(Path::to_str)
        );
    }
}

/// Launch the TUI dashboard in a fresh console window. Prefers Windows Terminal
/// (`wt`) when available, falling back to a plain console via `cmd /c start`.
/// Uses the running executable's own path so it works before install puts
/// `broglow` on PATH.
#[cfg(target_os = "windows")]
fn launch_dashboard() {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "broglow".to_string());

    if std::process::Command::new("wt")
        .args(["-w", "0", "nt", &exe])
        .spawn()
        .is_ok()
    {
        return;
    }

    // `start` needs an (empty) title argument when the target path is quoted.
    let _ = std::process::Command::new("cmd")
        .args(["/C", "start", "", &exe])
        .spawn();
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn launch_dashboard() {
    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "broglow".to_string());
    // Best effort across common Linux terminal emulators.
    for term in ["x-terminal-emulator", "gnome-terminal", "konsole", "xterm"] {
        if std::process::Command::new(term)
            .args(["-e", &exe])
            .spawn()
            .is_ok()
        {
            return;
        }
    }
}

/// One process-lifetime lock per user, independent of BROGLOW_HOME. Creating
/// it must not create the data directory used as the first-run setup marker.
#[cfg(unix)]
pub(crate) const INSTANCE_LOCK_NAME: &str = ".broglow-menubar.lock";

#[cfg(unix)]
pub(crate) fn instance_lock_path() -> std::path::PathBuf {
    config::default_data_dir().with_file_name(INSTANCE_LOCK_NAME)
}

#[cfg(unix)]
fn acquire_instance_lock() -> anyhow::Result<Vec<std::fs::File>> {
    use std::os::unix::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new()
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(instance_lock_path())?;
    lock.try_lock()
        .map_err(|e| anyhow::anyhow!("A BroGlow tray service is already running: {e}"))?;
    let mut locks = legacy_instance_locks()?;
    locks.push(lock);
    Ok(locks)
}

/// Older trays locked the file beside their config. Keep those locks for
/// the lifetime of the new tray, even when the installer changed BROGLOW_HOME.
#[cfg(unix)]
pub(crate) fn legacy_instance_locks() -> anyhow::Result<Vec<std::fs::File>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut locks = Vec::new();
    let mut seen = None;
    for dir in [config::data_dir(), config::default_data_dir()] {
        let path = dir.join(".menubar.lock");
        let file = match std::fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("Opening {}", path.display())),
        };
        let meta = file.metadata()?;
        anyhow::ensure!(meta.is_file(), "Invalid tray lock: {}", path.display());
        // A custom path can be an alias of the default directory.
        let identity = (meta.dev(), meta.ino());
        if seen == Some(identity) {
            continue;
        }
        file.try_lock().with_context(|| {
            format!(
                "Quit the older BroGlow tray using {} and retry",
                path.display()
            )
        })?;
        seen = Some(identity);
        locks.push(file);
    }
    Ok(locks)
}

/// Acquire a process-lifetime named mutex to ensure only one tray daemon runs
/// at a time. Returns `true` if this process is the sole holder (safe to
/// proceed), `false` if another instance already holds it.
#[cfg(target_os = "windows")]
fn acquire_single_instance_lock() -> bool {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::System::Threading::CreateMutexW;

    // UTF-16, NUL-terminated, "Local\" scope keeps it per-session.
    let name: Vec<u16> = MUTEX_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    unsafe {
        let handle = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        let already_running = GetLastError() == ERROR_ALREADY_EXISTS;

        if handle.is_null() {
            // Couldn't create the mutex at all; fail open rather than refuse
            // to start the tray.
            return true;
        }

        // Intentionally leak the handle (never call CloseHandle): we want the
        // mutex held for the entire lifetime of this process so later
        // launches see ERROR_ALREADY_EXISTS. Windows releases it
        // automatically when the process exits (normally or via
        // TerminateProcess), so there is no real leak in practice.

        !already_running
    }
}

/// Hide the tray daemon's console window on Windows so it runs purely in the
/// background. This is a backstop for classic conhost setups (e.g. Windows
/// Terminal not set as the default host) — the primary fix is that
/// `install_run_key` in `main.rs` launches via `conhost.exe --headless`,
/// which sidesteps the pseudoconsole-hiding bug entirely
/// (see https://github.com/microsoft/terminal/issues/12570). When this
/// function does apply, it only ever hides a console window; it has no
/// effect on where stdout/stderr go.
#[cfg(target_os = "windows")]
fn hide_console_window() {
    use windows_sys::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    use windows_sys::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};
    unsafe {
        // Only hide a console we own. When launched at login (its own fresh
        // console) we're the sole attached process and hiding is correct; when
        // run in the foreground from a terminal, a parent shell shares the
        // console, so hiding its window would hide the user's terminal — skip.
        let mut buf = [0u32; 2];
        if GetConsoleProcessList(buf.as_mut_ptr(), buf.len() as u32) != 1 {
            return;
        }
        let hwnd = GetConsoleWindow();
        if !hwnd.is_null() {
            ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(test)]
mod menu_rows_tests {
    use super::{menu_rows, MenuRow};
    use crate::session::DisplaySession;
    use crate::state::Status;

    fn session(id: &str, status: Status, project: &str, harness: Option<&str>) -> DisplaySession {
        DisplaySession {
            session_id: id.into(),
            name: format!("Task {id}"),
            status,
            capacity_blocked: false,
            project_name: if project.is_empty() {
                crate::session::NO_PROJECT.into()
            } else {
                project.rsplit('/').next().unwrap().into()
            },
            project_path: project.into(),
            last_updated: String::new(),
            host: None,
            harness: harness.map(str::to_string),
        }
    }

    #[test]
    fn menu_rows_group_under_project_headings_and_drop_done_sessions() {
        // Already in the shared order: grouped by project, done inside its group.
        let sessions = vec![
            session("help", Status::NeedsHelp, "/a/recco", None),
            session("review", Status::Active, "/a/recco", Some("codex")),
            session("old", Status::Done, "/a/recco", None),
            session("notes", Status::Inactive, "", Some("copilot")),
        ];
        let text = |row: &MenuRow| match row {
            MenuRow::Heading(t) => t.clone(),
            MenuRow::Session { text, .. } => text.clone(),
        };
        let grouped: Vec<String> = menu_rows(&sessions, true, true).iter().map(text).collect();
        assert_eq!(
            grouped,
            [
                "📁 recco",
                "  🔴 Task help (needs help) — [cc] Claude",
                "  🟢 Task review (working) — [cx] Codex",
                "📁 No project",
                "  🟠 Task notes (paused) — [co] Copilot",
            ]
        );
        let tags: Vec<String> = menu_rows(&sessions, true, false).iter().map(text).collect();
        assert_eq!(tags[1], "  🔴 Task help (needs help) — [cc]");
        assert!(
            matches!(&menu_rows(&sessions, true, true)[1], MenuRow::Session { id, .. } if id == "help")
        );

        let flat: Vec<String> = menu_rows(&sessions, false, true).iter().map(text).collect();
        assert_eq!(
            flat,
            [
                "🔴 Task help (needs help) — [cc] Claude · recco",
                "🟢 Task review (working) — [cx] Codex · recco",
                "🟠 Task notes (paused) — [co] Copilot · No project",
            ]
        );
        assert!(menu_rows(&[], true, true).is_empty());
    }

    #[test]
    fn capacity_menu_row_names_the_failure_and_keeps_its_focus_target() {
        let mut capacity = session(
            "capacity",
            Status::NeedsHelp,
            "/work/broglow",
            Some("codex"),
        );
        capacity.capacity_blocked = true;
        let rows = menu_rows(&[capacity], false, true);
        assert!(matches!(&rows[0], MenuRow::Session { text, id }
            if text == "🔴 Task capacity (Model at capacity) — [cx] Codex · broglow"
                && id == "capacity"));
    }
}

#[cfg(test)]
mod usage_readout_tests {
    use super::snapshot_readout;
    use crate::usage::{AgentUsage, UsageLimit, UsageSnapshot};

    #[test]
    fn quotas_are_named_per_agent_instead_of_added() {
        let snapshot = UsageSnapshot {
            today_tokens: 50_000,
            agents: vec![
                AgentUsage {
                    harness: "claude",
                    label: "Claude",
                    badge: "cc",
                    limits: vec![UsageLimit {
                        label: "Week".into(),
                        used_percent: 32.0,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                AgentUsage {
                    harness: "codex",
                    label: "Codex",
                    badge: "cx",
                    limits: vec![UsageLimit {
                        label: "5h block".into(),
                        used_percent: 7.0,
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                AgentUsage {
                    badge: "oc",
                    today_tokens: 50_000,
                    ..Default::default()
                },
            ],
        };
        assert_eq!(
            snapshot_readout(&snapshot).as_deref(),
            Some("Claude 32% · Codex 7%")
        );
    }

    #[test]
    fn tokens_are_the_fallback_when_no_agent_has_limits() {
        let mut snapshot = UsageSnapshot::default();
        assert_eq!(snapshot_readout(&snapshot), None);
        snapshot.today_tokens = 50_000;
        assert_eq!(snapshot_readout(&snapshot).as_deref(), Some("50k tok"));
    }
}
