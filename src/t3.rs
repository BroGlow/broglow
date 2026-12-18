//! T3 Code's v2 projections are the source of truth; this adapter never writes
//! its database or configuration. A deferred read transaction includes WAL data.

#[path = "t3_remote.rs"]
mod remote;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::state::{CapacityAlert, HookState, QuestionExpiry, SessionStatus, Status, TerminalInfo};

const POLL_INTERVAL: Duration = Duration::from_secs(2);
// Budget for expensive per-thread SQLite detail queries in one poll.
const MAX_THREADS: usize = 2048;
const MAX_NATIVE_SESSIONS: usize = 16384;
const PREFIX: &str = "orchestration_v2_projection_";

/// Kept independently of displayed sessions so dismissal and retention survive
/// polls and app restarts. A thread rename is deliberately not activity.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Tracking {
    #[serde(default)]
    pub source: String,
    pub activity: String,
    pub dismissed: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    settled: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    snoozed: bool,
    /// Keep a failure already seen during snooze from alerting on wake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snoozed_capacity_id: Option<String>,
    /// Keep this cutoff after unarchiving until a new user message arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archived_at: Option<String>,
    // Omitted from the active list, but still awaiting an archive lookup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    missing_since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_at: Option<String>,
    // On the local @providers record, the start of continuous observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    online_since: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_sessions: Vec<ProviderSession>,
    // Stored only on the source's @providers record. The tray and a dashboard
    // may share state while monitoring different T3 homes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    reader_pids: Vec<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question_skipped_id: Option<String>,
}

impl Tracking {
    pub(crate) fn online_peer(&self) -> bool {
        remote::is_remote_source(&self.source) && self.offline_at.is_none()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct ProviderSession {
    pub harness: String,
    pub id: String,
}

#[derive(Clone)]
struct Source {
    home: PathBuf,
    state_dir: &'static str,
    key: String,
    bundle: &'static str,
    owner_pid: Option<u32>,
}

impl Source {
    fn new(home: PathBuf) -> Self {
        let canonical = home.canonicalize().unwrap_or_else(|_| home.clone());
        // Stable across processes and Rust upgrades, unlike DefaultHasher.
        let key = stable_hash(canonical.to_string_lossy().as_bytes());
        let bundle = if home.file_name().is_some_and(|name| name == ".t3-yandex") {
            "ru.yandex.t3code"
        } else {
            "com.t3tools.t3code"
        };
        Self {
            home,
            state_dir: "userdata",
            key: format!("t3code:{key:016x}:"),
            bundle,
            owner_pid: None,
        }
    }

    fn data(&self) -> PathBuf {
        self.home.join(self.state_dir)
    }

    fn development(mut self) -> Self {
        self.state_dir = "dev";
        let data = self.data().canonicalize().unwrap_or_else(|_| self.data());
        self.key = format!(
            "t3code:{:016x}:",
            stable_hash(data.to_string_lossy().as_bytes())
        );
        self.bundle = "com.t3tools.t3code.dev";
        self
    }
}

fn sources() -> Vec<Source> {
    let mut paths = Vec::new();
    if let Some(home) = std::env::var_os("T3CODE_HOME").filter(|h| !h.is_empty()) {
        return vec![Source::new(PathBuf::from(home))];
    }
    if let Some(home) = dirs::home_dir() {
        paths.extend([home.join(".t3-yandex"), home.join(".t3")]);
    }
    let mut seen = HashSet::new();
    let mut data_dirs = HashSet::new();
    let mut candidates: Vec<_> = paths
        .into_iter()
        .map(Source::new)
        .flat_map(|source| [source.clone(), source.development()])
        .collect();
    // Prefer the real installation over a symlink so app identity and
    // dismissal history stay stable when another distribution adds an alias.
    candidates.sort_by_key(|s| s.home.is_symlink() || s.data().is_symlink());
    candidates
        .into_iter()
        .filter(|source| seen.insert(source.key.clone()))
        .filter(|source| {
            data_dirs.insert(
                source
                    .data()
                    .canonicalize()
                    .unwrap_or_else(|_| source.data()),
            )
        })
        .collect()
}

pub fn detected() -> bool {
    sources()
        .iter()
        .any(|source| source.data().join("statev2.sqlite").is_file())
}

/// T3 needs no hooks, plugins, or changes to its settings.
pub fn install() -> anyhow::Result<()> {
    Ok(())
}

pub fn uninstall() -> anyhow::Result<()> {
    Ok(())
}

#[derive(Deserialize)]
struct RuntimeState {
    version: u32,
    pid: u32,
    #[serde(rename = "serverVersion")]
    server_version: Option<String>,
}

fn runtime(source: &Source) -> anyhow::Result<Option<RuntimeState>> {
    let bytes = match std::fs::read(source.data().join("server-runtime.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let runtime: RuntimeState = serde_json::from_slice(&bytes)?;
    anyhow::ensure!(
        runtime.version == 1 && runtime.pid > 0,
        "unknown T3 runtime state"
    );
    Ok(crate::terminal::is_alive(runtime.pid).then_some(runtime))
}

#[derive(Clone, Default, PartialEq, Eq)]
struct Snapshot {
    source: String,
    online: bool,
    threads: Vec<Thread>,
    settled_threads: HashSet<String>,
    archived_threads: HashMap<String, String>,
    deleted_threads: HashSet<String>,
    unreadable_threads: HashSet<String>,
    // On large local databases, skip this many lower-priority rows next time.
    next_offset: usize,
    unchecked_threads: HashSet<String>,
    provider_sessions: Vec<ProviderSession>,
}

#[derive(Clone, PartialEq, Eq)]
struct Thread {
    id: String,
    activity: String,
    session: SessionStatus,
    question_expiry: Option<QuestionExpiry>,
    capacity_alert: Option<CapacityAlert>,
    latest_user_at: Option<String>,
    snoozed_until: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct Cache {
    last_attempt: Option<Instant>,
    sources: HashMap<String, CachedSource>,
    applied: Option<Applied>,
}

/// Only a successful, complete poll establishes a reusable baseline. A
/// snooze can end (or the clock can move back) without a new SQLite commit.
struct Applied {
    state: crate::state::StateKey,
    sources: Vec<(String, bool)>,
    at: DateTime<Utc>,
}

impl Applied {
    fn current(&self, snapshots: &[Arc<Snapshot>], now: DateTime<Utc>) -> bool {
        self.sources.len() == snapshots.len()
            && self
                .sources
                .iter()
                .zip(snapshots)
                .all(|((key, online), snapshot)| {
                    key == &snapshot.source
                        && *online == snapshot.online
                        && snapshot.threads.iter().all(|thread| {
                            thread
                                .snoozed_until
                                .is_none_or(|until| (until > self.at) == (until > now))
                        })
                })
            && std::fs::read_to_string(crate::state::state_file_path()).is_ok_and(|contents| {
                self.state
                    .matches(&contents, crate::config::read_config().done_sessions, now)
            })
    }
}

struct CachedSource {
    stamp: Vec<Option<FileStamp>>,
    snapshot: Arc<Snapshot>,
    journal: Option<Journal>,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
static POLLING: AtomicBool = AtomicBool::new(false);
static LAST_COMPLETE_SCAN_US: AtomicI64 = AtomicI64::new(0);

/// Sample before reading state.json. A poll that publishes its provider IDs
/// during the read cannot make an older snapshot safe to display.
pub fn last_complete_scan() -> Option<DateTime<Utc>> {
    match LAST_COMPLETE_SCAN_US.load(Ordering::Acquire) {
        0 => None,
        micros => DateTime::from_timestamp_micros(micros),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(not(unix))]
    created: Option<SystemTime>,
}

impl FileStamp {
    fn same_file(&self, other: &Self) -> bool {
        #[cfg(unix)]
        {
            self.identity == other.identity
        }
        #[cfg(not(unix))]
        {
            self.created.is_some() && self.created == other.created
        }
    }
}

fn file_stamp(path: &Path) -> std::io::Result<Option<FileStamp>> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let metadata = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(Some(FileStamp {
        len: metadata.len(),
        modified: metadata.modified()?,
        #[cfg(unix)]
        identity: (metadata.dev(), metadata.ino()),
        #[cfg(not(unix))]
        created: metadata.created().ok(),
    }))
}

/// Readers may run on several tray/LED threads. Neither the polling mutex nor
/// the shared state lock is ever waited on; skipped state writes retry later.
pub fn refresh() {
    remote::refresh();
    if POLLING.load(Ordering::Relaxed) {
        return;
    }
    let Ok(guard) = CACHE.try_lock() else {
        return;
    };
    if guard.as_ref().is_some_and(|cache| {
        cache
            .last_attempt
            .is_some_and(|last| last.elapsed() < POLL_INTERVAL)
    }) {
        return;
    }
    drop(guard);
    if POLLING
        .compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed)
        .is_err()
    {
        return;
    }
    if std::thread::Builder::new()
        .name("broglow-t3".into())
        .spawn(|| {
            poll_sources();
            POLLING.store(false, Ordering::Relaxed);
        })
        .is_err()
    {
        POLLING.store(false, Ordering::Relaxed);
    }
}

fn poll_sources() {
    let Ok(mut guard) = CACHE.try_lock() else {
        return;
    };
    let cache = guard.get_or_insert_with(Cache::default);
    if cache
        .last_attempt
        .is_some_and(|last| last.elapsed() < POLL_INTERVAL)
    {
        return;
    }
    cache.last_attempt = Some(Instant::now());
    let mut snapshots = Vec::new();
    let mut queried = Vec::new();
    let started = Utc::now().timestamp_micros();
    let selected = sources();
    let selected_keys: Vec<_> = selected.iter().map(|source| source.key.clone()).collect();
    cache.sources.retain(|key, _| selected_keys.contains(key));
    for mut source in selected {
        let runtime = match runtime(&source) {
            Ok(Some(runtime)) => runtime,
            Ok(None) => {
                snapshots.push(Arc::new(Snapshot {
                    source: source.key,
                    ..Default::default()
                }));
                continue;
            }
            Err(_) => continue,
        };
        source.owner_pid = Some(runtime.pid);
        if source.state_dir != "dev"
            && runtime
                .server_version
                .as_deref()
                .is_some_and(|version| version.contains("yandex"))
        {
            source.bundle = "ru.yandex.t3code";
        }
        let Ok(stamp) = [
            "statev2.sqlite",
            "statev2.sqlite-wal",
            "environment-id",
            "server-runtime.json",
        ]
        .into_iter()
        .map(|file| file_stamp(&source.data().join(file)))
        .collect::<std::io::Result<Vec<_>>>() else {
            continue;
        };
        let cached = cache.sources.get(&source.key);
        let unchanged = cached.filter(|cached| cached.stamp == stamp);
        if let Some(cached) = unchanged.filter(|c| c.snapshot.unreadable_threads.is_empty()) {
            snapshots.push(Arc::clone(&cached.snapshot));
            continue;
        }
        // Missing, corrupt, busy and unknown schemas leave the last good state.
        let offset = cached.map_or(0, |c| c.snapshot.next_offset);
        // A WAL checkpoint touches the main file too. Invalidate the
        // journal on replacement, server restart or a new focus environment.
        let baseline = cached.filter(|old| {
            old.stamp[0]
                .as_ref()
                .zip(stamp[0].as_ref())
                .is_some_and(|(a, b)| a.same_file(b))
                && old.stamp[2..] == stamp[2..]
        });
        if let Ok((snapshot, journal)) = read_source_batch(
            &source,
            unchanged.map(|c| c.snapshot.as_ref()),
            offset,
            baseline,
        ) {
            let snapshot = Arc::new(snapshot);
            snapshots.push(Arc::clone(&snapshot));
            queried.push((
                source.key,
                CachedSource {
                    stamp,
                    snapshot,
                    journal,
                },
            ));
        }
    }
    let complete = snapshots.len() == selected_keys.len();
    let now = Utc::now();
    // A WAL write may belong to another part of T3. Compare the entire
    // projection, including hidden threads and provider IDs, before skipping.
    let unchanged = complete
        && queried.iter().all(|(key, next)| {
            cache
                .sources
                .get(key)
                .is_some_and(|old| old.snapshot == next.snapshot)
        })
        && cache
            .applied
            .as_ref()
            .is_some_and(|last| last.current(&snapshots, now));
    if !unchanged {
        cache.applied = None;
        if snapshots.iter().all(|snapshot| !snapshot.online)
            && !std::fs::read(crate::state::state_file_path())
                .ok()
                .and_then(|bytes| serde_json::from_slice::<HookState>(&bytes).ok())
                .is_some_and(|state| !state.t3_threads.is_empty())
        {
            if complete {
                LAST_COMPLETE_SCAN_US.store(started, Ordering::Release);
            }
            return;
        }
        // Re-read under the writer lock. A hook may have changed state
        // since the optimistic comparison, or may still own the lock.
        let Ok(Some(updated)) = crate::hook::try_update_state(|state| {
            let updated = apply_snapshots_at(state, snapshots.iter().map(Arc::as_ref), now);
            retire_unselected_sources(state, &selected_keys) || updated
        }) else {
            return;
        };
        // Recheck other readers' liveness even without database writes.
        if complete
            && updated
                .state
                .t3_threads
                .values()
                .all(|t| t.reader_pids.iter().all(|pid| *pid == std::process::id()))
        {
            cache.applied = Some(Applied {
                state: crate::state::StateKey::new(updated.contents, &updated.state, updated.keep),
                sources: snapshots
                    .iter()
                    .map(|s| (s.source.clone(), s.online))
                    .collect(),
                at: now,
            });
        }
    }
    if complete {
        LAST_COMPLETE_SCAN_US.store(started, Ordering::Release);
    }
    cache.sources.extend(queried);
}

fn open_projection(path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    connection.busy_timeout(Duration::ZERO)?;
    // With STAT4, binding each new thread ID can recompile even a cached
    // statement. Keep plans stable for this read-only snapshot connection.
    connection.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG,
        true,
    )?;
    Ok(connection)
}

/// Only use the v2 event log as an invalidation index. Status still comes
/// from the projections in the very same SQLite read transaction.
struct Journal {
    sequence: i64,
    event_id: String,
    full_read: Instant,
    visible_providers: Vec<ProviderSession>,
}

impl Journal {
    fn head(db: &Connection) -> Option<(i64, String)> {
        db.query_row(
            "SELECT m.last_sequence, e.event_id
             FROM orchestration_v2_projection_metadata m
             JOIN orchestration_events e ON e.sequence = m.last_sequence
             WHERE m.projection_name = 'thread-projections' AND m.schema_version = 2
               AND e.sequence = (SELECT max(sequence) FROM orchestration_events)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
    }

    fn start(db: &Connection, snapshot: &Snapshot) -> Option<Self> {
        if snapshot.threads.is_empty()
            || snapshot.threads.len() > MAX_THREADS
            || !snapshot.unreadable_threads.is_empty()
        {
            return None;
        }
        let (sequence, event_id) = Self::head(db)?;
        Some(Self {
            sequence,
            event_id,
            full_read: Instant::now(),
            visible_providers: visible_providers(db, snapshot)?,
        })
    }

    fn refresh(
        &self,
        db: &Connection,
        source: &Source,
        previous: &Snapshot,
    ) -> Option<(Snapshot, Self)> {
        // Fall back for a rebuild, pruning, a large burst, or an unexplained
        // write. Bound reuse even during a continuous stream of events.
        let (sequence, event_id) = Self::head(db)?;
        if self.full_read.elapsed() >= Duration::from_secs(60)
            || !(1..=4096).contains(&sequence.checked_sub(self.sequence)?)
        {
            return None;
        }
        let mut statement = db
            .prepare(
                "SELECT sequence, event_id, aggregate_kind, application_event_version, stream_id
             FROM orchestration_events WHERE sequence BETWEEN ?1 AND ?2 ORDER BY sequence",
            )
            .ok()?;
        let mut rows = statement.query([self.sequence, sequence]).ok()?;
        let anchor = rows.next().ok()??;
        if anchor.get::<_, i64>(0).ok()? != self.sequence
            || anchor.get::<_, String>(1).ok()? != self.event_id
        {
            return None;
        }
        // Keep the entire previous roster for a membership check. A missing
        // value means the thread must be read again, even after repeated events.
        let mut roster: HashMap<_, _> = previous
            .threads
            .iter()
            .map(|t| (t.id.as_str(), Some(t)))
            .collect();
        for expected in self.sequence + 1..=sequence {
            let row = rows.next().ok()??;
            if row.get::<_, i64>(0).ok()? != expected
                || row.get::<_, String>(2).ok()? != "thread"
                || row.get::<_, i64>(3).ok()? != 2
            {
                return None;
            }
            // New, hidden and archived threads can change global ownership
            // and settlement. Only accelerate activity within the live list.
            let id = format!("{}{}", source.key, row.get::<_, String>(4).ok()?);
            *roster.get_mut(id.as_str())? = None;
        }
        let mut next = Snapshot {
            source: source.key.clone(),
            ..Default::default()
        };
        read_visible(db, source, &mut next, None, 0, &roster).ok()?;
        if next.threads.len() != roster.len()
            || !next.unreadable_threads.is_empty()
            || next
                .threads
                .iter()
                .any(|t| !roster.contains_key(t.id.as_str()))
        {
            return None;
        }
        let visible_providers = visible_providers(db, &next)?;
        if visible_providers != self.visible_providers {
            return None;
        }
        Some((
            Snapshot {
                threads: next.threads,
                ..previous.clone()
            },
            Self {
                sequence,
                event_id,
                full_read: self.full_read,
                visible_providers,
            },
        ))
    }
}

fn visible_providers(db: &Connection, snapshot: &Snapshot) -> Option<Vec<ProviderSession>> {
    let ids = snapshot
        .threads
        .iter()
        .map(|t| t.id.strip_prefix(&snapshot.source))
        .collect::<Option<Vec<_>>>()?;
    native_sessions(db, Some(&serde_json::to_string(&ids).ok()?)).ok()
}

fn read_source_batch(
    source: &Source,
    unchanged: Option<&Snapshot>,
    offset: usize,
    baseline: Option<&CachedSource>,
) -> anyhow::Result<(Snapshot, Option<Journal>)> {
    let path = source.data().join("statev2.sqlite");
    let mut connection = open_projection(&path)?;
    let transaction = connection.transaction()?;
    let delta = baseline.and_then(|old| {
        old.journal
            .as_ref()?
            .refresh(&transaction, source, &old.snapshot)
    });
    let result = if let Some((snapshot, journal)) = delta {
        (snapshot, Some(journal))
    } else {
        let snapshot = read_snapshot_batch(&transaction, source, unchanged, offset)?;
        let journal = Journal::start(&transaction, &snapshot);
        (snapshot, journal)
    };
    transaction.rollback()?;
    Ok(result)
}

const SETTLEMENT: &str =
    "CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.settledOverride') END";

fn read_snapshot_batch(
    connection: &Connection,
    source: &Source,
    unchanged: Option<&Snapshot>,
    offset: usize,
) -> anyhow::Result<Snapshot> {
    let mut snapshot = Snapshot {
        source: source.key.clone(),
        online: true,
        provider_sessions: native_sessions(connection, None)?,
        ..Default::default()
    };
    // Match T3's partial expression index exactly. Ordering by its leading
    // columns lets SQLite read settlement from the index without decoding
    // every historical payload. Older schemas can execute the same SQL.
    let mut hidden = connection.prepare(&format!(
        "SELECT thread_id, archived_at, deleted_at IS NOT NULL FROM {PREFIX}threads
         WHERE archived_at IS NOT NULL OR deleted_at IS NOT NULL
         UNION ALL
         SELECT thread_id, NULL, 0 FROM (
            SELECT thread_id FROM {PREFIX}threads
            WHERE archived_at IS NULL AND deleted_at IS NULL AND {SETTLEMENT} = 'settled'
            ORDER BY updated_at, thread_id
         )"
    ))?;
    for row in hidden.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, bool>(2)?,
        ))
    })? {
        let (id, archived_at, deleted) = row?;
        let id = format!("{}{id}", source.key);
        if deleted {
            snapshot.deleted_threads.insert(id);
        } else if let Some(at) = archived_at {
            snapshot.archived_threads.insert(id, at);
        } else {
            snapshot.settled_threads.insert(id);
        }
    }
    read_visible(
        connection,
        source,
        &mut snapshot,
        unchanged,
        offset,
        &HashMap::new(),
    )?;
    Ok(snapshot)
}

