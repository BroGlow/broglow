//! Codex CLI specifics, behind the `codex` harness adapter (see harness.rs).
//!
//! Codex (>= 0.144) speaks a Claude-compatible hooks dialect: command hooks in
//! `$CODEX_HOME/hooks.json` receive the same stdin JSON shape as Claude Code's
//! (`hook_event_name`, `session_id`, `cwd`, `transcript_path`). The adapter
//! registers `broglow codex-hook` for eight events; that shim (hook.rs) maps
//! them onto the normalized harness verbs. This module holds everything else
//! Codex-specific: where its home lives, the non-destructive hooks.json
//! merge, thread names from `session_index.jsonl`, exec-vs-interactive from
//! rollout metadata, and first-prompt extraction for fallback naming.
//!
//! Two Codex facts shape the adapter:
//! - **Permission requests can be automatically reviewed.** The current
//!   rollout turn context distinguishes automatic review from human approval.
//!   Older versions lack `Interrupt`/`SessionEnd`; process reaping and one-shot
//!   `Stop` handling remain their backstops (see [`rollout_is_exec`]).
//! - **Codex trusts hooks by content hash + position** (`[hooks.state]` in
//!   its config.toml, keys like `hooks.json:<event>:<group>:<hook>`). New or
//!   changed entries need a one-time `/hooks` approval inside Codex, and
//!   neither the merge nor the removal below may shift another tool's
//!   matcher group — that would invalidate *their* trust. Removal therefore
//!   neutralizes our groups into hookless placeholders wherever a foreign
//!   group sits after ours. Never write Codex's config.toml:
//!   Codex rewrites it while running, and the trust grant is the user's.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use anyhow::Context;
use serde_json::Value;

/// Prompt hooks can arrive before a rollout exists, or without one in a side chat.
/// Only a prompt or a confirmed rollout boundary establishes the current turn.
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub struct Approvals {
    #[serde(skip_serializing_if = "Option::is_none")]
    turn_id: Option<String>,
    // A hook can identify its own turn before the rollout confirms which
    // turn is current. Keep that evidence separately for each tool call.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    calls: std::collections::BTreeMap<String, Option<String>>,
}

impl Approvals {
    pub(crate) fn pending(&self) -> bool {
        !self.calls.is_empty()
    }

    pub(crate) fn matches_call(&self, event: &Value) -> bool {
        event["tool_use_id"]
            .as_str()
            .and_then(|call| self.calls.get(call))
            .is_some_and(|turn| {
                turn.as_deref()
                    .zip(event["turn_id"].as_str())
                    .is_none_or(|(a, b)| a == b)
            })
    }

    fn confirm_turn(&mut self, turn: &str) -> bool {
        let waiting = self.pending();
        self.calls.retain(|_, owner| {
            owner
                .as_deref()
                .or(self.turn_id.as_deref())
                .is_none_or(|id| id == turn)
        });
        self.turn_id = Some(turn.to_owned());
        waiting && !self.pending()
    }

    pub(crate) fn rejects(&self, event: &Value) -> bool {
        matches!(
            event["hook_event_name"].as_str(),
            Some("PermissionRequest" | "PostToolUse" | "Stop" | "Interrupt" | "SessionEnd")
        ) && self
            .turn_id
            .as_deref()
            .zip(event["turn_id"].as_str())
            .is_some_and(|(current, incoming)| current != incoming)
    }
}

/// One tool finishing cannot resolve a different tool's permission request.
/// Requests without a call ID keep the legacy resume behavior.
pub(crate) fn track_approvals(
    state: &mut crate::state::HookState,
    id: &str,
    event: &Value,
) -> bool {
    let call = event["tool_use_id"].as_str().filter(|s| !s.is_empty());
    match (event["hook_event_name"].as_str(), call) {
        (Some("PermissionRequest"), Some(call)) => {
            let approvals = state.codex_approvals.entry(id.to_owned()).or_default();
            let turn = event["turn_id"].as_str().map(str::to_owned);
            approvals.calls.insert(call.to_owned(), turn);
            true
        }
        (Some("PostToolUse"), Some(call)) => {
            let Some(approvals) = state.codex_approvals.get_mut(id) else {
                return false;
            };
            if !approvals.matches_call(event) {
                return false;
            }
            approvals.calls.remove(call);
            if !approvals.pending() && approvals.turn_id.is_none() {
                state.codex_approvals.remove(id);
            }
            true
        }
        (Some("UserPromptSubmit"), _) => {
            let Some(turn) = event["turn_id"].as_str().filter(|t| !t.is_empty()) else {
                return state.codex_approvals.remove(id).is_some();
            };
            let approvals = state.codex_approvals.entry(id.to_owned()).or_default();
            approvals.turn_id = Some(turn.to_owned());
            approvals.calls.clear();
            true
        }
        (Some("Stop" | "SessionEnd" | "Interrupt"), _) => {
            state.codex_approvals.remove(id).is_some()
        }
        _ => false,
    }
}

/// A foreground turn's incremental rollout cursor, independent of usage consent.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct MonitoredTurn {
    pub turn_id: String,
    pub transcript_path: String,
    pub offset: u64,
    pub created_offset: u64,
    #[serde(default)]
    pub discard_line: bool,
    #[serde(default)]
    pub terminal: bool,
}

/// Establish tracking from a live hook, never by scanning old sessions at startup.
pub(crate) fn monitor_turn(state: &mut crate::state::HookState, id: &str, event: &Value) -> bool {
    let hook = event["hook_event_name"].as_str().unwrap_or_default();
    if hook == "SessionEnd" {
        if state.codex_turns.get(id).is_some_and(|pending| {
            !pending.turn_id.is_empty()
                && event["turn_id"]
                    .as_str()
                    .is_some_and(|turn| turn != pending.turn_id)
        }) {
            return false;
        }
        return state.codex_turns.remove(id).is_some();
    }
    let path = event["transcript_path"]
        .as_str()
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .or_else(|| {
            (hook == "UserPromptSubmit")
                .then(|| state.codex_turns.get(id).map(|p| p.transcript_path.clone()))
                .flatten()
        });
    let Some(path) = path else {
        return false;
    };
    let explicit_turn = event["turn_id"].as_str().filter(|t| !t.is_empty());
    if state.codex_turns.get(id).is_some_and(|pending| {
        explicit_turn == Some(&pending.turn_id)
            && (pending.transcript_path == path || hook != "UserPromptSubmit")
    }) {
        return false;
    }
    let Ok(metadata) = std::fs::metadata(&path) else {
        return false;
    };
    // A prompt hook without its turn ID may precede task_started. The latest
    // context can still be the previous failed turn, so wait at EOF for new proof.
    let waiting_for_turn = hook == "UserPromptSubmit" && explicit_turn.is_none();
    let latest = if waiting_for_turn {
        None
    } else {
        current_rollout_turn(&path)
    };
    let turn = explicit_turn
        .or_else(|| latest.as_ref().map(|(turn, _)| turn.as_str()))
        .unwrap_or_default()
        .to_string();
    if let Some(pending) = state.codex_turns.get(id) {
        if pending.transcript_path == path && pending.turn_id == turn && !waiting_for_turn {
            return false;
        }
        if hook != "UserPromptSubmit"
            && !latest.as_ref().is_some_and(|(current, position)| {
                current == &turn && *position > pending.created_offset
            })
        {
            return false;
        }
    } else if !matches!(hook, "SessionStart" | "UserPromptSubmit" | "PreToolUse")
        && !state.sessions.get(id).is_some_and(|s| {
            s.harness.as_deref() == Some("codex") && s.status != crate::state::Status::Done
        })
    {
        return false;
    }
    // SessionStart is a baseline: reopening a saved chat must not replay its error.
    // Other live hooks can arrive after the terminal line has already been flushed.
    let recovering_terminal = !state.codex_turns.contains_key(id)
        && explicit_turn.is_some()
        && matches!(hook, "Stop" | "Interrupt" | "PostToolUse");
    let fallback_offset = if recovering_terminal {
        metadata.len().saturating_sub(256 * 1024)
    } else {
        metadata.len()
    };
    let mut discard_line = false;
    let offset = if hook == "SessionStart" || waiting_for_turn {
        metadata.len()
    } else {
        latest.filter(|(current, _)| current == &turn).map_or_else(
            || {
                discard_line = recovering_terminal && fallback_offset > 0;
                fallback_offset
            },
            |(_, position)| position,
        )
    };
    state.codex_turns.insert(
        id.to_string(),
        MonitoredTurn {
            turn_id: turn,
            transcript_path: path.to_string(),
            offset,
            created_offset: metadata.len(),
            discard_line,
            terminal: false,
        },
    );
    true
}

