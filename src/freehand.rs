//! Microsoft FreeHand 0.1.4–0.1.5 (freehand/hooks.py, control.py and runtime/agent.py).
//! There is no prompt or exit hook. Follow only sessions that reported to us.
//! Never register pre_bash: its exit code can veto a user's command.

mod settings;
mod writer;

pub use settings::{install, registered, uninstall};

use std::fs::{self, File, TryLockError};
use std::io::{BufReader, ErrorKind, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::Context;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::state::{HookState, SessionStatus, Status, TerminalInfo};

const EVENTS: [&str; 2] = ["on_session_start", "post_turn"];

pub fn home() -> Option<PathBuf> {
    std::env::var_os("FREEHAND_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".freehand")))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tracking {
    // The launching CLI can have a different FREEHAND_HOME from the menu bar.
    dir: PathBuf,
    // None for a one-shot run, whose lifetime is the owner's lifetime.
    journal_size: Option<u64>,
    // Both clients append a prompt record asynchronously, even on cancel.
    // Only the file length is needed, never the text or the journal contents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    messages_size: Option<u64>,
    // A journal append can precede its asynchronous prompt snapshot.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    journal_pending: bool,
    // submit and interrupted save runtime metadata, context-only writes do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_modified: Option<SystemTime>,
    // A resumed -p run has only the open hook. Never infer completion
    // from a dismissal, a CLI switch or an archive.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    opened: bool,
    // Opening a conversation in the web UI can just mean browsing history.
    // Keep an unopened or dismissed row out of sessions until a turn runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parked: Option<SessionStatus>,
    // The web controller can stay open while a CLI visits the same chat.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    other_clients: Vec<Client>,
    // A standalone web controller also writes workbench.json. Remember its
    // process across rewinds, which change meta.json without starting a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_pid: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Client {
    terminal: TerminalInfo,
    t3_hosted: Option<bool>,
}

impl Client {
    fn from_row(row: &SessionStatus) -> Option<Self> {
        Some(Self {
            terminal: row.terminal.clone()?,
            t3_hosted: row.t3_hosted,
        })
    }

    fn alive(&self) -> bool {
        self.terminal
            .owner_pid
            .is_some_and(crate::terminal::is_alive)
    }
}

fn journal_size(dir: &Path) -> u64 {
    fs::metadata(dir.join("log/journal.jsonl"))
        .map(|m| m.len())
        .unwrap_or_default()
}

fn turn_modified(dir: &Path) -> Option<SystemTime> {
    fs::metadata(dir.join(".state/meta.json"))
        .ok()?
        .modified()
        .ok()
}

fn session_key(id: &str, dir: &Path) -> String {
    // The completed row outlives Tracking. Use the physical session directory
    // from the first hook so that visiting a copy cannot replace that row.
    let suffix = crate::t3::stable_hash(dir.as_os_str().as_encoded_bytes());
    format!("freehand:{id}:{suffix:016x}")
}

fn messages_size(dir: &Path) -> Option<u64> {
    match fs::metadata(dir.join("messages.json")) {
        Ok(meta) if meta.is_file() => Some(meta.len()),
        Err(e) if e.kind() == ErrorKind::NotFound => Some(0),
        _ => None,
    }
}

// A damaged session folder (e.g. a FIFO in place of a regular file)
// must not block a display refresh or another agent's hook.
fn session_file(path: PathBuf) -> Option<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    file.metadata().ok()?.is_file().then_some(file)
}

fn info(dir: &Path) -> Option<Value> {
    let file = session_file(dir.join("session.json"))?;
    serde_json::from_reader(BufReader::new(file.take(64 * 1024))).ok()
}

fn title(info: &Value) -> Option<String> {
    info["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

pub fn run_hook() -> anyhow::Result<()> {
    let Ok(payload) = serde_json::from_reader::<_, Value>(std::io::stdin().take(64 * 1024)) else {
        return Ok(());
    };
    let (Some(event), Some(id)) = (payload["event"].as_str(), payload["session"].as_str()) else {
        return Ok(());
    };
    if !EVENTS.contains(&event)
        || !id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        || id.len() > 255
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Ok(());
    }
    let dir = std::path::absolute(home().context("No FreeHand home")?)?
        .join("sessions")
        .join(id);
    let dir = dir.canonicalize().unwrap_or(dir);
    let meta = info(&dir).unwrap_or_default();
    let archived = meta["archived"] == true;
    let starting = event == "on_session_start";
    // interactive describes how the session was created, even after it is
    // reopened in the UI. A new one-shot run has no saved runtime state yet.
    let one_shot = starting
        && !archived
        && meta["interactive"] == false
        && matches!(dir.join(".state/meta.json").try_exists(), Ok(false));
    let mut terminal = crate::terminal::capture();
    let pid = std::os::unix::process::parent_id();
    terminal.owner_pid = Some(pid);
    let mut row = SessionStatus {
        harness: Some("freehand".into()),
        status: if one_shot {
            Status::Active
        } else {
            Status::Inactive
        },
        name: title(&meta).or_else(|| Some(format!("Session {id}"))),
        project_path: meta
            .get("project")
            .unwrap_or(&payload["cwd"])
            .as_str()
            .map(str::to_owned),
        last_updated: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        terminal: Some(terminal),
        notification_type: None,
        question_skipped_at: None,
        t3_hosted: crate::t3::hook_hosted(Some("freehand")),
        codex_background: false,
    };
    let key = session_key(id, &dir);
    crate::hook::update_state(|state| {
        let switched = starting
            && !one_shot
            && row.t3_hosted == Some(false)
            && park_previous_cli_session(state, &key, &dir, pid);
        let previous = state.sessions.get(&key).or_else(|| {
            state
                .freehand
                .get(&key)
                .and_then(|track| track.parked.as_ref())
        });
        if previous.is_some_and(|s| s.harness.as_deref() != Some("freehand")) {
            return switched;
        }
        let live = previous
            .filter(|s| s.status != Status::Done)
            .and_then(Client::from_row)
            .filter(Client::alive);
        // A surviving client may already hold the lock after the old owner
        // exits. Leave its journal baseline intact for the next reconciliation.
        if let Some(track) = state.freehand.get_mut(&key).filter(|track| {
            starting && (live.is_some() || track.other_clients.iter().any(Client::alive))
        }) {
            let Some(client) = Client::from_row(&row) else {
                return switched;
            };
            if live
                .as_ref()
                .is_some_and(|owner| owner.terminal.owner_pid == client.terminal.owner_pid)
                || track
                    .other_clients
                    .iter()
                    .any(|c| c.terminal.owner_pid == client.terminal.owner_pid)
            {
                return switched;
            }
            // Prefer a previously attached survivor over a new observer.
            track.other_clients.insert(0, client);
            return true;
        }
        let journal_size = (!one_shot).then(|| journal_size(&dir));
        let turn_modified = turn_modified(&dir);
        let lock = if starting || archived {
            None
        } else {
            busy_lock(&dir)
        };
        // A controller can report an older reply after a different client
        // finished its own turn. The late marker is not a new submit.
        if !starting
            && !archived
            && lock.is_none()
            && row.t3_hosted == Some(true)
            && live.as_ref().is_some_and(|owner| {
                owner.t3_hosted == Some(false) && owner.terminal.owner_pid != Some(pid)
            })
            && turn_modified.is_some()
            && state.freehand.get(&key).is_some_and(|track| {
                track.turn_modified == turn_modified
                    && track.journal_size == journal_size
                    && track
                        .other_clients
                        .iter()
                        .any(|c| c.terminal.owner_pid == Some(pid))
            })
        {
            return switched;
        }
        let old = state.freehand.remove(&key);
        let mut web_pid = old.as_ref().and_then(|track| track.web_pid);
        if !starting && row.t3_hosted == Some(false) && controller_turn(&dir) == Some(true) {
            web_pid = Some(pid);
        }
        let mut other_clients = old.map(|t| t.other_clients).unwrap_or_default();
        if let Some(client) = live {
            other_clients.push(client);
        }
        other_clients.retain(|c| c.terminal.owner_pid != Some(pid) && c.alive());
        // submit() releases the lock before the client's snapshot and
        // post_turn hook finish. Another submit may already own the lock.
        if let Some(lock) = lock {
            adopt_writer(&lock, &mut row, &mut other_clients);
            row.status = Status::Active;
        }
        let parked = if archived || (starting && !one_shot) {
            state.sessions.remove(&key);
            Some(row)
        } else {
            state.sessions.insert(key.clone(), row);
            None
        };
        state.freehand.insert(
            key,
            Tracking {
                journal_size,
                messages_size: messages_size(&dir),
                journal_pending: false,
                turn_modified,
                web_pid,
                opened: starting && !archived && !one_shot,
                dir,
                parked,
                other_clients,
            },
        );
        true
    })
}

// Interactive.open replaces the current conversation on /new, /resume and
// /fork. Web and ACP controllers can hold many chats in one process. They
// write a workbench marker at turn end, before post_turn. Only stat it.
fn park_previous_cli_session(state: &mut HookState, key: &str, dir: &Path, pid: u32) -> bool {
    let mut changed = false;
    for (id, track) in &mut state.freehand {
        if id == key
            || track.dir.parent() != dir.parent()
            || track.parked.is_some()
            || track.journal_size.is_none()
        {
            continue;
        }
        let Some(row) = state.sessions.get(id) else {
            continue;
        };
        if row.harness.as_deref() != Some("freehand")
            || row.t3_hosted != Some(false)
            || row.terminal.as_ref().and_then(|t| t.owner_pid) != Some(pid)
            || row.status == Status::Done
            || track.web_pid == Some(pid)
            || controller_turn(&track.dir) != Some(false)
            || !track.prepare_to_park(true)
        {
            continue;
        }
        track.parked = state.sessions.remove(id);
        changed = true;
    }
    changed
}

fn controller_turn(dir: &Path) -> Option<bool> {
    // A controller writes its marker after saving the turn. A later
    // !command can append to the journal without starting another turn.
    let modified = |file: &str| fs::metadata(dir.join(file)).and_then(|m| m.modified());
    match modified(".state/workbench.json") {
        Ok(marker) => Some(
            !modified(".state/meta.json")
                .or_else(|_| modified("log/journal.jsonl"))
                .or_else(|_| modified("messages.json"))
                .is_ok_and(|turn| turn > marker),
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => Some(false),
        Err(_) => None,
    }
}

fn owner_alive(row: &SessionStatus) -> bool {
    row.terminal
        .as_ref()
        .and_then(|t| t.owner_pid)
        .is_some_and(crate::terminal::is_alive)
}

/// Like FreeHand's Controller.watch, only probe after journal activity or
/// during an observed turn. Its writer takes LOCK_EX | LOCK_NB, so do not
/// repeatedly take shared locks on idle sessions. Never open the journal.
fn busy_lock(dir: &Path) -> Option<File> {
    let lock = session_file(dir.join(".state/session.lock"))?;
    matches!(lock.try_lock_shared(), Err(TryLockError::WouldBlock)).then_some(lock)
}

// Merely opening history is not proof of ownership. A running writer is,
// even if cancellation means it never sends post_turn.
fn adopt_writer(lock: &File, row: &mut SessionStatus, others: &mut [Client]) -> bool {
    if others.is_empty() {
        return false;
    }
    let Ok(meta) = lock.metadata() else {
        return false;
    };
    let Some(client) = others.iter_mut().find(|c| {
        c.terminal
            .owner_pid
            .is_some_and(|pid| writer::holds_lock(pid, &meta))
    }) else {
        return false;
    };
    swap_owner(row, client)
}

// A cancellation has no post_turn. Without a live lock we can infer a
// handoff only if the marker points to exactly one candidate.
fn interrupted_writer(
    dir: &Path,
    others: &mut [Client],
    web_pid: Option<u32>,
    row: &mut SessionStatus,
) -> Option<bool> {
    let controller = controller_turn(dir)?;
    let matches = |hosted: Option<bool>, pid: Option<u32>| {
        let web = pid.is_some() && pid == web_pid;
        hosted.map(|t3| t3 || web) == Some(controller)
    };
    let mut candidates = others
        .iter_mut()
        .filter(|c| matches(c.t3_hosted, c.terminal.owner_pid));
    if matches(
        row.t3_hosted,
        row.terminal.as_ref().and_then(|t| t.owner_pid),
    ) {
        return row.t3_hosted.filter(|_| candidates.next().is_none());
    }
    let client = candidates.next()?;
    if candidates.next().is_some() || !swap_owner(row, client) {
        return None;
    }
    row.t3_hosted
}

fn swap_owner(row: &mut SessionStatus, client: &mut Client) -> bool {
    let Some(terminal) = row.terminal.as_mut() else {
        return false;
    };
    std::mem::swap(terminal, &mut client.terminal);
    std::mem::swap(&mut row.t3_hosted, &mut client.t3_hosted);
    true
}

impl Tracking {
    fn prepare_to_park(&mut self, only_if_idle: bool) -> bool {
        // Sample before the lock probe. A turn starting after it must be
        // visible against this baseline on the next refresh.
        let journal = self.journal_size.map(|_| journal_size(&self.dir));
        let messages = messages_size(&self.dir);
        let modified = turn_modified(&self.dir);
        if only_if_idle && busy_lock(&self.dir).is_some() {
            return false;
        }
        self.journal_size = journal;
        self.messages_size = messages;
        self.journal_pending = false;
        self.turn_modified = modified;
        self.opened = false;
        true
    }
}

pub fn dismiss(state: &mut HookState, key: &str, only_if_idle: bool) -> bool {
    if let Some(track) = state.freehand.get_mut(key) {
        if !track.prepare_to_park(only_if_idle) {
            return false;
        }
        track.parked = state.sessions.remove(key);
    }
    true
}

pub fn reconcile(state: &mut HookState) -> bool {
    let mut changed = false;
    let sessions = &mut state.sessions;
    state.freehand.retain(|key, track| {
        let parked = track.parked.is_some();
        let row = track.parked.as_mut().or_else(|| sessions.get_mut(key));
        let Some(row) = row else {
            changed = true;
            return false;
        };
        if row.harness.as_deref() != Some("freehand") {
            changed = true;
            return false;
        }
        let meta = info(&track.dir);
        if meta.is_none() && matches!(track.dir.try_exists(), Ok(false)) {
            sessions.remove(key);
            changed = true;
            return false;
        }
        let archived = meta.as_ref().is_some_and(|m| m["archived"] == true);
        if let Some(meta) = meta.as_ref().filter(|m| m["title"].is_string()) {
            let id = key.split(':').nth(1).unwrap_or(key);
            let name = title(meta).unwrap_or_else(|| format!("Session {id}"));
            if row.name.as_ref() != Some(&name) {
                row.name = Some(name);
                changed = true;
            }
        }
        let count = track.other_clients.len();
        track.other_clients.retain(Client::alive);
        changed |= count != track.other_clients.len();
        let owner_exited = !owner_alive(row);
        let prior_host = row.t3_hosted;
        let size = journal_size(&track.dir);
        let journal = track
            .journal_size
            .is_some_and(|previous| size > previous || (size == previous && track.journal_pending));
        let modified = turn_modified(&track.dir);
        let saved_turn = modified.is_some() && modified != track.turn_modified;
        let bytes = messages_size(&track.dir);
        let rewound = bytes
            .zip(track.messages_size)
            .is_some_and(|(new, old)| new < old);
        if owner_exited {
            changed = true;
            let Some(client) = track.other_clients.pop() else {
                if archived {
                    sessions.remove(key);
                } else if parked && track.opened && journal && saved_turn && !rewound {
                    row.status = Status::Done;
                    row.last_updated =
                        Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
                    sessions.insert(key.clone(), track.parked.take().unwrap());
                } else {
                    row.status = Status::Done;
                }
                return false;
            };
            row.terminal = Some(client.terminal);
            row.t3_hosted = client.t3_hosted;
            track.journal_size.get_or_insert(0);
        }
        let Some(previous) = track.journal_size else {
            return true;
        };
        // A snapshot can arrive before the journal or after cancellation.
        // Neither a late snapshot nor a context append proves a model turn.
        let grew = bytes
            .zip(track.messages_size)
            .is_some_and(|(new, old)| new > 3 && new > old);
        let observed = !parked && row.status == Status::Active;
        let new_prompt = grew && journal && saved_turn;
        let lock = if !archived && (size != previous || observed || new_prompt) {
            busy_lock(&track.dir)
        } else {
            None
        };
        let working = lock.is_some();
        // A second client can acquire the same lock between two refreshes
        // while the first client's snapshot is still pending.
        let transferred = lock
            .as_ref()
            .is_some_and(|lock| adopt_writer(lock, row, &mut track.other_clients));
        let survivor_turn =
            if journal && saved_turn && !working && !archived && !rewound && (owner_exited || grew)
            {
                let writer =
                    interrupted_writer(&track.dir, &mut track.other_clients, track.web_pid, row);
                owner_exited && writer.is_some() && (!observed || writer != prior_host)
            } else {
                false
            };
        // A surviving client's interruption can finish before its asynchronous
        // snapshot. Keep the saved turn pending while the row stays hidden.
        let reset = working
            || archived
            || rewound
            || new_prompt
            || ((observed || owner_exited) && !survivor_turn);
        if reset {
            changed |= track.turn_modified != modified || track.opened;
            track.turn_modified = modified;
            track.opened = false;
        }
        let pending = journal && !reset;
        changed |= track.journal_pending != pending;
        track.journal_pending = pending;
        if let Some(bytes) = bytes.filter(|_| !grew || reset) {
            changed |= track.messages_size.replace(bytes) != Some(bytes);
        }
        if !working && size != previous {
            track.journal_size = Some(size);
            changed = true;
        }
        // The web controller is cached across archive/restore. Keep watching
        // without lighting the lamp until a new turn actually runs.
        if archived || (owner_exited && !working && !(survivor_turn && new_prompt)) {
            changed |= row.status != Status::Inactive || !parked;
            row.status = Status::Inactive;
            if !parked {
                track.parked = sessions.remove(key);
            }
            return true;
        }
        let status = if working {
            Status::Active
        } else {
            Status::Inactive
        };
        if row.status != status || new_prompt || transferred || (working && parked) {
            row.status = status;
            row.last_updated = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
            if working || new_prompt {
                if let Some(resumed) = track.parked.take() {
                    sessions.insert(key.clone(), resumed);
                }
            }
            changed = true;
        }
        true
    });
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::YellowMode;
    use crate::state::{aggregate, Aggregate};
    use serde_json::json;

    #[test]
    fn exited_headless_owner_finishes_only_its_own_session() {
        let dir = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let mut state: HookState = serde_json::from_value(json!({
            "sessions": {
                "freehand:a": {"harness":"freehand","status":"active","terminal":{"owner_pid":pid},"last_updated":"now"},
                "a": {"harness":"codex","status":"active","last_updated":"now"}
            },
            "freehand": {"freehand:a": {"dir":dir.path(),"journal_size":null}}
        })).unwrap();
        assert!(reconcile(&mut state));
        assert_eq!(state.sessions["freehand:a"].status, Status::Done);
        assert_eq!(state.sessions["a"].status, Status::Active);
        assert!(state.freehand.is_empty());
        assert!(!reconcile(&mut state));
    }

    #[test]
    fn a_surviving_client_keeps_tracking_without_reviving_the_previous_owners_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        fs::create_dir(path.join(".state")).unwrap();
        let lock = File::create(path.join(".state/session.lock")).unwrap();
        let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        let mut state: HookState = serde_json::from_value(json!({
            "sessions": {"freehand:a":{
                "status":"inactive","harness":"freehand","terminal":{"owner_pid":pid},
                "t3_hosted":true,"last_updated":"2026-01-01T00:00:00Z"
            }},
            "freehand": {"freehand:a": {"dir":path,"journal_size":0,"messages_size":0,
                "other_clients":[{"terminal":{"owner_pid":std::process::id()},"t3_hosted":false}]
            }}
        }))
        .unwrap();
        assert!(reconcile(&mut state));
        assert!(state.sessions.is_empty());
        assert!(!reconcile(&mut state));
        lock.lock().unwrap();
        fs::write(path.join("log/journal.jsonl"), "next turn").unwrap();
        assert!(reconcile(&mut state));
        let row = &state.sessions["freehand:a"];
        assert_eq!(row.status, Status::Active);
        assert_eq!(row.t3_hosted, Some(false));
        assert_eq!(
            row.terminal.as_ref().unwrap().owner_pid,
            Some(std::process::id())
        );
    }

    fn parked_session(path: &Path) -> HookState {
        serde_json::from_value(json!({
            "sessions": {},
            "freehand": {"freehand:a": {"dir":path,"journal_size":0,"messages_size":0,"parked":{
                "status":"inactive","harness":"freehand","terminal":{"owner_pid":std::process::id()},
                "last_updated":"2026-01-01T00:00:00Z"
            }}}
        })).unwrap()
    }

    fn save_turn(path: &Path, sequence: u64) {
        fs::create_dir_all(path.join(".state")).unwrap();
        File::create(path.join(".state/meta.json"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(sequence))
            .unwrap();
    }

    #[test]
    fn a_quick_headless_resume_finishes_but_browsing_or_dismissal_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        for (opened, saved, done) in [
            (true, false, false),
            (false, true, false),
            (true, true, true),
        ] {
            let mut state = parked_session(path);
            let track = state.freehand.get_mut("freehand:a").unwrap();
            track.parked.as_mut().unwrap().terminal = None;
            track.opened = opened;
            save_turn(path, 1);
            track.turn_modified = turn_modified(path);
            fs::write(path.join("log/journal.jsonl"), "context or turn").unwrap();
            if saved {
                save_turn(path, 2);
            }
            assert!(reconcile(&mut state));
            assert_eq!(state.sessions.contains_key("freehand:a"), done);
            if done {
                assert_eq!(state.sessions["freehand:a"].status, Status::Done);
                assert_ne!(
                    state.sessions["freehand:a"].last_updated,
                    "2026-01-01T00:00:00Z"
                );
            }
            assert!(state.freehand.is_empty());
        }
    }

    #[test]
    fn a_rewind_does_not_finish_a_headless_turn_even_if_polled_before_exit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path();
        fs::create_dir(path.join("log")).unwrap();
        let mut state = parked_session(path);
        let track = state.freehand.get_mut("freehand:a").unwrap();
        track.opened = true;
        track.messages_size = Some(20);
        fs::write(path.join("messages.json"), "[]").unwrap();
        fs::write(path.join("log/journal.jsonl"), "rewind").unwrap();
        save_turn(path, 1);
        for refresh in [true, false] {
            let mut state = state.clone();
            if refresh {
                reconcile(&mut state);
            }
            state
                .freehand
                .get_mut("freehand:a")
                .unwrap()
                .parked
                .as_mut()
                .unwrap()
                .terminal = None;
            reconcile(&mut state);
            assert!(state.sessions.is_empty());
        }
    }

    #[test]
    fn surviving_cli_owns_a_missed_interruption_after_host_exit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        let mut state = parked_session(path);
        let track = state.freehand.get_mut("freehand:a").unwrap();
        let mut row = track.parked.take().unwrap();
        row.t3_hosted = Some(false);
        track.other_clients.push(Client::from_row(&row).unwrap());
        row.terminal = None;
        row.t3_hosted = Some(true);
        state.sessions.insert("freehand:a".into(), row);
        let mut delayed = state.clone();
        fs::write(path.join("log/journal.jsonl"), "new turn").unwrap();
        save_turn(path, 1);
        reconcile(&mut delayed);
        assert!(delayed.sessions.is_empty());
        fs::write(path.join("messages.json"), "snapshot").unwrap();
        let mut native = state.clone();
        native.sessions.get_mut("freehand:a").unwrap().t3_hosted = Some(false);
        for mut state in [state, delayed, native] {
            reconcile(&mut state);
            let row = &state.sessions["freehand:a"];
            assert_eq!(row.status, Status::Inactive);
            assert_eq!(row.t3_hosted, Some(false));
        }
    }

    #[test]
    fn interrupted_web_turn_stays_with_its_owner_when_acp_is_only_browsing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path();
        fs::create_dir(path.join("log")).unwrap();
        let mut state = parked_session(path);
        let track = state.freehand.get_mut("freehand:a").unwrap();
        let mut row = track.parked.take().unwrap();
        row.t3_hosted = Some(false);
        track.web_pid = Some(std::process::id());
        let mut observer = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut client = Client::from_row(&row).unwrap();
        client.terminal.owner_pid = Some(observer.id());
        client.t3_hosted = Some(true);
        track.other_clients.push(client);
        state.sessions.insert("freehand:a".into(), row);
        save_turn(path, 1);
        fs::write(path.join("log/journal.jsonl"), "turn").unwrap();
        fs::write(path.join("messages.json"), "snapshot").unwrap();
        fs::write(path.join(".state/workbench.json"), "{}").unwrap();
        reconcile(&mut state);
        observer.wait().unwrap();
        reconcile(&mut state);
        assert_eq!(state.sessions["freehand:a"].t3_hosted, Some(false));
    }

    #[test]
    fn the_writer_owns_a_shared_turn_even_when_it_is_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        fs::create_dir(path.join(".state")).unwrap();
        let lock = File::options()
            .read(true)
            .append(true)
            .create(true)
            .open(path.join(".state/session.lock"))
            .unwrap();
        let mut idle = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let pid = idle.id();
        // The first client stays open and idle until wait() closes its stdin.
        let mut state = parked_session(path);
        let track = state.freehand.get_mut("freehand:a").unwrap();
        let row = track.parked.as_mut().unwrap();
        row.t3_hosted = Some(false);
        track.other_clients.push(Client::from_row(row).unwrap());
        row.terminal.as_mut().unwrap().owner_pid = Some(pid);
        row.t3_hosted = Some(true);
        // The last poll saw the hosted writer. The CLI has acquired
        // the lock since then, before its snapshot was saved.
        row.status = Status::Active;
        state
            .sessions
            .insert("freehand:a".into(), track.parked.take().unwrap());
        lock.lock().unwrap();
        fs::write(path.join("log/journal.jsonl"), "direct turn").unwrap();
        reconcile(&mut state);
        lock.unlock().unwrap();
        reconcile(&mut state);
        idle.wait().unwrap();
        let row = &state.sessions["freehand:a"];
        assert_eq!(row.t3_hosted, Some(false));
        assert_eq!(
            row.terminal.as_ref().unwrap().owner_pid,
            Some(std::process::id())
        );
        assert_eq!(row.status, Status::Inactive);
    }

    #[test]
    fn new_chat_requires_journal_evidence_and_accepts_either_write_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        let mut state = parked_session(path);
        let messages = path.join("messages.json");
        let journal = path.join("log/journal.jsonl");
        fs::write(&messages, "late snapshot from previous chat").unwrap();
        reconcile(&mut state);
        assert!(state.sessions.is_empty());
        fs::write(&journal, "new interrupted turn").unwrap();
        reconcile(&mut state);
        assert!(state.sessions.is_empty(), "a context append is not a turn");
        save_turn(path, 1);
        reconcile(&mut state);
        assert_eq!(state.sessions["freehand:a"].status, Status::Inactive);
        dismiss(&mut state, "freehand:a", false);
        fs::write(&messages, "second prompt saved before the journal grew").unwrap();
        reconcile(&mut state);
        assert!(state.sessions.is_empty());
        let mut state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        fs::write(&journal, "new interrupted turn and another").unwrap();
        save_turn(path, 2);
        reconcile(&mut state);
        assert_eq!(state.sessions["freehand:a"].status, Status::Inactive);
    }

    #[test]
    fn missed_cli_interrupt_takes_over_only_after_the_controller_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        fs::create_dir(path.join(".state")).unwrap();
        let mut idle = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut state = parked_session(path);
        let track = state.freehand.get_mut("freehand:a").unwrap();
        let row = track.parked.as_mut().unwrap();
        row.t3_hosted = Some(false);
        track.other_clients.push(Client::from_row(row).unwrap());
        row.terminal.as_mut().unwrap().owner_pid = Some(idle.id());
        row.t3_hosted = Some(true);
        let journal = path.join("log/journal.jsonl");
        let marker = path.join(".state/workbench.json");
        fs::write(&journal, "hosted").unwrap();
        save_turn(path, 1);
        fs::write(&marker, "{}").unwrap();
        fs::write(path.join("messages.json"), "first").unwrap();
        reconcile(&mut state);
        assert_eq!(state.sessions["freehand:a"].t3_hosted, Some(true));
        File::open(&marker)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        fs::write(&journal, "hosted then direct").unwrap();
        save_turn(path, 2);
        fs::write(path.join("messages.json"), "first second").unwrap();
        let mut observed = state.clone();
        observed.sessions.get_mut("freehand:a").unwrap().status = Status::Active;
        reconcile(&mut observed);
        assert_eq!(observed.sessions["freehand:a"].t3_hosted, Some(false));
        reconcile(&mut state);
        let row = &state.sessions["freehand:a"];
        assert_eq!(row.t3_hosted, Some(false));
        assert_eq!(
            row.terminal.as_ref().unwrap().owner_pid,
            Some(std::process::id())
        );
        dismiss(&mut state, "freehand:a", true);
        fs::write(&journal, "hosted then direct then hosted").unwrap();
        save_turn(path, 3);
        fs::write(&marker, "{}").unwrap();
        fs::write(path.join("messages.json"), "first second third").unwrap();
        reconcile(&mut state);
        idle.wait().unwrap();
        let row = &state.sessions["freehand:a"];
        assert_eq!(row.t3_hosted, Some(true));
        assert_eq!(row.terminal.as_ref().unwrap().owner_pid, Some(idle.id()));
    }

    #[test]
    fn clear_paused_observes_a_turn_that_started_since_the_last_refresh() {
        if std::env::var_os("BROGLOW_TEST_FREEHAND_CLEAR").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "freehand::tests::clear_paused_observes_a_turn_that_started_since_the_last_refresh",
                ])
                .env("HOME", home.path())
                .env("BROGLOW_HOME", home.path())
                .env("BROGLOW_TEST_FREEHAND_CLEAR", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        let path = crate::config::data_dir();
        fs::create_dir(path.join("log")).unwrap();
        fs::create_dir(path.join(".state")).unwrap();
        let lock = File::create(path.join(".state/session.lock")).unwrap();
        let mut state = parked_session(&path);
        let row = state
            .freehand
            .get_mut("freehand:a")
            .unwrap()
            .parked
            .take()
            .unwrap();
        state.sessions.insert("freehand:a".into(), row);
        crate::state::write_state_atomic(&state).unwrap();
        lock.lock().unwrap();
        fs::write(path.join("log/journal.jsonl"), "resumed").unwrap();
        crate::state::clear_paused_sessions().unwrap();
        let read = || {
            serde_json::from_slice::<HookState>(&fs::read(crate::state::state_file_path()).unwrap())
                .unwrap()
        };
        assert_eq!(read().sessions["freehand:a"].status, Status::Active);
        // An intentional single-row dismissal still applies to an active
        // session, but cannot swallow the following turn between refreshes.
        crate::state::clear_session("freehand:a").unwrap();
        let mut hidden = read();
        assert!(hidden.sessions.is_empty());
        fs::write(path.join("log/journal.jsonl"), "resumed again").unwrap();
        assert!(reconcile(&mut hidden));
        assert_eq!(hidden.sessions["freehand:a"].status, Status::Active);
        crate::state::write_state_atomic(&hidden).unwrap();
        lock.unlock().unwrap();
        crate::state::clear_paused_sessions().unwrap();
        assert!(read().sessions.is_empty());
    }

    #[test]
    fn dismissed_interrupt_ignores_its_delayed_message_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        let journal = path.join("log/journal.jsonl");
        let messages = path.join("messages.json");
        let mut state = parked_session(path);
        fs::write(&journal, "first").unwrap();
        save_turn(path, 1);
        fs::write(&messages, "first").unwrap();
        reconcile(&mut state);
        fs::write(&journal, "first then second stopped").unwrap();
        save_turn(path, 2);
        reconcile(&mut state);
        dismiss(&mut state, "freehand:a", false);
        fs::write(&messages, "first then second").unwrap();
        reconcile(&mut state);
        assert!(state.sessions.is_empty());
        fs::write(&journal, "first then second then third stopped").unwrap();
        save_turn(path, 3);
        reconcile(&mut state);
        fs::write(&messages, "first then second then third").unwrap();
        reconcile(&mut state);
        assert_eq!(state.sessions["freehand:a"].status, Status::Inactive);
    }

    #[test]
    fn a_client_open_for_browsing_does_not_inherit_the_last_interruption() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        let mut state = parked_session(path);
        fs::write(path.join("log/journal.jsonl"), "first").unwrap();
        save_turn(path, 1);
        fs::write(path.join("messages.json"), "first").unwrap();
        reconcile(&mut state);
        fs::write(path.join("log/journal.jsonl"), "second interrupted").unwrap();
        save_turn(path, 2);
        fs::write(path.join("messages.json"), "first second").unwrap();
        reconcile(&mut state);
        let row = state.sessions.get_mut("freehand:a").unwrap();
        let observer = Client::from_row(row).unwrap();
        row.terminal = None;
        state
            .freehand
            .get_mut("freehand:a")
            .unwrap()
            .other_clients
            .push(observer);
        reconcile(&mut state);
        assert!(state.sessions.is_empty());
    }

    #[test]
    fn a_quick_interruption_wakes_a_parked_row_even_when_the_snapshot_is_late() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        let mut state = parked_session(path);
        // A journal edit alone (e.g. context or rewind) isn't a prompt.
        fs::write(path.join("log/journal.jsonl"), "context").unwrap();
        reconcile(&mut state);
        assert!(state.sessions.is_empty());
        fs::write(path.join("log/journal.jsonl"), "user then interrupt").unwrap();
        save_turn(path, 1);
        reconcile(&mut state);
        // The asynchronous snapshot can land after the lock was released.
        fs::write(path.join("messages.json"), "private prompt").unwrap();
        assert!(reconcile(&mut state));
        assert_eq!(
            aggregate(&state, YellowMode::AnyInactive),
            Aggregate::Yellow
        );
        assert_ne!(
            state.sessions["freehand:a"].last_updated,
            "2026-01-01T00:00:00Z"
        );
        assert!(!serde_json::to_string(&state)
            .unwrap()
            .contains("private prompt"));
        dismiss(&mut state, "freehand:a", false);
        assert!(!reconcile(&mut state));
        assert!(state.sessions.is_empty());
    }

    #[test]
    fn follows_turns_without_shell_commands_or_completion_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("log")).unwrap();
        fs::create_dir(path.join(".state")).unwrap();
        let lock = File::create(path.join(".state/session.lock")).unwrap();
        let journal = path.join("log/journal.jsonl");
        let meta = path.join("session.json");
        fs::write(&meta, "{}").unwrap();
        let mut state = parked_session(path);
        let key = "freehand:a";
        let light = |state: &HookState| aggregate(state, YellowMode::AnyInactive);
        assert!(!reconcile(&mut state));
        assert_eq!(light(&state), Aggregate::None);
        lock.lock().unwrap();
        fs::write(&journal, "private").unwrap();
        assert!(reconcile(&mut state));
        assert_eq!(light(&state), Aggregate::Green);
        assert!(!reconcile(&mut state));
        // Interrupted turns release the lock without firing post_turn.
        lock.unlock().unwrap();
        assert!(reconcile(&mut state));
        assert_eq!(light(&state), Aggregate::Yellow);
        let at = state.sessions[key].last_updated.clone();
        fs::write(&meta, r#"{"title":"Новая тема"}"#).unwrap();
        assert!(reconcile(&mut state));
        assert_eq!(state.sessions[key].last_updated, at);
        assert_eq!(state.sessions[key].name.as_deref(), Some("Новая тема"));
        fs::write(&meta, r#"{"title":""}"#).unwrap();
        assert!(reconcile(&mut state));
        assert_eq!(state.sessions[key].name.as_deref(), Some("Session a"));
        assert_eq!(state.sessions[key].last_updated, at);
        dismiss(&mut state, key, false);
        state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        fs::write(&meta, r#"{"title":"Renamed"}"#).unwrap();
        reconcile(&mut state);
        assert_eq!(light(&state), Aggregate::None);
        lock.lock().unwrap();
        fs::write(&journal, "another turn").unwrap();
        assert!(reconcile(&mut state));
        assert_eq!(light(&state), Aggregate::Green);
        assert_eq!(state.sessions[key].name.as_deref(), Some("Renamed"));
        fs::write(&meta, r#"{"archived":true}"#).unwrap();
        assert!(reconcile(&mut state));
        assert!(state.sessions.is_empty());
        lock.unlock().unwrap();
        assert!(!reconcile(&mut state));
        fs::write(&meta, "{}").unwrap();
        reconcile(&mut state);
        assert!(state.sessions.is_empty(), "restoring alone is not work");
        lock.lock().unwrap();
        fs::write(&journal, "after restoring the same web controller").unwrap();
        assert!(reconcile(&mut state));
        assert_eq!(light(&state), Aggregate::Green);
        lock.unlock().unwrap();
        dir.close().unwrap();
        assert!(reconcile(&mut state));
        assert!(state.sessions.is_empty() && state.freehand.is_empty());
    }
}
