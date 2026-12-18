use std::collections::HashMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use notify::{RecursiveMode, Watcher};
use ratatui::{backend::CrosstermBackend, widgets::TableState, Terminal};

use crate::config;
use crate::led;
use crate::menubar::{self, sessions_changed};
use crate::notification::send_notification;
use crate::session::{load_all_sessions, DisplaySession};
use crate::state::{self, read_display_state, Status};
use crate::ui;

pub(crate) const STATUS_DURATION: Duration = Duration::from_secs(4);

pub struct App {
    pub sessions: Vec<DisplaySession>,
    pub table_state: TableState,
    pub should_quit: bool,
    pub lamp_details: bool,
    pub lamp_details_scroll: u16,
    /// Whether ESP32 status LEDs are enabled (mirrors `config.json`).
    pub led_enabled: bool,
    /// Draw 24-bit colors; otherwise the renderer maps them to 256 colors.
    pub truecolor: bool,
    /// Name each session's agent beside its tag (mirrors `config.json`).
    pub show_agent_names: bool,
    /// Rows come in project groups (mirrors `config.json`); the renderer
    /// brightens the project name on the first row of each group.
    pub group_by_project: bool,
    pub led_transport: config::LedTransport,
    pub led_selected_count: usize,
    /// Cached worker result; UI refresh never initializes Bluetooth.
    pub led_status: led::ConnectionStatus,
    /// Whether the tray daemon is running (refreshed on the same timer);
    /// `t` starts it.
    pub tray_running: bool,
    /// Transient one-line feedback shown in the status bar (message + when set).
    pub status_message: Option<(String, Instant)>,
    previous_statuses: HashMap<String, Status>,
}

impl App {
    pub fn new() -> Self {
        let hook_state = read_display_state();
        let cfg = config::read_config();
        let sessions = load_all_sessions(&hook_state, cfg.group_by_project);
        let previous_statuses: HashMap<String, Status> = sessions
            .iter()
            .map(|s| (s.session_id.clone(), s.status.clone()))
            .collect();

        let mut table_state = TableState::default();
        if !sessions.is_empty() {
            table_state.select(Some(0));
        }

        Self {
            sessions,
            table_state,
            should_quit: false,
            lamp_details: false,
            lamp_details_scroll: 0,
            led_enabled: cfg.led_enabled,
            show_agent_names: cfg.show_agent_names,
            group_by_project: cfg.group_by_project,
            led_transport: cfg.led_transport,
            led_selected_count: cfg.ble_ids().len(),
            led_status: led::connection_status(),
            tray_running: menubar::is_running(),
            truecolor: ui::supports_truecolor(),
            status_message: None,
            previous_statuses,
        }
    }

    /// BLE selection is persistent and works without a USB data connection.
    fn toggle_led(&mut self) {
        let before = config::read_config();
        let usb_present =
            before.led_transport == config::LedTransport::Usb && led::detect_board().is_some();
        let mut enabled = false;
        let result = config::update_config(|cfg| {
            if !cfg.led_enabled {
                match cfg.led_transport {
                    config::LedTransport::Ble if cfg.ble_ids().is_empty() => {
                        anyhow::bail!("Add a lamp: hold its BOOT button 3s, broglow ble scan, then broglow ble add <ID>");
                    }
                    config::LedTransport::Usb if cfg.led_port.is_none() && !usb_present => {
                        anyhow::bail!("No USB board detected — connect it, or add a Bluetooth lamp with broglow ble scan, then broglow ble add <ID>.");
                    }
                    _ => {}
                }
            }
            cfg.led_enabled = !cfg.led_enabled;
            enabled = cfg.led_enabled;
            Ok(())
        });
        match result {
            Ok(()) => {
                self.refresh_led();
                self.set_status(if enabled {
                    "LED enabled — waiting for the tray service to connect.".to_string()
                } else {
                    "LED disabled.".to_string()
                });
            }
            Err(err) => self.set_status(format!("Could not save LED setting: {err}")),
        }
    }

    fn refresh_led(&mut self) {
        let cfg = config::read_config();
        self.led_enabled = cfg.led_enabled;
        self.led_transport = cfg.led_transport;
        self.led_selected_count = cfg.ble_ids().len();
        self.led_status = led::connection_status();
    }