fn read_visible(
    connection: &Connection,
    source: &Source,
    snapshot: &mut Snapshot,
    unchanged: Option<&Snapshot>,
    offset: usize,
    reuse: &HashMap<&str, Option<&Thread>>,
) -> anyhow::Result<()> {
    let environment = std::fs::read_to_string(source.data().join("environment-id"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| plain_id(s));
    // Imported history carries native references before any T3 work exists.
    let silent = silent_run("r");
    let sql = format!(
        "SELECT t.thread_id, t.title, t.created_at, p.workspace_root,
                json_extract(t.payload_json, '$.worktreePath'),
                json_extract(t.payload_json, '$.snoozedUntil'),
                json_extract(t.payload_json, '$.snoozedAt'),
                CASE WHEN json_extract(t.payload_json, '$.snoozedUntil') IS NOT NULL
                     THEN EXISTS (SELECT 1 FROM json_each(t.payload_json, '$.guestShare.messages') guest
                                  WHERE json_extract(guest.value, '$.status') = 'pending')
                     ELSE 0 END
         FROM {PREFIX}threads t
         JOIN projection_projects p ON p.project_id = t.project_id
         WHERE t.thread_id IN (
             SELECT thread_id FROM {PREFIX}threads
             WHERE archived_at IS NULL AND deleted_at IS NULL AND {SETTLEMENT} IS NOT 'settled'
             ORDER BY updated_at, thread_id
           )
           AND p.archived_at IS NULL AND p.deleted_at IS NULL
           AND COALESCE(json_extract(t.payload_json, '$.lineage.relationshipToParent'), '') != 'subagent'
           AND COALESCE(json_extract(t.payload_json, '$.lineage.sideChat'), 0) != 1
           AND (
             (COALESCE(json_extract(t.payload_json, '$.historyOrigin'), '') != 'v1_import'
               AND NOT EXISTS (SELECT 1 FROM {PREFIX}provider_threads pt
                   WHERE pt.thread_id = t.thread_id
                     AND json_extract(pt.payload_json, '$.nativeThreadRef.strength') = 'strong'
                     AND json_extract(pt.payload_json, '$.ownerNodeId') IS NULL))
             OR EXISTS (SELECT 1 FROM {PREFIX}runs r WHERE r.thread_id = t.thread_id AND NOT {silent})
             OR EXISTS (SELECT 1 FROM {PREFIX}runtime_requests request WHERE request.thread_id = t.thread_id)
             OR EXISTS (SELECT 1 FROM json_each(t.payload_json, '$.pullRequests') pr
                   WHERE json_extract(pr.value, '$.watch') IS NOT NULL)
           )
         ORDER BY t.thread_id IN (SELECT thread_id FROM {PREFIX}runtime_requests WHERE status='pending') DESC,
                  t.thread_id IN (SELECT thread_id FROM {PREFIX}runs WHERE status IN ('preparing','starting','running','waiting')) DESC,
                  t.updated_at DESC, t.thread_id"
    );
    let mut statement = connection.prepare(&sql)?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
            row.get::<_, Option<String>>(5)?,
            row.get::<_, Option<String>>(6)?,
            row.get::<_, bool>(7)?,
        ))
    })?;
    // An unchanged database only needs its outstanding rows. During continuous
    // writes revisit the urgent half every poll and rotate the remaining slots.
    // Preserve prior statuses for deferred IDs rather than marking them Done.
    if let Some(previous) = unchanged {
        snapshot.threads.clone_from(&previous.threads);
    }
    let mut budget = MAX_THREADS;
    let priority = MAX_THREADS / 2;
    for (index, row) in rows.enumerate() {
        let (
            thread_id,
            title,
            created_at,
            project,
            worktree,
            snoozed_until,
            snoozed_at,
            pending_guest,
        ) = row?;
        let id = format!("{}{thread_id}", source.key);
        if unchanged.is_some_and(|previous| !previous.unreadable_threads.contains(&id)) {
            continue;
        }
        if budget == 0 || (unchanged.is_none() && (priority..priority + offset).contains(&index)) {
            if budget == 0 && snapshot.next_offset == 0 {
                snapshot.next_offset = index.saturating_sub(priority);
            }
            snapshot.unreadable_threads.insert(id);
            continue;
        }
        budget -= 1;
        if let Some(Some(previous)) = reuse.get(id.as_str()) {
            snapshot.threads.push((*previous).clone());
            continue;
        }
        let facts = thread_facts(connection, &thread_id)?;
        let snoozed_until = facts.effective_snooze(
            snoozed_until.and_then(|until| until.parse().ok()),
            snoozed_at.as_deref(),
            pending_guest,
        );
        let (status, notification_type) = facts.status();
        let last_updated = facts.last_updated(&created_at);
        let terminal = Some(TerminalInfo {
            bundle_id: Some(source.bundle.to_owned()),
            // A live T3 server keeps long-running work from the 24-hour stale reap.
            owner_pid: source
                .owner_pid
                .filter(|_| matches!(status, Status::Active | Status::NeedsHelp)),
            host_session_id: environment
                .as_ref()
                .filter(|_| valid_thread_id(&thread_id))
                .map(|env| format!("{env}/{thread_id}")),
            ..Default::default()
        });
        snapshot.threads.push(Thread {
            id,
            activity: facts.activity(),
            latest_user_at: facts.latest_user_at.clone(),
            snoozed_until,
            question_expiry: facts.skipped.as_ref().map(|(id, at)| QuestionExpiry {
                id: format!("{}{thread_id}:{id}", source.key),
                session_id: Some(format!("{}{thread_id}", source.key)),
                occurred_at: at.clone(),
            }),
            capacity_alert: facts.capacity().map(|run| CapacityAlert {
                id: format!("{}{thread_id}:{}", source.key, run.id),
                session_id: format!("{}{thread_id}", source.key),
                occurred_at: run
                    .completed
                    .clone()
                    .unwrap_or_else(|| last_updated.clone()),
            }),
            session: SessionStatus {
                status,
                last_updated,
                project_path: worktree.filter(|s| !s.is_empty()).or(project),
                notification_type,
                question_skipped_at: facts
                    .skipped
                    .as_ref()
                    .filter(|(_, at)| {
                        !facts
                            .latest_user_at
                            .as_deref()
                            .is_some_and(|user| newer_time(user, Some(at)))
                    })
                    .map(|(_, at)| at.clone()),
                name: (!title.trim().is_empty()).then_some(title),
                terminal,
                harness: Some("t3code".to_owned()),
                codex_background: false,
                t3_hosted: None,
            },
        });
    }
    Ok(())
}

fn plain_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

pub(crate) fn valid_thread_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id
}

pub(crate) fn hook_hosted(harness: Option<&str>) -> Option<bool> {
    let acp = std::env::var_os("T3_ACP_MCP_NODE").is_some_and(|id| !id.is_empty());
    match harness {
        Some("codex") => Some(
            acp || std::env::var("CODEX_INTERNAL_ORIGINATOR_OVERRIDE").as_deref() == Ok("T3 Code"),
        ),
        None | Some("claude" | "freehand") => {
            Some(acp || std::env::var_os("T3CODE_THREAD_ID").is_some_and(|id| !id.is_empty()))
        }
        // shortcut: OpenCode SDK exposes no hook-time owner marker; retain ID
        // deduplication until T3 supplies provenance for shared-server events.
        _ => None,
    }
}

fn native_sessions(
    connection: &Connection,
    visible: Option<&str>,
) -> anyhow::Result<Vec<ProviderSession>> {
    let scope = if visible.is_some() {
        "AND pt.thread_id IN (SELECT value FROM json_each(?2))"
    } else {
        ""
    };
    let silent = silent_run("r");
    let sql = format!(
        "SELECT json_extract(pt.payload_json, '$.nativeThreadRef.driver'),
                json_extract(pt.payload_json, '$.nativeThreadRef.nativeId')
         FROM {PREFIX}provider_threads pt JOIN {PREFIX}threads t ON t.thread_id = pt.thread_id
         WHERE json_extract(pt.payload_json, '$.nativeThreadRef.strength') = 'strong'
           AND json_type(pt.payload_json, '$.nativeThreadRef.driver') = 'text'
           AND json_type(pt.payload_json, '$.nativeThreadRef.nativeId') = 'text'
           AND (json_extract(pt.payload_json, '$.firstRunOrdinal') IS NOT NULL
                OR json_extract(pt.payload_json, '$.ownerNodeId') IS NOT NULL
                OR json_extract(t.payload_json, '$.lineage.relationshipToParent') = 'subagent'
                OR json_extract(t.payload_json, '$.lineage.sideChat') = 1
                OR EXISTS (SELECT 1 FROM {PREFIX}runs r WHERE r.thread_id = pt.thread_id
                     AND json_extract(r.payload_json, '$.providerThreadId') = pt.provider_thread_id
                     AND NOT {silent}))
         {scope} LIMIT ?1"
    );
    let mut statement = connection.prepare(&sql)?;
    let limit = (MAX_NATIVE_SESSIONS + 1) as i64;
    let params = match visible {
        Some(_) => rusqlite::params![limit, visible],
        None => rusqlite::params![limit],
    };
    let rows = statement.query_map(params, |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut sessions = Vec::new();
    for (count, row) in rows.enumerate() {
        anyhow::ensure!(count < MAX_NATIVE_SESSIONS, "too many T3 provider threads");
        let (driver, id) = row?;
        let harness = match driver.as_str() {
            "codex" => "codex",
            "claudeAgent" => "claude",
            "opencode" => "opencode",
            // ACP instance names are configurable. Keep the driver's namespace
            // until a hosted hook identifies the agent and its native ID.
            "acpRegistry" => "acpRegistry",
            _ => continue,
        };
        if !id.is_empty() {
            sessions.push(ProviderSession {
                harness: harness.to_owned(),
                id,
            });
        }
    }
    sessions.sort_by(|a, b| (&a.harness, &a.id).cmp(&(&b.harness, &b.id)));
    sessions.dedup();
    Ok(sessions)
}

#[derive(Default, Serialize)]
struct Facts {
    latest: Option<Run>,
    active: Option<Run>,
    request: Option<Request>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    other_pending: Vec<Request>,
    card: Option<(String, String, String)>,
    message: Option<(String, String)>,
    item: Option<(String, String, String)>,
    background: bool,
    skipped: Option<(String, String)>,
    failure: Option<(String, Option<String>)>,
    latest_user_at: Option<String>,
}

#[derive(Serialize)]
struct Run {
    id: String,
    status: String,
    requested: String,
    completed: Option<String>,
    started: Option<String>,
}

#[derive(Serialize)]
struct Request {
    id: String,
    kind: String,
    status: String,
    created: String,
    resolved: Option<String>,
    capability: Option<String>,
}

fn idle_compaction_message(alias: &str) -> String {
    format!(
        "({alias}.role = 'user'
          AND lower(trim(json_extract({alias}.payload_json, '$.text'),
              char(9,10,11,12,13,32,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288,65279))) = '/compact'
          AND coalesce(json_array_length({alias}.payload_json, '$.attachments'), 0) = 0
          AND (json_extract({alias}.payload_json, '$.idleCompaction') IS NOT NULL
               OR (json_extract({alias}.payload_json, '$.createdBy') = 'agent'
                   AND json_extract({alias}.payload_json, '$.creationSource') = 'server')))"
    )
}

fn silent_run(alias: &str) -> String {
    let prompt = idle_compaction_message("prompt");
    format!(
        "({alias}.status != 'failed'
          AND EXISTS (SELECT 1 FROM {PREFIX}messages prompt
              WHERE prompt.message_id = json_extract({alias}.payload_json, '$.userMessageId') AND {prompt})
          AND NOT EXISTS (SELECT 1 FROM {PREFIX}turn_items compaction
              WHERE compaction.thread_id = {alias}.thread_id AND compaction.run_id = {alias}.run_id
                AND compaction.type = 'compaction' AND compaction.status = 'failed'))"
    )
}

// A single snapshot can run each detail query thousands of times. Reuse prepared statements.
fn read_run(connection: &Connection, thread: &str, active: bool) -> rusqlite::Result<Option<Run>> {
    let condition = if active {
        "status IN ('preparing', 'starting', 'running', 'waiting')"
    } else {
        "NOT(status = 'queued' AND COALESCE(json_extract(payload_json, '$.queueHeld'), 0) = 1)"
    };
    let silent = silent_run("r");
    connection
        .prepare_cached(&format!(
                "WITH visible AS (
                    SELECT r.* FROM {PREFIX}runs r WHERE r.thread_id = ?1 AND NOT {silent}
                 ), executed AS (
                    SELECT * FROM visible WHERE status != 'queued'
                      AND NOT(status = 'cancelled' AND json_extract(payload_json, '$.startedAt') IS NULL)
                    ORDER BY (completed_at IS NULL) DESC, julianday(completed_at) DESC, ordinal DESC LIMIT 1
                 ), limited AS (
                    SELECT e.run_id FROM executed e WHERE e.status = 'failed' AND (
                      SELECT json_extract(i.payload_json, '$.failure.class') FROM {PREFIX}turn_items i WHERE i.run_id = e.run_id
                        AND i.node_id = json_extract(e.payload_json, '$.rootNodeId')
                        AND i.type = 'error' AND i.status = 'failed'
                        ORDER BY julianday(i.updated_at) DESC, i.ordinal DESC, i.turn_item_id DESC LIMIT 1) = 'usage_limit'
                 )
                 SELECT run_id, status, requested_at, completed_at,
                        COALESCE(json_extract(payload_json, '$.workStartedAt'), json_extract(payload_json, '$.startedAt'))
                 FROM visible WHERE {condition}
                 ORDER BY (run_id IN (SELECT run_id FROM limited)) DESC, ordinal DESC LIMIT 1"
            ))?
        .query_row(
            [thread],
            |row| {
                Ok(Run {
                    id: row.get(0)?,
                    status: row.get(1)?,
                    requested: row.get(2)?,
                    completed: row.get(3)?,
                    started: row.get(4)?,
                })
            },
        )
        .optional()
}

fn waiting_cards(connection: &Connection) -> rusqlite::Result<rusqlite::CachedStatement<'_>> {
    // Expose all three index keys (thread, type, status) outside the OR.
    // Otherwise SQLite can walk every turn item just to rule out a card.
    connection.prepare_cached(&format!(
        "SELECT i.turn_item_id, i.type, COALESCE(json_extract(i.payload_json, '$.startedAt'), i.updated_at)
         FROM {PREFIX}turn_items i WHERE i.thread_id = ?1 AND i.node_id IS NOT NULL AND i.status = 'waiting'
           AND i.type IN ('secret_request', 'link_request')
           AND ((i.type = 'secret_request' AND EXISTS (
                 SELECT 1 FROM {PREFIX}runs r WHERE r.run_id = i.run_id
                   AND r.status IN ('preparing', 'starting', 'running', 'waiting')))
             OR (i.type = 'link_request' AND NOT EXISTS (
                 SELECT 1 FROM {PREFIX}messages m WHERE m.thread_id = i.thread_id AND m.role = 'user'
                   AND json_extract(m.payload_json, '$.createdBy') = 'user'
                   AND julianday(COALESCE(json_extract(m.payload_json, '$.createdAt'), m.updated_at))
                     > julianday(COALESCE(json_extract(i.payload_json, '$.startedAt'), i.updated_at)))))
         ORDER BY julianday(COALESCE(json_extract(i.payload_json, '$.startedAt'), i.updated_at)) DESC,
                  i.turn_item_id LIMIT 1"
    ))
}