pub(crate) fn reconcile_rollouts(state: &mut crate::state::HookState) -> bool {
    let changed = reconcile_turns(state);
    reconcile_questions(state) || changed
}

pub(crate) fn reconcile_turns(state: &mut crate::state::HookState) -> bool {
    use crate::state::{CapacityAlert, Status};
    let mut changed = false;
    for (id, pending) in &mut state.codex_turns {
        let Some(session) = state.sessions.get_mut(id).filter(|s| {
            s.harness.as_deref() == Some("codex") && !s.codex_background && s.status != Status::Done
        }) else {
            continue;
        };
        // Bound each tick, including a huge or partially flushed JSON line.
        const BUDGET: u64 = 256 * 1024;
        if rollout_at_eof(&pending.transcript_path, pending.offset) {
            continue;
        }
        let Ok(mut file) = File::open(&pending.transcript_path) else {
            continue;
        };
        if file
            .metadata()
            .ok()
            .is_none_or(|m| m.len() < pending.offset)
            || file.seek(SeekFrom::Start(pending.offset)).is_err()
        {
            continue;
        }
        let mut bytes = Vec::new();
        if file.take(BUDGET).read_to_end(&mut bytes).is_err() {
            continue;
        }
        let Some(complete) = bytes.iter().rposition(|b| *b == b'\n').map(|i| i + 1) else {
            if bytes.len() as u64 == BUDGET {
                pending.offset += BUDGET;
                pending.discard_line = true;
                changed = true;
            }
            continue;
        };
        let mut position = pending.offset;
        pending.offset += complete as u64;
        changed = true;
        for line in bytes[..complete].split_inclusive(|b| *b == b'\n') {
            position += line.len() as u64;
            if pending.discard_line {
                pending.discard_line = false;
                continue;
            }
            let Ok(record) = serde_json::from_slice::<Value>(line) else {
                continue;
            };
            let payload = &record["payload"];
            if user_message_at(&record).is_some_and(|timestamp| {
                session
                    .question_skipped_at
                    .as_deref()
                    .is_some_and(|skipped| timestamp_after(timestamp, skipped))
            }) {
                session.question_skipped_at = None;
            }
            let starts_turn = record["type"] == "turn_context"
                || (record["type"] == "event_msg" && payload["type"] == "task_started");
            if starts_turn {
                if let Some(turn) = payload["turn_id"]
                    .as_str()
                    .filter(|t| *t != pending.turn_id && position > pending.created_offset)
                {
                    pending.turn_id = turn.to_string();
                    pending.terminal = false;
                    // A first context can lag behind its own permission hook.
                    let approvals = state.codex_approvals.entry(id.clone()).or_default();
                    if approvals.confirm_turn(turn)
                        && session.status == Status::NeedsHelp
                        && session.notification_type.is_none()
                    {
                        session.status = Status::Active;
                    }
                    if let Some(question) = state.codex_questions.get_mut(id) {
                        if question.turn_id != turn {
                            question.superseded = true;
                            question.next_turn_id = Some(turn.to_string());
                        }
                    }
                    if session.is_codex_capacity() {
                        session.status = Status::Active;
                        session.notification_type = None;
                    }
                }
                continue;
            }
            if pending.terminal
                || record["type"] != "event_msg"
                || !matches!(
                    payload["type"].as_str(),
                    Some("task_complete" | "turn_aborted")
                )
                || payload["turn_id"]
                    .as_str()
                    .or_else(|| payload["root_turn_id"].as_str())
                    != Some(&pending.turn_id)
            {
                continue;
            }
            pending.terminal = true;
            if payload["type"] != "task_complete"
                || payload["error"]["codex_error_info"] != "server_overloaded"
            {
                continue;
            }
            let Some(timestamp) = record["timestamp"]
                .as_str()
                .filter(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
            else {
                continue;
            };
            session.status = Status::NeedsHelp;
            session.notification_type = Some("codex_capacity".into());
            session.last_updated = timestamp.to_string();
            let alert = CapacityAlert {
                id: format!("{id}:{}", pending.turn_id),
                session_id: id.clone(),
                occurred_at: timestamp.to_string(),
            };
            if state.capacity_alert.as_ref().is_none_or(|old| {
                old.id != alert.id
                    && chrono::DateTime::parse_from_rfc3339(&old.occurred_at)
                        .ok()
                        .is_none_or(|old| {
                            chrono::DateTime::parse_from_rfc3339(timestamp).unwrap() >= old
                        })
            }) {
                state.capacity_alert = Some(alert);
            }
        }
    }
    changed
}

/// Persist the generation and cursor so idle/restarted readers can reconcile
/// only the question that owns this marker, without rescanning old rollouts.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingQuestion {
    pub turn_id: String,
    pub call_id: String,
    pub transcript_path: String,
    pub offset: u64,
    #[serde(default)]
    pub created_offset: u64,
    pub accepted: bool,
    pub exec: bool,
    #[serde(default)]
    pub question_count: usize,
    #[serde(default)]
    pub answered: Vec<usize>,
    #[serde(default)]
    pub discard_line: bool,
    #[serde(default)]
    pub other_calls: HashMap<String, QuestionCall>,
    #[serde(default)]
    pub resolved: bool,
    #[serde(default)]
    pub terminal_at: Option<String>,
    #[serde(default)]
    pub superseded: bool,
    #[serde(default)]
    pub next_turn_id: Option<String>,
    #[serde(default)]
    pub latest_user_at: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct QuestionCall {
    pub accepted: bool,
    pub question_count: usize,
    pub answered: Vec<usize>,
    pub resolved: bool,
}

impl PendingQuestion {
    pub fn outstanding(&self) -> bool {
        !self.resolved || self.other_calls.values().any(|call| !call.resolved)
    }

    pub fn contains_call(&self, id: &str) -> bool {
        id == self.call_id || self.other_calls.contains_key(id)
    }

    pub fn accept_call(&mut self, id: &str, accepted: bool, rejected: bool) {
        if id == self.call_id {
            self.accepted |= accepted;
            self.resolved |= rejected;
        } else if let Some(call) = self.other_calls.get_mut(id) {
            call.accepted |= accepted;
            call.resolved |= rejected;
        }
    }
}

/// A late hook cannot establish turn ordering. Read only the newest complete
/// rollout context, with a fixed budget; missing evidence leaves tracking intact.
pub(crate) fn current_rollout_turn(path: &str) -> Option<(String, u64)> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let file_start = len.saturating_sub(256 * 1024);
    file.seek(SeekFrom::Start(file_start)).ok()?;
    let mut bytes = Vec::new();
    file.take(256 * 1024).read_to_end(&mut bytes).ok()?;
    let end = bytes.iter().rposition(|b| *b == b'\n')?;
    let start = if file_start > 0 {
        bytes.iter().position(|b| *b == b'\n')? + 1
    } else {
        0
    };
    if start > end {
        return None;
    }
    let mut line_end = file_start + end as u64 + 1;
    for line in bytes[start..end].rsplit(|b| *b == b'\n') {
        let position = line_end;
        line_end = line_end.saturating_sub(line.len() as u64 + 1);
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if record["type"] == "turn_context"
            || (record["type"] == "event_msg" && record["payload"]["type"] == "task_started")
        {
            return record["payload"]["turn_id"]
                .as_str()
                .map(|id| (id.to_string(), position));
        }
    }
    None
}

