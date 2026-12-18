use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::PathBuf;

use chrono::{DateTime, Utc};

use serde::{Deserialize, Serialize};

const STALE_AFTER_HOURS: i64 = 24;

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Active,
    Inactive,
    NeedsHelp,
    Done,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Status::Active => write!(f, "active"),
            Status::Inactive => write!(f, "inactive"),
            Status::NeedsHelp => write!(f, "needs help"),
            Status::Done => write!(f, "done"),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct SessionStatus {
    pub status: Status,
    pub last_updated: String,
    pub project_path: Option<String>,
    pub notification_type: Option<String>,
    /// Latest accepted question closed unanswered; informational, not live status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_skipped_at: Option<String>,
    pub name: Option<String>,
    /// Where the session is running, captured by the hook backend from its
    /// own environment/process tree. Used for click-to-focus; absent in
    /// state files written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalInfo>,
    /// Which coding agent produced this session: absent for Claude Code (the
    /// original harness and the default), `"opencode"` for opencode, etc.
    /// Written by `broglow event` from the normalized-event `harness` field;
    /// Claude hooks leave it `None`. Lets later UI badge sessions per harness
    /// and keeps the reconnect sweep able to target one harness's sessions.
    /// Absent in state files written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Hook-time host provenance. A native CLI resume must not inherit T3 ownership.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub t3_hosted: Option<bool>,
    /// Remember app housekeeping across hook processes, including hooks with
    /// no prompt/transcript. Readers hide these Done tombstones.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub codex_background: bool,
}

impl SessionStatus {
    pub fn is_capacity(&self) -> bool {
        self.is_codex_capacity()
            || (self.harness.as_deref() == Some("t3code")
                && self.status == Status::NeedsHelp
                && self.notification_type.as_deref() == Some("t3code_capacity"))
    }

    pub fn is_codex_capacity(&self) -> bool {
        self.harness.as_deref() == Some("codex")
            && self.status == Status::NeedsHelp
            && self.notification_type.as_deref() == Some("codex_capacity")
    }

    pub fn is_codex_background(&self) -> bool {
        self.harness.as_deref() == Some("codex") && self.codex_background
    }
}

/// Identity of the terminal window / host app running a session, recorded at
/// hook time (see `terminal::capture`). All fields are best-effort: whatever
/// the hosting environment exposes.
#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq, Eq)]
pub struct TerminalInfo {
    /// TERM_PROGRAM: "Apple_Terminal", "iTerm.app", "vscode", "ghostty", …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub term_program: Option<String>,
    /// TERM_SESSION_ID (Terminal.app per-tab UUID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub term_session_id: Option<String>,
    /// ITERM_SESSION_ID ("w0t2p0:UUID").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iterm_session_id: Option<String>,
    /// __CFBundleIdentifier of the hosting .app (macOS): com.apple.Terminal,
    /// com.microsoft.VSCode, com.anthropic.claudefordesktop, …
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    /// CLAUDE_CODE_HOST_SESSION_ID: the Claude desktop app's own session ID
    /// ("local_…"), which its `claude://code/continue` link selects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_session_id: Option<String>,
    /// Controlling terminal device, e.g. "/dev/ttys012" (unix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tty: Option<String>,
    /// PID of the Claude Code process hosting the session, captured at hook
    /// time (unix: the first ancestor that owns a real tty; Windows: the first
    /// ancestor above the wrapper shells — see `terminal::capture`). Lets the
    /// readers reap a session whose process exited without a SessionEnd hook
    /// (window closed, crash, SIGKILL) instead of leaving its status stuck.
    /// Absent where the process can't be identified (older state files, no
    /// controlling tty on unix, other platforms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_pid: Option<u32>,
    /// WT_SESSION (Windows Terminal tab GUID).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wt_session: Option<String>,
    /// KITTY_WINDOW_ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kitty_window_id: Option<String>,
    /// WEZTERM_PANE.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wezterm_pane: Option<String>,
    /// TMUX_PANE, only when TMUX is also set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tmux_pane: Option<String>,
    /// Ancestor process chain (nearest first) on Windows/Linux, where window
    /// focus goes through the owning process rather than scripting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ancestors: Option<Vec<Ancestor>>,
}