fn thread_facts(connection: &Connection, thread: &str) -> anyhow::Result<Facts> {
    let silent = silent_run("r");
    let idle_prompt = idle_compaction_message("m");
    let latest = read_run(connection, thread, false)?;
    let active = read_run(connection, thread, true)?;
    let latest_user_at = connection.prepare_cached(&format!("SELECT COALESCE(json_extract(payload_json, '$.createdAt'), updated_at)
            FROM {PREFIX}messages WHERE thread_id=?1 AND role='user'
              AND json_extract(payload_json, '$.createdBy')='user'
            ORDER BY julianday(COALESCE(json_extract(payload_json, '$.createdAt'), updated_at)) DESC LIMIT 1"))?.query_row(
        [thread], |row| row.get::<_, String>(0),
    ).optional()?.filter(|at| DateTime::parse_from_rfc3339(at).is_ok());
    // T3 keeps message-response questions pending across terminal turns. Only
    // explicit request closure, backed by an actual question item, is a skip.
    let skipped = connection.prepare_cached(&format!("SELECT q.runtime_request_id, q.resolved_at FROM {PREFIX}runtime_requests q
            WHERE q.thread_id = ?1 AND q.kind = 'user_input' AND q.resolved_at IS NOT NULL
              AND json_extract(q.payload_json, '$.answers') IS NULL
              AND COALESCE(json_extract(q.payload_json, '$.responseCapability.type'), '') != 'not_resumable'
              AND (q.status IN ('expired', 'cancelled') OR (q.status = 'resolved'
                   AND json_extract(q.payload_json, '$.decision') IN ('cancel', 'decline')))
              AND EXISTS (SELECT 1 FROM {PREFIX}turn_items i WHERE i.thread_id=q.thread_id
                   AND i.type='user_input_request' AND json_extract(i.payload_json, '$.requestId')=q.runtime_request_id
                   AND i.status IN ('waiting', 'completed', 'cancelled')
                   AND json_array_length(i.payload_json, '$.questions') > 0)
            ORDER BY julianday(q.resolved_at) DESC, q.runtime_request_id DESC LIMIT 1"))?.query_row(
        [thread], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    ).optional()?.filter(|(_, at)| DateTime::parse_from_rfc3339(at).is_ok());
    let failure = if let Some(run) = &latest {
        connection.prepare_cached(&format!("SELECT COALESCE(CAST(json_extract(i.payload_json, '$.failure.class') AS TEXT), ''),
                             CAST(json_extract(i.payload_json, '$.failure.code') AS TEXT)
                FROM {PREFIX}turn_items i JOIN {PREFIX}runs r ON r.run_id=i.run_id
                WHERE i.thread_id=?1 AND i.run_id=?2 AND i.node_id = json_extract(r.payload_json, '$.rootNodeId')
                  AND i.type='error' AND i.status='failed'
                ORDER BY i.ordinal DESC, julianday(i.updated_at) DESC, i.turn_item_id DESC LIMIT 1"))?.query_row(
            rusqlite::params![thread, run.id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        ).optional()?
    } else {
        None
    };
    // Keep every pending request in the activity hash. A command has display
    // priority, but a second question still counts as new activity.
    let mut requests = connection.prepare_cached(&format!(
        "SELECT runtime_request_id, kind, status, created_at, resolved_at,
                json_extract(payload_json, '$.responseCapability.type')
         FROM {PREFIX}runtime_requests WHERE thread_id = ?1
         ORDER BY (status = 'pending') DESC,
                  (status = 'pending' AND kind = 'user_input'), julianday(created_at) DESC, runtime_request_id"
    ))?;
    let mut rows = requests.query([thread])?;
    let mut request = None;
    let mut other_pending = Vec::new();
    while let Some(row) = rows.next()? {
        let status: String = row.get(2)?;
        let pending = status == "pending";
        if request.is_some() && !pending {
            break;
        }
        let item = Request {
            id: row.get(0)?,
            kind: row.get(1)?,
            status,
            created: row.get(3)?,
            resolved: row.get(4)?,
            capability: row.get(5)?,
        };
        if request.is_none() {
            request = Some(item);
        } else {
            other_pending.push(item);
        }
        if !pending {
            break;
        }
    }
    let card = waiting_cards(connection)?
        .query_row([thread], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()?;
    // Sort only IDs and timestamps. Checking every message's JSON and its
    // run before sorting repeatedly reads the entire conversation.
    let mut candidates = connection.prepare_cached(&format!(
        "SELECT message_id, updated_at FROM {PREFIX}messages
         WHERE thread_id = ?1 ORDER BY updated_at DESC"
    ))?;
    let mut visible = connection.prepare_cached(&format!(
        "SELECT NOT COALESCE({idle_prompt}, 0)
             AND NOT EXISTS (SELECT 1 FROM {PREFIX}runs r WHERE r.run_id = m.run_id AND {silent})
         FROM {PREFIX}messages m WHERE m.message_id = ?1"
    ))?;
    let mut rows = candidates.query([thread])?;
    let mut message = None;
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        if visible.query_row([&id], |row| row.get::<_, bool>(0))? {
            message = Some((id, row.get(1)?));
            break;
        }
    }
    let item = connection
        .prepare_cached(&format!(
                "SELECT i.turn_item_id, i.status, i.updated_at FROM {PREFIX}turn_items i
                 WHERE i.thread_id = ?1
                   AND NOT EXISTS (SELECT 1 FROM {PREFIX}runs r WHERE r.run_id = i.run_id AND {silent})
                 ORDER BY i.ordinal DESC LIMIT 1"
            ))?
        .query_row(
            [thread],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let watching_pull_request = connection.prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM {PREFIX}threads t, json_each(t.payload_json, '$.pullRequests') pr
                 WHERE t.thread_id = ?1 AND json_extract(pr.value, '$.watch') IS NOT NULL
                   AND COALESCE(json_extract(pr.value, '$.source'), '') != 'stack-dismissed'
                   AND COALESCE(json_extract(pr.value, '$.snapshot.state'), '') != 'merged')"
        ))?.query_row(
        [thread],
        |row| row.get::<_, bool>(0),
    )?;
    let background = watching_pull_request || (latest.as_ref().is_some_and(|run| {
        matches!(run.status.as_str(), "completed" | "interrupted" | "failed" | "cancelled" | "waiting")
    }) && connection.prepare_cached(&format!(
            "SELECT EXISTS(SELECT 1 FROM {PREFIX}provider_threads pt, json_each(pt.payload_json, '$.pendingBackgroundTasks') task
                     WHERE pt.thread_id = ?1
                       AND (pt.provider_thread_id = (SELECT active_provider_thread_id FROM {PREFIX}threads WHERE thread_id = ?1)
                            OR (SELECT active_provider_thread_id FROM {PREFIX}threads WHERE thread_id = ?1) IS NULL)
                       AND (json_extract(task.value, '$.awaited') = 1 OR json_extract(task.value, '$.kind') IN ('subagent', 'background_task')))
                 OR EXISTS(SELECT 1 FROM {PREFIX}turn_items i LEFT JOIN {PREFIX}runs r ON r.run_id = i.run_id
                     WHERE i.thread_id = ?1 AND i.status IN ('pending', 'running', 'waiting') AND COALESCE(r.status, '') != 'rolled_back'
                       AND NOT COALESCE({silent}, 0)
                       AND (i.type = 'subagent' OR (i.type = 'dynamic_tool' AND COALESCE(json_extract(i.payload_json, '$.input.persistent'), 0) != 1)))"
        ))?.query_row(
        [thread],
        |row| row.get::<_, bool>(0),
    )?);
    Ok(Facts {
        latest,
        active,
        request,
        other_pending,
        card,
        message,
        item,
        background,
        skipped,
        failure,
        latest_user_at,
    })
}

impl Facts {
    // Match T3's early-wake rules. Keep expiry on the snapshot so a cached
    // SQLite read can wake the thread without a database write.
    fn effective_snooze(
        &self,
        until: Option<DateTime<Utc>>,
        snoozed_at: Option<&str>,
        pending_guest: bool,
    ) -> Option<DateTime<Utc>> {
        let until = until?;
        let request_wakes = self
            .request
            .iter()
            .chain(&self.other_pending)
            .any(|request| {
                request.status == "pending"
                    && (request.kind != "user_input" || newer_time(&request.created, snoozed_at))
            });
        let card_wakes = self
            .card
            .as_ref()
            .is_some_and(|(_, _, created)| newer_time(created, snoozed_at));
        let failure_wakes = self.latest.as_ref().is_some_and(|run| {
            run.status == "failed"
                && (snoozed_at.is_none()
                    || run
                        .completed
                        .as_deref()
                        .is_some_and(|at| newer_time(at, snoozed_at)))
        });
        (!pending_guest && !request_wakes && !card_wakes && !failure_wakes).then_some(until)
    }

    fn capacity(&self) -> Option<&Run> {
        self.latest.as_ref().filter(|run| {
            run.status == "failed"
                && self.active.is_none()
                && self.failure.as_ref().is_some_and(|(class, code)| {
                    class == "provider_error" && code.as_deref() == Some("serverOverloaded")
                })
        })
    }

    fn status(&self) -> (Status, Option<String>) {
        if self.capacity().is_some() {
            return (Status::NeedsHelp, Some("t3code_capacity".into()));
        }
        if let Some(request) = &self.request {
            if request.status == "pending" {
                return (Status::NeedsHelp, Some(format!("t3code_{}", request.kind)));
            }
        }
        if let Some((_, kind, _)) = &self.card {
            return (Status::NeedsHelp, Some(format!("t3code_{kind}")));
        }
        if self.active.is_some()
            || self.background
            || self
                .latest
                .as_ref()
                .is_some_and(|run| run.status == "queued")
        {
            (Status::Active, None)
        } else if self
            .latest
            .as_ref()
            .is_some_and(|run| run.status == "failed")
        {
            (Status::NeedsHelp, Some("t3code_error".to_owned()))
        } else {
            (Status::Inactive, None)
        }
    }

    fn activity(&self) -> String {
        // Hash only activity facts: never names, project metadata or thread.updated_at.
        format!(
            "{:016x}",
            stable_hash(serde_json::to_string(self).unwrap_or_default().as_bytes())
        )
    }

    fn last_updated(&self, created: &str) -> String {
        let mut times = vec![created];
        for run in [&self.latest, &self.active].into_iter().flatten() {
            times.push(&run.requested);
            times.extend(run.completed.as_deref());
            times.extend(run.started.as_deref());
        }
        for request in self.request.iter().chain(&self.other_pending) {
            times.push(&request.created);
            times.extend(request.resolved.as_deref());
        }
        if let Some((_, _, at)) = &self.card {
            times.push(at);
        }
        if let Some((_, at)) = &self.message {
            times.push(at);
        }
        if let Some((_, _, at)) = &self.item {
            times.push(at);
        }
        times
            .into_iter()
            .filter_map(|time| DateTime::parse_from_rfc3339(time).ok())
            .max()
            .map(|time| time.with_timezone(&Utc).to_rfc3339())
            .unwrap_or_else(|| created.to_owned())
    }
}

fn retire_unselected_sources(state: &mut HookState, selected: &[String]) -> bool {
    let mut changed = false;
    let mut watched = selected.to_vec();
    let pid = std::process::id();
    for (id, tracking) in &mut state.t3_threads {
        if id.strip_prefix(&tracking.source) != Some("@providers") {
            continue;
        }
        let readers = &mut tracking.reader_pids;
        let old_len = readers.len();
        readers.retain(|p| crate::terminal::is_alive(*p));
        changed |= readers.len() != old_len;
        if selected.iter().any(|key| tracking.source.starts_with(key)) {
            if !readers.contains(&pid) {
                readers.push(pid);
                changed = true;
            }
        } else if !readers.is_empty() {
            watched.push(tracking.source.clone());
        }
    }
    for (id, tracking) in &mut state.t3_threads {
        if watched.iter().any(|key| tracking.source.starts_with(key)) {
            continue;
        }
        if !tracking.provider_sessions.is_empty() {
            tracking.provider_sessions.clear();
            changed = true;
        }
        if let Some(session) = state.sessions.get_mut(id) {
            if session.harness.as_deref() == Some("t3code") && session.status != Status::Done {
                session.status = Status::Done;
                session.notification_type = None;
                changed = true;
            }
        }
    }
    changed
}

fn apply_snapshots(state: &mut HookState, snapshots: &[Snapshot]) -> bool {
    apply_snapshots_at(state, snapshots, Utc::now())
}

fn apply_snapshots_at<'a>(
    state: &mut HookState,
    snapshots: impl IntoIterator<Item = &'a Snapshot>,
    now: DateTime<Utc>,
) -> bool {
    let mut changed = false;
    for snapshot in snapshots {
        // Only two alert IDs can require this check, and only on a new
        // alert. Don't build an index of all historical providers every poll.
        let hidden_native = |id: &str, sessions: &HashMap<String, SessionStatus>| {
            snapshot.provider_sessions.iter().any(|provider| {
                provider.id == id
                    && provider.harness != "acpRegistry"
                    && sessions.get(id).is_none_or(|session| {
                        session.t3_hosted != Some(false)
                            && session.harness.as_deref().unwrap_or("claude") == provider.harness
                    })
            })
        };
        // Even an empty local database is a baseline for short first turns.
        let local_online = snapshot.online && !remote::is_remote_source(&snapshot.source);
        if !local_online
            && snapshot.threads.is_empty()
            && snapshot.provider_sessions.is_empty()
            && snapshot.archived_threads.is_empty()
            && !state
                .t3_threads
                .values()
                .any(|tracking| tracking.source == snapshot.source)
        {
            continue;
        }
        let native_id = format!("{}@providers", snapshot.source);
        let observed_since = state
            .t3_threads
            .get(&native_id)
            .and_then(|t| t.online_since);
        let native = Tracking {
            source: snapshot.source.clone(),
            online_since: local_online.then_some(observed_since.unwrap_or(now)),
            reader_pids: state
                .t3_threads
                .get(&native_id)
                .map(|t| t.reader_pids.clone())
                .unwrap_or_default(),
            dismissed: true,
            offline_at: (!snapshot.online).then(|| {
                state
                    .t3_threads
                    .get(&native_id)
                    .and_then(|tracking| tracking.offline_at.clone())
                    .unwrap_or_else(|| Utc::now().to_rfc3339())
            }),
            provider_sessions: if snapshot.online {
                snapshot.provider_sessions.clone()
            } else {
                state
                    .t3_threads
                    .get(&native_id)
                    .map(|tracking| tracking.provider_sessions.clone())
                    .unwrap_or_default()
            },
            ..Default::default()
        };
        if state.t3_threads.get(&native_id) != Some(&native) {
            state.t3_threads.insert(native_id, native);
            changed = true;
        }
        for id in &snapshot.deleted_threads {
            if state.t3_threads.remove(id).is_some() {
                state.sessions.remove(id);
                changed = true;
            }
        }
        // The first poll may already find this thread archived. Restoring
        // history alone must not count as a new user message.
        for (id, at) in &snapshot.archived_threads {
            let tracking = state
                .t3_threads
                .entry(id.clone())
                .or_insert_with(|| Tracking {
                    source: snapshot.source.clone(),
                    ..Default::default()
                });
            if tracking.source != snapshot.source {
                continue;
            }
            if tracking.archived_at.as_ref() != Some(at) {
                tracking.archived_at = Some(at.clone());
                tracking.missing_since = None;
                tracking.settled = false;
                changed = true;
            }
            changed |= state.sessions.remove(id).is_some();
        }
        let ids: HashSet<&str> = snapshot
            .threads
            .iter()
            .map(|thread| thread.id.as_str())
            .collect();
        let offline_at = state
            .t3_threads
            .get(&format!("{}@providers", snapshot.source))
            .and_then(|tracking| tracking.offline_at.clone());
        for (id, tracking) in &mut state.t3_threads {
            if tracking.source == snapshot.source && !ids.contains(id.as_str()) {
                if snapshot.archived_threads.contains_key(id)
                    || snapshot.unreadable_threads.contains(id)
                {
                    continue;
                }
                if snapshot.unchecked_threads.contains(id) {
                    if tracking.missing_since.is_none() {
                        // Use the peer's clock when comparing a later prompt.
                        tracking.missing_since = Some(
                            state
                                .sessions
                                .get(id)
                                .map(|session| session.last_updated.clone())
                                .unwrap_or_else(|| now.to_rfc3339()),
                        );
                        changed = true;
                    }
                    changed |= state.sessions.remove(id).is_some();
                    continue;
                }
                if snapshot.settled_threads.contains(id) {
                    let was_missing = tracking.missing_since.take().is_some();
                    if state.sessions.remove(id).is_some() || was_missing {
                        tracking.settled = true;
                        changed = true;
                    }
                    continue;
                }
                if !snapshot.online && tracking.offline_at != offline_at {
                    tracking.offline_at.clone_from(&offline_at);
                    changed = true;
                }
                if let Some(session) = state.sessions.get_mut(id) {
                    if session.harness.as_deref() == Some("t3code")
                        && session.status != Status::Done
                    {
                        session.status = Status::Done;
                        session.notification_type = None;
                        changed = true;
                    }
                }
            }
        }
        let snoozed_ids: HashSet<_> = snapshot
            .threads
            .iter()
            .filter(|thread| thread.snoozed_until.is_some_and(|until| until > now))
            .map(|thread| thread.id.as_str())
            .collect();
        let hidden = |id: &String| {
            snapshot.settled_threads.contains(id)
                || snapshot.archived_threads.contains_key(id)
                || snapshot.deleted_threads.contains(id)
                || snapshot.unchecked_threads.contains(id)
                || snoozed_ids.contains(id.as_str())
        };
        if state
            .question_expiry
            .as_ref()
            .and_then(|event| event.session_id.as_ref())
            .is_some_and(hidden)
        {
            state.question_expiry = None;
            changed = true;
        }
        if state
            .capacity_alert
            .as_ref()
            .is_some_and(|event| hidden(&event.session_id))
        {
            state.capacity_alert = None;
            changed = true;
        }
        for thread in &snapshot.threads {
            let previous = state.t3_threads.get(&thread.id);
            let new_activity = previous.is_none_or(|tracking| tracking.activity != thread.activity);
            let was_settled = previous.is_some_and(|tracking| tracking.settled);
            let was_snoozed = previous.is_some_and(|tracking| tracking.snoozed);
            let snoozed = snoozed_ids.contains(thread.id.as_str());
            let capacity_id = thread
                .capacity_alert
                .as_ref()
                .map(|event| event.id.as_str());
            let snoozed_capacity_id =
                previous.and_then(|tracking| tracking.snoozed_capacity_id.as_deref());
            let capacity_seen_while_snoozed =
                capacity_id.is_some() && capacity_id == snoozed_capacity_id;
            // If history reappears before the archive lookup, reopening alone
            // must not revive it. Only a confirmed archive can hide live work.
            let confirmed = previous.and_then(|t| t.archived_at.as_deref());
            let missing = previous
                .and_then(|t| t.missing_since.as_deref())
                .filter(|_| thread.session.status == Status::Inactive);
            let new_message = confirmed.or(missing).is_some_and(|at| {
                thread
                    .latest_user_at
                    .as_deref()
                    .is_some_and(|user| newer_time(user, Some(at)))
            });
            let archived_at = confirmed.filter(|_| !new_message);
            let missing_since = missing.filter(|_| !new_message);
            let dismissed = previous.is_some_and(|tracking| tracking.dismissed)
                && !new_activity
                && !new_message;
            // An offline row can have been pruned as Done while the source
            // still has a blocking request. Respect explicit dismissals.
            let reconnected = previous
                .is_some_and(|t| t.offline_at.is_some() || t.missing_since.is_some())
                && matches!(thread.session.status, Status::Active | Status::NeedsHelp);
            let should_show = archived_at.is_none()
                && missing_since.is_none()
                && !dismissed
                && (new_activity
                    || new_message
                    || was_settled
                    || reconnected
                    || was_snoozed
                    || state.sessions.contains_key(&thread.id));
            let already_tracked = previous.is_some();
            let new_skip = thread.question_expiry.as_ref().is_some_and(|event| {
                already_tracked
                    && previous.and_then(|tracking| tracking.question_skipped_id.as_ref())
                        != Some(&event.id)
            });
            let tracking = Tracking {
                source: snapshot.source.clone(),
                activity: thread.activity.clone(),
                dismissed,
                settled: false,
                snoozed: snoozed && archived_at.is_none() && !dismissed,
                snoozed_capacity_id: if snoozed {
                    capacity_id.or(snoozed_capacity_id).map(str::to_owned)
                } else {
                    None
                },
                archived_at: archived_at.map(str::to_owned),
                missing_since: missing_since.map(str::to_owned),
                offline_at: None,
                online_since: None,
                provider_sessions: Vec::new(),
                reader_pids: Vec::new(),
                question_skipped_id: thread
                    .question_expiry
                    .as_ref()
                    .map(|event| event.id.clone()),
            };
            if previous != Some(&tracking) {
                state.t3_threads.insert(thread.id.clone(), tracking);
                changed = true;
            }
            if snoozed {
                changed |= state.sessions.remove(&thread.id).is_some();
            } else if should_show {
                let mut session = thread.session.clone();
                let old_skipped = state
                    .sessions
                    .get(&thread.id)
                    .and_then(|old| old.question_skipped_at.clone())
                    .filter(|at| {
                        !thread
                            .latest_user_at
                            .as_deref()
                            .is_some_and(|user| newer_time(user, Some(at)))
                    });
                if session
                    .question_skipped_at
                    .as_deref()
                    .is_none_or(|at| !newer_time(at, old_skipped.as_deref()))
                {
                    session.question_skipped_at = old_skipped;
                }
                if let Some(event) = thread.question_expiry.as_ref().filter(|event| {
                    !was_snoozed
                        && new_skip
                        && !thread
                            .latest_user_at
                            .as_deref()
                            .is_some_and(|user| newer_time(user, Some(&event.occurred_at)))
                        && (state
                            .question_expiry
                            .as_ref()
                            .and_then(|old| old.session_id.as_deref())
                            .is_some_and(|id| hidden_native(id, &state.sessions))
                            || event_at_least(
                                &event.occurred_at,
                                state
                                    .question_expiry
                                    .as_ref()
                                    .map(|old| old.occurred_at.as_str()),
                            ))
                }) {
                    state.question_expiry = Some(event.clone());
                    changed = true;
                }
                if let Some(event) = thread.capacity_alert.as_ref().filter(|event| {
                    // A thread can start and fail between two source polls.
                    // Do not turn initial history or offline failures into alerts.
                    let live_failure = observed_since.is_some_and(|start| {
                        event
                            .occurred_at
                            .parse::<DateTime<Utc>>()
                            .is_ok_and(|at| at >= start && at <= now)
                    });
                    !capacity_seen_while_snoozed
                        && (already_tracked || live_failure)
                        && new_activity
                        && state.capacity_alert.as_ref().is_none_or(|old| {
                            old.id != event.id
                                && (hidden_native(&old.session_id, &state.sessions)
                                    || event_at_least(&event.occurred_at, Some(&old.occurred_at)))
                        })
                }) {
                    state.capacity_alert = Some(event.clone());
                    changed = true;
                }
                let equal = state.sessions.get(&thread.id).is_some_and(|old| {
                    old.status == session.status
                        && old.last_updated == session.last_updated
                        && old.project_path == session.project_path
                        && old.notification_type == session.notification_type
                        && old.question_skipped_at == session.question_skipped_at
                        && old.name == session.name
                        && old.terminal == session.terminal
                        && old.harness == session.harness
                });
                if !equal {
                    state.sessions.insert(thread.id.clone(), session);
                    changed = true;
                }
            }
        }
    }
    changed
}