/// Called under the state lock. Missing/malformed files cannot clear a request.
pub(crate) fn reconcile_questions(state: &mut crate::state::HookState) -> bool {
    use crate::state::{QuestionExpiry, Status};
    let mut changed = false;
    let mut resolved = Vec::new();
    for (id, pending) in &mut state.codex_questions {
        let Some(session) = state
            .sessions
            .get_mut(id)
            .filter(|s| s.harness.as_deref() == Some("codex") && !s.codex_background)
        else {
            resolved.push(id.clone());
            continue;
        };
        if session.is_codex_capacity() {
            continue;
        }
        let offset = pending.offset;
        if let Some(resolution) = question_resolution(pending) {
            if let QuestionResolution::Terminal(timestamp) = resolution {
                pending.terminal_at = Some(timestamp.clone());
                session.status = if pending.exec {
                    Status::Done
                } else {
                    Status::Inactive
                };
                session.notification_type = None;
                session.last_updated.clone_from(&timestamp);
                if ((pending.accepted && !pending.resolved)
                    || pending
                        .other_calls
                        .values()
                        .any(|call| call.accepted && !call.resolved))
                    && !pending
                        .latest_user_at
                        .as_deref()
                        .is_some_and(|user| timestamp_after(user, &timestamp))
                {
                    session.question_skipped_at = Some(timestamp.clone());
                    let expiry = QuestionExpiry {
                        id: format!("{id}:{}:{}", pending.turn_id, pending.call_id),
                        session_id: Some(id.clone()),
                        occurred_at: timestamp,
                    };
                    let previous = state.question_expiry.as_ref().and_then(|old| {
                        chrono::DateTime::parse_from_rfc3339(&old.occurred_at).ok()
                    });
                    if previous.is_none_or(|old| {
                        chrono::DateTime::parse_from_rfc3339(&expiry.occurred_at).unwrap() > old
                    }) {
                        state.question_expiry = Some(expiry);
                    }
                }
            } else if !pending.outstanding()
                && session.status == Status::NeedsHelp
                && session
                    .notification_type
                    .as_deref()
                    .is_some_and(|n| n.starts_with("codex_question_async:"))
            {
                if !state
                    .codex_approvals
                    .get(id)
                    .is_some_and(Approvals::pending)
                {
                    session.status = Status::Active;
                }
                session.notification_type = None;
            }
            changed = true;
        }
        if pending.latest_user_at.as_deref().is_some_and(|user| {
            session
                .question_skipped_at
                .as_deref()
                .is_some_and(|skipped| timestamp_after(user, skipped))
        }) {
            session.question_skipped_at = None;
            changed = true;
        }
        changed |= pending.offset != offset;
    }
    changed |= !resolved.is_empty();
    for id in resolved {
        state.codex_questions.remove(&id);
    }
    changed
}

enum QuestionResolution {
    Answered,
    Terminal(String),
}

pub(crate) fn rollout_at_eof(path: &str, offset: u64) -> bool {
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == offset)
}