/// One entry of the captured ancestor process chain. The name is re-checked
/// at focus time so a reused PID is never brought to the front.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct Ancestor {
    pub pid: u32,
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct HookState {
    pub sessions: HashMap<String, SessionStatus>,
    /// Only sessions reported by FreeHand's observational hooks.
    #[cfg(unix)]
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub freehand: HashMap<String, crate::freehand::Tracking>,
    /// Source activity and dismissals for read-only T3 Code projections.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub t3_threads: HashMap<String, crate::t3::Tracking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_expiry: Option<QuestionExpiry>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub codex_questions: HashMap<String, crate::codex::PendingQuestion>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub codex_turns: HashMap<String, crate::codex::MonitoredTurn>,
    /// Parallel tool calls can wait for separate approvals in the same chat.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub codex_approvals: HashMap<String, crate::codex::Approvals>,
    /// Ephemeral user forks (`/side`): later hooks omit their fork provenance.
    #[serde(default, skip_serializing_if = "HashSet::is_empty")]
    pub codex_side_chats: HashSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity_alert: Option<CapacityAlert>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapacityAlert {
    pub id: String,
    pub session_id: String,
    pub occurred_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QuestionExpiry {
    pub id: String,
    pub occurred_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
}

/// Aggregate health across all live sessions. Any needs-help session always
/// wins (red); how inactive vs. active resolve is the user's
/// [`YellowMode`](crate::config::YellowMode) setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregate {
    Red,
    Yellow,
    Green,
    None,
}

pub fn aggregate(state: &HookState, yellow_mode: crate::config::YellowMode) -> Aggregate {
    use crate::config::YellowMode;

    let mut needs_help = 0;
    let mut active = 0;
    let mut inactive = 0;
    for s in state.sessions.values() {
        match s.status {
            Status::NeedsHelp => needs_help += 1,
            Status::Active => active += 1,
            Status::Inactive => inactive += 1,
            Status::Done => {}
        }
    }
    if needs_help > 0 {
        return Aggregate::Red;
    }
    let yellow_first = match yellow_mode {
        YellowMode::AnyInactive => true,
        YellowMode::ActiveWins => false,
    };
    if inactive > 0 && (yellow_first || active == 0) {
        Aggregate::Yellow
    } else if active > 0 {
        Aggregate::Green
    } else {
        Aggregate::None
    }
}

pub fn state_file_path() -> PathBuf {
    crate::config::data_dir().join("state.json")
}

/// A saved snapshot is reusable only until the next age-based pruning pass.
/// Compare exact contents: hooks replace files by rename, even at the same size.
pub(crate) struct StateKey {
    contents: String,
    keep: crate::config::DoneSessions,
    expires: Option<DateTime<Utc>>,
}

impl StateKey {
    pub(crate) fn new(
        contents: String,
        state: &HookState,
        keep: crate::config::DoneSessions,
    ) -> Self {
        let expires = if keep.keep_days == 0 {
            None
        } else {
            state
                .sessions
                .values()
                .filter(|s| s.status == Status::Done)
                .filter_map(|s| s.last_updated.parse::<DateTime<Utc>>().ok())
                .min()
                .and_then(|at| at.checked_add_signed(chrono::Duration::days(keep.keep_days.into())))
        };
        Self {
            contents,
            keep,
            expires,
        }
    }

    pub(crate) fn matches(
        &self,
        contents: &str,
        keep: crate::config::DoneSessions,
        now: DateTime<Utc>,
    ) -> bool {
        self.keep == keep && self.expires.is_none_or(|at| now <= at) && self.contents == contents
    }
}

/// One reader per lamp connection. Never hold the writer lock between samples.
#[derive(Default)]
pub(crate) struct LampReader {
    pub(crate) state: HookState,
    key: Option<StateKey>,
    pub(crate) config: crate::config::Config,
    #[cfg(test)]
    loads: usize,
}

impl LampReader {
    pub(crate) fn refresh(&mut self) -> &HookState {
        crate::t3::refresh();
        let t3_scanned = crate::t3::last_complete_scan();
        let contents = std::fs::read_to_string(state_file_path()).ok();
        let cfg = crate::config::read_config_strict().unwrap_or_else(|_| crate::config::Config {
            // An unreadable configuration cannot authorize displaying peers.
            t3_linked_machines_enabled: false,
            ..Default::default()
        });
        let now = Utc::now();
        let reuse = self
            .key
            .as_ref()
            .zip(contents.as_deref())
            .is_some_and(|(key, text)| {
                self.config.t3_linked_machines_enabled == cfg.t3_linked_machines_enabled
                    && key.matches(text, cfg.done_sessions, now)
                    && self.state.rollouts_at_eof()
            });
        if !reuse {
            #[cfg(test)]
            {
                self.loads += 1;
            }
            (self.state, self.key) = load_state(contents, &cfg, t3_scanned);
        }
        self.config = cfg;
        // Owner exit and the 24-hour fallback do not require a hook or a file change.
        reap_ended_sessions(&mut self.state, now, crate::terminal::is_alive);
        &self.state
    }
}

impl HookState {
    fn rollouts_at_eof(&self) -> bool {
        use crate::codex::rollout_at_eof;
        self.codex_questions
            .values()
            .all(|q| rollout_at_eof(&q.transcript_path, q.offset))
            && self
                .codex_turns
                .values()
                .all(|t| rollout_at_eof(&t.transcript_path, t.offset))
    }
}

pub fn read_hook_state() -> HookState {
    let mut reader = LampReader::default();
    reader.refresh();
    reader.state
}

fn load_state(
    contents: Option<String>,
    cfg: &crate::config::Config,
    t3_scanned: Option<DateTime<Utc>>,
) -> (HookState, Option<StateKey>) {
    let Some((text, mut state)) = contents.and_then(|text| {
        let state = serde_json::from_str::<HookState>(&text).ok()?;
        Some((text, state))
    }) else {
        return (HookState::default(), None);
    };
    let pending = !state.codex_questions.is_empty() || !state.codex_turns.is_empty();
    // Idle FreeHand sessions can stay open for days. Only take the writer
    // lock on a transition, then recheck against the latest hook state.
    #[cfg(unix)]
    let freehand_changed = !pending && crate::freehand::reconcile(&mut state);
    #[cfg(not(unix))]
    let freehand_changed = false;
    let key = if pending || freehand_changed {
        // Codex terminal records can arrive late. FreeHand has no prompt hook.
        let original = (!freehand_changed).then_some((text.as_str(), &mut state));
        match crate::hook::try_update_state_from(original, |state| {
            let changed = crate::codex::reconcile_rollouts(state);
            #[cfg(unix)]
            let changed = changed | crate::freehand::reconcile(state);
            changed
        }) {
            Ok(Some(updated)) => {
                state = updated.state;
                Some(StateKey::new(updated.contents, &state, updated.keep))
            }
            _ => {
                // A hook may have won the lock. Never cache an unverified read.
                if let Some(newer) = std::fs::read_to_string(state_file_path())
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
                {
                    state = newer;
                }
                None
            }
        }
    } else {
        Some(StateKey::new(text, &state, cfg.done_sessions))
    };

    // Apply before both display-name refresh and aggregate/LED computation.
    // Keep the tombstones on disk so later hooks cannot resurrect these runs.
    state.sessions.retain(|_, s| !s.is_codex_background());
    // FreeHand can transition without a hook or a change to state.json.
    #[cfg(unix)]
    let key = key.filter(|_| state.freehand.is_empty());
    let key = key.filter(|_| {
        !state
            .sessions
            .values()
            .any(|s| s.harness.as_deref() == Some("freehand") && s.t3_hosted == Some(true))
    });
    crate::t3::filter_provider_sessions(
        &mut state,
        cfg.t3_linked_machines_enabled,
        t3_scanned,
        Utc::now(),
    );
    (state, key)
}

/// Refresh titles when displaying sessions, even if a rename fires no hook.
/// Only the snapshot changes: names must not reset activity times or statuses.
/// Keep this out of the USB/BLE polling path, which needs statuses only.
pub fn read_display_state() -> HookState {
    let mut state = read_hook_state();
    if state
        .sessions
        .values()
        .any(|s| s.harness.as_deref() == Some("codex"))
    {
        let names = crate::codex::thread_names();
        for (id, session) in &mut state.sessions {
            if session.harness.as_deref() == Some("codex") {
                if let Some(name) = names.get(id) {
                    session.name = Some(name.clone());
                }
            }
        }
    }
    state
}

/// Downgrade sessions that have ended to `Done`, in memory, before the caller
/// aggregates or displays them. Two signals, cheapest first:
///
/// 1. **Process gone.** If we captured the session's Claude Code PID and that
///    process is no longer alive, the session is over — it exited without a
///    SessionEnd hook (terminal window closed, crash, SIGKILL), which would
///    otherwise leave a mid-`NeedsHelp` session stuck red. All three of those
///    look identical to us (no hook, dead process) and want the same outcome,
///    so the session is cleared as soon as we notice — the same result a clean
///    `/exit` reaches instantly via its SessionEnd hook. `is_alive` fails safe
///    toward "alive", so a session that is genuinely still running is never
///    cleared out from under the user.
/// 2. **Stale.** For sessions with no captured PID (older state files, or a
///    platform where the process couldn't be identified), fall back to the 24h
///    staleness backstop.
///
/// This mutates a snapshot only; it never writes `state.json`.
fn reap_ended_sessions(state: &mut HookState, now: DateTime<Utc>, is_alive: impl Fn(u32) -> bool) {
    for (id, s) in &mut state.sessions {
        if s.status == Status::Done {
            continue;
        }
        // A linked machine has no local PID. Its latest message can be
        // days old while the peer still reports an outstanding approval.
        if s.harness.as_deref() == Some("t3code")
            && state
                .t3_threads
                .get(id)
                .is_some_and(crate::t3::Tracking::online_peer)
        {
            continue;
        }
        if let Some(pid) = s.terminal.as_ref().and_then(|t| t.owner_pid) {
            if !is_alive(pid) {
                s.status = Status::Done;
            }
            // A live PID is authoritative — the session is still running, so
            // don't let the staleness backstop reap a long-idle-but-alive one.
            continue;
        }
        if let Ok(ts) = s.last_updated.parse::<DateTime<Utc>>() {
            if now.signed_duration_since(ts).num_hours() >= STALE_AFTER_HOURS {
                s.status = Status::Done;
            }
        }
    }
}

/// Drop finished sessions nobody will see again: `done` entries older than
/// `keep_days`, then all but the `keep_max` newest by `last_updated`. Zero
/// disables either limit. Live sessions are never touched. Returns whether
/// anything was dropped. Callers hold the state lock and write afterwards.
pub fn prune_done_sessions(
    state: &mut HookState,
    now: DateTime<Utc>,
    keep: &crate::config::DoneSessions,
) -> bool {
    let count = state.sessions.len();
    if keep.keep_days > 0 {
        let cutoff = now - chrono::Duration::days(i64::from(keep.keep_days));
        state.sessions.retain(|_, s| {
            s.status != Status::Done
                || s.last_updated
                    .parse::<DateTime<Utc>>()
                    .is_ok_and(|ts| ts >= cutoff)
        });
    }
    if keep.keep_max > 0 {
        let mut done: Vec<_> = state
            .sessions
            .iter()
            .filter(|(_, s)| s.status == Status::Done)
            .map(|(id, s)| (id, s.last_updated.parse::<DateTime<Utc>>().ok()))
            .collect();
        // Hooks may use different fractional precision or UTC offsets.
        done.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let drop: std::collections::HashSet<String> = done
            .into_iter()
            .skip(usize::from(keep.keep_max))
            .map(|(id, _)| id.clone())
            .collect();
        state.sessions.retain(|id, _| !drop.contains(id));
    }
    state.sessions.len() != count
}

pub fn clear_session(session_id: &str) -> anyhow::Result<()> {
    clear_sessions(Some(session_id))
}

#[cfg(any(target_os = "macos", target_os = "windows", test))]
pub fn clear_paused_sessions() -> anyhow::Result<()> {
    // Check under the state lock so a session that resumed since rendering survives.
    clear_sessions(None)
}

/// None clears only paused sessions. An explicit ID may dismiss active work.
fn clear_sessions(target: Option<&str>) -> anyhow::Result<()> {
    let path = state_file_path();
    if !path.exists() {
        return Ok(());
    }
    // Hold the same lock the hook backend uses so this read-modify-write can't
    // interleave with a concurrent hook and clobber its status update.
    let _lock =
        acquire_state_lock().ok_or_else(|| anyhow::anyhow!("Could not lock session state"))?;
    let content = std::fs::read_to_string(&path)?;
    let mut state: HookState = serde_json::from_str(&content)?;
    // Both late Codex failures and hookless FreeHand resumes can invalidate
    // the paused list. Recheck under the writer lock before discarding cursors.
    let reconciled = if target.is_none() {
        let changed = crate::codex::reconcile_rollouts(&mut state);
        #[cfg(unix)]
        let changed = changed | crate::freehand::reconcile(&mut state);
        changed
    } else {
        false
    };
    let count = state.sessions.len();
    let removed: Vec<String> = state
        .sessions
        .iter()
        .filter(|(id, session)| {
            target.map_or(session.status == Status::Inactive, |key| key == id.as_str())
        })
        .map(|(id, _)| id.clone())
        .collect();
    for id in removed {
        #[cfg(unix)]
        if !crate::freehand::dismiss(&mut state, &id, target.is_none()) {
            continue;
        }
        crate::t3::dismiss(&mut state, &id);
        state.sessions.remove(&id);
    }
    let pruned = prune_done_sessions(
        &mut state,
        Utc::now(),
        &crate::config::read_config().done_sessions,
    );
    state
        .codex_questions
        .retain(|id, _| state.sessions.contains_key(id));
    state
        .codex_turns
        .retain(|id, _| state.sessions.contains_key(id));
    state
        .codex_approvals
        .retain(|id, _| state.sessions.contains_key(id));
    if state.sessions.len() == count && !pruned && !reconciled {
        return Ok(());
    }

    write_state_atomic(&state)
}

/// Take a blocking exclusive lock on `.state.lock` beside `state.json`, guarding
/// a read-modify-write span against concurrent writers (hooks from other
/// sessions, the TUI's `clear_session`). The lock releases when the returned
/// `File` drops. Returns `None` if the lock can't be acquired (e.g. the dir
/// can't be created); callers must skip the write when locking fails.
pub fn acquire_state_lock() -> Option<File> {
    let file = open_state_lock()?;
    file.lock().ok()?;
    Some(file)
}

/// UI and lamp readers use the last snapshot while a hook owns the writer lock.
pub(crate) fn try_acquire_state_lock() -> Option<File> {
    let file = open_state_lock()?;
    file.try_lock().ok()?;
    Some(file)
}

fn open_state_lock() -> Option<File> {
    let path = state_file_path();
    let dir = path.parent()?;
    std::fs::create_dir_all(dir).ok()?;
    let lock_path = dir.join(".state.lock");
    File::options()
        .create(true)
        .write(true)
        // The lock file is only ever empty; keep (non-)contents as-is.
        .truncate(false)
        .open(&lock_path)
        .ok()
}

/// Atomic write: serialize to a sibling temp file, then rename onto the
/// target. The temp name is PID-scoped so concurrent writers never collide
/// on the same temp path.
pub fn write_state_atomic(state: &HookState) -> anyhow::Result<()> {
    write_state_contents(state).map(drop)
}

pub(crate) fn write_state_contents(state: &HookState) -> anyhow::Result<String> {
    let path = state_file_path();
    let dir = path.parent().expect("state path must have a parent");
    std::fs::create_dir_all(dir)?;
    let tmp_path = dir.join(format!(".state.{}.tmp", std::process::id()));
    let serialized = serde_json::to_string(state)?;
    std::fs::write(&tmp_path, &serialized)?;
    std::fs::rename(&tmp_path, &path)?;
    Ok(serialized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::YellowMode;

    fn done_at(state: &mut HookState, id: &str, status: Status, at: DateTime<Utc>) {
        state.sessions.insert(
            id.into(),
            SessionStatus {
                status,
                last_updated: at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                project_path: None,
                notification_type: None,
                question_skipped_at: None,
                name: None,
                terminal: None,
                harness: None,
                codex_background: false,
                t3_hosted: None,
            },
        );
    }

    #[test]
    fn old_pending_remote_session_survives_an_online_poll() {
        let now = Utc::now();
        let mut state = HookState::default();
        let id = "t3code:local:remote:peer:thread";
        done_at(
            &mut state,
            id,
            Status::NeedsHelp,
            now - chrono::Duration::days(2),
        );
        state.sessions.get_mut(id).unwrap().harness = Some("t3code".into());
        let mut tracking = crate::t3::Tracking::default();
        tracking.source = "t3code:local:remote:peer:".into();
        state.t3_threads.insert(id.into(), tracking);
        reap_ended_sessions(&mut state, now, |_| false);
        assert_eq!(state.sessions[id].status, Status::NeedsHelp);
    }

    #[test]
    fn cached_input_expires_at_retention_boundary_or_on_policy_change() {
        let mut state = HookState::default();
        let then = Utc::now();
        done_at(&mut state, "old", Status::Done, then);
        let mut keep = crate::config::DoneSessions::default();
        let key = StateKey::new("one".into(), &state, keep);
        assert!(key.matches("one", keep, then));
        assert!(!key.matches("two", keep, then));
        assert!(!key.matches("one", keep, then + chrono::Duration::days(15)));
        keep.keep_max = 1;
        assert!(!key.matches("one", keep, then));
    }

    #[test]
    fn prune_drops_old_done_sessions_and_keeps_live_ones() {
        let now = Utc::now();
        let mut state = HookState::default();
        done_at(
            &mut state,
            "old-done",
            Status::Done,
            now - chrono::Duration::days(15),
        );
        done_at(
            &mut state,
            "new-done",
            Status::Done,
            now - chrono::Duration::days(13),
        );
        done_at(
            &mut state,
            "old-live",
            Status::Active,
            now - chrono::Duration::days(40),
        );
        let keep = crate::config::DoneSessions::default();

        assert!(prune_done_sessions(&mut state, now, &keep));
        let mut ids: Vec<_> = state.sessions.keys().cloned().collect();
        ids.sort();
        assert_eq!(ids, ["new-done", "old-live"]);
        assert!(!prune_done_sessions(&mut state, now, &keep));
    }

    #[test]
    fn prune_caps_done_sessions_to_the_newest() {
        let now = Utc::now();
        let mut state = HookState::default();
        for i in 0..5 {
            done_at(
                &mut state,
                &format!("d{i}"),
                Status::Done,
                now - chrono::Duration::hours(i),
            );
        }
        let keep = crate::config::DoneSessions {
            keep_days: 0,
            keep_max: 2,
        };

        assert!(prune_done_sessions(&mut state, now, &keep));
        let mut ids: Vec<_> = state.sessions.keys().cloned().collect();
        ids.sort();
        assert_eq!(ids, ["d0", "d1"]);
    }

    #[test]
    fn prune_zero_limits_keep_everything() {
        let now = Utc::now();
        let mut state = HookState::default();
        for i in 0..3 {
            done_at(
                &mut state,
                &format!("d{i}"),
                Status::Done,
                now - chrono::Duration::days(400 * i),
            );
        }
        let keep = crate::config::DoneSessions {
            keep_days: 0,
            keep_max: 0,
        };

        assert!(!prune_done_sessions(&mut state, now, &keep));
        assert_eq!(state.sessions.len(), 3);
    }

    #[test]
    fn reader_reconciles_late_capacity_and_dismissal_removes_tracking() {
        if std::env::var_os("BROGLOW_TEST_CAPACITY_READER").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::tests::reader_reconciles_late_capacity_and_dismissal_removes_tracking",
                ])
                .env("HOME", home.path())
                .env("T3CODE_HOME", home.path().join(".t3"))
                .env(
                    crate::config::HOME_ENV,
                    home.path().join(crate::config::DATA_DIR_NAME),
                )
                .env("BROGLOW_TEST_CAPACITY_READER", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let rollout = tempfile::NamedTempFile::new().unwrap();
        let mut state = state_with(&[Status::Inactive]);
        let session = state.sessions.get_mut("s0").unwrap();
        session.harness = Some("codex".into());
        session.last_updated = Utc::now().to_rfc3339();
        crate::codex::monitor_turn(
            &mut state,
            "s0",
            &serde_json::json!({
                "hook_event_name":"UserPromptSubmit", "turn_id":"turn", "transcript_path":rollout.path()
            }),
        );
        write_state_atomic(&state).unwrap();
        let mut lamp = LampReader::default();
        assert_eq!(lamp.refresh().sessions["s0"].status, Status::Inactive);
        lamp.refresh();
        assert_eq!(lamp.loads, 1);
        let terminal = serde_json::json!({"type":"event_msg", "timestamp":Utc::now().to_rfc3339(),
            "payload":{"type":"task_complete", "turn_id":"turn",
                "error":{"codex_error_info":"server_overloaded"}}})
        .to_string();
        std::fs::write(rollout.path(), &terminal).unwrap();
        assert_eq!(lamp.refresh().sessions["s0"].status, Status::Inactive);
        assert_eq!(lamp.loads, 2, "partial records must be retried");
        std::fs::write(rollout.path(), terminal + "\n").unwrap();
        // Clear paused can be the first reader after a late failure arrives.
        clear_paused_sessions().unwrap();
        assert!(read_hook_state().sessions["s0"].is_codex_capacity());
        // Repeat via the ordinary refresh path.
        write_state_atomic(&state).unwrap();
        let failed = lamp.refresh().clone();
        assert!(failed.sessions["s0"].is_codex_capacity());
        assert_eq!(failed.capacity_alert.as_ref().unwrap().id, "s0:turn");
        let disk = std::fs::read(state_file_path()).unwrap();
        assert_eq!(read_hook_state().capacity_alert, failed.capacity_alert);
        assert_eq!(std::fs::read(state_file_path()).unwrap(), disk);
        clear_session("s0").unwrap();
        let dismissed = lamp.refresh();
        assert!(!dismissed.sessions.contains_key("s0"));
        assert!(dismissed.codex_turns.is_empty());
        assert_eq!(dismissed.capacity_alert, failed.capacity_alert);
    }

    #[test]
    fn reader_reconciles_expiry_after_stop_and_restart() {
        if std::env::var_os("BROGLOW_TEST_EXPIRY").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::tests::reader_reconciles_expiry_after_stop_and_restart",
                ])
                .env("HOME", home.path())
                .env("T3CODE_HOME", home.path().join(".t3"))
                .env(
                    crate::config::HOME_ENV,
                    home.path().join(crate::config::DATA_DIR_NAME),
                )
                .env("BROGLOW_TEST_EXPIRY", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }
        let rollout = tempfile::NamedTempFile::new().unwrap();
        let mut state = state_with(&[Status::NeedsHelp, Status::NeedsHelp]);
        for s in state.sessions.values_mut() {
            s.last_updated = Utc::now().to_rfc3339();
        }
        let session = state.sessions.get_mut("s0").unwrap();
        session.harness = Some("codex".into());
        session.notification_type = Some("codex_question_async:call".into());
        state.codex_questions.insert(
            "s0".into(),
            crate::codex::PendingQuestion {
                turn_id: "new-turn".into(),
                call_id: "call".into(),
                transcript_path: rollout.path().to_string_lossy().into_owned(),
                offset: 0,
                created_offset: 0,
                accepted: true,
                exec: false,
                question_count: 1,
                answered: Vec::new(),
                discard_line: false,
                other_calls: Default::default(),
                resolved: false,
                terminal_at: None,
                superseded: false,
                next_turn_id: None,
                latest_user_at: None,
            },
        );
        write_state_atomic(&state).unwrap();
        let mut reader = LampReader::default();
        reader.refresh();
        reader.refresh();
        assert_eq!(
            reader.loads, 1,
            "unchanged state must skip decoding and reconciliation"
        );
        assert_eq!(reader.state.sessions["s0"].status, Status::NeedsHelp);
        let old = serde_json::json!({"type":"event_msg", "timestamp": Utc::now().to_rfc3339(),
            "payload":{"type":"task_complete","turn_id":"old-turn"}})
        .to_string()
            + "\n";
        let terminal = serde_json::json!({"type":"event_msg", "timestamp": Utc::now().to_rfc3339(),
            "payload":{"type":"turn_aborted","turn_id":"new-turn"}})
        .to_string();
        std::fs::write(rollout.path(), &old).unwrap();
        assert_eq!(reader.refresh().sessions["s0"].status, Status::NeedsHelp);
        // A partially flushed line must be retried, not consumed as malformed.
        std::fs::write(rollout.path(), format!("{old}{terminal}")).unwrap();
        assert_eq!(reader.refresh().sessions["s0"].status, Status::NeedsHelp);
        std::fs::write(rollout.path(), format!("{old}{terminal}\n")).unwrap();
        let lock = acquire_state_lock().unwrap();
        let disk = std::fs::read(state_file_path()).unwrap();
        assert_eq!(reader.refresh().sessions["s0"].status, Status::NeedsHelp);
        assert_eq!(std::fs::read(state_file_path()).unwrap(), disk);
        drop(lock);
        let reconciled = reader.refresh().clone();
        assert_eq!(reconciled.sessions["s0"].status, Status::Inactive);
        assert!(reconciled.codex_questions["s0"].terminal_at.is_some());
        assert_eq!(
            reconciled.question_expiry.as_ref().unwrap().id,
            "s0:new-turn:call"
        );
        assert_eq!(
            aggregate(&reconciled, YellowMode::AnyInactive),
            Aggregate::Red
        );
        let disk = std::fs::read(state_file_path()).unwrap();
        assert_eq!(reader.refresh().question_expiry, reconciled.question_expiry);
        assert_eq!(std::fs::read(state_file_path()).unwrap(), disk);
        // Two calls share the turn: answering the newest must retain the older
        // request. After all answers, keep polling for a terminal flushed later.
        for answer_all in [false, true] {
            let mut waiting = state.clone();
            let pending = waiting.codex_questions.get_mut("s0").unwrap();
            pending.other_calls.insert(
                "second".into(),
                crate::codex::QuestionCall {
                    accepted: true,
                    question_count: 1,
                    answered: Vec::new(),
                    resolved: false,
                },
            );
            std::fs::write(rollout.path(), "").unwrap();
            write_state_atomic(&waiting).unwrap();
            let reply = |call: &str| {
                let answer = serde_json::json!([{"questionItemId": serde_json::json!(["request_user_input_async", call, 0]).to_string(), "answer":"yes"}]);
                serde_json::json!({"type":"response_item", "payload":{"type":"message", "role":"user", "content":[{
                    "type":"input_text", "text":format!("<send_user_message_question_reply>{answer}</send_user_message_question_reply>")
                }]}}).to_string() + "\n"
            };
            let mut contents = reply("second");
            std::fs::write(rollout.path(), &contents).unwrap();
            assert_eq!(read_hook_state().sessions["s0"].status, Status::NeedsHelp);
            if answer_all {
                contents += &reply("call");
                std::fs::write(rollout.path(), &contents).unwrap();
                assert_eq!(read_hook_state().sessions["s0"].status, Status::Active);
            }
            contents += &(terminal.clone() + "\n");
            std::fs::write(rollout.path(), &contents).unwrap();
            let completed = read_hook_state();
            assert_eq!(completed.sessions["s0"].status, Status::Inactive);
            assert_eq!(completed.question_expiry.is_none(), answer_all);
            assert_eq!(
                completed.sessions["s0"].question_skipped_at.is_none(),
                answer_all
            );
            assert!(completed.codex_questions["s0"].terminal_at.is_some());
        }
        std::fs::write(state_file_path(), "broken state").unwrap();
        read_hook_state();
        assert_eq!(
            std::fs::read_to_string(state_file_path()).unwrap(),
            "broken state"
        );
    }

    #[cfg(unix)]
    #[test]
    fn app_generated_codex_rows_do_not_reach_the_display_or_lamp() {
        if std::env::var_os("BROGLOW_TEST_BACKGROUND").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::tests::app_generated_codex_rows_do_not_reach_the_display_or_lamp",
                ])
                .env("HOME", home.path())
                .env_remove(crate::config::HOME_ENV)
                .env("T3CODE_HOME", home.path().join(".t3"))
                .env(crate::codex::HOME_ENV, home.path().join("codex"))
                .env("BROGLOW_TEST_BACKGROUND", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        let mut original = state_with(&[Status::Active]);
        original.sessions.get_mut("s0").unwrap().last_updated = Utc::now().to_rfc3339();
        for (id, flagged, harness) in [
            ("ordinary-title", false, "codex"),
            ("remembered", true, "codex"),
            ("other-agent", false, "opencode"),
        ] {
            let mut row = original.sessions["s0"].clone();
            row.harness = Some(harness.into());
            row.codex_background = flagged;
            row.name = Some(if flagged {
                "A later title".into()
            } else {
                "This is an app-generated request for a suggeste...".into()
            });
            row.status = if flagged {
                Status::Inactive
            } else {
                Status::Active
            };
            original.sessions.insert(id.into(), row);
        }
        write_state_atomic(&original).unwrap();
        let disk = std::fs::read(state_file_path()).unwrap();
        for snapshot in [read_hook_state(), read_display_state()] {
            assert_eq!(snapshot.sessions.len(), 3);
            assert!(snapshot.sessions.contains_key("s0"));
            assert!(snapshot.sessions.contains_key("other-agent"));
            assert!(snapshot.sessions.contains_key("ordinary-title"));
            assert_eq!(
                aggregate(&snapshot, YellowMode::AnyInactive),
                Aggregate::Green
            );
            assert!(crate::session::load_all_sessions(&snapshot, true)
                .iter()
                .all(|s| s.session_id != "remembered"));
        }
        assert_eq!(std::fs::read(state_file_path()).unwrap(), disk);

        let mut lamp = LampReader::default();
        lamp.refresh();
        let mut peer = original.sessions["s0"].clone();
        peer.harness = Some("t3code".into());
        peer.status = Status::NeedsHelp;
        original.sessions.insert("peer".into(), peer);
        original.t3_threads.entry("peer".into()).or_default().source =
            "t3code:local:remote:peer:".into();
        write_state_atomic(&original).unwrap();
        assert!(lamp.refresh().sessions.contains_key("peer"));
        let path = crate::config::config_file_path();
        for (text, visible) in [
            (r#"{"t3_linked_machines_enabled":false}"#, false),
            ("{}", true),
            ("broken", false),
        ] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(lamp.refresh().sessions.contains_key("peer"), visible);
        }
        let bytes = std::fs::read(state_file_path()).unwrap();
        std::fs::write(state_file_path(), "broken").unwrap();
        assert!(lamp.refresh().sessions.is_empty());
        std::fs::write(state_file_path(), bytes).unwrap();
        assert!(lamp.refresh().sessions.contains_key("s0"));
        std::fs::remove_file(state_file_path()).unwrap();
        assert!(lamp.refresh().sessions.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn display_refresh_does_not_wait_for_a_hook_writer() {
        if std::env::var_os("BROGLOW_TEST_READ_LOCK").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::tests::display_refresh_does_not_wait_for_a_hook_writer",
                    "--nocapture",
                ])
                .env("BROGLOW_HOME", home.path())
                .env("T3CODE_HOME", home.path().join(".t3"))
                .env(crate::codex::HOME_ENV, home.path().join("codex"))
                .env("BROGLOW_TEST_READ_LOCK", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let rollout = tempfile::NamedTempFile::new().unwrap();
        let terminal = serde_json::json!({
            "timestamp": Utc::now().to_rfc3339(),
            "type": "event_msg",
            "payload": {
                "type": "task_complete",
                "turn_id": "turn",
                "error": {"codex_error_info": "server_overloaded"}
            }
        });
        std::fs::write(rollout.path(), format!("{terminal}\n")).unwrap();
        let mut state = state_with(&[Status::Active]);
        state.sessions.get_mut("s0").unwrap().harness = Some("codex".into());
        state.codex_turns.insert(
            "s0".into(),
            crate::codex::MonitoredTurn {
                turn_id: "turn".into(),
                transcript_path: rollout.path().to_str().unwrap().into(),
                offset: 0,
                created_offset: 0,
                discard_line: false,
                terminal: false,
            },
        );
        write_state_atomic(&state).unwrap();
        let disk = std::fs::read(state_file_path()).unwrap();
        let writer = acquire_state_lock().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || tx.send(read_display_state()).unwrap());
        let snapshot = rx.recv_timeout(std::time::Duration::from_millis(200));
        let while_locked = std::fs::read(state_file_path()).unwrap();
        drop(writer);
        reader.join().unwrap();

        let snapshot = snapshot.expect("UI refresh must not wait beyond the 200 ms AX budget");
        assert_eq!(snapshot.sessions["s0"].status, Status::Active);
        assert_eq!(while_locked, disk, "a busy writer must not be overwritten");
        assert_eq!(
            read_display_state().sessions["s0"].status,
            Status::NeedsHelp
        );
        let saved: HookState =
            serde_json::from_slice(&std::fs::read(state_file_path()).unwrap()).unwrap();
        assert_eq!(
            saved.sessions["s0"].notification_type.as_deref(),
            Some("codex_capacity")
        );
    }

    #[cfg(unix)]
    #[test]
    fn codex_renames_refresh_without_hooks() {
        // Follow the existing child-process test pattern: never change the runner's HOME.
        if std::env::var_os("BROGLOW_TEST_RENAME").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "state::tests::codex_renames_refresh_without_hooks",
                ])
                .env("HOME", home.path())
                .env_remove(crate::config::HOME_ENV)
                .env("T3CODE_HOME", home.path().join(".t3"))
                .env(crate::codex::HOME_ENV, home.path().join("codex"))
                .env("BROGLOW_TEST_RENAME", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stdout)
            );
            return;
        }

        let mut original = HookState::default();
        for (id, status, name, harness) in [
            ("unnamed", Status::Active, None, Some("codex")),
            ("paused", Status::Inactive, Some("Old title"), Some("codex")),
            (
                "approval",
                Status::NeedsHelp,
                Some("First prompt"),
                Some("codex"),
            ),
            ("other", Status::Active, Some("Claude title"), None),
        ] {
            original.sessions.insert(
                id.into(),
                SessionStatus {
                    status,
                    last_updated: Utc::now().to_rfc3339(),
                    project_path: Some("/project".into()),
                    notification_type: None,
                    question_skipped_at: None,
                    name: name.map(str::to_string),
                    terminal: None,
                    harness: harness.map(str::to_string),
                    codex_background: false,
                    t3_hosted: None,
                },
            );
        }
        write_state_atomic(&original).unwrap();
        let disk = std::fs::read(state_file_path()).unwrap();
        let index = crate::codex::codex_home()
            .unwrap()
            .join("session_index.jsonl");
        std::fs::create_dir_all(index.parent().unwrap()).unwrap();
        assert_eq!(
            read_display_state().sessions["paused"].name.as_deref(),
            Some("Old title")
        );

        let mut entries = String::new();
        for title in ["Generated name", "Renamed 日本語 🦀"] {
            for id in ["unnamed", "paused", "approval", "other", "dismissed"] {
                entries += &serde_json::json!({"id": id, "thread_name": title}).to_string();
                entries.push('\n');
            }
            entries += "not json\n{\"id\":\"paused\",\"thread_name\":\"  \"}\n";
            std::fs::write(&index, &entries).unwrap();
            let refreshed = read_display_state();
            let mut expected = original.clone();
            for id in ["unnamed", "paused", "approval"] {
                expected.sessions.get_mut(id).unwrap().name = Some(title.into());
                assert_eq!(
                    crate::menubar::display_name(id, &refreshed.sessions[id]),
                    title
                );
                assert_eq!(
                    crate::session::load_all_sessions(&refreshed, false)
                        .iter()
                        .find(|s| s.session_id == id)
                        .unwrap()
                        .name,
                    title
                );
            }
            assert_eq!(
                serde_json::to_value(refreshed).unwrap(),
                serde_json::to_value(expected).unwrap()
            );
            assert_eq!(std::fs::read(state_file_path()).unwrap(), disk);
        }
        let names = crate::codex::thread_names();
        assert!(std::rc::Rc::ptr_eq(&names, &crate::codex::thread_names()));
        for title in ["Same size A", "Same size B"] {
            std::fs::write(
                &index,
                serde_json::json!({"id":"paused", "thread_name":title}).to_string(),
            )
            .unwrap();
            assert_eq!(
                read_display_state().sessions["paused"].name.as_deref(),
                Some(title)
            );
        }
        std::fs::remove_file(&index).unwrap();
        assert_eq!(
            serde_json::to_value(read_display_state()).unwrap(),
            serde_json::to_value(original).unwrap()
        );
        std::fs::write(&index, &entries).unwrap();
        assert_eq!(
            read_display_state().sessions["paused"].name.as_deref(),
            Some("Renamed 日本語 🦀")
        );
    }

    fn state_with(statuses: &[Status]) -> HookState {
        let mut state = HookState::default();
        for (i, status) in statuses.iter().enumerate() {
            state.sessions.insert(
                format!("s{i}"),
                SessionStatus {
                    status: status.clone(),
                    last_updated: String::new(),
                    project_path: None,
                    notification_type: None,
                    question_skipped_at: None,
                    name: None,
                    terminal: None,
                    harness: None,
                    codex_background: false,
                    t3_hosted: None,
                },
            );
        }
        state
    }

    #[test]
    fn aggregate_prioritizes_help_and_respects_the_selected_idle_policy() {
        use Aggregate::{Green, None, Red, Yellow};
        use Status::{Active, Done, Inactive, NeedsHelp};

        let cases: &[(&str, &[Status], Aggregate, Aggregate)] = &[
            ("empty", &[], None, None),
            ("working", &[Active, Done], Green, Green),
            ("paused", &[Inactive, Done], Yellow, Yellow),
            ("mixed", &[Active, Inactive], Yellow, Green),
            ("needs help", &[Active, Inactive, NeedsHelp], Red, Red),
            ("finished", &[Done], None, None),
        ];
        for (name, statuses, any_inactive, active_wins) in cases {
            let state = state_with(statuses);

            assert_eq!(
                aggregate(&state, YellowMode::AnyInactive),
                *any_inactive,
                "{name}"
            );
            assert_eq!(
                aggregate(&state, YellowMode::ActiveWins),
                *active_wins,
                "{name}"
            );
        }
    }

    /// Build a single-session state carrying `owner_pid`, whose last hook event
    /// was `last_updated`. Lets a test place the session inside or outside the
    /// reap-grace / staleness windows.
    fn state_with_owner(
        status: Status,
        owner_pid: Option<u32>,
        last_updated: DateTime<Utc>,
    ) -> HookState {
        let mut state = HookState::default();
        state.sessions.insert(
            "s".to_string(),
            SessionStatus {
                status,
                last_updated: last_updated.to_rfc3339(),
                project_path: None,
                notification_type: None,
                question_skipped_at: None,
                name: None,
                terminal: Some(TerminalInfo {
                    owner_pid,
                    ..Default::default()
                }),
                harness: None,
                codex_background: false,
                t3_hosted: None,
            },
        );
        state
    }

    fn status_of(state: &HookState) -> Status {
        state.sessions["s"].status.clone()
    }

    #[test]
    fn a_dead_process_is_reaped_immediately() {
        let now = Utc::now();
        // Even with a just-now last event, a dead process is cleared at once —
        // a crash / kill / closed window has no SessionEnd to wait for.
        let mut state = state_with_owner(Status::NeedsHelp, Some(4242), now);
        reap_ended_sessions(&mut state, now, |_| false);
        assert_eq!(status_of(&state), Status::Done);
    }

    #[test]
    fn a_live_process_keeps_needs_help_no_matter_how_old() {
        let now = Utc::now();
        // A live PID must win even past the staleness window: the session is
        // genuinely still waiting for the user.
        let mut state = state_with_owner(
            Status::NeedsHelp,
            Some(4242),
            now - chrono::Duration::hours(STALE_AFTER_HOURS + 1),
        );
        reap_ended_sessions(&mut state, now, |_| true);
        assert_eq!(status_of(&state), Status::NeedsHelp);
    }

    #[test]
    fn without_a_pid_the_24h_staleness_backstop_still_applies() {
        let now = Utc::now();
        // Old timestamp, no owner_pid → the staleness path reaps it.
        let mut stale = state_with_owner(
            Status::NeedsHelp,
            None,
            now - chrono::Duration::hours(STALE_AFTER_HOURS + 1),
        );
        reap_ended_sessions(&mut stale, now, |_| unreachable!("no pid to probe"));
        assert_eq!(status_of(&stale), Status::Done);

        // Fresh timestamp, no owner_pid → left alone.
        let mut fresh = state_with_owner(Status::NeedsHelp, None, now);
        reap_ended_sessions(&mut fresh, now, |_| unreachable!("no pid to probe"));
        assert_eq!(status_of(&fresh), Status::NeedsHelp);
    }

    #[test]
    fn a_dead_process_is_not_probed_for_already_done_sessions() {
        let now = Utc::now();
        let mut state = state_with_owner(Status::Done, Some(4242), now);
        reap_ended_sessions(&mut state, now, |_| unreachable!("Done is skipped"));
        assert_eq!(status_of(&state), Status::Done);
    }
}