    /// `t`: start the tray daemon if it isn't running (launchd on macOS,
    /// detached spawn elsewhere — see `menubar::ensure_running`).
    fn start_tray(&mut self) {
        let msg = menubar::ensure_running();
        // The process can take a beat to appear; the periodic check below
        // corrects the chip either way.
        self.tray_running = menubar::is_running();
        self.set_status(msg);
    }

    fn set_status(&mut self, msg: String) {
        self.status_message = Some((msg, Instant::now()));
    }

    /// Best-effort focus of the selected session's terminal or desktop task,
    /// using the identity the hook backend captured (same logic as the
    /// tray popover — see `terminal::focus`). Runs synchronously: the brief
    /// osascript pause is fine for a deliberate keypress.
    fn focus_selected(&mut self) {
        let (session_id, project_path, name) = {
            let Some(session) = self
                .table_state
                .selected()
                .and_then(|i| self.sessions.get(i))
            else {
                return;
            };
            (
                session.session_id.clone(),
                session.project_path.clone(),
                session.name.clone(),
            )
        };

        let state = read_display_state();
        let session = state.sessions.get(&session_id);
        let path = (!project_path.is_empty()).then_some(project_path.as_str());
        if crate::terminal::focus(
            &session_id,
            session.and_then(|s| s.harness.as_deref()),
            session.and_then(|s| s.terminal.as_ref()),
            path,
        ) {
            self.set_status(format!("Opened the session for \"{name}\"."));
        } else {
            self.set_status(format!("Couldn't open the session for \"{name}\"."));
        }
    }

    pub fn reload_data(&mut self) {
        let hook_state = read_display_state();
        // Follows the popover's Settings toggles on the next refresh.
        let cfg = config::read_config();
        self.group_by_project = cfg.group_by_project;
        self.show_agent_names = cfg.show_agent_names;
        let sessions = load_all_sessions(&hook_state, cfg.group_by_project);

        // Check for needs_help transitions and notify
        for session in &sessions {
            if session.status == Status::NeedsHelp {
                let prev = self.previous_statuses.get(&session.session_id);
                if prev != Some(&Status::NeedsHelp) {
                    send_notification("BroGlow", &format!("\"{}\" needs help!", session.name));
                }
            }
        }

        self.previous_statuses = sessions
            .iter()
            .map(|s| (s.session_id.clone(), s.status.clone()))
            .collect();

        self.replace_sessions(sessions);
    }

    fn replace_sessions(&mut self, sessions: Vec<DisplaySession>) {
        // Status changes and project grouping can move the target of Enter or x.
        let index = self.table_state.selected().unwrap_or(0);
        let selected = self.sessions.get(index).and_then(|current| {
            sessions
                .iter()
                .position(|row| row.session_id == current.session_id)
        });
        let fallback = || sessions.len().checked_sub(1).map(|last| index.min(last));
        self.table_state.select(selected.or_else(fallback));
        self.sessions = sessions;
    }

    fn next(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let i = match self.table_state.selected() {
            Some(i) => {
                if i >= self.sessions.len() - 1 {
                    0
                } else {
                    i + 1
                }
            }
            None => 0,
        };
        self.table_state.select(Some(i));
    }

    fn clear_selected(&mut self) {
        let Some(idx) = self.table_state.selected() else {
            return;
        };
        let Some(session) = self.sessions.get(idx) else {
            return;
        };
        if state::clear_session(&session.session_id).is_ok() {
            self.reload_data();
        }
    }

    fn previous(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let i = match self.table_state.selected() {
            Some(i) => {
                if i == 0 {
                    self.sessions.len() - 1
                } else {
                    i - 1
                }
            }
            None => 0,
        };
        self.table_state.select(Some(i));
    }

    fn handle_key(&mut self, key: KeyCode) {
        match key {
            KeyCode::Char('d') => {
                self.lamp_details = !self.lamp_details;
                self.lamp_details_scroll = 0;
                self.status_message = None;
            }
            KeyCode::Esc if self.lamp_details => self.lamp_details = false,
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Down | KeyCode::Char('j') if self.lamp_details => {
                self.lamp_details_scroll = self.lamp_details_scroll.saturating_add(1);
            }
            KeyCode::Up | KeyCode::Char('k') if self.lamp_details => {
                self.lamp_details_scroll = self.lamp_details_scroll.saturating_sub(1);
            }
            KeyCode::Enter if !self.lamp_details => self.focus_selected(),
            KeyCode::Down | KeyCode::Char('j') => self.next(),
            KeyCode::Up | KeyCode::Char('k') => self.previous(),
            KeyCode::Char('x') if !self.lamp_details => self.clear_selected(),
            KeyCode::Char('r') => {
                self.reload_data();
                self.refresh_led();
            }
            KeyCode::Char('l') => self.toggle_led(),
            KeyCode::Char('t') => self.start_tray(),
            _ => {}
        }
    }