fn event_at_least(at: &str, previous: Option<&str>) -> bool {
    DateTime::parse_from_rfc3339(at).ok().is_some_and(|at| {
        previous
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .is_none_or(|old| at >= old)
    })
}

fn newer_time(at: &str, previous: Option<&str>) -> bool {
    DateTime::parse_from_rfc3339(at).ok().is_some_and(|at| {
        previous
            .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            .is_none_or(|old| at > old)
    })
}

pub(crate) fn stable_hash(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}

pub fn dismiss(state: &mut HookState, id: &str) {
    if let Some(tracking) = state.t3_threads.get_mut(id) {
        tracking.dismissed = true;
    }
}

/// Display-only: hooks retain their own state, but never duplicate their host
/// T3 thread, including descendants and threads the user dismissed or archived.
#[cfg(test)]
pub fn hide_provider_sessions(state: &mut HookState, scanned: Option<DateTime<Utc>>) {
    hide_provider_sessions_at(state, scanned, Utc::now());
}

#[cfg(test)]
fn hide_provider_sessions_at(
    state: &mut HookState,
    scanned: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) {
    let include_remote =
        crate::config::read_config_strict().is_ok_and(|cfg| cfg.t3_linked_machines_enabled);
    filter_provider_sessions(state, include_remote, scanned, now);
}