fn question_resolution(pending: &mut PendingQuestion) -> Option<QuestionResolution> {
    if rollout_at_eof(&pending.transcript_path, pending.offset) {
        return None;
    }
    // Bound each tick, including an unexpectedly enormous or incomplete JSON line.
    const BUDGET: u64 = 256 * 1024;
    let mut file = File::open(&pending.transcript_path).ok()?;
    if file.metadata().ok()?.len() < pending.offset {
        // A rewritten/truncated transcript no longer proves this generation.
        return None;
    }
    file.seek(SeekFrom::Start(pending.offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(BUDGET).read_to_end(&mut bytes).ok()?;
    let complete = bytes.iter().rposition(|b| *b == b'\n').map(|i| i + 1);
    let Some(complete) = complete else {
        if bytes.len() as u64 == BUDGET {
            pending.offset += BUDGET;
            pending.discard_line = true;
        }
        return None;
    };
    pending.offset += complete as u64;
    let mut terminal = None;
    for line in bytes[..complete].split(|b| *b == b'\n') {
        if pending.discard_line {
            pending.discard_line = false;
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let payload = &record["payload"];
        if let Some(timestamp) = user_message_at(&record) {
            if pending
                .latest_user_at
                .as_deref()
                .is_none_or(|old| timestamp_after(timestamp, old))
            {
                pending.latest_user_at = Some(timestamp.to_string());
            }
        }
        if record["type"] == "event_msg"
            && payload["type"] == "item_completed"
            && payload["turn_id"].as_str() == Some(&pending.turn_id)
            && payload["item"]["type"] == "AgentMessage"
        {
            if let Some(questions) = payload["item"]["questions"]
                .as_array()
                .filter(|q| !q.is_empty())
            {
                if payload["item"]["id"].as_str() == Some(&pending.call_id) {
                    pending.accepted = true;
                    pending.question_count = questions.len();
                } else if let Some(call) = payload["item"]["id"]
                    .as_str()
                    .and_then(|id| pending.other_calls.get_mut(id))
                {
                    call.accepted = true;
                    call.question_count = questions.len();
                }
            }
        }
        if record["type"] == "response_item" {
            if payload["type"] == "function_call_output"
                && payload["call_id"]
                    .as_str()
                    .is_some_and(|id| pending.contains_call(id))
            {
                let output = payload["output"]
                    .as_str()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .unwrap_or_else(|| payload["output"].clone());
                pending.accept_call(
                    payload["call_id"].as_str().unwrap(),
                    output["accepted"] == true,
                    output["accepted"] == false || output["isError"] == true,
                );
            }
            if payload["type"] == "message" && payload["role"] == "user" {
                if let Some(content) = payload["content"].as_array() {
                    for part in content {
                        if part["type"] == "input_text" {
                            record_question_answers(
                                pending,
                                part["text"].as_str().unwrap_or_default(),
                            );
                        }
                    }
                }
            }
        }
        if record["type"] == "event_msg"
            && pending.terminal_at.is_none()
            && !pending.superseded
            && matches!(
                payload["type"].as_str(),
                Some("task_complete" | "turn_aborted")
            )
            && payload["turn_id"].as_str() == Some(&pending.turn_id)
        {
            if let Some(timestamp) = record["timestamp"]
                .as_str()
                .filter(|s| chrono::DateTime::parse_from_rfc3339(s).is_ok())
            {
                terminal.get_or_insert_with(|| QuestionResolution::Terminal(timestamp.to_string()));
            }
        }
    }
    terminal.or_else(|| (!pending.outstanding()).then_some(QuestionResolution::Answered))
}

fn user_message_at(record: &Value) -> Option<&str> {
    (record["type"] == "event_msg" && record["payload"]["type"] == "user_message")
        .then(|| record["timestamp"].as_str())
        .flatten()
        .filter(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).is_ok())
}

fn timestamp_after(newer: &str, older: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(newer)
        .ok()
        .zip(chrono::DateTime::parse_from_rfc3339(older).ok())
        .is_some_and(|(newer, older)| newer > older)
}

fn record_question_answers(pending: &mut PendingQuestion, text: &str) {
    let Some(reply) = text
        .trim()
        .strip_prefix("<send_user_message_question_reply>")
        .and_then(|s| s.strip_suffix("</send_user_message_question_reply>"))
    else {
        return;
    };
    let answers = match serde_json::from_str::<Value>(reply) {
        Ok(Value::Array(answers)) => answers,
        Ok(answer @ Value::Object(_)) => vec![answer],
        _ => return,
    };
    for answer in answers {
        let Some(key) = answer["questionItemId"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
        else {
            continue;
        };
        if key.as_array().is_none_or(|key| key.len() != 3)
            || key[0] != "request_user_input_async"
            || !answer["answer"].is_string()
        {
            continue;
        }
        let (count, answered, resolved) = if key[1].as_str() == Some(&pending.call_id) {
            (
                pending.question_count,
                &mut pending.answered,
                &mut pending.resolved,
            )
        } else if let Some(call) = key[1]
            .as_str()
            .and_then(|id| pending.other_calls.get_mut(id))
        {
            (call.question_count, &mut call.answered, &mut call.resolved)
        } else {
            continue;
        };
        if let Some(index) = key[2].as_u64().and_then(|i| usize::try_from(i).ok()) {
            if index < count && !answered.contains(&index) {
                answered.push(index);
                *resolved = answered.len() == count;
            }
        }
    }
}

/// Overrides the Codex home directory, as Codex itself reads it.
pub const HOME_ENV: &str = "CODEX_HOME";

/// Codex's home directory: `$CODEX_HOME` when set (tests, relocated installs),
/// else `~/.codex`.
pub fn codex_home() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os(HOME_ENV) {
        if !h.is_empty() {
            return Some(PathBuf::from(h));
        }
    }
    dirs::home_dir().map(|home| home.join(".codex"))
}

fn hooks_json_path() -> Option<PathBuf> {
    codex_home().map(|h| h.join("hooks.json"))
}

/// Lifecycle events the adapter registers, including the newer
/// `Interrupt`/`SessionEnd` signals.
const HOOK_EVENTS: [&str; 8] = [
    "SessionStart",
    "UserPromptSubmit",
    "Stop",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Interrupt",
    "SessionEnd",
];

// ---------------------------------------------------------------------------
// hooks.json registration (called via the harness adapter)
// ---------------------------------------------------------------------------

/// Register `broglow codex-hook` under each event in `hooks.json`,
/// preserving every foreign matcher group *in place* — Codex keys its
/// hook-trust state by position in the file, so reordering another tool's
/// group would flag it for re-review. Our own group is replaced in place
/// (refreshing a stale binary path), else fills a placeholder slot left by a
/// prior removal, else appends. Idempotent.
pub fn install_hooks() -> anyhow::Result<()> {
    let path = hooks_json_path().context("No home directory")?;

    let mut root: Value = match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            // Never clobber a file we can't parse — rewriting it would drop
            // the user's other hooks.
            .with_context(|| format!("{} exists but isn't valid JSON", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(e) => return Err(e).with_context(|| format!("Reading {}", path.display())),
    };

    let exe = std::env::current_exe().context("Resolving current executable path")?;
    let group = serde_json::json!({
        "hooks": [{
            "type": "command",
            "command": format!("\"{}\" codex-hook", exe.display()),
            "statusMessage": "BroGlow: update session status",
        }]
    });

    let root_obj = root
        .as_object_mut()
        .with_context(|| format!("{} must be a JSON object", path.display()))?;
    let hooks = root_obj
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}));
    let hooks_obj = hooks
        .as_object_mut()
        .with_context(|| format!("\"hooks\" in {} must be an object", path.display()))?;
    for event in HOOK_EVENTS {
        let entry = hooks_obj
            .entry(event.to_string())
            .or_insert_with(|| serde_json::json!([]));
        if let Some(groups) = entry.as_array_mut() {
            upsert_broglow_group(groups, &group);
        }
    }

    write_json_atomic(&path, &root)?;
    println!("Wrote Codex hooks to {}", path.display());
    println!("  (Codex asks once to trust new hooks — approve broglow via /hooks)");
    Ok(())
}

/// Strip broglow's matcher groups from every event, leaving all other
/// hooks untouched — and *in place*: a group of ours sitting in front of a
/// foreign group is neutralized into a hookless placeholder rather than
/// removed, so the foreign group's trust-by-position survives (see
/// [`remove_broglow_groups`]). The adapter's `uninstall`: best-effort, and
/// the file itself stays (other tools register hooks there too).
pub fn uninstall_hooks() {
    let Some(path) = hooks_json_path().filter(|p| p.exists()) else {
        return;
    };
    let Some(mut root) = std::fs::read_to_string(&path)
        .ok()
        .and_then(|c| serde_json::from_str::<Value>(&c).ok())
    else {
        return; // unreadable: leave it alone
    };
    let Some(hooks_obj) = root.get_mut("hooks").and_then(|h| h.as_object_mut()) else {
        return;
    };

    let mut changed = false;
    let events: Vec<String> = hooks_obj.keys().cloned().collect();
    for event in events {
        if let Some(groups) = hooks_obj.get_mut(&event).and_then(|v| v.as_array_mut()) {
            changed |= remove_broglow_groups(groups);
            if groups.is_empty() {
                hooks_obj.remove(&event);
            }
        }
    }
    if changed {
        match write_json_atomic(&path, &root) {
            Ok(()) => println!("Removed Codex hooks from {}", path.display()),
            Err(e) => eprintln!("broglow: could not update {}: {e:#}", path.display()),
        }
    }
}