    pub fn run(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<std::io::Stdout>>,
    ) -> anyhow::Result<()> {
        // A refresh reads the latest published state. One outstanding
        // notification covers any burst before the next input poll.
        let (tx, rx) = mpsc::sync_channel(1);
        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
                if res.as_ref().is_ok_and(sessions_changed) {
                    let _ = tx.try_send(());
                }
            })?;

        // Watch state file directory
        let state_dir = state::state_file_path().parent().map(|p| p.to_path_buf());
        if let Some(ref dir) = state_dir {
            if dir.exists() {
                let _ = watcher.watch(dir, RecursiveMode::NonRecursive);
            }
        }

        let mut last_refresh = Instant::now();
        let refresh_interval = Duration::from_secs(5);

        let mut last_led_check = Instant::now();
        let led_check_interval = Duration::from_secs(3);

        terminal.draw(|f| ui::render(f, self))?;
        loop {
            let mut redraw = false;
            if event::poll(Duration::from_millis(250))? {
                match event::read()? {
                    Event::Key(key) if key.kind == KeyEventKind::Press => {
                        self.handle_key(key.code);
                        if self.should_quit {
                            break;
                        }
                        redraw = true;
                    }
                    Event::Resize(..) | Event::FocusGained => redraw = true,
                    _ => {}
                }
            }

            // Refresh the worker independently of session file changes.
            if last_led_check.elapsed() >= led_check_interval {
                self.refresh_led();
                self.tray_running = menubar::is_running();
                last_led_check = Instant::now();
                redraw = true;
            }
            if rx.try_recv().is_ok() || last_refresh.elapsed() >= refresh_interval {
                self.reload_data();
                last_refresh = Instant::now();
                redraw = true;
            }
            if self
                .status_message
                .as_ref()
                .is_some_and(|(_, set)| set.elapsed() >= STATUS_DURATION)
            {
                self.status_message = None;
                redraw = true;
            }
            if redraw {
                terminal.draw(|f| ui::render(f, self))?;
            }
        }

        // Keep watcher alive
        drop(watcher);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn dashboard_only_reloads_for_published_inputs() {
        use notify::event::{ModifyKind, RenameMode};
        use notify::EventKind;
        let changed = |name: &str| {
            notify::Event::new(EventKind::Modify(ModifyKind::Any)).add_path(name.into())
        };
        for path in [
            ".state.lock",
            ".state.1.tmp",
            "lamp-status.json",
            "menubar.log",
        ] {
            assert!(!sessions_changed(&changed(path)), "{path}");
        }
        let rename = notify::Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(".state.1.tmp".into())
            .add_path("state.json".into());
        assert!(sessions_changed(&rename));
        assert!(sessions_changed(&changed("config.json")));
        assert!(sessions_changed(
            &notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
        ));
    }

    fn app() -> App {
        App {
            sessions: vec![],
            table_state: TableState::default().with_selected(Some(0)),
            should_quit: false,
            lamp_details: false,
            lamp_details_scroll: 0,
            led_enabled: true,
            show_agent_names: true,
            group_by_project: false,
            led_transport: config::LedTransport::Ble,
            led_selected_count: 2,
            led_status: led::ConnectionStatus {
                state: "connected".into(),
                detail: "One nearby lamp is responding".into(),
                devices: vec![
                    led::DeviceStatus::new("HOME-DEVICE-ID", "connected", "Write acknowledged"),
                    led::DeviceStatus::new(
                        "OFFICE-DEVICE-ID",
                        "searching",
                        "Waiting for advertisement",
                    ),
                ],
            },
            tray_running: true,
            truecolor: true,
            status_message: None,
            previous_statuses: HashMap::new(),
        }
    }

    fn screen(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(160, 18)).unwrap();
        terminal.draw(|frame| ui::render(frame, app)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn lamp_details_are_separate_from_session_dashboard() {
        let mut app = app();
        let dashboard = screen(&mut app);
        assert!(dashboard.contains("SESSION"));
        assert!(dashboard.contains("BLE 1/2 connected"));
        assert!(!dashboard.contains("HOME-DEVICE-ID"));
        assert!(!dashboard.contains("One nearby lamp is responding"));
        app.handle_key(KeyCode::Char('d'));
        let details = screen(&mut app);
        assert!(!details.contains("SESSION"));
        assert!(details.contains("Lamp details"));
        assert!(details.contains("HOME-DEVICE-ID — connected"));
        assert!(details.contains("OFFICE-DEVICE-ID — searching"));
        assert!(details.contains("Write acknowledged"));
        assert!(details.contains("Waiting for advertisement"));
        app.handle_key(KeyCode::Char('d'));
        assert!(screen(&mut app).contains("SESSION"));
        assert!(!app.should_quit);
    }

    /// Rows at the user's 80×24 Terminal size, one string per line.
    fn rows_80x24(app: &mut App) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| ui::render(frame, app)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..24)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect())
            .collect()
    }

    #[test]
    fn session_rows_fit_80_columns_and_follow_the_names_setting() {
        use crate::terminal::{Host, HostKind};
        let session =
            |id: &str, name: &str, project: &str, harness: Option<&str>, host| DisplaySession {
                session_id: id.into(),
                name: name.into(),
                status: Status::Inactive,
                capacity_blocked: false,
                project_name: project.into(),
                project_path: format!("/work/{project}"),
                last_updated: String::new(),
                host,
                harness: harness.map(str::to_string),
            };
        let app_host = |name: &str| {
            Some(Host {
                kind: HostKind::App,
                name: name.into(),
            })
        };
        let mut app = app();
        app.sessions = vec![
            session(
                "a",
                "Project status and next steps",
                "Auto Review tasks",
                None,
                app_host("Claude app"),
            ),
            session(
                "b",
                "Собрать публичный API-контракт",
                "recco",
                Some("codex"),
                app_host("Codex app"),
            ),
            session(
                "c",
                "Fix flaky test",
                "simple-git-client",
                None,
                Some(Host {
                    kind: HostKind::Terminal,
                    name: "Ghostty".into(),
                }),
            ),
        ];

        let screen = rows_80x24(&mut app);
        // The status line drops empty chips rather than cut off the lamp.
        assert!(
            screen[0].contains(concat!("BroGlow v", env!("CARGO_PKG_VERSION"), " ")),
            "{:?}",
            screen[0]
        );
        assert!(screen[0].contains("● 3 paused") && !screen[0].contains("needs help"));
        assert!(
            screen[0].trim_end().ends_with("BLE 1/2 connected"),
            "{:?}",
            screen[0]
        );
        let header = screen.iter().find(|l| l.contains("SESSION")).unwrap();
        for column in ["AGENT", "PROJECT", "HOST", "LAST", "STATUS"] {
            assert!(header.contains(column), "{column} in {header:?}");
        }
        let row = |needle: &str| screen.iter().find(|l| l.contains(needle)).unwrap().clone();
        let claude = row("Project status");
        assert!(
            claude.contains("Claude") && claude.contains("Auto Review tasks"),
            "{claude:?}"
        );
        assert!(
            claude.contains(" app "),
            "Desktop apps read as \"app\": {claude:?}"
        );
        assert!(
            !claude.contains("Claude app"),
            "AGENT already names the app"
        );
        assert!(row("Собрать").contains("Codex") && row("Собрать").contains("recco"));
        assert!(row("Fix flaky test").contains("Ghostty"));

        app.show_agent_names = false;
        let screen = rows_80x24(&mut app);
        let bare = screen.iter().find(|l| l.contains("Fix flaky")).unwrap();
        assert!(
            bare.contains(" cc ") && !bare.contains("Claude"),
            "{bare:?}"
        );
    }

    #[test]
    fn capacity_rows_keep_the_cause_and_metadata_visible_at_80_columns() {
        let mut app = app();
        let state = serde_json::from_value(serde_json::json!({
            "sessions": {
                "capacity": {
                    "status": "needs_help",
                    "last_updated": "2026-01-01T00:00:00Z",
                    "name": "Ship the fix",
                    "project_path": "/work/broglow",
                    "harness": "codex",
                    "terminal": { "bundle_id": "com.openai.codex" },
                    "notification_type": "codex_capacity"
                }
            }
        }))
        .unwrap();
        app.sessions = crate::session::load_all_sessions(&state, false);
        let rows = rows_80x24(&mut app);
        let row = rows.iter().find(|r| r.contains("Ship the fix")).unwrap();
        for text in ["Model at capacity", "Codex", "broglow", "app"] {
            assert!(row.contains(text), "{text} missing from {row:?}");
        }
    }

    fn session(id: &str, project: &str) -> DisplaySession {
        DisplaySession {
            session_id: id.into(),
            name: format!("Task {id}"),
            status: Status::Active,
            capacity_blocked: false,
            project_name: project.into(),
            project_path: format!("/work/{project}"),
            last_updated: String::new(),
            host: None,
            harness: None,
        }
    }

    #[test]
    fn refresh_follows_the_selected_session_until_it_disappears() {
        let mut app = app();
        let a = session("a", "project");
        let b = session("b", "project");
        app.replace_sessions(vec![a.clone(), b.clone()]);
        app.next();
        app.replace_sessions(vec![b.clone(), a.clone()]);
        assert_eq!(app.table_state.selected(), Some(0));

        app.replace_sessions(vec![a.clone(), b]);
        assert_eq!(app.table_state.selected(), Some(1));
        app.replace_sessions(vec![a.clone()]);
        assert_eq!(app.table_state.selected(), Some(0));
        app.replace_sessions(vec![]);
        assert_eq!(app.table_state.selected(), None);
        app.replace_sessions(vec![a]);
        assert_eq!(app.table_state.selected(), Some(0));
    }

    #[test]
    fn grouped_rows_brighten_the_project_on_the_first_row_of_each_run() {
        let mut app = app();
        app.sessions = vec![
            session("a", "recco"),
            session("b", "recco"),
            session("c", "broglow"),
        ];
        let project_fg = |app: &mut App, id: &str| {
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| ui::render(frame, app)).unwrap();
            let buffer = terminal.backend().buffer();
            let project = &app
                .sessions
                .iter()
                .find(|s| s.session_id == id)
                .unwrap()
                .project_name;
            (0..24)
                .find_map(|y| {
                    let line: String = (0..80).map(|x| buffer[(x, y)].symbol()).collect();
                    let x = line
                        .contains(&format!("Task {id}"))
                        .then(|| line.find(project.as_str()))??;
                    Some(buffer[(x as u16, y)].fg)
                })
                .unwrap()
        };
        let ordinary = project_fg(&mut app, "a");
        // Off: every project label is dim, whatever the order.
        assert_eq!(project_fg(&mut app, "b"), ordinary);
        assert_eq!(project_fg(&mut app, "c"), ordinary);
        app.group_by_project = true;
        let heading = project_fg(&mut app, "a");
        assert_ne!(
            heading, ordinary,
            "a group heading stands out from repeated labels"
        );
        assert_eq!(
            project_fg(&mut app, "b"),
            ordinary,
            "second row of the same project"
        );
        assert_eq!(
            project_fg(&mut app, "c"),
            heading,
            "first row of /work/broglow"
        );
        // Scrolled so the group's first row is off screen: the first visible
        // row names the group instead.
        app.table_state = TableState::default().with_offset(1).with_selected(Some(1));
        assert_eq!(
            project_fg(&mut app, "b"),
            heading,
            "first visible row of /work/recco"
        );
    }

    #[test]
    fn without_truecolor_no_rgb_escapes_reach_the_terminal() {
        let mut app = app();
        app.truecolor = false;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| ui::render(frame, &mut app)).unwrap();
        let cells = terminal.backend().buffer().content();
        assert!(cells
            .iter()
            .all(|cell| !matches!(cell.fg, ratatui::style::Color::Rgb(..))
                && !matches!(cell.bg, ratatui::style::Color::Rgb(..))));
        assert!(cells
            .iter()
            .any(|cell| matches!(cell.fg, ratatui::style::Color::Indexed(_))));
    }

    #[test]
    fn lamp_details_scroll_and_escape_preserve_dashboard_selection() {
        let mut app = app();
        app.handle_key(KeyCode::Char('d'));
        app.handle_key(KeyCode::Down);
        app.handle_key(KeyCode::Char('j'));
        assert_eq!(app.lamp_details_scroll, 2);
        assert_eq!(app.table_state.selected(), Some(0));
        app.handle_key(KeyCode::Up);
        app.handle_key(KeyCode::Char('k'));
        app.handle_key(KeyCode::Char('k'));
        assert_eq!(app.lamp_details_scroll, 0);
        app.handle_key(KeyCode::Esc);
        assert!(!app.lamp_details && !app.should_quit);
        app.handle_key(KeyCode::Esc);
        assert!(app.should_quit);
    }
}