pub(crate) fn filter_provider_sessions(
    state: &mut HookState,
    include_remote: bool,
    scanned: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) {
    let mut native = HashMap::<(&str, &str), Option<DateTime<Utc>>>::new();
    for tracking in state.t3_threads.values() {
        let cutoff = tracking
            .offline_at
            .as_deref()
            .and_then(|at| at.parse().ok());
        for session in &tracking.provider_sessions {
            // ACP session keys include the harness and profile. Other
            // providers can only hide a row with exactly this native ID.
            if session.harness != "acpRegistry" && !state.sessions.contains_key(&session.id) {
                continue;
            }
            native
                .entry((session.harness.as_str(), session.id.as_str()))
                .and_modify(|at| {
                    *at = match (*at, cutoff) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        _ => None,
                    };
                })
                .or_insert(cutoff);
        }
    }
    state.sessions.retain(|id, session| {
        if !include_remote
            && state
                .t3_threads
                .get(id)
                .is_some_and(|tracking| remote::is_remote_source(&tracking.source))
        {
            return false;
        }
        if session.t3_hosted == Some(false) {
            return true;
        }
        let harness = session.harness.as_deref().unwrap_or("claude");
        if let ("freehand", Some(true), Some(sid)) =
            (harness, session.t3_hosted, id.strip_prefix("freehand:"))
        {
            // On cold start even an old hook can precede the first scan.
            // A direct FreeHand turn reports its own provenance, so a late
            // hosted update cannot resurrect a thread after the server exits.
            // T3 reports the native ID without BroGlow's profile suffix.
            let native_id = sid.split_once(':').map_or(sid, |(id, _)| id);
            if native.contains_key(&("acpRegistry", native_id)) {
                return false;
            }
            // An early scan can miss a native ID published just after the
            // hook. Only release the fallback after a later complete scan.
            let Some(scan) = scanned else { return false };
            return session
                .last_updated
                .parse::<DateTime<Utc>>()
                .map_or(true, |at| {
                    (scan.min(now) - at)
                        .to_std()
                        .is_ok_and(|age| age >= POLL_INTERVAL)
                });
        }
        match native.get(&(harness, id.as_str())) {
            None => true,
            Some(None) => false,
            Some(Some(_)) if session.t3_hosted == Some(true) => false,
            // Only hooks without provenance need the offline timestamp fallback.
            Some(Some(cutoff)) => session
                .last_updated
                .parse::<DateTime<Utc>>()
                .is_ok_and(|at| at > *cutoff),
        }
    });
    // Native async turns may end while T3 still displays an answerable question.
    // Its own structured closure emits the T3 event; hidden native expiry cannot.
    if state
        .question_expiry
        .as_ref()
        .and_then(|event| event.session_id.as_ref())
        .is_some_and(|id| !state.sessions.contains_key(id))
    {
        state.question_expiry = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use serde_json::json;

    const AT: &str = "2026-11-06T10:00:00Z";
    const LATER: &str = "2026-11-06T10:01:00Z";

    fn read_source(source: &Source) -> anyhow::Result<Snapshot> {
        read_source_batch(source, None, 0, None).map(|(snapshot, _)| snapshot)
    }

    fn read_snapshot(connection: &Connection, source: &Source) -> anyhow::Result<Snapshot> {
        read_snapshot_batch(connection, source, None, 0)
    }

    fn fixture() -> (tempfile::TempDir, Source, Connection) {
        let directory = tempfile::tempdir().unwrap();
        let source = Source::new(directory.path().to_owned());
        std::fs::create_dir_all(source.data()).unwrap();
        std::fs::write(source.data().join("environment-id"), "environment-1\n").unwrap();
        let connection = Connection::open(source.data().join("statev2.sqlite")).unwrap();
        connection.execute_batch(
            "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, workspace_root TEXT, archived_at TEXT, deleted_at TEXT);
             INSERT INTO projection_projects VALUES ('project', '/work/project', NULL, NULL);
             CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT,
               created_at TEXT, updated_at TEXT, archived_at TEXT, deleted_at TEXT, active_provider_thread_id TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_runs (run_id TEXT PRIMARY KEY, thread_id TEXT, ordinal INTEGER,
               status TEXT, requested_at TEXT, completed_at TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_runtime_requests (runtime_request_id TEXT PRIMARY KEY, thread_id TEXT,
               kind TEXT, status TEXT, created_at TEXT, resolved_at TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT,
               updated_at TEXT, payload_json TEXT, run_id TEXT);
             CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT PRIMARY KEY, thread_id TEXT,
               run_id TEXT, node_id TEXT, type TEXT, ordinal INTEGER, status TEXT, updated_at TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_provider_threads (provider_thread_id TEXT PRIMARY KEY, thread_id TEXT,
               payload_json TEXT);",
        ).unwrap();
        add_thread(
            &connection,
            "thread",
            json!({"worktreePath":"/work/project-feature"}),
        );
        (directory, source, connection)
    }

    fn add_thread(connection: &Connection, id: &str, payload: serde_json::Value) {
        connection.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'project', 'T3 title', ?2, ?2, NULL, NULL, NULL, ?3)",
            params![id, AT, payload.to_string()],
        ).unwrap();
    }

    fn add_run(
        connection: &Connection,
        id: &str,
        ordinal: i64,
        status: &str,
        payload: serde_json::Value,
    ) {
        connection.execute(
            "INSERT INTO orchestration_v2_projection_runs VALUES (?1, 'thread', ?2, ?3, ?4, NULL, ?5)",
            params![id, ordinal, status, AT, payload.to_string()],
        ).unwrap();
    }

    fn status(connection: &Connection, source: &Source) -> Status {
        read_snapshot(connection, source).unwrap().threads[0]
            .session
            .status
            .clone()
    }

    #[cfg(unix)]
    #[test]
    fn replacement_with_preserved_length_and_mtime_invalidates_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("statev2.sqlite");
        std::fs::write(&path, "old").unwrap();
        let stamp = file_stamp(&path).unwrap().unwrap();
        let replacement = dir.path().join("replacement");
        std::fs::write(&replacement, "new").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(stamp.modified)
            .unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let new_stamp = file_stamp(&path).unwrap().unwrap();
        assert_ne!(new_stamp, stamp);
        assert!(!stamp.same_file(&new_stamp));
    }

    #[test]
    fn lifecycle_and_held_queues_follow_real_work() {
        let (_directory, source, connection) = fixture();
        assert_eq!(status(&connection, &source), Status::Inactive);
        add_run(&connection, "run", 1, "running", json!({}));
        for (run_status, expected) in [
            ("preparing", Status::Active),
            ("starting", Status::Active),
            ("running", Status::Active),
            ("waiting", Status::Active),
            ("completed", Status::Inactive),
            ("interrupted", Status::Inactive),
            ("cancelled", Status::Inactive),
            ("failed", Status::NeedsHelp),
        ] {
            connection
                .execute(
                    "UPDATE orchestration_v2_projection_runs SET status = ?1 WHERE run_id = 'run'",
                    [run_status],
                )
                .unwrap();
            assert_eq!(status(&connection, &source), expected, "{run_status}");
        }
        connection
            .execute(
                "UPDATE orchestration_v2_projection_runs SET status = 'completed'",
                [],
            )
            .unwrap();
        add_run(&connection, "held", 2, "queued", json!({"queueHeld":true}));
        assert_eq!(status(&connection, &source), Status::Inactive);
        connection.execute("UPDATE orchestration_v2_projection_runs SET payload_json = '{}' WHERE run_id = 'held'", []).unwrap();
        assert_eq!(status(&connection, &source), Status::Active);
        connection.execute("UPDATE orchestration_v2_projection_runs SET status = 'running' WHERE run_id = 'run'", []).unwrap();
        connection.execute("UPDATE orchestration_v2_projection_runs SET status = 'cancelled' WHERE run_id = 'held'", []).unwrap();
        assert_eq!(status(&connection, &source), Status::Active);
    }

    #[test]
    fn waiting_card_lookup_skips_unrelated_turn_history() {
        let (_directory, source, db) = fixture();
        db.execute_batch(
            "CREATE INDEX by_kind ON orchestration_v2_projection_turn_items(thread_id, type, status);
             CREATE INDEX by_ordinal ON orchestration_v2_projection_turn_items(thread_id, ordinal, turn_item_id);
             INSERT INTO orchestration_v2_projection_turn_items VALUES
                ('card', 'thread', 'run', 'node', 'link_request', 0, 'waiting', '2026-11-06T10:00:00Z', '{}');",
        )
        .unwrap();
        let reader = open_projection(&source.data().join("statev2.sqlite")).unwrap();
        let steps = || {
            let mut query = waiting_cards(&reader).unwrap();
            query.reset_status(rusqlite::StatementStatus::VmStep);
            let id: String = query.query_row(["thread"], |row| row.get(0)).unwrap();
            assert_eq!(id, "card");
            query.get_status(rusqlite::StatementStatus::VmStep)
        };
        let before = steps();
        db.execute_batch(
            "WITH RECURSIVE items(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM items WHERE n < 4096)
             INSERT INTO orchestration_v2_projection_turn_items
             SELECT n, 'thread', 'run', 'node', 'command_execution', n, 'completed', NULL, '{}' FROM items;",
        )
        .unwrap();
        // Count SQLite instructions instead of relying on the speed of the test host.
        let after = steps();
        assert!(
            after < before * 2,
            "card lookup grew from {before} to {after} steps"
        );

        // With histogram statistics available, changing the bound thread
        // must not cause SQLite to recompile the cached statement each time.
        db.execute_batch("ANALYZE").unwrap();
        let reader = open_projection(&source.data().join("statev2.sqlite")).unwrap();
        let mut query = waiting_cards(&reader).unwrap();
        assert!(query.exists(["thread"]).unwrap());
        query.reset_status(rusqlite::StatementStatus::RePrepare);
        assert!(!query.exists(["another"]).unwrap());
        assert_eq!(query.get_status(rusqlite::StatementStatus::RePrepare), 0);
    }

    #[test]
    fn pending_input_and_secret_link_cards_clear_on_authoritative_evidence() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "running", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('request', 'thread', 'user_input', 'pending', ?1, NULL, ?2)",
            params![AT, json!({"responseCapability":{"type":"request"}}).to_string()],
        ).unwrap();
        assert_eq!(status(&connection, &source), Status::NeedsHelp);
        connection.execute("UPDATE orchestration_v2_projection_runtime_requests SET payload_json = '{\"responseCapability\":{\"type\":\"message\"}}'", []).unwrap();
        assert_eq!(status(&connection, &source), Status::NeedsHelp);
        connection.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('older-approval', 'thread', 'command', 'pending', '2026-11-06T09:59:00Z', NULL, '{}')",
            [],
        ).unwrap();
        assert_eq!(
            status(&connection, &source),
            Status::NeedsHelp,
            "an async question must not hide a live approval"
        );
        connection.execute("UPDATE orchestration_v2_projection_runtime_requests SET status = 'resolved' WHERE runtime_request_id = 'older-approval'", []).unwrap();
        assert_eq!(status(&connection, &source), Status::NeedsHelp);
        connection.execute("UPDATE orchestration_v2_projection_runtime_requests SET status = 'resolved' WHERE runtime_request_id = 'request'", []).unwrap();
        assert_eq!(status(&connection, &source), Status::Active);
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('card', 'thread', 'run', 'node', 'secret_request', 1, 'waiting', ?1, '{}')",
            [AT],
        ).unwrap();
        assert_eq!(status(&connection, &source), Status::NeedsHelp);
        connection
            .execute(
                "UPDATE orchestration_v2_projection_runs SET status = 'completed'",
                [],
            )
            .unwrap();
        assert_eq!(status(&connection, &source), Status::Inactive);
        connection
            .execute(
                "UPDATE orchestration_v2_projection_turn_items SET type = 'link_request'",
                [],
            )
            .unwrap();
        assert_eq!(status(&connection, &source), Status::NeedsHelp);
        connection.execute(
            "INSERT INTO orchestration_v2_projection_messages (message_id, thread_id, role, updated_at, payload_json) VALUES ('reply', 'thread', 'user', ?1, '{\"createdBy\":\"agent\"}')",
            [LATER],
        ).unwrap();
        assert_eq!(status(&connection, &source), Status::NeedsHelp);
        connection
            .execute(
                "UPDATE orchestration_v2_projection_messages SET payload_json = ?1",
                [json!({"createdBy":"user","createdAt":"2026-11-06T09:59:00Z"}).to_string()],
            )
            .unwrap();
        assert_eq!(
            status(&connection, &source),
            Status::NeedsHelp,
            "editing an older message is not a reply"
        );
        connection.execute("UPDATE orchestration_v2_projection_messages SET payload_json = '{\"createdBy\":\"user\"}'", []).unwrap();
        assert_eq!(status(&connection, &source), Status::Inactive);
    }

    #[test]
    fn pending_async_question_overrides_terminal_runs_until_request_resolution() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "running", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('question', 'thread', 'user_input', 'pending', ?1, NULL, ?2)",
            params![AT, json!({"responseCapability":{"type":"message"}}).to_string()],
        ).unwrap();
        for terminal in ["completed", "cancelled", "interrupted", "failed"] {
            connection
                .execute(
                    "UPDATE orchestration_v2_projection_runs SET status=?1",
                    [terminal],
                )
                .unwrap();
            assert_eq!(
                status(&connection, &source),
                Status::NeedsHelp,
                "{terminal} alone cannot answer a question"
            );
        }
        connection.execute("UPDATE orchestration_v2_projection_runtime_requests SET status='resolved', resolved_at=?1", [LATER]).unwrap();
        assert_eq!(
            read_snapshot(&connection, &source).unwrap().threads[0]
                .session
                .notification_type
                .as_deref(),
            Some("t3code_error")
        );
        connection
            .execute(
                "UPDATE orchestration_v2_projection_runs SET status='completed'",
                [],
            )
            .unwrap();
        assert_eq!(status(&connection, &source), Status::Inactive);
    }

    #[test]
    fn background_waits_hold_active_but_persistent_tools_do_not() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "completed", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('provider', 'thread', ?1)",
            [json!({"pendingBackgroundTasks":[{"taskId":"a","kind":"subagent"}]}).to_string()],
        ).unwrap();
        assert_eq!(status(&connection, &source), Status::Active);
        connection.execute("UPDATE orchestration_v2_projection_provider_threads SET payload_json = '{\"pendingBackgroundTasks\":[{\"taskId\":\"a\",\"kind\":\"command\"}]}'", []).unwrap();
        assert_eq!(status(&connection, &source), Status::Inactive);
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('background', 'thread', 'run', 'node', 'dynamic_tool', 1, 'running', ?1, '{}')",
            [AT],
        ).unwrap();
        assert_eq!(status(&connection, &source), Status::Active);
        connection.execute("UPDATE orchestration_v2_projection_turn_items SET payload_json = '{\"input\":{\"persistent\":true}}'", []).unwrap();
        assert_eq!(status(&connection, &source), Status::Inactive);
    }

    #[test]
    fn pending_child_work_keeps_a_completed_parent_active() {
        for kind in ["subagent", "dynamic_tool"] {
            let (_directory, source, connection) = fixture();
            add_run(&connection, "run", 1, "completed", json!({}));
            connection.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES ('child', 'thread', 'run', 'node', ?1, 1, 'pending', ?2, '{}')",
                params![kind, AT],
            ).unwrap();
            assert_eq!(status(&connection, &source), Status::Active, "{kind}");
        }
    }

    #[test]
    fn latest_message_skips_silent_history_and_keeps_unattached_messages() {
        let (_directory, _source, db) = fixture();
        add_run(
            &db,
            "compact",
            1,
            "completed",
            json!({"userMessageId":"prompt"}),
        );
        db.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES
                ('prompt', 'thread', 'user', ?1, ?2, 'compact'),
                ('output', 'thread', 'assistant', ?1, '{}', 'compact')",
            params![
                LATER,
                json!({"text":"/compact","idleCompaction":true}).to_string()
            ],
        )
        .unwrap();
        assert!(thread_facts(&db, "thread").unwrap().message.is_none());
        db.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES
                ('previous', 'thread', 'assistant', ?1, '{}', NULL),
                ('oldest', 'thread', 'assistant', '2026-11-06T09:00:00Z', '{}', NULL)",
            [AT],
        )
        .unwrap();
        assert_eq!(
            thread_facts(&db, "thread").unwrap().message,
            Some(("previous".into(), AT.into()))
        );
    }

    #[test]
    fn silent_compaction_does_not_restore_dismissed_threads() {
        for (automatic, run_status, item_status, visible) in [
            (true, "running", "running", false),
            (false, "running", "running", true),
            (true, "failed", "failed", true),
            (true, "completed", "failed", true),
        ] {
            let (_directory, source, connection) = fixture();
            add_run(&connection, "run", 1, "completed", json!({}));
            let snapshot = read_snapshot(&connection, &source).unwrap();
            let id = snapshot.threads[0].id.clone();
            let mut state = HookState::default();
            apply_snapshots(&mut state, &[snapshot]);
            dismiss(&mut state, &id);
            state.sessions.remove(&id);
            let prompt = if automatic {
                json!({"text":"/compact", "createdBy":"agent", "creationSource":"server"})
            } else {
                json!({"text":"/compact", "createdBy":"user"})
            };
            add_run(
                &connection,
                "compact",
                2,
                run_status,
                json!({"userMessageId":"compact-prompt"}),
            );
            connection.execute(
                "INSERT INTO orchestration_v2_projection_messages VALUES ('compact-prompt', 'thread', 'user', ?1, ?2, 'compact')",
                params![LATER, prompt.to_string()],
            ).unwrap();
            connection.execute(
                "INSERT INTO orchestration_v2_projection_messages VALUES ('compact-result', 'thread', 'assistant', ?1, '{}', 'compact')",
                [LATER],
            ).unwrap();
            connection.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES ('compaction', 'thread', 'compact', 'root', 'compaction', 1, ?1, ?2, '{}')",
                params![item_status, LATER],
            ).unwrap();
            apply_snapshots(&mut state, &[read_snapshot(&connection, &source).unwrap()]);
            assert_eq!(
                state.sessions.contains_key(&id),
                visible,
                "automatic={automatic}, run={run_status}, item={item_status}"
            );
        }
    }

    #[test]
    fn cancelled_unstarted_queue_preserves_the_last_usage_limit_failure() {
        let (_directory, source, connection) = fixture();
        add_run(
            &connection,
            "limited",
            1,
            "failed",
            json!({"rootNodeId":"root"}),
        );
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('failure', 'thread', 'limited', 'root', 'error', 1, 'failed', ?1, ?2)",
            params![AT, json!({"failure":{"class":"usage_limit","message":"Usage limit reached"}}).to_string()],
        ).unwrap();
        add_run(
            &connection,
            "cancelled",
            2,
            "cancelled",
            json!({"startedAt":null}),
        );
        assert_eq!(status(&connection, &source), Status::NeedsHelp);
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('newer-error', 'thread', 'limited', 'root', 'error', 2, 'failed', ?1, ?2)",
            params![LATER, json!({"failure":{"class":"provider_error"}}).to_string()],
        ).unwrap();
        assert_eq!(status(&connection, &source), Status::Inactive);
        add_run(
            &connection,
            "executed",
            3,
            "completed",
            json!({"startedAt":LATER}),
        );
        assert_eq!(status(&connection, &source), Status::Inactive);
    }

    #[test]
    fn renamed_t3_threads_update_without_changing_activity_or_provider_identity() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "running", json!({}));
        let initial = read_snapshot(&connection, &source).unwrap();
        let id = initial.threads[0].id.clone();
        let activity = initial.threads[0].activity.clone();
        let updated = initial.threads[0].session.last_updated.clone();
        let mut state = HookState::default();
        apply_snapshots(&mut state, &[initial]);
        connection.execute("UPDATE orchestration_v2_projection_threads SET title = 'Humanize Book Text and Check Rules', updated_at = ?1", [LATER]).unwrap();
        let renamed = read_snapshot(&connection, &source).unwrap();
        assert_eq!(renamed.threads[0].activity, activity);
        assert!(apply_snapshots(&mut state, &[renamed]));
        assert_eq!(
            state.sessions[&id].name.as_deref(),
            Some("Humanize Book Text and Check Rules")
        );
        assert_eq!(state.sessions[&id].harness.as_deref(), Some("t3code"));
        assert_eq!(state.sessions[&id].status, Status::Active);
        assert_eq!(state.sessions[&id].last_updated, updated);
    }

    #[test]
    fn incomplete_native_reference_cannot_block_other_providers() {
        let (_directory, source, connection) = fixture();
        for (id, driver) in [
            ("bad", json!(null)),
            ("used", json!("acpRegistry")),
            ("unused", json!("acpRegistry")),
        ] {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads VALUES (?1,'thread',?2)",
                params![id,json!({"firstRunOrdinal":(id=="bad").then_some(1),"nativeThreadRef":{"driver":driver,"nativeId":id,"strength":"strong"}}).to_string()]
            ).unwrap();
        }
        add_run(
            &connection,
            "run",
            1,
            "running",
            json!({"providerThreadId":"used"}),
        );
        let snapshot = read_snapshot(&connection, &source).unwrap();
        assert_eq!(snapshot.threads[0].session.status, Status::Active);
        assert_eq!(snapshot.provider_sessions.len(), 1);
        assert_eq!(snapshot.provider_sessions[0].id, "used");
    }

    #[test]
    fn unscoped_failure_does_not_confirm_root_capacity() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "failed", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('error','thread','run',NULL,'error',1,'failed',?1,?2)",
            params![AT,json!({"failure":{"class":"provider_error","code":"serverOverloaded"}}).to_string()]
        ).unwrap();
        let snapshot = read_snapshot(&connection, &source).unwrap();
        assert!(snapshot.threads[0].capacity_alert.is_none());
        assert_eq!(
            snapshot.threads[0].session.notification_type.as_deref(),
            Some("t3code_error")
        );
    }

    #[test]
    fn incomplete_error_does_not_abort_poll_or_raise_capacity_alert() {
        let (_directory, source, connection) = fixture();
        add_run(
            &connection,
            "run",
            1,
            "failed",
            json!({"rootNodeId":"root"}),
        );
        add_thread(&connection, "other", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('error','thread','run','root','error',1,'failed',?1,?2)",
            params![AT, json!({"failure":{"code":"serverOverloaded"}}).to_string()],
        ).unwrap();
        let snapshot = read_snapshot(&connection, &source).unwrap();
        assert_eq!(snapshot.threads.len(), 2);
        assert!(snapshot.threads.iter().all(|t| t.capacity_alert.is_none()));
    }

    #[test]
    fn side_chat_provider_suppresses_its_hosted_hook_without_an_ordinal() {
        let (_directory, source, connection) = fixture();
        add_thread(&connection, "side", json!({"lineage":{"sideChat":true}}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('side-provider','side',?1)",
            [json!({"nativeThreadRef":{"driver":"acpRegistry","nativeId":"side-id","strength":"strong"}}).to_string()],
        ).unwrap();
        let snapshot = read_snapshot(&connection, &source).unwrap();
        assert_eq!(snapshot.threads.len(), 1);
        assert!(snapshot
            .provider_sessions
            .iter()
            .any(|p| p.harness == "acpRegistry" && p.id == "side-id"));
    }

    #[test]
    fn structured_capacity_is_exact_root_current_turn_and_deduplicated() {
        let (_directory, source, connection) = fixture();
        connection.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('provider', 'thread', ?1)",
            [json!({"firstRunOrdinal":1,"nativeThreadRef":{"driver":"codex","nativeId":"native","strength":"strong"}}).to_string()],
        ).unwrap();
        add_run(
            &connection,
            "failed",
            1,
            "failed",
            json!({"rootNodeId":"root"}),
        );
        let mut state = HookState::default();
        apply_snapshots(&mut state, &[read_snapshot(&connection, &source).unwrap()]);
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('failure', 'thread', 'failed', 'root', 'error', 1, 'failed', ?1, ?2)",
            params![AT, json!({"failure":{"class":"provider_error","code":"serverOverloaded"}}).to_string()],
        ).unwrap();
        let snapshot = read_snapshot(&connection, &source).unwrap();
        let id = snapshot.threads[0].id.clone();
        let mut native = snapshot.threads[0].session.clone();
        native.harness = Some("codex".into());
        native.t3_hosted = Some(true);
        state.sessions.insert("native".into(), native);
        state.capacity_alert = Some(CapacityAlert {
            id: "native:terminal".into(),
            session_id: "native".into(),
            occurred_at: LATER.into(),
        });
        assert!(apply_snapshots(&mut state, std::slice::from_ref(&snapshot)));
        assert!(state.sessions[&id].is_capacity());
        assert_eq!(state.capacity_alert.as_ref().unwrap().session_id, id);
        assert!(!apply_snapshots(&mut state, &[snapshot]));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('new-error', 'thread', 'failed', 'root', 'error', 2, 'failed', ?1, ?2)",
            params![AT, json!({"failure":{"class":"provider_error","code":null}}).to_string()],
        ).unwrap();
        assert!(
            !read_snapshot(&connection, &source).unwrap().threads[0]
                .session
                .is_capacity(),
            "latest root error replaces older overload"
        );
        connection
            .execute(
                "DELETE FROM orchestration_v2_projection_turn_items WHERE turn_item_id='new-error'",
                [],
            )
            .unwrap();
        for failure in [
            json!({"class":"provider_error","code":null,"message":"serverOverloaded"}),
            json!({"class":"usage_limit","code":"serverOverloaded"}),
            json!({"class":"provider_error","code":"rateLimitExceeded"}),
        ] {
            connection
                .execute(
                    "UPDATE orchestration_v2_projection_turn_items SET payload_json=?1",
                    [json!({"failure":failure}).to_string()],
                )
                .unwrap();
            assert!(!read_snapshot(&connection, &source).unwrap().threads[0]
                .session
                .is_capacity());
        }
        connection.execute("UPDATE orchestration_v2_projection_turn_items SET payload_json=?1, node_id='child'", [json!({"failure":{"class":"provider_error","code":"serverOverloaded"}}).to_string()]).unwrap();
        assert!(!read_snapshot(&connection, &source).unwrap().threads[0]
            .session
            .is_capacity());
        connection
            .execute(
                "UPDATE orchestration_v2_projection_turn_items SET node_id='root'",
                [],
            )
            .unwrap();
        add_run(&connection, "retry", 2, "running", json!({}));
        let retry = read_snapshot(&connection, &source).unwrap();
        apply_snapshots(&mut state, &[retry]);
        assert_eq!(state.sessions[&id].status, Status::Active);
    }

    #[test]
    fn new_thread_can_fail_between_polls_without_replaying_initial_history() {
        let (_directory, source, connection) = fixture();
        let mut state = HookState::default();
        connection
            .execute("DELETE FROM orchestration_v2_projection_threads", [])
            .unwrap();
        let initial = read_snapshot(&connection, &source).unwrap();
        apply_snapshots_at(&mut state, &[initial], AT.parse().unwrap());
        add_thread(&connection, "fast", json!({}));
        connection.execute(
            r#"INSERT INTO orchestration_v2_projection_runs VALUES ('run','fast',1,'failed',?1,?1,'{"rootNodeId":"root"}')"#,
            [LATER],
        ).unwrap();
        connection.execute(
            r#"INSERT INTO orchestration_v2_projection_turn_items VALUES ('error','fast','run','root','error',1,'failed',?1,'{"failure":{"class":"provider_error","code":"serverOverloaded"}}')"#,
            [LATER],
        ).unwrap();
        let snapshot = read_snapshot(&connection, &source).unwrap();
        let now = LATER.parse().unwrap();
        let mut cold = HookState::default();
        apply_snapshots_at(&mut cold, std::slice::from_ref(&snapshot), now);
        assert!(cold.capacity_alert.is_none());
        let mut offline = state.clone();
        apply_snapshots_at(
            &mut offline,
            &[Snapshot {
                source: source.key.clone(),
                ..Default::default()
            }],
            now,
        );
        apply_snapshots_at(&mut offline, std::slice::from_ref(&snapshot), now);
        assert!(offline.capacity_alert.is_none());
        apply_snapshots_at(&mut state, std::slice::from_ref(&snapshot), now);
        assert_eq!(
            state.capacity_alert.as_ref().unwrap().session_id,
            format!("{}fast", source.key)
        );
        assert!(!apply_snapshots_at(&mut state, &[snapshot], now));
    }

    #[test]
    fn first_snapshot_establishes_history_without_effects_then_live_events_publish() {
        let (_directory, source, connection) = fixture();
        let mut state = HookState::default();
        for (ordinal, at) in [(1, AT), (2, LATER)] {
            let request = format!("question-{ordinal}");
            let run = format!("run-{ordinal}");
            add_run(
                &connection,
                &run,
                ordinal,
                "failed",
                json!({"rootNodeId":"root"}),
            );
            connection.execute(
                "INSERT INTO orchestration_v2_projection_runtime_requests VALUES (?1, 'thread', 'user_input', 'resolved', ?2, ?2, ?3)",
                params![request, at, json!({"decision":"cancel"}).to_string()],
            ).unwrap();
            connection.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES (?1, 'thread', ?2, 'root', 'user_input_request', ?3, 'cancelled', ?4, ?5)",
                params![format!("item-{ordinal}"), run, ordinal * 2, at, json!({"requestId":request,"questions":[{"id":"q"}]}).to_string()],
            ).unwrap();
            connection.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES (?1, 'thread', ?2, 'root', 'error', ?3, 'failed', ?4, ?5)",
                params![format!("error-{ordinal}"), run, ordinal * 2 + 1, at, json!({"failure":{"class":"provider_error","code":"serverOverloaded"}}).to_string()],
            ).unwrap();
            let snapshot = read_snapshot(&connection, &source).unwrap();
            let id = snapshot.threads[0].id.clone();
            assert!(apply_snapshots(&mut state, std::slice::from_ref(&snapshot)));
            assert!(state.sessions[&id].is_capacity());
            assert_eq!(state.sessions[&id].question_skipped_at.as_deref(), Some(at));
            assert_eq!(state.question_expiry.is_some(), ordinal == 2);
            assert_eq!(state.capacity_alert.is_some(), ordinal == 2);
            assert!(
                !apply_snapshots(&mut state, &[snapshot]),
                "unchanged baseline cannot publish delayed history"
            );
        }
    }

    #[test]
    fn newer_user_message_clears_skip_note_without_model_activity_or_scan_replay() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "running", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('question', 'thread', 'user_input', 'resolved', ?1, ?1, ?2)",
            params![AT, json!({"decision":"cancel","responseCapability":{"type":"message"}}).to_string()],
        ).unwrap();
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('question-item', 'thread', 'run', 'root', 'user_input_request', 1, 'cancelled', ?1, ?2)",
            params![AT, json!({"requestId":"question","questions":[{"id":"q"}]}).to_string()],
        ).unwrap();
        let mut state = HookState::default();
        let initial = read_snapshot(&connection, &source).unwrap();
        let id = initial.threads[0].id.clone();
        apply_snapshots(&mut state, &[initial]);
        assert_eq!(state.sessions[&id].question_skipped_at.as_deref(), Some(AT));
        connection.execute("INSERT INTO orchestration_v2_projection_messages VALUES ('automatic', 'thread', 'user', ?1, ?2, 'run')",
            params![LATER, json!({"createdBy":"agent","text":"automatic followup"}).to_string()]).unwrap();
        connection.execute("INSERT INTO orchestration_v2_projection_messages VALUES ('model', 'thread', 'assistant', ?1, '{}', 'run')", [LATER]).unwrap();
        connection.execute("INSERT INTO orchestration_v2_projection_messages VALUES ('older-user', 'thread', 'user', ?1, ?2, 'run')",
            params![LATER, json!({"createdBy":"user","createdAt":"2026-11-06T09:59:00Z"}).to_string()]).unwrap();
        connection
            .execute(
                "UPDATE orchestration_v2_projection_threads SET title='Renamed'",
                [],
            )
            .unwrap();
        connection
            .execute(
                "UPDATE orchestration_v2_projection_runs SET status='completed'",
                [],
            )
            .unwrap();
        apply_snapshots(&mut state, &[read_snapshot(&connection, &source).unwrap()]);
        assert_eq!(state.sessions[&id].question_skipped_at.as_deref(), Some(AT));
        // A steering message can be sent in the same run; no new run is required.
        connection.execute("INSERT INTO orchestration_v2_projection_messages VALUES ('steer', 'thread', 'user', ?1, ?2, 'run')",
            params![LATER, json!({"createdBy":"user","createdAt":LATER}).to_string()]).unwrap();
        let current = read_snapshot(&connection, &source).unwrap();
        apply_snapshots(&mut state, std::slice::from_ref(&current));
        assert!(state.sessions[&id].question_skipped_at.is_none());
        assert!(state.question_expiry.is_none());
        assert!(
            current.threads[0].question_expiry.is_some(),
            "dedup evidence survives note clearing"
        );
        let mut restored: HookState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(!apply_snapshots(
            &mut restored,
            std::slice::from_ref(&current)
        ));
        assert!(restored.sessions[&id].question_skipped_at.is_none());
        assert!(restored.question_expiry.is_none());
        restored.sessions.get_mut(&id).unwrap().question_skipped_at = Some(AT.into());
        apply_snapshots(&mut restored, &[current]);
        assert!(
            restored.sessions[&id].question_skipped_at.is_none(),
            "merge cannot restore obsolete note"
        );
        connection.execute("INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('question-z', 'thread', 'user_input', 'resolved', ?1, ?1, ?2)",
            params![AT, json!({"decision":"cancel"}).to_string()]).unwrap();
        connection.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES ('late-item', 'thread', 'run', 'root', 'user_input_request', 2, 'cancelled', ?1, ?2)",
            params![AT, json!({"requestId":"question-z","questions":[{"id":"q"}]}).to_string()]).unwrap();
        let late = read_snapshot(&connection, &source).unwrap();
        apply_snapshots(&mut restored, std::slice::from_ref(&late));
        assert!(
            restored.question_expiry.is_none(),
            "late history predating user message cannot replay scan"
        );
        assert!(restored.t3_threads[&id]
            .question_skipped_id
            .as_deref()
            .unwrap()
            .ends_with(":question-z"));
        assert!(!apply_snapshots(&mut restored, &[late]));
    }

    #[test]
    fn question_skips_require_structured_closure_and_real_question_and_keep_exact_chat() {
        let (_directory, source, connection) = fixture();
        connection.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('provider', 'thread', ?1)",
            [json!({"firstRunOrdinal":1,"nativeThreadRef":{"driver":"codex","nativeId":"native","strength":"strong"}}).to_string()],
        ).unwrap();
        add_thread(&connection, "other", json!({}));
        add_run(&connection, "run", 1, "completed", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('question', 'thread', 'user_input', 'pending', ?1, NULL, ?2)",
            params![AT, json!({"responseCapability":{"type":"message"}}).to_string()],
        ).unwrap();
        connection.execute(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES ('question-item', 'thread', 'run', 'root', 'user_input_request', 1, 'waiting', ?1, ?2)",
            params![AT, json!({"requestId":"question","questions":[{"id":"q"}]}).to_string()],
        ).unwrap();
        let mut state = HookState::default();
        let initial = read_snapshot(&connection, &source).unwrap();
        let id = format!("{}thread", source.key);
        apply_snapshots(&mut state, &[initial]);
        assert_eq!(state.sessions[&id].status, Status::NeedsHelp);
        assert!(
            state.question_expiry.is_none(),
            "terminal run does not close message question"
        );
        for (status, decision, answers, expected) in [
            ("resolved", None, Some(json!({"q":"yes"})), false),
            ("resolved", None, None, false),
            ("failed", None, None, false),
            ("resolved", Some("cancel"), None, true),
            ("expired", None, None, true),
            ("cancelled", None, None, true),
        ] {
            connection.execute("UPDATE orchestration_v2_projection_runtime_requests SET status=?1, resolved_at=?2, payload_json=?3",
                params![status, LATER, json!({"responseCapability":{"type":"message"},"decision":decision,"answers":answers}).to_string()]).unwrap();
            let snapshot = read_snapshot(&connection, &source).unwrap();
            let thread = snapshot.threads.iter().find(|t| t.id == id).unwrap();
            assert_eq!(
                thread.question_expiry.is_some(),
                expected,
                "{status} {decision:?}"
            );
        }
        for status in ["expired", "cancelled"] {
            connection.execute("UPDATE orchestration_v2_projection_runtime_requests SET status=?1, payload_json=?2",
                params![status, json!({"responseCapability":{"type":"not_resumable"}}).to_string()]).unwrap();
            let snapshot = read_snapshot(&connection, &source).unwrap();
            let thread = snapshot
                .threads
                .iter()
                .find(|thread| thread.id == id)
                .unwrap();
            assert!(
                thread.question_expiry.is_none(),
                "recovered request {status} is not a user skip"
            );
            assert!(thread.session.question_skipped_at.is_none());
            let mut recovery = state.clone();
            apply_snapshots(&mut recovery, &[snapshot]);
            assert!(recovery.question_expiry.is_none());
        }
        connection.execute("UPDATE orchestration_v2_projection_runtime_requests SET status='resolved', payload_json=?1",
            [json!({"responseCapability":{"type":"message"},"decision":"cancel"}).to_string()]).unwrap();
        connection.execute("UPDATE orchestration_v2_projection_turn_items SET status='failed' WHERE turn_item_id='question-item'", []).unwrap();
        assert!(
            thread_facts(&connection, "thread")
                .unwrap()
                .skipped
                .is_none(),
            "failed question creation has no displayed-question proof"
        );
        connection.execute("UPDATE orchestration_v2_projection_turn_items SET status='cancelled' WHERE turn_item_id='question-item'", []).unwrap();
        let closed = read_snapshot(&connection, &source).unwrap();
        let mut native = state.sessions[&id].clone();
        native.harness = Some("codex".into());
        native.t3_hosted = Some(true);
        state.sessions.insert("native".into(), native);
        state.question_expiry = Some(QuestionExpiry {
            id: "native:turn:question".into(),
            session_id: Some("native".into()),
            occurred_at: "2026-11-06T10:02:00Z".into(),
        });
        apply_snapshots(&mut state, std::slice::from_ref(&closed));
        assert_eq!(
            state.sessions[&id].question_skipped_at.as_deref(),
            Some(LATER)
        );
        assert_eq!(
            state.sessions[&format!("{}other", source.key)].question_skipped_at,
            None
        );
        assert_eq!(
            state
                .question_expiry
                .as_ref()
                .unwrap()
                .session_id
                .as_deref(),
            Some(id.as_str())
        );
        assert!(!apply_snapshots(&mut state, std::slice::from_ref(&closed)));
        let mut restored: HookState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(!apply_snapshots(
            &mut restored,
            std::slice::from_ref(&closed)
        ));
        dismiss(&mut restored, &id);
        restored.sessions.remove(&id);
        apply_snapshots(&mut restored, &[closed]);
        assert!(!restored.sessions.contains_key(&id));
        connection.execute("DELETE FROM orchestration_v2_projection_turn_items WHERE type='user_input_request'", []).unwrap();
        assert!(thread_facts(&connection, "thread")
            .unwrap()
            .skipped
            .is_none());
    }

    #[test]
    fn imported_history_does_not_suppress_native_sessions() {
        for (driver, harness) in [
            ("codex", Some("codex")),
            ("claudeAgent", None),
            ("opencode", Some("opencode")),
        ] {
            let (_directory, source, connection) = fixture();
            let mut native = read_snapshot(&connection, &source).unwrap().threads[0]
                .session
                .clone();
            native.harness = harness.map(str::to_owned);
            native.status = Status::Active;
            connection.execute(
                "UPDATE orchestration_v2_projection_threads SET active_provider_thread_id = 'provider', payload_json = ?1",
                [json!({"historyOrigin":"v1_import","settledOverride":"settled"}).to_string()],
            ).unwrap();
            connection.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('provider', 'thread', ?1)",
                [json!({"providerSessionId":null,"firstRunOrdinal":null,
                    "nativeThreadRef":{"driver":driver,"nativeId":"native","strength":"strong"}}).to_string()],
            ).unwrap();
            let mut state = HookState::default();
            state.sessions.insert("native".into(), native.clone());
            apply_snapshots(&mut state, &[read_snapshot(&connection, &source).unwrap()]);
            hide_provider_sessions(&mut state, Some(Utc::now()));
            assert!(
                state.sessions.contains_key("native"),
                "importing {driver} must not claim its native session"
            );

            // Opening an imported conversation attaches a runtime before any turn.
            connection.execute("UPDATE orchestration_v2_projection_provider_threads SET payload_json = json_set(payload_json, '$.providerSessionId', 'opened')", []).unwrap();
            apply_snapshots(&mut state, &[read_snapshot(&connection, &source).unwrap()]);
            hide_provider_sessions(&mut state, Some(Utc::now()));
            assert!(
                state.sessions.contains_key("native"),
                "opening imported history must not claim it"
            );

            // Manual imports have the same native reference but no historyOrigin.
            connection
                .execute(
                    "UPDATE orchestration_v2_projection_threads SET payload_json = '{}'",
                    [],
                )
                .unwrap();
            let manual = read_snapshot(&connection, &source).unwrap();
            assert!(manual.threads.is_empty(), "manual imports need T3 work too");
            assert!(manual.provider_sessions.is_empty());

            add_run(
                &connection,
                "continued",
                1,
                "running",
                json!({"providerThreadId":"provider"}),
            );
            connection.execute("UPDATE orchestration_v2_projection_provider_threads SET payload_json = json_set(payload_json, '$.firstRunOrdinal', 1)", []).unwrap();
            let continued = read_snapshot(&connection, &source).unwrap();
            assert_eq!(continued.threads.len(), 1);
            apply_snapshots(&mut state, &[continued]);
            hide_provider_sessions(&mut state, Some(Utc::now()));
            assert!(
                !state.sessions.contains_key("native"),
                "real T3 work must still deduplicate {driver}"
            );
            native.t3_hosted = Some(false);
            state.sessions.insert("native".into(), native);
            hide_provider_sessions(&mut state, Some(Utc::now()));
            assert!(
                state.sessions.contains_key("native"),
                "native resumes must remain independent"
            );
        }
    }

    #[test]
    fn imported_history_is_not_live_t3_work_until_a_t3_run() {
        let (_directory, source, connection) = fixture();
        connection
            .execute(
                "UPDATE orchestration_v2_projection_threads SET payload_json = ?1",
                [json!({"historyOrigin":"v1_import","settledOverride":"active"}).to_string()],
            )
            .unwrap();
        connection.execute(
            "INSERT INTO orchestration_v2_projection_messages (message_id,thread_id,role,updated_at,payload_json,run_id) VALUES ('imported-message','thread','user',?1,?2,NULL)",
            params![AT, json!({"text":"Imported history","createdBy":"user"}).to_string()],
        ).unwrap();
        assert!(read_snapshot(&connection, &source)
            .unwrap()
            .threads
            .is_empty());
        connection.execute("UPDATE orchestration_v2_projection_threads SET title = 'Renamed import', updated_at = ?1", [LATER]).unwrap();
        assert!(read_snapshot(&connection, &source)
            .unwrap()
            .threads
            .is_empty());
        add_run(&connection, "continued", 1, "running", json!({}));
        assert_eq!(status(&connection, &source), Status::Active);
    }

    #[test]
    fn settlement_index_and_legacy_schema_produce_the_same_snapshot() {
        let (_directory, source, db) = fixture();
        for id in ["settled", "archived", "deleted"] {
            add_thread(&db, id, json!({"settledOverride":"settled"}));
        }
        add_thread(&db, "reopened", json!({"settledOverride":"active"}));
        db.execute_batch("UPDATE orchestration_v2_projection_threads SET archived_at = 'then' WHERE thread_id IN ('archived','deleted');
            UPDATE orchestration_v2_projection_threads SET deleted_at = 'later' WHERE thread_id = 'deleted';").unwrap();
        let baseline = read_snapshot(&db, &source).unwrap();
        assert_eq!(baseline.threads.len(), 2);
        assert!(baseline
            .settled_threads
            .contains(&format!("{}settled", source.key)));
        assert!(baseline
            .archived_threads
            .contains_key(&format!("{}archived", source.key)));
        assert!(baseline
            .deleted_threads
            .contains(&format!("{}deleted", source.key)));
        db.execute_batch("CREATE INDEX active_shell ON orchestration_v2_projection_threads(
            updated_at, thread_id, CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.settledOverride') END)
            WHERE deleted_at IS NULL AND archived_at IS NULL;").unwrap();
        assert!(read_snapshot(&db, &source).unwrap() == baseline);
    }

    #[test]
    fn settlement_removes_local_session_and_keeps_provider_deduplication() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "completed", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('provider', 'thread', ?1)",
            [json!({"firstRunOrdinal":1,"nativeThreadRef":{"driver":"codex","nativeId":"native","strength":"strong"}}).to_string()],
        ).unwrap();
        let initial = read_snapshot(&connection, &source).unwrap();
        let id = &initial.threads[0].id;
        let mut native = initial.threads[0].session.clone();
        native.harness = Some("codex".into());
        let mut state = HookState::default();
        apply_snapshots(&mut state, std::slice::from_ref(&initial));
        assert_eq!(state.sessions[id].status, Status::Inactive);
        state.sessions.insert("native".into(), native);
        state.question_expiry = Some(QuestionExpiry {
            id: format!("{id}:question"),
            session_id: Some(id.clone()),
            occurred_at: AT.into(),
        });
        state.capacity_alert = Some(CapacityAlert {
            id: format!("{id}:run"),
            session_id: id.clone(),
            occurred_at: AT.into(),
        });

        connection.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.settledOverride', 'settled')",
            [],
        ).unwrap();
        let settled = read_snapshot(&connection, &source).unwrap();
        assert!(settled.threads.is_empty());
        assert!(apply_snapshots(&mut state, std::slice::from_ref(&settled)));
        assert!(state.question_expiry.is_none());
        assert!(state.capacity_alert.is_none());
        let mut display = state.clone();
        hide_provider_sessions(&mut display, Some(Utc::now()));
        assert!(display.sessions.is_empty());
        assert!(!apply_snapshots(&mut state, std::slice::from_ref(&settled)));

        let mut restored: HookState = serde_json::from_value(json!(state)).unwrap();
        apply_snapshots(&mut restored, std::slice::from_ref(&initial));
        assert_eq!(restored.sessions[id].status, Status::Inactive);

        dismiss(&mut restored, id);
        restored.sessions.remove(id);
        apply_snapshots(&mut restored, &[settled]);
        apply_snapshots(&mut restored, std::slice::from_ref(&initial));
        assert!(!restored.sessions.contains_key(id));
    }

    #[test]
    fn archived_thread_stays_hidden_until_a_new_user_message() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "completed", json!({}));
        let snapshot = || read_snapshot(&connection, &source).unwrap();
        let initial = snapshot();
        let id = &initial.threads[0].id;
        let mut state = HookState::default();
        apply_snapshots(&mut state, std::slice::from_ref(&initial));
        assert!(state.sessions.contains_key(id));

        connection
            .execute(
                "UPDATE orchestration_v2_projection_threads SET archived_at = ?1, updated_at = ?1",
                [LATER],
            )
            .unwrap();
        let archived = snapshot();
        let mut cold = HookState::default();
        apply_snapshots(&mut cold, std::slice::from_ref(&archived));
        apply_snapshots(&mut state, &[archived]);
        assert!(!state.sessions.contains_key(id));
        let mut state: HookState = serde_json::from_value(json!(state)).unwrap();

        connection.execute(
            "UPDATE orchestration_v2_projection_threads SET archived_at = NULL, title = 'Renamed'",
            [],
        ).unwrap();
        for (id, author, at) in [
            ("earlier-message", "user", AT),
            ("background", "agent", "2026-11-06T10:02:00Z"),
        ] {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_messages VALUES (?1, 'thread', 'user', ?2, ?3, 'run')",
                params![id, at, json!({"createdBy":author}).to_string()],
            ).unwrap();
        }
        apply_snapshots(&mut state, &[snapshot()]);
        assert!(!state.sessions.contains_key(id));
        apply_snapshots(&mut cold, &[snapshot()]);
        assert!(!cold.sessions.contains_key(id), "first seen while archived");

        connection.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES ('new-message', 'thread', 'user', ?1, ?2, 'run')",
            params!["2026-11-06T10:03:00Z", json!({"createdBy":"user"}).to_string()],
        ).unwrap();
        apply_snapshots(&mut state, &[snapshot()]);
        assert_eq!(state.sessions[id].name.as_deref(), Some("Renamed"));
        assert!(state.t3_threads[id].archived_at.is_none());
        apply_snapshots(&mut cold, &[snapshot()]);
        assert!(cold.sessions.contains_key(id));
    }

    #[test]
    fn explicit_deletion_removes_a_recent_thread_and_its_alerts() {
        let (_directory, source, connection) = fixture();
        let initial = read_snapshot(&connection, &source).unwrap();
        let id = &initial.threads[0].id;
        let mut state = HookState::default();
        apply_snapshots(&mut state, std::slice::from_ref(&initial));
        apply_snapshots(
            &mut state,
            &[Snapshot {
                source: source.key.clone(),
                ..Default::default()
            }],
        );
        assert_eq!(state.sessions[id].status, Status::Done);
        state.question_expiry = Some(QuestionExpiry {
            id: "skipped".into(),
            session_id: Some(id.clone()),
            occurred_at: AT.into(),
        });
        state.capacity_alert = Some(CapacityAlert {
            id: "capacity".into(),
            session_id: id.clone(),
            occurred_at: AT.into(),
        });
        connection
            .execute(
                "UPDATE orchestration_v2_projection_threads SET deleted_at = ?1",
                [LATER],
            )
            .unwrap();
        let deleted = read_snapshot(&connection, &source).unwrap();
        assert!(deleted.deleted_threads.contains(id));
        apply_snapshots(&mut state, &[deleted]);
        assert!(!state.sessions.contains_key(id));
        assert!(!state.t3_threads.contains_key(id));
        assert!(state.question_expiry.is_none());
        assert!(state.capacity_alert.is_none());
    }

    #[test]
    fn snooze_expiry_restores_current_status_from_the_same_snapshot() {
        let (_directory, source, connection) = fixture();
        connection.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('question', 'thread', 'user_input', 'pending', ?1, NULL, '{}')",
            [AT],
        ).unwrap();
        let initial = read_snapshot(&connection, &source).unwrap();
        let id = &initial.threads[0].id;
        let mut state = HookState::default();
        apply_snapshots(&mut state, std::slice::from_ref(&initial));
        assert_eq!(state.sessions[id].status, Status::NeedsHelp);
        state.capacity_alert = Some(CapacityAlert {
            id: "old-alert".into(),
            session_id: id.clone(),
            occurred_at: AT.into(),
        });
        connection.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.snoozedAt', ?1, '$.snoozedUntil', ?2)",
            [AT, LATER],
        ).unwrap();
        let snoozed = read_snapshot(&connection, &source).unwrap();
        apply_snapshots_at(
            &mut state,
            std::slice::from_ref(&snoozed),
            AT.parse().unwrap(),
        );
        assert!(state.sessions.is_empty());
        assert!(state.capacity_alert.is_none());
        // Older hook binaries can drop the flag when they rewrite state.json.
        state.t3_threads.get_mut(id).unwrap().snoozed = false;
        apply_snapshots_at(
            &mut state,
            std::slice::from_ref(&snoozed),
            AT.parse().unwrap(),
        );
        assert!(state.t3_threads[id].snoozed);
        let mut restored: HookState = serde_json::from_value(json!(state)).unwrap();
        apply_snapshots_at(&mut restored, &[snoozed], LATER.parse().unwrap());
        assert_eq!(restored.sessions[id].status, Status::NeedsHelp);
        assert!(restored.question_expiry.is_none());
        assert!(restored.capacity_alert.is_none());
    }

    #[test]
    fn snoozed_thread_alerts_for_new_capacity_failure_but_does_not_replay_the_old_one() {
        let (_directory, source, connection) = fixture();
        let until = "2026-11-06T11:00:00Z";
        let failed_at = "2026-11-06T10:02:00Z";
        connection.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.snoozedAt', ?1, '$.snoozedUntil', ?2)",
            [LATER, until],
        ).unwrap();
        let fail = |run, ordinal, at| {
            add_run(
                &connection,
                run,
                ordinal,
                "failed",
                json!({"rootNodeId":"root"}),
            );
            connection.execute(
                "UPDATE orchestration_v2_projection_runs SET completed_at = ?1 WHERE run_id = ?2",
                [at, run],
            ).unwrap();
            connection.execute(
                "INSERT INTO orchestration_v2_projection_turn_items VALUES (?1, 'thread', ?1, 'root', 'error', 1, 'failed', ?2, '{\"failure\":{\"class\":\"provider_error\",\"code\":\"serverOverloaded\"}}')",
                [run, at],
            ).unwrap();
        };
        fail("old-failure", 1, AT);
        let snoozed = read_snapshot(&connection, &source).unwrap();
        let id = &snoozed.threads[0].id;
        let mut state = HookState::default();
        apply_snapshots_at(
            &mut state,
            std::slice::from_ref(&snoozed),
            LATER.parse().unwrap(),
        );
        assert!(!state.sessions.contains_key(id));
        assert!(state.capacity_alert.is_none());

        let mut expired = state.clone();
        apply_snapshots_at(
            &mut expired,
            std::slice::from_ref(&snoozed),
            until.parse().unwrap(),
        );
        assert!(expired.sessions[id].is_capacity());
        assert!(expired.capacity_alert.is_none());

        connection.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('approval', 'thread', 'command', 'pending', ?1, NULL, '{}')",
            [failed_at],
        ).unwrap();
        let approval = read_snapshot(&connection, &source).unwrap();
        let mut unrelated_wake = state.clone();
        apply_snapshots_at(&mut unrelated_wake, &[approval], failed_at.parse().unwrap());
        assert!(unrelated_wake.sessions[id].is_capacity());
        assert!(unrelated_wake.capacity_alert.is_none());
        connection
            .execute(
                "DELETE FROM orchestration_v2_projection_runtime_requests",
                [],
            )
            .unwrap();

        fail("new-failure", 2, failed_at);
        let awake = read_snapshot(&connection, &source).unwrap();
        assert!(awake.threads[0].snoozed_until.is_none());
        let now = failed_at.parse().unwrap();
        apply_snapshots_at(&mut state, std::slice::from_ref(&awake), now);
        assert!(state.sessions[id].is_capacity());
        assert_eq!(state.capacity_alert, awake.threads[0].capacity_alert);
        assert!(!apply_snapshots_at(&mut state, &[awake], now));
    }

    #[test]
    fn local_snooze_wakes_early_for_a_new_question_failure_or_guest_message() {
        let (_directory, source, connection) = fixture();
        let until = "2026-11-06T11:00:00Z";
        connection.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.snoozedAt', ?1, '$.snoozedUntil', ?2)",
            [AT, until],
        ).unwrap();
        let snooze = || read_snapshot(&connection, &source).unwrap().threads[0].snoozed_until;
        assert_eq!(snooze(), until.parse().ok());

        connection.execute(
            "INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('question', 'thread', 'user_input', 'pending', ?1, NULL, '{}')",
            [LATER],
        ).unwrap();
        assert!(snooze().is_none());
        connection
            .execute(
                "DELETE FROM orchestration_v2_projection_runtime_requests",
                [],
            )
            .unwrap();

        add_run(&connection, "run", 1, "failed", json!({}));
        connection
            .execute(
                "UPDATE orchestration_v2_projection_runs SET completed_at = ?1",
                [AT],
            )
            .unwrap();
        assert_eq!(snooze(), until.parse().ok());
        connection
            .execute(
                "UPDATE orchestration_v2_projection_runs SET completed_at = ?1",
                [LATER],
            )
            .unwrap();
        assert!(snooze().is_none());
        connection
            .execute("DELETE FROM orchestration_v2_projection_runs", [])
            .unwrap();

        connection.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.guestShare', json(?1))",
            [json!({"messages":[{"status":"pending"}]}).to_string()],
        ).unwrap();
        assert!(snooze().is_none());
    }

    #[test]
    fn new_hosted_freehand_hooks_wait_one_poll_for_the_native_reference() {
        let now = AT.parse::<DateTime<Utc>>().unwrap();
        let state: HookState = serde_json::from_value(json!({"sessions": {
            "freehand:acp": {"harness":"freehand", "t3_hosted":true, "status":"inactive", "last_updated":AT},
            "freehand:cli": {"harness":"freehand", "t3_hosted":false, "status":"active", "last_updated":AT}
        }})).unwrap();
        let mut initial = state.clone();
        hide_provider_sessions_at(&mut initial, None, now + POLL_INTERVAL);
        assert_eq!(initial.sessions.len(), 1);
        assert!(initial.sessions.contains_key("freehand:cli"));
        let mut fresh = state.clone();
        hide_provider_sessions_at(&mut fresh, Some(now), now);
        assert!(!fresh.sessions.contains_key("freehand:acp"));
        let mut stale = state.clone();
        hide_provider_sessions_at(
            &mut stale,
            Some(now - Duration::from_millis(1)),
            now + POLL_INTERVAL,
        );
        assert!(!stale.sessions.contains_key("freehand:acp"));
        let mut early = state.clone();
        hide_provider_sessions_at(
            &mut early,
            Some(now + Duration::from_millis(100)),
            now + Duration::from_secs(5),
        );
        assert!(
            !early.sessions.contains_key("freehand:acp"),
            "the early poll missed the provider ID"
        );
        let mut fractional = state.clone();
        fractional
            .sessions
            .get_mut("freehand:acp")
            .unwrap()
            .last_updated = (now + Duration::from_millis(810)).to_rfc3339();
        hide_provider_sessions_at(
            &mut fractional,
            Some(now + POLL_INTERVAL),
            now + POLL_INTERVAL,
        );
        assert!(!fractional.sessions.contains_key("freehand:acp"));
        let mut unmatched = state;
        hide_provider_sessions_at(
            &mut unmatched,
            Some(now + POLL_INTERVAL),
            now + POLL_INTERVAL,
        );
        assert!(unmatched.sessions.contains_key("freehand:acp"));
    }

    #[test]
    fn freehand_acp_uses_the_host_thread_only_for_a_matching_hosted_session() {
        let (_directory, source, connection) = fixture();
        let sid = "20261217-030000-abcdef";
        let key = format!("freehand:{sid}");
        let mut row = read_snapshot(&connection, &source).unwrap().threads[0]
            .session
            .clone();
        row.harness = Some("freehand".into());
        row.t3_hosted = Some(true);
        let mut state = HookState::default();
        state.sessions.insert(key.clone(), row.clone());
        connection.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('provider', 'thread', ?1)",
            [json!({"providerInstanceId":"custom-name","providerSessionId":"different-id",
                "nativeThreadRef":{"driver":"acpRegistry","nativeId":sid,"strength":"strong"}}).to_string()],
        ).unwrap();
        let display = |state: &mut HookState| {
            apply_snapshots(state, &[read_snapshot(&connection, &source).unwrap()]);
            let mut display = state.clone();
            hide_provider_sessions_at(
                &mut display,
                Some(LATER.parse().unwrap()),
                LATER.parse().unwrap(),
            );
            display.sessions
        };
        assert!(
            display(&mut state).contains_key(&key),
            "history alone owns nothing"
        );
        add_run(&connection, "run", 1, "running", json!({}));
        connection.execute("UPDATE orchestration_v2_projection_provider_threads SET payload_json = json_set(payload_json, '$.firstRunOrdinal', 1)", []).unwrap();
        add_thread(
            &connection,
            "child",
            json!({"lineage":{"relationshipToParent":"subagent"}}),
        );
        connection.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('child-provider', 'child', ?1)",
            [json!({"nativeThreadRef":{"driver":"acpRegistry","nativeId":"child-id","strength":"strong"}}).to_string()],
        ).unwrap();
        state
            .sessions
            .insert("freehand:child-id".into(), row.clone());
        let thread = format!("{}thread", source.key);
        state
            .sessions
            .insert(format!("{key}:0123456789abcdef"), row.clone());
        let running = display(&mut state);
        assert_eq!(running[&thread].status, Status::Active);
        assert_eq!(
            running.len(),
            1,
            "the native paused row would turn the lamp yellow"
        );
        for kind in ["user_input", "command"] {
            connection
                .execute(
                    "INSERT OR REPLACE INTO orchestration_v2_projection_runtime_requests
                     VALUES ('request', 'thread', ?1, 'pending', ?2, NULL, '{}')",
                    [kind, AT],
                )
                .unwrap();
            let waiting = display(&mut state);
            assert_eq!(waiting.len(), 1);
            assert_eq!(waiting[&thread].status, Status::NeedsHelp);
            assert_eq!(
                waiting[&thread].notification_type,
                Some(format!("t3code_{kind}"))
            );
        }
        connection
            .execute_batch(
                "UPDATE orchestration_v2_projection_runtime_requests SET status='resolved';
                 UPDATE orchestration_v2_projection_runs SET status='completed';",
            )
            .unwrap();
        let paused = display(&mut state);
        assert_eq!(paused.len(), 1);
        assert_eq!(paused[&thread].status, Status::Inactive);
        connection
            .execute(
                "UPDATE orchestration_v2_projection_threads SET payload_json = ?1 WHERE thread_id = 'thread'",
                [json!({"settledOverride":"settled"}).to_string()],
            )
            .unwrap();
        assert!(display(&mut state).is_empty());
        state.sessions.insert("freehand:other".into(), row.clone());
        assert!(display(&mut state).contains_key("freehand:other"));
        for hosted in [Some(false), None] {
            row.t3_hosted = hosted;
            state.sessions.insert(key.clone(), row.clone());
            assert!(
                display(&mut state).contains_key(&key),
                "ACP is shared by many agents"
            );
        }
    }

    #[test]
    fn thread_metadata_filters_namespace_and_provider_dedup() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "running", json!({}));
        add_thread(
            &connection,
            "child",
            json!({"lineage":{"relationshipToParent":"subagent"}}),
        );
        add_thread(&connection, "side", json!({"lineage":{"sideChat":true}}));
        add_thread(&connection, "archived", json!({}));
        connection.execute("UPDATE orchestration_v2_projection_threads SET archived_at = ?1 WHERE thread_id = 'archived'", [AT]).unwrap();
        for (provider, thread, driver, native) in [
            ("codex-provider", "thread", "codex", "codex-native"),
            ("claude-provider", "child", "claudeAgent", "claude-native"),
            ("opencode-provider", "thread", "opencode", "opencode-native"),
        ] {
            connection.execute(
                "INSERT INTO orchestration_v2_projection_provider_threads VALUES (?1, ?2, ?3)",
                params![provider, thread, json!({"firstRunOrdinal":(thread != "child").then_some(1),"nativeThreadRef":{"driver":driver,"nativeId":native,"strength":"strong"}}).to_string()],
            ).unwrap();
        }
        let snapshot = read_snapshot(&connection, &source).unwrap();
        assert_eq!(snapshot.threads.len(), 1);
        let thread = &snapshot.threads[0];
        assert_eq!(thread.session.name.as_deref(), Some("T3 title"));
        assert_eq!(
            thread.session.project_path.as_deref(),
            Some("/work/project-feature")
        );
        let terminal = thread.session.terminal.as_ref().unwrap();
        assert_eq!(
            terminal.host_session_id.as_deref(),
            Some("environment-1/thread")
        );
        assert_eq!(terminal.bundle_id.as_deref(), Some("com.t3tools.t3code"));
        assert_eq!(terminal.owner_pid, None);
        assert_ne!(source.key, Source::new(source.home.join("other")).key);
        let mut state = HookState::default();
        assert!(apply_snapshots(&mut state, std::slice::from_ref(&snapshot)));
        let mut codex = thread.session.clone();
        codex.harness = Some("codex".to_owned());
        state.sessions.insert("codex-native".to_owned(), codex);
        let mut claude = thread.session.clone();
        claude.harness = None;
        state.sessions.insert("claude-native".to_owned(), claude);
        let mut opencode = thread.session.clone();
        opencode.harness = Some("opencode".to_owned());
        state
            .sessions
            .insert("opencode-native".to_owned(), opencode);
        state
            .sessions
            .insert("unrelated".to_owned(), thread.session.clone());
        state.question_expiry = Some(QuestionExpiry {
            id: "codex-native:turn:question".into(),
            session_id: Some("codex-native".into()),
            occurred_at: AT.into(),
        });
        hide_provider_sessions(&mut state, Some(Utc::now()));
        assert!(
            state.question_expiry.is_none(),
            "hosted Codex ending does not close T3 question"
        );
        assert!(!state.sessions.contains_key("codex-native"));
        assert!(!state.sessions.contains_key("claude-native"));
        assert!(!state.sessions.contains_key("opencode-native"));
        assert!(state.sessions.contains_key("unrelated"));
        for (id, harness) in [("codex-native", Some("codex")), ("claude-native", None)] {
            for status in [Status::Active, Status::NeedsHelp] {
                for hosted in [true, false] {
                    let mut resumed = thread.session.clone();
                    resumed.harness = harness.map(str::to_owned);
                    resumed.status = status.clone();
                    resumed.t3_hosted = Some(hosted);
                    state.sessions.insert(id.to_owned(), resumed);
                    hide_provider_sessions(&mut state, Some(Utc::now()));
                    assert_eq!(
                        state.sessions.contains_key(id),
                        !hosted,
                        "independent native {harness:?} {status:?} must be visible with T3 online"
                    );
                }
            }
        }
        connection
            .execute("UPDATE projection_projects SET deleted_at = ?1", [AT])
            .unwrap();
        assert!(read_snapshot(&connection, &source)
            .unwrap()
            .threads
            .is_empty());
    }

    #[test]
    fn pull_request_watches_hold_active_without_a_run_until_merged_or_dismissed() {
        let (_directory, source, connection) = fixture();
        for (link, expected) in [
            (
                json!({"watch":{},"source":"created","snapshot":{"state":"open"}}),
                Status::Active,
            ),
            (
                json!({"watch":{},"source":"created","snapshot":{"state":"merged"}}),
                Status::Inactive,
            ),
            (
                json!({"watch":{},"source":"stack-dismissed","snapshot":{"state":"open"}}),
                Status::Inactive,
            ),
            (
                json!({"source":"created","snapshot":{"state":"open"}}),
                Status::Inactive,
            ),
        ] {
            connection
                .execute(
                    "UPDATE orchestration_v2_projection_threads SET payload_json = ?1",
                    [json!({"pullRequests":[link]}).to_string()],
                )
                .unwrap();
            assert_eq!(status(&connection, &source), expected);
        }
    }

    #[test]
    fn pending_questions_and_cards_wake_by_start_time_even_if_older_items_change() {
        let (_dir, source, db) = fixture();
        db.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=?1",
            [json!({"snoozedAt":"2026-11-06T10:00:00.300Z","snoozedUntil":LATER}).to_string()],
        )
        .unwrap();
        let newer = "2026-11-06T10:00:00.810Z";
        let asleep = || {
            read_snapshot(&db, &source).unwrap().threads[0]
                .snoozed_until
                .is_some()
        };
        for (id, at) in [("old", AT), ("new", newer)] {
            db.execute("INSERT INTO orchestration_v2_projection_runtime_requests VALUES (?1,'thread','user_input','pending',?2,NULL,'{}')",params![id,at]).unwrap();
            assert_eq!(asleep(), id == "old");
        }
        db.execute(
            "DELETE FROM orchestration_v2_projection_runtime_requests",
            [],
        )
        .unwrap();
        for (id, at, edit) in [("old", AT, LATER), ("new", newer, newer)] {
            db.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES (?1,'thread','r','root','link_request',1,'waiting',?2,?3)",
                params![id,edit,json!({"startedAt":at}).to_string()]).unwrap();
            assert_eq!(asleep(), id == "old");
        }
    }

    #[test]
    fn a_new_question_breaks_dismissal_and_still_pending_work_recovers_after_pruning() {
        let (_dir, source, db) = fixture();
        let mut state = HookState::default();
        for (id, kind, at) in [("first", "command", AT), ("second", "user_input", LATER)] {
            db.execute("INSERT INTO orchestration_v2_projection_runtime_requests VALUES (?1,'thread',?2,'pending',?3,NULL,'{}')",
                       params![id,kind,at]).unwrap();
            let snap = read_snapshot(&db, &source).unwrap();
            let key = snap.threads[0].id.clone();
            apply_snapshots(&mut state, std::slice::from_ref(&snap));
            assert_eq!(state.sessions[&key].status, Status::NeedsHelp);
            apply_snapshots(
                &mut state,
                &[Snapshot {
                    source: source.key.clone(),
                    ..Default::default()
                }],
            );
            state.sessions.remove(&key);
            apply_snapshots(&mut state, std::slice::from_ref(&snap));
            assert_eq!(state.sessions[&key].status, Status::NeedsHelp);
            dismiss(&mut state, &key);
            state.sessions.remove(&key);
            apply_snapshots(&mut state, &[snap]);
            assert!(!state.sessions.contains_key(&key));
        }
    }

    #[test]
    fn active_reader_protects_its_home_from_other_readers() {
        let (_dir, source, db) = fixture();
        add_run(&db, "run", 1, "running", json!({}));
        let snap = read_snapshot(&db, &source).unwrap();
        let key = snap.threads[0].id.clone();
        let mut state = HookState::default();
        apply_snapshots(&mut state, &[snap]);
        retire_unselected_sources(&mut state, std::slice::from_ref(&source.key));
        retire_unselected_sources(&mut state, &["different:".into()]);
        assert_eq!(state.sessions[&key].status, Status::Active);
    }

    #[test]
    fn dismissal_survives_serialization_rename_and_retention_until_activity() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "completed", json!({}));
        let snapshot = read_snapshot(&connection, &source).unwrap();
        let id = snapshot.threads[0].id.clone();
        let mut state = HookState::default();
        assert!(apply_snapshots(&mut state, std::slice::from_ref(&snapshot)));
        assert!(!apply_snapshots(&mut state, &[snapshot]));
        dismiss(&mut state, &id);
        state.sessions.remove(&id);
        let mut state: HookState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        connection
            .execute(
                "UPDATE orchestration_v2_projection_threads SET title = 'Renamed', updated_at = ?1",
                [LATER],
            )
            .unwrap();
        let renamed = read_snapshot(&connection, &source).unwrap();
        apply_snapshots(&mut state, &[renamed]);
        assert!(!state.sessions.contains_key(&id));
        assert!(state.t3_threads[&id].dismissed);
        add_run(&connection, "new-run", 2, "running", json!({}));
        let updated = read_snapshot(&connection, &source).unwrap();
        apply_snapshots(&mut state, std::slice::from_ref(&updated));
        assert_eq!(state.sessions[&id].status, Status::Active);
        assert_eq!(state.sessions[&id].name.as_deref(), Some("Renamed"));
        assert!(!state.t3_threads[&id].dismissed);
        state.sessions.remove(&id);
        apply_snapshots(&mut state, &[updated]);
        assert!(
            !state.sessions.contains_key(&id),
            "retention must not cause re-import"
        );
    }

    #[test]
    fn incremental_poll_matches_full_scan_and_rejects_ambiguous_history() {
        let (_directory, source, db) = fixture();
        add_thread(&db, "quiet", json!({}));
        add_thread(&db, "hidden", json!({"settledOverride":"settled"}));
        add_run(&db, "run", 1, "running", json!({}));
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_metadata (projection_name TEXT, schema_version INTEGER, last_sequence INTEGER);
             CREATE TABLE orchestration_events (sequence INTEGER PRIMARY KEY, event_id TEXT, aggregate_kind TEXT, application_event_version INTEGER, stream_id TEXT);
             INSERT INTO orchestration_v2_projection_metadata VALUES ('thread-projections', 2, 10);
             INSERT INTO orchestration_events VALUES (10,'before','thread',2,'quiet');"
        ).unwrap();
        let original = read_snapshot(&db, &source).unwrap();
        let journal = Journal::start(&db, &original).unwrap();
        let refresh = || journal.refresh(&db, &source, &original);
        // File writes without a corresponding event must use a full read.
        assert!(refresh().is_none());
        db.execute_batch(
            "INSERT INTO orchestration_events VALUES (11,'after','thread',2,'thread');
             UPDATE orchestration_v2_projection_metadata SET last_sequence=11;
             UPDATE orchestration_v2_projection_runs SET status='completed';
             UPDATE orchestration_v2_projection_threads SET title='New title' WHERE thread_id='thread';
             INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('pending','thread','user_input','pending','2026-11-06T10:01:00Z',NULL,'{}');"
        ).unwrap();
        let (updated, mut next) = refresh().expect("only the busy thread needs new details");
        assert!(updated == read_snapshot(&db, &source).unwrap());
        assert_eq!(updated.threads[0].session.status, Status::NeedsHelp);
        assert_eq!(updated.settled_threads.len(), 1);
        for change in [
            "UPDATE orchestration_events SET stream_id='hidden' WHERE sequence=11",
            "UPDATE orchestration_events SET aggregate_kind='project' WHERE sequence=11",
            "UPDATE orchestration_events SET application_event_version=3 WHERE sequence=11",
            "UPDATE orchestration_events SET event_id='replacement' WHERE sequence=10",
            "DELETE FROM orchestration_events WHERE sequence=10",
            "UPDATE orchestration_v2_projection_metadata SET schema_version=3",
            "UPDATE orchestration_v2_projection_metadata SET last_sequence=12",
            "UPDATE orchestration_events SET sequence=12 WHERE sequence=11; UPDATE orchestration_v2_projection_metadata SET last_sequence=12",
            "UPDATE orchestration_v2_projection_threads SET archived_at='now' WHERE thread_id='thread'",
            "UPDATE projection_projects SET deleted_at='now'",
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('new','thread','{\"firstRunOrdinal\":1,\"nativeThreadRef\":{\"driver\":\"codex\",\"nativeId\":\"new\",\"strength\":\"strong\"}}')",
        ] {
            db.execute_batch("SAVEPOINT edit").unwrap();
            db.execute_batch(change).unwrap();
            assert!(refresh().is_none(), "{change}");
            db.execute_batch("ROLLBACK TO edit; RELEASE edit").unwrap();
        }
        db.execute_batch(
            "INSERT INTO orchestration_events VALUES (12,'resolve','thread',2,'thread'), (13,'resume','thread',2,'thread');
             UPDATE orchestration_v2_projection_metadata SET last_sequence=13;
             UPDATE orchestration_v2_projection_runtime_requests SET status='resolved';
             UPDATE orchestration_v2_projection_runs SET status='running';"
        ).unwrap();
        let (resumed, _) = next.refresh(&db, &source, &updated).unwrap();
        assert!(resumed == read_snapshot(&db, &source).unwrap());
        assert_eq!(resumed.threads[0].session.status, Status::Active);
        next.full_read -= Duration::from_secs(60);
        assert!(next.refresh(&db, &source, &updated).is_none());
    }

    #[test]
    fn large_databases_keep_approvals_live_and_finish_the_backlog() {
        let (_directory, source, connection) = fixture();
        let transaction = connection.unchecked_transaction().unwrap();
        for i in 0..MAX_THREADS {
            add_thread(&transaction, &format!("old-{i}"), json!({}));
        }
        transaction.commit().unwrap();
        connection.execute("UPDATE orchestration_v2_projection_threads SET updated_at=?1 WHERE thread_id != 'thread'", [LATER]).unwrap();
        connection.execute("INSERT INTO orchestration_v2_projection_runtime_requests VALUES ('pending','thread','user_input','pending',?1,NULL,'{}')",[AT]).unwrap();
        let first = read_snapshot(&connection, &source).unwrap();
        assert_eq!(first.threads.len(), MAX_THREADS);
        assert_eq!(first.threads[0].session.status, Status::NeedsHelp);
        assert_eq!(first.unreadable_threads.len(), 1);
        let complete =
            read_snapshot_batch(&connection, &source, Some(&first), first.next_offset).unwrap();
        assert!(complete.unreadable_threads.is_empty());
        assert_eq!(complete.threads.len(), MAX_THREADS + 1);
        let next = read_snapshot_batch(&connection, &source, None, first.next_offset).unwrap();
        assert!(next
            .threads
            .iter()
            .any(|t| first.unreadable_threads.contains(&t.id)));
        let mut state = HookState::default();
        apply_snapshots(&mut state, &[first, next]);
        assert_eq!(state.sessions.len(), MAX_THREADS + 1);
        assert!(state
            .sessions
            .values()
            .all(|row| row.status != Status::Done));
    }

    #[test]
    fn offline_and_archived_sources_end_only_their_own_sessions() {
        let (_directory, source, connection) = fixture();
        add_run(&connection, "run", 1, "running", json!({}));
        connection.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('provider', 'thread', ?1)",
            [json!({"firstRunOrdinal":1,"nativeThreadRef":{"driver":"codex","nativeId":"native","strength":"strong"}}).to_string()],
        ).unwrap();
        let snapshot = read_snapshot(&connection, &source).unwrap();
        let id = snapshot.threads[0].id.clone();
        let mut state = HookState::default();
        assert!(!apply_snapshots(
            &mut state,
            &[Snapshot {
                source: "absent".into(),
                ..Default::default()
            }]
        ));
        apply_snapshots(&mut state, &[snapshot]);
        state
            .sessions
            .insert("another".into(), state.sessions[&id].clone());
        apply_snapshots(
            &mut state,
            &[Snapshot {
                source: source.key.clone(),
                ..Default::default()
            }],
        );
        assert_eq!(state.sessions[&id].status, Status::Done);
        assert_eq!(state.sessions["another"].status, Status::Active);
        let mut native = state.sessions["another"].clone();
        native.harness = Some("codex".into());
        let native_id = format!("{}@providers", source.key);
        let offline_at = state.t3_threads[&native_id].offline_at.clone().unwrap();
        let offline = Snapshot {
            source: source.key.clone(),
            ..Default::default()
        };
        assert!(!apply_snapshots(&mut state, &[offline]));
        assert_eq!(
            state.t3_threads[&native_id].offline_at.as_deref(),
            Some(offline_at.as_str())
        );
        state.sessions.insert("native".into(), native.clone());
        hide_provider_sessions(&mut state, Some(Utc::now()));
        assert!(
            !state.sessions.contains_key("native"),
            "server shutdown must not expose stale native-hook rows"
        );
        native.last_updated = (offline_at.parse::<DateTime<Utc>>().unwrap()
            + chrono::Duration::seconds(1))
        .to_rfc3339();
        native.t3_hosted = Some(true);
        state.sessions.insert("native".into(), native.clone());
        hide_provider_sessions(&mut state, Some(Utc::now()));
        assert!(
            !state.sessions.contains_key("native"),
            "a late hosted hook is not a CLI resume"
        );
        native.t3_hosted = None;
        state.sessions.insert("native".into(), native);
        hide_provider_sessions(&mut state, Some(Utc::now()));
        assert!(
            state.sessions.contains_key("native"),
            "a native CLI resumed after T3 exits must remain visible"
        );
    }

    #[test]
    fn database_reads_include_wal_and_fail_without_creating_or_mutating_database() {
        let (_directory, source, mut connection) = fixture();
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        add_run(&connection, "run", 1, "running", json!({}));
        let database = source.data().join("statev2.sqlite");
        let wal = source.data().join("statev2.sqlite-wal");
        let before = (
            std::fs::read(&database).unwrap(),
            std::fs::read(&wal).unwrap(),
        );
        assert_eq!(
            read_source(&source).unwrap().threads[0].session.status,
            Status::Active
        );
        assert_eq!(
            (
                std::fs::read(&database).unwrap(),
                std::fs::read(&wal).unwrap()
            ),
            before
        );
        let uncommitted = connection.transaction().unwrap();
        uncommitted
            .execute(
                "UPDATE orchestration_v2_projection_runs SET status = 'failed'",
                [],
            )
            .unwrap();
        assert_eq!(
            read_source(&source).unwrap().threads[0].session.status,
            Status::Active
        );
        uncommitted.rollback().unwrap();
        connection
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        connection.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(read_source(&source).is_err());
        connection.execute_batch("ROLLBACK").unwrap();
        connection
            .execute("DROP TABLE orchestration_v2_projection_runs", [])
            .unwrap();
        assert!(read_source(&source).is_err());
        drop(connection);
        std::fs::write(&database, b"not a database").unwrap();
        assert!(read_source(&source).is_err());
        std::fs::remove_file(&database).unwrap();
        assert!(read_source(&source).is_err());
        assert!(!database.exists());
    }

    #[test]
    fn refresh_never_waits_for_an_inflight_source_scan() {
        // The worker holds CACHE through disk I/O; reader calls must return.
        let _source_scan = CACHE.lock().unwrap();
        let started = Instant::now();
        refresh();
        assert!(started.elapsed() < Duration::from_millis(100));
    }

    #[cfg(unix)]
    #[test]
    fn development_instances_are_discovered_separately() {
        if std::env::var_os("BROGLOW_TEST_T3_DEV").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "t3::tests::development_instances_are_discovered_separately",
                ])
                .env("HOME", home.path())
                .env("BROGLOW_HOME", home.path().join(".broglow"))
                .env_remove("T3CODE_HOME")
                .env("BROGLOW_TEST_T3_DEV", "1")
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
        let (_directory, fixture_source, connection) = fixture();
        add_run(&connection, "run", 1, "running", json!({}));
        drop(connection);
        let base = dirs::home_dir().unwrap().join(".t3");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::rename(fixture_source.data(), base.join("dev")).unwrap();
        std::fs::write(
            base.join("dev/server-runtime.json"),
            json!({"version":1,"pid":std::process::id()}).to_string(),
        )
        .unwrap();
        let found: Vec<_> = sources()
            .into_iter()
            .filter(|source| source.data().join("statev2.sqlite").exists())
            .collect();
        assert_eq!(found.len(), 1, "development source must be found");
        let snapshot = read_source(&found[0]).unwrap();
        assert_eq!(
            snapshot.threads[0]
                .session
                .terminal
                .as_ref()
                .unwrap()
                .bundle_id
                .as_deref(),
            Some("com.t3tools.t3code.dev")
        );
        assert_ne!(found[0].key, Source::new(base.clone()).key);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(base.join("dev"), base.join("userdata")).unwrap();
            let other = base.with_file_name(".t3-yandex");
            std::fs::create_dir_all(&other).unwrap();
            std::os::unix::fs::symlink(base.join("dev"), other.join("userdata")).unwrap();
            assert_eq!(sources().iter().filter(|s| s.data().is_dir()).count(), 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn switching_home_retires_the_previous_source() {
        if std::env::var_os("BROGLOW_TEST_T3_SWITCH").is_some() {
            poll_sources();
            let state: HookState =
                serde_json::from_slice(&std::fs::read(crate::state::state_file_path()).unwrap())
                    .unwrap();
            assert_eq!(
                state
                    .sessions
                    .values()
                    .filter(|s| s.status == Status::Active)
                    .count(),
                1,
                "only the selected home may retain live T3 rows"
            );
            return;
        }
        let home = tempfile::tempdir().unwrap();
        let (_first_dir, first, first_connection) = fixture();
        let (_second_dir, second, second_connection) = fixture();
        for (source, connection) in [(&first, &first_connection), (&second, &second_connection)] {
            add_run(connection, "run", 1, "running", json!({}));
            std::fs::write(
                source.data().join("server-runtime.json"),
                json!({"version":1,"pid":std::process::id()}).to_string(),
            )
            .unwrap();
        }
        for source in [&first, &second] {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "t3::tests::switching_home_retires_the_previous_source",
                ])
                .env("HOME", home.path())
                .env("BROGLOW_HOME", home.path().join(".broglow"))
                .env("T3CODE_HOME", &source.home)
                .env("BROGLOW_TEST_T3_SWITCH", "1")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    #[test]
    #[ignore = "opt-in read-only acceptance against a locally running T3 Code"]
    fn installed_v2_source_readonly_smoke() {
        let mut count = 0;
        for source in sources() {
            if runtime(&source).unwrap().is_some() {
                let started = Instant::now();
                let snapshot = read_source(&source).unwrap_or_else(|error| {
                    panic!("T3 source query failed: {error:#}");
                });
                eprintln!(
                    "T3 source: {} visible threads, {} native provider sessions, read {} ms",
                    snapshot.threads.len(),
                    snapshot.provider_sessions.len(),
                    started.elapsed().as_millis()
                );
                count += snapshot.threads.len();
            }
        }
        assert!(count > 0, "no live T3 threads available");
    }

    #[cfg(unix)]
    #[test]
    fn polling_pipeline_is_isolated_readonly_and_retries_after_state_lock_contention() {
        if std::env::var_os("BROGLOW_TEST_T3_PIPELINE").is_none() {
            let home = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "t3::tests::polling_pipeline_is_isolated_readonly_and_retries_after_state_lock_contention", "--nocapture"])
                .env("HOME", home.path())
                .env("BROGLOW_HOME", home.path().join(".broglow"))
                .env("T3CODE_HOME", home.path().join("t3-override"))
                .env("BROGLOW_TEST_T3_PIPELINE", "1")
                .output().unwrap();
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        fn allow_refresh() {
            if let Some(cache) = CACHE.lock().unwrap().as_mut() {
                cache.last_attempt = None;
            }
        }
        assert!(last_complete_scan().is_none());
        poll_sources();
        assert!(last_complete_scan().is_some());
        assert!(
            !crate::config::data_dir().exists(),
            "absent T3 must preserve first-run setup"
        );
        let (_directory, mut source, connection) = fixture();
        drop(connection);
        let target = sources()[0].home.clone();
        std::fs::rename(&source.home, &target).unwrap();
        source = Source::new(target);
        let connection = Connection::open(source.data().join("statev2.sqlite")).unwrap();
        add_run(&connection, "run", 1, "running", json!({}));
        connection
            .execute(
                "UPDATE orchestration_v2_projection_runs SET requested_at = ?1",
                [Utc::now().to_rfc3339()],
            )
            .unwrap();
        std::fs::write(
            source.data().join("server-runtime.json"),
            json!({"version":1,"pid":std::process::id(),"serverVersion":"0.1.7-yandex.2"})
                .to_string(),
        )
        .unwrap();
        assert_eq!(
            sources().len(),
            1,
            "explicit override must isolate defaults"
        );
        LAST_COMPLETE_SCAN_US.store(0, Ordering::Release);
        connection.execute_batch("BEGIN EXCLUSIVE").unwrap();
        allow_refresh();
        poll_sources();
        assert!(
            last_complete_scan().is_none(),
            "a busy T3 source was never scanned"
        );
        connection.execute_batch("ROLLBACK").unwrap();
        allow_refresh();
        poll_sources();
        let raw = || -> HookState {
            serde_json::from_slice(&std::fs::read(crate::state::state_file_path()).unwrap())
                .unwrap()
        };
        let id = format!("{}thread", source.key);
        assert_eq!(raw().sessions[&id].status, Status::Active);
        assert_eq!(
            raw().sessions[&id]
                .terminal
                .as_ref()
                .unwrap()
                .bundle_id
                .as_deref(),
            Some("ru.yandex.t3code")
        );
        assert_eq!(
            raw().sessions[&id].terminal.as_ref().unwrap().owner_pid,
            Some(std::process::id()),
            "authoritative server liveness keeps long-running work from stale reaping"
        );
        let lock_path = crate::config::data_dir().join(".state.lock");
        std::fs::remove_file(&lock_path).unwrap();
        allow_refresh();
        poll_sources();
        assert!(
            !lock_path.exists(),
            "an identical poll must skip the writer"
        );
        {
            let cache = CACHE.lock().unwrap();
            let cache = cache.as_ref().unwrap();
            let applied = cache.applied.as_ref().unwrap();
            let mut view = cache.sources[&source.key].snapshot.clone();
            let wake = applied.at + chrono::Duration::minutes(1);
            Arc::make_mut(&mut view).threads[0].snoozed_until = Some(wake);
            assert!(applied.current(std::slice::from_ref(&view), applied.at));
            assert!(!applied.current(std::slice::from_ref(&view), wake));
            Arc::make_mut(&mut view).online = false;
            assert!(!applied.current(&[view], applied.at));
        }
        let mut edited = raw();
        edited.sessions.get_mut(&id).unwrap().name = Some("different".into());
        crate::state::write_state_atomic(&edited).unwrap();
        allow_refresh();
        poll_sources();
        assert_eq!(raw().sessions[&id].name.as_deref(), Some("T3 title"));
        std::fs::remove_file(&lock_path).unwrap();
        std::fs::write(
            crate::config::config_file_path(),
            r#"{"done_sessions":{"keep_days":1,"keep_max":1}}"#,
        )
        .unwrap();
        allow_refresh();
        poll_sources();
        assert!(
            lock_path.exists(),
            "new retention settings must run cleanup"
        );

        let lock = crate::state::acquire_state_lock().unwrap();
        LAST_COMPLETE_SCAN_US.store(0, Ordering::Release);
        connection
            .execute(
                "UPDATE orchestration_v2_projection_runs SET status = 'failed'",
                [],
            )
            .unwrap();
        allow_refresh();
        poll_sources();
        assert_eq!(raw().sessions[&id].status, Status::Active);
        assert!(
            last_complete_scan().is_none(),
            "state lock prevented publication"
        );
        drop(lock);
        allow_refresh();
        poll_sources();
        assert!(last_complete_scan().is_some());
        assert_eq!(raw().sessions[&id].status, Status::NeedsHelp);
        std::fs::write(source.data().join("server-runtime.json"), "broken").unwrap();
        allow_refresh();
        poll_sources();
        assert_eq!(
            raw().sessions[&id].status,
            Status::NeedsHelp,
            "bad runtime data preserves last good state"
        );
        std::fs::write(
            source.data().join("server-runtime.json"),
            json!({"version":1,"pid":std::process::id()}).to_string(),
        )
        .unwrap();
        for (settled_override, expected) in [("settled", None), ("active", Some(Status::NeedsHelp))]
        {
            connection.execute(
                "UPDATE orchestration_v2_projection_threads SET payload_json = json_set(payload_json, '$.settledOverride', ?1)",
                [settled_override],
            ).unwrap();
            allow_refresh();
            poll_sources();
            assert_eq!(
                raw()
                    .sessions
                    .get(&id)
                    .map(|session| session.status.clone()),
                expected
            );
        }
        std::fs::remove_file(source.data().join("server-runtime.json")).unwrap();
        allow_refresh();
        poll_sources();
        assert_eq!(raw().sessions[&id].status, Status::Done);
    }
}