/// Arguments of a direct BroGlow invocation. Reject wrappers, lookalike
/// executables and malformed quotes before claiming ownership of a hook.
pub(crate) fn broglow_command_args(cmd: &str) -> Option<&str> {
    let cmd = cmd.trim();
    let (exe, args) = if let Some(quoted) = cmd.strip_prefix('"') {
        let (exe, rest) = quoted.split_once('"')?;
        if !rest.starts_with(char::is_whitespace) {
            return None;
        }
        (exe, rest.trim())
    } else {
        cmd.split_once(char::is_whitespace)?
    };
    matches!(exe.rsplit(['/', '\\']).next()?, "broglow" | "broglow.exe").then_some(args.trim())
}

pub(crate) fn command_is_broglow(cmd: &str) -> bool {
    matches!(broglow_command_args(cmd), Some("hook" | "codex-hook"))
}

/// A matcher group is ours only when *every* hook in it is broglow's — a
/// group mixing in anyone else's command is never replaced or removed.
pub(crate) fn group_is_broglow(group: &Value) -> bool {
    let Some(hooks) = group.get("hooks").and_then(|h| h.as_array()) else {
        return false;
    };
    !hooks.is_empty()
        && hooks.iter().all(|h| {
            h.get("command")
                .and_then(|c| c.as_str())
                .is_some_and(command_is_broglow)
        })
}

/// The inert group left behind when one of ours must vanish from *in front
/// of* a foreign group: hookless, so Codex runs nothing, while every later
/// group keeps its index (Codex trusts hooks by content hash + position — a
/// plain `retain` would shift the foreign group down and invalidate its
/// trust).
fn placeholder_group() -> Value {
    serde_json::json!({ "hooks": [] })
}

/// A hookless group with nothing else in it — either our own placeholder or
/// a semantically inert group someone left behind. Safe to reuse as a slot.
fn group_is_placeholder(group: &Value) -> bool {
    group
        .as_object()
        .is_some_and(|o| o.keys().all(|k| k == "hooks"))
        && group
            .get("hooks")
            .and_then(|h| h.as_array())
            .is_some_and(|h| h.is_empty())
}

/// Remove broglow's groups from one event's array without shifting any
/// foreign group's index: everything past the last foreign group (ours and
/// stale placeholders) is truncated off the tail, and one of ours *followed
/// by* a foreign group is neutralized into a [`placeholder_group`] in place.
/// Returns whether anything changed.
pub(crate) fn remove_broglow_groups(groups: &mut Vec<Value>) -> bool {
    let mut changed = false;
    let last_foreign = groups
        .iter()
        .rposition(|g| !group_is_broglow(g) && !group_is_placeholder(g));
    let keep = last_foreign.map_or(0, |f| f + 1);
    for g in groups.iter_mut().take(keep) {
        if group_is_broglow(g) {
            *g = placeholder_group();
            changed = true;
        }
    }
    if groups.len() > keep {
        groups.truncate(keep);
        changed = true;
    }
    changed
}

/// Put our matcher group into an event's array: refresh our existing group in
/// place, else fill a placeholder slot (left by [`remove_broglow_groups`] —
/// reusing it keeps foreign positions stable across install/uninstall
/// cycles), else append.
pub(crate) fn upsert_broglow_group(groups: &mut Vec<Value>, group: &Value) {
    if let Some(ours) = groups.iter_mut().find(|g| group_is_broglow(g)) {
        ours.clone_from(group);
    } else if let Some(slot) = groups.iter_mut().find(|g| group_is_placeholder(g)) {
        slot.clone_from(group);
    } else {
        groups.push(group.clone());
    }
}

/// Atomic JSON write (sibling temp file + rename): a crash mid-write must
/// never leave Codex a half-written hooks file.
pub(crate) fn write_json_atomic(path: &Path, value: &Value) -> anyhow::Result<()> {
    // Write through a symlink (dotfiles setups link ~/.claude/settings.json)
    // instead of replacing the link itself with a plain file.
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let path = resolved.as_path();
    let dir = path.parent().context("hooks.json must have a parent")?;
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!(".broglow.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_string_pretty(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Session naming
// ---------------------------------------------------------------------------

/// Hooks run before approval review, so a request need not involve the user.
/// Only the matching turn's explicit reviewer can suppress the red signal;
/// missing, unreadable or older rollout formats retain human-approval behavior.
pub fn approval_is_automatic(transcript_path: &str, turn_id: Option<&str>) -> bool {
    let Some(turn_id) = turn_id.filter(|id| !id.is_empty()) else {
        return false;
    };
    let Ok(file) = File::open(transcript_path) else {
        return false;
    };
    let mut automatic = false;
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        if !line.contains("\"turn_context\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if v["type"] == "turn_context" {
            automatic = v["payload"]["turn_id"].as_str() == Some(turn_id)
                && v["payload"]["approvals_reviewer"] == "auto_review";
        }
    }
    automatic
}

/// Desktop provenance is stronger than terminal variables inherited when the
/// app was launched from a shell or IDE. `source: vscode` alone is ambiguous.
#[cfg(target_os = "macos")]
pub fn rollout_is_desktop(transcript_path: &str) -> bool {
    rollout_metadata(transcript_path).is_some_and(|v| v["originator"] == "Codex Desktop")
}

/// Child hooks can carry the parent's session_id. The rollout's modern id
/// identifies the actual thread, even when its legacy session_id is inherited.
pub fn rollout_thread_id(transcript_path: &str) -> Option<String> {
    let meta = rollout_metadata(transcript_path)?;
    ["id", "session_id"].into_iter().find_map(|key| {
        meta[key]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    })
}

/// `/side` creates an ephemeral fork; app suggestion helpers start fresh runs.
/// Only the initial SessionStart carries the fork source.
pub fn hook_starts_side_chat(v: &Value) -> bool {
    v["hook_event_name"] == "SessionStart"
        && v["source"] == "fork"
        && (matches!(v.get("transcript_path"), Some(Value::Null)) || v["transcript_path"] == "")
}

/// Unsaved app jobs have no transcript to reopen. Internal agents and approval
/// reviewers can have rollouts, but belong to their parent chat's status.
/// Ingestion exempts remembered user forks from the unsaved-path rule.
/// An omitted path or unreadable metadata is inconclusive on older Codex builds.
pub fn hook_is_background(v: &Value) -> bool {
    match v.get("transcript_path") {
        Some(Value::Null) => true,
        Some(Value::String(path)) if path.is_empty() => true,
        Some(Value::String(path)) => rollout_metadata(path).is_some_and(|meta| {
            meta["source"].get("subagent").is_some()
                || matches!(
                    meta["thread_source"].as_str(),
                    Some(
                        "subagent"
                            | "guardian_review"
                            | "ambient_suggestions"
                            | "ambient_suggestion_safety"
                    )
                )
        }),
        _ => false,
    }
}

fn rollout_metadata(transcript_path: &str) -> Option<Value> {
    let file = File::open(transcript_path).ok()?;
    let line = BufReader::new(file).lines().next()?.ok()?;
    let mut v: Value = serde_json::from_str(&line).ok()?;
    (v["type"] == "session_meta").then(|| v["payload"].take())
}

/// Session id → thread name from Codex's `session_index.jsonl`. Codex titles
/// threads itself, so these beat anything broglow could generate. The file
/// is append-style; the last entry for an id wins.
pub fn thread_names() -> Rc<HashMap<String, String>> {
    #[derive(Default)]
    struct Index {
        bytes: Vec<u8>,
        names: Rc<HashMap<String, String>>,
    }
    // The session reader lives across refreshes. Compare the actual bytes so
    // even same-size rewrites and replacements on coarse filesystems are seen.
    thread_local! {
        static LAST: std::cell::RefCell<Index> = Default::default();
    }
    let Some(path) = codex_home().map(|h| h.join("session_index.jsonl")) else {
        return Rc::default();
    };
    let Ok(mut file) = File::open(path) else {
        return Rc::default();
    };
    // Stream unusually large indexes without retaining them between reads.
    const MAX_CACHED_BYTES: u64 = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    if file
        .by_ref()
        .take(MAX_CACHED_BYTES + 1)
        .read_to_end(&mut bytes)
        .is_err()
    {
        return Rc::default();
    }
    if bytes.len() as u64 > MAX_CACHED_BYTES {
        let reader = BufReader::new(bytes.as_slice().chain(file));
        return Rc::new(parse_thread_names(reader.lines().map_while(Result::ok)));
    }
    LAST.with_borrow_mut(|index| {
        if bytes != index.bytes {
            index.names = Rc::new(parse_thread_names(
                bytes.as_slice().lines().map_while(Result::ok),
            ));
            index.bytes = bytes;
        }
        Rc::clone(&index.names)
    })
}

fn parse_thread_names(lines: impl Iterator<Item = String>) -> HashMap<String, String> {
    let mut names = HashMap::new();
    for line in lines {
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let (Some(id), Some(name)) = (
            v.get("id").and_then(Value::as_str),
            v.get("thread_name").and_then(Value::as_str),
        ) else {
            continue;
        };
        if !name.trim().is_empty() {
            names.insert(id.to_string(), name.to_string());
        }
    }
    names
}

/// First typed user prompt from a Codex rollout, for fallback naming when no
/// thread name exists yet. Prefers `event_msg`/`user_message` records (text
/// the user actually typed); falls back to the first user `response_item`
/// that isn't injected context (those arrive wrapped in an XML-ish `<tag>`).
/// Streams line-by-line — rollouts grow into the tens of MB.
pub fn first_user_message(transcript_path: &str) -> Option<String> {
    let file = File::open(transcript_path).ok()?;
    let mut fallback: Option<String> = None;
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match extract_user_text(&v) {
            Some(UserText::Typed(text)) => return Some(clip_prompt(&text)),
            Some(UserText::ResponseItem(text)) if fallback.is_none() => {
                fallback = Some(clip_prompt(&text));
            }
            _ => {}
        }
    }
    fallback
}

enum UserText {
    /// `event_msg` / `user_message`: text the user actually typed.
    Typed(String),
    /// `response_item` user message: may be injected context; fallback only.
    ResponseItem(String),
}

fn extract_user_text(v: &Value) -> Option<UserText> {
    let payload = v.get("payload")?;
    match v.get("type").and_then(Value::as_str)? {
        "event_msg" => {
            if payload.get("type").and_then(Value::as_str) != Some("user_message") {
                return None;
            }
            let text = payload.get("message").and_then(Value::as_str)?.trim();
            (!text.is_empty()).then(|| UserText::Typed(text.to_string()))
        }
        "response_item" => {
            if payload.get("type").and_then(Value::as_str) != Some("message")
                || payload.get("role").and_then(Value::as_str) != Some("user")
            {
                return None;
            }
            let text: String = payload
                .get("content")?
                .as_array()?
                .iter()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("input_text"))
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            let text = text.trim();
            // Injected context (plugin lists, AGENTS.md, env blocks) arrives
            // as user-role messages wrapped in XML-ish tags — not a prompt.
            (!text.is_empty() && !text.starts_with('<'))
                .then(|| UserText::ResponseItem(text.to_string()))
        }
        _ => None,
    }
}

/// First line, capped to ~500 chars. Char-based, never byte-sliced (repo
/// rule: prompts are arbitrary UTF-8).
fn clip_prompt(text: &str) -> String {
    let capped: String = text.chars().take(500).collect();
    capped.lines().next().unwrap_or("").trim().to_string()
}

// ---------------------------------------------------------------------------
// Rollout metadata
// ---------------------------------------------------------------------------

/// Whether a rollout belongs to a one-shot `codex exec` run. Those finish for
/// good on their single `Stop`, so the shim maps it to `ended` instead of
/// leaving a "paused" session nobody will come back to. Reads only the first
/// line (the `session_meta` record).
pub fn rollout_is_exec(transcript_path: &str) -> bool {
    let Ok(file) = File::open(transcript_path) else {
        return false;
    };
    let mut first_line = String::new();
    if BufReader::new(file).read_line(&mut first_line).is_err() {
        return false;
    }
    session_meta_is_exec(&first_line)
}

fn session_meta_is_exec(line: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    if v.get("type").and_then(Value::as_str) != Some("session_meta") {
        return false;
    }
    let Some(payload) = v.get("payload") else {
        return false;
    };
    payload.get("source").and_then(Value::as_str) == Some("exec")
        || payload.get("originator").and_then(Value::as_str) == Some("codex_exec")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capacity_parser_is_bounded_and_waits_for_complete_exact_terminal_records() {
        let rollout = tempfile::NamedTempFile::new().unwrap();
        // Old state files need neither capacity nor rollout-tracking fields.
        let mut state: crate::state::HookState = serde_json::from_value(serde_json::json!({
            "sessions":{"chat":{"status":"active", "last_updated":"2026-10-22T10:00:00Z",
                "harness":"codex"}}
        }))
        .unwrap();
        assert!(monitor_turn(
            &mut state,
            "chat",
            &serde_json::json!({
                "hook_event_name":"UserPromptSubmit", "turn_id":"turn", "transcript_path":rollout.path()
            })
        ));
        let terminal = serde_json::json!({"type":"event_msg", "timestamp":"2026-10-22T10:00:00Z",
            "payload":{"type":"task_complete", "root_turn_id":"turn",
                "error":{"codex_error_info":"server_overloaded"}}})
        .to_string();
        let mut contents = "x".repeat(256 * 1024 + 10) + "\nnot json\n" + &terminal;
        std::fs::write(rollout.path(), &contents).unwrap();
        assert!(reconcile_rollouts(&mut state));
        assert_eq!(state.codex_turns["chat"].offset, 256 * 1024);
        assert!(state.capacity_alert.is_none());
        assert!(reconcile_rollouts(&mut state));
        assert!(state.capacity_alert.is_none());
        contents.push('\n');
        std::fs::write(rollout.path(), &contents).unwrap();
        assert!(reconcile_rollouts(&mut state));
        assert!(state.sessions["chat"].is_codex_capacity());
        assert_eq!(state.capacity_alert.as_ref().unwrap().id, "chat:turn");
        assert!(!reconcile_rollouts(&mut state));
        let alert = state.capacity_alert.clone();
        // Truncation cannot prove a new generation or clear an existing warning.
        std::fs::write(rollout.path(), "").unwrap();
        assert!(!reconcile_rollouts(&mut state));
        assert!(state.sessions["chat"].is_codex_capacity());
        assert_eq!(state.capacity_alert, alert);
    }

    #[test]
    fn a_turn_keeps_its_exact_transcript_and_newest_alert_wins_across_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::state::HookState::default();
        for (id, timestamp) in [
            ("fresh", "2026-10-22T10:00:00Z"),
            ("old", "2026-10-22T09:00:00Z"),
        ] {
            let path = dir.path().join(id);
            std::fs::write(&path, "").unwrap();
            state.sessions.insert(
                id.into(),
                serde_json::from_value(serde_json::json!({
                    "status":"active", "last_updated":timestamp, "harness":"codex"
                }))
                .unwrap(),
            );
            assert!(monitor_turn(
                &mut state,
                id,
                &serde_json::json!({
                    "hook_event_name":"UserPromptSubmit", "turn_id":"turn", "transcript_path":path
                })
            ));
            let other = dir.path().join(format!("{id}-other"));
            std::fs::write(&other, "").unwrap();
            assert!(!monitor_turn(
                &mut state,
                id,
                &serde_json::json!({
                    "hook_event_name":"Stop", "turn_id":"turn", "transcript_path":other
                })
            ));
            assert_eq!(
                state.codex_turns[id].transcript_path,
                path.to_string_lossy()
            );
            std::fs::write(
                &path,
                serde_json::json!({"type":"event_msg", "timestamp":timestamp,
                "payload":{"type":"task_complete", "turn_id":"turn",
                    "error":{"codex_error_info":"server_overloaded"}}})
                .to_string()
                    + "\n",
            )
            .unwrap();
        }
        assert!(reconcile_rollouts(&mut state));
        assert_eq!(state.capacity_alert.as_ref().unwrap().id, "fresh:turn");
        assert!(state
            .sessions
            .values()
            .all(crate::state::SessionStatus::is_codex_capacity));
    }

    #[test]
    fn question_expiry_keeps_the_newest_terminal_across_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::state::HookState::default();
        for (id, timestamp) in [
            ("fresh", "2026-10-21T10:00:00Z"),
            ("old", "2026-10-21T09:00:00Z"),
        ] {
            let path = dir.path().join(id);
            std::fs::write(
                &path,
                serde_json::json!({"type":"event_msg", "timestamp":timestamp,
                "payload":{"type":"task_complete", "turn_id":"turn"}})
                .to_string()
                    + "\n",
            )
            .unwrap();
            state.sessions.insert(
                id.into(),
                serde_json::from_value(serde_json::json!({
                    "status":"needs_help", "last_updated":timestamp, "harness":"codex",
                    "notification_type":"codex_question_async:call"
                }))
                .unwrap(),
            );
            state.codex_questions.insert(
                id.into(),
                PendingQuestion {
                    turn_id: "turn".into(),
                    call_id: "call".into(),
                    transcript_path: path.to_string_lossy().into_owned(),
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
        }
        assert!(reconcile_questions(&mut state));
        assert_eq!(
            state.sessions["fresh"].question_skipped_at.as_deref(),
            Some("2026-10-21T10:00:00Z")
        );
        assert_eq!(
            state.sessions["old"].question_skipped_at.as_deref(),
            Some("2026-10-21T09:00:00Z")
        );
        assert_eq!(
            state.question_expiry.as_ref().unwrap().id,
            "fresh:turn:call"
        );
        let path = dir.path().join("fresh");
        let append = |record: Value| {
            use std::io::Write;
            writeln!(
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(&path)
                    .unwrap(),
                "{record}"
            )
            .unwrap();
        };
        for record in [
            serde_json::json!({"type":"event_msg", "timestamp":"2026-10-21T10:01:00Z", "payload":{"type":"agent_message", "message":"working"}}),
            serde_json::json!({"type":"response_item", "timestamp":"2026-10-21T10:01:00Z", "payload":{"type":"message", "role":"user", "content":[{"type":"input_text", "text":"<environment>injected</environment>"}]}}),
            serde_json::json!({"type":"event_msg", "timestamp":"2026-10-21T09:59:00Z", "payload":{"type":"user_message", "message":"older user prompt"}}),
        ] {
            append(record);
            reconcile_questions(&mut state);
            assert!(state.sessions["fresh"].question_skipped_at.is_some());
        }
        append(
            serde_json::json!({"type":"event_msg", "timestamp":"2026-10-21T10:02:00Z", "payload":{"type":"user_message", "message":"same-turn follow-up"}}),
        );
        assert!(reconcile_questions(&mut state));
        assert!(state.sessions["fresh"].question_skipped_at.is_none());
        assert!(state.sessions["old"].question_skipped_at.is_some());
        state.sessions.get_mut("fresh").unwrap().question_skipped_at =
            Some("2026-10-21T10:03:00Z".into());
        let status = state.sessions["fresh"].status.clone();
        append(
            serde_json::json!({"type":"event_msg", "timestamp":"2026-10-21T10:04:00Z", "payload":{"type":"user_message", "message":"", "images":["image.png"]}}),
        );
        assert!(reconcile_questions(&mut state));
        assert!(state.sessions["fresh"].question_skipped_at.is_none());
        assert_eq!(state.sessions["fresh"].status, status);
        let mut restarted = serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
        reconcile_rollouts(&mut restarted);
        assert!(restarted.sessions["fresh"].question_skipped_at.is_none());
        assert_eq!(
            restarted.question_expiry.as_ref().unwrap().id,
            "fresh:turn:call"
        );
        // A terminal and a later prompt can arrive in the same polling batch.
        let pending = restarted.codex_questions.get_mut("fresh").unwrap();
        pending.offset = 0;
        pending.terminal_at = None;
        pending.latest_user_at = None;
        reconcile_questions(&mut restarted);
        assert!(restarted.sessions["fresh"].question_skipped_at.is_none());
    }

    #[test]
    fn question_parser_bounds_work_and_requires_exact_terminal_evidence() {
        let rollout = tempfile::NamedTempFile::new().unwrap();
        let mut pending = PendingQuestion {
            turn_id: "turn".into(),
            call_id: "call".into(),
            transcript_path: rollout.path().to_string_lossy().into_owned(),
            offset: 0,
            created_offset: 0,
            accepted: false,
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
        };
        let mut contents = "x".repeat(300 * 1024) + "\n";
        for (turn, timestamp) in [
            ("old", Some("2026-10-21T10:00:00Z")),
            ("turn", None),
            ("turn", Some("unknown")),
        ] {
            contents += &(serde_json::json!({"type":"event_msg", "timestamp":timestamp,
                "payload":{"type":"task_complete", "turn_id":turn}})
            .to_string()
                + "\n");
        }
        std::fs::write(rollout.path(), &contents).unwrap();
        assert!(question_resolution(&mut pending).is_none());
        assert_eq!(pending.offset, 256 * 1024);
        assert!(question_resolution(&mut pending).is_none());
        assert_eq!(pending.offset, contents.len() as u64);
        contents += &(serde_json::json!({"type":"response_item", "payload":{
            "type":"function_call_output", "call_id":"call", "output":"{\"accepted\":true}"
        }})
        .to_string()
            + "\n");
        contents += &(serde_json::json!({"type":"event_msg", "timestamp":"2026-10-21T10:00:00Z",
            "payload":{"type":"task_complete", "turn_id":"turn"}})
        .to_string()
            + "\n");
        std::fs::write(rollout.path(), &contents).unwrap();
        assert!(matches!(
            question_resolution(&mut pending),
            Some(QuestionResolution::Terminal(_))
        ));
        assert!(pending.accepted);
        let answer = serde_json::json!({"questionItemId": "[\"request_user_input_async\",\"call\",0]", "answer":"yes"});
        let reply = format!(
            "<send_user_message_question_reply>{answer}</send_user_message_question_reply>"
        );
        record_question_answers(&mut pending, &format!("Example: {reply}"));
        assert!(pending.answered.is_empty());
        record_question_answers(&mut pending, &format!("  {reply}\n"));
        assert_eq!(pending.answered, vec![0]);
    }

    // Real line shapes captured from a Codex 0.144/0.145 install.
    const EVENT_USER: &str = r#"{"timestamp":"2026-07-20T13:08:52.681Z","type":"event_msg","payload":{"type":"user_message","client_id":"0bd480da","message":"how does codex differ from claude code?\n","images":[]}}"#;
    const ITEM_INJECTED: &str = r#"{"timestamp":"2026-07-20T13:08:52.675Z","type":"response_item","payload":{"type":"message","id":"msg_1","role":"user","content":[{"type":"input_text","text":"<recommended_plugins>\nplugin list here\n</recommended_plugins>"}]}}"#;
    const ITEM_TYPED: &str = r#"{"timestamp":"2026-07-20T13:08:52.681Z","type":"response_item","payload":{"type":"message","id":"msg_2","role":"user","content":[{"type":"input_text","text":"fix the flaky test in ota.rs"}]}}"#;

    #[test]
    fn rollout_names_prefer_typed_prompts_and_ignore_injected_context() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        for (lines, expected) in [
            (vec![ITEM_INJECTED, "not json"], None),
            (
                vec![ITEM_INJECTED, ITEM_TYPED],
                Some("fix the flaky test in ota.rs"),
            ),
            (
                vec![ITEM_INJECTED, ITEM_TYPED, EVENT_USER],
                Some("how does codex differ from claude code?"),
            ),
        ] {
            std::fs::write(&path, lines.join("\n")).unwrap();

            assert_eq!(
                first_user_message(path.to_str().unwrap()).as_deref(),
                expected
            );
        }
    }

    #[test]
    fn rollout_prompt_titles_use_the_first_line_with_a_unicode_safe_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rollout.jsonl");
        for (prompt, expected) in [
            ("fix this\nand that".into(), "fix this".into()),
            ("日".repeat(600), "日".repeat(500)),
        ] {
            std::fs::write(
                &path,
                serde_json::json!({
                    "type": "event_msg", "payload": {"type": "user_message", "message": prompt}
                })
                .to_string(),
            )
            .unwrap();

            assert_eq!(first_user_message(path.to_str().unwrap()), Some(expected));
        }
    }

    #[test]
    fn hooks_merge_preserves_foreign_groups_in_place() {
        // Real-world shape: the user's own PermissionRequest hook at index 0.
        // Ours appends after it; Codex keys hook trust by position, so the
        // foreign group must never move.
        let mut hooks = serde_json::json!({
            "PermissionRequest": [
                { "hooks": [{ "type": "command",
                              "command": "~/.claude/scripts/permission-hook.sh",
                              "timeout": 600 }] }
            ],
            "Stop": [
                { "hooks": [{ "type": "command",
                              "command": "\"/installed/path/broglow\" codex-hook" }] }
            ],

        });
        let obj = hooks.as_object_mut().unwrap();
        let group = serde_json::json!({
            "hooks": [{ "type": "command", "command": "\"/new/broglow\" codex-hook" }]
        });
        for event in HOOK_EVENTS {
            let entry = obj
                .entry(event.to_string())
                .or_insert_with(|| serde_json::json!([]));
            upsert_broglow_group(entry.as_array_mut().unwrap(), &group);
        }

        let pr = obj["PermissionRequest"].as_array().unwrap();
        assert_eq!(pr.len(), 2);
        assert_eq!(
            pr[0]["hooks"][0]["command"],
            "~/.claude/scripts/permission-hook.sh"
        );
        assert_eq!(pr[1], group);
        // An existing BroGlow registration is refreshed in place, not duplicated.
        let stop = obj["Stop"].as_array().unwrap();
        assert_eq!(stop.len(), 1);
        assert_eq!(stop[0], group);
    }

    #[test]
    fn broglow_commands_recognized_foreign_ones_not() {
        assert!(command_is_broglow(
            "\"/Users/x/.cargo/bin/broglow\" codex-hook"
        ));
        assert!(command_is_broglow("broglow hook")); // Claude hook backend
        assert!(command_is_broglow("\"C:\\bin\\broglow.exe\" codex-hook"));
        assert!(!command_is_broglow("~/.claude/scripts/permission-hook.sh"));
        assert!(!command_is_broglow("\"/usr/bin/broglow\" led"));
        // A foreign binary whose name merely *ends* in "broglow" is not
        // ours — a bare suffix match would strip someone else's hook.
        assert!(!command_is_broglow("/usr/bin/my-broglow codex-hook"));
        assert!(!command_is_broglow("\"/opt/not-broglow\" hook"));
        assert!(!command_is_broglow("notbroglow codex-hook"));
        for cmd in [
            "echo /bin/broglow hook",
            "\"/bin/broglow\"hook",
            "broglow hook && other",
            "broglow-helper hook",
        ] {
            assert!(!command_is_broglow(cmd), "{cmd}");
        }
    }

    #[test]
    fn removal_never_shifts_a_foreign_groups_position() {
        let foreign = serde_json::json!({
            "hooks": [{ "type": "command", "command": "./their-hook.sh" }]
        });
        let ours = serde_json::json!({
            "hooks": [{ "type": "command", "command": "\"/x/broglow\" codex-hook" }]
        });

        // Ours in front of a foreign group: neutralized in place, so the
        // foreign group keeps index 1 (its trust key encodes the position).
        let mut groups = vec![ours.clone(), foreign.clone()];
        assert!(remove_broglow_groups(&mut groups));
        assert_eq!(groups.len(), 2);
        assert!(group_is_placeholder(&groups[0]));
        assert_eq!(groups[1], foreign);

        // A later reinstall fills the placeholder slot instead of appending,
        // so the foreign group *still* hasn't moved.
        upsert_broglow_group(&mut groups, &ours);
        assert_eq!(groups[0], ours);
        assert_eq!(groups[1], foreign);

        // Ours on the tail: plain removal, nothing shifts.
        let mut groups = vec![foreign.clone(), ours.clone()];
        assert!(remove_broglow_groups(&mut groups));
        assert_eq!(groups, vec![foreign.clone()]);

        // Only ours: the array empties (the caller then drops the event key).
        let mut groups = vec![ours.clone()];
        assert!(remove_broglow_groups(&mut groups));
        assert!(groups.is_empty());

        // Nothing of ours: untouched, and reported as such.
        let mut groups = vec![foreign.clone()];
        assert!(!remove_broglow_groups(&mut groups));
        assert_eq!(groups, vec![foreign]);
    }
}
